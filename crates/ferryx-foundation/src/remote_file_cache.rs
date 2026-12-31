//! Local cache helpers and size limits for fetched remote files.

use crate::ipc_error::{IpcError, IpcErrorCode};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const REMOTE_FILE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Fetched copies older than this are pruned from the cache.
pub const REMOTE_CACHE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Longest sanitized file stem kept in a cache file name.
pub const CACHE_STEM_MAX_CHARS: usize = 100;
/// Longest extension (dot excluded) kept in a cache file name.
pub const CACHE_EXTENSION_MAX_CHARS: usize = 16;

/// Per-file ceiling for bounded whole-file remote fetches (non-streaming).
/// Images match the desktop & mobile 32 MiB image preview ceiling; other bounded
/// files keep [`REMOTE_FILE_MAX_BYTES`] (8 MiB). Streamable media and explicit
/// downloads bypass whole-file fetches completely.
pub fn remote_fetch_limit_for_path(path: &str) -> usize {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg") => {
            crate::file_preview_text::limits::IMAGE_MAX_BYTES as usize
        }
        _ => REMOTE_FILE_MAX_BYTES,
    }
}

/// Directory under the app cache that holds every fetched remote file.
pub fn remote_files_root(cache_root: &Path) -> PathBuf {
    cache_root.join("remote-files")
}

/// Marks a fetched cache file as downloaded from another machine so the OS
/// treats it like any download: `com.apple.quarantine` on macOS, a
/// `Zone.Identifier` (Mark of the Web) stream on Windows, nothing elsewhere.
/// Failures are logged, never fatal: the fetch itself already succeeded.
pub fn mark_downloaded(path: &Path) {
    if let Err(error) = quarantine::mark(path) {
        tracing::warn!(%error, path = %path.display(), "Failed to mark fetched remote file as downloaded");
    }
}

#[cfg(target_os = "macos")]
mod quarantine {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub fn mark(path: &Path) -> std::io::Result<()> {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // 0081: downloaded, user has not yet approved it.
        let value = format!("0081;{seconds:x};Ferryx;");
        let c_path = CString::new(path.as_os_str().as_bytes())?;
        let name = CString::new("com.apple.quarantine")?;
        // SAFETY: both strings are NUL-terminated and outlive the call; the value
        // pointer/length describe an initialized buffer.
        let result = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[cfg(target_os = "windows")]
mod quarantine {
    use std::path::Path;

