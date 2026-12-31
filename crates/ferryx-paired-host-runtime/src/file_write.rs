//! Paired-host file write: one regular file at a caller-chosen path.
//!
//! Each chunk is at most 32 KiB raw so the base64 JSON body stays under the relay's
//! 64 KiB forwarded-body cap. A retried chunk overwrites the same offset. The chunk
//! that finishes the declared length renames a staging file over the destination and
//! leaves a receipt in the daemon's runtime directory, never in the user's directory, so a
//! retried final chunk whose staging file is gone can be answered.
use base64::Engine as _;
pub use ferryx_daemon_client::paired_host::file_write::PAIRED_FILE_WRITE_CAPABILITY;
use ferryx_daemon_client::remote::machine_protocol as m;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Advertised by a local daemon whose protocol carries [crate::client::Operation::FileWrite].
pub const PAIRED_FILE_WRITE_PROXY_CAPABILITY: &str = "pairedFileWriteProxyV1";

const STALE_STAGING: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostWriteError {
    InvalidRequest,
    InvalidPath,
    NotFound,
    NotRegularFile,
    TooLarge,
    Denied,
    Unavailable,
    StagingLost,
}

impl HostWriteError {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "INVALID_REQUEST",
            Self::InvalidPath => "INVALID_PATH",
            Self::NotFound => "NOT_FOUND",
            Self::NotRegularFile => "UNSUPPORTED_PATH",
            Self::TooLarge => "PAYLOAD_TOO_LARGE",
            Self::Denied => "PERMISSION_DENIED",
            Self::Unavailable => "MACHINE_SERVICE_UNAVAILABLE",
            Self::StagingLost => "STAGING_LOST",
        }
    }
    pub fn status(self) -> u16 {
        match self {
            Self::InvalidRequest | Self::InvalidPath | Self::NotRegularFile => 400,
            Self::NotFound | Self::StagingLost => 404,
            Self::TooLarge => 413,
            Self::Denied => 403,
            Self::Unavailable => 503,
        }
    }
}

fn io_error(error: std::io::Error) -> HostWriteError {
    match error.kind() {
        std::io::ErrorKind::NotFound => HostWriteError::NotFound,
        std::io::ErrorKind::PermissionDenied => HostWriteError::Denied,
        _ => HostWriteError::Unavailable,
    }
}

fn staging_name(upload_id: &str, suffix: &str) -> String {
    format!(".{upload_id}.ferryx-{suffix}")
}

/// True for a staging name this module writes (`.<uuid>.ferryx-partial` or `.<uuid>.ferryx-ok`).
///
/// Receipts are no longer written beside the destination, but one an older build left there is
/// still recognised so it stays hidden and is swept.
pub(super) fn is_staging_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.') else {
        return false;
    };
    ["partial", "ok"].iter().any(|suffix| {
        rest.strip_suffix(&format!(".ferryx-{suffix}"))
            .is_some_and(m::is_hyphenated_uuid)
    })
}

/// Where publish receipts live: the daemon's own runtime directory, outside every user path.
#[cfg(not(any(test, feature = "test-support")))]
fn receipt_dir() -> PathBuf {
    ferryx_foundation::runtime_paths::get_runtime_dir().join("file-write-receipts")
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// A test thread's own receipt directory, so parallel tests never share upload ids.
    static TEST_RECEIPT_DIR: PathBuf =
        std::env::temp_dir().join(format!("ferryx-write-receipts-{}", uuid::Uuid::new_v4()));
}

#[cfg(any(test, feature = "test-support"))]
fn receipt_dir() -> PathBuf {
    TEST_RECEIPT_DIR.with(Clone::clone)
}

/// True for a receipt name this module writes (`<uuid>.ok`).
fn is_receipt_name(name: &str) -> bool {
    name.strip_suffix(".ok").is_some_and(m::is_hyphenated_uuid)
}

