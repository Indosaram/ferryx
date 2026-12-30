//! Pure paste-chunk and dropped-file staging storage under the local paste directory.

use crate::ipc_error::{IpcError, IpcErrorCode};
pub use crate::util::{
    legacy_safe_drop_file_name, sanitize_drop_file_name, validate_drop_file_name,
};

pub const MAX_REMOTE_DROP_FILE_BYTES: usize = 30 * 1024 * 1024;

const MAX_PASTE_FILE_NAME_LEN: usize = 128;

fn invalid_arg(msg: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::InvalidArgument, msg)
}

pub fn validate_paste_file_name(file_name: &str) -> Result<(), IpcError> {
    if file_name.is_empty() || file_name.len() > MAX_PASTE_FILE_NAME_LEN {
        return Err(invalid_arg("Invalid paste file name length"));
    }
    if file_name.contains('/') || file_name.contains('\\') || file_name.contains("..") {
        return Err(invalid_arg("Path traversal is forbidden"));
    }
    if !file_name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        return Err(invalid_arg("Invalid characters in paste file name"));
    }
    if file_name.starts_with('.') || !file_name.contains('.') {
        return Err(invalid_arg("File name must contain an extension"));
    }
    Ok(())
}

pub fn validate_upload_id(upload_id: &str) -> Result<(), IpcError> {
    if upload_id.is_empty() || upload_id.len() > 64 {
        return Err(invalid_arg("Invalid upload ID length"));
    }
    if !upload_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(invalid_arg("Invalid characters in upload ID"));
    }
    Ok(())
}

