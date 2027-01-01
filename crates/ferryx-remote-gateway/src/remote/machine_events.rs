//! One machine-only sequence domain per workspace authority. Never use mirror event_tx.
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::broadcast;

pub struct MachineEvents {
    sequence: Mutex<u64>,
    resume_gap_pending: std::sync::atomic::AtomicBool,
    sender: broadcast::Sender<Value>,
    /// Bounds concurrent inventory construction independently of socket count.
    pub snapshot_slots: Arc<tokio::sync::Semaphore>,
    subscriptions: tokio::sync::watch::Sender<usize>,
    pub forwarders: tokio::sync::watch::Sender<usize>,
    pub owner_streams: tokio::sync::watch::Sender<usize>,
    socket_slots: tokio::sync::Semaphore,
    /// Retained by refresh workers after socket cancellation until native watches drain.
    pub watch_slots: Arc<tokio::sync::Semaphore>,
    /// Set once a daemon hand-over commits: every open events socket closes, so its subscriber
    /// reconnects to the successor instead of staying on this draining daemon.
    retired: tokio::sync::watch::Sender<bool>,
}

/// Test-only: every panel-channel frame a socket finished handling (sent or withheld), per
/// device, so a test knows a frame was decided before it publishes the next event.
#[cfg(any(test, feature = "test-support"))]
pub mod panel_frame_probe {
    use serde_json::Value;
    use std::collections::HashMap;
    use tokio::sync::mpsc;

    static HANDLED: parking_lot::Mutex<Option<HashMap<String, mpsc::UnboundedSender<Value>>>> =
        parking_lot::const_mutex(None);

    /// Starts recording the panel frames `device` handles from now on.
    pub fn watch(device: &str) -> mpsc::UnboundedReceiver<Value> {
        let (sender, receiver) = mpsc::unbounded_channel();
        HANDLED
            .lock()
            .get_or_insert_with(HashMap::new)
            .insert(device.to_owned(), sender);
        receiver
    }

    pub fn handled(device: &str, frame: &Value) {
        if let Some(sender) = HANDLED.lock().as_ref().and_then(|map| map.get(device)) {
            let _ = sender.send(frame.clone());
        }
    }
}

/// The event type of one session's state transition for the Supervisor panel.
pub const PANEL_SESSION_EVENT: &str = "panel.session";

/// What a paired supervisor needs beside an observation to tell a hung turn from one that is
/// slow or was stopped by the owner, and an idle agent from one that left its pane: the fleet
/// entry's fields of the same names.
#[derive(Default)]
struct TurnSigns {
    agent_reported_at_ms: Option<i64>,
    agent_released: Option<bool>,
    agent_present: Option<bool>,
    output_at_ms: Option<i64>,
    screen_working: Option<bool>,
}

impl TurnSigns {
    fn read(
        state: &super::state::RemoteGatewayState,
        observation: &crate::agent_control::events::AgentObservation,
        known_screen_working: Option<bool>,
    ) -> Self {
        use super::server::agent_control_service::agent_present;

        let session_id = &observation.session_id;
        // Only a working session is judged; another's screen is not worth reading.
        // When `local_fleet_session` already observed this session and computed
        // `screen_working`, reuse it instead of running `DetectionEngine::detect` twice.
        let screen_working = match observation.state {
            ferryx_agent_control_proto::AgentControlState::Working => {
                known_screen_working.or_else(|| {
                    state
                        .terminal_service
                        .output_hub()
                        .visible_screen_text(session_id)
                        .map(|screen| {
                            crate::daemon::agent_observer::screen_shows_turn(
                                &screen.text,
                                &screen.title,
                            )
                        })
                })
            }
            _ => None,
        };
        Self {
            agent_reported_at_ms: state.agent_observers.last_report(session_id),
            agent_released: state.agent_released(session_id),
            agent_present: agent_present(state, session_id, || {
                let hub = state.terminal_service.output_hub();
                Some(hub.visible_screen_text(session_id)?.text)
            }),
            output_at_ms: state.agent_observers.last_output(session_id),
            screen_working,
        }
    }
}

/// The `panel.session` frame for one agent observation.
///
/// Every machine socket gets the slim form: ids and state, never a prompt body. `session` (the
/// fleet entry with its pending prompt and last assistant line) is passed only for an owner
/// subscriber, which is what puts the question text on the wire for the owner alone.
fn panel_session_frame(
    host_id: &str,
    observation: &crate::agent_control::events::AgentObservation,
    signs: &TurnSigns,
    session: Option<&ferryx_hub_proto::supervisor::panel_contract::FleetSession>,
) -> String {
    let mut frame = observation.slim();
    frame["agentReportedAtMs"] = json!(signs.agent_reported_at_ms);
    frame["agentReleased"] = json!(signs.agent_released);
    frame["agentPresent"] = json!(signs.agent_present);
    frame["outputAtMs"] = json!(signs.output_at_ms);
    frame["screenWorking"] = json!(signs.screen_working);
    frame["type"] = json!(PANEL_SESSION_EVENT);
    frame["sequence"] = json!(observation.sequence);
    frame["sessionRef"] = json!(
        ferryx_hub_proto::supervisor::panel_contract::SessionRef::new(
            host_id,
            &observation.session_id
        )
    );
    if let Some(session) = session {
        frame["session"] = serde_json::to_value(session).unwrap_or(Value::Null);
    }
    frame.to_string()
}

/// The event type that tells a subscriber a session left this host (closed here, or its pane
/// went away): its row goes, at once rather than at the next resync.
pub const PANEL_SESSION_REMOVED_EVENT: &str = "panel.sessionRemoved";

/// The `panel.sessionRemoved` frame for one removed session. Ids only, as the slim frame.
pub fn panel_session_removed_frame(host_id: &str, session_id: &str) -> String {
    json!({
        "type": PANEL_SESSION_REMOVED_EVENT,
        "sessionRef": ferryx_hub_proto::supervisor::panel_contract::SessionRef::new(host_id, session_id),
    })
    .to_string()
}

/// Whether `text` is a peer's heartbeat, which the host answers itself on the socket.
fn is_heartbeat_ping(text: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok_and(|frame| frame["type"] == "heartbeat.ping")
}

/// Sessions removed while this socket ran, each with the agent bus head at its removal.
/// A reading of the session at or below that sequence is older than the removal: it is dropped,
/// so a `panel.session` still queued or in the owner read never follows `panel.sessionRemoved`
/// and brings the row back. A later reading (a reused id) passes.
#[derive(Default)]
pub struct PanelTombstones {
    removed: std::collections::HashMap<String, u64>,
}

