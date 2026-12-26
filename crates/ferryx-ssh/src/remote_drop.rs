//! Tauri-free dropped-file validation, cancellation tracking, path platform detection, and
//! SSH drop upload orchestration (`ipc::remote_drop` core).

use crate::operations;
use crate::projects;
use crate::runtime::{self, RemotePlatform};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::paste_storage::{
    sanitize_drop_file_name, validate_upload_id, MAX_REMOTE_DROP_FILE_BYTES,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DropUploadProgress {
    pub upload_id: String,
    pub file_index: usize,
    pub total_files: usize,
    pub file_sent_bytes: u64,
    pub file_total_bytes: u64,
    pub aggregate_sent_bytes: u64,
    pub aggregate_total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDroppedFile {
    pub local_path: String,
    pub remote_path: String,
    pub byte_length: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDropUploadResult {
    pub platform: String,
    pub files: Vec<RemoteDroppedFile>,
}

/// Race-free cancellation token built over `tokio::sync::watch`.
#[derive(Clone)]
pub struct DropCancelToken {
    tx: tokio::sync::watch::Sender<bool>,
}

impl Default for DropCancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl DropCancelToken {
    pub fn new() -> Self {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        Self { tx }
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        let already_cancelled = *rx.borrow_and_update();
        if already_cancelled {
            return;
        }
        let _ = rx.wait_for(|&cancelled| cancelled).await;
    }
}

static ACTIVE_UPLOADS: Mutex<Option<HashMap<String, DropCancelToken>>> = Mutex::new(None);

pub fn cancel_drop_upload(upload_id: &str) -> bool {
    let mut guard = ACTIVE_UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref mut map) = *guard {
        if let Some(token) = map.remove(upload_id) {
            token.cancel();
            return true;
        }
    }
    false
}

pub fn register_upload_token(upload_id: &str) -> (DropCancelToken, UploadGuard) {
    let token = DropCancelToken::new();
    let mut guard = ACTIVE_UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    map.insert(upload_id.to_string(), token.clone());
    (
        token,
        UploadGuard {
            upload_id: upload_id.to_string(),
        },
    )
}

pub struct UploadGuard {
    upload_id: String,
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        let mut guard = ACTIVE_UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut map) = *guard {
            map.remove(&self.upload_id);
        }
    }
}

pub struct ValidatedFile {
    pub local_path: String,
    pub file_name: String,
    pub size: u64,
}

pub fn is_windows_style_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    let drive_rooted = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    drive_rooted || path.starts_with("\\\\")
}

/// The pasted path is interpreted by the remote shell, so its quoting style has to follow
/// the host that produced it. A paired host is normally POSIX, but a Windows host returns a
/// drive- or UNC-rooted temp path; derive the style from the path the host actually sent.
pub fn platform_for_remote_files(files: &[RemoteDroppedFile]) -> String {
    files
        .first()
        .map(|file| {
            if is_windows_style_path(&file.remote_path) {
                "windows"
            } else {
                "posix"
            }
        })
        .unwrap_or("posix")
        .to_string()
}

pub fn upload_cancelled_error() -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom("UPLOAD_CANCELLED".into()),
        "Upload was cancelled",
    )
}

pub async fn read_dropped_file_bytes(local_path: String) -> Result<Vec<u8>, IpcError> {
    run_blocking(move || {
        std::fs::read(&local_path)
            .map_err(|e| IpcError::new(IpcErrorCode::IoError, format!("Read failed: {e}")))
    })
    .await
}

pub fn prevalidate_dropped_paths(paths: &[String]) -> Result<(Vec<ValidatedFile>, u64), IpcError> {
    if paths.is_empty() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "No files were dropped",
        ));
    }
    if paths.len() > 32 {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "At most 32 files can be dropped at once",
        ));
    }

    let mut validated = Vec::with_capacity(paths.len());
    let mut aggregate_total = 0u64;

    for path_str in paths {
        let path = Path::new(path_str);
        if !path.exists() {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("Dropped file not found: {path_str}"),
            ));
        }
        let meta = std::fs::metadata(path).map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Failed to read metadata for {path_str}: {e}"),
            )
        })?;

        if meta.is_dir() {
            return Err(IpcError::new(
                IpcErrorCode::Unsupported,
                format!("Folder uploads are not supported: {path_str}"),
            )
            .with_details(serde_json::json!({ "reason": "directoryNotSupported" })));
        }

        let size = meta.len();
        if size == 0 {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("Refusing to upload empty file: {path_str}"),
            ));
        }
        if size > MAX_REMOTE_DROP_FILE_BYTES as u64 {
            return Err(IpcError::new(
                IpcErrorCode::PayloadTooLarge,
                format!(
                    "File {path_str} is {} MiB, exceeding the 30 MiB remote drop limit",
                    size / (1024 * 1024)
                ),
            ));
        }

        aggregate_total = aggregate_total.saturating_add(size);
        if aggregate_total > MAX_REMOTE_DROP_FILE_BYTES as u64 {
            return Err(IpcError::new(
                IpcErrorCode::PayloadTooLarge,
                format!(
                    "Total dropped files size exceeds the 30 MiB limit (requested {} MiB)",
                    aggregate_total / (1024 * 1024)
                ),
            ));
        }

        let raw_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
        let file_name = sanitize_drop_file_name(raw_name);

        validated.push(ValidatedFile {
            local_path: path_str.clone(),
            file_name,
            size,
        });
    }

    Ok((validated, aggregate_total))
}

