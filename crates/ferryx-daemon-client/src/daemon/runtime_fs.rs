//! Daemon socket-path validation and endpoint discovery the client needs.

#[cfg(not(unix))]
use ferryx_foundation::runtime_paths::get_runtime_dir;
#[cfg(unix)]
use ferryx_foundation::runtime_paths::{get_legacy_socket_path, get_socket_path};
use std::fs;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// True when a daemon from before the rename still holds the legacy directory's `daemon.lock`.
#[cfg(unix)]
pub fn legacy_lock_held_elsewhere(legacy_dir: &Path) -> bool {
    lock_is_held_elsewhere(&legacy_dir.join("daemon.lock"))
        .unwrap_or(false)
}

/// The legacy socket, when nothing serves the canonical socket and a daemon from before the
/// rename owns the legacy one (it holds the legacy `daemon.lock`). Blocking.
#[cfg(unix)]
pub fn legacy_owner_socket_path() -> Option<PathBuf> {
    if fs::symlink_metadata(get_socket_path()).is_ok() {
        return None;
    }
    let legacy = get_legacy_socket_path()?;
    let dir = legacy.parent()?;
    (legacy_lock_held_elsewhere(dir) && fs::symlink_metadata(&legacy).is_ok()).then_some(legacy)
}

#[cfg(not(unix))]
pub fn legacy_owner_socket_path() -> Option<PathBuf> {
    None
}

#[derive(Clone, Copy)]
pub enum RuntimeNodeKind {
    Directory,
    RegularFile,
    Socket,
}

#[cfg(unix)]
pub fn validate_safe_ownership_and_type_for_uid(
    path: &Path,
    kind: RuntimeNodeKind,
    expected_uid: libc::uid_t,
) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to read metadata for {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "Path {} is a symlink, which is prohibited for daemon runtime",
            path.display()
        ));
    }
    if meta.uid() != expected_uid {
        return Err(format!(
            "Path {} is owned by UID {} (expected current UID {})",
            path.display(),
            meta.uid(),
            expected_uid
        ));
    }
    let valid_type = match kind {
        RuntimeNodeKind::Directory => meta.file_type().is_dir(),
        RuntimeNodeKind::RegularFile => meta.file_type().is_file(),
        RuntimeNodeKind::Socket => meta.file_type().is_socket(),
    };
    if !valid_type {
        return Err(format!(
            "Path {} has an invalid runtime node type",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn validate_safe_ownership_and_type_for_uid(
    path: &Path,
    kind: RuntimeNodeKind,
    _expected_uid: u32,
) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to read metadata for {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "Path {} is a symlink, which is prohibited for daemon runtime",
            path.display()
        ));
    }
    let valid_type = match kind {
        RuntimeNodeKind::Directory => meta.file_type().is_dir(),
        RuntimeNodeKind::RegularFile | RuntimeNodeKind::Socket => !meta.file_type().is_dir(),
    };
    if !valid_type {
        return Err(format!(
            "Path {} has an invalid runtime node type",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub fn validate_safe_ownership_and_type(
    path: &Path,
    kind: RuntimeNodeKind,
) -> Result<(), String> {
    // SAFETY:
    // Category: Foreign Function Interface (FFI).
    // Invariant: `libc::getuid` is a stateless, side-effect-free POSIX syscall wrapper that
    // takes no arguments, dereferences no pointers, and always returns the current process's UID.
    validate_safe_ownership_and_type_for_uid(path, kind, unsafe { libc::getuid() })
}

#[cfg(not(unix))]
pub fn validate_safe_ownership_and_type(
    path: &Path,
    kind: RuntimeNodeKind,
) -> Result<(), String> {
    validate_safe_ownership_and_type_for_uid(path, kind, 0)
}

#[cfg(unix)]
pub fn validate_runtime_socket_path(path: &Path) -> Result<(), String> {
    // SAFETY:
    // Category: Foreign Function Interface (FFI).
    // Invariant: `libc::getuid` is a stateless, side-effect-free POSIX syscall wrapper that
    // takes no arguments, dereferences no pointers, and always returns the current process's UID.
    validate_runtime_socket_path_for_uid(path, unsafe { libc::getuid() })
}

#[cfg(not(unix))]
pub fn validate_runtime_socket_path(path: &Path) -> Result<(), String> {
    validate_runtime_socket_path_for_uid(path, 0)
}

#[cfg(unix)]
pub fn validate_runtime_socket_path_for_uid(
    path: &Path,
    expected_uid: libc::uid_t,
) -> Result<(), String> {
    let runtime_dir = path
        .parent()
        .ok_or_else(|| format!("Daemon socket {} has no runtime directory", path.display()))?;
    validate_safe_ownership_and_type_for_uid(
        runtime_dir,
        RuntimeNodeKind::Directory,
        expected_uid,
    )?;
    let mode = fs::symlink_metadata(runtime_dir)
        .map_err(|error| format!("Failed to verify {}: {error}", runtime_dir.display()))?
        .permissions()
        .mode()
        & 0o777;
    if mode != 0o700 {
        return Err(format!(
            "Daemon runtime directory {} has mode {mode:o}, expected 700",
            runtime_dir.display()
        ));
    }
    validate_safe_ownership_and_type_for_uid(path, RuntimeNodeKind::Socket, expected_uid)
}

#[cfg(not(unix))]
pub fn validate_runtime_socket_path_for_uid(
    path: &Path,
    _expected_uid: u32,
) -> Result<(), String> {
    if let Some(runtime_dir) = path.parent() {
        validate_safe_ownership_and_type_for_uid(runtime_dir, RuntimeNodeKind::Directory, 0)?;
    }
    validate_safe_ownership_and_type_for_uid(path, RuntimeNodeKind::RegularFile, 0)?;
    Ok(())
}

/// Runtime file carrying this boot's daemon transport token, beside the `daemon.port` file the
/// loopback listener publishes. A loopback TCP port has no filesystem ownership check, so the
/// published port alone must not be enough to drive the daemon.
#[cfg(not(unix))]
pub fn get_transport_token_path() -> PathBuf {
    get_runtime_dir().join("daemon.token")
}

/// True when some open file description holds an exclusive flock on path: a fresh open of the
/// file (a new open file description, exactly what another process would get) cannot take it.
#[cfg(unix)]
pub fn lock_is_held_elsewhere(path: &Path) -> io::Result<bool> {
    let probe = std::fs::OpenOptions::new().read(true).open(path)?;
    // SAFETY: probe is an open file for the duration of the call.
    let ret = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret == 0 {
        // The probe took a free lock; closing its only fd releases it again.
        drop(probe);
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(true)
    } else {
        Err(error)
    }
}
