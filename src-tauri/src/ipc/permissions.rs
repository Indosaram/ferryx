use std::sync::Arc;
use std::time::Duration;
use tauri::State;

use crate::daemon::DaemonClient;
use crate::ipc::{run_blocking, IpcError};
use crate::permissions::{
    current_host_platform, get_system_permissions_status_with_daemon,
    open_system_settings_for_target, request_accessibility, request_screen_recording,
    OpenPermissionsSettingsResult, SystemPermissionsStatus,
};

const DAEMON_PERMISSION_RPC_TIMEOUT: Duration = Duration::from_secs(2);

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
                tracing::debug!(%error, "daemon permissions query failed; falling back to local check");
                None
            }
            Err(_) => {
                tracing::debug!("daemon permissions query timed out; falling back to local check");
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
        let client = daemon_client.inner().clone();
        if let Ok(Ok(Some(granted))) = tokio::time::timeout(
            DAEMON_PERMISSION_RPC_TIMEOUT,
            client.request_permission("accessibility"),
        )
        .await
        {
            return Ok(granted);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = &daemon_client;
    run_blocking(|| Ok(request_accessibility())).await
}

#[tauri::command]
pub async fn cmd_permissions_request_screen_recording(
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<bool, IpcError> {
    #[cfg(target_os = "macos")]
    {
        let client = daemon_client.inner().clone();
        if let Ok(Ok(Some(granted))) = tokio::time::timeout(
            DAEMON_PERMISSION_RPC_TIMEOUT,
            client.request_permission("screen_recording"),
        )
        .await
        {
            return Ok(granted);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = &daemon_client;
    run_blocking(|| Ok(request_screen_recording())).await
}
