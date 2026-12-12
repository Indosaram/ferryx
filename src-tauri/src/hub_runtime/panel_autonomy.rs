//! Production wiring of the supervisor's autonomy adapters in the daemon (plan todos 5-8):
//! the real `SessionControl` / `FleetSource` behind the engine's session tools, the panel's
//! sources (action log, rules, escalations), the owner channel publishers, the answer history's
//! callers, and the pause flag. Everything here runs only for the owner's own processes: the
//! agent-control owner socket, the owner-authorized HTTP routes and the daemon's observer.
use std::sync::Arc;

use async_trait::async_trait;
use ferryx_hub::goals::loop_driver::{on_turn_settled_with, QuotaRecovery};
use ferryx_hub::supervisor::adapters::{HostDirectory, PairedHost, RemoteFleetSource, SupervisorAgentControl};
use ferryx_hub::supervisor::autonomy::{Autonomy, PanelPublisher};
use ferryx_hub::supervisor::health::SessionHealthClassifier;
use ferryx_hub::supervisor::session_control::AgentSessionControl;
use ferryx_hub::supervisor::panel_contract::{
    ActionEntry, Escalation, FleetSession, SessionControl, SessionRef, StandingRule,
};
use ferryx_hub::supervisor::recovery::{
    CardError, Clock, LoopRetry, PauseGate, RecoveryDeps, RecoveryEscalations, RecoveryScheduler,
    RetryOutcome, SystemClock, CARD_PREFIX,
};
use ferryx_hub::supervisor::Admission;

use super::HubLaunch;
use crate::agent_control::AgentControlOp;
use crate::remote::state::RemoteGatewayState;

/// The autonomy service of one opened hub and everything built over its stores: the recovery
/// scheduler, the engine's session tools and the paired-host fleet. Held in the swappable
/// [`super::PANEL_AUTONOMY`] slot, so a promotion that reopens the hub replaces it with one over
/// the new hub's pool, and closing the old pool takes it down first.
#[derive(Clone)]
pub(crate) struct Installed {
    hub: Arc<ferryx_hub::Hub>,
    autonomy: Arc<Autonomy>,
    recovery: Arc<RecoveryScheduler>,
    session_tools: Arc<ferryx_hub::meta::mhc_supervisor::SessionTools>,
    remote_fleet: Option<Arc<RemoteFleetSource>>,
    remote_sync_stop: Option<Arc<tokio::sync::watch::Sender<bool>>>,
}

fn current() -> Option<Installed> {
    super::slot_get(&super::PANEL_AUTONOMY)
}

/// Takes the autonomy service down, before its hub's pool is closed.
pub(super) fn uninstall() {
    if let Some(previous) = current() {
        if let Some(stop) = previous.remote_sync_stop {
            let _ = stop.send(true);
        }
    }
    super::slot_set(&super::PANEL_AUTONOMY, None);
}

/// The session tools to hand the engine's work handler (`SlackWorkTools::with_sessions`).
pub fn session_tools() -> Option<Arc<ferryx_hub::meta::mhc_supervisor::SessionTools>> {
    current().map(|installed| installed.session_tools)
}

/// The installed autonomy service, if the hub is open in this daemon.
pub fn installed() -> Option<Arc<Autonomy>> {
    current().map(|installed| installed.autonomy)
}

/// The turn budget of a handed-over goal: the owner keeps paying for the pane, so the
/// supervisor stops after the same small budget the app chat's handover gets.
const HANDOVER_TURN_LIMIT: u32 = 5;

/// Hands the pane `host_id`/`session_id` to the supervisor as one observed goal: the goal
/// watches the pane the owner already runs and admission types nothing into it. `instruction`
/// is the owner's own words for the work the goal continues. `None` when no hub is open in this
/// daemon.
pub async fn hand_to_supervisor(
    host_id: &str,
    session_id: &str,
    instruction: &str,
) -> Option<
    Result<Admission, ferryx_hub::supervisor::admission::AdmissionError>,
> {
    let installed = current()?;
    Some(hand_over(&installed, host_id, session_id, instruction).await)
}

/// The contract of a handed-over goal: one requirement, the owner's instruction, built the way
/// the app chat builds the requirements of a `submit`. Its check is the one the owner states
/// inline (`<text> | check: <spec>`), or else an explicit owner confirmation; never a prose
/// verifier nothing runs. Admission refuses a contract with no requirement
/// (`GoalError::EmptyContract`), so a handover with nothing to grade is refused here instead of
/// being admitted empty.
pub(crate) fn handover_requirements(
    instruction: &str,
) -> Result<Vec<ferryx_hub::goals::contract::RequirementSpec>, ferryx_hub::supervisor::admission::AdmissionError>
{
    use ferryx_hub::supervisor::admission::AdmissionError;
    if instruction.trim().is_empty() {
        return Err(AdmissionError::Refused {
            code: "SUPERVISOR_INSTRUCTION_REQUIRED",
            message: "a handover needs the owner's instruction: it is the requirement the goal is graded against".into(),
        });
    }
    let requirement = ferryx_hub::supervisor::app_work::handover_requirement(instruction).map_err(
        |rejection| AdmissionError::Refused {
            code: ferryx_hub::supervisor::app_work::SUPERVISOR_CHECK_INVALID,
            message: rejection.message,
        },
    )?;
    Ok(vec![requirement])
}

async fn hand_over(
    installed: &Installed,
    host_id: &str,
    session_id: &str,
    instruction: &str,
) -> Result<Admission, ferryx_hub::supervisor::admission::AdmissionError> {
    use ferryx_hub::supervisor::admission::{installation_owner, AdmissionError, OperationClass};
    use ferryx_hub::supervisor::{
        app_work::resolve_project, handover, identity_of, AdmitRequest, BoundSession,
        ChannelProvider, ExecutionKind, ExecutionTarget,
    };

    let requirements = handover_requirements(instruction)?;
    let pool = installed.autonomy.pool();
    let owner = installation_owner(pool).await?;
    let Some(identity) = identity_of(pool, &owner).await? else {
        return Err(AdmissionError::Unauthorized(format!(
            "no supervisor identity for {owner}"
        )));
    };
    // The fleet names the pane's working directory; a pane it does not list can be neither
    // located on a project nor given a cwd, so it is refused.
    let session_ref = SessionRef::new(host_id, session_id);
    let fleet = installed.session_tools.fleet().await.map_err(|error| {
        AdmissionError::Refused {
            code: "SUPERVISOR_FLEET_UNAVAILABLE",
            message: format!("the fleet was not listed: {error}"),
        }
    })?;
    let Some(session) = fleet.iter().find(|known| known.session_ref == session_ref) else {
        return Err(AdmissionError::Refused {
            code: "SUPERVISOR_SESSION_UNKNOWN",
            message: format!("the fleet does not know session {session_ref}"),
        });
    };
    let title = match session.title.trim() {
        "" => "Handed-over session",
        title => title,
    };
    // Both refusals are read from the hub here rather than taken from the caller: a pane running a
    // bare shell is not an agent session, and a pane the hub itself dispatched already belongs to a
    // goal, so neither may be admitted as a handover.
    let is_shell = session.agent.trim().is_empty();
    let hub_dispatched =
        ferryx_hub::supervisor::handover::session_is_hub_dispatched(pool, host_id, session_id)
            .await?;
    let Some(resolved) = resolve_project(
        pool,
        &identity.supervisor_id,
        instruction,
        title,
        std::slice::from_ref(&session_ref),
        Some(installed.session_tools.as_ref()),
        false,
    )
    .await?
    else {
        return Err(AdmissionError::Refused {
            code: "SUPERVISOR_PROJECT_UNKNOWN",
            message: format!(
                "no project of this supervisor checks out the working directory of {session_ref}"
            ),
        });
    };
    let request = AdmitRequest {
        supervisor_id: identity.supervisor_id,
        owner_principal: owner,
        source_adapter: ChannelProvider::Desktop,
        source_message_id: handover::handover_source_id(host_id, session_id),
        body: instruction.to_owned(),
        project_id: resolved.project_id,
        channel_binding_id: None,
        target: ExecutionTarget {
            kind: ExecutionKind::Pty,
            host_id: host_id.to_owned(),
        },
        title: title.to_owned(),
        cwd: session.cwd.clone(),
        instruction: instruction.to_owned(),
        requirements,
        mode: ferryx_hub::goals::types::GoalMode::Supervised,
        turn_limit: HANDOVER_TURN_LIMIT,
        operation_grant: OperationClass::BASELINE.to_vec(),
    };
    let bound = BoundSession {
        host_id: host_id.to_owned(),
        session_id: session_id.to_owned(),
    };
    handover::handover(pool, request, bound, is_shell, hub_dispatched)
        .await
        .map_err(AdmissionError::Store)
}

