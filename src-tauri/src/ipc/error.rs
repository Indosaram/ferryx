use serde_json::json;

pub use ferryx_foundation::ipc_error::*;

#[cfg(feature = "native-terminal")]
impl From<crate::native_terminal::NativeTerminalError> for IpcError {
    fn from(error: crate::native_terminal::NativeTerminalError) -> Self {
        let message = error.to_string();
        let code = match error {
            // A pane whose surface was released races its own in-flight geometry updates during a
            // tab switch. The frontend recognises this code and drops the update silently.
            crate::native_terminal::NativeTerminalError::SessionDetached(_) => {
                IpcErrorCode::SessionNotFound
            }
            crate::native_terminal::NativeTerminalError::GpuAdapterUnavailable(_)
            | crate::native_terminal::NativeTerminalError::GpuDeviceUnavailable(_)
            | crate::native_terminal::NativeTerminalError::GpuSurfaceUnsupported(_) => {
                return Self::new(IpcErrorCode::NativeRendererUnavailable, message)
                    .with_details(json!({ "source": "wgpu", "kind": "renderer_unavailable" }));
            }
            _ => IpcErrorCode::InternalError,
        };
        Self::new(code, message)
    }
}

impl From<crate::browser::BrowserError> for IpcError {
    fn from(error: crate::browser::BrowserError) -> Self {
        let message = error.to_string();
        let code = match error {
            crate::browser::BrowserError::NotFound(_) => IpcErrorCode::BrowserNotFound,
            crate::browser::BrowserError::WebviewNotFound(_) => IpcErrorCode::WebviewNotFound,
            crate::browser::BrowserError::InvalidUrl(_) => IpcErrorCode::BrowserUrlInvalid,
            crate::browser::BrowserError::SchemeDenied(_) => IpcErrorCode::BrowserUrlSchemeDenied,
            crate::browser::BrowserError::InvalidBounds => IpcErrorCode::BrowserBoundsInvalid,
            crate::browser::BrowserError::UnsupportedProfile(_) => IpcErrorCode::InvalidArgument,
            crate::browser::BrowserError::CreateFailed(_) => IpcErrorCode::BrowserCreateFailed,
            crate::browser::BrowserError::NavigationFailed(_) => {
                IpcErrorCode::BrowserNavigationFailed
            }
            crate::browser::BrowserError::HistoryFailed(_) => IpcErrorCode::BrowserHistoryFailed,
            crate::browser::BrowserError::FindFailed(_) => IpcErrorCode::BrowserFindFailed,
            crate::browser::BrowserError::DownloadCancelled => {
                IpcErrorCode::BrowserDownloadCancelled
            }
            crate::browser::BrowserError::DownloadFailed(_) => IpcErrorCode::BrowserDownloadFailed,
            crate::browser::BrowserError::CookieImport(_) => {
                IpcErrorCode::BrowserCookieImportFailed
            }
            crate::browser::BrowserError::CloseFailed(_) => IpcErrorCode::BrowserCloseFailed,
            crate::browser::BrowserError::AutomationSnapshotStale => IpcErrorCode::BrowserStaleRef,
            crate::browser::BrowserError::AutomationTargetNotFound(_) => {
                IpcErrorCode::BrowserInvalidReference
            }
            crate::browser::BrowserError::AutomationFailed(_) => {
                IpcErrorCode::BrowserAutomationFailed
            }
            crate::browser::BrowserError::CliUnavailable(_) => IpcErrorCode::BrowserCliUnavailable,
            // The dialog's type and text, so the caller can answer it or set a policy.
            crate::browser::BrowserError::DialogBlocking {
                kind,
                message: text,
            } => {
                return Self::new(IpcErrorCode::BrowserDialogBlocking, message)
                    .with_details(json!({ "type": kind, "message": text }));
            }
            crate::browser::BrowserError::PlatformUnsupported(_) => IpcErrorCode::Unsupported,
            // The typed reason, so a caller tells an old engine from a frame it may not enter.
            crate::browser::BrowserError::AutomationUnsupported(limit) => {
                return Self::new(IpcErrorCode::Unsupported, message)
                    .with_details(json!({ "reason": limit.as_token() }));
            }
            crate::browser::BrowserError::Internal(_) => IpcErrorCode::InternalError,
            // Keeps the authority code and details (pairing command, epochs, tool).
            crate::browser::BrowserError::Authority(error) => return Self::from(error),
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
    fn test_browser_error_conversion_maps_to_recovery_codes() {
        use crate::browser::BrowserError;

        let stale_err = IpcError::from(BrowserError::AutomationSnapshotStale);
        assert_eq!(stale_err.code, IpcErrorCode::BrowserStaleRef);
        assert_eq!(
            serde_json::to_string(&stale_err.code).unwrap(),
            "\"BROWSER_STALE_REF\""
        );

        let not_found_ref = IpcError::from(BrowserError::AutomationTargetNotFound("e-1".into()));
        assert_eq!(not_found_ref.code, IpcErrorCode::BrowserInvalidReference);
        assert_eq!(
            serde_json::to_string(&not_found_ref.code).unwrap(),
            "\"BROWSER_INVALID_REFERENCE\""
        );

        let not_found_browser = IpcError::from(BrowserError::NotFound("b-1".into()));
        assert_eq!(not_found_browser.code, IpcErrorCode::BrowserNotFound);

        let cancelled = IpcError::from(BrowserError::DownloadCancelled);
        assert_eq!(cancelled.code, IpcErrorCode::BrowserDownloadCancelled);
        assert_eq!(
            serde_json::to_string(&cancelled.code).unwrap(),
            "\"BROWSER_DOWNLOAD_CANCELLED\""
        );

        let failed = IpcError::from(BrowserError::DownloadFailed("HTTP 500".into()));
        assert_eq!(failed.code, IpcErrorCode::BrowserDownloadFailed);

        let unsupported = IpcError::from(BrowserError::PlatformUnsupported("linux".into()));
        assert_eq!(unsupported.code, IpcErrorCode::Unsupported);
        assert_eq!(
            serde_json::to_string(&unsupported.code).unwrap(),
            "\"UNSUPPORTED\""
        );

        let profile_err = IpcError::from(BrowserError::UnsupportedProfile("profile-x".into()));
        assert_eq!(profile_err.code, IpcErrorCode::InvalidArgument);
        assert_eq!(
            serde_json::to_string(&profile_err.code).unwrap(),
            "\"INVALID_ARGUMENT\""
        );
        assert!(profile_err.message.contains("profile-x"));
    }

    #[test]
    fn test_browser_authority_error_keeps_its_code_and_details() {
        use crate::browser::agent::{AuthorityError, ControllerId, BROWSER_CONTROLLER_REVOKED};
        use crate::browser::BrowserError;

        let controller = ControllerId::generate();
        let err = IpcError::from(BrowserError::Authority(AuthorityError::Revoked {
            controller,
        }));
        let value = serde_json::to_value(&err).unwrap();
        assert_eq!(value["code"], BROWSER_CONTROLLER_REVOKED);
        assert_eq!(value["details"]["controllerId"], controller.to_string());
    }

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