impl PanelTombstones {
    pub fn removed(&mut self, session_id: &str, sequence: u64) {
        if self.removed.len() >= PANEL_TRANSITIONS_MAX {
            self.removed.clear();
        }
        self.removed.insert(session_id.to_owned(), sequence);
    }

    pub fn admits(&self, observation: &crate::agent_control::events::AgentObservation) -> bool {
        self.removed
            .get(&observation.session_id)
            .is_none_or(|floor| observation.sequence > *floor)
    }
}

/// The event type that tells a subscriber it may have missed panel frames and must re-read
/// `GET /api/v1/supervisor/panel`. It never carries a prompt body.
pub const PANEL_RESYNC_EVENT: &str = "panel.resync";

/// The `panel.resync` frame. `reason` is `lagged`, `backlog` or `sessionUnavailable`;
/// `skipped` is how many frames a lagged receiver lost; `session_ref` names the one session
/// whose owner frame could not be built.
pub fn panel_resync_frame(
    reason: &str,
    skipped: Option<u64>,
    session_ref: Option<&ferryx_hub_proto::supervisor::panel_contract::SessionRef>,
) -> String {
    json!({
        "type": PANEL_RESYNC_EVENT,
        "reason": reason,
        "skipped": skipped,
        "sessionRef": session_ref,
    })
    .to_string()
}

/// Transitions queued for the per-socket worker that reads the owner's fleet entry.
const PANEL_WORK_QUEUE: usize = 64;

pub use crate::remote::machine_protocol::{MutationFailedEvent, MUTATION_FAILED_EVENT};

/// The `mutation.failed` frame for a mutation the host acknowledged and then could not apply.
pub fn mutation_failed_frame(event: &MutationFailedEvent) -> String {
    let mut frame = serde_json::to_value(event).unwrap_or(Value::Null);
    frame["type"] = json!(MUTATION_FAILED_EVENT);
    frame.to_string()
}

/// How long the worker waits for one owner fleet read; under the two seconds a frame is due in.
pub const PANEL_SESSION_READ: std::time::Duration = std::time::Duration::from_millis(1500);

/// One transition after the owner read: `session` is the fleet entry, `failed` says the owner
/// read did not produce one (an owner frame without `session` is invalid, so it is never sent).
struct PanelWork {
    observation: crate::agent_control::events::AgentObservation,
    signs: TurnSigns,
    session: Option<ferryx_hub_proto::supervisor::panel_contract::FleetSession>,
    failed: bool,
}

/// The frame for `work`, decided at send time: `owner` is the device's current policy answer,
/// so a device that lost agent control while the read ran gets the slim frame and no body.
fn panel_work_frame(host_id: &str, work: &PanelWork, owner: bool) -> String {
    if owner && work.failed {
        return panel_resync_frame(
            "sessionUnavailable",
            None,
            Some(
                &ferryx_hub_proto::supervisor::panel_contract::SessionRef::new(
                    host_id,
                    &work.observation.session_id,
                ),
            ),
        );
    }
    panel_session_frame(
        host_id,
        &work.observation,
        &work.signs,
        work.session.as_ref().filter(|_| owner),
    )
}

/// The text of an owner-channel frame for this device right now: `None` unless the device
/// is currently an owner, so a decision's question never reaches anyone else.
fn owner_panel_frame(owner: bool, frame: &Value) -> Option<String> {
    owner.then(|| frame.to_string())
}

async fn push_text(socket: &mut axum::extract::ws::WebSocket, text: String) -> bool {
    matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            socket.send(axum::extract::ws::Message::Text(text.into())),
        )
        .await,
        Ok(Ok(()))
    )
}

/// One events socket's outgoing side. A device the owner has scoped receives only what its grant
/// covers; a scope change disconnects the device, so the flag is fixed for the socket's life.
struct Outbound {
    state: Arc<super::state::RemoteGatewayState>,
    device_id: String,
    scoped: bool,
}

impl Outbound {
    async fn send(&self, socket: &mut axum::extract::ws::WebSocket, text: String) -> bool {
        if !self.scoped {
            return push_text(socket, text).await;
        }
        match scoped_frame(&self.state, &self.device_id, &text).await {
            Some(text) => push_text(socket, text).await,
            None => true,
        }
    }
}

/// What a scoped device may receive of one events frame. A frame is checked by the sessions it
/// names, else by its workspace; one naming neither cannot be checked and is withheld, apart from
/// the heartbeat, resync notices and the (pruned) inventory boundary.
pub async fn scoped_frame(
    state: &Arc<super::state::RemoteGatewayState>,
    device_id: &str,
    text: &str,
) -> Option<String> {
    let mut frame: Value = serde_json::from_str(text).ok()?;
    let grant = state.device_grants.grant_for(device_id);
    let covers = |workspace: &str| {
        grant.as_ref().is_some_and(|grant| {
            grant.admits(workspace, None, crate::ssh::projects::is_remote(workspace))
        })
    };
    let kind = frame["type"].as_str().unwrap_or_default().to_owned();
    if kind == "inventoryInvalidated" {
        let payload = &mut frame["payload"];
        if let Some(rows) = payload["sessions"]["sessions"].as_array_mut() {
            rows.retain(|row| {
                let (Some(workspace), Some(session)) = (
                    row["workspaceId"].as_str(),
                    row["target"]["sessionId"].as_str(),
                ) else {
                    return false;
                };
                state.session_exposed_to_device(device_id, workspace, session)
            });
        }
        if let Some(rows) = payload["projects"]["projects"].as_array_mut() {
            rows.retain(|row| row["workspaceId"].as_str().is_some_and(covers));
        }
        for part in ["sessions", "projects"] {
            if let Some(ids) = payload[part]["unavailableWorkspaceIds"].as_array_mut() {
                ids.retain(|id| id.as_str().is_some_and(covers));
            }
        }
        return Some(frame.to_string());
    }
    let mut sessions = Vec::new();
    named_sessions(&frame, &mut sessions);
    if sessions.is_empty() {
        let allowed = kind == "heartbeat.pong"
            || kind == PANEL_RESYNC_EVENT
            || frame["workspaceId"].as_str().is_some_and(covers);
        return allowed.then(|| text.to_owned());
    }
    for session in sessions {
        let workspace = match frame["workspaceId"].as_str() {
            Some(workspace) => workspace.to_owned(),
            None => super::server::session_workspace(state, &session).await,
        };
        if !state.session_exposed_to_device(device_id, &workspace, &session) {
            return None;
        }
    }
    Some(text.to_owned())
}