/// Validates `upload_id` and `paths`, registers a cancellation token, and runs `upload`
/// concurrently with cancellation. Returns `Ok(None)` when cancelled.
pub async fn run_cancellable_drop_upload<F, Fut>(
    upload_id: &str,
    paths: Vec<String>,
    upload: F,
) -> Result<Option<RemoteDropUploadResult>, IpcError>
where
    F: FnOnce(Vec<ValidatedFile>, u64, DropCancelToken) -> Fut,
    Fut: Future<Output = Result<RemoteDropUploadResult, IpcError>>,
{
    validate_upload_id(upload_id)?;

    let (validated, aggregate_total) =
        run_blocking(move || prevalidate_dropped_paths(&paths)).await?;

    let (cancel_token, _guard) = register_upload_token(upload_id);

    tokio::select! {
        _ = cancel_token.cancelled() => {
            Ok(None)
        }
        result = upload(validated, aggregate_total, cancel_token.clone()) => {
            match result {
                Ok(res) => Ok(Some(res)),
                Err(e) => {
                    if cancel_token.is_cancelled() {
                        Ok(None)
                    } else {
                        Err(e)
                    }
                }
            }
        }
    }
}

/// Uploads pre-validated dropped files to an `ssh:` workspace, reporting per-file progress via
/// `on_progress`.
#[allow(clippy::too_many_arguments)]
pub async fn upload_ssh_dropped_files<F>(
    store: PathBuf,
    workspace_id: String,
    upload_id: String,
    files: Vec<ValidatedFile>,
    aggregate_total: u64,
    cancel_token: DropCancelToken,
    mut on_progress: F,
) -> Result<RemoteDropUploadResult, IpcError>
where
    F: FnMut(DropUploadProgress),
{
    let total_files = files.len();
    let mut uploaded_files = Vec::with_capacity(total_files);
    let mut aggregate_sent = 0u64;

    let id = workspace_id.clone();
    let (project, host) = run_blocking(move || projects::resolve(&store, &id)).await?;
    let environment = runtime::detect_for(&host, project.platform).await?;
    let platform_str = match environment.platform {
        RemotePlatform::Posix => "posix",
        RemotePlatform::Windows => "windows",
    }
    .to_string();

    for (idx, item) in files.into_iter().enumerate() {
        if cancel_token.is_cancelled() {
            return Err(upload_cancelled_error());
        }

        let bytes = read_dropped_file_bytes(item.local_path.clone()).await?;
        let file_size = bytes.len() as u64;
        let sub_upload_id = format!("{upload_id}-{idx}");

        on_progress(DropUploadProgress {
            upload_id: upload_id.clone(),
            file_index: idx,
            total_files,
            file_sent_bytes: 0,
            file_total_bytes: file_size,
            aggregate_sent_bytes: aggregate_sent,
            aggregate_total_bytes: aggregate_total,
        });

        let remote_path = operations::upload_dropped(
            &host,
            &environment,
            &sub_upload_id,
            &item.file_name,
            bytes,
        )
        .await?;

        aggregate_sent += file_size;

        on_progress(DropUploadProgress {
            upload_id: upload_id.clone(),
            file_index: idx,
            total_files,
            file_sent_bytes: file_size,
            file_total_bytes: file_size,
            aggregate_sent_bytes: aggregate_sent,
            aggregate_total_bytes: aggregate_total,
        });

        uploaded_files.push(RemoteDroppedFile {
            local_path: item.local_path,
            remote_path,
            byte_length: file_size as usize,
        });
    }

    Ok(RemoteDropUploadResult {
        platform: platform_str,
        files: uploaded_files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir_with_files(files: &[(&str, usize)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, len) in files {
            std::fs::write(dir.path().join(name), vec![b'x'; *len]).unwrap();
        }
        dir
    }

    #[test]
    fn windows_style_detection_follows_the_remote_shell() {
        assert!(is_windows_style_path(
            "C:\\Users\\dev\\AppData\\Local\\Temp\\ferryx-paste\\u1\\a.txt"
        ));
        assert!(is_windows_style_path(
            "C:/Users/dev/Temp/ferryx-paste/u1/a.txt"
        ));
        assert!(is_windows_style_path(
            "\\\\server\\share\\ferryx-paste\\u1\\a.txt"
        ));
        assert!(!is_windows_style_path("/tmp/ferryx-paste/u1/a.txt"));
        assert!(!is_windows_style_path("relative/ferryx-paste/a.txt"));
    }

    #[test]
    fn prevalidation_rejects_empty_files_before_any_upload() {
        let dir = temp_dir_with_files(&[("empty.bin", 0)]);
        let path = dir.path().join("empty.bin").to_string_lossy().into_owned();
        let err = prevalidate_dropped_paths(&[path])
            .err()
            .expect("empty files must be refused");
        assert_eq!(err.code, IpcErrorCode::InvalidArgument);
    }

    #[test]
    fn prevalidation_enforces_the_30_mib_per_file_cap() {
        let limit = MAX_REMOTE_DROP_FILE_BYTES;
        let dir = tempfile::tempdir().unwrap();
        let oversized = dir.path().join("huge.bin");
        let file = std::fs::File::create(&oversized).unwrap();
        file.set_len(limit as u64 + 1).unwrap();
        drop(file);

        let err = prevalidate_dropped_paths(&[oversized.to_string_lossy().into_owned()])
            .err()
            .expect("oversized files must be refused");
        assert_eq!(err.code, IpcErrorCode::PayloadTooLarge);
    }

    #[test]
    fn prevalidation_enforces_the_aggregate_30_mib_cap_across_files() {
        let half = (MAX_REMOTE_DROP_FILE_BYTES / 2) + 1;
        let dir = temp_dir_with_files(&[("a.bin", half), ("b.bin", half)]);
        let paths = vec![
            dir.path().join("a.bin").to_string_lossy().into_owned(),
            dir.path().join("b.bin").to_string_lossy().into_owned(),
        ];

        let err = prevalidate_dropped_paths(&paths)
            .err()
            .expect("an over-budget batch must be refused");
        assert_eq!(err.code, IpcErrorCode::PayloadTooLarge);
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("reason")),
            None,
            "aggregate rejection must not be reported as a per-file directory rejection"
        );
    }

    #[test]
    fn prevalidation_rejects_directories_with_a_typed_reason() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("folder");
        std::fs::create_dir(&nested).unwrap();

        let err = prevalidate_dropped_paths(&[nested.to_string_lossy().into_owned()])
            .err()
            .expect("directories must be refused");
        assert_eq!(err.code, IpcErrorCode::Unsupported);
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str()),
            Some("directoryNotSupported")
        );
    }

    #[test]
    fn prevalidation_reports_missing_paths_and_accepts_valid_files() {
        let missing = prevalidate_dropped_paths(&["/definitely/not/here.bin".to_string()])
            .err()
            .expect("missing paths must be refused");
        assert_eq!(missing.code, IpcErrorCode::InvalidArgument);

        let dir = temp_dir_with_files(&[("ok.bin", 4)]);
        let path = dir.path().join("ok.bin").to_string_lossy().into_owned();
        let (validated, total) = prevalidate_dropped_paths(&[path]).unwrap();
        assert_eq!(validated.len(), 1);
        assert_eq!(validated[0].file_name, "ok.bin");
        assert_eq!(total, 4);
    }

    #[test]
    fn sanitized_drop_names_keep_readable_names_and_strip_separators() {
        assert_eq!(
            sanitize_drop_file_name("report final (1).pdf"),
            "report final (1).pdf"
        );
        assert!(!sanitize_drop_file_name("../../etc/passwd").contains('/'));
    }

    #[tokio::test]
    async fn cancel_drop_upload_notifies_registered_token() {
        let upload_id = format!("test-cancel-{}", uuid::Uuid::new_v4());
        let (token, _guard) = register_upload_token(&upload_id);
        assert!(!token.is_cancelled());
        assert!(cancel_drop_upload(&upload_id));
        assert!(token.is_cancelled());
        token.cancelled().await;
        assert!(!cancel_drop_upload(&upload_id));
    }
}