/// The autonomy service opened over `hub`, if that is the one installed.
pub(super) fn installed_for(hub: &Arc<ferryx_hub::Hub>) -> Option<Arc<Autonomy>> {
    current()
        .filter(|installed| Arc::ptr_eq(&installed.hub, hub))
        .map(|installed| installed.autonomy)
}

/// The installed recovery scheduler, if the hub is open in this daemon.
pub fn recovery() -> Option<Arc<RecoveryScheduler>> {
    current().map(|installed| installed.recovery)
}

/// The stores the panel reads: the installed autonomy service's, or none.
pub(super) fn panel_sources() -> ferryx_hub::fleet::PanelSources {
    current().map_or_else(Default::default, |installed| ferryx_hub::fleet::PanelSources {
        log: Some(installed.autonomy.action_log()),
        rules: Some(installed.autonomy.rule_store()),
        escalations: Some(installed.autonomy.escalation_source()),
        // The panel snapshot adds the goal list from the hub that serves supervisor state.
        work: None,
    })
}

/// The standing rules `supervisor_converse` writes rule changes to.
pub(super) fn rule_store() -> Option<Arc<dyn ferryx_hub::supervisor::panel_contract::RuleStore>> {
    current().map(|installed| installed.autonomy.rule_store())
}

/// Builds the recovery scheduler over the autonomy service's own stores, pause gate and
/// escalation registry. `control`, `fleet` and `clock` are the seams: production passes the
/// supervisor-marked session control, the full fleet and the system clock.
pub fn build_recovery(
    autonomy: &Arc<Autonomy>,
    control: Arc<dyn SessionControl>,
    fleet: Arc<dyn ferryx_hub::meta::mhc_supervisor::FleetSource>,
    clock: Arc<dyn Clock>,
) -> Arc<RecoveryScheduler> {
    let pause: Arc<dyn PauseGate> = autonomy.gate();
    let service: Arc<Autonomy> = Arc::clone(autonomy);
    let escalations: Arc<dyn RecoveryEscalations> = service;
    Arc::new(RecoveryScheduler::new(RecoveryDeps {
        fleet,
        control,
        rules: autonomy.rule_store(),
        log: autonomy.action_log(),
        classifier: Arc::new(SessionHealthClassifier),
        clock,
        pause,
        escalations,
    }))
}

/// An owner's tap on a recovery card (`recovery:<incident>`), carried out by the recovery
/// scheduler. `None` when `prompt_id` is not a recovery card, so the caller answers it as an
/// ordinary pane prompt. A recovery card has no pane prompt behind it: nothing is typed.
pub async fn answer_recovery_card(prompt_id: &str, option_index: Option<u32>) -> Option<Result<(), CardError>> {
    if !prompt_id.starts_with(CARD_PREFIX) {
        return None;
    }
    let Some(scheduler) = recovery() else {
        return Some(Err(CardError::NotOpen));
    };
    let Some(option) = option_index.and_then(|index| usize::try_from(index).ok()) else {
        return Some(Err(CardError::BadOption));
    };
    Some(scheduler.answer_card(prompt_id, option).await)
}

/// Hands a goal lane's quota fault (the supervisor's own model is out of quota) to recovery,
/// which schedules the retry instead of the loop stopping the lane.
struct GoalQuota {
    scheduler: Arc<RecoveryScheduler>,
}

#[async_trait]
impl QuotaRecovery for GoalQuota {
    async fn quota_fault(&self, lane_key: &str, session_id: &str, detail: &str) -> bool {
        let session_ref = SessionRef::new(
            &crate::remote::reference_chat::files::reference_host_id(),
            session_id,
        );
        self.scheduler
            .report_goal_quota(lane_key, Some(session_ref), detail)
            .await;
        true
    }
}

/// The goal loop's quota recovery, when the recovery scheduler is installed.
pub fn quota_recovery() -> Option<Arc<dyn QuotaRecovery>> {
    let scheduler = recovery()?;
    let quota: Arc<dyn QuotaRecovery> = Arc::new(GoalQuota { scheduler });
    Some(quota)
}

/// Re-runs the goal loop for a lane whose quota fault recovery waited out.
pub(super) struct GoalRetry {
    pool: ferryx_hub::goals::SqlitePool,
    bridge: Arc<super::DaemonBridge>,
    quota: Arc<dyn QuotaRecovery>,
}

impl GoalRetry {
    pub(super) fn new(
        pool: ferryx_hub::goals::SqlitePool,
        bridge: Arc<super::DaemonBridge>,
        quota: Arc<dyn QuotaRecovery>,
    ) -> Self {
        Self { pool, bridge, quota }
    }
}

#[async_trait]
impl LoopRetry for GoalRetry {
    async fn retry(&self, lane_key: &str) -> ferryx_hub::error::Result<()> {
        self.retry_outcome(lane_key).await.map(|_| ())
    }

    /// `Ok(None)` from the goal loop means the lane has no goal to run: nothing was resumed.
    async fn retry_outcome(&self, lane_key: &str) -> ferryx_hub::error::Result<RetryOutcome> {
        let judge = ferryx_hub::judge::Judge::from_config(ferryx_hub::judge::typesafe_from_env());
        let outcome = on_turn_settled_with(
            &self.pool,
            &judge,
            self.bridge.as_ref(),
            lane_key,
            true,
            Some(self.quota.as_ref()),
        )
        .await
        .map_err(|error| ferryx_hub::error::HubError::message(error.to_string()))?;
        Ok(retry_outcome_of(outcome.as_ref()))
    }

    /// The lane's bounded retries ran out: the loop's own stop path blocks it as degraded.
    async fn give_up(&self, lane_key: &str, detail: &str) -> ferryx_hub::error::Result<()> {
        ferryx_hub::goals::loop_driver::stop_degraded(&self.pool, lane_key, detail)
            .await
            .map(|_| ())
            .map_err(|error| ferryx_hub::error::HubError::message(error.to_string()))
    }
}

/// What a goal-loop pass means for recovery: only a pass that left the lane running is a
/// resume. `None` is a lane with no goal; a pass that stopped the lane (degraded supervisor,
/// unavailable judge, any stop rule) resumed nothing.
fn retry_outcome_of(outcome: Option<&ferryx_hub::goals::loop_driver::LoopOutcome>) -> RetryOutcome {
    match outcome {
        None => RetryOutcome::NothingToResume,
        Some(outcome) => match outcome.stop_reason {
            Some(reason) => RetryOutcome::Stopped(reason.to_string()),
            None => RetryOutcome::Resumed,
        },
    }
}

/// Publishes through the daemon's owner event channel (`panel.decision|action|rules`). With
/// `sessions` set, a decision or action for a pane of this computer also publishes that pane's
/// freshly overlaid `panel.session`, since handling and decisions move its attention group.
#[derive(Default)]
pub struct OwnerChannel {
    pub(crate) sessions: Option<SessionRefresh>,
}

