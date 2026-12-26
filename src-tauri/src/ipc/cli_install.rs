use std::path::{Path, PathBuf};

#[cfg(feature = "desktop")]
use crate::ipc::{run_blocking, IpcError};
pub use ferryx_foundation::cli_install::{check_launcher_status, CliLauncherStatus};

/// Local error enum kept in `ferryx` so `crate::ipc::error`'s
/// `From<CliInstallError> for IpcError` obeys Rust's orphan rules while all
/// install/status logic lives in [`ferryx_foundation::cli_install`].
#[derive(Debug, thiserror::Error)]
pub enum CliInstallError {
    #[error(
        "CLI launcher target already exists as a regular file and cannot be overwritten: {path}"
    )]
    FileCollision { path: PathBuf },

    #[error("CLI launcher target already exists as a directory and cannot be overwritten: {path}")]
    DirectoryCollision { path: PathBuf },

    #[error("CLI launcher parent directory is a symlink and cannot be used: {path}")]
    ParentSymlinkDenied { path: PathBuf },

    #[error("CLI launcher parent path is not a directory: {path}")]
    ParentNotDirectory { path: PathBuf },

    #[error("CLI launcher installation is not supported on platform: {platform}")]
    PlatformUnsupported { platform: String },

    #[error("Failed to determine canonical active executable: {0}")]
    ExecutableNotFound(String),

    #[error("User home directory could not be determined")]
    HomeDirNotFound,

    #[error("Filesystem IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<ferryx_foundation::cli_install::CliInstallError> for CliInstallError {
    fn from(error: ferryx_foundation::cli_install::CliInstallError) -> Self {
        use ferryx_foundation::cli_install::CliInstallError as Inner;
        match error {
            Inner::FileCollision { path } => Self::FileCollision { path },
            Inner::DirectoryCollision { path } => Self::DirectoryCollision { path },
            Inner::ParentSymlinkDenied { path } => Self::ParentSymlinkDenied { path },
            Inner::ParentNotDirectory { path } => Self::ParentNotDirectory { path },
            Inner::PlatformUnsupported { platform } => Self::PlatformUnsupported { platform },
            Inner::ExecutableNotFound(reason) => Self::ExecutableNotFound(reason),
            Inner::HomeDirNotFound => Self::HomeDirNotFound,
            Inner::Io(err) => Self::Io(err),
        }
    }
}

pub fn get_default_launcher_path_from(home: Option<&Path>) -> Result<PathBuf, CliInstallError> {
    ferryx_foundation::cli_install::get_default_launcher_path_from(home).map_err(Into::into)
}

pub fn get_default_launcher_path() -> Result<PathBuf, CliInstallError> {
    ferryx_foundation::cli_install::get_default_launcher_path().map_err(Into::into)
}

pub fn resolve_launcher_status(
    is_unix: bool,
    home: Option<&Path>,
    active_exe: Option<&Path>,
) -> Result<CliLauncherStatus, CliInstallError> {
    ferryx_foundation::cli_install::resolve_launcher_status(is_unix, home, active_exe)
        .map_err(Into::into)
}

pub fn get_canonical_active_executable() -> Result<PathBuf, CliInstallError> {
    ferryx_foundation::cli_install::get_canonical_active_executable().map_err(Into::into)
}

pub fn install_launcher(
    launcher_path: &Path,
    active_exe: &Path,
) -> Result<CliLauncherStatus, CliInstallError> {
    ferryx_foundation::cli_install::install_launcher(launcher_path, active_exe).map_err(Into::into)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_cli_launcher_status() -> Result<CliLauncherStatus, IpcError> {
    run_blocking(|| {
        let home = std::env::var_os("HOME");
        let active_exe = get_canonical_active_executable().ok();
        let status = resolve_launcher_status(
            cfg!(unix),
            home.as_deref().map(Path::new),
            active_exe.as_deref(),
        )?;
        Ok(status)
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_cli_launcher_install() -> Result<CliLauncherStatus, IpcError> {
    run_blocking(|| {
        let launcher_path = get_default_launcher_path()?;
        let active_exe = get_canonical_active_executable()?;
        let status = install_launcher(&launcher_path, &active_exe)?;
        Ok(status)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::error::{IpcError, IpcErrorCode};

    #[test]
    fn test_cli_install_error_mapping_to_ipc_error() {
        let path = PathBuf::from("/test/path/ferryx");
        let file_err: IpcError = CliInstallError::FileCollision { path: path.clone() }.into();
        assert_eq!(file_err.code, IpcErrorCode::CliFileCollision);
        let dir_err: IpcError = CliInstallError::DirectoryCollision { path: path.clone() }.into();
        assert_eq!(dir_err.code, IpcErrorCode::CliDirectoryCollision);
        let parent_symlink_err: IpcError =
            CliInstallError::ParentSymlinkDenied { path: path.clone() }.into();
        assert_eq!(
            parent_symlink_err.code,
            IpcErrorCode::CliParentSymlinkDenied
        );
        let unsupported_err: IpcError = CliInstallError::PlatformUnsupported {
            platform: "windows".into(),
        }
        .into();
        assert_eq!(unsupported_err.code, IpcErrorCode::CliPlatformUnsupported);
        let exe_err: IpcError =
            CliInstallError::ExecutableNotFound("cannot find exe".into()).into();
        assert_eq!(exe_err.code, IpcErrorCode::CliExecutableNotFound);
        let home_err: IpcError = CliInstallError::HomeDirNotFound.into();
        assert_eq!(home_err.code, IpcErrorCode::InvalidPath);
        let io_err: IpcError = CliInstallError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "permission denied",
        ))
        .into();
        assert_eq!(io_err.code, IpcErrorCode::IoError);
    }
}