/// Writes one chunk. Call only on a blocking worker.
pub fn serve_host_write(
    request: &m::FileWriteRequest,
    home: Option<&Path>,
) -> Result<m::FileWriteResult, HostWriteError> {
    if !m::is_hyphenated_uuid(&request.upload_id) || !m::is_hyphenated_uuid(&request.request_id) {
        return Err(HostWriteError::InvalidRequest);
    }
    if !super::file_read::is_home_or_absolute(&request.path) {
        return Err(HostWriteError::InvalidPath);
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(request.data.trim())
        .map_err(|_| HostWriteError::InvalidRequest)?;
    if bytes.len() > m::FILE_WRITE_CHUNK_MAX_BYTES as usize {
        return Err(HostWriteError::TooLarge);
    }
    let end = request
        .offset
        .checked_add(bytes.len() as u64)
        .ok_or(HostWriteError::InvalidRequest)?;
    if end > request.total_bytes || (request.total_bytes == 0 && !bytes.is_empty()) {
        return Err(HostWriteError::InvalidRequest);
    }
    let resolved = super::file_read::resolve_host_path(&request.path, None, home, None)
        .map_err(|_| HostWriteError::InvalidPath)?;
    let parent = resolved.parent().ok_or(HostWriteError::InvalidPath)?;
    // Follow a symlink in the parent, the way scp opens the destination directory.
    // The final component is still refused when it is itself a symlink.
    let parent_meta = std::fs::metadata(parent).map_err(io_error)?;
    if !parent_meta.is_dir() {
        return Err(HostWriteError::NotFound);
    }
    if request.offset == 0 {
        sweep_stale(parent);
    }
    refuse_existing_destination(&resolved)?;
    let partial = parent.join(staging_name(&request.upload_id, "partial"));
    let receipts = receipt_dir();
    let receipt = receipts.join(format!("{}.ok", request.upload_id));
    // A completing chunk with a non-zero offset is a later page. If its staging file is
    // already gone, the publish either finished (receipt) or was lost.
    if completing(request, &bytes) && request.offset > 0 && !partial.exists() {
        if receipt_matches(&receipt, request.total_bytes, &resolved)
            && dest_len(&resolved)? == Some(request.total_bytes)
        {
            return Ok(done(&resolved, request.offset));
        }
        return Err(HostWriteError::StagingLost);
    }
    let is_complete = completing(request, &bytes);
    write_at(&partial, request.offset, &bytes, is_complete)?;
    if !is_complete {
        return Ok(m::FileWriteResult {
            path: resolved.to_string_lossy().into_owned(),
            offset: request.offset,
            complete: false,
        });
    }
    let written = std::fs::symlink_metadata(&partial).map_err(io_error)?.len();
    if written != request.total_bytes {
        return Err(HostWriteError::InvalidRequest);
    }
    keep_destination_mode(&resolved, &partial)?;
    replace_file(&partial, &resolved)?;
    std::fs::create_dir_all(&receipts).map_err(io_error)?;
    remove_stale(&receipts, is_receipt_name);
    std::fs::write(&receipt, receipt_body(request.total_bytes, &resolved)).map_err(io_error)?;
    Ok(done(&resolved, request.offset))
}

fn completing(request: &m::FileWriteRequest, bytes: &[u8]) -> bool {
    request.offset + bytes.len() as u64 == request.total_bytes
}

fn done(path: &Path, offset: u64) -> m::FileWriteResult {
    m::FileWriteResult {
        path: path.to_string_lossy().into_owned(),
        offset,
        complete: true,
    }
}

fn dest_len(path: &Path) -> Result<Option<u64>, HostWriteError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(meta.len())),
        Ok(_) => Err(HostWriteError::NotRegularFile),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(error)),
    }
}

/// A receipt names the length and the destination it published, so it answers only a retry of
/// that very upload.
fn receipt_body(total: u64, destination: &Path) -> String {
    format!("{total}\n{}", destination.to_string_lossy())
}

fn receipt_matches(path: &Path, total: u64, destination: &Path) -> bool {
    let expected = receipt_body(total, destination);
    std::fs::read_to_string(path).ok().as_deref() == Some(expected.as_str())
}