/// Where [`OwnerChannel`] reads a pane from, and the stores its attention is overlaid with.
pub(crate) struct SessionRefresh {
    pub(crate) state: std::sync::Weak<RemoteGatewayState>,
    pub(crate) sources: Arc<dyn Fn() -> ferryx_hub::fleet::PanelSources + Send + Sync>,
}

impl OwnerChannel {
    fn refresh(&self, session_ref: &SessionRef) {
        if let Some(sessions) = &self.sessions {
            super::refresh_panel_session(sessions.state.clone(), session_ref, (sessions.sources)());
        }
    }
}

impl PanelPublisher for OwnerChannel {
    fn decision(&self, session_ref: &SessionRef, decision: Option<&Escalation>) {
        super::publish_panel_decision(session_ref, decision);
        self.refresh(session_ref);
    }

    fn action(&self, action: &ActionEntry) {
        super::publish_panel_action(action);
        if let Some(session_ref) = &action.session_ref {
            self.refresh(session_ref);
        }
    }

    fn rules(&self, rules: &[StandingRule]) {
        super::publish_panel_rules(rules);
    }
}

/// The paired computers with a machine grant, from the daemon's own paired-host service.
pub struct PairedDirectory {
    client: crate::daemon::client::DaemonClient,
}

#[async_trait]
impl HostDirectory for PairedDirectory {
    async fn hosts(&self) -> Vec<PairedHost> {
        use crate::paired_host::inventory::{AuthStatus, GrantScope};
        let Ok(hosts) = self.client.paired_host_list().await else {
            return Vec::new();
        };
        hosts
            .into_iter()
            .filter(|host| {
                host.grant_scope == GrantScope::Machine && host.auth_status == AuthStatus::Paired
            })
            .map(|host| PairedHost {
                online: host.online && host.unavailable_reason.is_none(),
                label: host.display_label,
                host_id: host.host_id,
            })
            .collect()
    }
}

/// Whether `host_id` names this computer in a session ref.
pub(super) fn is_local_host(host_id: &str) -> bool {
    local_host_ids().iter().any(|local| local == host_id)
}

/// Host ids that mean this computer in a session ref.
fn local_host_ids() -> Vec<String> {
    vec![
        ferryx_hub::agent_control::LOCAL_HOST_ID.to_owned(),
        crate::remote::reference_chat::files::reference_host_id(),
    ]
}

/// How often the daemon polls paired hosts for fleet session changes so desktop and mobile
/// clients receive live `panel.session` updates for remote machines, not just the initial read.
/// It polls only while a hub generation runs and an owner panel channel is subscribed.
const REMOTE_FLEET_SYNC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteSessionFingerprint {
    lease_expires_at_ms: Option<i64>,
    completed_at_ms: Option<i64>,
    last_seen_at_ms: Option<i64>,
    episode_id: Option<String>,
    state: String,
    stale: bool,
    reason: Option<String>,
    pending_prompt_id: Option<String>,
    attention_group: Option<ferryx_hub::supervisor::panel_contract::AttentionGroup>,
    health: Option<ferryx_hub::supervisor::panel_contract::HealthKind>,
}

fn remote_fingerprint(session: &FleetSession) -> RemoteSessionFingerprint {
    RemoteSessionFingerprint {
        lease_expires_at_ms: session.lease_expires_at_ms,
        completed_at_ms: session.completed_at_ms,
        last_seen_at_ms: session.last_seen_at_ms,
        episode_id: session.episode_id.clone(),
        state: session.state.clone(),
        stale: session.stale,
        reason: session.reason.clone(),
        pending_prompt_id: session.pending_prompt.as_ref().map(|prompt| prompt.prompt_id.clone()),
        attention_group: session.attention.as_ref().map(|attention| attention.group),
        health: session.health.clone(),
    }
}

/// Computes which paired-host sessions appeared or changed since `previous`, updating `previous`
/// in place so unchanged ticks emit zero frames.
fn diff_remote_fleet_sessions(
    previous: &mut std::collections::HashMap<SessionRef, RemoteSessionFingerprint>,
    next: &[FleetSession],
    succeeded: &std::collections::HashSet<String>,
) -> (Vec<FleetSession>, Vec<SessionRef>) {
    let mut changed = Vec::new();
    let next_refs: std::collections::HashSet<_> = next.iter().map(|session| session.session_ref.clone()).collect();
    let removed: Vec<_> = previous.keys().filter(|reference| succeeded.contains(reference.host_id()) && !next_refs.contains(*reference)).cloned().collect();
    for reference in &removed { previous.remove(reference); }
    for session in next {
        let fp = remote_fingerprint(session);
        let moved = previous.get(&session.session_ref).is_none_or(|old| *old != fp);
        if moved {
            changed.push(session.clone());
        }
        previous.insert(session.session_ref.clone(), fp);
    }
    (changed, removed)
}

/// Reads one paired-host session overlaid with `sources`, for `refresh_panel_session`.
pub(crate) async fn remote_fleet_session_over(
    session_ref: &SessionRef,
    sources: &ferryx_hub::fleet::PanelSources,
) -> Option<FleetSession> {
    let source = current().and_then(|installed| installed.remote_fleet)?;
    let remote = ferryx_hub::meta::mhc_supervisor::FleetSource::list(source.as_ref())
        .await
        .ok()?;
    let found = remote.into_iter().find(|session| &session.session_ref == session_ref)?;
    let since_ms = super::unix_ms() - super::PANEL_LOG_WINDOW_MS;
    Some(ferryx_hub::fleet::overlay_attention_from_sources(found, sources, since_ms).await)
}

fn start_remote_fleet_sync(
    remote: Arc<RemoteFleetSource>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut seen: std::collections::HashMap<SessionRef, RemoteSessionFingerprint> =
            std::collections::HashMap::new();
        let mut interval = tokio::time::interval(REMOTE_FLEET_SYNC_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // Armed before the check, so a subscriber or a generation from here on wakes it.
            let wake = super::PANEL_CONSUMERS_CHANGED.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            if !(super::panel_watched() && super::generation_running().await) {
                tokio::select! {
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() {
                            break;
                        }
                    }
                    () = wake => {}
                }
                continue;
            }
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let Ok((raw_remote, succeeded)) = remote.list_with_successful_hosts().await
                    else {
                        continue;
                    };
                    let sources = panel_sources();
                    let since_ms = super::unix_ms() - super::PANEL_LOG_WINDOW_MS;
                    let mut overlaid = Vec::with_capacity(raw_remote.len());
                    for session in raw_remote {
                        overlaid.push(
                            ferryx_hub::fleet::overlay_attention_from_sources(
                                session, &sources, since_ms,
                            )
                            .await,
                        );
                    }
                    let (changed, removed) = diff_remote_fleet_sessions(&mut seen, &overlaid, &succeeded);
                    for session in changed {
                        super::publish_panel_session(&session);
                    }
                    for reference in removed {
                        super::publish_panel_session_removed(&reference);
                    }
                }
            }
        }
    });
}

/// This computer's sessions and every paired computer's, merged with the stale rule. The local
/// list is read in-process; the paired hosts go through the hub's agent control. Non-owner
/// redaction is unchanged: callers of this are owner-authorized (the panel and fleet routes,
/// the owner socket); a non-owner never reaches it.
pub async fn fleet_sessions(state: &Arc<RemoteGatewayState>) -> Vec<FleetSession> {
    let mut sessions = super::local_fleet_sessions(state).await;
    if let Some(source) = current().and_then(|installed| installed.remote_fleet) {
        match ferryx_hub::meta::mhc_supervisor::FleetSource::list(source.as_ref()).await {
            Ok(remote) => sessions.extend(remote),
            Err(error) => tracing::warn!(%error, "the paired-host fleet was not read"),
        }
    }
    // The hub's handling entries and decisions decide who acts next on every session.
    let sources = panel_sources();
    let since_ms = super::unix_ms() - super::PANEL_LOG_WINDOW_MS;
    let mut overlaid = Vec::with_capacity(sessions.len());
    for session in sessions {
        overlaid.push(ferryx_hub::fleet::overlay_attention_from_sources(session, &sources, since_ms).await);
    }
    // Opt-in rolling summaries (T24): only written summary rows, only with the switch on. The
    // switch is read fresh from the hub env file, so off the runtime.
    if let Some(installed) = current() {
        let enabled = tokio::task::spawn_blocking(ferryx_hub::sessions::summary::enabled_now)
            .await
            .unwrap_or(false);
        ferryx_hub::fleet::apply_summaries(&installed.hub.pool, &mut overlaid, enabled).await;
    }
    overlaid
}

