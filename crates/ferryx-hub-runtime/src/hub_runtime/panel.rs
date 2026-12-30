use super::*;

/// Supervisor input lines the snapshot carries, newest first.
pub const SUPERVISOR_ACTIONS_MAX: usize = 50;

/// What the desktop shows about supervision: whether the hub runs, the lanes it drives, the
/// panes it watches, and the recent input it typed (or was refused). Only owner-socket input
/// counts: the hub and agents on this machine's control socket. A phone or browser device
/// typing over the gateway is a person, not the supervisor.
pub async fn supervisor_snapshot(state: &RemoteGatewayState) -> Value {
    let snapshot = read_snapshot(state).await;
    admitted_is_hosted();
    snapshot
}

async fn read_snapshot(state: &RemoteGatewayState) -> Value {
    ensure_open().await;
    let actions: Vec<_> = state
        .agent_control_audit
        .recent()
        .into_iter()
        .rev()
        .filter(|record| {
            record.is_input()
                && record.device_id == "owner"
                && !relayed_from_a_person(record.request_id.as_deref())
        })
        .take(SUPERVISOR_ACTIONS_MAX)
        .collect();
    let memory_sync = super::memory_sync::snapshot().await;
    let Some((hub, running)) = supervisor_view() else {
        #[cfg(any(test, feature = "test-support"))]
        let test_hub = super::supervisor_ext(state).test_hub.read().clone();
        #[cfg(any(test, feature = "test-support"))]
        if let Some((pool, _)) = test_hub {
            let lease = live_lease(Some(&pool)).await;
            return json!({ "hub": snapshot_hub(json!({ "available": true, "running": true, "error": null }), &lease, memory_sync), "lanes": [], "watched": [], "actions": actions, "supervisor": unified_snapshot(&pool).await, "setup": snapshot_setup_unless_standby(&pool).await });
        }
        let lease = live_lease(None).await;
        return json!({ "hub": snapshot_hub(json!({ "available": false, "running": false, "error": null }), &lease, memory_sync), "lanes": [], "watched": [], "actions": actions, "supervisor": null, "setup": null });
    };
    // A daemon that handed the hub to its successor no longer drives anything.
    let running = running.lock().await.is_some() && !HUB_TASKS.is_retired();
    let lanes = ferryx_hub::lanes::supervised::supervised_lanes(&hub.pool).await;
    let watched = ferryx_hub::lanes::supervised::watched_local_sessions(&hub.pool).await;
    let error = lanes
        .as_ref()
        .err()
        .or(watched.as_ref().err())
        .map(ToString::to_string);
    let lease = live_lease(Some(&hub.pool)).await;
    let config = supervisor_launch()
        .map(|launch| launch.config.clone())
        .unwrap_or_default();
    let telegram = snapshot_telegram(&hub.pool, &config).await;
    let owner_stop = match ferryx_hub::supervisor::owner_commands::stop_state(&hub.pool).await {
        Ok(state) => json!(state),
        Err(error) => {
            tracing::warn!(%error, "the owner's stop was not read for the snapshot");
            Value::Null
        }
    };
    json!({
        "hub": snapshot_hub(json!({ "available": true, "running": running, "error": error, "telegram": telegram }), &lease, memory_sync),
        "lanes": lanes.unwrap_or_default(),
        "watched": watched.unwrap_or_default(),
        "actions": actions,
        "supervisor": unified_snapshot(&hub.pool).await,
        "setup": snapshot_setup_unless_standby(&hub.pool).await,
        // The owner's last stop or resume, for a standby (`holder_events`); no view shows it.
        "ownerStop": owner_stop,
    })
}

