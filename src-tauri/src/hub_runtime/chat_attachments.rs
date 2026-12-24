//! Supervisor chat staged attachment handling.
//!
//! Stages attachment bytes in an owner-only directory outside `hub.sqlite`
//! (`<data_dir>/supervisor-chat-attachments`), never storing binary blobs in
//! SQLite or `chat_outbox`. All disk I/O runs through `ferryx_foundation::blocking::run_blocking`.

use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::scoped_contracts::{
    ATTACHMENT_MAX_FILES_PER_TURN, ATTACHMENT_MAX_FILE_BYTES, ATTACHMENT_MAX_TURN_BYTES,
    ATTACHMENT_UNREFERENCED_TTL_MS,
};
use ferryx_foundation::ipc_error::IpcError;

pub use ferryx_hub::supervisor_chat::AttachmentRef;

/// Owner-only directory under the daemon data dir (outside `hub.sqlite`).
pub const STAGING_DIR_NAME: &str = "supervisor-chat-attachments";

/// Longest accepted staged file name, in bytes.
pub const MAX_FILE_NAME_BYTES: usize = 255;

/// Allowed MIME types for staged chat attachments.
pub const ALLOWED_MEDIA_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/webp",
    "text/plain",
    "application/pdf",
];

/// Maximum JSON request body size for staging a single attachment (base64 + envelope headroom).
pub const STAGE_ATTACHMENT_BODY_MAX: usize =
    (ATTACHMENT_MAX_FILE_BYTES as usize).div_ceil(3) * 4 + 64 * 1024;

/// Maximum total bytes stored across the staging directory (256 MiB).
pub const STAGING_DIR_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum total number of staged attachment files in the staging directory.
pub const STAGING_DIR_MAX_FILES: usize = 512;

/// Payload sent when staging an attachment before `sendTurn`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StageAttachmentRequest {
    pub name: String,
    pub media_type: String,
    /// Standard base64 of the bytes, without a `data:` prefix.
    pub data: String,
    #[serde(default)]
    pub existing_files: usize,
    #[serde(default)]
    pub existing_turn_bytes: u64,
}

/// Structured error returned when validating or staging a chat attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentStageError {
    InvalidRequest(String),
    UnsupportedMediaType(String),
    PayloadTooLarge(String),
    Storage(String),
}

impl AttachmentStageError {
    pub fn http_status(&self) -> u16 {
        match self {
            Self::InvalidRequest(_) | Self::UnsupportedMediaType(_) => 400,
            Self::PayloadTooLarge(_) => 413,
            Self::Storage(_) => 500,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "INVALID_REQUEST",
            Self::UnsupportedMediaType(_) => "UNSUPPORTED_MEDIA_TYPE",
            Self::PayloadTooLarge(_) => "PAYLOAD_TOO_LARGE",
            Self::Storage(_) => "INTERNAL",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::InvalidRequest(m)
            | Self::UnsupportedMediaType(m)
            | Self::PayloadTooLarge(m)
            | Self::Storage(m) => m,
        }
    }
}

impl std::fmt::Display for AttachmentStageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for AttachmentStageError {}

/// Default staging directory under the daemon's data directory (outside `hub.sqlite`).
pub fn default_staging_dir() -> Option<PathBuf> {
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        .map(|dir| dir.join(STAGING_DIR_NAME))
}

/// Validates and normalizes an attachment MIME type against [`ALLOWED_MEDIA_TYPES`].
pub fn validate_media_type(raw: &str) -> Result<String, AttachmentStageError> {
    let normalized = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ALLOWED_MEDIA_TYPES.contains(&normalized.as_str()) {
        Ok(normalized)
    } else {
        Err(AttachmentStageError::UnsupportedMediaType(format!(
            "unsupported attachment media type '{normalized}'"
        )))
    }
}