/// The engine's `FleetSource`: this computer plus the paired hosts.
struct FullFleet {
    state: Arc<RemoteGatewayState>,
}

#[async_trait]
impl ferryx_hub::meta::mhc_supervisor::FleetSource for FullFleet {
    async fn list(&self) -> ferryx_hub::error::Result<Vec<FleetSession>> {
        Ok(fleet_sessions(&self.state).await)
    }
}

/// Opens the stores over `launch.hub`, sets the pause flag and builds the recovery scheduler and
/// the engine's session tools. Called when a hub opens (start, and a promotion that reopened it);
/// a second call for the same hub keeps the first, one for another hub replaces it.
pub(super) async fn install(launch: &HubLaunch) {
    if current().is_some_and(|installed| Arc::ptr_eq(&installed.hub, &launch.hub)) {
        return;
    }
    uninstall();
    let state = Arc::clone(launch.server.remote_state());
    let pool = launch.hub.pool.clone();
    let bridge: Arc<dyn ferryx_hub::agent_control::AgentControl> = launch.bridge.clone();
    // One owner-guarded, host-routed, supervisor-marked agent control under every session tool
    // and every autonomous answer (T6's `AgentSessionControl` runs on top of it).
    let control: Arc<dyn ferryx_hub::agent_control::AgentControl> =
        Arc::new(SupervisorAgentControl::new(bridge, local_host_ids(), pool.clone()));
    let session_control: Arc<dyn SessionControl> = Arc::new(AgentSessionControl::new(control.clone()));
    let channel = OwnerChannel {
        sessions: Some(SessionRefresh { state: Arc::downgrade(&state), sources: Arc::new(panel_sources) }),
    };
    // The engine judges a prompt the rules, the contract and the owner's past answers could not
    // settle (todo 7). Without an installed engine the gate escalates as before.
    let judge: Option<Arc<dyn ferryx_hub::supervisor::prompt_judge::PromptJudge>> =
        ferryx_hub::meta::mhc_supervisor::installed().map(|engine| {
            Arc::new(ferryx_hub::supervisor::prompt_judge::EnginePromptJudge::new(engine))
                as Arc<dyn ferryx_hub::supervisor::prompt_judge::PromptJudge>
        });
    let autonomy = match Autonomy::open_with(pool.clone(), session_control.clone(), Arc::new(channel), judge).await {
        Ok(autonomy) => autonomy,
        Err(error) => {
            tracing::warn!(%error, "supervisor autonomy was not opened; the panel stays empty");
            return;
        }
    };
    // Reading the paired hosts needs no owner identity (a fresh install has none yet), so the
    // fleet reads the bridge directly; every write goes through the guarded control above.
    let remote = Arc::new(RemoteFleetSource::new(
        launch.bridge.clone(),
        pool.clone(),
        Arc::new(PairedDirectory { client: launch.bridge.client.clone() }),
    ));
    super::set_panel_paused(ferryx_hub::control::is_paused(&pool).await.unwrap_or(false));
    let scheduler = build_recovery(
        &autonomy,
        session_control,
        Arc::new(FullFleet { state: Arc::clone(&state) }),
        Arc::new(SystemClock),
    );
    let tools = Arc::new(
        ferryx_hub::meta::mhc_supervisor::SessionTools::new(
            Arc::new(AgentSessionControl::new(control)),
            Arc::new(FullFleet { state }),
        )
        .with_gate(autonomy.gate()),
    );
    let (sync_stop_tx, sync_stop_rx) = tokio::sync::watch::channel(false);
    start_remote_fleet_sync(Arc::clone(&remote), sync_stop_rx);
    super::slot_set(
        &super::PANEL_AUTONOMY,
        Some(Installed {
            hub: Arc::clone(&launch.hub),
            autonomy,
            recovery: scheduler,
            session_tools: tools,
            remote_fleet: Some(remote),
            remote_sync_stop: Some(Arc::new(sync_stop_tx)),
        }),
    );
}

/// One pane observation: read the session in the fleet shape and let autonomy answer or
/// escalate its pending prompt. Event driven, called from the daemon's observer loop.
pub async fn observe(state: &Arc<RemoteGatewayState>, session_id: &str) {
    let Some(autonomy) = installed() else { return };
    match super::local_fleet_session(state, session_id).await {
        Some(session) => autonomy.observe(&session).await,
        None => {
            let session_ref = SessionRef::new(
                &crate::remote::reference_chat::files::reference_host_id(),
                session_id,
            );
            autonomy.clear(&session_ref);
        }
    }
}

/// An answer typed into a pane (card tap, phone, desktop or terminal) by anyone but the
/// supervisor: the owner's. Claimed before the write and recorded once it went through.
pub struct PendingOwnerAnswer {
    autonomy: Arc<Autonomy>,
    answer: ferryx_hub::supervisor::autonomy::OwnerAnswer,
    option_index: usize,
}

impl PendingOwnerAnswer {
    pub async fn recorded(self) {
        self.autonomy.record_owner_answer(self.answer, self.option_index).await;
    }
}

/// The owner answer behind an agent-control `Answer` op typed on this computer, when it is the
/// owner's (not a supervisor request id) and names a tracked prompt.
pub fn owner_answer_of(op: &AgentControlOp) -> Option<PendingOwnerAnswer> {
    owner_answer_with(&installed()?, None, op)
}

/// The same for an answer forwarded to the paired computer `host_id`: the prompt is looked up
/// under that computer's session refs only, never a local pane with the same ids.
pub fn forwarded_owner_answer_of(host_id: &str, op: &AgentControlOp) -> Option<PendingOwnerAnswer> {
    owner_answer_with(&installed()?, Some(host_id), op)
}

pub(crate) fn owner_answer_with(
    autonomy: &Arc<Autonomy>,
    host_id: Option<&str>,
    op: &AgentControlOp,
) -> Option<PendingOwnerAnswer> {
    let AgentControlOp::Answer { session_id, prompt_id, answer, request_id, .. } = op else {
        return None;
    };
    if ferryx_hub::supervisor::adapters::is_supervisor_request(request_id.as_deref()) {
        return None;
    }
    let option_index = usize::try_from(answer.option_index?).ok()?;
    let claimed = autonomy.peek_owner_answer(|host| host_is(host_id, host), session_id, prompt_id)?;
    Some(PendingOwnerAnswer { autonomy: Arc::clone(autonomy), answer: claimed, option_index })
}

/// Whether a session ref's host is the computer an answer was typed on: `None` is this one.
fn host_is(typed_on: Option<&str>, ref_host: &str) -> bool {
    match typed_on {
        Some(host) => ref_host == host,
        None => local_host_ids().iter().any(|local| local == ref_host),
    }
}

/// The same for the desktop prompt-answer path (`AgentPromptAnswer`).
pub fn owner_prompt_answer_of(
    session_id: &str,
    prompt_id: &str,
    key: Option<&str>,
) -> Option<PendingOwnerAnswer> {
    let option_index = key?.trim().parse::<usize>().ok()?;
    let autonomy = installed()?;
    let claimed = autonomy.peek_owner_answer(|host| host_is(None, host), session_id, prompt_id)?;
    Some(PendingOwnerAnswer { autonomy, answer: claimed, option_index })
}

