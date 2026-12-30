//! Production wiring of the supervisor's autonomy adapters in the daemon (plan todos 5-8):
//! the real `SessionControl` / `FleetSource` behind the engine's session tools, the panel's
//! sources (action log, rules, escalations), the owner channel publishers, the answer history's
//! callers, and the pause flag. Everything here runs only for the owner's own processes: the
//! agent-control owner socket, the owner-authorized HTTP routes and the daemon's observer.
use std::sync::Arc;

use async_trait::async_trait;
use ferryx_hub::supervisor::adapters::SupervisorAgentControl;
use ferryx_hub::supervisor::autonomy::{Autonomy, PanelPublisher};
use ferryx_hub::supervisor::health::SessionHealthClassifier;
use ferryx_hub::supervisor::panel_contract::{
    ActionEntry, Escalation, FleetSession, SessionControl, SessionRef, StandingRule,
};
use ferryx_hub::supervisor::recovery::{
    CardError, Clock, PauseGate, RecoveryDeps, RecoveryEscalations, RecoveryScheduler, SystemClock,
    CARD_PREFIX,
};
use ferryx_hub::supervisor::session_control::AgentSessionControl;
use ferryx_hub::supervisor::Admission;
use tokio::sync::broadcast::{self, error::RecvError};

use super::HubLaunch;
use crate::paired_host::fleet_watcher::FleetChange;
use crate::remote::state::RemoteGatewayState;
use ferryx_agent_control_proto::AgentControlOp;

/// The autonomy service of one opened hub and everything built over its stores: the recovery
/// scheduler and the engine's session tools. Held in the swappable
/// [`super::PANEL_AUTONOMY`] slot, so a promotion that reopens the hub replaces it with one over
/// the new hub's pool, and closing the old pool takes it down first.
#[derive(Clone)]
pub struct Installed {
    hub: Arc<ferryx_hub::Hub>,
    autonomy: Arc<Autonomy>,
    recovery: Arc<RecoveryScheduler>,
    session_tools: Arc<ferryx_hub::supervisor::session_tools::SessionTools>,
}

fn current() -> Option<Installed> {
    let installed = super::slot_get(&super::PANEL_AUTONOMY);
    if !super::admitted_is_hosted() {
        return None;
    }
    installed
}

/// Takes the autonomy service down, before its hub's pool is closed.
pub fn uninstall() {
    super::slot_set(&super::PANEL_AUTONOMY, None);
}

/// The session tools to hand the engine's work handler (`ChatWorkTools::with_sessions`).
pub fn session_tools() -> Option<Arc<ferryx_hub::supervisor::session_tools::SessionTools>> {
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
) -> Option<Result<Admission, ferryx_hub::supervisor::admission::AdmissionError>> {
    hand_to_supervisor_local(
        &super::SupervisorCaller::Desktop,
        host_id,
        session_id,
        instruction,
    )
    .await
}

/// [`hand_to_supervisor`] on this daemon's own hub only (never forwards), admitted from
/// `caller`'s surface. `host_id` is taken as it is: `local` is this machine.
pub async fn hand_to_supervisor_local(
    caller: &super::SupervisorCaller,
    host_id: &str,
    session_id: &str,
    instruction: &str,
) -> Option<Result<Admission, ferryx_hub::supervisor::admission::AdmissionError>> {
    let installed = current()?;
    let handed = hand_over(
        &installed,
        caller.adapter(),
        (host_id, session_id),
        instruction,
    )
    .await;
    if handed.is_ok() {
        super::mark_committed();
    }
    Some(handed)
}

/// The contract of a handed-over goal: one requirement, the owner's instruction, built the way
/// the app chat builds the requirements of a `submit`. Its check is the one the owner states
/// inline (`<text> | check: <spec>`), or else an explicit owner confirmation; never a prose
/// verifier nothing runs. Admission refuses a contract with no requirement
/// (`GoalError::EmptyContract`), so a handover with nothing to grade is refused here instead of
/// being admitted empty.
pub fn handover_requirements(
    instruction: &str,
) -> Result<
    Vec<ferryx_hub::goals::contract::RequirementSpec>,
    ferryx_hub::supervisor::admission::AdmissionError,
