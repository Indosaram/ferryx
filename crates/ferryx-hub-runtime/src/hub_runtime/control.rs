use super::*;

/// A worker's ordinary report for its own supervisor goal, from the daemon's agent-state
/// socket (`supervisorReport`): handed to the goal's wake service through the hub's lane
/// event path ([`ferryx_hub::lanes::dispatch::report_from_worker`]). The reply is one JSON
/// value: `{ok:true, ...}` or `{ok:false, code, message}`.
pub async fn supervisor_worker_report(
    (session_id, event_id, body): (String, String, String),
) -> Value {
    // On standby the worker's report goes to the holder, which supervises its goal.
    if let Some(holder) = current_holder() {
        let observation = json!({ "kind": "workerReport", "sessionId": session_id, "eventId": event_id, "body": body });
        let hosts = holder_link::DaemonPairedHosts(DaemonClient::new());
        return match holder_link::LINK
            .forward(
                &holder,
                &hosts,
                &holder_link::AccountService,
                holder_observe(observation),
            )
            .await
        {
            Ok(answer) => answer,
            Err(refusal) => {
                note_dropped("worker report", &holder);
                let (holder_machine_id, holder_label) = refusal.holder.clone().unwrap_or_default();
                json!({"ok": false, "code": refusal.code, "message": refusal.message,
                    "holderMachineId": holder_machine_id, "holderLabel": holder_label})
            }
        };
    }
    ensure_open().await;
    let Some((hub, _)) = supervisor_view() else {
        return json!({"ok": false, "code": "SUPERVISOR_UNAVAILABLE", "message": "the supervisor hub is not open in this daemon"});
    };
    match ferryx_hub::lanes::dispatch::report_from_worker(
        &hub.pool,
        &generation_runtime(),
        ferryx_hub::agent_control::LOCAL_HOST_ID,
        &session_id,
        &event_id,
        &body,
    )
    .await
    {
        Ok(report) => {
            let mut value = json!(report);
            value["ok"] = json!(true);
            // The owner reads the report in the app transcript: one supervisor row per report,
            // keyed by its wake event so a replayed report never stores a second copy.
            let stored = ferryx_hub::supervisor::transcript::store_report(
                &hub.pool,
                &report.wake_event_id,
                &body,
                ferryx_hub::supervisor::transcript::now_ms(),
            )
            .await;
            if let Err(failure) = stored {
                tracing::warn!(%failure, "a worker report was not stored in the app transcript");
            }
            value
        }
        Err(error) => json!({"ok": false, "code": error.code(), "message": error.to_string()}),
    }
}

/// True once this daemon opened the hub, or parked it until a surface needs it, so the
/// Supervisor view has lanes to show.
pub fn supervisor_available() -> bool {
    supervisor_view().is_some() || hub_parked()
}

/// Tells every Supervisor view to read again after a worker report was accepted and stored.
/// A refused report (`ok: false`) stored nothing, so it announces nothing. Returns whether it did.
pub fn announce_worker_report(state: &RemoteGatewayState, reply: &Value) -> bool {
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "supervisorReport": true }),
    );
    true
}