/// Validates a staged attachment file name against path traversal and control characters.
pub fn validate_file_name(raw: &str) -> Result<String, AttachmentStageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_FILE_NAME_BYTES {
        return Err(AttachmentStageError::InvalidRequest(
            "attachment name must be 1..=255 bytes".to_owned(),
        ));
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains(':') {
        return Err(AttachmentStageError::InvalidRequest(
            "attachment name must not contain path separators or colons".to_owned(),
        ));
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        return Err(AttachmentStageError::InvalidRequest(
            "attachment name must not contain parent traversal segments".to_owned(),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(AttachmentStageError::InvalidRequest(
            "attachment name must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validates an opaque attachment ID contains only safe ASCII token characters.
pub fn validate_attachment_id(id: &str) -> Result<(), AttachmentStageError> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(AttachmentStageError::InvalidRequest(
            "invalid attachmentId".to_owned(),
        ));
    }
    Ok(())
}

/// Enforces the frozen per-file, per-turn count, and per-turn byte limits.
pub fn check_turn_bounds(
    size_bytes: u64,
    existing_files: usize,
    existing_turn_bytes: u64,
) -> Result<(), AttachmentStageError> {
    if size_bytes > ATTACHMENT_MAX_FILE_BYTES {
        return Err(AttachmentStageError::PayloadTooLarge(format!(
            "attachment exceeds max file size of {ATTACHMENT_MAX_FILE_BYTES} bytes"
        )));
    }
    if existing_files.saturating_add(1) > ATTACHMENT_MAX_FILES_PER_TURN {
        return Err(AttachmentStageError::PayloadTooLarge(format!(
            "turn exceeds max of {ATTACHMENT_MAX_FILES_PER_TURN} attachments"
        )));
    }
    if existing_turn_bytes.saturating_add(size_bytes) > ATTACHMENT_MAX_TURN_BYTES {
        return Err(AttachmentStageError::PayloadTooLarge(format!(
            "turn exceeds max total attachment size of {ATTACHMENT_MAX_TURN_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Decodes standard base64 payload bytes and enforces bounded size.
fn decode_payload_bytes(data: &str) -> Result<Vec<u8>, AttachmentStageError> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Err(AttachmentStageError::InvalidRequest(
            "attachment data must not be empty".to_owned(),
        ));
    }
    // Reject obviously oversized base64 before decoding into memory.
    let max_b64_len = (ATTACHMENT_MAX_FILE_BYTES as usize).div_ceil(3) * 4 + 4;
    if trimmed.len() > max_b64_len {
        return Err(AttachmentStageError::PayloadTooLarge(format!(
            "attachment exceeds max file size of {ATTACHMENT_MAX_FILE_BYTES} bytes"
        )));
    }
    let bytes = BASE64_STANDARD.decode(trimmed).map_err(|_| {
        AttachmentStageError::InvalidRequest("attachment data must be valid base64".to_owned())
    })?;
    if bytes.is_empty() {
        return Err(AttachmentStageError::InvalidRequest(
            "attachment data must not be empty".to_owned(),
        ));
    }
    if bytes.len() as u64 > ATTACHMENT_MAX_FILE_BYTES {
        return Err(AttachmentStageError::PayloadTooLarge(format!(
            "attachment exceeds max file size of {ATTACHMENT_MAX_FILE_BYTES} bytes"
        )));
    }
    Ok(bytes)
}

fn ensure_owner_dir(path: &Path) -> Result<(), AttachmentStageError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|e| {
                AttachmentStageError::Storage(format!("failed to create staging dir: {e}"))
            })?;
        // Ensure existing directories also enforce owner-only permissions.
        let perms = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(path, perms).map_err(|e| {
            AttachmentStageError::Storage(format!("failed to set staging dir permissions: {e}"))
        })?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path).map_err(|e| {
            AttachmentStageError::Storage(format!("failed to create staging dir: {e}"))
        })?;
    }
    Ok(())
}

fn check_staging_quota_sync(root: &Path, incoming_bytes: u64) -> Result<(), AttachmentStageError> {
    if !root.exists() {
        return Ok(());
    }
    let mut total_bytes: u64 = 0;
    let mut total_files: usize = 0;
    let entries = std::fs::read_dir(root)
        .map_err(|e| AttachmentStageError::Storage(format!("failed to scan staging dir: {e}")))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_file() {
            total_files = total_files.saturating_add(1);
            total_bytes = total_bytes.saturating_add(meta.len());
        } else if meta.is_dir() {
            if let Ok(sub_entries) = std::fs::read_dir(&path) {
                for sub in sub_entries.flatten() {
                    if let Ok(sub_meta) = std::fs::symlink_metadata(sub.path()) {
                        if sub_meta.is_file() {
                            total_files = total_files.saturating_add(1);
                            total_bytes = total_bytes.saturating_add(sub_meta.len());
                        }
                    }
                }
            }
        }
    }
    if total_files.saturating_add(1) > STAGING_DIR_MAX_FILES {
        return Err(AttachmentStageError::PayloadTooLarge(format!(
            "staging directory exceeds max of {STAGING_DIR_MAX_FILES} files"
        )));
    }
    if total_bytes.saturating_add(incoming_bytes) > STAGING_DIR_MAX_BYTES {
        return Err(AttachmentStageError::PayloadTooLarge(format!(
            "staging directory exceeds max quota of {STAGING_DIR_MAX_BYTES} bytes"
        )));
    }
    Ok(())
}

fn path_within_root(root: &Path, candidate: &Path) -> bool {
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return false;
    }
    candidate == root || candidate.starts_with(root)
}

/// Stages an attachment into the daemon's default staging directory.
pub async fn stage_attachment(
    request: StageAttachmentRequest,
) -> Result<AttachmentRef, AttachmentStageError> {
    let root = default_staging_dir().ok_or_else(|| {
        AttachmentStageError::Storage("unable to resolve daemon data directory".to_owned())
    })?;
    stage_attachment_in(root, request).await
}

/// Stages an attachment into `root` using `ferryx_foundation::blocking::run_blocking` for decoding, hashing, and disk I/O.
pub async fn stage_attachment_in(
    root: PathBuf,
    request: StageAttachmentRequest,
) -> Result<AttachmentRef, AttachmentStageError> {
    let name = validate_file_name(&request.name)?;
    let media_type = validate_media_type(&request.media_type)?;
    let data = request.data;
    let existing_files = request.existing_files;
    let existing_turn_bytes = request.existing_turn_bytes;

    let io_result = ferryx_foundation::blocking::run_blocking(
        move || -> Result<Result<AttachmentRef, AttachmentStageError>, IpcError> {
            let bytes = match decode_payload_bytes(&data) {
                Ok(bytes) => bytes,
                Err(err) => return Ok(Err(err)),
            };
            let size_bytes = bytes.len() as u64;
            if let Err(err) = check_turn_bounds(size_bytes, existing_files, existing_turn_bytes) {
                return Ok(Err(err));
            }
            let sha256 = format!("{:x}", Sha256::digest(&bytes));
            let attachment_id = format!("att-{}", uuid::Uuid::new_v4().simple());

            let ttl = Duration::from_millis(ATTACHMENT_UNREFERENCED_TTL_MS);
            let _ = cleanup_expired_sync(&root, ttl);

            if let Err(err) = check_staging_quota_sync(&root, size_bytes) {
                return Ok(Err(err));
            }

            if let Err(err) = ensure_owner_dir(&root) {
                return Ok(Err(err));
            }
            let canonical_root = std::fs::canonicalize(&root).map_err(|e| {
                IpcError::internal(format!("failed to canonicalize staging root: {e}"))
            })?;

            let entry_dir = canonical_root.join(&attachment_id);
            if let Err(err) = ensure_owner_dir(&entry_dir) {
                return Ok(Err(err));
            }
            let canonical_entry = std::fs::canonicalize(&entry_dir).map_err(|e| {
                IpcError::internal(format!("failed to canonicalize entry dir: {e}"))
            })?;
            if !path_within_root(&canonical_root, &canonical_entry) {
                return Ok(Err(AttachmentStageError::Storage(
                    "staging path escaped root".to_owned(),
                )));
            }

            let target_path = canonical_entry.join(&name);
            let tmp_path = canonical_entry.join(format!(".{name}.tmp"));

            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts
                .open(&tmp_path)
                .map_err(|e| IpcError::internal(format!("failed to create staged file: {e}")))?;
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(|e| {
                    let _ = std::fs::remove_file(&tmp_path);
                    IpcError::internal(format!("failed to write staged file: {e}"))
                })?;
            drop(file);

            std::fs::rename(&tmp_path, &target_path).map_err(|e| {
                let _ = std::fs::remove_file(&tmp_path);
                IpcError::internal(format!("failed to finalize staged file: {e}"))
            })?;

            Ok(Ok(AttachmentRef {
                attachment_id,
                media_type,
                name,
                size_bytes,
                sha256,
            }))
        },
    )
    .await;

    match io_result {
        Ok(Ok(receipt)) => Ok(receipt),
        Ok(Err(stage_err)) => Err(stage_err),
        Err(e) => Err(AttachmentStageError::Storage(e.to_string())),
    }
}

/// Reads back a staged attachment after verifying canonical containment, regular-file type, and max size.
pub async fn read_staged_attachment(
    root: PathBuf,
    attachment_id: String,
    name: String,
) -> Result<Vec<u8>, AttachmentStageError> {
    validate_attachment_id(&attachment_id)?;
    let safe_name = validate_file_name(&name)?;

    let result = ferryx_foundation::blocking::run_blocking(
        move || -> Result<Result<Vec<u8>, AttachmentStageError>, IpcError> {
            let canonical_root = std::fs::canonicalize(&root)
                .map_err(|e| IpcError::internal(format!("staging root unavailable: {e}")))?;
            let candidate = canonical_root.join(&attachment_id).join(&safe_name);
            let canonical_candidate = match std::fs::canonicalize(&candidate) {
                Ok(path) => path,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Err(AttachmentStageError::InvalidRequest(
                        "staged attachment missing".to_owned(),
                    )));
                }
                Err(e) => {
                    return Err(IpcError::internal(format!(
                        "failed to locate staged attachment: {e}"
                    )));
                }
            };
            if !path_within_root(&canonical_root, &canonical_candidate) {
                return Ok(Err(AttachmentStageError::InvalidRequest(
                    "path traversal rejected".to_owned(),
                )));
            }
            let metadata = std::fs::metadata(&canonical_candidate).map_err(|e| {
                IpcError::internal(format!("failed to stat staged attachment: {e}"))
            })?;
            if !metadata.is_file() {
                return Ok(Err(AttachmentStageError::InvalidRequest(
                    "staged attachment is not a regular file".to_owned(),
                )));
            }
            if metadata.len() > ATTACHMENT_MAX_FILE_BYTES {
                return Ok(Err(AttachmentStageError::PayloadTooLarge(format!(
                    "staged attachment exceeds max file size of {ATTACHMENT_MAX_FILE_BYTES} bytes"
                ))));
            }
            let bytes = std::fs::read(&canonical_candidate).map_err(|e| {
                IpcError::internal(format!("failed to read staged attachment: {e}"))
            })?;
            Ok(Ok(bytes))
        },
    )
    .await;

    match result {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(stage_err)) => Err(stage_err),
        Err(e) => Err(AttachmentStageError::Storage(e.to_string())),
    }
}