/// The option a keystroke picks on a tracked prompt: one ASCII digit `1..=option_count`. Enter
/// and CR are never an answer: a pending prompt has no highlighted option, so recording one
/// would teach the wrong precedent.
pub(crate) fn typed_option_index(bytes: &[u8], option_count: usize) -> Option<usize> {
    let [digit] = bytes else { return None };
    let index = usize::from(digit.checked_sub(b'1')?);
    (index < option_count).then_some(index)
}

/// The owner answer behind bytes typed straight into a pane of `session_id` in this daemon (the
/// desktop's terminal, the phone, the web): the option their digit picks on that session's
/// tracked prompt. The caller records it once the write went through.
pub fn typed_answer_of(session_id: &str, bytes: &[u8]) -> Option<PendingOwnerAnswer> {
    typed_answer_with(&installed()?, session_id, bytes)
}

pub(crate) fn typed_answer_with(
    autonomy: &Arc<Autonomy>,
    session_id: &str,
    bytes: &[u8],
) -> Option<PendingOwnerAnswer> {
    let (answer, option_index) = autonomy.peek_owner_answer_where(
        |host| host_is(None, host),
        session_id,
        |prompt| typed_option_index(bytes, prompt.options.len()),
    )?;
    Some(PendingOwnerAnswer { autonomy: Arc::clone(autonomy), answer, option_index })
}