/// Every session id a frame names, at any depth.
fn named_sessions(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                match (key.as_str(), value.as_str()) {
                    ("sessionId" | "backendSessionId", Some(id)) => out.push(id.to_owned()),
                    ("sessionRef", Some(id)) => {
                        out.push(id.rsplit(':').next().unwrap_or(id).to_owned())
                    }
                    _ => named_sessions(value, out),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| named_sessions(item, out)),
        _ => {}
    }
}

/// Remembers each session's last state, prompt and read flag so only a transition makes a frame.
/// An acknowledgement on an unchanged screen flips only `read`, and still makes one.
#[derive(Default)]
pub struct PanelTransitions {
    seen: std::collections::HashMap<
        String,
        (
            ferryx_agent_control_proto::AgentControlState,
            Option<String>,
            bool,
            Option<i64>,
        ),
    >,
}

/// Sessions remembered at once; past it the memory restarts and one spare frame per session is sent.
const PANEL_TRANSITIONS_MAX: usize = 1024;

impl PanelTransitions {
    /// Forgets every remembered reading, so the next observation of each session is a transition.
    pub fn remove(&mut self, session_id: &str) {
        self.seen.remove(session_id);
    }

    pub fn clear(&mut self) {
        self.seen.clear();
    }

    pub fn moved(&mut self, observation: &crate::agent_control::events::AgentObservation) -> bool {
        let reading = (
            observation.state,
            observation.prompt_id.clone(),
            observation.read,
            observation.lease_expires_at_ms,
        );
        if self.seen.get(&observation.session_id) == Some(&reading) {
            return false;
        }
        if self.seen.len() >= PANEL_TRANSITIONS_MAX
            && !self.seen.contains_key(&observation.session_id)
        {
            self.seen.clear();
        }
        self.seen.insert(observation.session_id.clone(), reading);
        true
    }
}

impl Default for MachineEvents {
    fn default() -> Self {
        Self::new(64)
    }
}

impl ferryx_agent_control::events::MachineEventSink for MachineEvents {
    fn sequence(&self) -> u64 {
        MachineEvents::sequence(self)
    }

    fn resume_sequence(&self, floor: u64) {
        MachineEvents::resume_sequence(self, floor)
    }

    fn publish_sequenced(
        &self,
        kind: &str,
        workspace: Option<&str>,
        session: Option<&str>,
        payload: Value,
    ) -> u64 {
        MachineEvents::publish_sequenced(self, kind, workspace, session, payload)
    }
}

impl MachineEvents {
    pub fn new(capacity: usize) -> Self {
        Self {
            sequence: Mutex::new(0),
            resume_gap_pending: std::sync::atomic::AtomicBool::new(false),
            sender: broadcast::channel(capacity).0,
            snapshot_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            subscriptions: tokio::sync::watch::channel(0).0,
            forwarders: tokio::sync::watch::channel(0).0,
            owner_streams: tokio::sync::watch::channel(0).0,
            socket_slots: tokio::sync::Semaphore::new(16),
            watch_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            retired: tokio::sync::watch::channel(false).0,
        }
    }

    /// Ends every events socket of this daemon with a Close frame, now and for any socket still
    /// opening. Called by the hand-over commit: the listener stops, but upgraded sockets would
    /// otherwise keep serving a stream the successor's sessions never reach.
    pub fn retire(&self) {
        self.retired.send_replace(true);
    }

    pub fn retirement(&self) -> tokio::sync::watch::Receiver<bool> {
        self.retired.subscribe()
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.sender.subscribe()
    }
    pub fn sequence(&self) -> u64 {
        *self.sequence.lock()
    }

    /// Raises the counter to at least `floor`, so a stream rebuilt by a restarted daemon issues
    /// numbers above the rows the journal kept instead of reusing them. This moves a numeric floor
    /// only: the stream carries no observer epoch, and the numbers it mints stay this run's own.
    /// The first subscriber afterwards is told `restart`, because its boundary can sit at a number
    /// that subscriber already saw, where only the reason can mark it. Never lowers: the counter
    /// only grows within a run.
    pub fn resume_sequence(&self, floor: u64) {
        let mut sequence = self.sequence.lock();
        if floor > *sequence {
            self.resume_gap_pending
                .store(true, std::sync::atomic::Ordering::Release);
        }
        *sequence = (*sequence).max(floor);
    }

    fn initial_boundary_reason(&self) -> &'static str {
        if self
            .resume_gap_pending
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            "restart"
        } else {
            "subscribe"
        }
    }
    pub fn forwarder_count(&self) -> tokio::sync::watch::Receiver<usize> {
        self.forwarders.subscribe()
    }
    pub fn owner_stream_count(&self) -> tokio::sync::watch::Receiver<usize> {
        self.owner_streams.subscribe()
    }
    pub fn subscription_count(&self) -> tokio::sync::watch::Receiver<usize> {
        self.subscriptions.subscribe()
    }
    pub fn publish(
        &self,
        kind: &str,
        workspace: Option<&str>,
        session: Option<&str>,
        payload: Value,
    ) {
        let _ = self.publish_sequenced(kind, workspace, session, payload);
    }

    /// Publish one event and return the sequence it was stored under.
    ///
    /// Agent control reuses this sequence so `agents events` and the events socket name the
    /// same change. A payload over the per-event cap is replaced with `inventoryInvalidated`
    /// and still consumes the sequence.
    pub fn publish_sequenced(
        &self,
        kind: &str,
        workspace: Option<&str>,
        session: Option<&str>,
        payload: Value,
    ) -> u64 {
        self.publish_event(None, kind, workspace, session, payload)
    }
    pub fn publish_revision(
        &self,
        revision: u64,
        kind: &str,
        workspace: Option<&str>,
        session: Option<&str>,
        payload: Value,
    ) {
        self.publish_event(Some(revision), kind, workspace, session, payload);
    }
    fn publish_event(
        &self,
        domain_revision: Option<u64>,
        kind: &str,
        workspace: Option<&str>,
        session: Option<&str>,
        payload: Value,
    ) -> u64 {
        let mut sequence = self.sequence.lock();
        *sequence = sequence
            .checked_add(1)
            .expect("machine event sequence exhausted");
        let mut event = json!({"sequence":sequence.to_string(),"revision":sequence.to_string(),"type":kind,
            "workspaceId":workspace,"sessionId":session,"payload":payload});
        if let Some(revision) = domain_revision {
            event[if session.is_some() {
                "sessionRevision"
            } else {
                "projectRevision"
            }] = json!(revision.to_string());
        }
        // Bound each retained slot as well as the slot count. A too-large change
        // is recoverable through the bounded authoritative snapshot, not truncation.
        if event.to_string().len() > 16384 {
            event = json!({"sequence":sequence.to_string(),"revision":sequence.to_string(),"type":"inventoryInvalidated","payload":{"completeness":"partial"}});
        }
        // No subscribers is normal; state is reconciled on the next subscription.
        let _ = self.sender.send(event);
        *sequence
    }
}

