//! Minimal `hub_runtime` facade compiled when `--no-default-features` disables the `hub`
//! feature (thin headless daemon / relay / account binaries).
//!
//! Keeps local fleet session reporting (`panel.session` frames for paired desktops and phones)
//! active through `ferryx_hub_proto::fleet::merge_sessions` while refusing hub-hosting CLI/RPC
//! entry points with `HUB_FEATURE_NOT_COMPILED`.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::agent_control::AgentControlOp;
use crate::daemon::server::DaemonServer;
use crate::paired_host::service::PairedHostService;
use crate::remote::state::RemoteGatewayState;

/// Wire code returned when a caller invokes a supervisor hub feature on a thin build.
pub const HUB_FEATURE_NOT_COMPILED: &str = "HUB_FEATURE_NOT_COMPILED";

const LOCAL_FLEET_LABEL: &str = "This computer";

use ferryx_remote_gateway::supervisor_bridge::PANEL_EVENTS;

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub async fn start(_server: Arc<DaemonServer>) -> Result<(), String> {
    Ok(())
}

pub fn run_hub_cli(_args: &[String]) -> i32 {
    eprintln!("{HUB_FEATURE_NOT_COMPILED}: hub requires the hub feature");
    2
}

pub fn run_mcp(_args: &[String]) -> i32 {
    eprintln!("{HUB_FEATURE_NOT_COMPILED}: mcp requires the hub feature");
    2
}

pub fn supervisor_available() -> bool {
    false
}

pub async fn with_admission<F: std::future::Future>(request: F) -> F::Output {
    request.await
}

pub fn reset_admission() {}

pub fn spawn_chat_runtime(_state: &Arc<RemoteGatewayState>) {}

pub async fn relay_holder_events(
    _service: PairedHostService,
    _desktop: Arc<dyn Fn(&'static str, Value) + Send + Sync>,
) {
}

pub fn note_relay_published() {}

pub fn note_lane_keystrokes(_session_id: &str, _now_ms: u64) {}

pub fn note_agent_control_input(_op: &AgentControlOp) {}

pub fn mark_committed() {}

pub fn hand_over_cron(
    _exiting: bool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(std::future::ready(()))
}

pub fn settle_cron_before_exit() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
{
    Box::pin(std::future::ready(()))
}

pub fn subscribe_panel_events() -> broadcast::Receiver<Value> {
    PANEL_EVENTS.subscribe()
}

pub fn publish_panel_session(session: &ferryx_hub_proto::supervisor::panel_contract::FleetSession) {
    let _ = PANEL_EVENTS.send(json!({
        "type": "panel.session",
        "sessionRef": session.session_ref,
        "session": session,
    }));
}

#[cfg(feature = "test-support")]
pub fn publish_panel_decision(
    session_ref: &ferryx_hub_proto::supervisor::panel_contract::SessionRef,
    decision: Option<&ferryx_hub_proto::supervisor::panel_contract::Escalation>,
) {
    let _ = PANEL_EVENTS.send(json!({
        "type": "panel.decision",
        "sessionRef": session_ref,
        "decision": decision,
    }));
}

#[cfg(feature = "test-support")]
pub fn publish_panel_action(action: &ferryx_hub_proto::supervisor::panel_contract::ActionEntry) {
    let _ = PANEL_EVENTS.send(json!({ "type": "panel.action", "action": action }));
}

#[cfg(feature = "test-support")]
pub fn publish_panel_rules(rules: &[ferryx_hub_proto::supervisor::panel_contract::StandingRule]) {
    let _ = PANEL_EVENTS.send(json!({ "type": "panel.rules", "rules": rules }));
}

pub async fn local_fleet_session(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Option<ferryx_hub_proto::supervisor::panel_contract::FleetSession> {
    if state
        .machine_services
        .as_ref()
        .is_some_and(|services| !services.sessions.shown_to_people(session_id))
    {
        return None;
    }
    let read = crate::remote::server::agent_control_service::handle(
        state,
        AgentControlOp::Read {
            session_id: session_id.to_string(),
        },
    )
    .await
    .ok()?;
    let entry = read.get("session")?.clone();
    let host_id = crate::remote::reference_chat::files::reference_host_id();
    let one = ferryx_hub_proto::fleet::InventoryEntry {
        host_id: host_id.clone(),
        sessions: vec![entry],
        error: None,
        stale: false,
    };
    let labels = HashMap::from([(host_id, LOCAL_FLEET_LABEL.to_string())]);
    ferryx_hub_proto::fleet::merge_sessions(&labels, &[one], unix_ms()).pop()
}

pub async fn overlay_paired_session(
    session: ferryx_hub_proto::supervisor::panel_contract::FleetSession,
) -> ferryx_hub_proto::supervisor::panel_contract::FleetSession {
    session
}

pub async fn agent_memory_block(
    _state: &Arc<RemoteGatewayState>,
    _cwd: String,
    _session_id: Option<String>,
) -> Option<String> {
    None
}

pub async fn supervisor_worker_report(_report: (String, String, String)) -> Value {
    json!({
        "ok": false,
        "code": HUB_FEATURE_NOT_COMPILED,
        "message": "supervisor hub is not compiled in this build",
    })
}

pub fn announce_worker_report(_state: &RemoteGatewayState, _reply: &Value) -> bool {
    false
}

pub async fn lane_lifecycle_local(
    _operation: &str,
    _body: Value,
) -> Result<(u16, Value), &'static str> {
    Err(HUB_FEATURE_NOT_COMPILED)
}

pub mod panel_autonomy {
    use crate::agent_control::AgentControlOp;

    pub struct PendingOwnerAnswer;

    impl PendingOwnerAnswer {
        pub async fn recorded(self) {}
    }

    pub fn typed_answer_of(_session_id: &str, _bytes: &[u8]) -> Option<PendingOwnerAnswer> {
        None
    }

    pub fn owner_answer_of(_op: &AgentControlOp) -> Option<PendingOwnerAnswer> {
        None
    }

    pub fn owner_prompt_answer_of(
        _session_id: &str,
        _prompt_id: &str,
        _key: Option<&str>,
    ) -> Option<PendingOwnerAnswer> {
        None
    }

    pub fn forwarded_owner_answer_of(
        _host_id: &str,
        _op: &AgentControlOp,
    ) -> Option<PendingOwnerAnswer> {
        None
    }

    pub async fn answer_recovery_card(
        _prompt_id: &str,
        _option_index: Option<u32>,
    ) -> Option<Result<(), ferryx_hub_proto::supervisor::recovery::CardError>> {
        None
    }
}
