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

/// Fits an ASCII-sanitized basename to every local filesystem: the stem is
/// capped (a remote name can exceed the local 255-byte limit) and a Windows
/// device name (`CON`, `nul.txt`, `COM1.log`) gains a `_` prefix.
fn portable_cache_name(sanitized: &str) -> String {
    let (stem, extension) = match sanitized.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty() && !ext.is_empty() && ext.len() <= CACHE_EXTENSION_MAX_CHARS =>
        {
            (stem, Some(ext))
        }
        _ => (sanitized, None),
    };
    let mut stem: String = stem.chars().take(CACHE_STEM_MAX_CHARS).collect();
    let device = stem.split('.').next().unwrap_or("").to_ascii_uppercase();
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

/// Publishes an immutable quarantined copy so concurrent fetches cannot overwrite
/// bytes owned by another preview. Old copies are pruned by the cache age policy.
pub fn write_cache_file(target: &Path, bytes: &[u8]) -> Result<PathBuf, IpcError> {
    let io = |message: String| IpcError::new(IpcErrorCode::IoError, message);
    let parent = target
        .parent()
        .ok_or_else(|| io("Missing parent directory for cache file".into()))?;
    let name = target
        .file_name()
        .ok_or_else(|| io("Missing cache file name".into()))?;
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
    let written = (|| {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(io(format!("Failed to write cached remote file: {error}")));
    }
    mark_downloaded(&temp);

    let fresh_dir = parent.join(uuid::Uuid::new_v4().simple().to_string());
    let fresh = fresh_dir.join(name);
    match std::fs::create_dir_all(&fresh_dir).and_then(|()| std::fs::rename(&temp, &fresh)) {
        Ok(()) => Ok(fresh),
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(io(format!("Failed to write cached remote file: {error}")))
        }
    }
}

/// Removes cache files older than `max_age` (fetched secrets must not linger
/// on local disk) and the directories they leave empty, except `keep`, the
/// directory the caller is about to write into. Best effort: a file a viewer
/// still holds open on Windows simply stays until the next prune.
pub fn prune_remote_cache(
    root: &Path,
    keep: &Path,
    max_age: Duration,
    now: std::time::SystemTime,
) {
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
    if len > max {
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