    pub fn mark(path: &Path) -> std::io::Result<()> {
        let mut stream = path.as_os_str().to_os_string();
        stream.push(":Zone.Identifier");
        std::fs::write(stream, b"[ZoneTransfer]\r\nZoneId=3\r\n")
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod quarantine {
    pub fn mark(_path: &std::path::Path) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn remote_cache_path(cache_root: &Path, workspace_id: &str, remote_path: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(workspace_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(remote_path.as_bytes());
    let hex_digest = format!("{:x}", hasher.finalize());
    let dir_name = &hex_digest[..32];

    let raw_basename = remote_path.rsplit(['/', '\\']).next().unwrap_or("");
    let sanitized: String = raw_basename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();

    let file_name = if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "file".to_string()
    } else {
        portable_cache_name(&sanitized)
    };

    remote_files_root(cache_root).join(dir_name).join(file_name)
}

/// Fits a sanitized basename to every local filesystem: the stem is capped by
/// both char count and UTF-8 byte budget (so multi-byte names + collision
/// suffixes stay well below the 255-byte `NAME_MAX`), trailing dots/spaces are
/// stripped for Windows, and a Windows device name (`CON`, `nul.txt`, `COM1.log`)
/// gains a `_` prefix.
fn portable_cache_name(sanitized: &str) -> String {
    let trimmed = sanitized.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "file".to_string();
    }
    let (raw_stem, extension) = match trimmed.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && !ext.is_empty()
                && ext.chars().count() <= CACHE_EXTENSION_MAX_CHARS
                && ext.len() <= CACHE_EXTENSION_MAX_CHARS * 3 =>
        {
            (stem, Some(ext))
        }
        _ => (trimmed, None),
    };
    const STEM_MAX_UTF8_BYTES: usize = 160;
    let mut stem = String::new();
    let mut chars = 0usize;
    for ch in raw_stem.chars() {
        if chars >= CACHE_STEM_MAX_CHARS || stem.len() + ch.len_utf8() > STEM_MAX_UTF8_BYTES {
            break;
        }
        stem.push(ch);
        chars += 1;
    }
    let trimmed_stem = stem.trim_end_matches(['.', ' ']);
    stem = if trimmed_stem.is_empty() {
        "file".to_string()
    } else {
        trimmed_stem.to_string()
    };
    let device = stem
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (device.len() == 4
            && (device.starts_with("COM") || device.starts_with("LPT"))
            && device.as_bytes()[3].is_ascii_digit());
    if reserved {
        stem.insert(0, '_');
    }
    match extension {
        Some(ext) => format!("{stem}.{ext}"),
        None => stem,
    }
}

/// Opens a private (`0600` on Unix) temporary file next to `target` for streaming writes,
/// pruning stale copies from the remote cache first. Finish with [`publish_cache_temp_file`].
pub fn open_cache_temp_file(target: &Path) -> Result<(PathBuf, std::fs::File), IpcError> {
    let io = |message: String| IpcError::new(IpcErrorCode::IoError, message);
    let parent = target
        .parent()
        .ok_or_else(|| io("Missing parent directory for cache file".into()))?;
    if target.file_name().is_none() {
        return Err(io("Missing cache file name".into()));
    }
    if let Some(root) = parent.parent() {
        prune_remote_cache(
            root,
            parent,
            REMOTE_CACHE_MAX_AGE,
            std::time::SystemTime::now(),
        );
    }
    std::fs::create_dir_all(parent)
        .map_err(|e| io(format!("Failed to create cache directory: {e}")))?;

    let temp = parent.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&temp)
        .map_err(|e| io(format!("Failed to open temporary remote cache file: {e}")))?;
    Ok((temp, file))
}

/// Quarantines `temp` and moves it into a fresh immutable directory under `target`'s parent.
pub fn publish_cache_temp_file(target: &Path, temp: &Path) -> Result<PathBuf, IpcError> {
    let io = |message: String| IpcError::new(IpcErrorCode::IoError, message);
    let parent = target
        .parent()
        .ok_or_else(|| io("Missing parent directory for cache file".into()))?;
    let name = target
        .file_name()
        .ok_or_else(|| io("Missing cache file name".into()))?;
    mark_downloaded(temp);

    let fresh_dir = parent.join(uuid::Uuid::new_v4().simple().to_string());
    let fresh = fresh_dir.join(name);
    match std::fs::create_dir_all(&fresh_dir).and_then(|()| std::fs::rename(temp, &fresh)) {
        Ok(()) => Ok(fresh),
        Err(error) => {
            let _ = std::fs::remove_file(temp);
            Err(io(format!("Failed to write cached remote file: {error}")))
        }
    }
}

/// Sanitizes a remote basename for saving into a user Downloads directory.
pub fn sanitize_download_name(remote_path: &str) -> String {
    let raw_basename = remote_path.rsplit(['/', '\\']).next().unwrap_or("");
    let sanitized: String = raw_basename
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = sanitized.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "download".to_string()
    } else {
        portable_cache_name(trimmed)
    }
}

fn path_slot_available(path: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound
    )
}

fn download_candidates(download_dir: &Path, remote_path: &str) -> impl Iterator<Item = PathBuf> {
    let file_name = sanitize_download_name(remote_path);
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => {
            (stem.to_string(), Some(ext.to_string()))
        }
        _ => (file_name.clone(), None),
    };
    let dir = download_dir.to_path_buf();
    let first = std::iter::once(dir.join(&file_name));
    let numbered = (1u32..=9_999).map(move |index| {
        let name = match ext.as_deref() {
            Some(ext) => format!("{stem} ({index}).{ext}"),
            None => format!("{stem} ({index})"),
        };
        dir.join(name)
    });
    first.chain(numbered)
}

