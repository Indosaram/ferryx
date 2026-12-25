#[cfg(any(target_os = "macos", test))]
use std::future::Future;
use std::sync::Arc;
#[cfg(any(target_os = "macos", test))]
use std::time::Duration;
use tauri::State;

use crate::daemon::DaemonClient;
#[cfg(any(target_os = "macos", test))]
use crate::ipc::IpcErrorCode;
use crate::ipc::{run_blocking, IpcError};
use crate::permissions::{
    current_host_platform, get_system_permissions_status_with_daemon,
    open_system_settings_for_target, OpenPermissionsSettingsResult, SystemPermissionsStatus,
};
#[cfg(not(target_os = "macos"))]
use crate::permissions::{request_accessibility, request_screen_recording};

#[cfg(any(target_os = "macos", test))]
const DAEMON_PERMISSION_RPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Awaits the daemon's own permission prompt. There is no fallback: a prompt raised by the GUI
/// process would grant Ferryx.app, not the daemon.
#[cfg(any(target_os = "macos", test))]
async fn daemon_prompt_result(
    reply: impl Future<Output = Result<Option<bool>, IpcError>>,
) -> Result<bool, IpcError> {
    match tokio::time::timeout(DAEMON_PERMISSION_RPC_TIMEOUT, reply).await {
        Ok(Ok(Some(granted))) => Ok(granted),
        Ok(Ok(None)) => Err(IpcError::new(
            IpcErrorCode::DaemonUpgradeRequired,
            "The running Ferryx Daemon cannot request permissions. Try again after it updates.",
        )),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(IpcError::new(
            IpcErrorCode::Timeout,
            "Ferryx Daemon did not answer the permission request. Try again.",
        )),
    }
}

#[tauri::command]
pub async fn cmd_permissions_get_platform() -> Result<String, IpcError> {
    Ok(current_host_platform().to_string())
}

#[tauri::command]
pub async fn cmd_permissions_get_status(
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<SystemPermissionsStatus, IpcError> {
    #[cfg(target_os = "macos")]
    let daemon_snapshot = {
        let client = daemon_client.inner().clone();
        match tokio::time::timeout(DAEMON_PERMISSION_RPC_TIMEOUT, client.permissions_status()).await
        {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(error)) => {
                tracing::debug!(%error, "daemon permissions query failed; reporting them as unknown");
                None
            }
            Err(_) => {
                tracing::debug!("daemon permissions query timed out; reporting them as unknown");
                None
            }
        }
    };
    #[cfg(not(target_os = "macos"))]
    let daemon_snapshot = {
        let _ = &daemon_client;
        None
    };

    run_blocking(move || Ok(get_system_permissions_status_with_daemon(daemon_snapshot))).await
}

#[tauri::command]
pub async fn cmd_permissions_open_settings(
    target: String,
) -> Result<OpenPermissionsSettingsResult, IpcError> {
    run_blocking(move || Ok(open_system_settings_for_target(&target))).await
}

#[tauri::command]
pub async fn cmd_permissions_request_accessibility(
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<bool, IpcError> {
    #[cfg(target_os = "macos")]
    {
        daemon_prompt_result(daemon_client.request_permission("accessibility")).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = &daemon_client;
        run_blocking(|| Ok(request_accessibility())).await
    }
}

#[tauri::command]
pub async fn cmd_permissions_request_screen_recording(
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<bool, IpcError> {
    #[cfg(target_os = "macos")]
    {
        daemon_prompt_result(daemon_client.request_permission("screen_recording")).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = &daemon_client;
        run_blocking(|| Ok(request_screen_recording())).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn daemon_prompt_without_an_answer_is_an_error() {
        let granted = daemon_prompt_result(async { Ok(Some(true)) })
            .await
            .expect("daemon answered");
        assert!(granted);

        let missing = daemon_prompt_result(async { Ok(None) })
            .await
            .expect_err("daemon without the capability");
        assert_eq!(missing.code, IpcErrorCode::DaemonUpgradeRequired);

        let failed = daemon_prompt_result(async { Err(IpcError::internal("socket closed")) })
            .await
            .expect_err("daemon failure");
        assert_eq!(failed.code, IpcErrorCode::InternalError);

        let silent = daemon_prompt_result(std::future::pending())
            .await
            .expect_err("daemon timeout");
        assert_eq!(silent.code, IpcErrorCode::Timeout);
    }
}