pub async fn serve(
    mut socket: axum::extract::ws::WebSocket,
    state: Arc<super::state::RemoteGatewayState>,
    mut receiver: broadcast::Receiver<Value>,
    device: super::auth::DeviceInfo,
    token: String,
) {
    use axum::extract::ws::Message;
    use futures_util::StreamExt;
    let services = state
        .machine_services
        .as_ref()
        .expect("authorized machine services");
    let events = &services.workspaces.machine_events;
    let Ok(_socket_slot) = events.socket_slots.try_acquire() else {
        return;
    };
    struct Subscription<'a>(&'a MachineEvents);
    impl Drop for Subscription<'_> {
        fn drop(&mut self) {
            self.0.subscriptions.send_modify(|count| *count -= 1);
        }
    }
    let _subscription = Subscription(events);
    events.subscriptions.send_modify(|count| *count += 1);
    let mut retirement = events.retirement();
    let mut watcher: Option<crate::daemon::workspace_service::workspace_watcher::WorkspaceWatch> =
        None;
    let mut reason = events.initial_boundary_reason();
    let mut stale_sequence = None;
    let mut last_inventory: Option<(
        super::machine_protocol::Projects,
        super::workspace_api::WorktreeAdminFingerprint,
    )> = None;
    let mut emitted_sequence: u64 = 0;
    let mut settled_told = false;
    let mut metadata_forwarders = tokio::task::JoinSet::new();
    let mut forwarded_targets =
        std::collections::HashMap::<String, tokio::sync::watch::Receiver<bool>>::new();
    let (owner_changed, mut owner_changes) = tokio::sync::mpsc::channel(64);
    let mut agent_rx = state.agent_events.subscribe();
    let mut agent_open = true;
    let mut removed_rx = state.agent_events.subscribe_removals();
    let mut removed_open = true;
    // Subscribed before the inventory boundary, so a frame published after that boundary is queued.
    let mut history_rx = state.agent_events.subscribe_history();
    let mut history_open = true;
    let mut pane_agents_rx = state.pane_agents.subscribe();
    let mut pane_agents = pane_agents_rx.borrow_and_update().clone();
    let mut prompts = crate::agent_control::events::PromptChangeFilter::default();
    let mut panel = PanelTransitions::default();
    let mut tombstones = PanelTombstones::default();
    // Decision, action and rule frames go to owner subscribers only. Ownership is the device's
    // current agent-control permission under the same-account machine peer rule, asked again
    // for every frame, so `exclude` (and, for a device without the account mark,
    // `set_enabled(false)` and `restrict_to`) stop prompt bodies at once.
    let mut panel_rx =
        crate::supervisor_bridge::supervisor_gateway_bridge().subscribe_panel_events();
    let mut panel_open = true;
    #[cfg(any(test, feature = "test-support"))]
    let probe_device = device.id.clone();
    let outbound_device = device.id.clone();
    let is_owner: Arc<dyn Fn() -> bool + Send + Sync> = {
        let policy = Arc::clone(&state.agent_control_policy);
        Arc::new(move || {
            super::server::agent_control_service::machine_peer_permitted(&policy, &device)
        })
    };
    let outbound = Outbound {
        scoped: state.device_grants.is_owner_scoped(&outbound_device),
        state: Arc::clone(&state),
        device_id: outbound_device,
    };
    let host_id = super::reference_chat::files::reference_host_id();
    // The owner's fleet read can take a second; it runs on this worker so the socket loop keeps
    // forwarding other events. Dropping the set on exit aborts the worker.
    let (work_tx, mut work_rx) = tokio::sync::mpsc::channel::<
        crate::agent_control::events::AgentObservation,
    >(PANEL_WORK_QUEUE);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<PanelWork>(PANEL_WORK_QUEUE);
    let mut panel_worker = tokio::task::JoinSet::new();
    panel_worker.spawn(ferryx_foundation::task::boxed({
        let state = Arc::clone(&state);
        let is_owner = Arc::clone(&is_owner);
        async move {
            while let Some(observation) = work_rx.recv().await {
                let (session, failed) = if is_owner() {
                    match tokio::time::timeout(
                        PANEL_SESSION_READ,
                        crate::supervisor_bridge::supervisor_gateway_bridge()
                            .local_fleet_session(&state, &observation.session_id),
                    )
                    .await
                    {
                        Ok(Some(session)) => (Some(session), false),
                        _ => (None, true),
                    }
                } else {
                    (None, false)
                };
                let signs = TurnSigns::read(
                    &state,
                    &observation,
                    session.as_ref().and_then(|entry| entry.screen_working),
                );
                if out_tx
                    .send(PanelWork {
                        observation,
                        signs,
                        session,
                        failed,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }));
    loop {
        // The cursor is read BEFORE inventory construction. Any overlapping commit
        // is therefore replayed, never discarded as already in this boundary.
        let sequence = stale_sequence.take().unwrap_or_else(|| events.sequence());
        let workspaces = services.workspaces.clone();
        let sessions = services.sessions.clone();
        let epoch = crate::scoped_contracts::Epoch(
            state
                .daemon_epoch
                .load(std::sync::atomic::Ordering::Acquire),
        );
        let snapshot = {
            let snapshot = async {
                let slot = events
                    .watch_slots
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| {
                        ferryx_foundation::ipc_error::IpcError::internal(
                            "MACHINE_SERVICE_UNAVAILABLE",
                        )
                    })?;
                let watch = match watcher.take() {
                    Some(watch) => watch,
                    None => {
                        crate::daemon::workspace_service::workspace_watcher::WorkspaceWatch::new()
                            .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                    }
                };
                let watch = watch
                    .refresh_bounded(workspaces.clone(), slot)
                    .await
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                let _slot = events.snapshot_slots.acquire().await.map_err(|_| {
                    ferryx_foundation::ipc_error::IpcError::internal("MACHINE_SERVICE_UNAVAILABLE")
                })?;
                let (catalog, worktree_fp) =
                    match super::workspace_api::event_projects_with_worktree_fingerprint(workspaces)
                        .await
                    {
                        Ok(result) => result,
                        Err(error) if error == "STALE_REVISION" => {
                            return Ok((
                                Some(json!({"completeness":"partial","error":"STALE_REVISION"})),
                                None,
                                watch,
                            ))
                        }
                        Err(error) => {
                            return Err(ferryx_foundation::ipc_error::IpcError::internal(error))
                        }
                    };
                if reason == "filesystem" {
                    if let (Some(fp), Some((prev_catalog, prev_fp))) =
                        (worktree_fp.as_ref(), last_inventory.as_ref())
                    {
                        if prev_catalog == &catalog && prev_fp == fp {
                            return Ok((None, None, watch));
                        }
                    }
                }
                let mut inventory = sessions
                    .machine_sessions_routed(epoch)
                    .await
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                sessions
                    .merge_legacy_peer_sessions(&mut inventory, &token)
                    .await;
                for session in &inventory.sessions {
                    if sessions.has_legacy_peer_for_session(&session.target.session_id)
                        && !forwarded_targets.contains_key(&session.target.session_id)
                    {
                        let (status, current) = tokio::sync::watch::channel(false);
                        forwarded_targets.insert(session.target.session_id.clone(), current);
                        let changed = owner_changed.clone();
                        let owner = sessions.clone();
                        let target = session.target.clone();
                        metadata_forwarders.spawn(ferryx_foundation::task::boxed(async move {
                            for attempt in 0..3 {
                                let mut updates = status.subscribe();
                                let forwarding = owner.forward_metadata(target.clone(), status.clone());
                                tokio::pin!(forwarding);
                                let result = loop {
                                    tokio::select! {
                                        result = &mut forwarding => break result,
                                        changed_status = updates.changed() => {
                                            if changed_status.is_ok() { let _sent = changed.send("ownerRecovered").await; }
                                        }
                                    }
                                };
                                match result {
                                    Ok(()) => return target.session_id,
                                    Err(error) => tracing::debug!(%error, attempt, "Predecessor metadata stream unavailable"),
                                }
                                status.send_replace(false);
                                let _sent = changed.send("ownerDisconnected").await;
                                if attempt < 2 { tokio::time::sleep(std::time::Duration::from_secs(1 << attempt)).await; }
                            }
                            target.session_id
                        }));
                    }
                }
                for session in &inventory.sessions {
                    if forwarded_targets
                        .get(&session.target.session_id)
                        .is_some_and(|status| !*status.borrow())
                    {
                        inventory.completeness = super::machine_protocol::Completeness::Partial;
                        if !inventory
                            .unavailable_workspace_ids
                            .contains(&session.workspace_id)
                        {
                            inventory
                                .unavailable_workspace_ids
                                .push(session.workspace_id.clone());
                        }
                    }
                }
                let sessions = inventory;
                let payload = json!({"desktopLocalMembership": if catalog.desktop_local_snapshot_exists {
                    Some(json!({"scope":"desktopLocal","invalidated":true}))
                } else { None }, "projects":catalog,"sessions":sessions});
                if payload.to_string().len() > 1024 * 1024 {
                    return Err(ferryx_foundation::ipc_error::IpcError::internal(
                        "OUTPUT_LIMIT_EXCEEDED",
                    ));
                }
                Ok::<_, ferryx_foundation::ipc_error::IpcError>((
                    Some(payload),
                    worktree_fp.map(|fp| (catalog, fp)),
                    watch,
                ))
            };
            let snapshot = async {
                tokio::time::timeout(std::time::Duration::from_secs(10), snapshot)
                    .await
                    .map_err(|_| ferryx_foundation::ipc_error::IpcError::internal("TIMEOUT"))?
            };
            tokio::pin!(snapshot);
            loop {
                tokio::select! {
                    result = &mut snapshot => break result,
                    incoming = socket.next() => match incoming {
                        None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                        _ => {},
                    }
                }
            }
        };
        let (payload, next_inventory, refreshed_watch) = match snapshot {
            Ok((value, inventory_state, watch)) => (value, inventory_state, Some(watch)),
            Err(error) => {
                tracing::warn!(%error, "Machine inventory snapshot failed");
                last_inventory = None;
                (
                    Some(json!({"completeness":"partial","error":"MACHINE_SERVICE_UNAVAILABLE"})),
                    None,
                    None,
                )
            }
        };
        let mut watch = match payload {
            Some(mut payload) => {
                last_inventory = next_inventory;
                let revision = sequence.to_string();
                let completeness = if payload["sessions"]["completeness"] == "partial"
                    || payload["projects"]["completeness"] == "partial"
                    || payload["completeness"] == "partial"
                {
                    "partial"
                } else {
                    "complete"
                };
                payload["completeness"] = json!(completeness);
                let boundary = json!({"sequence":sequence.to_string(),"revision":revision,
                    "type":"inventoryInvalidated","reason":reason,"payload":payload});
                if !outbound.send(&mut socket, boundary.to_string()).await {
                    return;
                }
                emitted_sequence = sequence;
                // A reading made before this subscription moves no transition: the sessions already working
                // or waiting say so now, or a client that just connected shows them idle. A session that
                // stopped while the client was away says that once, or the client keeps the "working" it
                // last heard.
                if let Some(sessions) = payload["sessions"]["sessions"].as_array() {
                    for observation in sessions.iter().filter_map(|session| {
                        state
                            .agent_events
                            .latest(session["target"]["sessionId"].as_str()?)
                    }) {
                        if !matches!(
                            observation.state,
                            ferryx_agent_control_proto::AgentControlState::Working
                                | ferryx_agent_control_proto::AgentControlState::Blocked
                        ) {
                            if settled_told {
                                continue;
                            }
                            let signs = TurnSigns::read(&state, &observation, None);
                            let frame = panel_session_frame(&host_id, &observation, &signs, None);
                            if !outbound.send(&mut socket, frame).await {
                                return;
                            }
                        } else if panel.moved(&observation)
                            && work_tx.try_send(observation).is_err()
                        {
                            panel.clear();
                            if !outbound
                                .send(&mut socket, panel_resync_frame("backlog", None, None))
                                .await
                            {
                                return;
                            }
                            break;
                        }
                    }
                    settled_told = true;
                }
                let Some(watch) = refreshed_watch else {
                    let _closed = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        socket.send(Message::Close(None)),
                    )
                    .await;
                    return;
                };
                if payload["error"] == "STALE_REVISION" {
                    watcher = Some(watch);
                    stale_sequence = Some(sequence);
                    reason = "concurrentCommit";
                    continue;
                }
                watch
            }
            None => match refreshed_watch {
                Some(watch) => watch,
                None => return,
            },
        };
        loop {
            tokio::select! {
                () = async { let _retired = retirement.wait_for(|retired| *retired).await; } => {
                    // A cut, not a refusal: the subscriber reconnects and lands on the successor.
                    let _closed = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        socket.send(Message::Close(None)),
                    )
                    .await;
                    return;
                },
                incoming = socket.next() => match incoming {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                    Some(Ok(Message::Text(text))) if is_heartbeat_ping(text.as_str()) => {
                        let pong = crate::remote::machine_protocol::MACHINE_EVENTS_HEARTBEAT_PONG;
                        if !outbound.send(&mut socket, pong.to_owned()).await { return; }
                    },
                    _ => {},
                },
                Some(change) = owner_changes.recv() => { reason = change; break; },
                Some(completed) = metadata_forwarders.join_next() => {
                    match completed {
                        Ok(id) => { if let Some(status) = forwarded_targets.get_mut(&id) { let (ended, receiver) = tokio::sync::watch::channel(false); drop(ended); *status = receiver; } },
                        Err(error) => {
                            tracing::warn!(%error, "Metadata forwarder failed");
                            for status in forwarded_targets.values_mut() { let (ended, receiver) = tokio::sync::watch::channel(false); drop(ended); *status = receiver; }
                        }
                    }
                    reason = "ownerUnavailable"; break;
                },
                _ = watch.changed() => { reason = "filesystem"; break; },
                observation = agent_rx.recv(), if agent_open => match observation {
                    Ok(observation) => {
                        if crate::terminal::paired_runtime::Runtime::owns(&observation.session_id) {
                            continue;
                        }
                        if !tombstones.admits(&observation) { continue; }
                        if let Some(frame) = prompts.frame(&observation) {
                            if !outbound.send(&mut socket, frame.to_string()).await { return; }
                        }
                        if services.sessions.shown_to_people(&observation.session_id)
                            && panel.moved(&observation)
                            && work_tx.try_send(observation).is_err()
                        {
                            // The worker is saturated: say so instead of dropping the transition.
                            panel.clear();
                            if !outbound.send(&mut socket, panel_resync_frame("backlog", None, None)).await { return; }
                        }
                    },
                    // A lagged reader loses pushes: tell the client to re-read the panel, and make
                    // the next reading of every session a transition again.
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        panel.clear();
                        if !outbound.send(&mut socket, panel_resync_frame("lagged", Some(skipped), None)).await { return; }
                    },
                    Err(broadcast::error::RecvError::Closed) => agent_open = false,
                },
                // An agent that left an idle pane, or came back to it, moves no reading: the pane's
                // latest one goes out again with the new `agentReleased` and `agentPresent`.
                Ok(()) = pane_agents_rx.changed() => {
                    let listed = pane_agents_rx.borrow_and_update().clone();
                    let ids: std::collections::HashSet<&String> =
                        listed.keys().chain(pane_agents.keys()).collect();
                    for id in ids {
                        if listed.get(id) == pane_agents.get(id) { continue; }
                        if !services.sessions.shown_to_people(id) { continue; }
                        let Some(observation) = state.agent_events.latest(id) else { continue };
                        if tombstones.admits(&observation) && work_tx.try_send(observation).is_err() {
                            panel.clear();
                            if !outbound.send(&mut socket, panel_resync_frame("backlog", None, None)).await { return; }
                            break;
                        }
                    }
                    pane_agents = listed;
                },
                removed = removed_rx.recv(), if removed_open => match removed {
                    Ok((session_id, head)) => {
                        if crate::terminal::paired_runtime::Runtime::owns(&session_id) {
                            continue;
                        }
                        // A session id that comes back is a new session: its first reading is a
                        // transition again.
                        panel.remove(&session_id);
                        tombstones.removed(&session_id, head);
                        if !services.sessions.shown_to_people(&session_id) {
                            continue;
                        }
                        if !outbound.send(&mut socket, panel_session_removed_frame(&host_id, &session_id)).await { return; }
                    },
                    // Removals were lost: the subscriber reads the whole list again.
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        if !outbound.send(&mut socket, panel_resync_frame("lagged", Some(skipped), None)).await { return; }
                    },
                    Err(broadcast::error::RecvError::Closed) => removed_open = false,
                },
                Some(work) = out_rx.recv() => {
                    if !tombstones.admits(&work.observation) { continue; }
                    let owner = is_owner();
                    let frame = panel_work_frame(&host_id, &work, owner);
                    if !outbound.send(&mut socket, frame).await { return; }
                    // A failed owner read went out as `panel.resync`, which latency samples skip.
                    if !(owner && work.failed) {
                        tracing::info!(
                            target: "ferryx::panel_latency",
                            stage = "host_sent",
                            session_ref = format_args!("{host_id}:{}", work.observation.session_id),
                            sequence = work.observation.sequence,
                            state = ?work.observation.state,
                            unix_ms = crate::paired_host::direct_wire::unix_now_ms(),
                        );
                    }
                },
                frame = panel_rx.recv(), if panel_open => match frame {
                    Ok(frame) => {
                        let sent = match owner_panel_frame(is_owner(), &frame) {
                            Some(text) => outbound.send(&mut socket, text).await,
                            None => true,
                        };
                        #[cfg(any(test, feature = "test-support"))]
                        panel_frame_probe::handled(&probe_device, &frame);
                        if !sent { return; }
                    },
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        if is_owner() && !outbound.send(&mut socket, panel_resync_frame("lagged", Some(skipped), None)).await { return; }
                    },
                    Err(broadcast::error::RecvError::Closed) => panel_open = false,
                },
                history = history_rx.recv(), if history_open => match history {
                    Ok(frame) => {
                        // Machine scope sees every session, including machine-only ones. The
                        // frame is the contract object, forwarded unchanged.
                        if !outbound.send(&mut socket, frame.to_string()).await { return; }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {},
                    Err(broadcast::error::RecvError::Closed) => history_open = false,
                },
                event = receiver.recv() => match event {
                    Ok(event) => {
                        if event["sequence"].as_str().and_then(|v| v.parse::<u64>().ok()).is_some_and(|v| v <= emitted_sequence) { continue; }
                        if !outbound.send(&mut socket, event.to_string()).await { return; }
                        if matches!(event["type"].as_str(), Some("projectRegistered" | "projectRemoved" | "inventoryInvalidated")) { reason = "registration"; break; }
                    },
                    Err(broadcast::error::RecvError::Lagged(_)) => { reason = "lag"; break; },
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }
        watcher = Some(watch);
    }
}