> {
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
    source_adapter: ferryx_hub::supervisor::ChannelProvider,
    (host_id, session_id): (&str, &str),
    instruction: &str,
) -> Result<Admission, ferryx_hub::supervisor::admission::AdmissionError> {
    use ferryx_hub::supervisor::admission::{installation_owner, AdmissionError, OperationClass};
    use ferryx_hub::supervisor::{
        app_work::resolve_project, handover, identity_of, AdmitRequest, BoundSession,
        ExecutionKind, ExecutionTarget,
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
    let fleet = installed
        .session_tools
        .fleet()
        .await
        .map_err(|error| AdmissionError::Refused {
            code: "SUPERVISOR_FLEET_UNAVAILABLE",
            message: format!("the fleet was not listed: {error}"),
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
        &ferryx_hub::supervisor::app_work::TurnContext {
            mentions: std::slice::from_ref(&session_ref),
            sessions: Some(installed.session_tools.as_ref()),
            ..Default::default()
        },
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
        source_adapter,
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
    handover::handover(
        pool,
        &super::generation_runtime(),
        request,
        bound,
        is_shell,
        hub_dispatched,
    )
    .await
    .map_err(AdmissionError::Store)
}

/// The autonomy service opened over `hub`, if that is the one installed.
pub fn installed_for(hub: &Arc<ferryx_hub::Hub>) -> Option<Arc<Autonomy>> {
    current()
        .filter(|installed| Arc::ptr_eq(&installed.hub, hub))
        .map(|installed| installed.autonomy)
}

/// The installed recovery scheduler, if the hub is open in this daemon.
pub fn recovery() -> Option<Arc<RecoveryScheduler>> {
    current().map(|installed| installed.recovery)
}

/// The stores the panel reads: the installed autonomy service's, or none.
pub fn panel_sources() -> ferryx_hub::fleet::PanelSources {
    current().map_or_else(Default::default, |installed| {
        ferryx_hub::fleet::PanelSources {
            log: Some(installed.autonomy.action_log()),
            rules: Some(installed.autonomy.rule_store()),
            escalations: Some(installed.autonomy.escalation_source()),
            // The panel snapshot adds the goal list from the hub that serves supervisor state.
            work: None,
        }
    })
}

/// The standing rules `supervisor_converse` writes rule changes to.
pub fn rule_store() -> Option<Arc<dyn ferryx_hub::supervisor::panel_contract::RuleStore>> {
    current().map(|installed| installed.autonomy.rule_store())
}

/// Builds the recovery scheduler over the autonomy service's own stores, pause gate and
/// escalation registry. `control`, `fleet` and `clock` are the seams: production passes the
/// supervisor-marked session control, the full fleet and the system clock.
pub fn build_recovery(
    autonomy: &Arc<Autonomy>,
    control: Arc<dyn SessionControl>,
    fleet: Arc<dyn ferryx_hub::supervisor::session_tools::FleetSource>,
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
pub async fn answer_recovery_card(
    prompt_id: &str,
    option_index: Option<u32>,
) -> Option<Result<(), CardError>> {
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

/// Publishes through the daemon's owner event channel (`panel.decision|action|rules`). With
/// `sessions` set, a decision or action for a pane of this computer also publishes that pane's
/// freshly overlaid `panel.session`, since handling and decisions move its attention group.
#[derive(Default)]
pub struct OwnerChannel {
    pub sessions: Option<SessionRefresh>,
}

/// Where [`OwnerChannel`] reads a pane from, and the stores its attention is overlaid with.
pub struct SessionRefresh {
    pub state: std::sync::Weak<RemoteGatewayState>,
    pub sources: Arc<dyn Fn() -> ferryx_hub::fleet::PanelSources + Send + Sync>,
}

impl OwnerChannel {
    fn hidden_local(&self, session_ref: &SessionRef) -> bool {
        if !is_local_host(session_ref.host_id()) {
            return false;
        }
        let Some(state) = self
            .sessions
            .as_ref()
            .and_then(|sessions| sessions.state.upgrade())
        else {
            return false;
        };
        !super::shown_to_people_in(&state, session_ref.backend_session_id())
    }

    fn refresh(&self, session_ref: &SessionRef) {
        if let Some(sessions) = &self.sessions {
            super::refresh_panel_session(sessions.state.clone(), session_ref, (sessions.sources)());
        }
    }
}

impl PanelPublisher for OwnerChannel {
    fn decision(&self, session_ref: &SessionRef, decision: Option<&Escalation>) {
        if self.hidden_local(session_ref) {
            return;
        }
        super::publish_panel_decision(session_ref, decision);
        self.refresh(session_ref);
    }

    fn action(&self, action: &ActionEntry) {
        if action
            .session_ref
            .as_ref()
            .is_some_and(|session_ref| self.hidden_local(session_ref))
        {
            return;
        }
        super::publish_panel_action(action);
        if let Some(session_ref) = &action.session_ref {
            self.refresh(session_ref);
        }
    }

    fn rules(&self, rules: &[StandingRule]) {
        super::publish_panel_rules(rules);
    }
}

/// Whether `host_id` names this computer in a session ref.
pub fn is_local_host(host_id: &str) -> bool {
    local_host_ids().iter().any(|local| local == host_id)
}

/// Host ids that mean this computer in a session ref.
fn local_host_ids() -> Vec<String> {
    vec![
        ferryx_hub::agent_control::LOCAL_HOST_ID.to_owned(),
        crate::remote::reference_chat::files::reference_host_id(),
    ]
}

/// This computer's sessions and every paired computer's. The local list is read in-process; the
/// paired hosts' rows come from the daemon's fleet watcher, stale ones included, whether or not
/// a hub runs or the autonomy service is installed. Non-owner redaction is unchanged: callers of
/// this are owner-authorized (the panel and fleet routes, the owner socket); a non-owner never
/// reaches it.
pub async fn fleet_sessions(state: &Arc<RemoteGatewayState>) -> Vec<FleetSession> {
    let sessions = raw_fleet_sessions(state).await;
    // The hub's handling entries and decisions decide who acts next on every session.
    let sources = panel_sources();
    let since_ms = super::unix_ms() - super::PANEL_LOG_WINDOW_MS;
    let mut overlaid = ferryx_hub::fleet::overlay_attention_all(sessions, &sources, since_ms).await;
    // Opt-in rolling summaries (T24): only written summary rows, only with the switch on. The
    // switch is read fresh from the hub env file, so off the runtime.
    if let Some(installed) = current() {
        let enabled = ferryx_hub::running_bot::spawn_blocking(ferryx_foundation::task::boxed_job(
            ferryx_hub::sessions::summary::enabled_now,
        ))
        .await
        .unwrap_or(false);
        ferryx_hub::fleet::apply_summaries(&installed.hub.pool, &mut overlaid, enabled).await;
    }
    overlaid
}

/// The fleet join under [`fleet_sessions`], with no overlay and no paired host asked: this
/// computer's sessions, read in-process, plus the rows the daemon's paired-host fleet watcher
/// already holds. The watcher follows only paired hosts with a machine grant, so a session on a
/// host paired without one is never listed, and with no watcher (no paired host, or the daemon
/// has not started it) only this computer's sessions are.
pub async fn raw_fleet_sessions(state: &Arc<RemoteGatewayState>) -> Vec<FleetSession> {
    let mut sessions = super::local_fleet_sessions(state).await;
    if let Some(watcher) = state.paired_fleet() {
        sessions.extend(watcher.snapshot());
    }
    sessions
}

/// The engine's `FleetSource`: this computer plus the paired hosts.
pub struct FullFleet {
    pub state: Arc<RemoteGatewayState>,
}

#[async_trait]
impl ferryx_hub::supervisor::session_tools::FleetSource for FullFleet {
    async fn list(&self) -> ferryx_hub::error::Result<Vec<FleetSession>> {
        Ok(fleet_sessions(&self.state).await)
    }
}

/// The fleet automatic recovery acts on: every session but the supervisor's own panes, which only
/// the owner restarts or answers.
pub struct RecoveryFleet {
    pub fleet: FullFleet,
    pub pool: ferryx_hub::goals::SqlitePool,
}

#[async_trait]
impl ferryx_hub::supervisor::session_tools::FleetSource for RecoveryFleet {
    async fn list(&self) -> ferryx_hub::error::Result<Vec<FleetSession>> {
        let own = ferryx_hub::supervisor::pane_session::supervisor_panes(&self.pool).await?;
        let mut sessions = self.fleet.list().await?;
        sessions.retain(|session| !own.contains(session.session_ref.as_str()));
        Ok(sessions)
    }
}

/// The paired hosts the daemon's fleet watcher follows, with their rows, as the hub's
/// `/api/agent/sessions` board reads them.
pub struct PairedFleet {
    pub state: Arc<RemoteGatewayState>,
}

impl ferryx_hub::sessions::live::PairedHosts for PairedFleet {
    fn hosts(&self) -> Vec<ferryx_hub::sessions::live::PairedHost> {
        self.state
            .paired_fleet()
            .map(|watcher| watcher.hosts())
            .unwrap_or_default()
    }
}

/// Opens the stores over `launch.hub`, sets the pause flag and builds the recovery scheduler and
/// the engine's session tools. Called when a hub opens (start, and a promotion that reopened it);
/// a second call for the same hub keeps the first, one for another hub replaces it.
pub async fn install(launch: &HubLaunch) {
    if current().is_some_and(|installed| Arc::ptr_eq(&installed.hub, &launch.hub)) {
        return;
    }
    uninstall();
    let state = Arc::clone(launch.server.remote_state());
    let pool = launch.hub.pool.clone();
    let bridge: Arc<dyn ferryx_hub::agent_control::AgentControl> = launch.bridge.clone();
    // One owner-guarded, host-routed, supervisor-marked agent control under every session tool
    // and every autonomous answer (T6's `AgentSessionControl` runs on top of it).
    let control: Arc<dyn ferryx_hub::agent_control::AgentControl> = Arc::new(
        SupervisorAgentControl::new(bridge, local_host_ids(), pool.clone()),
    );
    let session_control: Arc<dyn SessionControl> =
        Arc::new(AgentSessionControl::new(control.clone()));
    let channel = OwnerChannel {
        sessions: Some(SessionRefresh {
            state: Arc::downgrade(&state),
            sources: Arc::new(panel_sources),
        }),
    };
    // The core judges a prompt the rules, the contract and the owner's past answers could not
    // settle (todo 7). Without an installed core the gate escalates.
    let judge = ferryx_hub::supervisor::core_agent::installed()
        .map(|core| core as Arc<dyn ferryx_hub::supervisor::prompt_judge::PromptJudge>);
    let autonomy = match Autonomy::open_with(
        pool.clone(),
        session_control.clone(),
        Arc::new(channel),
        judge,
    )
    .await
    {
        Ok(autonomy) => autonomy,
        Err(error) => {
            tracing::warn!(%error, "supervisor autonomy was not opened; the panel stays empty");
            return;
        }
    };
    super::set_panel_paused(ferryx_hub::control::is_paused(&pool).await.unwrap_or(false));
    let scheduler = build_recovery(
        &autonomy,
        session_control,
        Arc::new(RecoveryFleet {
            fleet: FullFleet {
                state: Arc::clone(&state),
            },
            pool: pool.clone(),
        }),
        Arc::new(SystemClock),
    );
    let tools = Arc::new(
        ferryx_hub::supervisor::session_tools::SessionTools::new(
            Arc::new(AgentSessionControl::new(control)),
            Arc::new(FullFleet { state }),
        )
        .with_gate(autonomy.gate()),
    );
    super::slot_set(
        &super::PANEL_AUTONOMY,
        Some(Installed {
            hub: Arc::clone(&launch.hub),
            autonomy,
            recovery: scheduler,
            session_tools: tools,
        }),
    );
}

/// The supervisor's one intake of session changes. Every session of this computer and of every
/// paired computer reaches [`Autonomy`] here, whichever feed announced it, so a prompt is judged
/// by the same rules wherever its pane runs. The whole fleet is read at the start and again
/// whenever a feed dropped changes, so a prompt that opened while nobody listened is still
/// answered. Runs until its generation ends.
pub async fn supervise_sessions(state: Arc<RemoteGatewayState>, autonomy: Arc<Autonomy>) {
    let mut local = state.agent_events.subscribe();
    let watcher = state.paired_fleet();
    let mut paired = watcher.as_ref().map(|watcher| watcher.subscribe());
    let intake = Intake {
        autonomy,
        waiting: Arc::default(),
    };
    supervise_fleet(&state, &intake).await;
    loop {
        tokio::select! {
            observation = local.recv() => match observation {
                Ok(observation) => supervise_local(&state, &intake, &observation),
                Err(RecvError::Lagged(_)) => supervise_fleet(&state, &intake).await,
                Err(RecvError::Closed) => return,
            },
            change = next_change(&mut paired) => match change {
                Ok(FleetChange::Upserted(session)) => supervise(&intake, session),
                Ok(FleetChange::Removed(session_ref)) => intake.settled(&session_ref),
                Err(RecvError::Lagged(_)) => supervise_fleet(&state, &intake).await,
                Err(RecvError::Closed) => paired = None,
            },
        }
    }
}

/// The next paired change; never resolves without a paired-host watcher.
async fn next_change(
    paired: &mut Option<broadcast::Receiver<FleetChange>>,
) -> Result<FleetChange, RecvError> {
    match paired {
        Some(changes) => changes.recv().await,
        None => std::future::pending().await,
    }
}

/// The sessions that wait on a prompt, each with the turn of its newest change. Sessions are judged
/// in their own tasks, so a slow reading of a prompt could otherwise land after the change that says
/// the prompt is gone.
#[derive(Clone)]
struct Intake {
    autonomy: Arc<Autonomy>,
    waiting: Arc<std::sync::Mutex<Waiting>>,
}

#[derive(Default)]
struct Waiting {
    /// Counts every change taken in, so a session that waits again never reuses a turn.
    turn: u64,
    sessions: std::collections::HashMap<SessionRef, u64>,
}

impl Intake {
    fn waiting(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The session waits; answers the turn its reading is judged under.
    fn take(&self, session_ref: &SessionRef) -> u64 {
        let mut waiting = self.waiting();
        waiting.turn += 1;
        let turn = waiting.turn;
        waiting.sessions.insert(session_ref.clone(), turn);
        turn
    }

    fn newest_of(&self, session_ref: &SessionRef) -> Option<u64> {
        self.waiting().sessions.get(session_ref).copied()
    }

    /// The session waits on nothing any more.
    fn settled(&self, session_ref: &SessionRef) {
        self.waiting().sessions.remove(session_ref);
        self.autonomy.clear(session_ref);
    }

    /// Judges the reading taken as `turn`, unless a newer change already replaced it.
    async fn judge(&self, turn: u64, session: &FleetSession) {
        if self.newest_of(&session.session_ref) != Some(turn) {
            return;
        }
        self.autonomy.observe(session).await;
        if self.newest_of(&session.session_ref).is_none() {
            self.autonomy.clear(&session.session_ref);
        }
    }
}

async fn supervise_fleet(state: &Arc<RemoteGatewayState>, intake: &Intake) {
    let mut sessions = super::local_fleet_sessions_all(state).await;
    if let Some(watcher) = state.paired_fleet() {
        sessions.extend(watcher.snapshot());
    }
    for session in sessions {
        supervise(intake, session);
    }
}

/// Judges one session in its own task: a model may be asked, and the intake never waits on it.
fn supervise(intake: &Intake, session: FleetSession) {
    if session.pending_prompt.is_none() {
        intake.settled(&session.session_ref);
        return;
    }
    let turn = intake.take(&session.session_ref);
    let intake = intake.clone();
    ferryx_hub::running_bot::spawn(async move { intake.judge(turn, &session).await });
}

/// A reading of this computer's pane carries no prompt body, so a waiting pane is read first.
fn supervise_local(
    state: &Arc<RemoteGatewayState>,
    intake: &Intake,
    observation: &crate::agent_control::events::AgentObservation,
) {
    let host = crate::remote::reference_chat::files::reference_host_id();
    let session_ref = SessionRef::new(&host, &observation.session_id);
    let waiting = observation.prompt_id.is_some()
        || observation.state == crate::agent_control::AgentControlState::Blocked;
    if !waiting {
        intake.settled(&session_ref);
        return;
    }
    let turn = intake.take(&session_ref);
    let (state, session_id) = (Arc::clone(state), observation.session_id.clone());
    let intake = intake.clone();
    ferryx_hub::running_bot::spawn(async move {
        match super::local_fleet_session_all(&state, &session_id).await {
            Some(session) => intake.judge(turn, &session).await,
            // The pane is gone; a newer change of it is judged on its own.
            None if intake.newest_of(&session_ref) == Some(turn) => intake.settled(&session_ref),
            None => {}
        }
    });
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
        self.autonomy
            .record_owner_answer(self.answer, self.option_index)
            .await;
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

pub fn owner_answer_with(
    autonomy: &Arc<Autonomy>,
    host_id: Option<&str>,
    op: &AgentControlOp,
) -> Option<PendingOwnerAnswer> {
    let AgentControlOp::Answer {
        session_id,
        prompt_id,
        answer,
        request_id,
        ..
    } = op
    else {
        return None;
    };
    if ferryx_hub::supervisor::adapters::is_supervisor_request(request_id.as_deref()) {
        return None;
    }
    let option_index = usize::try_from(answer.option_index?).ok()?;
    let claimed =
        autonomy.peek_owner_answer(|host| host_is(host_id, host), session_id, prompt_id)?;
    Some(PendingOwnerAnswer {
        autonomy: Arc::clone(autonomy),
        answer: claimed,
        option_index,
    })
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
    Some(PendingOwnerAnswer {
        autonomy,
        answer: claimed,
        option_index,
    })
}

/// The option a keystroke picks on a tracked prompt: one ASCII digit `1..=option_count`. Enter
/// and CR are never an answer: a pending prompt has no highlighted option, so recording one
/// would teach the wrong precedent.
pub fn typed_option_index(bytes: &[u8], option_count: usize) -> Option<usize> {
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

pub fn typed_answer_with(
    autonomy: &Arc<Autonomy>,
    session_id: &str,
    bytes: &[u8],
) -> Option<PendingOwnerAnswer> {
    let (answer, option_index) = autonomy.peek_owner_answer_where(
        |host| host_is(None, host),
        session_id,
        |prompt| typed_option_index(bytes, prompt.options.len()),
    )?;
    Some(PendingOwnerAnswer {
        autonomy: Arc::clone(autonomy),
        answer,
        option_index,
    })
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code, unused_imports)]
pub mod tests {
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
        async fn answer(
            &self,
            _: &SessionRef,
            _: &str,
            _: Option<&str>,
            _: usize,
        ) -> ferryx_hub::error::Result<Option<String>> {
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

    fn answer_op(id: &str, request_id: Option<&str>) -> AgentControlOp {
        AgentControlOp::Answer {
            session_id: "s1".into(),
            prompt_id: id.into(),
            screen_revision: format!("rev-{id}"),
            answer: ReferencePromptAnswer {
                option_index: Some(1),
                ..Default::default()
            },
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
    #[cfg(test)]
    #[tokio::test]
    async fn real_mutations_reach_the_owner_channel_and_owner_answers_are_learned() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(
            pool.clone(),
            Arc::new(NoControl),
            Arc::new(OwnerChannel::default()),
        )
        .await
        .unwrap();
        let mut frames = super::super::subscribe_panel_events();

        autonomy.observe(&blocked("p1")).await;
        let opened = next_of(&mut frames, super::super::PANEL_DECISION_EVENT).await;
        assert_eq!(opened["sessionRef"], "local:s1");
        assert_eq!(
            opened["decision"]["prompt"]["question"],
            "Which package manager should I use?"
        );
        let pending = autonomy.escalation_source().pending().await.unwrap();
        assert_eq!(pending.len(), 1);

        // A supervisor-marked answer is not the owner's.
        let supervisor = answer_op("p1", Some("sup-tool-abc"));
        assert!(owner_answer_with(&autonomy, None, &supervisor).is_none());
        // The owner's, through the same op, is claimed and recorded once it went through.
        let owner = answer_op("p1", Some("phone-1"));
        let claimed =
            owner_answer_with(&autonomy, None, &owner).expect("a tracked, unsettled prompt");
        claimed.recorded().await;
        // The log line is published before the card resolves.
        let action = next_of(&mut frames, super::super::PANEL_ACTION_EVENT).await;
        assert_eq!(action["action"]["summary"], "You chose pnpm");
        let resolved = next_of(&mut frames, super::super::PANEL_DECISION_EVENT).await;
        assert!(resolved["decision"].is_null(), "{resolved}");
        assert!(autonomy
            .escalation_source()
            .pending()
            .await
            .unwrap()
            .is_empty());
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
    #[cfg(test)]
    #[tokio::test]
    async fn a_forwarded_owner_answer_claims_only_the_paired_hosts_prompt() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(pool, Arc::new(NoControl), Arc::new(Silent))
            .await
            .unwrap();
        let mut remote = blocked("p1");
        remote.session_ref = SessionRef::new("omarchy", "s1");
        remote.host_id = "omarchy".into();
        autonomy.observe(&remote).await;
        let owner = answer_op("p1", Some("phone-1"));

        assert!(
            owner_answer_with(&autonomy, None, &owner).is_none(),
            "a local answer is not omarchy's"
        );
        assert!(owner_answer_with(&autonomy, Some("other"), &owner).is_none());
        let claimed = owner_answer_with(&autonomy, Some("omarchy"), &owner)
            .expect("omarchy's tracked prompt");
        claimed.recorded().await;
        assert!(
            owner_answer_with(&autonomy, Some("omarchy"), &owner).is_none(),
            "learned once"
        );
        let supervisor = answer_op("p1", Some("sup-tool-abc"));
        assert!(owner_answer_with(&autonomy, Some("omarchy"), &supervisor).is_none());
    }

    /// A digit on a tracked prompt is the option it names, one-based; Enter, multi-byte input,
    /// digits past the last option and a digit typed as part of a longer write are not answers.
    #[cfg(test)]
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
    #[cfg(test)]
    #[tokio::test]
    async fn a_digit_with_no_tracked_prompt_records_nothing() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(pool, Arc::new(NoControl), Arc::new(Silent))
            .await
            .unwrap();

        assert!(typed_answer_with(&autonomy, "s1", b"1").is_none());
        // A tracked prompt on another session is not this session's.
        autonomy.observe(&blocked("p1")).await;
        assert!(typed_answer_with(&autonomy, "s2", b"1").is_none());
        // Nor is a keystroke that names no option.
        assert!(typed_answer_with(&autonomy, "s1", b"\r").is_none());
        assert!(typed_answer_with(&autonomy, "s1", b"9").is_none());
        let labels = autonomy
            .answer_history()
            .recent_labels(
                &blocked("p1").pending_prompt.unwrap(),
                "/nonexistent/panel-autonomy-test",
                "claude",
            )
            .await
            .unwrap();
        assert!(labels.is_empty());
    }

    /// The owner types "2" into a pane blocked on a three-option prompt: through the same
    /// accessor the daemon's Write handler calls, the answer joins the history once, the log
    /// says what they chose, and the card resolves. The same digit again records nothing.
    #[cfg(test)]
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
                    Arc::new(FixedFleet {
                        sessions: Vec::new(),
                    }),
                    Arc::new(FakeClock::new(START_MS)),
                ),
                session_tools: Arc::new(ferryx_hub::supervisor::session_tools::SessionTools::new(
                    Arc::new(NoControl),
                    Arc::new(FixedFleet {
                        sessions: Vec::new(),
                    }),
                )),
                autonomy: Arc::clone(&autonomy),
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
            .recent_labels(
                prompt.pending_prompt.as_ref().unwrap(),
                "/nonexistent/panel-autonomy-test",
                "claude",
            )
            .await
            .unwrap();
        assert_eq!(labels, vec!["pnpm".to_owned()]);
        let log = autonomy.action_log().list_today(0).await.unwrap();
        assert_eq!(log.len(), 1, "{log:?}");
        assert_eq!(log[0].summary, "You chose pnpm");
        assert!(autonomy
            .escalation_source()
            .pending()
            .await
            .unwrap()
            .is_empty());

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

    #[cfg(test)]
    #[tokio::test]
    async fn the_panel_snapshot_reads_the_installed_real_sources() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(pool, Arc::new(NoControl), Arc::new(Silent))
            .await
            .unwrap();
        autonomy.observe(&blocked("p2")).await;
        let sources = ferryx_hub::fleet::PanelSources {
            log: Some(autonomy.action_log()),
            rules: Some(autonomy.rule_store()),
            escalations: Some(autonomy.escalation_source()),
            work: None,
        };
        let snapshot =
            ferryx_hub::fleet::assemble_panel(&sources, vec![blocked("p2")], false, true, 0).await;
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
    pub async fn take_recovery_card() -> String {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let autonomy = Autonomy::open(pool.clone(), Arc::new(NoControl), Arc::new(Silent))
            .await
            .unwrap();
        let stalled = |n: u32| {
            let mut s = outage_session();
            s.session_ref = SessionRef::new("mac-2", &format!("card{n}"));
            s.state_since_ms = Some(START_MS - 600_000);
            s.screen_changed_at_ms = Some(START_MS - 600_000);
            s.agent_reported_at_ms = Some(START_MS - 600_000);
            s.output_at_ms = Some(START_MS - 600_000);
            s.screen_working = Some(true);
            s
        };
        let clock = Arc::new(FakeClock::new(START_MS));
        let scheduler = build_recovery(
            &autonomy,
            Arc::new(ScriptedControl::default()),
            Arc::new(FixedFleet {
                sessions: (1..=4).map(stalled).collect(),
            }),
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
        let session_tools = Arc::new(ferryx_hub::supervisor::session_tools::SessionTools::new(
            Arc::new(NoControl),
            Arc::new(FixedFleet {
                sessions: Vec::new(),
            }),
        ));
        super::super::slot_set(
            &super::super::PANEL_AUTONOMY,
            Some(Installed {
                hub,
                autonomy,
                recovery: scheduler,
                session_tools,
            }),
        );
        cards[0].prompt.prompt_id.clone()
    }

    /// A request admitted for `work` reads the panel stores while `work` is hosted and none of
    /// them once `ops` is; work outside a request keeps reading the installed service.
    #[cfg(test)]
    #[tokio::test]
    async fn a_request_that_lost_its_bot_reads_none_of_the_next_bots_panel() {
        use crate::hub_runtime as hub;
        let _guard = hub::HOSTED_TEST_LOCK.lock().await;
        let bot = |id| ferryx_hub::supervisor_home::SupervisorId::parse(id).unwrap();
        let prev = hub::set_hosted_state_for_test(Some(hub::HostedBot::Bot(bot("work"))));
        let _card = take_recovery_card().await;

        let (seen, refusal) = hub::with_admitted(Some(bot("work")), async {
            let before = panel_sources().log.is_some();
            hub::set_hosted_state_for_test(Some(hub::HostedBot::Bot(bot("ops"))));
            let after = panel_sources();
            (
                before,
                after.log.is_none() && after.rules.is_none() && after.escalations.is_none(),
            )
        })
        .await;

        assert_eq!(seen, (true, true));
        assert_eq!(
            refusal.map(|failure| failure.code).as_deref(),
            Some(hub::SUPERVISOR_NOT_HOSTED)
        );
        assert!(panel_sources().log.is_some(), "no admission is bound here");
        super::super::slot_set(&super::super::PANEL_AUTONOMY, None);
        hub::set_hosted_state_for_test(prev);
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
            session_tools: Arc::new(ferryx_hub::supervisor::session_tools::SessionTools::new(
                Arc::new(NoControl),
                Arc::new(FixedFleet {
                    sessions: vec![agent_pane(cwd)],
                }),
            )),
            autonomy,
        };
        (pool, installed)
    }

    /// Handing over a running pane admits a goal graded against the owner's own instruction:
    /// one requirement, in the app chat's `r1` shape. Admission refuses a contract with no
    /// requirement, which is what the empty `Vec` used to send it.
    #[cfg(test)]
    #[tokio::test]
    async fn a_handed_over_pane_carries_the_owner_instruction_as_its_one_requirement() {
        let (pool, installed) = handover_fixture(HANDOVER_CWD).await;
        let instruction = "  finish the fetch cache and run the verifier  ";

        let admission = hand_over(
            &installed,
            ferryx_hub::supervisor::ChannelProvider::DESKTOP,
            ("local", "s1"),
            instruction,
        )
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
    #[cfg(test)]
    #[tokio::test]
    async fn a_handover_with_no_instruction_is_refused_rather_than_admitted_empty() {
        let (pool, installed) = handover_fixture(HANDOVER_CWD).await;

        let error = hand_over(
            &installed,
            ferryx_hub::supervisor::ChannelProvider::DESKTOP,
            ("local", "s1"),
            "  \n\t ",
        )
        .await
        .expect_err("an empty instruction is refused");
        assert_eq!(error.code(), "SUPERVISOR_INSTRUCTION_REQUIRED");
        let snapshot = ferryx_hub::supervisor::request::snapshot(&pool)
            .await
            .unwrap();
        assert_eq!(
            snapshot["goals"].as_array().unwrap().len(),
            0,
            "nothing was admitted"
        );
    }

    /// A clock only the test moves.
    struct FakeClock {
        now_ms: std::sync::atomic::AtomicI64,
    }

    impl FakeClock {
        fn new(now_ms: i64) -> Self {
            Self {
                now_ms: std::sync::atomic::AtomicI64::new(now_ms),
            }
        }

        fn advance(&self, by_ms: i64) {
            self.now_ms
                .fetch_add(by_ms, std::sync::atomic::Ordering::SeqCst);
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
            self.sends
                .lock()
                .unwrap()
                .push((session.as_str().to_owned(), text.to_owned()));
            Ok(())
        }
        async fn answer(
            &self,
            _: &SessionRef,
            _: &str,
            _: Option<&str>,
            _: usize,
        ) -> ferryx_hub::error::Result<Option<String>> {
            Ok(None)
        }
        async fn read_tail(&self, _: &SessionRef, _: usize) -> ferryx_hub::error::Result<String> {
            Err(ferryx_hub::error::HubError::message(
                "recovery never reads a screen tail",
            ))
        }
    }

    /// A fleet that never changes.
    struct FixedFleet {
        sessions: Vec<FleetSession>,
    }

    #[async_trait]
    impl ferryx_hub::supervisor::session_tools::FleetSource for FixedFleet {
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
    impl ferryx_hub::supervisor::session_tools::FleetSource for TypedFleet {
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
            fault_id: None,
            fault_at_ms: None,
            conversation_id: None,
            agent_reported_at_ms: None,
            agent_released: None,
            agent_present: None,
            output_at_ms: None,
            screen_working: None,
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
        let autonomy = Autonomy::open(pool, Arc::new(NoControl), Arc::new(Silent))
            .await
            .unwrap();
        let control = Arc::new(ScriptedControl::default());
        let clock = Arc::new(FakeClock::new(START_MS));
        let fleet = Arc::new(TypedFleet {
            sessions: std::sync::Mutex::new(vec![outage_session()]),
        });
        let scheduler = build_recovery(&autonomy, control.clone(), fleet.clone(), clock.clone());
        scheduler.tick().await;
        // The agent's own typed report of the proxy outage.
        fleet.report(Some(
            ferryx_hub::supervisor::panel_contract::HealthKind::UpstreamError { status: Some(502) },
        ));
        RecoveryFixture {
            autonomy,
            scheduler,
            control,
            clock,
        }
    }

    /// The real scheduler built by the daemon's wiring: a proxy outage on another computer's
    /// session is retried once after the first backoff, with one live log row for the incident.
    #[cfg(test)]
    #[tokio::test]
    async fn the_built_scheduler_resumes_a_cross_host_session_after_the_first_backoff() {
        let fixture = recovery_fixture().await;

        fixture.scheduler.tick().await;
        assert!(
            fixture.control.sends().is_empty(),
            "nothing is retried before the first backoff"
        );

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

    /// The one pane of this computer the test gateway lists. It cannot be read, and the fleet
    /// still reports it, as it reports a pane that vanished between the list and its read.
    const LOCAL_PANE: &str = "panel-fleet-local-pane";

    struct OnePane;

    impl crate::remote::backend::RemoteSessionBackend for OnePane {
        fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
            Box::pin(async { vec![LOCAL_PANE.to_owned()] })
        }
        fn describe_session<'a>(
            &'a self,
            _: &'a str,
        ) -> futures_util::future::BoxFuture<
            'a,
            Result<crate::remote::backend::RemoteSessionDetails, String>,
        > {
            Box::pin(async { Err("this pane cannot be read".to_owned()) })
        }
        fn attach_with_sequence<'a>(
            &'a self,
            _: &'a str,
            _: Option<u64>,
        ) -> futures_util::future::BoxFuture<'a, Result<crate::terminal::SessionAttachment, String>>
        {
            Box::pin(async { Err("this pane cannot be read".to_owned()) })
        }
        fn write_input<'a>(
            &'a self,
            _: &'a str,
            _: &'a [u8],
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Err("this pane takes no input".to_owned()) })
        }
        fn resize<'a>(
            &'a self,
            _: &'a str,
            _: u16,
            _: u16,
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Err("this pane never resizes".to_owned()) })
        }
        fn signal<'a>(
            &'a self,
            _: &'a str,
            _: crate::terminal::TerminalSignal,
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Err("this pane takes no signal".to_owned()) })
        }
    }

    fn one_pane_gateway() -> Arc<RemoteGatewayState> {
        Arc::new(RemoteGatewayState::new_with_backend(
            Arc::new(OnePane),
            crate::worktree::registry::WorkspaceRegistry::new(),
        ))
    }

    fn local_pane_ref() -> SessionRef {
        SessionRef::new(
            &crate::remote::reference_chat::files::reference_host_id(),
            LOCAL_PANE,
        )
    }

    /// The paired hosts a fleet watcher follows: one working session `s1` on each, reported at
    /// the event socket's first inventory boundary; the socket then stays open.
    struct PairedPeers {
        hosts: Vec<crate::paired_host::fleet_watcher::WatchedHost>,
        /// The prompt the host's session waits on, as its daemon lists it.
        pending: Option<serde_json::Value>,
    }

    impl PairedPeers {
        /// One online host under a fresh id, so no other test's frames name it.
        fn one() -> Self {
            Self {
                hosts: vec![crate::paired_host::fleet_watcher::WatchedHost {
                    host_id: format!("panel-fleet-peer-{}", uuid::Uuid::new_v4()),
                    label: "Peer".into(),
                    online: true,
                }],
                pending: None,
            }
        }
    }

    #[async_trait]
    impl crate::paired_host::fleet_watcher::FleetTransport for PairedPeers {
        async fn hosts(&self) -> Option<Vec<crate::paired_host::fleet_watcher::WatchedHost>> {
            Some(self.hosts.clone())
        }
        async fn list(&self, _: &str) -> Result<serde_json::Value, String> {
            if let Some(pending) = &self.pending {
                return Ok(
                    serde_json::json!({"sessions": [{"sessionId": "s1", "state": "blocked",
                    "stateSource": "provider", "eventSequence": 1, "cwd": "/work/ferryx",
                    "agent": "claude", "observedAt": 1_000, "pending": pending}]}),
                );
            }
            Ok(
                serde_json::json!({"sessions": [{"sessionId": "s1", "state": "working",
                "stateSource": "provider", "cwd": "/work/ferryx", "agent": "claude", "observedAt": 1_000}]}),
            )
        }
        async fn read(&self, _: &str, _: &str) -> Result<serde_json::Value, String> {
            Err("NOT_FOUND".to_owned())
        }
        async fn attach(
            &self,
            _: &str,
        ) -> Result<
            crate::paired_host::fleet_watcher::HostEvents,
            crate::paired_host::fleet_watcher::AttachError,
        > {
            use futures_util::StreamExt;
            let boundary = serde_json::json!({
                "sequence": "1", "revision": "1", "type": "inventoryInvalidated", "reason": "subscribe",
                "payload": {"completeness": "complete", "sessions": {
                    "revision": "1", "completeness": "complete", "unavailableWorkspaceIds": [],
                    "sessions": [{"target": {"machineId": "m-1", "daemonEpoch": "1", "sessionId": "s1"}}],
                }},
            })
            .to_string();
            Ok(crate::paired_host::fleet_watcher::HostEvents {
                own_host_id: None,
                frames: Box::pin(
                    futures_util::stream::iter([boundary]).chain(futures_util::stream::pending()),
                ),
            })
        }
    }

    /// A watcher over `peers`, installed on `state` the way the daemon installs its own.
    fn watch(
        state: &RemoteGatewayState,
        peers: PairedPeers,
    ) -> Arc<crate::paired_host::fleet_watcher::PairedFleetWatcher> {
        let watcher = crate::paired_host::fleet_watcher::PairedFleetWatcher::spawn_with(
            Arc::new(peers),
            None,
            || true,
        );
        state.set_paired_fleet(&watcher);
        watcher
    }

    /// Returns once the watcher holds a row. The change feed is subscribed before the rows are
    /// read, so a row written in between still wakes it.
    async fn seeded(watcher: &crate::paired_host::fleet_watcher::PairedFleetWatcher) {
        let mut changes = watcher.subscribe();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while watcher.snapshot().is_empty() {
                match changes.recv().await {
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        panic!("the watcher closed")
                    }
                }
            }
        })
        .await
        .expect("the watcher seeds the paired host's rows");
    }

    /// A paired host's session was already waiting before the supervisor started: no event will
    /// announce it again, and it still reaches the owner by the same path as a local one.
    #[cfg(test)]
    #[tokio::test]
    async fn a_question_already_open_on_a_paired_computer_reaches_the_owner() {
        let state = one_pane_gateway();
        let mut peers = PairedPeers::one();
        peers.pending = Some(serde_json::json!({
            "id": "q1", "kind": "question", "question": "Which package manager should I use?",
            "options": [{"label": "npm"}, {"label": "pnpm"}],
        }));
        let session_ref = SessionRef::new(&peers.hosts[0].host_id, "s1");
        let watcher = watch(&state, peers);
        seeded(&watcher).await;
        let autonomy = Autonomy::open(
            ferryx_hub::storage::memory().await.unwrap(),
            Arc::new(NoControl),
            Arc::new(OwnerChannel::default()),
        )
        .await
        .unwrap();
        let mut frames = super::super::subscribe_panel_events();
        let running = tokio::spawn(supervise_sessions(Arc::clone(&state), autonomy));
        let opened = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let frame = frames.recv().await.expect("the owner channel stays open");
                if frame["type"] == super::super::PANEL_DECISION_EVENT
                    && frame["sessionRef"] == session_ref.as_str()
                {
                    return frame;
                }
            }
        })
        .await
        .expect("the paired question reaches the owner");
        assert_eq!(opened["decision"]["prompt"]["promptId"], "q1");
        running.abort();
    }

    /// The hub never started on this daemon and no autonomy service is installed: the panel still
    /// lists the paired host's session from the daemon's fleet watcher, next to this computer's.
    #[cfg(test)]
    #[tokio::test]
    async fn the_panel_lists_paired_sessions_while_the_hub_is_parked() {
        let state = one_pane_gateway();
        let peers = PairedPeers::one();
        let host_id = peers.hosts[0].host_id.clone();
        let watcher = watch(&state, peers);
        seeded(&watcher).await;
        assert!(current().is_none(), "no autonomy service is installed");

        let snapshot = super::super::supervisor_panel(&state).await;
        assert!(snapshot.setup_required, "the hub is not running");
        let refs: Vec<_> = snapshot
            .sessions
            .iter()
            .map(|session| session.session_ref.clone())
            .collect();
        assert!(refs.contains(&local_pane_ref()), "{refs:?}");
        let paired = snapshot
            .sessions
            .iter()
            .find(|session| session.session_ref == SessionRef::new(&host_id, "s1"))
            .unwrap_or_else(|| panic!("the paired session is listed: {refs:?}"));
        assert_eq!(paired.host_label, "Peer");
        assert_eq!(paired.state, "working");
        assert_eq!(refs.len(), 2, "{refs:?}");
        watcher.stop();
    }

    /// With no paired host the watcher holds no rows, and the panel lists this computer's
    /// sessions and nothing else.
    #[cfg(test)]
    #[tokio::test]
    async fn with_no_paired_host_the_panel_lists_only_this_computer() {
        let state = one_pane_gateway();
        let watcher = watch(
            &state,
            PairedPeers {
                hosts: Vec::new(),
                pending: None,
            },
        );

        let snapshot = super::super::supervisor_panel(&state).await;
        let refs: Vec<_> = snapshot
            .sessions
            .iter()
            .map(|session| session.session_ref.clone())
            .collect();
        assert_eq!(refs, vec![local_pane_ref()]);
        watcher.stop();
    }

    /// A decision or action on a paired host's session announces its row again on the fleet
    /// watcher, whose desktop forwarder is the one task sending paired `panel.session` frames;
    /// the refresh sends nothing to the desktop itself, nor to the owner panel channel, which
    /// would echo it to the paired hosts' own sockets.
    #[cfg(test)]
    #[tokio::test]
    async fn a_paired_session_refresh_goes_through_the_fleet_watcher_only() {
        let state = one_pane_gateway();
        let (desktop_tx, mut desktop) = tokio::sync::mpsc::unbounded_channel();
        state.set_desktop_event_sink(Arc::new(move |event: &str, payload: serde_json::Value| {
            let _ = desktop_tx.send((event.to_owned(), payload));
        }));
        let peers = PairedPeers::one();
        let host_id = peers.hosts[0].host_id.clone();
        let watcher = watch(&state, peers);
        seeded(&watcher).await;
        let mut changes = watcher.subscribe();
        let mut owner_channel = super::super::subscribe_panel_events();
        let reference = SessionRef::new(&host_id, "s1");

        super::super::refresh_panel_session(Arc::downgrade(&state), &reference, Default::default());
        let announced = tokio::time::timeout(std::time::Duration::from_secs(10), changes.recv())
            .await
            .expect("the row is announced again")
            .expect("the change feed is open");
        assert!(
            matches!(&announced, crate::paired_host::fleet_watcher::FleetChange::Upserted(row)
                if row.session_ref == reference && row.state == "working"),
            "{announced:?}"
        );
        let sent: Vec<_> = std::iter::from_fn(|| desktop.try_recv().ok())
            .filter(|(event, _)| event == crate::hub_runtime::holder_events::SUPERVISOR_PANEL_EVENT)
            .collect();
        assert!(
            sent.is_empty(),
            "the refresh is not a second desktop sender: {sent:?}"
        );

        // The refresh has returned, so anything it sent the owner channel is already queued: the
        // marker published now must be the first frame there naming this host.
        let marker = SessionRef::new(&host_id, "marker");
        super::super::publish_panel_decision(&marker, None);
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match owner_channel.recv().await {
                    Ok(frame)
                        if frame["sessionRef"]
                            .as_str()
                            .is_some_and(|raw| raw.starts_with(&host_id)) =>
                    {
                        return frame
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        panic!("the owner channel closed")
                    }
                }
            }
        })
        .await
        .expect("the marker on the owner channel");
        assert_eq!(first["sessionRef"], marker.as_str(), "{first}");
        watcher.stop();
    }
}