fn refuse_existing_destination(path: &Path) -> Result<(), HostWriteError> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
        Ok(meta) if meta.file_type().is_symlink() || meta.is_dir() || !meta.is_file() => {
            Err(HostWriteError::NotRegularFile)
        }
        Ok(_) => Ok(()),
    }
}

fn write_at(path: &Path, offset: u64, bytes: &[u8], sync: bool) -> Result<(), HostWriteError> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(HostWriteError::NotRegularFile);
        }
    }
    let mut file = open_partial(path)?;
    // Never truncated: a fresh staging file starts empty, and a re-sent chunk 0 that arrives
    // after later chunks must only overwrite its own bytes, not cut theirs off.
    file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
    file.write_all(bytes).map_err(io_error)?;
    // Only fsync once on the completing chunk right before atomic rename; a crash mid-upload
    // discards the staging file and leaves the destination untouched.
    if sync {
        file.sync_all().map_err(io_error)?;
    }
    Ok(())
}

fn open_partial(path: &Path) -> Result<std::fs::File, HostWriteError> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path).map_err(io_error)
}

fn replace_file(from: &Path, to: &Path) -> Result<(), HostWriteError> {
    // Replaces an existing file on every target (Windows: MoveFileExW REPLACE_EXISTING).
    std::fs::rename(from, to).map_err(io_error)
}

/// Gives the staging file the permission bits of the file it replaces, so publishing over an
/// executable or a private file keeps it executable or private. Owner, ACLs and setuid bits
/// are not carried over.
#[cfg(unix)]
fn keep_destination_mode(destination: &Path, partial: &Path) -> Result<(), HostWriteError> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::symlink_metadata(destination) {
        Ok(meta) if meta.is_file() => {
            let mode = meta.permissions().mode() & 0o777;
            std::fs::set_permissions(partial, std::fs::Permissions::from_mode(mode))
                .map_err(io_error)
        }
        _ => Ok(()),
    }
}

#[cfg(not(unix))]
fn keep_destination_mode(_destination: &Path, _partial: &Path) -> Result<(), HostWriteError> {
    Ok(())
}

fn sweep_stale(parent: &Path) {
    remove_stale(parent, is_staging_name);
}