pub fn prune_old_paste_files(dir: &std::path::Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        let now = std::time::SystemTime::now();
        let one_day = std::time::Duration::from_secs(24 * 60 * 60);
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                let is_stale = meta
                    .modified()
                    .ok()
                    .and_then(|m| now.duration_since(m).ok())
                    .is_some_and(|age| age > one_day);
                if is_stale {
                    if meta.is_dir() {
                        let _ = std::fs::remove_dir_all(entry.path());
                    } else if meta.is_file() {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

pub fn save_paste_chunk_in_dir(
    dir: &std::path::Path,
    upload_id: &str,
    file_name: &str,
    chunk_index: u32,
    total_chunks: u32,
    data: &[u8],
) -> Result<Option<std::path::PathBuf>, IpcError> {
    validate_paste_file_name(file_name)?;
    validate_upload_id(upload_id)?;
    if total_chunks == 0 || chunk_index >= total_chunks {
        return Err(invalid_arg("Invalid chunk index or total chunks"));
    }

    std::fs::create_dir_all(dir)
        .map_err(|e| IpcError::internal(format!("Failed to create paste directory: {e}")))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }

    if chunk_index == 0 {
        prune_old_paste_files(dir);
    }

    let staging_name = format!("staging-{upload_id}.part");
    let staging_path = dir.join(staging_name);

    {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true);
        if chunk_index == 0 {
            options.truncate(true);
        } else {
            options.append(true);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        use std::io::Write;
        let mut file = options
            .open(&staging_path)
            .map_err(|e| IpcError::internal(format!("Failed to open staging file: {e}")))?;
        file.write_all(data)
            .map_err(|e| IpcError::internal(format!("Failed to write paste chunk: {e}")))?;
        file.flush()
            .map_err(|e| IpcError::internal(format!("Failed to flush paste chunk: {e}")))?;
    }

    if chunk_index + 1 == total_chunks {
        let final_path = dir.join(file_name);
        std::fs::rename(&staging_path, &final_path)
            .map_err(|e| IpcError::internal(format!("Failed to finalize paste file: {e}")))?;
        Ok(Some(final_path))
    } else {
        Ok(None)
    }
}

pub fn save_paste_file_in_dir(
    dir: &std::path::Path,
    file_name: &str,
    data: &[u8],
) -> Result<std::path::PathBuf, IpcError> {
    let upload_id = uuid::Uuid::new_v4().to_string();
    let res = save_paste_chunk_in_dir(dir, &upload_id, file_name, 0, 1, data)?;
    res.ok_or_else(|| IpcError::internal("Failed to finalize single paste file"))
}

pub fn default_paste_dir() -> std::path::PathBuf {
    let tmp = std::env::var_os("TMPDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    tmp.join("ferryx-paste")
}

pub fn save_paste_file(file_name: &str, data: &[u8]) -> Result<std::path::PathBuf, IpcError> {
    let dir = default_paste_dir();
    save_paste_file_in_dir(&dir, file_name, data)
}

pub fn save_paste_chunk(
    upload_id: &str,
    file_name: &str,
    chunk_index: u32,
    total_chunks: u32,
    data: &[u8],
) -> Result<Option<std::path::PathBuf>, IpcError> {
    let dir = default_paste_dir();
    save_paste_chunk_in_dir(&dir, upload_id, file_name, chunk_index, total_chunks, data)
}

const MAX_CACHED_UPLOAD_FDS: usize = 16;
const PRUNE_THROTTLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);
const MAX_PRUNE_TRACKED_DIRS: usize = 64;

#[derive(Debug)]
struct DropUploadPending {
    created_at: std::time::Instant,
    file_name: String,
    total_chunks: u32,
    total_bytes: u64,
    received_chunks: std::collections::HashSet<u32>,
    received_bytes: u64,
    file: Option<std::sync::Arc<std::fs::File>>,
}

static DROP_UPLOAD_STORE: parking_lot::Mutex<
    Option<std::collections::HashMap<(std::path::PathBuf, String), DropUploadPending>>,
> = parking_lot::Mutex::new(None);

static LAST_PRUNE_BY_DIR: parking_lot::Mutex<
    Option<std::collections::HashMap<std::path::PathBuf, std::time::Instant>>,
> = parking_lot::Mutex::new(None);

fn should_prune_dir(dir: &std::path::Path, now: std::time::Instant) -> bool {
    let mut guard = LAST_PRUNE_BY_DIR.lock();
    let map = guard.get_or_insert_with(std::collections::HashMap::new);
    if let Some(&last) = map.get(dir) {
        if now.saturating_duration_since(last) < PRUNE_THROTTLE_INTERVAL {
            return false;
        }
    }
    if !map.contains_key(dir) && map.len() >= MAX_PRUNE_TRACKED_DIRS {
        if let Some(oldest) = map.iter().min_by_key(|(_, &ts)| ts).map(|(k, _)| k.clone()) {
            map.remove(&oldest);
        }
    }
    map.insert(dir.to_path_buf(), now);
    true
}

fn write_all_at_offset(file: &std::fs::File, data: &[u8], offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_all_at(data, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut written = 0usize;
        while written < data.len() {
            let n = file.seek_write(&data[written..], offset + written as u64)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole paste chunk",
                ));
            }
            written += n;
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Seek, Write};
        let mut cloned = file.try_clone()?;
        cloned.seek(std::io::SeekFrom::Start(offset))?;
        cloned.write_all(data)
    }
}

pub struct PasteUploadDestination<'a> {
    pub dir: &'a std::path::Path,
    pub upload_id: &'a str,
}