#[cfg(test)]
mod panel_frame_tests {
    use super::*;
    use crate::agent_control::{
        events::AgentObservation, AgentControlState, AgentStateSource, AgentTier,
    };
    use ferryx_hub_proto::supervisor::panel_contract::{FleetSession, PendingPrompt, SessionRef};

    #[test]
    fn mutation_failed_frame_names_its_type_and_omits_an_absent_rollback() {
        let frame: Value = serde_json::from_str(&mutation_failed_frame(&MutationFailedEvent {
            request_id: "r-1".into(),
            kind: "worktreeCommit".into(),
            code: "GIT_HEAD_MOVED".into(),
            message: "the branch moved".into(),
            rollback_revision: None,
        }))
        .unwrap();
        assert_eq!(
            frame,
            json!({"type": "mutation.failed", "requestId": "r-1", "kind": "worktreeCommit",
                "code": "GIT_HEAD_MOVED", "message": "the branch moved"})
        );
    }

    #[test]
    fn resumed_machine_cursor_emits_one_restart_boundary_without_lowering_sequence() {
        let events = MachineEvents::new(4);
        events.resume_sequence(41);
        assert_eq!(events.sequence(), 41);
        assert_eq!(events.initial_boundary_reason(), "restart");
        assert_eq!(events.initial_boundary_reason(), "subscribe");
        assert_eq!(events.sequence(), 41);
    }