/// Removes the regular files in `dir` that `owned` claims and that are older than a day.
fn remove_stale(dir: &Path, owned: fn(&str) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let Some(cutoff) = SystemTime::now().checked_sub(STALE_STAGING) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !owned(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if meta
            .modified()
            .ok()
            .is_some_and(|modified| modified < cutoff)
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// True when a max-size write chunk, plus a longest legal path, still fits the relay body cap.
pub fn max_chunk_fits_relay_body() -> bool {
    let request = m::FileWriteRequest {
        request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
        path: format!("/{}", "a".repeat(4095)),
        upload_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
        offset: 0,
        total_bytes: m::FILE_WRITE_CHUNK_MAX_BYTES as u64,
        data: base64::engine::general_purpose::STANDARD.encode(vec![
            b'x';
            m::FILE_WRITE_CHUNK_MAX_BYTES
                as usize
        ]),
    };
    serde_json::to_vec(&request)
        .map(|bytes| bytes.len() < m::MACHINE_JSON_MAX_BYTES)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_read::serve_host_read;

    fn request(path: &str, offset: u64, total: u64, bytes: &[u8]) -> m::FileWriteRequest {
        m::FileWriteRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            path: path.into(),
            upload_id: "8f5c1c2a-0d3e-4b6a-9c7d-1e2f3a4b5c6d".into(),
            offset,
            total_bytes: total,
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }

    #[test]
    fn a_max_write_chunk_stays_under_the_relay_body_cap() {
        assert!(max_chunk_fits_relay_body());
    }

    #[test]
    fn write_refuses_a_relative_path_and_a_climb_above_root() {
        let dir = std::env::temp_dir();
        assert_eq!(
            serve_host_write(&request("notes.txt", 0, 1, b"a"), Some(&dir)).unwrap_err(),
            HostWriteError::InvalidPath
        );
        assert_eq!(
            serve_host_write(&request("/../secret", 0, 1, b"a"), Some(&dir)).unwrap_err(),
            HostWriteError::InvalidPath
        );
    }

    #[test]
    fn write_then_read_round_trips_and_a_lost_final_response_retries() {
        let dir = std::env::temp_dir().join(format!("ferryx-write-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("note.txt");
        let spec = path.to_str().unwrap();
        let first = serve_host_write(&request(spec, 0, 5, b"hello"), Some(&dir)).unwrap();
        assert!(first.complete);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        let again = serve_host_write(&request(spec, 0, 5, b"hello"), Some(&dir)).unwrap();
        assert!(again.complete);
        let page_one = serve_host_write(&request(spec, 0, 5, b"hel"), Some(&dir)).unwrap();
        assert!(!page_one.complete);
        let page_two = request(spec, 3, 5, b"lo");
        assert!(serve_host_write(&page_two, Some(&dir)).unwrap().complete);
        assert!(serve_host_write(&page_two, Some(&dir)).unwrap().complete);
        let page = serve_host_read(
            &m::FileReadRequest {
                request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
                session_id: None,
                cwd: None,
                path: spec.into(),
                offset: 0,
                length: 16,
                copy: false,
                stream: false,
            },
            Some(&dir),
            None,
        )
        .unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(page.data)
                .unwrap(),
            b"hello"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_oversized_chunk_and_a_directory_are_refused() {
        let dir = std::env::temp_dir().join(format!("ferryx-write-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let big = vec![0u8; m::FILE_WRITE_CHUNK_MAX_BYTES as usize + 1];
        let file = dir.join("big.bin");
        assert_eq!(
            serve_host_write(
                &request(file.to_str().unwrap(), 0, big.len() as u64, &big),
                Some(&dir)
            )
            .unwrap_err(),
            HostWriteError::TooLarge
        );
        assert_eq!(
            serve_host_write(&request(dir.to_str().unwrap(), 0, 1, b"a"), Some(&dir)).unwrap_err(),
            HostWriteError::NotRegularFile
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const UPLOAD_ID: &str = "8f5c1c2a-0d3e-4b6a-9c7d-1e2f3a4b5c6d";

    fn write(dir: &Path, path: &Path, offset: u64, total: u64, bytes: &[u8]) -> bool {
        let spec = path.to_str().unwrap();
        serve_host_write(&request(spec, offset, total, bytes), Some(dir))
            .unwrap()
            .complete
    }

    #[test]
    fn sweeping_stale_staging_leaves_a_user_file_with_the_same_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("notes.ferryx-partial");
        let ours = dir.path().join(staging_name(UPLOAD_ID, "partial"));
        let long_ago = SystemTime::now() - STALE_STAGING - Duration::from_secs(60);
        for path in [&user, &ours] {
            std::fs::write(path, b"x").unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
        sweep_stale(dir.path());
        assert!(user.exists(), "a user's file is never swept");
        assert!(!ours.exists(), "a day-old staging file is swept");
    }

    #[test]
    fn a_resent_first_chunk_does_not_cut_off_later_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.txt");
        assert!(!write(dir.path(), &path, 0, 6, b"abc"));
        assert!(!write(dir.path(), &path, 3, 6, b"de"));
        // The first chunk's retry lands after the second chunk was written.
        assert!(!write(dir.path(), &path, 0, 6, b"abc"));
        assert!(write(dir.path(), &path, 5, 6, b"f"));
        assert_eq!(std::fs::read(&path).unwrap(), b"abcdef");
    }

    #[test]
    fn a_publish_leaves_no_receipt_beside_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        assert!(write(dir.path(), &path, 0, 2, b"hi"));
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["note.txt".to_owned()]);
        assert!(receipt_dir().join(format!("{UPLOAD_ID}.ok")).exists());
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_file_keeps_its_permission_bits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(write(dir.path(), &path, 0, 3, b"new"));
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_destination_is_refused() {
        let dir = std::env::temp_dir().join(format!("ferryx-write-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("real.txt");
        std::fs::write(&target, b"keep").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            serve_host_write(&request(link.to_str().unwrap(), 0, 1, b"x"), Some(&dir)).unwrap_err(),
            HostWriteError::NotRegularFile
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_byte_single_and_multi_chunk_writes_publish_atomically() {
        let dir = tempfile::tempdir().unwrap();

        // 0-byte file completes on offset 0 with empty payload.
        let empty = dir.path().join("empty.bin");
        assert!(write(dir.path(), &empty, 0, 0, b""));
        assert_eq!(std::fs::read(&empty).unwrap(), b"");

        // Single-chunk file.
        let single = dir.path().join("single.bin");
        assert!(write(dir.path(), &single, 0, 7, b"1234567"));
        assert_eq!(std::fs::read(&single).unwrap(), b"1234567");

        // Multi-chunk with out-of-order intermediate staging chunks before completing chunk.
        let multi = dir.path().join("multi.bin");
        let upload_id = uuid::Uuid::new_v4().to_string();
        let make_req = |offset: u64, bytes: &[u8]| m::FileWriteRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            path: multi.to_string_lossy().into_owned(),
            upload_id: upload_id.clone(),
            offset,
            total_bytes: 12,
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        };
        assert!(
            !serve_host_write(&make_req(4, b"EFGH"), Some(dir.path()))
                .unwrap()
                .complete
        );
        assert!(
            !serve_host_write(&make_req(0, b"ABCD"), Some(dir.path()))
                .unwrap()
                .complete
        );
        assert!(
            !multi.exists(),
            "destination must not exist before final chunk"
        );
        assert!(
            serve_host_write(&make_req(8, b"IJKL"), Some(dir.path()))
                .unwrap()
                .complete
        );
        assert_eq!(std::fs::read(&multi).unwrap(), b"ABCDEFGHIJKL");
    }

    #[test]
    fn aborted_multi_chunk_upload_leaves_existing_destination_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("important.txt");
        std::fs::write(&dest, b"original-content").unwrap();

        let upload_id = uuid::Uuid::new_v4().to_string();
        let partial = dir.path().join(staging_name(&upload_id, "partial"));
        let make_req = |offset: u64, bytes: &[u8]| m::FileWriteRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            path: dest.to_string_lossy().into_owned(),
            upload_id: upload_id.clone(),
            offset,
            total_bytes: 12,
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        };

        // Upload writes two non-completing chunks, then drops before the final chunk.
        assert!(
            !serve_host_write(&make_req(0, b"NEW0"), Some(dir.path()))
                .unwrap()
                .complete
        );
        assert!(
            !serve_host_write(&make_req(4, b"NEW1"), Some(dir.path()))
                .unwrap()
                .complete
        );
        assert!(partial.exists(), "staging file holds incomplete upload");
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"original-content",
            "aborted upload must never corrupt or replace existing destination"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_serve_host_write_10mib_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.bin");
        let upload_id = uuid::Uuid::new_v4().to_string();
        let total = 10 * 1024 * 1024u64;
        let chunk_len = m::FILE_WRITE_CHUNK_MAX_BYTES as usize;
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(vec![0xABu8; chunk_len]);
        let start = std::time::Instant::now();
        let mut offset = 0u64;
        let mut completed = false;
        while offset < total {
            let req = m::FileWriteRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                path: dest.to_string_lossy().into_owned(),
                upload_id: upload_id.clone(),
                offset,
                total_bytes: total,
                data: data_b64.clone(),
            };
            let res = serve_host_write(&req, Some(dir.path())).unwrap();
            completed = res.complete;
            offset += chunk_len as u64;
        }
        let elapsed = start.elapsed();
        assert!(completed);
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), total);
        let mib_per_s = 10.0 / elapsed.as_secs_f64();
        eprintln!(
            "10WH_BENCH file_write_10mib elapsed_ms={:.2} mib_per_s={:.2}",
            elapsed.as_secs_f64() * 1000.0,
            mib_per_s
        );
    }
}