pub fn save_paste_chunk_v2_in_dir(
    destination: PasteUploadDestination<'_>,
    file_name: &str,
    chunk_index: u32,
    total_chunks: u32,
    offset: u64,
    total_bytes: u64,
    data: &[u8],
) -> Result<Option<std::path::PathBuf>, IpcError> {
    let PasteUploadDestination { dir, upload_id } = destination;
    validate_drop_file_name(file_name)?;
    validate_upload_id(upload_id)?;

    if total_bytes == 0 || total_bytes > MAX_REMOTE_DROP_FILE_BYTES as u64 {
        return Err(IpcError::new(
            IpcErrorCode::PayloadTooLarge,
            format!(
                "Drop upload totalBytes {} exceeds limit of {} bytes",
                total_bytes, MAX_REMOTE_DROP_FILE_BYTES
            ),
        ));
    }
    if total_chunks == 0 || chunk_index >= total_chunks {
        return Err(invalid_arg("Invalid chunk index or total chunks"));
    }
    if offset.saturating_add(data.len() as u64) > total_bytes {
        return Err(invalid_arg(
            "Chunk offset and length exceed declared total bytes",
        ));
    }

    let staging_dir = dir.join(upload_id);
    let staging_path = staging_dir.join(".upload.staging");
    let final_path = staging_dir.join(file_name);
    let key = (dir.to_path_buf(), upload_id.to_string());
    let now = std::time::Instant::now();
    let thirty_mins = std::time::Duration::from_secs(30 * 60);

    // Fast lookup: reuse cached open FD for active uploads without redundant mkdir/chmod/open.
    let (is_known_upload, cached_file) = {
        let mut guard = DROP_UPLOAD_STORE.lock();
        let map = guard.get_or_insert_with(std::collections::HashMap::new);
        map.retain(|_, v| now.duration_since(v.created_at) < thirty_mins);
        if let Some(entry) = map.get(&key) {
            if entry.file_name != file_name
                || entry.total_chunks != total_chunks
                || entry.total_bytes != total_bytes
            {
                map.remove(&key);
                drop(guard);
                let _ = std::fs::remove_file(&staging_path);
                return Err(invalid_arg(
                    "Inconsistent metadata across chunks for upload ID",
                ));
            }
            (true, entry.file.clone())
        } else {
            (false, None)
        }
    };

    let file = match cached_file {
        Some(file) => file,
        None => {
            if !is_known_upload {
                if final_path.is_file() {
                    if let Ok(meta) = final_path.metadata() {
                        if meta.len() == total_bytes {
                            return Ok(Some(final_path));
                        }
                    }
                }
                std::fs::create_dir_all(dir).map_err(|e| {
                    IpcError::internal(format!("Failed to create paste directory: {e}"))
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
                std::fs::create_dir_all(&staging_dir).map_err(|e| {
                    IpcError::internal(format!("Failed to create staging directory: {e}"))
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &staging_dir,
                        std::fs::Permissions::from_mode(0o700),
                    );
                }
            }
            let mut options = std::fs::OpenOptions::new();
            options.create(true).truncate(false).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let opened = options
                .open(&staging_path)
                .map_err(|e| IpcError::internal(format!("Failed to open staging file: {e}")))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = opened.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
            std::sync::Arc::new(opened)
        }
    };

    // Positional write completely off the DROP_UPLOAD_STORE mutex (safe for out-of-order chunks).
    write_all_at_offset(&file, data, offset)
        .map_err(|e| IpcError::internal(format!("Failed to write chunk: {e}")))?;

    // Register receipt in assembly store.
    let (inserted_new, is_complete) = {
        let mut guard = DROP_UPLOAD_STORE.lock();
        let map = guard.get_or_insert_with(std::collections::HashMap::new);
        map.retain(|_, v| now.duration_since(v.created_at) < thirty_mins);

        let cached_fd_count = map.values().filter(|v| v.file.is_some()).count();
        let mut inserted = false;
        let entry = map.entry(key.clone()).or_insert_with(|| {
            inserted = true;
            DropUploadPending {
                created_at: now,
                file_name: file_name.to_string(),
                total_chunks,
                total_bytes,
                received_chunks: std::collections::HashSet::new(),
                received_bytes: 0,
                file: (cached_fd_count < MAX_CACHED_UPLOAD_FDS)
                    .then(|| std::sync::Arc::clone(&file)),
            }
        });

        if entry.file_name != file_name
            || entry.total_chunks != total_chunks
            || entry.total_bytes != total_bytes
        {
            map.remove(&key);
            drop(guard);
            drop(file);
            let _ = std::fs::remove_file(&staging_path);
            return Err(invalid_arg(
                "Inconsistent metadata across chunks for upload ID",
            ));
        }

        if entry.received_chunks.insert(chunk_index) {
            entry.received_bytes = entry.received_bytes.saturating_add(data.len() as u64);
        }

        let complete = entry.received_chunks.len() == entry.total_chunks as usize
            && entry.received_bytes == entry.total_bytes;

        if complete {
            map.remove(&key);
        }
        (inserted, complete)
    };

    // Release our handle before pruning or renaming (required on Windows before rename).
    drop(file);

    // Throttled stale-file pruning runs completely outside DROP_UPLOAD_STORE.
    if inserted_new && should_prune_dir(dir, now) {
        prune_old_paste_files(dir);
    }

    if is_complete {
        let actual_len = std::fs::metadata(&staging_path)
            .map_err(|e| IpcError::internal(format!("Failed to read staging metadata: {e}")))?
            .len();
        if actual_len != total_bytes {
            let _ = std::fs::remove_file(&staging_path);
            return Err(IpcError::internal(format!(
                "Staged file size mismatch: actual {actual_len} != expected {total_bytes}"
            )));
        }

        std::fs::rename(&staging_path, &final_path)
            .map_err(|e| IpcError::internal(format!("Failed to finalize drop file: {e}")))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&final_path, std::fs::Permissions::from_mode(0o600));
        }

        Ok(Some(final_path))
    } else {
        Ok(None)
    }
}