    #[test]
    fn resume_gap_does_not_replace_an_existing_replay_gap_reason() {
        let events = MachineEvents::new(4);
        assert_eq!(events.initial_boundary_reason(), "subscribe");
        events.resume_sequence(0);
        assert_eq!(events.initial_boundary_reason(), "subscribe");
        events.resume_sequence(9);
        assert_eq!(events.initial_boundary_reason(), "restart");
    }

    #[test]
    fn a_tombstone_drops_readings_older_than_the_removal_and_admits_later_ones() {
        let mut tombstones = PanelTombstones::default();
        let mut older = observation();
        older.sequence = 5;
        assert!(tombstones.admits(&older));
        tombstones.removed("s1", 6);
        assert!(
            !tombstones.admits(&older),
            "queued before the removal: dropped"
        );
        older.sequence = 6;
        assert!(!tombstones.admits(&older));
        let mut later = observation();
        later.sequence = 7;
        assert!(
            tombstones.admits(&later),
            "a reused id after the removal passes"
        );
        later.session_id = "s2".into();
        later.sequence = 1;
        assert!(tombstones.admits(&later), "other sessions are untouched");
    }

    #[test]
    fn working_heartbeats_and_removal_are_panel_transitions() {
        let mut panel = PanelTransitions::default();
        let mut reading = observation();
        reading.state = AgentControlState::Working;
        reading.prompt_id = None;
        reading.lease_expires_at_ms = Some(25_000);
        assert!(panel.moved(&reading));
        assert!(!panel.moved(&reading));
        reading.lease_expires_at_ms = Some(50_000);
        assert!(panel.moved(&reading));
        panel.remove(&reading.session_id);
        assert!(panel.moved(&reading));
    }