/// One daemon observation: a blocked or prompting pane is read and handed to autonomy; any
/// other reading only clears the card of a prompt that is gone. The read runs in its own task
/// so the observer loop never waits on it.
pub fn observed(state: &Arc<RemoteGatewayState>, observation: &crate::agent_control::events::AgentObservation) {
    let Some(autonomy) = installed() else { return };
    let blocked = observation.prompt_id.is_some()
        || matches!(observation.state, crate::agent_control::AgentControlState::Blocked);
    if !blocked {
        let host = crate::remote::reference_chat::files::reference_host_id();
        autonomy.clear(&SessionRef::new(&host, &observation.session_id));
        return;
    }
    let (state, session_id) = (Arc::clone(state), observation.session_id.clone());
    tokio::spawn(async move { observe(&state, &session_id).await });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::remote::reference_chat::types::ReferencePromptAnswer;
    use ferryx_hub::supervisor::panel_contract::PendingPrompt;

    struct NoControl;

    #[async_trait]
    impl SessionControl for NoControl {
        async fn stop(&self, _: &SessionRef) -> ferryx_hub::error::Result<()> {
            Ok(())
        }
        async fn send(&self, _: &SessionRef, _: &str) -> ferryx_hub::error::Result<()> {
            Ok(())
        }
        async fn answer(&self, _: &SessionRef, _: &str, _: Option<&str>, _: usize) -> ferryx_hub::error::Result<Option<String>> {
            Ok(None)
        }
        async fn read_tail(&self, _: &SessionRef, _: usize) -> ferryx_hub::error::Result<String> {
            Ok(String::new())
        }
    }

    fn blocked(id: &str) -> FleetSession {
        FleetSession {
            session_ref: SessionRef::new("local", "s1"),
            host_id: "local".into(),
            host_label: "This computer".into(),
            title: "ferryx".into(),
            cwd: "/nonexistent/panel-autonomy-test".into(),
            agent: "claude".into(),
            state: "blocked".into(),
            state_source: "screen".into(),
            screen_readable: true,
            event_sequence: None,
            event_is_snapshot: false,
            state_since_ms: None,
            screen_changed_at_ms: None,
            pending_prompt: Some(PendingPrompt {
                origin: ferryx_hub::supervisor::panel_contract::PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
                prompt_id: id.into(),
                kind: "question".into(),
                question: "Which package manager should I use?".into(),
                command: None,
                options: vec!["npm".into(), "pnpm".into()],
                screen_revision: Some(format!("rev-{id}")),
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
        }
    }

    fn answer_op(id: &str, request_id: Option<&str>) -> AgentControlOp {
        AgentControlOp::Answer {
            session_id: "s1".into(),
            prompt_id: id.into(),
            screen_revision: format!("rev-{id}"),
            answer: ReferencePromptAnswer { option_index: Some(1), ..Default::default() },
            request_id: request_id.map(str::to_owned),
        }
    }

    async fn next_of(
        frames: &mut tokio::sync::broadcast::Receiver<serde_json::Value>,
        kind: &str,
    ) -> serde_json::Value {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let frame = frames.recv().await.expect("the owner channel stays open");
                // The channel is process-wide; other tests publish on it too.
                let ours = frame["sessionRef"] == "local:s1"
                    || frame["action"]["sessionRef"] == "local:s1"
                    || frame["rules"].is_array();
                if frame["type"] == kind && ours {
                    return frame;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {kind} frame reached the owner channel"))
    }

    /// Real stores, real owner channel: a decision, an action and a rule change each reach the
    /// owner event channel, and an owner answer through the daemon's op path is learned once
    /// while the supervisor's own answer is not.
    #[tokio::test]
    async fn real_mutations_reach_the_owner_channel_and_owner_answers_are_learned() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(pool.clone(), Arc::new(NoControl), Arc::new(OwnerChannel::default()))
            .await
            .unwrap();
        let mut frames = super::super::subscribe_panel_events();

        autonomy.observe(&blocked("p1")).await;
        let opened = next_of(&mut frames, super::super::PANEL_DECISION_EVENT).await;
        assert_eq!(opened["sessionRef"], "local:s1");
        assert_eq!(opened["decision"]["prompt"]["question"], "Which package manager should I use?");
        let pending = autonomy.escalation_source().pending().await.unwrap();
        assert_eq!(pending.len(), 1);

        // A supervisor-marked answer is not the owner's.
        let supervisor = answer_op("p1", Some("sup-tool-abc"));
        assert!(owner_answer_with(&autonomy, None, &supervisor).is_none());
        // The owner's, through the same op, is claimed and recorded once it went through.
        let owner = answer_op("p1", Some("phone-1"));
        let claimed = owner_answer_with(&autonomy, None, &owner).expect("a tracked, unsettled prompt");
        claimed.recorded().await;
        // The log line is published before the card resolves.
        let action = next_of(&mut frames, super::super::PANEL_ACTION_EVENT).await;
        assert_eq!(action["action"]["summary"], "You chose pnpm");
        let resolved = next_of(&mut frames, super::super::PANEL_DECISION_EVENT).await;
        assert!(resolved["decision"].is_null(), "{resolved}");
        assert!(autonomy.escalation_source().pending().await.unwrap().is_empty());
        // The same answer reported twice is learned once.
        assert!(owner_answer_with(&autonomy, None, &owner).is_none());

        let rules = autonomy.rule_store();
        let first = rules.list().await.unwrap().remove(0);
        rules.upsert(first).await.unwrap();
        let rule_frame = next_of(&mut frames, super::super::PANEL_RULES_EVENT).await;
        assert_eq!(rule_frame["rules"].as_array().unwrap().len(), 4);
    }

    /// Backend and prompt ids are only unique per computer. An answer forwarded to a paired
    /// computer is learned from that computer's prompt, and a local answer never claims it.
    #[tokio::test]
    async fn a_forwarded_owner_answer_claims_only_the_paired_hosts_prompt() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(pool, Arc::new(NoControl), Arc::new(Silent)).await.unwrap();
        let mut remote = blocked("p1");
        remote.session_ref = SessionRef::new("omarchy", "s1");
        remote.host_id = "omarchy".into();
        autonomy.observe(&remote).await;
        let owner = answer_op("p1", Some("phone-1"));

        assert!(owner_answer_with(&autonomy, None, &owner).is_none(), "a local answer is not omarchy's");
        assert!(owner_answer_with(&autonomy, Some("other"), &owner).is_none());
        let claimed = owner_answer_with(&autonomy, Some("omarchy"), &owner).expect("omarchy's tracked prompt");
        claimed.recorded().await;
        assert!(owner_answer_with(&autonomy, Some("omarchy"), &owner).is_none(), "learned once");
        let supervisor = answer_op("p1", Some("sup-tool-abc"));
        assert!(owner_answer_with(&autonomy, Some("omarchy"), &supervisor).is_none());
    }

    /// A digit on a tracked prompt is the option it names, one-based; Enter, multi-byte input,
    /// digits past the last option and a digit typed as part of a longer write are not answers.
    #[test]
    fn only_a_single_digit_names_an_option() {
        assert_eq!(typed_option_index(b"1", 3), Some(0));
        assert_eq!(typed_option_index(b"2", 3), Some(1));
        assert_eq!(typed_option_index(b"3", 3), Some(2));
        assert_eq!(typed_option_index(b"0", 3), None);
        assert_eq!(typed_option_index(b"4", 3), None);
        assert_eq!(typed_option_index(b"\r", 3), None);
        assert_eq!(typed_option_index(b"\n", 3), None);
        assert_eq!(typed_option_index(b"", 3), None);
        assert_eq!(typed_option_index(b"12", 3), None);
        assert_eq!(typed_option_index(b"2x", 3), None);
        assert_eq!(typed_option_index(b"1", 0), None);
        assert_eq!(typed_option_index("\u{662}".as_bytes(), 3), None);
    }

    /// A digit typed into a pane the supervisor tracks nothing for claims nothing: no prompt,
    /// no record.
    #[tokio::test]
    async fn a_digit_with_no_tracked_prompt_records_nothing() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(pool, Arc::new(NoControl), Arc::new(Silent)).await.unwrap();

        assert!(typed_answer_with(&autonomy, "s1", b"1").is_none());
        // A tracked prompt on another session is not this session's.
        autonomy.observe(&blocked("p1")).await;
        assert!(typed_answer_with(&autonomy, "s2", b"1").is_none());
        // Nor is a keystroke that names no option.
        assert!(typed_answer_with(&autonomy, "s1", b"\r").is_none());
        assert!(typed_answer_with(&autonomy, "s1", b"9").is_none());
        let labels = autonomy
            .answer_history()
            .recent_labels(&blocked("p1").pending_prompt.unwrap(), "/nonexistent/panel-autonomy-test", "claude")
            .await
            .unwrap();
        assert!(labels.is_empty());
    }

    /// The owner types "2" into a pane blocked on a three-option prompt: through the same
    /// accessor the daemon's Write handler calls, the answer joins the history once, the log
    /// says what they chose, and the card resolves. The same digit again records nothing.
    #[tokio::test]
    async fn a_digit_typed_into_a_pane_is_learned_once() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(pool.clone(), Arc::new(NoControl), Arc::new(Silent))
            .await
            .unwrap();
        // The slot is per test thread, as in `take_recovery_card`.
        super::super::slot_set(
            &super::super::PANEL_AUTONOMY,
            Some(Installed {
                hub: ferryx_hub::Hub::with_policy(
                    pool,
                    Arc::new(ferryx_hub::agent_control::RecordingControl::default()),
                    ferryx_hub::HubConfig::default(),
                    ferryx_hub::sessions::watch::NotifyPolicy::default(),
                ),
                recovery: build_recovery(
                    &autonomy,
                    Arc::new(NoControl),
                    Arc::new(FixedFleet { sessions: Vec::new() }),
                    Arc::new(FakeClock::new(START_MS)),
                ),
                session_tools: Arc::new(ferryx_hub::meta::mhc_supervisor::SessionTools::new(
                    Arc::new(NoControl),
                    Arc::new(FixedFleet { sessions: Vec::new() }),
                )),
                autonomy: Arc::clone(&autonomy),
                remote_fleet: None,
                remote_sync_stop: None,
            }),
        );
        let mut prompt = blocked("p1");
        prompt.pending_prompt.as_mut().unwrap().options =
            vec!["npm".into(), "pnpm".into(), "bun".into()];
        autonomy.observe(&prompt).await;

        let claimed = typed_answer_of("s1", b"2").expect("a tracked, unsettled prompt");
        claimed.recorded().await;

        let labels = autonomy
            .answer_history()
            .recent_labels(prompt.pending_prompt.as_ref().unwrap(), "/nonexistent/panel-autonomy-test", "claude")
            .await
            .unwrap();
        assert_eq!(labels, vec!["pnpm".to_owned()]);
        let log = autonomy.action_log().list_today(0).await.unwrap();
        assert_eq!(log.len(), 1, "{log:?}");
        assert_eq!(log[0].summary, "You chose pnpm");
        assert!(autonomy.escalation_source().pending().await.unwrap().is_empty());

        assert!(typed_answer_of("s1", b"2").is_none(), "learned once");
        assert_eq!(autonomy.action_log().list_today(0).await.unwrap().len(), 1);
        super::super::slot_set(&super::super::PANEL_AUTONOMY, None);
    }

    /// The owner channel is process-wide, so the test that watches it is the only one that
    /// publishes on it.
    struct Silent;

    impl PanelPublisher for Silent {
        fn decision(&self, _: &SessionRef, _: Option<&Escalation>) {}
        fn action(&self, _: &ActionEntry) {}
        fn rules(&self, _: &[StandingRule]) {}
    }

    #[tokio::test]
    async fn the_panel_snapshot_reads_the_installed_real_sources() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(pool, Arc::new(NoControl), Arc::new(Silent)).await.unwrap();
        autonomy.observe(&blocked("p2")).await;
        let sources = ferryx_hub::fleet::PanelSources {
            log: Some(autonomy.action_log()),
            rules: Some(autonomy.rule_store()),
            escalations: Some(autonomy.escalation_source()),
            work: None,
        };
        let snapshot = ferryx_hub::fleet::assemble_panel(&sources, vec![blocked("p2")], false, true, 0).await;
        assert_eq!(snapshot.decisions.len(), 1);
        assert_eq!(snapshot.rules.len(), 4);
        assert_eq!(snapshot.sessions.len(), 1);
        assert!(!snapshot.setup_required);
    }

    /// Epoch ms the fake clock starts at.
    const START_MS: i64 = 1_800_000_000_000;

    /// An open recovery card (its prompt id) of a scheduler installed for the calling test
    /// only (the slot is per test thread): four sessions on another computer stalled, were
    /// restarted once and stalled again, so each has a card.
    pub(crate) async fn take_recovery_card() -> String {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(pool.clone(), Arc::new(NoControl), Arc::new(Silent)).await.unwrap();
        let stalled = |n: u32| {
            let mut s = outage_session();
            s.session_ref = SessionRef::new("mac-2", &format!("card{n}"));
            s.state_since_ms = Some(START_MS - 600_000);
            s.screen_changed_at_ms = Some(START_MS - 600_000);
            s
        };
        let clock = Arc::new(FakeClock::new(START_MS));
        let scheduler = build_recovery(
            &autonomy,
            Arc::new(ScriptedControl::default()),
            Arc::new(FixedFleet { sessions: (1..=4).map(stalled).collect() }),
            clock.clone(),
        );
        // The typed clock starts at first sight: the quiet stream stalls after the threshold, is
        // restarted once, stays quiet and stalls again, which opens the card.
        scheduler.tick().await;
        let mut cards = Vec::new();
        for _ in 0..60 {
            clock.advance(30_000);
            scheduler.tick().await;
            cards = autonomy.escalation_source().pending().await.unwrap();
            if cards.len() == 4 {
                break;
            }
        }
        assert_eq!(cards.len(), 4, "{cards:?}");
        let hub = ferryx_hub::Hub::with_policy(
            pool,
            Arc::new(ferryx_hub::agent_control::RecordingControl::default()),
            ferryx_hub::HubConfig::default(),
            ferryx_hub::sessions::watch::NotifyPolicy::default(),
        );
        let session_tools = Arc::new(ferryx_hub::meta::mhc_supervisor::SessionTools::new(
            Arc::new(NoControl),
            Arc::new(FixedFleet { sessions: Vec::new() }),
        ));
        super::super::slot_set(
            &super::super::PANEL_AUTONOMY,
            Some(Installed { hub, autonomy, recovery: scheduler, session_tools, remote_fleet: None, remote_sync_stop: None }),
        );
        cards[0].prompt.prompt_id.clone()
    }

    /// A recoverable worktree, the pane's own path: the project host binding of the fixture and
    /// the pane's cwd are the same checkout.
    const HANDOVER_CWD: &str = "/nonexistent/handover-test";

    /// An agent pane in this computer's fleet, working in [`HANDOVER_CWD`].
    fn agent_pane(cwd: &str) -> FleetSession {
        FleetSession {
            pending_prompt: None,
            state: "working".into(),
            cwd: cwd.to_owned(),
            ..blocked("p1")
        }
    }

    /// The state `hand_over` reads: a hub with one project checked out at `cwd`, the autonomy
    /// service over it, and a fleet that reports one agent pane there.
    async fn handover_fixture(cwd: &str) -> (ferryx_hub::goals::SqlitePool, Installed) {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::supervisor::provision_owner(
            &pool,
            "desktop:owner",
            "ferryx",
            "github.com/example/ferryx",
            "local",
            &format!("{cwd}/.git"),
        )
        .await
        .unwrap();
        let autonomy = Autonomy::open(pool.clone(), Arc::new(NoControl), Arc::new(Silent))
            .await
            .unwrap();
        let installed = Installed {
            hub: ferryx_hub::Hub::with_policy(
                pool.clone(),
                Arc::new(ferryx_hub::agent_control::RecordingControl::default()),
                ferryx_hub::HubConfig::default(),
                ferryx_hub::sessions::watch::NotifyPolicy::default(),
            ),
            recovery: build_recovery(
                &autonomy,
                Arc::new(NoControl),
                Arc::new(FixedFleet {
                    sessions: Vec::new(),
                }),
                Arc::new(FakeClock::new(START_MS)),
            ),
            session_tools: Arc::new(ferryx_hub::meta::mhc_supervisor::SessionTools::new(
                Arc::new(NoControl),
                Arc::new(FixedFleet {
                    sessions: vec![agent_pane(cwd)],
                }),
            )),
            autonomy,
            remote_fleet: None,
            remote_sync_stop: None,
        };
        (pool, installed)
    }

    /// Handing over a running pane admits a goal graded against the owner's own instruction:
    /// one requirement, in the app chat's `r1` shape. Admission refuses a contract with no
    /// requirement, which is what the empty `Vec` used to send it.
    #[tokio::test]
    async fn a_handed_over_pane_carries_the_owner_instruction_as_its_one_requirement() {
        let (pool, installed) = handover_fixture(HANDOVER_CWD).await;
        let instruction = "  finish the fetch cache and run the verifier  ";

        let admission = hand_over(&installed, "local", "s1", instruction)
            .await
            .expect("a handover with an instruction is admitted");
        let goal = ferryx_hub::supervisor::goal_of(&pool, &admission.receipt.goal_id)
            .await
            .unwrap()
            .expect("the goal was committed");
        assert_eq!(goal.run_state, ferryx_hub::supervisor::RunState::Running);

        let contract = ferryx_hub::goals::contract::contract_of(&pool, &goal.lane_key)
            .await
            .unwrap()
            .expect("the goal has a contract");
        assert_eq!(contract.requirements.len(), 1, "{contract:?}");
        let requirement = &contract.requirements[0];
        assert_eq!(requirement.id, "r1");
        assert_eq!(requirement.text, instruction.trim());
        // Nothing in the instruction is a check Ferryx runs: the owner confirms it, explicitly.
        assert_eq!(
            ferryx_hub::lanes::checks::stored_check(&requirement.verifier),
            Some(ferryx_hub::lanes::signals::DoneSignal::OwnerConfirms {
                question: format!("Is this done: {}?", instruction.trim()),
            })
        );
        assert!(!requirement.verifier.contains("independent verification"));
        // The pane is observed, not typed into: no dispatch is left to send.
        let ready = ferryx_hub::supervisor::dispatches_of(&pool, &admission.receipt.goal_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|dispatch| dispatch.state == ferryx_hub::supervisor::DispatchState::Ready)
            .count();
        assert_eq!(ready, 0);
    }

    /// An instruction with nothing in it is refused with the panel's own code instead of being
    /// admitted as a contract with no requirement to grade.
    #[tokio::test]
    async fn a_handover_with_no_instruction_is_refused_rather_than_admitted_empty() {
        let (pool, installed) = handover_fixture(HANDOVER_CWD).await;

        let error = hand_over(&installed, "local", "s1", "  \n\t ")
            .await
            .expect_err("an empty instruction is refused");
        assert_eq!(error.code(), "SUPERVISOR_INSTRUCTION_REQUIRED");
        let snapshot = ferryx_hub::supervisor::request::snapshot(&pool)
            .await
            .unwrap();
        assert_eq!(snapshot["goals"].as_array().unwrap().len(), 0, "nothing was admitted");
    }

    /// Only a pass that left the lane running is a resume; a stop of any kind is not.
    #[test]
    fn a_goal_pass_that_stopped_the_lane_is_not_a_resume() {
        use ferryx_hub::goals::loop_driver::LoopOutcome;
        use ferryx_hub::goals::StopReason;
        let outcome = |stop_reason| LoopOutcome {
            lane_key: "lane".to_owned(),
            stop_reason,
            awaiting_approval: false,
            sent: false,
        };
        assert_eq!(retry_outcome_of(None), RetryOutcome::NothingToResume);
        assert_eq!(retry_outcome_of(Some(&outcome(None))), RetryOutcome::Resumed);
        for reason in [StopReason::SupervisorDegraded, StopReason::JudgeUnavailable] {
            assert_eq!(
                retry_outcome_of(Some(&outcome(Some(reason)))),
                RetryOutcome::Stopped(reason.to_string()),
                "{reason}"
            );
        }
    }

    /// A clock only the test moves.
    struct FakeClock {
        now_ms: std::sync::atomic::AtomicI64,
    }

    impl FakeClock {
        fn new(now_ms: i64) -> Self {
            Self { now_ms: std::sync::atomic::AtomicI64::new(now_ms) }
        }

        fn advance(&self, by_ms: i64) {
            self.now_ms.fetch_add(by_ms, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl Clock for FakeClock {
        fn now_ms(&self) -> i64 {
            self.now_ms.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// Records what recovery does to a session and serves its terminal tail; `outage` makes a
    /// proxy error appear after recovery has already seen the session.
    #[derive(Default)]
    struct ScriptedControl {
        stops: std::sync::Mutex<Vec<String>>,
        sends: std::sync::Mutex<Vec<(String, String)>>,
    }

    impl ScriptedControl {
        fn stops(&self) -> Vec<String> {
            self.stops.lock().unwrap().clone()
        }

        fn sends(&self) -> Vec<(String, String)> {
            self.sends.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SessionControl for ScriptedControl {
        async fn stop(&self, session: &SessionRef) -> ferryx_hub::error::Result<()> {
            self.stops.lock().unwrap().push(session.as_str().to_owned());
            Ok(())
        }
        async fn send(&self, session: &SessionRef, text: &str) -> ferryx_hub::error::Result<()> {
            self.sends.lock().unwrap().push((session.as_str().to_owned(), text.to_owned()));
            Ok(())
        }
        async fn answer(&self, _: &SessionRef, _: &str, _: Option<&str>, _: usize) -> ferryx_hub::error::Result<Option<String>> {
            Ok(None)
        }
        async fn read_tail(&self, _: &SessionRef, _: usize) -> ferryx_hub::error::Result<String> {
            Err(ferryx_hub::error::HubError::message("recovery never reads a screen tail"))
        }
    }

    /// A fleet that never changes.
    struct FixedFleet {
        sessions: Vec<FleetSession>,
    }

    #[async_trait]
    impl ferryx_hub::meta::mhc_supervisor::FleetSource for FixedFleet {
        async fn list(&self) -> ferryx_hub::error::Result<Vec<FleetSession>> {
            Ok(self.sessions.clone())
        }
    }

    /// A fleet whose sessions report typed agent events: each `report` is one new typed event
    /// carrying the agent's own fault report (`health`).
    struct TypedFleet {
        sessions: std::sync::Mutex<Vec<FleetSession>>,
    }

    impl TypedFleet {
        fn report(&self, health: Option<ferryx_hub::supervisor::panel_contract::HealthKind>) {
            for session in self.sessions.lock().unwrap().iter_mut() {
                session.event_sequence = session.event_sequence.map(|seq| seq + 1);
                session.health = health.clone();
            }
        }
    }

    #[async_trait]
    impl ferryx_hub::meta::mhc_supervisor::FleetSource for TypedFleet {
        async fn list(&self) -> ferryx_hub::error::Result<Vec<FleetSession>> {
            Ok(self.sessions.lock().unwrap().clone())
        }
    }

    /// A Claude Code session on another computer, working, with a typed agent-event stream
    /// (recovery acts only on typed sessions).
    fn outage_session() -> FleetSession {
        FleetSession {
            session_ref: SessionRef::new("mac-2", "s9"),
            host_id: "mac-2".into(),
            host_label: "Mac 2".into(),
            title: "relay".into(),
            cwd: "/nonexistent/recovery-test".into(),
            agent: "claude".into(),
            state: "working".into(),
            state_source: "provider".into(),
            screen_readable: true,
            event_sequence: Some(1),
            event_is_snapshot: true,
            state_since_ms: Some(START_MS),
            screen_changed_at_ms: Some(START_MS),
            pending_prompt: None,
            last_assistant_line: None,
            updated_at_ms: START_MS,
            stale: false,
            health: None,
            attention: None,
            reason: None,
            branch: None,
            episode_id: None,
            completed_at_ms: None,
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
        }
    }

    struct RecoveryFixture {
        autonomy: Arc<Autonomy>,
        scheduler: Arc<RecoveryScheduler>,
        control: Arc<ScriptedControl>,
        clock: Arc<FakeClock>,
    }

    /// The real scheduler over real autonomy stores (in-memory database), with a scripted
    /// session control, a fixed fleet and a fake clock. Recovery has seen the session once
    /// (its baseline pass) before the proxy outage starts: old scrollback is never news.
    async fn recovery_fixture() -> RecoveryFixture {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(pool, Arc::new(NoControl), Arc::new(Silent)).await.unwrap();
        let control = Arc::new(ScriptedControl::default());
        let clock = Arc::new(FakeClock::new(START_MS));
        let fleet = Arc::new(TypedFleet { sessions: std::sync::Mutex::new(vec![outage_session()]) });
        let scheduler = build_recovery(&autonomy, control.clone(), fleet.clone(), clock.clone());
        scheduler.tick().await;
        // The agent's own typed report of the proxy outage.
        fleet.report(Some(ferryx_hub::supervisor::panel_contract::HealthKind::UpstreamError {
            status: Some(502),
        }));
        RecoveryFixture { autonomy, scheduler, control, clock }
    }

    /// The real scheduler built by the daemon's wiring: a proxy outage on another computer's
    /// session is retried once after the first backoff, with one live log row for the incident.
    #[tokio::test]
    async fn the_built_scheduler_resumes_a_cross_host_session_after_the_first_backoff() {
        let fixture = recovery_fixture().await;

        fixture.scheduler.tick().await;
        assert!(fixture.control.sends().is_empty(), "nothing is retried before the first backoff");

        // The default `upstreamRetry` backoff starts at 60 s.
        fixture.clock.advance(61_000);
        fixture.scheduler.tick().await;

        assert_eq!(
            fixture.control.sends(),
            vec![("mac-2:s9".to_owned(), "continue".to_owned())]
        );
        assert!(fixture.control.stops().is_empty());
        let rows = fixture.autonomy.action_log().list_today(0).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0].live, "{rows:?}");
    }

    /// A goal loop's quota fault is taken over by recovery: the report is accepted and the
    /// deferral shows as one live row.
    #[tokio::test]
    async fn a_goal_quota_fault_is_taken_over_and_logged_as_a_live_recovery_row() {
        let fixture = recovery_fixture().await;
        let quota = GoalQuota { scheduler: Arc::clone(&fixture.scheduler) };

        assert!(quota.quota_fault("lane-1", "s5", "429 usage limit reached").await);

        let rows = fixture.autonomy.action_log().list_today(0).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].incident_key, "recovery:goalquota:lane-1");
        assert!(rows[0].live, "{rows:?}");
        assert!(fixture.control.sends().is_empty());
    }

    #[test]
    fn diff_remote_fleet_sessions_publishes_only_new_or_changed_paired_sessions() {
        use ferryx_hub::supervisor::panel_contract::{
            Attention, AttentionActivity, AttentionAxes, AttentionCompletion,
            AttentionDemand, AttentionOwnership, AttentionRead,
        };
        let make = |id: &str, state: &str, group_unread: bool| FleetSession {
            session_ref: SessionRef::new("https://relay.ferryx.dev/host/peer-1", id),
            host_id: "https://relay.ferryx.dev/host/peer-1".into(),
            host_label: "peer-1".into(),
            title: id.into(),
            cwd: "/work".into(),
            agent: "claude".into(),
            state: state.into(),
            state_source: "provider".into(),
            screen_readable: true,
            event_sequence: None,
            event_is_snapshot: false,
            state_since_ms: Some(1),
            screen_changed_at_ms: Some(1),
            pending_prompt: None,
            last_assistant_line: None,
            updated_at_ms: 1,
            stale: false,
            health: None,
            attention: Some(Attention::of(AttentionAxes {
                demand: AttentionDemand::None,
                activity: if state == "working" {
                    AttentionActivity::Working
                } else {
                    AttentionActivity::Stopped
                },
                completion: if group_unread {
                    AttentionCompletion::Reported
                } else {
                    AttentionCompletion::None
                },
                read: AttentionRead::Unread,
                ownership: AttentionOwnership::Owner,
            })),
            reason: None,
            branch: None,
            episode_id: None,
            completed_at_ms: None,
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
        };
        let mut seen = std::collections::HashMap::new();
        let s1 = make("s1", "working", false);
        let online = std::collections::HashSet::from([s1.host_id.clone()]);
        assert_eq!(diff_remote_fleet_sessions(&mut seen, std::slice::from_ref(&s1), &online).0.len(), 1);
        assert!(diff_remote_fleet_sessions(&mut seen, std::slice::from_ref(&s1), &online).0.is_empty());

        let s1_done = make("s1", "idle", true);
        let moved = diff_remote_fleet_sessions(&mut seen, std::slice::from_ref(&s1_done), &online).0;
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].state, "idle");
        let mut heartbeat = s1.clone();
        heartbeat.lease_expires_at_ms = Some(25_000);
        assert_eq!(diff_remote_fleet_sessions(&mut seen, &[heartbeat.clone()], &online).0.len(), 1);
        heartbeat.lease_expires_at_ms = Some(50_000);
        assert_eq!(diff_remote_fleet_sessions(&mut seen, &[heartbeat], &online).0.len(), 1);
        let failed = std::collections::HashSet::new();
        assert!(diff_remote_fleet_sessions(&mut seen, &[], &failed).1.is_empty());
        assert_eq!(seen.len(), 1, "a failed list retains its previous sessions");
        assert_eq!(diff_remote_fleet_sessions(&mut seen, &[], &online).1, vec![s1.session_ref]);
        assert!(seen.is_empty());
    }
}