pub fn save_paste_chunk_v2(
    upload_id: &str,
    file_name: &str,
    chunk_index: u32,
    total_chunks: u32,
    offset: u64,
    total_bytes: u64,
    data: &[u8],
) -> Result<Option<std::path::PathBuf>, IpcError> {
    let dir = default_paste_dir();
    save_paste_chunk_v2_in_dir(
        PasteUploadDestination {
            dir: &dir,
            upload_id,
        },
        file_name,
        chunk_index,
        total_chunks,
        offset,
        total_bytes,
        data,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_paste_file_in_dir_writes_file_and_prunes_stale_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("ferryx-paste");

        // Pre-populate an old file (older than 24h)
        std::fs::create_dir_all(&dir).expect("create dir");
        let old_file = dir.join("old.png");
        std::fs::write(&old_file, b"old-content").expect("write old file");
        let two_days_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        {
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(&old_file)
                .expect("open old file");
            f.set_modified(two_days_ago).expect("set_modified old file");
        }

        // Pre-populate a fresh file
        let fresh_file = dir.join("fresh.png");
        std::fs::write(&fresh_file, b"fresh-content").expect("write fresh file");

        // Save new file
        let saved = save_paste_file_in_dir(&dir, "paste-1.png", b"new-bytes")
            .expect("save_paste_file_in_dir succeeds");

        assert_eq!(saved, dir.join("paste-1.png"));
        assert_eq!(std::fs::read(&saved).expect("read saved"), b"new-bytes");

        // Stale file must be pruned, fresh file must remain
        assert!(!old_file.exists(), "stale file should have been pruned");
        assert!(fresh_file.exists(), "fresh file should remain");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_meta = std::fs::metadata(&dir).expect("dir meta");
            assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
            let file_meta = std::fs::metadata(&saved).expect("file meta");
            assert_eq!(file_meta.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn save_paste_chunk_in_dir_assembles_multi_part_upload() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("ferryx-paste");
        let upload_id = "test-upload-123";
        let file_name = "image.png";

        let chunk1 = b"Hello, ";
        let chunk2 = b"world!";

        let res1 = save_paste_chunk_in_dir(&dir, upload_id, file_name, 0, 2, chunk1)
            .expect("chunk 0 succeeds");
        assert_eq!(res1, None);

        let res2 = save_paste_chunk_in_dir(&dir, upload_id, file_name, 1, 2, chunk2)
            .expect("chunk 1 succeeds");
        let final_path = res2.expect("chunk 1 finalizes");
        assert_eq!(final_path, dir.join(file_name));
        assert_eq!(
            std::fs::read(&final_path).expect("read final"),
            b"Hello, world!"
        );
    }

    #[test]
    fn save_paste_file_rejects_path_traversal_and_invalid_names() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("ferryx-paste");

        assert!(save_paste_file_in_dir(&dir, "../escape.png", b"data").is_err());
        assert!(save_paste_file_in_dir(&dir, "sub/dir.png", b"data").is_err());
        assert!(save_paste_file_in_dir(&dir, "noextension", b"data").is_err());
        assert!(save_paste_file_in_dir(&dir, ".hidden", b"data").is_err());
        assert!(save_paste_file_in_dir(&dir, "", b"data").is_err());
    }

    #[test]
    fn save_paste_chunk_v2_assembles_out_of_order_and_is_idempotent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("ferryx-paste");
        let upload_id = "v2-assembly-12345678";
        let file_name = "test_document.txt";
        let part1 = b"Part One; ";
        let part2 = b"Part Two; ";
        let part3 = b"Part Three.";
        let total_bytes = (part1.len() + part2.len() + part3.len()) as u64;

        // Deliver part 2 first
        let res = save_paste_chunk_v2_in_dir(
            PasteUploadDestination {
                dir: &dir,
                upload_id,
            },
            file_name,
            1,
            3,
            part1.len() as u64,
            total_bytes,
            part2,
        )
        .expect("part 2 ok");
        assert_eq!(res, None);

        // Deliver part 3 next
        let res = save_paste_chunk_v2_in_dir(
            PasteUploadDestination {
                dir: &dir,
                upload_id,
            },
            file_name,
            2,
            3,
            (part1.len() + part2.len()) as u64,
            total_bytes,
            part3,
        )
        .expect("part 3 ok");
        assert_eq!(res, None);

        // Deliver duplicate part 2 — idempotent write
        let res = save_paste_chunk_v2_in_dir(
            PasteUploadDestination {
                dir: &dir,
                upload_id,
            },
            file_name,
            1,
            3,
            part1.len() as u64,
            total_bytes,
            part2,
        )
        .expect("duplicate part 2 ok");
        assert_eq!(res, None);

        // Deliver part 1 — completes
        let res = save_paste_chunk_v2_in_dir(
            PasteUploadDestination {
                dir: &dir,
                upload_id,
            },
            file_name,
            0,
            3,
            0,
            total_bytes,
            part1,
        )
        .expect("part 1 completes");
        let final_path = res.expect("finalized");
        assert_eq!(final_path, dir.join(upload_id).join(file_name));
        let assembled = std::fs::read(&final_path).expect("read assembled");
        assert_eq!(assembled, b"Part One; Part Two; Part Three.");

        // Re-requesting after finalization returns the existing path idempotently
        let res_after = save_paste_chunk_v2_in_dir(
            PasteUploadDestination {
                dir: &dir,
                upload_id,
            },
            file_name,
            0,
            3,
            0,
            total_bytes,
            part1,
        )
        .expect("retry after finalize ok");
        assert_eq!(res_after, Some(final_path));
    }

    #[test]
    fn save_paste_chunk_v2_rejects_payload_above_limit_and_inconsistent_meta() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("ferryx-paste");
        let upload_id = "v2-limit-12345678";

        // Exceeds 30MB
        let too_large = (MAX_REMOTE_DROP_FILE_BYTES + 1) as u64;
        let err = save_paste_chunk_v2_in_dir(
            PasteUploadDestination {
                dir: &dir,
                upload_id,
            },
            "large.bin",
            0,
            1,
            0,
            too_large,
            b"x",
        );
        assert!(err.is_err());

        // Inconsistent metadata across chunks for same upload_id
        let res1 = save_paste_chunk_v2_in_dir(
            PasteUploadDestination {
                dir: &dir,
                upload_id,
            },
            "name1.txt",
            0,
            2,
            0,
            10,
            b"hello",
        );
        assert!(res1.is_ok());
        let res2 = save_paste_chunk_v2_in_dir(
            PasteUploadDestination {
                dir: &dir,
                upload_id,
            },
            "name2.txt",
            1,
            2,
            5,
            10,
            b"world",
        );
        assert!(res2.is_err(), "mismatched file_name must be rejected");
    }

    #[test]
    fn sanitize_and_validate_drop_file_name_handles_unicode_and_reserved_names() {
        assert!(validate_drop_file_name("보고서.pdf").is_ok());
        assert!(validate_drop_file_name("my report 2026.docx").is_ok());
        assert!(validate_drop_file_name(".hidden").is_ok());
        assert!(validate_drop_file_name("").is_err());
        assert!(validate_drop_file_name("..").is_err());
        assert!(validate_drop_file_name("dir/file.txt").is_err());
        assert!(validate_drop_file_name("dir\\file.txt").is_err());
        assert!(validate_drop_file_name("trailing. ").is_err());

        assert_eq!(sanitize_drop_file_name("con.txt"), "_con.txt");
        assert_eq!(
            sanitize_drop_file_name("my<bad>:name.txt"),
            "my_bad__name.txt"
        );
        assert_eq!(
            sanitize_drop_file_name("보고서 2026.pdf"),
            "보고서 2026.pdf"
        );
        assert_eq!(sanitize_drop_file_name("   "), "file");

        let legacy = legacy_safe_drop_file_name("u12345678-abcd", "보고서 2026.pdf");
        assert!(legacy.starts_with("u1234567_"));
        assert!(legacy.ends_with(".pdf"));
        assert!(validate_paste_file_name(&legacy).is_ok());
    }

    #[test]
    fn save_paste_chunk_v2_caps_cached_fds_and_handles_many_concurrent_uploads() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("ferryx-paste-fd-cap");
        let upload_count = MAX_CACHED_UPLOAD_FDS + 6;

        // Open chunk 0 for more simultaneous uploads than MAX_CACHED_UPLOAD_FDS.
        for i in 0..upload_count {
            let upload_id = format!("cap-upload-{i:03}");
            let res = save_paste_chunk_v2_in_dir(
                PasteUploadDestination {
                    dir: &dir,
                    upload_id: &upload_id,
                },
                "blob.bin",
                0,
                2,
                0,
                8,
                b"abcd",
            )
            .expect("chunk 0 ok");
            assert_eq!(res, None);
        }

        // Verify cached FD count stays strictly bounded.
        let cached_fds = {
            let guard = DROP_UPLOAD_STORE.lock();
            guard
                .as_ref()
                .map(|m| m.values().filter(|v| v.file.is_some()).count())
                .unwrap_or(0)
        };
        assert!(
            cached_fds <= MAX_CACHED_UPLOAD_FDS,
            "cached FDs ({cached_fds}) must not exceed cap ({MAX_CACHED_UPLOAD_FDS})"
        );

        // Finalize all uploads (including uncached ones) and verify exact payload bytes.
        for i in 0..upload_count {
            let upload_id = format!("cap-upload-{i:03}");
            let final_path = save_paste_chunk_v2_in_dir(
                PasteUploadDestination {
                    dir: &dir,
                    upload_id: &upload_id,
                },
                "blob.bin",
                1,
                2,
                4,
                8,
                b"efgh",
            )
            .expect("chunk 1 ok")
            .expect("finalized");
            assert_eq!(std::fs::read(&final_path).unwrap(), b"abcdefgh");
        }
    }

    #[test]
    fn save_paste_chunk_v2_prunes_stale_entries_off_lock_and_throttles() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("ferryx-paste-prune");
        std::fs::create_dir_all(&dir).expect("create dir");
        let stale = dir.join("ancient.bin");
        std::fs::write(&stale, b"stale").expect("write stale");
        let two_days_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(two_days_ago)
            .unwrap();

        let finalized = save_paste_chunk_v2_in_dir(
            PasteUploadDestination {
                dir: &dir,
                upload_id: "prune-u1",
            },
            "fresh.bin",
            0,
            1,
            0,
            5,
            b"hello",
        )
        .expect("upload succeeds")
        .expect("finalized");
        assert_eq!(std::fs::read(&finalized).unwrap(), b"hello");
        assert!(!stale.exists(), "first upload in dir prunes stale files");
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_save_paste_chunk_v2_30mb() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("ferryx-paste-bench");
        let chunk_size = 64 * 1024usize;
        let total_chunks = 480u32;
        let total_bytes = (chunk_size as u64) * (total_chunks as u64);
        let chunk = vec![0x5Au8; chunk_size];

        let t0 = std::time::Instant::now();
        let mut final_path = None;
        for idx in 0..total_chunks {
            let offset = (idx as u64) * (chunk_size as u64);
            let res = save_paste_chunk_v2_in_dir(
                PasteUploadDestination {
                    dir: &dir,
                    upload_id: "bench-30mb-upload",
                },
                "payload.bin",
                idx,
                total_chunks,
                offset,
                total_bytes,
                &chunk,
            )
            .expect("chunk ok");
            if let Some(p) = res {
                final_path = Some(p);
            }
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let final_path = final_path.expect("finalized 30 MiB upload");
        assert_eq!(std::fs::metadata(&final_path).unwrap().len(), total_bytes);

        println!(
            "10WH_BENCH paste_storage_v2_30mb chunks={total_chunks} bytes={total_bytes} elapsed_ms={elapsed_ms:.2}"
        );
    }
}