/// Why a lane was not paused or resumed.
#[derive(Debug, thiserror::Error)]
pub enum LanePauseError {
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    #[error("lane not found: {0}")]
    NotFound(String),
    /// The lane is closed, failed or verified done; its pause no longer means anything.
    #[error("cannot pause or resume a {0} lane")]
    Ended(&'static str),
    #[error("{0}")]
    Storage(String),
    /// The lane is a supervisor goal's: the shared supervisor service answered (FORBIDDEN from
    /// a pane, a revision conflict, SUPERVISOR_OWNED for an adopted lane, ...).
    #[error("{0}")]
    Supervisor(ferryx_hub::supervisor::request::RequestFailure),
}

/// What the transport knows about a lane-pause caller. `peer_refusal` is the daemon's pane
/// peer check; it applies only when the lane is a supervisor goal's, so a legacy lane pause
/// keeps its pre-existing semantics everywhere.
#[derive(Debug, Clone, Default)]
pub struct PauseGate {
    pub peer_refusal: Option<String>,
}

/// A person pauses or resumes one lane. `by` names who: `desktop`, or `remote:<deviceId>` for
/// a paired phone. Returns whether the call changed the lane (false when it already was so).
pub async fn set_lane_paused(
    state: &RemoteGatewayState,
    lane_key: &str,
    paused: bool,
    by: &str,
) -> Result<bool, LanePauseError> {
    set_lane_paused_gated(state, lane_key, paused, by, PauseGate::default()).await
}

/// [`set_lane_paused`] behind the transport's peer gate. A supervisor goal's lane is paused or
/// resumed through the shared supervisor service (revision bump, `paused` run state); every
/// other lane keeps the legacy lane pause.
/// A standby forwards before this is reached; the holder's peer control calls it directly.
pub async fn set_lane_paused_gated(
    state: &RemoteGatewayState,
    lane_key: &str,
    paused: bool,
    by: &str,
    gate: PauseGate,
) -> Result<bool, LanePauseError> {
    use ferryx_hub::lanes::state::LaneStatus;
    use ferryx_hub::supervisor::request::{self, RequestContext, RequestFailure};
    // Every lane, supervisor-owned or legacy, is paused on the holder.
    if let Some(refusal) = standby_refusal() {
        return Err(LanePauseError::Supervisor(refusal));
    }
    if let Ok((pool, owner, control)) = supervisor_service(state).await {
        let owned = ferryx_hub::supervisor::supervisor_owns_lane(&pool, lane_key)
            .await
            .map_err(|error| LanePauseError::Storage(error.to_string()))?;
        if owned {
            if let Some(message) = gate.peer_refusal {
                return Err(LanePauseError::Supervisor(RequestFailure::new(
                    "FORBIDDEN",
                    message,
                )));
            }
            let owner = owner.ok_or_else(|| {
                LanePauseError::Supervisor(RequestFailure::new(
                    "UNAUTHORIZED",
                    "this installation has no single supervisor owner",
                ))
            })?;
            let adapter = if by.starts_with("remote:") {
                ferryx_hub::supervisor::ChannelProvider::PHONE
            } else {
                ferryx_hub::supervisor::ChannelProvider::DESKTOP
            };
            let context = RequestContext {
                principal: owner,
                adapter,
                channel_binding_id: None,
                control,
                memory: None,
                runtime: generation_runtime(),
            };
            match request::lane_pause(&pool, &context, lane_key, paused).await {
                Ok(Some(changed)) => {
                    if changed {
                        mark_committed();
                    }
                    crate::remote::server::agent_control_service::publish_supervisor_changed(
                        state,
                        json!({ "laneKey": lane_key, "by": by }),
                    );
                    return Ok(changed);
                }
                Ok(None) => {}
                Err(failure) => return Err(LanePauseError::Supervisor(failure)),
            }
        }
    }
    let Some((hub, _)) = supervisor_view() else {
        return Err(LanePauseError::Unavailable);
    };
    let status = ferryx_hub::lanes::state::status_of(&hub.pool, lane_key)
        .await
        .map_err(|error| LanePauseError::Storage(error.to_string()))?
        .ok_or_else(|| LanePauseError::NotFound(lane_key.to_owned()))?;
    match status {
        LaneStatus::Closed | LaneStatus::Failed | LaneStatus::VerifiedDone => {
            return Err(LanePauseError::Ended(status.as_str()));
        }
        LaneStatus::Queued
        | LaneStatus::Working
        | LaneStatus::Blocked
        | LaneStatus::DoneClaimed
        | LaneStatus::NotDone => {}
    }
    let changed = if paused {
        ferryx_hub::lanes::pause::pause(&hub.pool, &generation_runtime(), lane_key, by).await
    } else {
        ferryx_hub::lanes::pause::resume(&hub.pool, &generation_runtime(), lane_key).await
    }
    .map_err(|error| LanePauseError::Storage(error.to_string()))?;
    if changed {
        mark_committed();
    }
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "laneKey": lane_key }),
    );
    Ok(changed)
}

/// Capability a daemon advertises once it serves the direct supervisor controls: the global
/// pause, the enablement settings and the action undo (`SupervisorGlobalPause`,
/// `SupervisorSettings`, `SupervisorActionUndo`, `AgentControlEnableOwner`).
pub const SUPERVISOR_CONTROL_CAPABILITY: &str = "supervisorControlV1";

/// Why a direct supervisor control did not run.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorControlError {
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    /// Enabling is bound to the owner's home, and neither `OMO_HOME` nor a home directory is set.
    #[error("no owner home directory: set OMO_HOME or HOME")]
    NoOwnerHome,
    #[error("{0}")]
    Storage(String),
    #[error("{0}")]
    Undo(ferryx_hub::supervisor::undo::UndoError),
}

