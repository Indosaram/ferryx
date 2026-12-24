//! Host and per-session resource sample, read from the daemon that owns the sessions.

use std::sync::Arc;

use tauri::State;

use crate::daemon::resource_usage::{HostResourceSnapshot, ProcessListSnapshot};
use crate::daemon::DaemonClient;
use crate::ipc::IpcError;

#[tauri::command]
pub async fn cmd_system_resources(
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<HostResourceSnapshot, IpcError> {
    daemon_client.inner().clone().resource_usage().await
}

#[tauri::command]
pub async fn cmd_system_processes(
    daemon_client: State<'_, Arc<DaemonClient>>,
    session_id: Option<String>,
) -> Result<ProcessListSnapshot, IpcError> {
    daemon_client
        .inner()
        .clone()
        .resource_processes(session_id)
        .await
}

#[tauri::command]
pub async fn cmd_system_kill_process(
    daemon_client: State<'_, Arc<DaemonClient>>,
    pid: u32,
    started_at: Option<u64>,
) -> Result<(), IpcError> {
    daemon_client
        .inner()
        .clone()
        .kill_process(pid, started_at)
        .await
}
