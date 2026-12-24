//! Daemon runtime directory setup; socket-path validation and endpoint discovery live in
//! `ferryx-daemon-client` and are re-exported here.

#[cfg(not(unix))]
pub use ferryx_daemon_client::daemon::runtime_fs::get_transport_token_path;
pub use ferryx_daemon_client::daemon::runtime_fs::legacy_owner_socket_path;
pub(crate) use ferryx_daemon_client::daemon::runtime_fs::{
    validate_runtime_socket_path, validate_runtime_socket_path_for_uid,
};
pub(super) use ferryx_daemon_client::daemon::runtime_fs::{
    validate_safe_ownership_and_type, validate_safe_ownership_and_type_for_uid, RuntimeNodeKind,
};
#[cfg(not(target_os = "windows"))]
use ferryx_foundation::runtime_paths::dirs_next;
#[cfg(not(unix))]
use ferryx_foundation::runtime_paths::get_runtime_dir;
#[cfg(unix)]
use ferryx_foundation::runtime_paths::{get_legacy_socket_path, get_socket_path};
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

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
