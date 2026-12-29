//! Settings commands for the daemon-owned remote desktop host.
//!
//! Implementation lives in `ferryx_rd_viewer::host`; the `#[tauri::command]` wrappers and
//! `DesktopNotificationActor` state extraction stay here.

use std::sync::Arc;
use tauri::{AppHandle, Runtime, State};

use super::error::IpcError;
use super::remote_desktop_host_mic::MicDriverAction;
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::RdHostState;

pub use ferryx_rd_viewer::host::follow_mic_stream;

#[tauri::command]
pub async fn cmd_rd_host_state<R: Runtime>(
    app: AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
) -> Result<RdHostState, IpcError> {
    ferryx_rd_viewer::host::host_state(&app, daemon.inner().as_ref()).await
}

#[tauri::command]
pub async fn cmd_rd_host_set<R: Runtime>(
    app: AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    enabled: bool,
    allow_input: bool,
    allow_clipboard: bool,
    allow_microphone: Option<bool>,
    allow_agent_control: Option<bool>,
) -> Result<RdHostState, IpcError> {
    ferryx_rd_viewer::host::host_set(
        &app,
        daemon.inner().as_ref(),
        enabled,
        allow_input,
        allow_clipboard,
        allow_microphone,
        allow_agent_control,
    )
    .await
}

#[tauri::command]
pub async fn cmd_rd_host_kick_agent<R: Runtime>(
    app: AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
) -> Result<RdHostState, IpcError> {
    ferryx_rd_viewer::host::host_kick_agent(&app, daemon.inner().as_ref()).await
}

#[tauri::command]
pub async fn cmd_rd_host_resolve_handoff<R: Runtime>(
    app: AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    request_id: Option<String>,
    outcome: Option<String>,
) -> Result<RdHostState, IpcError> {
    ferryx_rd_viewer::host::host_resolve_handoff(
        &app,
        daemon.inner().as_ref(),
        request_id,
        outcome,
    )
    .await
}

#[tauri::command]
pub async fn cmd_rd_host_mic_driver<R: Runtime>(
    app: AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    action: MicDriverAction,
) -> Result<RdHostState, IpcError> {
    ferryx_rd_viewer::host::host_mic_driver(&app, daemon.inner().as_ref(), action).await
}

#[tauri::command]
pub async fn cmd_rd_host_respond(
    daemon: State<'_, Arc<DaemonClient>>,
    request_id: String,
    approve: bool,
) -> Result<(), IpcError> {
    ferryx_rd_viewer::host::host_respond(daemon.inner().as_ref(), request_id, approve).await
}

/// Who the daemon says is talking now. Empty from a daemon without microphones.
pub async fn current_mic_guests(daemon: &DaemonClient) -> Vec<String> {
    ferryx_rd_viewer::host::current_mic_guests(daemon).await
}

/// Follows `rd-host-mic`: the tray shows who talks into this host's virtual microphone, and
/// every guest that starts talking raises one OS notification.
pub async fn follow_mic_guests<R: Runtime>(
    app: &AppHandle<R>,
    talking: &mut Vec<String>,
    current: Vec<String>,
) {
    let actor = tauri::Manager::try_state::<crate::notification::DesktopNotificationActor>(app)
        .map(|state| state.inner().0.clone());
    ferryx_rd_viewer::host::follow_mic_guests(app, talking, current, actor.as_ref()).await;
}