impl SupervisorControlError {
    /// The stable wire code a refusal carries.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable => "SUPERVISOR_UNAVAILABLE",
            Self::NoOwnerHome => "INVALID_REQUEST",
            Self::Storage(_) => "INTERNAL",
            Self::Undo(error) => error.code(),
        }
    }
}

/// The pool the direct controls read and write: the hub's, or the test hub's.
pub async fn control_pool(
    state: &RemoteGatewayState,
) -> Result<ferryx_hub::goals::SqlitePool, SupervisorControlError> {
    supervisor_service(state)
        .await
        .map(|(pool, _, _)| pool)
        .map_err(|_| SupervisorControlError::Unavailable)
}

pub fn control_storage(error: impl std::fmt::Display) -> SupervisorControlError {
    SupervisorControlError::Storage(error.to_string())
}

/// The owner pauses (`true`) or resumes (`false`) every supervisor action at once. This is the
/// hub-wide flag ([`ferryx_hub::control::set_paused`]), not one lane's pause. It never goes
/// through the engine and never touches a PTY. Returns whether the flag changed.
/// A standby forwards before this is reached; the holder's peer control calls it directly.
pub async fn set_supervisor_paused(
    state: &RemoteGatewayState,
    paused: bool,
    by: &str,
) -> Result<bool, SupervisorControlError> {
    let pool = control_pool(state).await?;
    let was = ferryx_hub::control::is_paused(&pool)
        .await
        .map_err(control_storage)?;
    ferryx_hub::control::set_paused(&pool, paused)
        .await
        .map_err(control_storage)?;
    mark_committed();
    tracing::info!(by, paused, "supervisor pause changed");
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "paused": paused, "by": by }),
    );
    Ok(was != paused)
}

/// The persisted supervisor settings as the owner sees them. `enabled` is the effective answer:
/// the owner turned it on AND this daemon resolves the same owner home (`OMO_HOME`, else
/// `<home>/.omo`). `requested` is the stored switch alone. `removeAll` defaults off.
/// With `enabled` set, the switch is saved first (stamping the current owner home).
/// A standby forwards before this is reached; the holder's peer control calls it directly.
pub async fn supervisor_settings(
    state: &RemoteGatewayState,
    enabled: Option<bool>,
) -> Result<Value, SupervisorControlError> {
    use ferryx_hub::supervisor::settings;
    let pool = control_pool(state).await?;
    let home = settings::current_owner_home();
    if let Some(enabled) = enabled {
        let home = home.as_deref().ok_or(SupervisorControlError::NoOwnerHome)?;
        settings::set_enabled(&pool, enabled, home)
            .await
            .map_err(control_storage)?;
        mark_committed();
        crate::remote::server::agent_control_service::publish_supervisor_changed(
            state,
            json!({ "enabled": enabled }),
        );
    }
    let saved = settings::load(&pool).await.map_err(control_storage)?;
    let effective = settings::is_enabled(&pool, home.as_deref())
        .await
        .map_err(control_storage)?;
    Ok(json!({
        "enabled": effective,
        "requested": saved.enabled,
        "removeAll": saved.remove_all,
        "ownerHome": saved.owner_home,
        "currentOwnerHome": home,
    }))
}

/// Whether an undo handle of this kind belongs to the autonomy service (an autonomous answer
/// taken back) rather than the action log and rule store (`restoreRule`).
pub fn undo_belongs_to_autonomy(kind: &str) -> bool {
    kind == ferryx_hub::supervisor::autonomy::RESTORE_DECISION
}

/// The one hub an undo acts on: its pool and the autonomy service opened over that same hub,
/// both resolved before anything is read. A standby, a daemon without a hub, or a hub whose
/// autonomy service is not open is `SUPERVISOR_UNAVAILABLE`. The routes' test hub is a hub with
/// no autonomy service: only its rule undo runs.
pub fn undo_hub(
    state: &RemoteGatewayState,
) -> Result<
    (
        ferryx_hub::goals::SqlitePool,
        Option<Arc<ferryx_hub::supervisor::autonomy::Autonomy>>,
    ),
    SupervisorControlError,
