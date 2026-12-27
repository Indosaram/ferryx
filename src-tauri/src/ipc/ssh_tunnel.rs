//! Desktop Tauri command shims for SSH tunnels; the `TunnelDaemon` trait, refusal/validation
//! gates, and host-mutation compensation state machine live in [`ferryx_ssh::ipc_tunnel`].

#[cfg(feature = "desktop")]
use crate::ipc::IpcError;
#[cfg(feature = "desktop")]
use crate::ssh::tunnel::TunnelHostIdentity;
pub use ferryx_ssh::ipc_tunnel::*;

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_tunnel_list(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
) -> Result<crate::daemon::protocol::TunnelListResponse, IpcError> {
    list_with(daemon_client.inner().as_ref()).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_tunnel_start(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    request: crate::daemon::protocol::TunnelStartRequest,
) -> Result<crate::daemon::protocol::TunnelStartResponse, IpcError> {
    start_with(daemon_client.inner().as_ref(), request).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_tunnel_stop(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    request: crate::daemon::protocol::TunnelStopRequest,
) -> Result<crate::daemon::protocol::TunnelStopResponse, IpcError> {
    stop_with(daemon_client.inner().as_ref(), request).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_tunnel_invalidate_host(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    host_id: String,
    host_revision: u64,
    identity: Option<TunnelHostIdentity>,
) -> Result<crate::daemon::protocol::TunnelInvalidateHostResponse, IpcError> {
    invalidate_host_with(
        daemon_client.inner().as_ref(),
        host_id,
        host_revision,
        identity,
    )
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_tunnel_specs_reset(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
) -> Result<crate::daemon::protocol::TunnelSpecsResetResponse, IpcError> {
    specs_reset_with(daemon_client.inner().as_ref()).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_tunnel_forget_host(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    host_id: String,
) -> Result<crate::daemon::protocol::TunnelForgetHostResponse, IpcError> {
    forget_host_with(daemon_client.inner().as_ref(), host_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_tunnel_specs_save(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    request: crate::daemon::protocol::TunnelSpecsSaveRequest,
) -> Result<crate::daemon::protocol::TunnelSpecsSaveResponse, IpcError> {
    specs_save_with(daemon_client.inner().as_ref(), request).await
}
