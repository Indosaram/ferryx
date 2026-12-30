//! Pending daemon update commands (todo 9): the "Restart terminals now" action and its re-read.
//! Both talk to the previous daemon only over the frozen control channel.

use super::error::IpcError;
use crate::daemon::client::{DaemonClient, DaemonUpdateControl as _};
use crate::daemon::crash_supervisor::RestartLog;
use crate::daemon::update_pending::RestartOutcome;
use serde::Serialize;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonUpdatePendingStatus {
    pub running_version: Option<String>,
    pub live_sessions: Option<u32>,
    pub retire_requested: bool,
}

/// Re-reads Inventory after CountChanged. RetireWhenIdle is never sent twice in one GUI run.
#[tauri::command]
pub async fn cmd_daemon_update_pending_status(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
) -> Result<DaemonUpdatePendingStatus, IpcError> {
    let pending = daemon_client.update_pending_status().await;
    Ok(DaemonUpdatePendingStatus {
        running_version: pending.running_version,
        live_sessions: pending.live_sessions,
        retire_requested: pending.retire_requested,
    })
}

/// Tauri event emitted whenever the deferred daemon upgrade notice appears or clears.
pub const DEFERRED_UPDATE_CHANGED_EVENT: &str = "daemon-deferred-update-changed";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeferredUpdateChangedPayload {
    pub banner: Option<String>,
}

/// Pushes deferred-upgrade banner changes directly to every desktop webview so the notice
/// appears and clears even while the window stays focused.
#[cfg(feature = "desktop")]
pub fn install_deferred_update_emitter<R: tauri::Runtime>(app_handle: &tauri::AppHandle<R>) {
    use tauri::Emitter as _;
    let handle = app_handle.clone();
    crate::daemon::client::register_deferred_upgrade_listener(Arc::new(move |banner| {
        let _ = handle.emit(
            DEFERRED_UPDATE_CHANGED_EVENT,
            DeferredUpdateChangedPayload { banner },
        );
    }));
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSupervisionStatus {
    pub banner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred_update_banner: Option<String>,
}

/// The newest crash-supervisor refusal from `daemon-crash.log`, plus any active deferred-upgrade
/// notice while a handover is waiting for busy work to finish. Not routed through the daemon: the
/// daemon is down exactly when crash supervision status is needed.
#[tauri::command]
pub async fn cmd_daemon_supervision_status() -> Result<DaemonSupervisionStatus, IpcError> {
    crate::ipc::run_blocking(|| {
        Ok(DaemonSupervisionStatus {
            banner: RestartLog::for_runtime().and_then(|log| log.latest_banner()),
            deferred_update_banner: crate::daemon::client::deferred_upgrade_banner(),
        })
    })
    .await
}

/// Sends control Shutdown { confirm_live_sessions } exactly once, after the user confirmed n.
#[tauri::command]
pub async fn cmd_daemon_restart_previous_terminals(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    confirm_live_sessions: u32,
) -> Result<RestartOutcome, IpcError> {
    daemon_client
        .restart_previous_version_terminals(confirm_live_sessions)
        .await
}