fn cleanup_expired_sync(root: &Path, max_age: Duration) -> Result<usize, std::io::Error> {
    if !root.exists() {
        return Ok(0);
    }
    let now = SystemTime::now();
    let mut removed = 0usize;
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let modified = match metadata.modified() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
        if age >= max_age {
            let res = if metadata.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if res.is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// Removes unreferenced staged attachment entries older than `max_age`.
pub async fn cleanup_expired(
    root: PathBuf,
    max_age: Duration,
) -> Result<usize, AttachmentStageError> {
    ferryx_foundation::blocking::run_blocking(move || {
        cleanup_expired_sync(&root, max_age)
            .map_err(|e| IpcError::internal(format!("cleanup failed: {e}")))
    })
    .await
    .map_err(|e| AttachmentStageError::Storage(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(bytes: &[u8]) -> String {
        BASE64_STANDARD.encode(bytes)
    }

    #[tokio::test]
    async fn stages_valid_png_with_verified_sha256_and_owner_permissions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(STAGING_DIR_NAME);
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-content";
        let expected_sha = format!("{:x}", Sha256::digest(png_bytes));

        let receipt = stage_attachment_in(
            root.clone(),
            StageAttachmentRequest {
                name: "shot.png".to_owned(),
                media_type: "image/png".to_owned(),
                data: b64(png_bytes),
                existing_files: 0,
                existing_turn_bytes: 0,
            },
        )
        .await
        .expect("stage png");

        assert_eq!(receipt.name, "shot.png");
        assert_eq!(receipt.media_type, "image/png");
        assert_eq!(receipt.size_bytes, png_bytes.len() as u64);
        assert_eq!(receipt.sha256, expected_sha);
        assert!(receipt.attachment_id.starts_with("att-"));

        let stored = root.join(&receipt.attachment_id).join("shot.png");
        let read_back = read_staged_attachment(
            root.clone(),
            receipt.attachment_id.clone(),
            "shot.png".to_owned(),
        )
        .await
        .expect("read back");
        assert_eq!(read_back, png_bytes);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
            let file_mode = std::fs::metadata(&stored).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }
    }

    #[tokio::test]
    async fn stages_valid_pdf() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(STAGING_DIR_NAME);
        let pdf_bytes = b"%PDF-1.4 minimal";
        let receipt = stage_attachment_in(
            root,
            StageAttachmentRequest {
                name: "spec.pdf".to_owned(),
                media_type: "application/pdf".to_owned(),
                data: b64(pdf_bytes),
                existing_files: 0,
                existing_turn_bytes: 0,
            },
        )
        .await
        .expect("stage pdf");
        assert_eq!(receipt.media_type, "application/pdf");
        assert_eq!(receipt.size_bytes, pdf_bytes.len() as u64);
    }

    #[tokio::test]
    async fn rejects_oversized_file_and_turn_bounds_with_413() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(STAGING_DIR_NAME);

        let big = vec![b'x'; (ATTACHMENT_MAX_FILE_BYTES + 1) as usize];
        let err = stage_attachment_in(
            root.clone(),
            StageAttachmentRequest {
                name: "huge.txt".to_owned(),
                media_type: "text/plain".to_owned(),
                data: b64(&big),
                existing_files: 0,
                existing_turn_bytes: 0,
            },
        )
        .await
        .expect_err("reject oversized");
        assert_eq!(err.http_status(), 413);
        assert_eq!(err.code(), "PAYLOAD_TOO_LARGE");

        let err_count = stage_attachment_in(
            root.clone(),
            StageAttachmentRequest {
                name: "fifth.txt".to_owned(),
                media_type: "text/plain".to_owned(),
                data: b64(b"hello"),
                existing_files: ATTACHMENT_MAX_FILES_PER_TURN,
                existing_turn_bytes: 0,
            },
        )
        .await
        .expect_err("reject max files per turn");
        assert_eq!(err_count.http_status(), 413);

        let err_turn = stage_attachment_in(
            root,
            StageAttachmentRequest {
                name: "over-turn.txt".to_owned(),
                media_type: "text/plain".to_owned(),
                data: b64(b"hello"),
                existing_files: 1,
                existing_turn_bytes: ATTACHMENT_MAX_TURN_BYTES,
            },
        )
        .await
        .expect_err("reject max turn bytes");
        assert_eq!(err_turn.http_status(), 413);
    }

    #[tokio::test]
    async fn rejects_disallowed_mime_type_with_400() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(STAGING_DIR_NAME);
        for mime in ["image/svg+xml", "text/html", "application/octet-stream", ""] {
            let err = stage_attachment_in(
                root.clone(),
                StageAttachmentRequest {
                    name: "file.bin".to_owned(),
                    media_type: mime.to_owned(),
                    data: b64(b"data"),
                    existing_files: 0,
                    existing_turn_bytes: 0,
                },
            )
            .await
            .expect_err("reject mime");
            assert_eq!(err.http_status(), 400);
        }
    }

    #[tokio::test]
    async fn rejects_path_traversal_names_and_ids() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(STAGING_DIR_NAME);
        for bad_name in [
            "../evil.png",
            "a/b.png",
            "a\\b.png",
            "C:foo.png",
            "..",
            ".",
            "foo..bar.png",
            "",
        ] {
            let err = stage_attachment_in(
                root.clone(),
                StageAttachmentRequest {
                    name: bad_name.to_owned(),
                    media_type: "image/png".to_owned(),
                    data: b64(b"png"),
                    existing_files: 0,
                    existing_turn_bytes: 0,
                },
            )
            .await
            .expect_err(&format!("should reject {bad_name:?}"));
            assert_eq!(err.http_status(), 400);
        }

        assert!(validate_attachment_id("../escape").is_err());
        assert!(validate_attachment_id("a/b").is_err());
    }

    #[tokio::test]
    async fn ttl_cleanup_removes_only_expired_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(STAGING_DIR_NAME);
        let old = stage_attachment_in(
            root.clone(),
            StageAttachmentRequest {
                name: "old.txt".to_owned(),
                media_type: "text/plain".to_owned(),
                data: b64(b"old"),
                existing_files: 0,
                existing_turn_bytes: 0,
            },
        )
        .await
        .expect("stage old");

        tokio::time::sleep(Duration::from_millis(60)).await;

        let fresh = stage_attachment_in(
            root.clone(),
            StageAttachmentRequest {
                name: "fresh.txt".to_owned(),
                media_type: "text/plain".to_owned(),
                data: b64(b"fresh"),
                existing_files: 0,
                existing_turn_bytes: 0,
            },
        )
        .await
        .expect("stage fresh");

        let removed = cleanup_expired(root.clone(), Duration::from_millis(40))
            .await
            .expect("cleanup");
        assert_eq!(removed, 1);
        assert!(!root.join(&old.attachment_id).exists());
        assert!(root.join(&fresh.attachment_id).exists());
    }
}