/// Picks a non-colliding destination path inside `download_dir` for `remote_path`,
/// using `symlink_metadata` so dangling symlinks are never clobbered.
pub fn unique_download_path(download_dir: &Path, remote_path: &str) -> PathBuf {
    for candidate in download_candidates(download_dir, remote_path) {
        if path_slot_available(&candidate) {
            return candidate;
        }
    }
    let file_name = sanitize_download_name(remote_path);
    let fallback = match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => {
            format!("{stem}-{}.{ext}", uuid::Uuid::new_v4().simple())
        }
        _ => format!("{file_name}-{}", uuid::Uuid::new_v4().simple()),
    };
    download_dir.join(fallback)
}

/// RAII cleanup guard for a streaming temporary file. Declare before the open
/// `std::fs::File` handle so Drop closes the descriptor before unlinking (required on Windows).
pub struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn_blocking(move || {
                let _ = std::fs::remove_file(&path);
            }));
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Opens a temporary `.ferryx-download.tmp` file inside `download_dir` for streaming download.
pub fn open_download_temp_file(download_dir: &Path) -> Result<(PathBuf, std::fs::File), IpcError> {
    let io = |message: String| IpcError::new(IpcErrorCode::IoError, message);
    std::fs::create_dir_all(download_dir)
        .map_err(|e| io(format!("Failed to prepare Downloads directory: {e}")))?;
    let temp = download_dir.join(format!(
        ".ferryx-download-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    let file = options
        .open(&temp)
        .map_err(|e| io(format!("Failed to create temporary download file: {e}")))?;
    Ok((temp, file))
}

/// Marks `temp` as downloaded and atomically publishes it to a unique filename inside
/// `download_dir` without overwriting existing files or dangling symlinks.
pub fn publish_download_temp_file(
    download_dir: &Path,
    remote_path: &str,
    temp: &Path,
) -> Result<PathBuf, IpcError> {
    let io = |message: String| IpcError::new(IpcErrorCode::IoError, message);
    mark_downloaded(temp);

    for candidate in download_candidates(download_dir, remote_path) {
        if !path_slot_available(&candidate) {
            continue;
        }
        match std::fs::hard_link(temp, &candidate) {
            Ok(()) => {
                let _ = std::fs::remove_file(temp);
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
                // FAT/exFAT filesystems without hard-link support fall back to rename.
                return match std::fs::rename(temp, &candidate) {
                    Ok(()) => Ok(candidate),
                    Err(rename_err) => {
                        let _ = std::fs::remove_file(temp);
                        Err(io(format!("Failed to save downloaded file: {rename_err}")))
                    }
                };
            }
            Err(err) => {
                let _ = std::fs::remove_file(temp);
                return Err(io(format!("Failed to save downloaded file: {err}")));
            }
        }
    }

    let final_path = unique_download_path(download_dir, remote_path);
    match std::fs::hard_link(temp, &final_path) {
        Ok(()) => {
            let _ = std::fs::remove_file(temp);
            Ok(final_path)
        }
        Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
            match std::fs::rename(temp, &final_path) {
                Ok(()) => Ok(final_path),
                Err(error) => {
                    let _ = std::fs::remove_file(temp);
                    Err(io(format!("Failed to save downloaded file: {error}")))
                }
            }
        }
        Err(error) => {
            let _ = std::fs::remove_file(temp);
            Err(io(format!("Failed to save downloaded file: {error}")))
        }
    }
}

/// Publishes an immutable quarantined copy so concurrent fetches cannot overwrite
/// bytes owned by another preview. Old copies are pruned by the cache age policy.
pub fn write_cache_file(target: &Path, bytes: &[u8]) -> Result<PathBuf, IpcError> {
    let io = |message: String| IpcError::new(IpcErrorCode::IoError, message);
    let (temp, mut file) = open_cache_temp_file(target)?;
    let written = (|| {
        use std::io::Write;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(io(format!("Failed to write cached remote file: {error}")));
    }
    publish_cache_temp_file(target, &temp)
}

/// Removes cache files older than `max_age` (fetched secrets must not linger
/// on local disk) and the directories they leave empty, except `keep`, the
/// directory the caller is about to write into. Best effort: a file a viewer
/// still holds open on Windows simply stays until the next prune.
pub fn prune_remote_cache(root: &Path, keep: &Path, max_age: Duration, now: std::time::SystemTime) {
    fn walk(dir: &Path, depth: usize, keep: &Path, max_age: Duration, now: std::time::SystemTime) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                if depth < 2 {
                    walk(&path, depth + 1, keep, max_age, now);
                    if path != keep {
                        let _ = std::fs::remove_dir(&path);
                    }
                }
                continue;
            }
            let stale = meta
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > max_age);
            if stale {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    walk(root, 0, keep, max_age, now);
}

pub fn ensure_within_limit(len: usize, max: usize) -> Result<(), IpcError> {
    ensure_within_limit_u64(len as u64, max)
}

/// Quarantines `temp_path` and publishes it to the exact destination `target_path` chosen by the
/// user via Save As (replacing an existing file at `target_path` when the user confirmed it).
pub fn publish_download_temp_file_exact(
    target_path: &Path,
    temp_path: &Path,
) -> Result<PathBuf, IpcError> {
    let io = |message: String| IpcError::new(IpcErrorCode::IoError, message);
    mark_downloaded(temp_path);
    if let Some(parent) = target_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            let _ = std::fs::remove_file(temp_path);
            return Err(io(format!("Failed to create destination directory: {e}")));
        }
    }
    std::fs::rename(temp_path, target_path).map_err(|e| {
        let _ = std::fs::remove_file(temp_path);
        io(format!("Failed to save downloaded file: {e}"))
    })?;
    Ok(target_path.to_path_buf())
}

