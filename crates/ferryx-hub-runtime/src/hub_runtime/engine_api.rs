use super::*;
pub use ferryx_daemon_client::hub_runtime::engine_api::{lifecycle_writes, request_writes};

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorGoal`.
pub const SUPERVISOR_GOAL_CAPABILITY: &str = "supervisorGoalV1";

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorEngine`.
pub const SUPERVISOR_ENGINE_CAPABILITY: &str = "supervisorEngineV1";

/// Why a supervisor engine action was refused: the engine's typed fault (`MHC_*`, including
/// `MHC_NOT_RUNNING` when this daemon owns no engine) or an unavailable judge.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorEngineError {
    #[error("{0}")]
    Fault(ferryx_hub::supervisor::fault::SupervisorFault),
    /// The hub database is not open yet, so an assessment could not be recorded.
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    #[error("{0}")]
    Judge(String),
}

impl SupervisorEngineError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Fault(fault) => fault.code(),
            Self::Unavailable => "SUPERVISOR_UNAVAILABLE",
            Self::Judge(_) => "JUDGE_UNAVAILABLE",
        }
    }
}

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorRequestV1`.
pub const SUPERVISOR_REQUEST_CAPABILITY: &str = "supervisorRequestV1";

/// Which adapter a supervisor request reached the shared service through, recorded as the
/// request's source adapter. The principal is always the installation owner, derived by the
/// daemon: `Desktop` is the desktop app, `Cli` the owner's `ferryx-cli` and `Mcp` the
/// `ferryx-cli mcp` server forwarding for an MCP client (all over the owner socket, behind
/// its pane peer check); `Remote` a paired device the gateway authorized; `Peer` a
/// same-account machine (a standby desktop) the gateway admitted on a `supervisor/peer/*`
/// route, acting for the owner at that machine's desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorCaller {
    Desktop,
    Cli,
    Mcp,
    Remote { device_id: String },
    Peer { machine_id: String },
}

impl SupervisorCaller {
    pub fn adapter(&self) -> ferryx_hub::supervisor::ChannelProvider {
        use ferryx_hub::supervisor::ChannelProvider;
        match self {
            // A standby's owner works at that machine's desktop app.
            Self::Desktop | Self::Peer { .. } => ChannelProvider::DESKTOP,
            Self::Cli => ChannelProvider::CLI,
            Self::Mcp => ChannelProvider::MCP,
            Self::Remote { .. } => ChannelProvider::PHONE,
        }
    }

    /// The owner's own processes on this machine: only their calls go to a lease holder from a
    /// standby. A phone is told to switch, and a peer's call never leaves the machine it
    /// reached, so a request cannot bounce between machines.
    pub fn is_local(&self) -> bool {
        match self {
            Self::Desktop | Self::Cli | Self::Mcp => true,
            Self::Remote { .. } | Self::Peer { .. } => false,
        }
    }

    /// Who a change is attributed to in the `supervisor_changed` payload and the audit:
    /// `remote:<deviceId>` for a phone, `peer:<machineId>` for a standby; `None` for this
    /// machine's own callers.
    pub fn by(&self) -> Option<String> {
        match self {
            Self::Desktop | Self::Cli | Self::Mcp => None,
            Self::Remote { device_id } => Some(format!("remote:{device_id}")),
            Self::Peer { machine_id } => Some(format!("peer:{machine_id}")),
        }
    }
}

impl From<ferryx_hub::goals::GoalError> for SupervisorEngineError {
    fn from(error: ferryx_hub::goals::GoalError) -> Self {
        match error {
            ferryx_hub::goals::GoalError::SupervisorFault(fault) => Self::Fault(fault),
            other => Self::Judge(other.to_string()),
        }
    }
}

/// The engine side of [`supervisor_engine`]: the supervisor core's readiness, and for
/// `Assess` one structured judgment through the supervisor judge, which records its
/// `judge_calls` row in `pool` (an assessment without the hub pool is refused, never left
/// unrecorded). Only the running core answers; with none running the action is
/// `MHC_NOT_RUNNING` and no other model is asked. Nothing is written to goals or dispatches
/// and nothing is typed into a pane.
pub async fn engine_view(
    installed: Option<Arc<ferryx_hub::supervisor::core_agent::AgentCore>>,
    pool: Option<ferryx_hub::goals::SqlitePool>,
    control: Option<Arc<dyn AgentControl>>,
    action: crate::daemon::protocol::SupervisorEngineAction,
) -> Result<Value, SupervisorEngineError> {
    use crate::daemon::protocol::SupervisorEngineAction as Action;
    use ferryx_hub::supervisor::core_agent::SupervisorCore;
    use ferryx_hub::supervisor::core_model::{CoreModel, JUDGE_DEADLINE};
    let Some(core) = installed else {
        return Err(SupervisorEngineError::Fault(
            ferryx_hub::supervisor::fault::SupervisorFault::not_running(
                "the supervisor core is not running in this daemon",
            ),
        ));
    };
    let assessment = match action {
        Action::Status => None,
        Action::Assess { prompt } => {
            let pool = pool.ok_or(SupervisorEngineError::Unavailable)?;
            let judge =
                ferryx_hub::judge::Judge::from_config(ferryx_hub::judge::typesafe_from_env())
                    .with_fallback(Arc::new(CoreModel::new(core.clone(), JUDGE_DEADLINE)))
                    .with_pool(pool);
            let reply = ferryx_hub::usage::with_cause(
                ferryx_hub::usage::CallCause::new("owner_probe"),
                judge.structured(ferryx_hub::judge::Purpose::GapAssess, &prompt),
            )
            .await;
            match reply {
                Ok(reply) => Some(json!({ "purpose": "gap_assess", "reply": reply })),
                Err(error) => {
                    let error = SupervisorEngineError::from(error);
                    tracing::warn!(code = error.code(), %error, "a supervisor engine assessment failed");
                    return Err(error);
                }
            }
        }
        Action::AssessGoal { goal_id } => {
            let pool = pool.ok_or(SupervisorEngineError::Unavailable)?;
            let control = control.ok_or(SupervisorEngineError::Unavailable)?;
            let judge =
                ferryx_hub::judge::Judge::from_config(ferryx_hub::judge::typesafe_from_env())
                    .with_fallback(Arc::new(CoreModel::new(core.clone(), JUDGE_DEADLINE)))
                    .with_pool(pool.clone());
            Some(assess_goal(&pool, &judge, control.as_ref(), &goal_id).await?)
        }
    };
    let status = core
        .readiness()
        .await
        .map_err(|error| SupervisorEngineError::Judge(error.to_string()))?;
    let mut view = json!({ "engine": status });
    if let (Some(assessment), Some(fields)) = (assessment, view.as_object_mut()) {
        fields.insert("assessment".into(), assessment);
    }
    Ok(view)
}

/// One goal's real gap assessment through `judge`: the prompt the goal loop builds (stable
/// instruction prefix, then the goal's contract, evidence and recent turns), attributed to the
/// goal (`owner_assess`). Reads only; the assessment is returned, never applied.
pub async fn assess_goal(
    pool: &ferryx_hub::goals::SqlitePool,
    judge: &ferryx_hub::judge::Judge,
    control: &dyn AgentControl,
    goal_id: &str,
) -> Result<Value, SupervisorEngineError> {
    use ferryx_hub::goals::{assess, contract, evidence, prompts, turns};
    let unknown =
        || SupervisorEngineError::Judge(format!("NOT_FOUND: goal {goal_id} has no lane contract"));
    let goal = ferryx_hub::supervisor::goal_of(pool, goal_id)
        .await
        .map_err(|error| SupervisorEngineError::Judge(error.to_string()))?
        .ok_or_else(unknown)?;
    let contract = contract::contract_of(pool, &goal.lane_key)
        .await?
        .ok_or_else(unknown)?;
    let bundle = evidence::collect(pool, control, &goal.lane_key).await?;
    let recent = turns::turns_of(pool, &goal.lane_key).await?;
    let prompt = prompts::gap_assess_prompt(&contract, &bundle, &recent);
    let prefix = ferryx_hub::usage::split_prompt(&prompt).map(|(prefix, _)| prefix.to_owned());
    let cause =
        ferryx_hub::usage::CallCause::new("owner_assess").goal(goal_id, Some(goal.revision));
    let assessment =
        ferryx_hub::usage::with_cause(cause, assess::assess(judge, &contract, &bundle, &recent))
            .await?;
    Ok(json!({
        "purpose": "gap_assess",
        "goalId": goal_id,
        "goalRevision": goal.revision,
        "laneKey": goal.lane_key,
        "prefixSha256": prefix.as_deref().map(ferryx_hub::usage::sha256_hex),
        "promptBytes": prompt.len(),
        "assessment": assessment,
    }))
}

/// Reads the supervisor core's readiness or asks it for one structured judgment, and adds
/// the supervisor's recent pane input (`actions`, as in [`supervisor_snapshot`]) so a caller
/// can see that nothing was typed. `hubOpen` says whether the hub database is open, which an
/// assessment needs to record its `judge_calls` row. `supervisorIdentities` are the hub's
/// supervisor identity rows (read-only; null while the hub is not open or the read failed), so
/// the identity the engine serves can be compared across engine and daemon restarts.
/// A standby forwards before this is reached; the holder's peer control calls it directly.
pub async fn supervisor_engine(
    state: &RemoteGatewayState,
    action: crate::daemon::protocol::SupervisorEngineAction,
) -> Result<Value, SupervisorEngineError> {
    ensure_open().await;
    let pool = supervisor_view().map(|(hub, _)| hub.pool.clone());
    let control = supervisor_view().map(|(hub, _)| Arc::clone(&hub.control));
    let hub_open = pool.is_some();
    // Both judgments record a `judge_calls` row; `Status` only reads.
    let records = !matches!(
        action,
        crate::daemon::protocol::SupervisorEngineAction::Status
    );
    // engine_view refuses first (MHC_NOT_RUNNING) when no core is running, so the identity
    // rows are read only for a view that is returned.
    let mut view = engine_view(
        ferryx_hub::supervisor::core_agent::installed().filter(|_| admitted_is_hosted()),
        pool.clone(),
        control,
        action,
    )
    .await?;
    if records {
        mark_committed();
    }
    let identities = match &pool {
        Some(pool) => match ferryx_hub::supervisor::identities(pool).await {
            Ok(rows) => json!(rows),
            Err(error) => {
                tracing::warn!(%error, "supervisor engine view could not read the supervisor identities");
                Value::Null
            }
        },
        None => Value::Null,
    };
    let actions = supervisor_snapshot(state)
        .await
        .get("actions")
        .cloned()
        .unwrap_or_else(|| json!([]));
    if let Some(fields) = view.as_object_mut() {
        fields.insert("actions".into(), actions);
        fields.insert("hubOpen".into(), json!(hub_open));
        fields.insert("supervisorIdentities".into(), identities);
    }
    admitted_is_hosted();
    Ok(view)
}

/// The hub pool and its owner principal for the shared supervisor service, or
/// SUPERVISOR_UNAVAILABLE (503) when this daemon has no open hub. The owner is the
/// installation's one supervisor identity: callers here are the owner's own processes or
/// devices the gateway already authorized, never a body-supplied actor.
pub async fn supervisor_service(
    state: &RemoteGatewayState,
) -> Result<
    (
        ferryx_hub::goals::SqlitePool,
        Option<String>,
        Option<Arc<dyn AgentControl>>,
    ),
    ferryx_hub::supervisor::request::RequestFailure,
> {
    use ferryx_hub::supervisor::request::RequestFailure;
    ensure_open().await;
    // A standby never serves supervisor state: requests, conversation, memory and pause go
    // to the holder, named in the refusal (409 SUPERVISOR_STANDBY). Checked first, so the
    // routes' test hub below answers the same refusal on standby.
    if let Some(refusal) = standby_refusal() {
        return Err(refusal);
    }
    #[cfg(any(test, feature = "test-support"))]
    let test_hub = super::supervisor_ext(state).test_hub.read().clone();
    #[cfg(any(test, feature = "test-support"))]
    if let Some((pool, owner)) = test_hub {
        return Ok((pool, Some(owner), None));
    }
    let _ = state;
    let Some((hub, _)) = supervisor_view() else {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the supervisor hub is not open in this daemon",
        ));
    };
    let owner = ferryx_hub::supervisor::admission::installation_owner(&hub.pool)
        .await
        .ok();
    // Callers pair this pool with the installed engine and its memory, which are the next
    // bot's once this one is switched away.
    if !admitted_is_hosted() {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the supervisor hub is not open in this daemon",
        ));
    }
    Ok((hub.pool.clone(), owner, Some(Arc::clone(&hub.control))))
}

/// Serves one supervisor request envelope through the hub's shared service, the same one MCP
/// `supervisor.request` uses. A mutation tells the Supervisor views to refetch.
pub async fn supervisor_request(
    state: &RemoteGatewayState,
    caller: SupervisorCaller,
    envelope: Value,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::{self, RequestContext, RequestFailure};
    // A core turn's tool call: its own credential names the scope and turn, so it goes to the
    // work handlers the hub generation installed, never to the owner-authority service.
    if let Some(call) = envelope.get(ferryx_hub::supervisor::core_tools::ENVELOPE_KEY) {
        if !caller.is_local() {
            return Err(RequestFailure::new(
                "FORBIDDEN",
                "core tool calls are served on this computer only",
            ));
        }
        let answer = ferryx_hub::supervisor::core_tools::hub()
            .dispatch(call)
            .await?;
        if answer.mutated {
            mark_committed();
            crate::remote::server::agent_control_service::publish_supervisor_changed(
                state,
                json!({ "supervisorRequest": "workTool" }),
            );
        }
        return Ok(answer.value);
    }
    // A malformed envelope is refused before the hub is even consulted.
    let orchestration = envelope["action"] == orchestration::ORCHESTRATION_ACTION;
    if orchestration {
        orchestration::admit(&caller, &envelope)?;
    } else {
        request::parse_envelope(envelope.clone())?;
    }
    // On standby the owner's CLI/MCP request runs on the holder over the paired channel; a
    // phone is answered 409 with the holder instead, so it switches to it.
    if let (Some(holder), true) = (current_holder(), caller.is_local()) {
        let hosts = holder_link::DaemonPairedHosts(DaemonClient::new());
        return holder_link::LINK
            .forward(
                &holder,
                &hosts,
                &holder_link::AccountService,
                crate::paired_host::client::Operation::SupervisorRequest { envelope },
            )
            .await;
    }
    let (pool, owner, control) = supervisor_service(state).await?;
    let owner = owner.ok_or_else(|| {
        RequestFailure::new(
            "UNAUTHORIZED",
            "this installation has no single supervisor owner",
        )
    })?;
    if orchestration {
        return orchestration::serve(state, &pool, &envelope).await;
    }
    let context = RequestContext {
        principal: owner,
        adapter: caller.adapter(),
        channel_binding_id: None,
        control,
        memory: Some(ferryx_hub::supervisor::memory::HubMemory::shared(
            pool.clone(),
        )),
        runtime: generation_runtime(),
    };
    let writes = request_writes(&envelope);
    let answer = request::handle(&pool, &context, envelope).await?;
    if writes {
        mark_committed();
    }
    let mut payload =
        json!({ "supervisorRequest": answer.get("action").cloned().unwrap_or(Value::Null) });
    if let (Some(fields), Some(goal)) = (payload.as_object_mut(), answer.get("goalId")) {
        fields.insert("goalId".into(), goal.clone());
    }
    if let (Some(fields), Some(by)) = (payload.as_object_mut(), caller.by()) {
        fields.insert("by".into(), json!(by));
    }
    crate::remote::server::agent_control_service::publish_supervisor_changed(state, payload);
    Ok(answer)
}

/// The owner-message provenance of one project after a cursor.
pub async fn supervisor_conversation(
    state: &RemoteGatewayState,
    caller: SupervisorCaller,
    project_id: &str,
    after: i64,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::{self, RequestContext, RequestFailure};
    let (pool, owner, _) = supervisor_service(state).await?;
    let owner = owner.ok_or_else(|| {
        RequestFailure::new(
            "UNAUTHORIZED",
            "this installation has no single supervisor owner",
        )
    })?;
    let context = RequestContext {
        principal: owner,
        adapter: caller.adapter(),
        channel_binding_id: None,
        control: None,
        memory: None,
        runtime: generation_runtime(),
    };
    let page = request::conversation(&pool, &context, project_id, after).await;
    admitted_is_hosted();
    page
}

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorConverseV1`.
pub const SUPERVISOR_CONVERSE_CAPABILITY: &str = "supervisorConverseV1";

/// The supervisor conversation the app channel talks to for one request: the installed core.
pub fn app_conversation(
    state: &RemoteGatewayState,
    pool: &ferryx_hub::goals::SqlitePool,
    input: &ferryx_hub::supervisor::transcript::ConverseInput,
) -> Option<Arc<dyn ferryx_hub::supervisor::transcript::AppConversation>> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(engine) = super::supervisor_ext(state).test_engine.read().clone() {
        return Some(engine);
    }
    let _ = state;
    ferryx_hub::supervisor::core_agent::installed()
        .filter(|_| admitted_is_hosted())
        .map(|core| {
            Arc::new(ferryx_hub::supervisor::transcript::CoreAppTurn {
                core,
                pool: pool.clone(),
                input: input.clone(),
            }) as Arc<dyn ferryx_hub::supervisor::transcript::AppConversation>
        })
}

/// The standing-rule store `supervisor_converse` writes rule changes to: the current hub's,
/// once its autonomy service is installed. Without one a rule change is refused, never faked.
pub fn rule_store(
    state: &RemoteGatewayState,
) -> Option<Arc<dyn ferryx_hub::supervisor::panel_contract::RuleStore>> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(store) = super::supervisor_ext(state).test_rules.read().clone() {
        return Some(store);
    }
    let _ = state;
    panel_autonomy::rule_store()
}

/// One owner message from the panel composer and the supervisor's reply, both stored in the app
/// transcript. Without the engine nothing is stored and the answer is `MHC_NOT_RUNNING`.
/// The reply tells the Supervisor views to refetch, and so does every row stored while the turn
/// runs: the owner's message is announced at once, not after the whole turn.
/// A standby forwards before this is reached; the holder's peer control calls it directly.
pub async fn supervisor_converse(
    state: &RemoteGatewayState,
    caller: SupervisorCaller,
    input: ferryx_hub::supervisor::transcript::ConverseInput,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::{RequestContext, RequestFailure};
    use ferryx_hub::supervisor::transcript;
    let (pool, owner, _) = supervisor_service(state).await?;
    let Some(owner) = owner else {
        return Err(RequestFailure::new(
            "UNAUTHORIZED",
            "this installation has no single supervisor owner",
        ));
    };
    let Some(engine) = app_conversation(state, &pool, &input) else {
        return Err(RequestFailure::new(
            "MHC_NOT_RUNNING",
            "no supervisor core is running in this daemon; nothing was stored",
        ));
    };
    let rules = rule_store(state);
    // A fresh owner turn teaches the owner's memory through the engine, off the reply's path.
    // The surface is the caller's: the desktop app for a local caller, the phone for a remote one.
    let learning = RequestContext {
        principal: owner,
        adapter: caller.adapter(),
        channel_binding_id: None,
        control: None,
        memory: Some(ferryx_hub::supervisor::memory::HubMemory::shared(
            pool.clone(),
        )),
        runtime: generation_runtime(),
    };
    let announce = || {
        // Announced once a row is stored.
        mark_committed();
        let mut payload = json!({ "supervisorConverse": input.request_id });
        if let (Some(fields), Some(by)) = (payload.as_object_mut(), caller.by()) {
            fields.insert("by".into(), json!(by));
        }
        crate::remote::server::agent_control_service::publish_supervisor_changed(state, payload);
    };
    let ctx = transcript::Converse {
        pool: &pool,
        engine: engine.as_ref(),
        // The obligation this turn opens carries the surface the request came from, so a phone
        // turn is not recorded (and re-armed on restart) as the app's.
        adapter: caller.adapter(),
        rules: rules.as_deref(),
        flights: &super::supervisor_ext(state).flights,
        now: &transcript::now_ms,
        changed: &announce,
        learning: Some(&learning),
    };
    transcript::converse(&ctx, &input).await
}

/// One page of the app transcript after `cursor` (a message id; 0 starts from the beginning).
pub async fn supervisor_transcript(
    state: &RemoteGatewayState,
    cursor: i64,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    let (pool, _, _) = supervisor_service(state).await?;
    let page = ferryx_hub::supervisor::transcript::page(
        &pool,
        cursor,
        ferryx_hub::supervisor::transcript::PAGE_LIMIT,
    )
    .await;
    admitted_is_hosted();
    page
}

/// The owner's memory receipts with their provenance, read from the hub's store without any
/// engine. A closed hub is SUPERVISOR_UNAVAILABLE.
pub async fn supervisor_memory(
    state: &RemoteGatewayState,
    caller: SupervisorCaller,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::{self, RequestContext, RequestFailure};
    let (pool, owner, _) = supervisor_service(state).await?;
    let owner = owner.ok_or_else(|| {
        RequestFailure::new(
            "UNAUTHORIZED",
            "this installation has no single supervisor owner",
        )
    })?;
    let context = RequestContext {
        principal: owner,
        adapter: caller.adapter(),
        channel_binding_id: None,
        control: None,
        memory: Some(ferryx_hub::supervisor::memory::HubMemory::shared(
            pool.clone(),
        )),
        runtime: generation_runtime(),
    };
    let receipts = request::memory_receipts(&pool, &context).await;
    admitted_is_hosted();
    receipts
}

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorReadV1`.
pub const SUPERVISOR_READ_CAPABILITY: &str = "supervisorReadV1";

/// Lifecycle storage on this daemon's own hub only (never forwards). Used by remote
/// endpoints (`POST /api/v1/supervisor/lane-lifecycle`, `GET /api/v1/workspace/sidebar`) so a
/// forwarded request never loops back out of a standby.
///
/// A successful write (`apply`, `order`, `pin-tabs`, `identities`) publishes the fresh model as
/// `panel.lanes`, so every desktop sees it at once instead of at the next PR sync pass: the
/// holder's own desktop through the panel relay, owner peers over the machine events socket, and
/// a standby's desktop through its holder events relay. A stale (409) or refused write changed
/// nothing and publishes nothing.
pub async fn lane_lifecycle_local(
    operation: &str,
    body: Value,
) -> Result<(u16, Value), ferryx_hub::supervisor::request::RequestFailure> {
    ensure_open().await;
    if let Some(refusal) = standby_refusal() {
        return Err(refusal);
    }
    let Some((hub, _)) = supervisor_view() else {
        return Err(ferryx_hub::supervisor::request::RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the supervisor hub is not open in this daemon",
        ));
    };
    lane_lifecycle_on(&hub, operation, body).await
}

/// The lane lifecycle model for a background read, which never opens a hub: the holder's on a
/// standby, else the open hub's. `None` when this machine's hub is parked or was never opened.
/// A boot or surface open in progress is waited for, so callers bound this with a timeout.
pub async fn lane_model_without_opening(
) -> Result<Option<(u16, Value)>, ferryx_hub::supervisor::request::RequestFailure> {
    if current_holder().is_some() {
        return lane_lifecycle("read", Value::Null).await.map(Some);
    }
    drop(HUB_TRANSITION.lock().await);
    let Some((hub, _)) = supervisor_view() else {
        return Ok(None);
    };
    lane_lifecycle_on(&hub, "read", Value::Null)
        .await
        .map(Some)
}

async fn lane_lifecycle_on(
    hub: &ferryx_hub::Hub,
    operation: &str,
    body: Value,
) -> Result<(u16, Value), ferryx_hub::supervisor::request::RequestFailure> {
    let answer =
        ferryx_hub::lanes::lifecycle_api::desktop_request(hub.pool.clone(), operation, body).await;
    let written = answer.0 == 200 && lifecycle_writes(operation);
    if written {
        mark_committed();
    }
    if written && operation != "import" {
        let now = ferryx_hub::lanes::lifecycle::now();
        match ferryx_hub::lanes::lifecycle::model(&hub.pool, &now).await {
            Ok(model) => publish_panel_lanes(&model),
            Err(error) => tracing::warn!(%error, "lane lifecycle publication failed"),
        }
    }
    Ok(answer)
}

pub async fn forward_lane_lifecycle_with(
    link: &holder_link::HolderLink,
    holder: &holder_link::Holder,
    hosts: &dyn holder_link::PairedHosts,
    account: &dyn holder_link::AccountGrants,
    operation: &str,
    body: Value,
) -> Result<(u16, Value), ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::RequestFailure;
    let mut body = body;
    if let Some(obj) = body.as_object_mut() {
        obj.entry("supervisorId".to_owned())
            .or_insert_with(|| Value::String(super::hosted_bot_or_default().as_str().to_owned()));
    }
    let envelope = link
        .forward(
            holder,
            hosts,
            account,
            crate::paired_host::client::Operation::LaneLifecycle {
                operation: operation.to_owned(),
                body,
            },
        )
        .await?;
    let Some(status) = envelope
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
    else {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "invalid lane lifecycle response from supervisor holder",
        ));
    };
    let Some(value) = envelope.get("value").cloned() else {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "invalid lane lifecycle response from supervisor holder",
        ));
    };
    Ok((status, value))
}

/// Lifecycle storage belongs to the hub holding the supervisor lease. On standby this forwards
/// over the paired-host channel to the holder (never touching a stale local database); when no
/// holder is paired or reachable, it returns `SUPERVISOR_STANDBY` or `SUPERVISOR_UNAVAILABLE`.
pub async fn lane_lifecycle(
    operation: &str,
    body: Value,
) -> Result<(u16, Value), ferryx_hub::supervisor::request::RequestFailure> {
    if let Some(holder) = current_holder() {
        let Some(hosts) = crate::supervisor_move::installed_hosts() else {
            return Err(ferryx_hub::holder::standby_failure(
                holder.machine_id.as_deref(),
                holder.label.as_deref(),
            ));
        };
        return forward_lane_lifecycle_with(
            &holder_link::LINK,
            &holder,
            &holder_link::ServicePairedHosts(hosts),
            &holder_link::AccountService,
            operation,
            body,
        )
        .await;
    }
    lane_lifecycle_local(operation, body).await
}

/// The desktop's read of the unified supervisor besides the snapshot: the same conversation
/// page and memory view the remote `GET /api/v1/supervisor/{conversation,memory}` routes serve.
pub async fn supervisor_read(
    state: &Arc<RemoteGatewayState>,
    request: crate::daemon::protocol::SupervisorReadAction,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    supervisor_read_local(state, SupervisorCaller::Desktop, request).await
}

/// [`supervisor_read`] for the daemon's connection loop, in a task of its own under the request's
/// admission. The loop's poll frame is already about 1.4 MB in an unoptimized build and the panel is
/// the deepest read, so polled on top of that frame it overflowed a 2 MB stack and took the process
/// down. The task ends with the request.
pub fn supervisor_read_apart(
    state: &Arc<RemoteGatewayState>,
    request: crate::daemon::protocol::SupervisorReadAction,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<Value, ferryx_hub::supervisor::request::RequestFailure>,
            > + Send,
    >,
> {
    use ferryx_hub::supervisor::request::RequestFailure;
    let state = Arc::clone(state);
    let bot = admitted_bot();
    Box::pin(async move {
        let mut task = tokio::task::JoinSet::new();
        task.spawn(ferryx_foundation::task::boxed(with_admitted(
            bot,
            async move { supervisor_read(&state, request).await },
        )));
        match task.join_next().await {
            Some(Ok((answer, None))) => answer,
            Some(Ok((_, Some(refusal)))) => Err(refusal),
            Some(Err(error)) => Err(RequestFailure::new("INTERNAL", error.to_string())),
            None => Err(RequestFailure::new("INTERNAL", "the read did not run")),
        }
    })
}

/// [`supervisor_read`] on this daemon only (never forwards), as `caller`: the conversation and
/// memory views are attributed to its surface. A standby's `supervisor/peer/read` lands here.
pub async fn supervisor_read_local(
    state: &Arc<RemoteGatewayState>,
    caller: SupervisorCaller,
    request: crate::daemon::protocol::SupervisorReadAction,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use crate::daemon::protocol::SupervisorReadAction;
    let read = match request {
        SupervisorReadAction::Conversation { project_id, after } => {
            supervisor_conversation(state, caller, &project_id, after.unwrap_or(0)).await
        }
        SupervisorReadAction::Memory => supervisor_memory(state, caller).await,
        SupervisorReadAction::Transcript { cursor } => {
            supervisor_transcript(state, cursor.unwrap_or(0)).await
        }
        SupervisorReadAction::Snapshot => Ok(supervisor_snapshot(state).await),
        SupervisorReadAction::Panel => Ok(json!(supervisor_panel(state).await)),
        SupervisorReadAction::Prs => Ok(json!(supervisor_prs()
            .unwrap_or(ferryx_hub::supervisor::pr_lane::PrLane {
                prs: Vec::new(),
                outage: None,
                refreshed_at_ms: 0,
            })
            .feed())),
        SupervisorReadAction::Fleet => {
            Ok(json!({ "sessions": panel_autonomy::fleet_sessions(state).await }))
        }
        SupervisorReadAction::Role => Ok(supervisor_role().await),
    };
    admitted_is_hosted();
    read
}