> {
    if standby_refusal().is_some() {
        return Err(SupervisorControlError::Unavailable);
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Some((pool, _)) = super::supervisor_ext(state).test_hub.read().clone() {
        return Ok((pool, None));
    }
    let _ = state;
    let (hub, _) = supervisor_view().ok_or(SupervisorControlError::Unavailable)?;
    let autonomy =
        panel_autonomy::installed_for(&hub).ok_or(SupervisorControlError::Unavailable)?;
    Ok((hub.pool.clone(), Some(autonomy)))
}

/// The panel's Undo on one action-log line: runs the entry's undo handle. `restoreDecision`
/// goes to the installed autonomy service (it reopens the decision card); every other kind goes
/// through the T2 action log and rule store (`restoreRule`). Both clear the handle once, so a
/// second undo is `NOT_FOUND`. A handle nobody can reverse is `UNSUPPORTED`; a spent or missing
/// one is `NOT_FOUND`; a hub without its autonomy service is `SUPERVISOR_UNAVAILABLE`, checked
/// before the log is read (see [`undo_hub`]).
/// A standby forwards before this is reached; the holder's peer control calls it directly.
pub async fn undo_supervisor_action(
    state: &RemoteGatewayState,
    id: i64,
) -> Result<(), SupervisorControlError> {
    use ferryx_hub::supervisor::panel_contract::ActionLog;
    use ferryx_hub::supervisor::undo::{ActionUndo, LoggedUndo};
    use ferryx_hub::supervisor::{activity::SqliteActionLog, rules::SqliteRuleStore};
    ensure_open().await;
    let (pool, autonomy) = undo_hub(state)?;
    let log = SqliteActionLog::new(pool.clone());
    let decision = log
        .list_today(0)
        .await
        .map_err(control_storage)?
        .into_iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| entry.undo)
        .is_some_and(|handle| undo_belongs_to_autonomy(&handle.kind));
    if decision {
        let autonomy = autonomy.ok_or(SupervisorControlError::Unavailable)?;
        autonomy
            .undo(id)
            .await
            .map_err(SupervisorControlError::Undo)?;
        mark_committed();
        crate::remote::server::agent_control_service::publish_supervisor_changed(
            state,
            json!({ "actionId": id }),
        );
        return Ok(());
    }
    let now_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64)
    };
    let rules = SqliteRuleStore::open(pool.clone(), now_ms())
        .await
        .map_err(control_storage)?;
    let undo = LoggedUndo::new(Arc::new(log), Arc::new(rules), Arc::new(now_ms));
    undo.undo(id).await.map_err(SupervisorControlError::Undo)?;
    mark_committed();
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "actionId": id }),
    );
    Ok(())
}

/// Why a goal action was refused. Each maps to one wire code the CLI turns into an exit code.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorGoalError {
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    #[error("{0}")]
    NotFound(String),
    /// The state moved under the request: nothing awaits approval, a turn is in flight, the
    /// contract revision changed, or the revision was already decided.
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Storage(String),
    /// A legacy goal action on a lane that is legacy history: only an adoption moves its work.
    #[error("{0}")]
    LegacyLaneHistorical(String),
}

impl SupervisorGoalError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable => "SUPERVISOR_UNAVAILABLE",
            Self::NotFound(_) => "NOT_FOUND",
            Self::Conflict(_) => "REQUEST_CONFLICT",
            Self::LegacyLaneHistorical(_) => ferryx_hub::lanes::runner::LEGACY_LANE_HISTORICAL,
            Self::Invalid(_) => "INVALID_REQUEST",
            Self::Storage(_) => "INTERNAL",
        }
    }
}

impl From<ferryx_hub::goals::GoalError> for SupervisorGoalError {
    fn from(error: ferryx_hub::goals::GoalError) -> Self {
        use ferryx_hub::goals::GoalError;
        let message = error.to_string();
        match error {
            GoalError::NoContract(_) | GoalError::UnknownRequirement { .. } => {
                Self::NotFound(message)
            }
            GoalError::TurnInFlight(_)
            | GoalError::RevisionChanged { .. }
            | GoalError::TurnLimit { .. } => Self::Conflict(message),
            GoalError::EmptyContract
            | GoalError::InvalidContract(_)
            | GoalError::Unknown { .. }
            | GoalError::EvidenceRequired { .. }
            | GoalError::QuoteNotFound
            | GoalError::InvalidDecision(_) => Self::Invalid(message),
            GoalError::JudgeUnavailable
            | GoalError::SupervisorFault(_)
            | GoalError::Sql(_)
            | GoalError::Hub(_) => Self::Storage(message),
        }
    }
}