    fn observation() -> AgentObservation {
        AgentObservation {
            sequence: 7,
            session_id: "s1".into(),
            state: AgentControlState::Blocked,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: Some("p1".into()),
            kind: Some("approval".into()),
            screen_revision: Some("r1".into()),
            state_since_ms: None,
            screen_changed_at_ms: None,
            read: false,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
        }
    }

    fn session() -> FleetSession {
        FleetSession {
            session_ref: SessionRef::new("mac", "s1"),
            host_id: "mac".into(),
            host_label: "This computer".into(),
            title: "ferryx".into(),
            cwd: "/work/ferryx".into(),
            agent: "claude".into(),
            state: "blocked".into(),
            state_source: "screen".into(),
            screen_readable: true,
            event_sequence: None,
            fault_id: None,
            fault_at_ms: None,
            conversation_id: None,
            agent_reported_at_ms: None,
            agent_released: None,
            agent_present: None,
            output_at_ms: None,
            screen_working: None,
            state_since_ms: None,
            screen_changed_at_ms: None,
            pending_prompt: Some(PendingPrompt {
                custom_option_index: None,
                origin: ferryx_hub_proto::supervisor::panel_contract::PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
                prompt_id: "p1".into(),
                kind: "approval".into(),
                question: "Run the migration?".into(),
                command: None,
                options: vec!["Allow".into(), "Deny".into()],
                screen_revision: Some("r1".into()),
            }),
            last_assistant_line: None,
            updated_at_ms: 1,
            stale: false,
            health: None,
            attention: None,
            reason: None,
            branch: None,
            episode_id: None,
            completed_at_ms: None,
            turn_duration_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
            outcome: None,
            workspace_id: None,
            settled_at_ms: None,
            snooze_until_ms: None,
            triage_revision: None,
            last_action: None,
            summary_text: None,
            summary_updated_at_ms: None,
            summary_stale: None,
            account_id: None,
            account_label: None,
            host_resource_ref: None,
            delivery_state: None,
            draft_held: None,
            unsupervised: None,
        }
    }

    #[test]
    fn a_non_owner_panel_frame_names_the_transition_and_carries_no_prompt_body() {
        let signs = TurnSigns {
            agent_reported_at_ms: Some(1),
            agent_released: Some(false),
            agent_present: Some(true),
            output_at_ms: Some(2),
            screen_working: Some(true),
        };
        let frame: Value =
            serde_json::from_str(&panel_session_frame("mac", &observation(), &signs, None))
                .unwrap();
        assert_eq!(frame["agentReportedAtMs"], 1);
        assert_eq!(frame["agentReleased"], false);
        assert_eq!(frame["agentPresent"], true);
        assert_eq!(frame["outputAtMs"], 2);
        assert_eq!(frame["screenWorking"], true);
        assert_eq!(frame["type"], PANEL_SESSION_EVENT);
        assert_eq!(frame["sessionRef"], "mac:s1");
        assert_eq!(frame["state"], "blocked");
        assert_eq!(frame["promptId"], "p1");
        assert!(frame.get("session").is_none());
        assert!(!frame.to_string().contains("Run the migration?"));
    }