/// Overflow-safe `u64` limit check (prevents 32-bit `u64 as usize` truncation).
pub fn ensure_within_limit_u64(len: u64, max: usize) -> Result<(), IpcError> {
    if len > max as u64 {
        return Err(IpcError::new(
            IpcErrorCode::PayloadTooLarge,
            format!("Remote file exceeds maximum preview size of {} bytes", max),
        )
        .with_details(serde_json::json!({
            "reason": "remoteFileTooLarge",
            "maxBytes": max,
        })));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn remote_fetch_limit_matches_image_and_default_caps() {
        assert_eq!(
            remote_fetch_limit_for_path("/repo/photo.png"),
            crate::file_preview_text::limits::IMAGE_MAX_BYTES as usize
        );
        assert_eq!(
            remote_fetch_limit_for_path("C:\\images\\Banner.WEBP"),
            crate::file_preview_text::limits::IMAGE_MAX_BYTES as usize
        );
        assert_eq!(
            remote_fetch_limit_for_path("/repo/demo.mp4"),
            REMOTE_FILE_MAX_BYTES
        );
        assert_eq!(
            remote_fetch_limit_for_path("/repo/README.md"),
            REMOTE_FILE_MAX_BYTES
        );
    }

    #[test]
    fn sanitize_and_unique_download_path_handle_collisions_and_reserved_names() {
        assert_eq!(sanitize_download_name("/a/b/demo.mp4"), "demo.mp4");
        assert_eq!(sanitize_download_name("C:\\dir\\CON.txt"), "_CON.txt");
        assert_eq!(sanitize_download_name("C:\\dir\\CON .txt"), "_CON.txt");
        assert_eq!(sanitize_download_name("..."), "download");
        assert_eq!(sanitize_download_name("foo."), "foo");
        assert_eq!(sanitize_download_name("../.."), "download");
        assert_eq!(sanitize_download_name("clip:1*?.mp4"), "clip_1__.mp4");

        // Long multi-byte UTF-8 name must stay well under 255 bytes NAME_MAX.
        let long_cjk = format!("{}.mp4", "동".repeat(95));
        let sanitized_cjk = sanitize_download_name(&long_cjk);
        assert!(sanitized_cjk.len() <= 200);
        assert!(sanitized_cjk.ends_with(".mp4"));

        let dir = tempfile::tempdir().expect("tempdir");
        let first = unique_download_path(dir.path(), "/remote/clip.mp4");
        assert_eq!(first.file_name().and_then(|n| n.to_str()), Some("clip.mp4"));
        std::fs::write(&first, b"one").expect("write first");

        let second = unique_download_path(dir.path(), "/remote/clip.mp4");
        assert_eq!(
            second.file_name().and_then(|n| n.to_str()),
            Some("clip (1).mp4")
        );
        std::fs::write(&second, b"two").expect("write second");

        let third = unique_download_path(dir.path(), "/remote/clip.mp4");
        assert_eq!(
            third.file_name().and_then(|n| n.to_str()),
            Some("clip (2).mp4")
        );

        #[cfg(unix)]
        {
            let dangling = dir.path().join("link.mp4");
            std::os::unix::fs::symlink("/nonexistent/target", &dangling).expect("symlink");
            let next = unique_download_path(dir.path(), "/remote/link.mp4");
            assert_eq!(
                next.file_name().and_then(|n| n.to_str()),
                Some("link (1).mp4")
            );
        }
    }

    #[test]
    fn temp_file_guard_cleans_up_on_drop_unless_disarmed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("dropped.tmp");
        std::fs::write(&a, b"x").unwrap();
        {
            let _guard = TempFileGuard::new(a.clone());
        }
        assert!(!a.exists());

        let b = dir.path().join("kept.tmp");
        std::fs::write(&b, b"y").unwrap();
        {
            let mut guard = TempFileGuard::new(b.clone());
            guard.disarm();
        }
        assert!(b.exists());
    }

    #[test]
    fn streaming_cache_and_download_temp_files_publish_atomically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = remote_cache_path(dir.path(), "ws-1", "/remote/video.mp4");
        let (cache_tmp, mut cache_file) = open_cache_temp_file(&target).expect("open cache tmp");
        cache_file
            .write_all(b"streamed-cache")
            .expect("write cache");
        drop(cache_file);
        let published_cache = publish_cache_temp_file(&target, &cache_tmp).expect("publish cache");
        assert!(!cache_tmp.exists());
        assert_eq!(
            std::fs::read(&published_cache).expect("read cache"),
            b"streamed-cache"
        );

        let downloads = dir.path().join("Downloads");
        let (dl_tmp, mut dl_file) = open_download_temp_file(&downloads).expect("open dl tmp");
        dl_file.write_all(b"streamed-download").expect("write dl");
        drop(dl_file);
        let published_dl = publish_download_temp_file(&downloads, "/remote/video.mp4", &dl_tmp)
            .expect("publish dl");
        assert!(!dl_tmp.exists());
        assert_eq!(
            published_dl.file_name().and_then(|n| n.to_str()),
            Some("video.mp4")
        );
        assert_eq!(
            std::fs::read(&published_dl).expect("read dl"),
            b"streamed-download"
        );

        let exact_dest = dir.path().join("custom-save.bin");
        std::fs::write(&exact_dest, b"old").expect("seed exact");
        let (exact_tmp, mut exact_file) =
            open_download_temp_file(dir.path()).expect("open exact tmp");
        exact_file.write_all(b"new-exact").expect("write exact");
        drop(exact_file);
        let published_exact =
            publish_download_temp_file_exact(&exact_dest, &exact_tmp).expect("publish exact");
        assert_eq!(published_exact, exact_dest);
        assert!(!exact_tmp.exists());
        assert_eq!(
            std::fs::read(&exact_dest).expect("read exact"),
            b"new-exact"
        );
    }
}