/// A revision accept/reject the store refused as invalid means the revision is missing or
/// already decided: the request raced the state, not a malformed request.
pub fn revision_refusal(error: ferryx_hub::goals::GoalError) -> SupervisorGoalError {
    match error {
        ferryx_hub::goals::GoalError::InvalidContract(message) => {
            SupervisorGoalError::Conflict(message)
        }
        other => other.into(),
    }
}

/// Turn limit of a new contract when the caller names none (the storage default).
pub const GOAL_DEFAULT_TURN_LIMIT: u32 = 20;

/// Shows or steers one lane's goal contract and returns the supervisor snapshot afterwards,
/// with a `goal` entry `{laneKey, goalContract, blocks?}` for the lane the action named (present even
/// when the lane has ended and so left the snapshot's lane list). Every change tells the
/// Supervisor views to refetch.
pub async fn supervisor_goal(
    state: &RemoteGatewayState,
    action: crate::daemon::protocol::SupervisorGoalAction,
) -> Result<Value, SupervisorGoalError> {
    supervisor_goal_local(state, SupervisorCaller::Desktop, action).await
}

/// [`supervisor_goal`] on this daemon's own hub only (never forwards), its change attributed
/// to `caller` (`by` in the refetch payload).
pub async fn supervisor_goal_local(
    state: &RemoteGatewayState,
    caller: SupervisorCaller,
    action: crate::daemon::protocol::SupervisorGoalAction,
) -> Result<Value, SupervisorGoalError> {
    ensure_open().await;
    let Some((hub, _)) = supervisor_view() else {
        return Err(SupervisorGoalError::Unavailable);
    };
    let mutates = action.mutates();
    let (lane_key, changed) = apply_goal_action(&hub.pool, action).await?;
    if mutates {
        mark_committed();
        let mut payload = json!({ "laneKey": lane_key });
        if let (Some(payload), Value::Object(extra)) = (payload.as_object_mut(), changed) {
            payload.extend(extra);
        }
        if let (Some(fields), Some(by)) = (payload.as_object_mut(), caller.by()) {
            fields.insert("by".into(), json!(by));
        }
        crate::remote::server::agent_control_service::publish_supervisor_changed(state, payload);
        switch_point("committed");
    }
    let read = async {
        let view = ferryx_hub::lanes::supervised::goal_view(&hub.pool, &lane_key)
            .await
            .map_err(|error| error.to_string())?;
        // The receipt's blocks, so `goal show` names what holds the goal as other surfaces do.
        let blocks = match ferryx_hub::supervisor::goal_of_lane(&hub.pool, &lane_key)
            .await
            .map_err(|error| error.to_string())?
        {
            Some(goal) => ferryx_hub::supervisor::request::goal_receipt(&hub.pool, &goal.goal_id)
                .await
                .map_err(|failure| failure.message)?
                .get_mut("blocks")
                .map(Value::take),
            None => None,
        };
        Ok::<_, String>((json!(view), blocks))
    };
    let (view, blocks) = match read.await {
        Ok(read) => read,
        // The change is committed (a switch may close the pool here), so it stays a success:
        // reporting a failure would have the caller run it again.
        Err(error) if mutates => {
            tracing::warn!(%error, "the committed goal could not be read back");
            (Value::Null, None)
        }
        Err(error) => return Err(SupervisorGoalError::Storage(error)),
    };
    let mut snapshot = supervisor_snapshot(state).await;
    if let Some(fields) = snapshot.as_object_mut() {
        let mut goal = json!({ "laneKey": lane_key, "goalContract": view });
        if let Some(blocks) = blocks {
            goal["blocks"] = blocks;
        }
        fields.insert("goal".into(), goal);
    }
    Ok(snapshot)
}

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorDispatch`.
pub const SUPERVISOR_DISPATCH_CAPABILITY: &str = "supervisorDispatchV1";

/// Why a supervisor dispatch request was refused: the admission's typed code (e.g.
/// `UNAUTHORIZED`, `SESSION_ALREADY_BOUND`, `REQUEST_CONFLICT`), or an unopened hub.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorDispatchError {
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    #[error("{message}")]
    Refused { code: &'static str, message: String },
}

impl SupervisorDispatchError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable => "SUPERVISOR_UNAVAILABLE",
            Self::Refused { code, .. } => code,
        }
    }
}

impl From<ferryx_hub::supervisor::admission::AdmissionError> for SupervisorDispatchError {
    fn from(error: ferryx_hub::supervisor::admission::AdmissionError) -> Self {
        Self::Refused {
            code: error.code(),
            message: error.to_string(),
        }
    }
}

impl From<ferryx_hub::supervisor::SupervisorError> for SupervisorDispatchError {
    fn from(error: ferryx_hub::supervisor::SupervisorError) -> Self {
        Self::Refused {
            code: error.code(),
            message: error.to_string(),
        }
    }
}

/// Owner work bound to a chosen pane (`submit`), or one goal's dispatch status (`status`),
/// on the daemon's own hub. Only the local daemon socket carries this request, so the sender
/// is any same-uid local process; it is admitted as the installation owner, as MCP
/// `supervisor.request` is. `status` only reads.
/// A standby forwards before this is reached; the holder's peer control calls it directly.
pub async fn supervisor_dispatch(
    state: &RemoteGatewayState,
    action: crate::daemon::protocol::SupervisorDispatchAction,
) -> Result<Value, SupervisorDispatchError> {
    ensure_open().await;
    let Some((hub, _)) = supervisor_view() else {
        return Err(SupervisorDispatchError::Unavailable);
    };
    let mutates = action.mutates();
    let result = apply_dispatch_action(&hub.pool, action).await?;
    if mutates {
        mark_committed();
    }
    if let Some(goal_id) = result.pointer("/receipt/goal_id") {
        crate::remote::server::agent_control_service::publish_supervisor_changed(
            state,
            json!({ "goalId": goal_id }),
        );
    }
    Ok(result)
}

/// The store side of [`supervisor_dispatch`].
pub async fn apply_dispatch_action(
    pool: &ferryx_hub::goals::SqlitePool,
    action: crate::daemon::protocol::SupervisorDispatchAction,
) -> Result<Value, SupervisorDispatchError> {
    use crate::daemon::protocol::SupervisorDispatchAction as Action;
    use ferryx_hub::supervisor::{self as sv, admission};
    match action {
        Action::Submit {
            message_id,
            body,
            host_id,
            session_id,
            work,
        } => {
            let actor = admission::ActorContext {
                principal: admission::installation_owner(pool).await?,
                source_adapter: sv::ChannelProvider::CLI,
                source_message_id: message_id,
                source_body: body,
                original_body: None,
                channel_binding_id: None,
                choices: admission::OwnerChoices {
                    host_id,
                    session_id,
                    ..Default::default()
                },
            };
            let outcome =
                admission::submit_work(pool, &generation_runtime(), &actor, &work).await?;
            serde_json::to_value(&outcome).map_err(|error| SupervisorDispatchError::Refused {
                code: "INTERNAL",
                message: error.to_string(),
            })
        }
        Action::Status { goal_id } => {
            let goal = sv::goal_of(pool, &goal_id).await?.ok_or_else(|| {
                SupervisorDispatchError::Refused {
                    code: "NOT_FOUND",
                    message: format!("goal not found: {goal_id}"),
                }
            })?;
            let binding = sv::execution_binding_of(pool, &goal_id).await?;
            let dispatches = sv::dispatches_of(pool, &goal_id).await?;
            Ok(json!({
                "goal": {
                    "goalId": goal.goal_id,
                    "laneKey": goal.lane_key,
                    "runState": goal.run_state,
                    "stateDetail": goal.state_detail,
                    "revision": goal.revision,
                    "updatedAt": goal.updated_at,
                },
                "binding": binding.map(|binding| json!({
                    "kind": binding.kind,
                    "hostId": binding.host_id,
                    "providerSessionId": binding.provider_session_id,
                    "runId": binding.run_id,
                    "generation": binding.generation,
                })),
                "dispatches": dispatches.into_iter().map(|dispatch| json!({
                    "requestId": dispatch.request_id,
                    "ordinal": dispatch.ordinal,
                    "generation": dispatch.generation,
                    "state": dispatch.state,
                    "runId": dispatch.run_id,
                    "providerSessionId": dispatch.provider_session_id,
                    "uncertainCode": dispatch.uncertain_code,
                    "acceptedAt": dispatch.accepted_at,
                    "startedAt": dispatch.started_at,
                    "settledAt": dispatch.settled_at,
                    "uncertainAt": dispatch.uncertain_at,
                    "createdAt": dispatch.created_at,
                })).collect::<Vec<_>>(),
            }))
        }
    }
}

/// The store side of [`supervisor_goal`]: checks the lane, refuses a change to a lane the
/// supervisor owns, and applies the action. Returns the lane the action named and what the
/// action changed.
pub async fn apply_goal_action(
    pool: &ferryx_hub::goals::SqlitePool,
    action: crate::daemon::protocol::SupervisorGoalAction,
) -> Result<(String, Value), SupervisorGoalError> {
    use crate::daemon::protocol::SupervisorGoalAction as Action;
    use ferryx_hub::goals::{contract, revision, GoalMode, ProposalState};
    // A revision names its lane only through the store; it is fenced like the lane actions,
    // so a legacy revision proposed before an adoption is not applied after it.
    let revision_lane = match &action {
        Action::AcceptRevision { id } | Action::RejectRevision { id } => {
            revision::lane_of(pool, *id).await?
        }
        _ => None,
    };
    if let Some(lane_key) = action.lane_key().or(revision_lane.as_deref()) {
        if ferryx_hub::lanes::state::status_of(pool, lane_key)
            .await
            .map_err(|error| SupervisorGoalError::Storage(error.to_string()))?
            .is_none()
        {
            return Err(SupervisorGoalError::NotFound(format!(
                "lane not found: {lane_key}"
            )));
        }
        // A supervisor goal's lane changes only through the supervisor (which bumps the goal
        // revision), like `lane.drive`: the legacy set, mode, approve, discard and revision
        // paths are refused with SUPERVISOR_OWNED.
        ferryx_hub::supervisor::refuse_legacy_goal_action(pool, lane_key, action.mutates())
            .await
            .map_err(|error| match error {
                ferryx_hub::supervisor::SupervisorError::Sql(error) => {
                    SupervisorGoalError::Storage(error.to_string())
                }
                refused => SupervisorGoalError::Conflict(refused.to_string()),
            })?;
    }
    let changed = json!({});
    let lane_key: String = match action {
        Action::Show { lane_key } => lane_key,
        Action::Set {
            lane_key,
            requirements,
            mode,
            turn_limit,
        } => {
            let existing = contract::contract_of(pool, &lane_key).await?;
            let mode = mode
                .or(existing.as_ref().map(|contract| contract.mode))
                .unwrap_or(GoalMode::Supervised);
            let turn_limit = turn_limit
                .or(existing.as_ref().map(|contract| contract.turn_limit))
                .unwrap_or(GOAL_DEFAULT_TURN_LIMIT);
            contract::set_contract(pool, &lane_key, &requirements, mode, turn_limit).await?;
            lane_key
        }
        Action::Mode { lane_key, mode } => {
            contract::set_mode(pool, &lane_key, mode).await?;
            lane_key
        }
        Action::Approve { lane_key } => {
            // The legacy goal loop that sent an approved proposal is gone: an unadopted legacy
            // lane is history, and only an adoption moves its work on. Nothing is sent.
            return Err(SupervisorGoalError::LegacyLaneHistorical(format!(
                "lane {lane_key} is under a legacy goal, which is history; adopt it to continue"
            )));
        }
        Action::Discard { lane_key } => {
            if contract::contract_of(pool, &lane_key).await?.is_none() {
                return Err(SupervisorGoalError::NotFound(format!(
                    "lane {lane_key} has no goal contract"
                )));
            }
            let moved = contract::set_proposal_state(
                pool,
                &lane_key,
                ProposalState::Discarded,
                Some(&[ProposalState::AwaitingApproval]),
            )
            .await?;
            if !moved {
                return Err(SupervisorGoalError::Conflict(format!(
                    "lane {lane_key} has no proposal awaiting approval"
                )));
            }
            lane_key
        }
        Action::AcceptRevision { id } => {
            revision::accept(pool, id)
                .await
                .map_err(revision_refusal)?
                .lane_key
        }
        Action::RejectRevision { id } => {
            // Read before the reject, which returns nothing.
            let lane_key = revision::lane_of(pool, id).await?;
            revision::reject(pool, id).await.map_err(revision_refusal)?;
            lane_key.ok_or_else(|| SupervisorGoalError::Conflict(format!("no revision {id}")))?
        }
    };
    Ok((lane_key, changed))
}
