//! Supervisor panel and prompt events relayed to desktop subscribers.

use super::*;

/// Whether `observation` shows another prompt occurrence (or none) than the last one seen for its
/// session. Bounded by forgetting everything past [PROMPT_MOVED_SESSIONS] sessions: a forgotten
/// session only costs one spare push.
pub(super) fn prompt_moved(
    shown: &mut HashMap<String, Option<String>>,
    observation: &crate::agent_control::events::AgentObservation,
) -> bool {
    if shown.get(&observation.session_id) == Some(&observation.prompt_id) {
        return false;
    }
    if shown.len() >= PROMPT_MOVED_SESSIONS && !shown.contains_key(&observation.session_id) {
        shown.clear();
    }
    shown.insert(
        observation.session_id.clone(),
        observation.prompt_id.clone(),
    );
    true
}

/// Tells the owner panel that `session_id`'s agent died mid-turn, from the release telemetry
/// alone: the fresh fleet entry (which carries `health: failed`) goes out as `panel.session`.
pub(super) fn publish_failed_session(server: &Arc<DaemonServer>, session_id: &str) {
    let state = Arc::clone(&server.remote_state);
    let session_id = session_id.to_string();
    ferryx_foundation::task::spawn(async move {
        if let Some(session) = crate::hub_runtime::local_fleet_session(&state, &session_id).await {
            crate::hub_runtime::publish_panel_session(&session);
        }
    });
}

pub(super) const PROMPT_MOVED_SESSIONS: usize = 256;

/// Sends `session_id`'s fresh local fleet entry to the desktop as a `panel.session`
/// `supervisor_panel_event`. A timed-out read emits `panel.resync` so the panel can reload.
pub(super) async fn relay_panel_session(
    state: Arc<RemoteGatewayState>,
    session_id: String,
    desktop: broadcast::Sender<DaemonRemoteEvent>,
    transitions: Arc<parking_lot::Mutex<crate::remote::machine_events::PanelTransitions>>,
) {
    let read = tokio::time::timeout(
        crate::remote::machine_events::PANEL_SESSION_READ,
        crate::hub_runtime::local_fleet_session(&state, &session_id),
    );
    let session = match read.await {
        Ok(Some(session)) => session,
        Ok(None) => return,
        Err(_) => {
            transitions.lock().clear();
            emit_panel_resync(&desktop, "sessionReadTimeout");
            return;
        }
    };
    let payload = serde_json::json!({
        "type": "panel.session",
        "sessionRef": session.session_ref,
        "session": session,
    });
    let _ = desktop.send(DaemonRemoteEvent {
        event: SUPERVISOR_PANEL_EVENT.to_string(),
        payload: payload.clone(),
    });
    // Notify the push decision gate when a local pane leaves `needsYou` (e.g., acknowledged or
    // answered on the desktop) so any batched phone push for this session is cancelled.
    let _ = state.handle_panel_frame(&payload).await;
}

pub(super) fn emit_panel_resync(desktop: &broadcast::Sender<DaemonRemoteEvent>, reason: &str) {
    let _ = desktop.send(panel_resync_event(reason));
}

/// The `panel.resync` frame that makes the desktop panel reload its snapshot.
pub(super) fn panel_resync_event(reason: &str) -> DaemonRemoteEvent {
    DaemonRemoteEvent {
        event: SUPERVISOR_PANEL_EVENT.to_owned(),
        payload: serde_json::json!({ "type": "panel.resync", "reason": reason }),
    }
}

/// The desktop event name the UI's `onSupervisorPanelEvent` listens for.
pub(crate) const SUPERVISOR_PANEL_EVENT: &str = "supervisor_panel_event";

/// The desktop event for one `agentPromptChanged` frame. A frame that is not a JSON object is
/// logged and skipped: relaying it as a null payload would tell no row anything.
pub(super) fn prompt_changed_event(frame: &str) -> Option<DaemonRemoteEvent> {
    match serde_json::from_str::<serde_json::Value>(frame) {
        Ok(payload) if payload.is_object() => Some(DaemonRemoteEvent {
            event: crate::agent_control::events::AGENT_PROMPT_CHANGED_FRAME.to_string(),
            payload,
        }),
        Ok(_) => {
            tracing::warn!(
                frame,
                "agentPromptChanged frame is not an object; not relayed"
            );
            None
        }
        Err(error) => {
            tracing::warn!(%error, "agentPromptChanged frame is not JSON; not relayed");
            None
        }
    }
}
