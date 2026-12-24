//! Daemon runtime directory, socket-path validation and endpoint discovery shared by client and server.

#[cfg(not(unix))]
use ferryx_foundation::runtime_paths::get_runtime_dir;
#[cfg(not(target_os = "windows"))]
use ferryx_foundation::runtime_paths::dirs_next;
#[cfg(unix)]
use ferryx_foundation::runtime_paths::{get_legacy_socket_path, get_socket_path};
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// True when a daemon from before the rename still holds the legacy directory's `daemon.lock`.
#[cfg(unix)]
pub(super) fn legacy_lock_held_elsewhere(legacy_dir: &Path) -> bool {
    crate::daemon::handover_socket::lock_is_held_elsewhere(&legacy_dir.join("daemon.lock"))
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

/// Root of the immutable generation-keyed daemon runtime copies (`daemon::runtime_stage`).
/// `FERRYX_DATA_DIR` isolates QA. Windows uses `%LOCALAPPDATA%` like `get_runtime_dir`, not
/// `dirs_next` (APPDATA there), because roaming profiles must not carry executables.
pub fn daemon_runtime_root() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let platform_base =
        std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Ferryx"));
    #[cfg(target_os = "macos")]
    let platform_base = dirs_next().map(|dir| dir.join("Ferryx"));
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let platform_base = dirs_next().map(|dir| dir.join("ferryx"));
    super::runtime_stage::runtime_root_from(
        std::env::var_os("FERRYX_DATA_DIR").as_deref(),
        platform_base,
    )
}

#[derive(Clone, Copy)]
pub(super) enum RuntimeNodeKind {
    Directory,
    RegularFile,
    Socket,
}

#[cfg(unix)]
pub(super) fn validate_safe_ownership_and_type_for_uid(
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
pub(super) fn validate_safe_ownership_and_type_for_uid(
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
pub(super) fn validate_safe_ownership_and_type(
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
pub(super) fn validate_safe_ownership_and_type(
    path: &Path,
    kind: RuntimeNodeKind,
) -> Result<(), String> {
    validate_safe_ownership_and_type_for_uid(path, kind, 0)
}

#[cfg(unix)]
pub(crate) fn validate_runtime_socket_path(path: &Path) -> Result<(), String> {
    // SAFETY:
    // Category: Foreign Function Interface (FFI).
    // Invariant: `libc::getuid` is a stateless, side-effect-free POSIX syscall wrapper that
    // takes no arguments, dereferences no pointers, and always returns the current process's UID.
    validate_runtime_socket_path_for_uid(path, unsafe { libc::getuid() })
}

#[cfg(not(unix))]
pub(crate) fn validate_runtime_socket_path(path: &Path) -> Result<(), String> {
    validate_runtime_socket_path_for_uid(path, 0)
}

#[cfg(unix)]
pub(crate) fn validate_runtime_socket_path_for_uid(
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
pub(crate) fn validate_runtime_socket_path_for_uid(
    path: &Path,
    _expected_uid: u32,
) -> Result<(), String> {
    if let Some(runtime_dir) = path.parent() {
        validate_safe_ownership_and_type_for_uid(runtime_dir, RuntimeNodeKind::Directory, 0)?;
    }
    validate_safe_ownership_and_type_for_uid(path, RuntimeNodeKind::RegularFile, 0)?;
    Ok(())
}

pub(crate) fn ensure_runtime_directory(path: &Path) -> Result<(), String> {
    match fs::create_dir_all(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(format!(
                "Failed to create daemon runtime directory {}: {error}",
                path.display()
            ));
        }
    }
    validate_safe_ownership_and_type(path, RuntimeNodeKind::Directory)?;
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
            format!(
                "Failed to secure daemon runtime directory {}: {error}",
                path.display()
            )
        })?;
        let mode = fs::symlink_metadata(path)
            .map_err(|error| format!("Failed to verify {}: {error}", path.display()))?
            .permissions()
            .mode()
            & 0o777;
        if mode != 0o700 {
            return Err(format!(
                "Daemon runtime directory {} has mode {mode:o}, expected 700",
                path.display()
            ));
        }
    }
    Ok(())
}

pub(crate) fn open_secure_lock_file(path: &Path) -> Result<File, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => validate_safe_ownership_and_type(path, RuntimeNodeKind::RegularFile)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Failed to inspect lock file: {error}")),
    }

    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);

    #[cfg(unix)]
    {
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW);
    }

    let file = options
        .open(path)
        .map_err(|error| format!("Failed to open lock file {}: {error}", path.display()))?;
    validate_safe_ownership_and_type(path, RuntimeNodeKind::RegularFile)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("Failed to secure lock file: {error}"))?;
    Ok(file)
}

/// Runtime file carrying this boot's daemon transport token, beside the `daemon.port` file the
/// loopback listener publishes. A loopback TCP port has no filesystem ownership check, so the
/// published port alone must not be enough to drive the daemon.
#[cfg(not(unix))]
pub fn get_transport_token_path() -> PathBuf {
    get_runtime_dir().join("daemon.token")
}