/// The snapshot's `hub.telegram` object (camelCase), which apps older than `hub.messengers` read:
/// null when no Telegram bot token is set. No token and no message text.
pub async fn snapshot_telegram(pool: &ferryx_hub::goals::SqlitePool, config: &HubConfig) -> Value {
    let probe = ferryx_hub::chat::adapter::HealthProbe {
        pool,
        running: false,
        config,
    };
    let health = match ferryx_hub::chat::adapter::adapter_for(ferryx_hub::chat::telegram::PLATFORM)
    {
        Some(adapter) => adapter.health(&probe).await,
        None => return Value::Null,
    };
    if !health.configured {
        return Value::Null;
    }
    let state = |key: &str| health.state.get(key).cloned().unwrap_or(Value::Null);
    json!({
        "configured": true,
        "owner": state("owner"),
        "running": state("running"),
        "polling": state("polling"),
        "conflict": state("conflict"),
        "lastError": state("last_error"),
        "uncertainOutbox": state("uncertain_outbox"),
    })
}

/// The snapshot's `setup` field. Null on standby: setup runs on the lease holder only.
pub async fn snapshot_setup_unless_standby(pool: &ferryx_hub::goals::SqlitePool) -> Value {
    if standby_refusal().is_some() {
        return Value::Null;
    }
    setup::snapshot_setup(pool).await
}

/// The snapshot's `hub` object: `base` plus the supervisor lease fields (camelCase), among
/// them `holderPaired`, and next to it `holderPairing` (`"paired"`, `"not paired to holder"`
/// or `"no holder"`), and `memorySync` (`memory_sync::snapshot`: the sync status, among it a
/// holder without `supervisorMemorySyncV1`, and this store's sync peers), and `messengers`
/// ([`ferryx_hub::control::messengers`]).
pub fn snapshot_hub(
    mut base: Value,
    lease: &ferryx_hub::control::LiveLease,
    memory_sync: Value,
) -> Value {
    if let (Some(hub), Ok(Value::Object(fields))) =
        (base.as_object_mut(), serde_json::to_value(lease))
    {
        hub.extend(fields);
        hub.insert("messengers".into(), ferryx_hub::control::messengers());
        hub.insert("memorySync".into(), memory_sync);
        hub.insert("holderPairing".into(), json!(holder_pairing_state()));
        if let Some(reason) = holder_pairing_reason() {
            hub.insert("holderPairingReason".into(), json!(reason));
        }
    }
    base
}

/// The label the panel shows for this computer.
pub const LOCAL_FLEET_LABEL: &str = "This computer";

/// The panel's log window: action entries updated in the last day.
pub const PANEL_LOG_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

pub fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

pub(super) fn shown_to_people_in(state: &RemoteGatewayState, session_id: &str) -> bool {
    state
        .machine_services
        .as_ref()
        .is_none_or(|services| services.sessions.shown_to_people(session_id))
}

