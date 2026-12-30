//! Supervisor hub gateway seam so `ferryx-remote-gateway` works identically with or without
//! `ferryx-hub`, without taking any dependency on `ferryx-hub`.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, OnceLock};

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use axum::Router;
use ferryx_agent_control_proto::AgentControlOp;
use ferryx_hub_proto::supervisor::panel_contract::FleetSession;
use ferryx_hub_proto::supervisor::recovery::CardError;
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::remote::state::RemoteGatewayState;

const LOCAL_FLEET_LABEL: &str = "This computer";

/// Single process-wide owner panel event channel shared by both the hub runtime and thin builds.
///
/// Owning the channel here guarantees subscribers attached before bridge registration observe
/// every panel frame published afterward, with zero split-brain between hub and gateway crates.
pub static PANEL_EVENTS: LazyLock<broadcast::Sender<Value>> =
    LazyLock::new(|| broadcast::channel(256).0);

/// Subscribes to owner-scoped panel frames published from now on.
pub fn subscribe_panel_events() -> broadcast::Receiver<Value> {
    PANEL_EVENTS.subscribe()
}

/// Type-erased handle for recording a completed owner prompt answer with the supervisor autonomy
/// tracker.
pub struct PendingOwnerAnswerHandle(Option<Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>>);

impl PendingOwnerAnswerHandle {
    pub fn new<F>(record: F) -> Self
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        Self(Some(Box::new(move || Box::pin(record))))
    }

    pub fn noop() -> Self {
        Self(None)
    }

    pub async fn recorded(mut self) {
        if let Some(record) = self.0.take() {
            record().await;
        }
    }
}

/// How an absent `supervisorId` query/body field should be resolved by hosted-bot admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbsentBotMode {
    /// Local / device HTTP routes: absent means the machine's hosted bot.
    Hosted,
    /// Paired peer routes: absent means the `default` bot.
    Default,
}

