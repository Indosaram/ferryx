//! The Chromium engine's install state as the UI sees it: typed install errors, update checks,
//! and rollback.

use crate::browser::engine_install::{self, InstallError};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use tauri::AppHandle;

/// `BROWSER_ENGINE_INSTALL_FAILED` with the typed reason in `details`, except where an existing
/// code says it better (no build for this platform).
pub fn install_error(error: InstallError) -> IpcError {
    let code = match error {
        InstallError::Unsupported { .. } => IpcErrorCode::UnsupportedCapability,
        _ => IpcErrorCode::BrowserEngineInstallFailed,
    };
    let details = serde_json::to_value(&error).unwrap_or(serde_json::Value::Null);
    IpcError::new(code, error.to_string()).with_details(details)
}

/// Asks the on-demand manifest (the upgrade channel beside the bundled engine) whether it offers
/// an engine other than the active one. Only this explicit check reaches the network; the
/// install itself is `cmd_browser_engine_install`.
pub async fn cmd_browser_engine_check_update<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<engine_install::UpdateCheck, IpcError> {
    let data_dir = crate::ipc_browser::engine_data_dir(&app)?;
    let installed = ferryx_foundation::blocking::run_blocking(move || {
        let status = engine_install::status(&data_dir, crate::ipc_browser::ENGINE_EXECUTABLE);
        Ok(match status {
            engine_install::EngineStatus::Installed { version, .. } => Some(version),
            _ => None,
        })
    })
    .await?;
    engine_install::check_update(installed.as_deref())
        .await
        .map_err(install_error)
}

/// Makes the previously installed engine active again. New tabs (and engines started after
/// their profile's last tab closed) use it.
pub async fn cmd_browser_engine_rollback<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<engine_install::EngineStatus, IpcError> {
    let _guard = crate::ipc_browser::ENGINE_PROVISION_LOCK.lock().await;
    let data_dir = crate::ipc_browser::engine_data_dir(&app)?;
    let status = ferryx_foundation::blocking::run_blocking(move || {
        engine_install::rollback(&data_dir, crate::ipc_browser::ENGINE_EXECUTABLE)
            .map_err(install_error)
    })
    .await?;
    // Recompute inactive reason *after* rollback swaps the active engine on disk.
    let inactive = crate::ipc_browser::engine_inactive_reason(&app);
    Ok(engine_install::mark_inactive(status, inactive))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_errors_carry_their_reason_in_details() {
        let error = install_error(InstallError::BadSignature);
        assert_eq!(error.code, IpcErrorCode::BrowserEngineInstallFailed);
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "reason": "badSignature" }))
        );
        let error = install_error(InstallError::DiskFull {
            detail: "no space".into(),
        });
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "reason": "diskFull", "detail": "no space" }))
        );
        let error = install_error(InstallError::Unsupported {
            platform: "linux".into(),
        });
        assert_eq!(error.code, IpcErrorCode::UnsupportedCapability);
    }
}