/// Every session on this computer in the fleet shape, including hidden supervisor/worker panes.
/// For internal hub supervision only; person-facing surfaces use [`local_fleet_sessions`].
pub(super) async fn local_fleet_sessions_all(
    state: &Arc<RemoteGatewayState>,
) -> Vec<ferryx_hub::supervisor::panel_contract::FleetSession> {
    let host_id = crate::remote::reference_chat::files::reference_host_id();
    let entry =
        match crate::remote::server::agent_control_service::handle(state, AgentControlOp::List)
            .await
        {
            Ok(result) => ferryx_hub::fleet::InventoryEntry {
                host_id: host_id.clone(),
                sessions: result
                    .get("sessions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                error: None,
                stale: false,
            },
            Err(error) => ferryx_hub::fleet::InventoryEntry {
                host_id: host_id.clone(),
                sessions: Vec::new(),
                error: Some(error.message),
                stale: true,
            },
        };
    let labels = std::collections::HashMap::from([(host_id, LOCAL_FLEET_LABEL.to_string())]);
    ferryx_hub::fleet::merge_sessions(&labels, &[entry], unix_ms())
}

/// This computer's person-visible sessions in the fleet shape (`GET /api/v1/fleet/sessions`).
///
/// Leaves out the supervisor's own panes and every pane it started (`shown_to_people`).
/// Readers of the whole fleet use [`panel_autonomy::fleet_sessions`], which adds the paired hosts.
pub async fn local_fleet_sessions(
    state: &Arc<RemoteGatewayState>,
) -> Vec<ferryx_hub::supervisor::panel_contract::FleetSession> {
    let mut sessions = local_fleet_sessions_all(state).await;
    sessions.retain(|session| {
        shown_to_people_in(state, session.session_ref.backend_session_id())
    });
    sessions
}

/// One local session in the fleet shape, including hidden panes, for internal hub supervision.
pub(super) async fn local_fleet_session_all(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Option<ferryx_hub::supervisor::panel_contract::FleetSession> {
    local_fleet_session_over_all(state, session_id, &panel_autonomy::panel_sources()).await
}

/// One person-visible local session in the fleet shape, read now, with its pending prompt and
/// last assistant line. Only owner-scoped event frames carry it.
pub async fn local_fleet_session(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Option<ferryx_hub::supervisor::panel_contract::FleetSession> {
    local_fleet_session_over(state, session_id, &panel_autonomy::panel_sources()).await
}

/// [`local_fleet_session`] with its attention overlaid from `sources` (handling entries and
/// pending decisions), the same rule the panel snapshot applies. Returns `None` for hidden panes.
pub async fn local_fleet_session_over(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    sources: &ferryx_hub::fleet::PanelSources,
) -> Option<ferryx_hub::supervisor::panel_contract::FleetSession> {
    if !shown_to_people_in(state, session_id) {
        return None;
    }
    local_fleet_session_over_all(state, session_id, sources).await
}

async fn local_fleet_session_over_all(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    sources: &ferryx_hub::fleet::PanelSources,
) -> Option<ferryx_hub::supervisor::panel_contract::FleetSession> {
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
    let one = ferryx_hub::fleet::InventoryEntry {
        host_id: host_id.clone(),
        sessions: vec![entry],
        error: None,
        stale: false,
    };
    let labels = std::collections::HashMap::from([(host_id, LOCAL_FLEET_LABEL.to_string())]);
    let session = ferryx_hub::fleet::merge_sessions(&labels, &[one], unix_ms()).pop()?;
    Some(
        ferryx_hub::fleet::overlay_attention_from_sources(
            session,
            sources,
            unix_ms() - PANEL_LOG_WINDOW_MS,
        )
        .await,
    )
}

/// A paired host's session with this computer's handling entries and decisions overlaid, the
/// rule the panel snapshot applies. Unchanged, and no store is read, while no autonomy service
/// is installed.
pub async fn overlay_paired_session(
    session: ferryx_hub::supervisor::panel_contract::FleetSession,
) -> ferryx_hub::supervisor::panel_contract::FleetSession {
    let sources = panel_autonomy::panel_sources();
    if sources.log.is_none() && sources.escalations.is_none() {
        return session;
    }
    ferryx_hub::fleet::overlay_attention_from_sources(
        session,
        &sources,
        unix_ms() - PANEL_LOG_WINDOW_MS,
    )
    .await
}

/// Publishes a freshly overlaid `panel.session` for `session_ref`: its handling or decision
/// membership changed, which moves its attention group without moving its agent state. A pane of
/// this computer goes to the owner panel channel from its own task; a session that cannot be read
/// sends nothing. A paired host's session is announced again on the daemon's fleet watcher, whose
/// desktop forwarder overlays it and sends it to the desktop only, so that one task is the only
/// sender of paired `panel.session` frames.
pub fn refresh_panel_session(
    state: std::sync::Weak<RemoteGatewayState>,
    session_ref: &ferryx_hub::supervisor::panel_contract::SessionRef,
    sources: ferryx_hub::fleet::PanelSources,
) {
    if !panel_autonomy::is_local_host(session_ref.host_id()) {
        if let Some(watcher) = state.upgrade().and_then(|state| state.paired_fleet()) {
            watcher.touch(session_ref);
        }
        return;
    }
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let session_id = session_ref.backend_session_id().to_string();
    ferryx_hub::running_bot::spawn(ferryx_foundation::task::boxed(async move {
        let Some(state) = state.upgrade() else { return };
        let read = tokio::time::timeout(
            crate::remote::machine_events::PANEL_SESSION_READ,
            local_fleet_session_over(&state, &session_id, &sources),
        );
        if let Ok(Some(session)) = read.await {
            publish_panel_session(&session);
        }
    }));
}

/// The supervisor pause flag the panel reports. The pause route sets it.
pub static PANEL_PAUSED: BotSlot<bool> = BotSlot::new();

/// Event types of the owner panel channel besides `panel.session` (see
/// `docs/plans/SUPERVISOR_PANEL_CONTRACT.md`).
pub const PANEL_DECISION_EVENT: &str = "panel.decision";

pub const PANEL_ACTION_EVENT: &str = "panel.action";

pub const PANEL_RULES_EVENT: &str = "panel.rules";

pub const PANEL_PRS_EVENT: &str = "panel.prs";

pub const PANEL_LANES_EVENT: &str = "panel.lanes";

/// Owner-scoped panel frames on their way to owner event sockets. Shared with
/// `ferryx-remote-gateway` so every subscriber sees every frame regardless of bridge init order.
pub use ferryx_remote_gateway::supervisor_bridge::PANEL_EVENTS;

/// A receiver of the owner panel frames published from now on.
pub fn subscribe_panel_events() -> tokio::sync::broadcast::Receiver<Value> {
    PANEL_EVENTS.subscribe()
}

/// An escalation appeared (`Some`) or was resolved (`None`) for `session_ref`.
pub fn publish_panel_decision(
    session_ref: &ferryx_hub::supervisor::panel_contract::SessionRef,
    decision: Option<&ferryx_hub::supervisor::panel_contract::Escalation>,
) {
    let _ = PANEL_EVENTS.send(json!({
        "type": PANEL_DECISION_EVENT,
        "sessionRef": session_ref,
        "decision": decision,
    }));
}

/// One session's fresh fleet entry (`panel.session`), for a change that does not move its state
/// word, such as the agent dying while its screen still shows work.
pub fn publish_panel_session(session: &ferryx_hub::supervisor::panel_contract::FleetSession) {
    let _ = PANEL_EVENTS.send(json!({
        "type": "panel.session",
        "sessionRef": session.session_ref,
        "session": session,
    }));
}

/// An action-log entry was created or updated in place.
pub fn publish_panel_action(action: &ferryx_hub::supervisor::panel_contract::ActionEntry) {
    let _ = PANEL_EVENTS.send(json!({ "type": PANEL_ACTION_EVENT, "action": action }));
}

/// The standing rules list changed; `rules` is the whole new list.
pub fn publish_panel_rules(rules: &[ferryx_hub::supervisor::panel_contract::StandingRule]) {
    let _ = PANEL_EVENTS.send(json!({ "type": PANEL_RULES_EVENT, "rules": rules }));
}

/// The last pull-request lane the hub fetched; `None` until the first refresh of this process.
pub static PR_LANE: BotSlot<ferryx_hub::supervisor::pr_lane::PrLane> = BotSlot::new();

/// The last fetched pull-request lane (`GET supervisor/prs`); `None` before the first refresh.
pub fn supervisor_prs() -> Option<ferryx_hub::supervisor::pr_lane::PrLane> {
    if !admitted_is_hosted() {
        return None;
    }
    PR_LANE.get()
}

/// Stores a refreshed pull-request lane and publishes `panel.prs` when its PRs or outage moved.
/// The frame is never a push (`push_policy::classify_frame`).
pub fn publish_panel_prs(lane: &ferryx_hub::supervisor::pr_lane::PrLane) {
    let changed = PR_LANE
        .get()
        .is_none_or(|previous| !previous.same_content(lane));
    PR_LANE.set(lane.clone());
    if changed {
        // The digest reads PR checks and reviews from this lane.
        ferryx_hub::supervisor::assistant::nudge();
        let _ = PANEL_EVENTS.send(json!({ "type": PANEL_PRS_EVENT, "lane": lane.feed() }));
    }
}

/// Last published lifecycle model. Reconnection still reads SQLite through the lifecycle API;
/// this slot only suppresses unchanged republication, just like `PR_LANE`.
pub static PANEL_LANES: BotSlot<ferryx_hub::lanes::lifecycle::LaneLifecycleModel> = BotSlot::new();

/// Publishes rows with their canonical worktree identity, PR and effective lifecycle state.
/// `panel.prs` keeps its existing PR-list shape for desktop and phone consumers. The model carries
/// `keyFormat` exactly as the lifecycle API's `read` answer does, so a client detects a holder
/// that stores machine-qualified keys from either.
pub fn publish_panel_lanes(model: &ferryx_hub::lanes::lifecycle::LaneLifecycleModel) {
    let changed = PANEL_LANES.get().is_none_or(|previous| previous != *model);
    PANEL_LANES.set(model.clone());
    if changed {
        let mut wire = json!(model);
        wire["keyFormat"] = json!(ferryx_hub::lanes::lifecycle::KEY_FORMAT);
        let _ = PANEL_EVENTS.send(json!({ "type": PANEL_LANES_EVENT, "model": wire }));
    }
}

/// The head branches live agent sessions are on, which mark a PR `agent_working`: the whole
/// fleet (this computer and paired hosts), read the way the panel reads it.
pub async fn live_session_branches(
    state: Arc<RemoteGatewayState>,
) -> std::collections::HashSet<String> {
    ferryx_hub::supervisor::pr_lane::live_branches(&panel_autonomy::fleet_sessions(&state).await)
}

/// Sets the supervisor pause flag the panel reports.
pub fn set_panel_paused(paused: bool) {
    PANEL_PAUSED.set(paused);
}

/// Whether the hub is open and its generation running in this daemon.
pub async fn hub_running(state: &RemoteGatewayState) -> bool {
    let Some((_, running)) = supervisor_view() else {
        #[cfg(any(test, feature = "test-support"))]
        return super::supervisor_ext(state).test_hub.read().is_some();
        #[cfg(not(any(test, feature = "test-support")))]
        {
            let _ = state;
            return false;
        }
    };
    running.lock().await.is_some() && !HUB_TASKS.is_retired()
}

/// The paired computers whose sessions never reach the supervisor: the fleet watcher follows only
/// computers it may act on ([`crate::paired_host::client::is_probe_target`]).
async fn unsupervised_hosts(state: &Arc<RemoteGatewayState>) -> Vec<String> {
    let Some(service) = state.paired_hosts() else {
        return Vec::new();
    };
    match service.list_unfenced().await {
        Ok(hosts) => hosts
            .into_iter()
            .filter(|host| !crate::paired_host::client::is_probe_target(host))
            .map(|host| host.display_label)
            .collect(),
        Err(error) => {
            tracing::warn!(code = %error.code, "the paired computers were not listed for the panel");
            Vec::new()
        }
    }
}

/// Everything the Supervisor panel renders, in one snapshot. With no hub running it asks for
/// setup (`setupRequired`); the fleet still lists this computer's sessions.
pub async fn supervisor_panel(
    state: &Arc<RemoteGatewayState>,
) -> ferryx_hub::supervisor::panel_contract::PanelSnapshot {
    let sessions = panel_autonomy::fleet_sessions(state).await;
    // What the panel reads besides the fleet: the current hub's stores, or empty sections.
    let mut sources = panel_autonomy::panel_sources();
    // The pause the owner set is the hub's persisted flag; the in-process one only covers a
    // daemon whose hub is not open. The work list is that same hub's supervisor goals.
    let paused = match supervisor_service(state).await {
        Ok((pool, _, _)) => {
            let paused = ferryx_hub::control::is_paused(&pool).await.unwrap_or(false);
            sources.work = Some(Arc::new(
                ferryx_hub::supervisor::work_list::SqliteWorkList::new(pool),
            ));
            paused
        }
        Err(_) => PANEL_PAUSED.get().unwrap_or(false),
    };
    let mut snapshot = ferryx_hub::fleet::assemble_panel(
        &sources,
        sessions,
        paused,
        hub_running(state).await,
        unix_ms() - PANEL_LOG_WINDOW_MS,
    )
    .await;
    // Hidden supervisor/worker/job panes never appear in the panel's Inbox or handling lists.
    let visible_ref = |session_ref: &ferryx_hub::supervisor::panel_contract::SessionRef| {
        !panel_autonomy::is_local_host(session_ref.host_id())
            || shown_to_people_in(state, session_ref.backend_session_id())
    };
    snapshot
        .decisions
        .retain(|decision| visible_ref(&decision.session_ref));
    snapshot.handling.retain(|entry| {
        entry
            .session_ref
            .as_ref()
            .is_none_or(&visible_ref)
    });
    snapshot.log.retain(|entry| {
        entry
            .session_ref
            .as_ref()
            .is_none_or(&visible_ref)
    });
    snapshot.unsupervised_hosts = unsupervised_hosts(state).await;
    let panel = with_pr_lane(snapshot, supervisor_prs().as_ref());
    admitted_is_hosted();
    panel
}

/// The panel snapshot with the pull-request lane's typed feed ([`PrLane::feed`]), every PR's
/// individual checks included; unchanged before the first lane refresh.
///
/// [`PrLane::feed`]: ferryx_hub::supervisor::pr_lane::PrLane::feed
pub fn with_pr_lane(
    mut snapshot: ferryx_hub::supervisor::panel_contract::PanelSnapshot,
    lane: Option<&ferryx_hub::supervisor::pr_lane::PrLane>,
) -> ferryx_hub::supervisor::panel_contract::PanelSnapshot {
    snapshot.pr_lane = lane.map(ferryx_hub::supervisor::pr_lane::PrLane::feed);
    snapshot
}

/// This daemon's supervisor role for a local reader: `standby` with the holder, refused (see
/// [`ungated_role_refusal`]), or serving. `hostedBotChecked` tells `ferryx-cli mcp` that the
/// answer covers the hosted bot; a refusal also says `standby`, so an older MCP refuses too.
pub async fn supervisor_role() -> Value {
    supervisor_role_in(
        ferryx_hub::hub_env::home_dir(),
        crate::remote::auth::canonical_remote_dir(),
    )
    .await
}

pub async fn supervisor_role_in(
    home: Option<std::path::PathBuf>,
    remote_dir: Option<std::path::PathBuf>,
) -> Value {
    let refusal = ungated_role_refusal(home, remote_dir).await;
    let holder = standby_holder();
    let standby = holder.is_some() || refusal.is_some();
    let (holder_machine_id, holder_label) = holder.unwrap_or_default();
    let mut role = json!({
        "standby": standby,
        "holderMachineId": holder_machine_id,
        "holderLabel": holder_label,
        "hostedBotChecked": true,
        "hostedBot": super::hosted_state().bot().map(|bot| bot.as_str().to_owned()),
    });
    if let Some((code, message)) = refusal {
        role["refusal"] = json!({ "code": code, "message": message });
    }
    role
}

/// The unified supervisor's part of the snapshot: identity and every goal's
/// run state, wait reason, next trigger and revision. Additive to the legacy lane view.
pub async fn unified_snapshot(pool: &ferryx_hub::goals::SqlitePool) -> Value {
    match ferryx_hub::supervisor::request::snapshot(pool).await {
        Ok(value) => value,
        Err(error) => json!({ "identity": null, "goals": [], "error": error.to_json() }),
    }
}