/// Gateway-facing seam implemented by `src-tauri::hub_runtime` when `feature = "hub"` is enabled.
pub trait SupervisorGatewayBridge: Send + Sync + 'static {
    fn supervisor_available(&self) -> bool;

    fn supervisor_capabilities(&self) -> &'static [&'static str];

    fn mount_routes(
        &self,
        router: Router<Arc<RemoteGatewayState>>,
    ) -> Router<Arc<RemoteGatewayState>>;

    fn run_with_admission(&self, request: Request, next: Next) -> BoxFuture<'static, Response>;

    fn mark_committed(&self);

    fn check_hosted_bot_http<'a>(
        &'a self,
        state: &'a RemoteGatewayState,
        query_supervisor_id: Option<String>,
        body_supervisor_id: Option<String>,
        is_recovery_card: bool,
        absent: AbsentBotMode,
    ) -> BoxFuture<'a, Result<(), Response>>;

    fn note_lane_keystrokes(&self, session_id: &str, now_ms: u64);

    fn note_agent_control_input(&self, op: &AgentControlOp);

    fn note_relay_published(&self);

    fn subscribe_panel_events(&self) -> broadcast::Receiver<Value> {
        PANEL_EVENTS.subscribe()
    }

    fn local_fleet_session<'a>(
        &'a self,
        state: &'a Arc<RemoteGatewayState>,
        session_id: &'a str,
    ) -> BoxFuture<'a, Option<FleetSession>>;

    fn owner_answer_of(&self, op: &AgentControlOp) -> Option<PendingOwnerAnswerHandle>;

    fn owner_prompt_answer_of(
        &self,
        session_id: &str,
        prompt_id: &str,
        key: Option<&str>,
    ) -> Option<PendingOwnerAnswerHandle>;

    fn forwarded_owner_answer_of(
        &self,
        host_id: &str,
        op: &AgentControlOp,
    ) -> Option<PendingOwnerAnswerHandle>;

    fn answer_recovery_card<'a>(
        &'a self,
        prompt_id: &'a str,
        option_index: Option<u32>,
    ) -> BoxFuture<'a, Option<Result<(), CardError>>>;

    fn lane_lifecycle_read<'a>(&'a self) -> BoxFuture<'a, Result<(u16, Value), String>>;
    /// One lifecycle `apply`, routed like the desktop's: to the supervisor holder when this
    /// machine is a standby.
    fn lane_lifecycle_apply<'a>(
        &'a self,
        request: Value,
    ) -> BoxFuture<'a, Result<(u16, Value), String>>;
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Thin-build / default local fleet session projection using `ferryx_hub_proto::fleet::merge_sessions`.
pub async fn default_local_fleet_session(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Option<FleetSession> {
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

/// Default supervisor bridge when `feature = "hub"` is disabled or unregistered.
pub struct DisabledSupervisorBridge;

impl SupervisorGatewayBridge for DisabledSupervisorBridge {
    fn supervisor_available(&self) -> bool {
        false
    }

    fn supervisor_capabilities(&self) -> &'static [&'static str] {
        &[]
    }

    fn mount_routes(
        &self,
        router: Router<Arc<RemoteGatewayState>>,
    ) -> Router<Arc<RemoteGatewayState>> {
        router
    }

    fn run_with_admission(&self, request: Request, next: Next) -> BoxFuture<'static, Response> {
        Box::pin(next.run(request))
    }

    fn mark_committed(&self) {}

    fn check_hosted_bot_http<'a>(
        &'a self,
        _state: &'a RemoteGatewayState,
        _query_supervisor_id: Option<String>,
        _body_supervisor_id: Option<String>,
        _is_recovery_card: bool,
        _absent: AbsentBotMode,
    ) -> BoxFuture<'a, Result<(), Response>> {
        Box::pin(async { Ok(()) })
    }

    fn note_lane_keystrokes(&self, _session_id: &str, _now_ms: u64) {}

    fn note_agent_control_input(&self, _op: &AgentControlOp) {}

    fn note_relay_published(&self) {}

    fn local_fleet_session<'a>(
        &'a self,
        state: &'a Arc<RemoteGatewayState>,
        session_id: &'a str,
    ) -> BoxFuture<'a, Option<FleetSession>> {
        Box::pin(default_local_fleet_session(state, session_id))
    }

    fn owner_answer_of(&self, _op: &AgentControlOp) -> Option<PendingOwnerAnswerHandle> {
        None
    }

    fn owner_prompt_answer_of(
        &self,
        _session_id: &str,
        _prompt_id: &str,
        _key: Option<&str>,
    ) -> Option<PendingOwnerAnswerHandle> {
        None
    }

    fn forwarded_owner_answer_of(
        &self,
        _host_id: &str,
        _op: &AgentControlOp,
    ) -> Option<PendingOwnerAnswerHandle> {
        None
    }

    fn answer_recovery_card<'a>(
        &'a self,
        _prompt_id: &'a str,
        _option_index: Option<u32>,
    ) -> BoxFuture<'a, Option<Result<(), CardError>>> {
        Box::pin(async { None })
    }

    fn lane_lifecycle_read<'a>(&'a self) -> BoxFuture<'a, Result<(u16, Value), String>> {
        Box::pin(async { Err("HUB_FEATURE_NOT_COMPILED".to_string()) })
    }

    fn lane_lifecycle_apply<'a>(
        &'a self,
        _request: Value,
    ) -> BoxFuture<'a, Result<(u16, Value), String>> {
        Box::pin(async { Err("HUB_FEATURE_NOT_COMPILED".to_string()) })
    }
}

static SUPERVISOR_BRIDGE: OnceLock<Arc<dyn SupervisorGatewayBridge>> = OnceLock::new();
static DISABLED_SUPERVISOR_BRIDGE: DisabledSupervisorBridge = DisabledSupervisorBridge;

/// Registers the process-wide supervisor gateway bridge (idempotent: first registration wins).
pub fn register_supervisor_gateway_bridge(bridge: Arc<dyn SupervisorGatewayBridge>) {
    let _ = SUPERVISOR_BRIDGE.set(bridge);
}

/// Returns the registered supervisor gateway bridge, or [`DisabledSupervisorBridge`] if none is
/// set.
pub fn supervisor_gateway_bridge() -> &'static dyn SupervisorGatewayBridge {
    SUPERVISOR_BRIDGE
        .get()
        .map(|bridge| bridge.as_ref())
        .unwrap_or(&DISABLED_SUPERVISOR_BRIDGE)
}