    #[test]
    fn an_owner_panel_frame_carries_the_fleet_session_with_its_question() {
        let mut session = session();
        session.settled_at_ms = Some(1234);
        session.snooze_until_ms = Some(5678);
        session.triage_revision = Some(2);
        let frame: Value = serde_json::from_str(&panel_session_frame(
            "mac",
            &observation(),
            &TurnSigns::default(),
            Some(&session),
        ))
        .unwrap();
        assert_eq!(frame["type"], PANEL_SESSION_EVENT);
        assert_eq!(
            frame["session"]["pendingPrompt"]["question"],
            "Run the migration?"
        );
        assert_eq!(frame["session"]["sessionRef"], "mac:s1");
        assert_eq!(frame["session"]["settledAtMs"], 1234);
        assert_eq!(frame["session"]["snoozeUntilMs"], 5678);
        assert_eq!(frame["session"]["triageRevision"], 2);
    }

    #[test]
    fn an_owner_frame_without_its_session_is_a_resync_never_a_session_less_panel_session() {
        let failed = PanelWork {
            observation: observation(),
            signs: TurnSigns::default(),
            session: None,
            failed: true,
        };
        let frame: Value = serde_json::from_str(&panel_work_frame("mac", &failed, true)).unwrap();
        assert_eq!(frame["type"], PANEL_RESYNC_EVENT);
        assert_eq!(frame["reason"], "sessionUnavailable");
        assert_eq!(frame["sessionRef"], "mac:s1");
        assert!(
            frame.get("session").is_none() && !frame.to_string().contains("Run the migration?")
        );
    }

    #[test]
    fn a_device_that_lost_agent_control_during_the_read_gets_the_slim_frame_without_a_body() {
        let read = PanelWork {
            observation: observation(),
            signs: TurnSigns::default(),
            session: Some(session()),
            failed: false,
        };
        let owner: Value = serde_json::from_str(&panel_work_frame("mac", &read, true)).unwrap();
        assert_eq!(
            owner["session"]["pendingPrompt"]["question"],
            "Run the migration?"
        );
        let demoted = panel_work_frame("mac", &read, false);
        let demoted: Value = serde_json::from_str(&demoted).unwrap();
        assert_eq!(demoted["type"], PANEL_SESSION_EVENT);
        assert!(demoted.get("session").is_none(), "{demoted}");
        assert!(!demoted.to_string().contains("Run the migration?"));
        // A non-owner never sees a failed read either: it is just a slim transition.
        let failed = PanelWork {
            observation: observation(),
            signs: TurnSigns::default(),
            session: None,
            failed: true,
        };
        let slim: Value = serde_json::from_str(&panel_work_frame("mac", &failed, false)).unwrap();
        assert_eq!(slim["type"], PANEL_SESSION_EVENT);
    }

    #[test]
    fn owner_channel_frames_are_text_for_an_owner_and_nothing_otherwise() {
        let frame = json!({"type": "panel.decision", "decision": {"prompt": {"question": "Run the migration?"}}});
        assert!(
            owner_panel_frame(true, &frame).is_some_and(|text| text.contains("Run the migration?"))
        );
        assert_eq!(owner_panel_frame(false, &frame), None);
    }

    #[test]
    fn a_resync_frame_names_its_reason_and_the_frames_lost() {
        let frame: Value =
            serde_json::from_str(&panel_resync_frame("lagged", Some(12), None)).unwrap();
        assert_eq!(frame["type"], PANEL_RESYNC_EVENT);
        assert_eq!(frame["reason"], "lagged");
        assert_eq!(frame["skipped"], 12);
        assert!(frame["sessionRef"].is_null());
    }

    #[test]
    fn clearing_the_memory_makes_the_next_reading_a_transition_again() {
        let mut transitions = PanelTransitions::default();
        assert!(transitions.moved(&observation()));
        assert!(!transitions.moved(&observation()));
        transitions.clear();
        assert!(
            transitions.moved(&observation()),
            "a lag resync re-announces every session"
        );
    }

    #[test]
    fn only_a_state_or_prompt_change_is_a_transition() {
        let mut transitions = PanelTransitions::default();
        let first = observation();
        assert!(transitions.moved(&first));
        let mut revision_only = first.clone();
        revision_only.screen_revision = Some("r2".into());
        assert!(
            !transitions.moved(&revision_only),
            "a screen change alone is not a transition"
        );
        let mut working = first.clone();
        working.state = AgentControlState::Working;
        working.prompt_id = None;
        assert!(transitions.moved(&working));
    }

    #[test]
    fn an_ack_on_an_unchanged_screen_emits_panel_session() {
        let bus = crate::agent_control::events::AgentEventBus::new(8);
        let mut transitions = PanelTransitions::default();
        let open = bus.publish(crate::agent_control::events::ObservationDraft {
            session_id: "s1".into(),
            state: AgentControlState::Blocked,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: Some("p1".into()),
            kind: Some("approval".into()),
            screen_revision: Some("r1".into()),
            workspace_id: None,
            outcome: None,
            lease_expires_at_ms: None,
            interrupted: false,
        });
        assert!(transitions.moved(&open));
        let acked = bus.acknowledge("s1").expect("a reading exists");
        assert_eq!(
            (
                acked.state,
                acked.prompt_id.as_deref(),
                acked.screen_revision.as_deref()
            ),
            (open.state, Some("p1"), Some("r1"))
        );
        assert!(
            transitions.moved(&acked),
            "only read flipped, and that is a transition"
        );
        let signs = TurnSigns::default();
        let frame: Value =
            serde_json::from_str(&panel_session_frame("mac", &acked, &signs, None)).unwrap();
        assert_eq!(frame["type"], PANEL_SESSION_EVENT);
        assert_eq!(frame["sessionRef"], "mac:s1");
        assert_eq!(frame["read"], true);
        assert!(
            !transitions.moved(&acked),
            "the same read reading is not news twice"
        );
    }

    #[test]
    fn turn_signs_reuses_known_screen_working_for_working_and_keeps_none_otherwise() {
        let state = super::super::state::RemoteGatewayState::new(
            Arc::new(crate::terminal::TerminalService::default()),
            crate::worktree::WorkspaceRegistry::new(),
        );
        let mut working = observation();
        working.state = AgentControlState::Working;
        // Session has no screen registered in the terminal hub, so without reusing
        // `known_screen_working` this would return `None`.
        let reused = TurnSigns::read(&state, &working, Some(true));
        assert_eq!(reused.screen_working, Some(true));

        let reused_false = TurnSigns::read(&state, &working, Some(false));
        assert_eq!(reused_false.screen_working, Some(false));

        // Non-Working observations must still yield `None` even when a known value is supplied.
        let mut idle = observation();
        idle.state = AgentControlState::Idle;
        let idle_signs = TurnSigns::read(&state, &idle, Some(true));
        assert_eq!(idle_signs.screen_working, None);
    }
}
