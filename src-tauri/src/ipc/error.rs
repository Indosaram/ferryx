use serde_json::json;

pub use ferryx_foundation::ipc_error::*;

        };
        Self::new(code, message)
    }
}

impl From<crate::ipc::cli_install::CliInstallError> for IpcError {
    fn from(error: crate::ipc::cli_install::CliInstallError) -> Self {
        let message = error.to_string();
        match error {
            crate::ipc::cli_install::CliInstallError::FileCollision { path } => {
                Self::new(IpcErrorCode::CliFileCollision, message)
                    .with_details(json!({ "path": path.to_string_lossy() }))
            }
            crate::ipc::cli_install::CliInstallError::DirectoryCollision { path } => {
                Self::new(IpcErrorCode::CliDirectoryCollision, message)
                    .with_details(json!({ "path": path.to_string_lossy() }))
            }
            crate::ipc::cli_install::CliInstallError::ParentSymlinkDenied { path } => {
                Self::new(IpcErrorCode::CliParentSymlinkDenied, message)
                    .with_details(json!({ "path": path.to_string_lossy() }))
            }
            crate::ipc::cli_install::CliInstallError::ParentNotDirectory { path } => {
                Self::new(IpcErrorCode::InvalidPath, message)
                    .with_details(json!({ "path": path.to_string_lossy() }))
            }
            crate::ipc::cli_install::CliInstallError::PlatformUnsupported { platform } => {
                Self::new(IpcErrorCode::CliPlatformUnsupported, message)
                    .with_details(json!({ "platform": platform }))
            }
            crate::ipc::cli_install::CliInstallError::ExecutableNotFound(reason) => {
                Self::new(IpcErrorCode::CliExecutableNotFound, message)
                    .with_details(json!({ "reason": reason }))
            }
            crate::ipc::cli_install::CliInstallError::HomeDirNotFound => {
                Self::new(IpcErrorCode::InvalidPath, message)
            }
            crate::ipc::cli_install::CliInstallError::Io(err) => {
                Self::new(IpcErrorCode::IoError, message)
                    .with_details(json!({ "kind": format!("{:?}", err.kind()) }))
            }
        }
    }
}

impl From<crate::daemon::resource_usage::KillProcessError> for IpcError {
    fn from(error: crate::daemon::resource_usage::KillProcessError) -> Self {
        use crate::daemon::resource_usage::KillProcessError;
        let message = error.to_string();
        match error {
            KillProcessError::InvalidPid { pid } => {
                Self::new(IpcErrorCode::InvalidArgument, message)
                    .with_details(json!({ "pid": pid }))
            }
            KillProcessError::Protected { pid, reason } => {
                Self::new(IpcErrorCode::ProcessProtected, message)
                    .with_details(json!({ "pid": pid, "reason": reason }))
            }
            KillProcessError::NotFound { pid } => Self::new(IpcErrorCode::ProcessNotFound, message)
                .with_details(json!({ "pid": pid })),
            KillProcessError::IdentityMismatch { pid } => {
                Self::new(IpcErrorCode::ProcessIdentityMismatch, message)
                    .with_details(json!({ "pid": pid }))
            }
            KillProcessError::PermissionDenied { pid } => {
                Self::new(IpcErrorCode::PermissionDenied, message)
                    .with_details(json!({ "pid": pid }))
            }
            KillProcessError::Io { pid, .. } => {
                Self::new(IpcErrorCode::IoError, message).with_details(json!({ "pid": pid }))
            }
        }
    }
}

#[cfg(test)]
mod conversion_tests {
    use super::*;

    #[test]
    fn test_kill_process_error_maps_to_structured_codes() {
        use crate::daemon::resource_usage::KillProcessError;

        let cases = [
            (
                KillProcessError::InvalidPid { pid: 0 },
                IpcErrorCode::InvalidArgument,
                "INVALID_ARGUMENT",
            ),
            (
                KillProcessError::Protected {
                    pid: 1,
                    reason: "system",
                },
                IpcErrorCode::ProcessProtected,
                "PROCESS_PROTECTED",
            ),
            (
                KillProcessError::NotFound { pid: 99 },
                IpcErrorCode::ProcessNotFound,
                "PROCESS_NOT_FOUND",
            ),
            (
                KillProcessError::IdentityMismatch { pid: 42 },
                IpcErrorCode::ProcessIdentityMismatch,
                "PROCESS_IDENTITY_MISMATCH",
            ),
            (
                KillProcessError::PermissionDenied { pid: 7 },
                IpcErrorCode::PermissionDenied,
                "PERMISSION_DENIED",
            ),
        ];
        for (err, expected_code, expected_wire) in cases {
            let ipc = IpcError::from(err);
            assert_eq!(ipc.code, expected_code);
            assert_eq!(IpcErrorCode::from_code_str(expected_wire), expected_code);
            assert_eq!(ipc.code.to_string(), expected_wire);
        }
    }
}
