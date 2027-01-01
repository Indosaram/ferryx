//! The one supervisor request service every adapter calls: MCP `supervisor.request`, the
//! daemon's `SupervisorRequestV1` (desktop IPC and `ferryx-cli supervisor request`) and the
//! remote `/api/v1/supervisor/*` routes.
//!
//! The envelope is `{requestId, projectId?, goalId?, expectedRevision?, action, payload}`.
//! Typed payloads deny unknown fields. Actor, host grant and channel binding come from the
//! adapter ([`RequestContext`]), never from the body. Every refusal is a [`RequestFailure`]
//! with a stable code and an HTTP status: 400 invalid, 403 unauthorized, 404 unknown scope,
//! 409 revision/ownership conflict, 503 capability/engine unavailable. A malformed envelope
//! or payload is refused before anything is read or written.
//!
//! Goal actions (`correct`, `pause`, `resume`, `cancel`, `approve`, `resolve_delivery`,
//! `depend`) need `goalId` and `expectedRevision`, and the caller has to own the goal. Each is
//! one command of the work store (`ferryx_hub_work`), which commits it with everything it
//! changes or writes nothing (a 409). A pause holds the goal and asks its live worker to stop; a
//! resume lifts it. A cancel ends the goal and its open parts together. `approve` releases the
//! holds it may under the grant the goal already has, never a wider one, and switches a
//! supervised goal to `full` (reported as `modeChanged`). `resolve_delivery` is the owner's
//! answer to a `delivery_uncertain` goal. `depend` checks the revision inside the wait's
//! transaction.
use std::sync::Arc;

use ferryx_hub_work::store::{apply_in, load, open_blocks, Applied, Context, StoreError};
use ferryx_hub_work::{BlockKind, BlockRef, Command, Phase, Refusal, RequestId, SendResolution};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::admission::{
    self, ActorContext, AdmissionError, AdoptSession, AdoptWork, OwnerChoices, SubmitWork,
};
use super::dispatcher::TURN_LIMIT;
use super::memory::{ForgetPayload, TeachPayload};
use super::plan_parts::{self, PlanError};
use super::wakes::{self, DependencyError};
use super::{
    goal_of, identity_of, waits_of, ChannelProvider, OperationClass, RunState, SupervisorError,
    SupervisorGoal, SupervisorRuntime, WaitState, WaitTarget,
};
use crate::agent_control::{AgentControl, AgentOp, LOCAL_HOST_ID};
use crate::goals::contract::{self, RequirementSpec};
use crate::goals::types::GoalMode;
use crate::storage::WriteTx;
use crate::supervisor::memory::OwnerMemory;

pub use super::memory::MEMORY_UNAVAILABLE;
/// `state_detail` prefix of an owner pause.
pub const OWNER_PAUSED: &str = "OWNER_PAUSED";
/// `state_detail` prefix of an owner cancel.
pub const OWNER_CANCELLED: &str = "OWNER_CANCELLED";
/// `state_detail` prefix of an owner approval releasing a hold.
pub const OWNER_APPROVED: &str = "OWNER_APPROVED";
/// `state_detail` prefix after the owner confirmed an uncertain instruction reached the worker.
pub const OWNER_CONFIRMED_DELIVERED: &str = "OWNER_CONFIRMED_DELIVERED";
/// `state_detail` prefix after the owner confirmed an uncertain instruction was not typed.
pub const OWNER_CONFIRMED_NOT_DELIVERED: &str = "OWNER_CONFIRMED_NOT_DELIVERED";
/// `state_detail` prefix of a goal whose worker ended on a question and the owner's correction
/// answered it: the goal is `ready` again and the answer goes to the worker.
pub const OWNER_ANSWERED: &str = "OWNER_ANSWERED";
/// `state_detail` prefix of a goal a resume held because nothing could follow without the
/// owner (no unsent instruction, no settled run to verify).
pub const OWNER_DECISION_NEEDED: &str = "OWNER_DECISION_NEEDED";
/// An approve of a goal with nothing it can release (409; nothing changes).
pub const NOTHING_TO_RELEASE: &str = "NOTHING_TO_RELEASE";
/// An approve of a goal whose next instruction no longer fits in one send (409).
pub const INSTRUCTION_TOO_LONG: &str = "INSTRUCTION_TOO_LONG";

/// Longest correction or teach text.
const MAX_TEXT_CHARS: usize = 64_000;

pub use crate::request_failure::{status_for_code, Action, ErrorAction, RequestFailure};

impl From<AdmissionError> for RequestFailure {
    fn from(error: AdmissionError) -> Self {
        RequestFailure::new(error.code(), error.to_string())
    }
}

impl From<DependencyError> for RequestFailure {
    fn from(error: DependencyError) -> Self {
        let mut failure = RequestFailure::new(error.code(), error.to_string());
        failure.status = error.http_status();
        failure
    }
}

/// Who asks and through which channel, as the authenticated adapter established it.
#[derive(Clone)]
pub struct RequestContext {
    /// The verified owner principal of the caller.
    pub principal: String,
    pub adapter: ChannelProvider,
    pub channel_binding_id: Option<String>,
    /// Agent control for stopping a cancelled goal's live run. `None` in processes that never
    /// transmit (the MCP server).
    pub control: Option<Arc<dyn AgentControl>>,
    /// The retained mhc supervisor's native owner memory, when this process runs one.
    pub memory: Option<Arc<dyn OwnerMemory>>,
    /// The hub generation the request is served in (a runtime nothing listens to in a process
    /// without one): its writes wake that generation's dispatcher and scheduler, and its owner
    /// holds revoke claimed sends in that generation's typing fence.
    pub runtime: Arc<SupervisorRuntime>,
}

/// The request envelope. Unknown fields (an `actor`, say) are refused.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Envelope {
    pub request_id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub goal_id: Option<String>,
    #[serde(default)]
    pub expected_revision: Option<i64>,
    pub action: String,
    pub payload: Value,
}

// `Action` is defined in `ferryx_hub_proto::supervisor` and re-exported above.

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitPayload {
    request: String,
    work: SubmitWork,
    /// Repository identity of the work's project, sent by an archived goal's adoption
    /// (`crate::adoption`): the holder files the goal under its own project for it.
    #[serde(default, rename = "repoIdentity")]
    repo_identity: Option<String>,
    /// Splits the work into parts done by separate workers ([`super::plan_parts`]); the work
    /// itself becomes the parent that checks the combined result.
    #[serde(default)]
    parts: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessagePayload {
    text: String,
    #[serde(default)]
    work: Option<SubmitWork>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReasonPayload {
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyPayload {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CorrectPayload {
    /// The owner's correction, verbatim.
    text: String,
    /// Replaces the goal's requirements when given.
    #[serde(default)]
    requirements: Option<Vec<RequirementSpec>>,
    /// Keys of a plan's parts. The correction then reaches only those, not the goal itself.
    #[serde(default)]
    parts: Vec<String>,
}

/// The owner's answer to an uncertain delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    /// The worker got the instruction: its run is graded, nothing is sent again.
    Delivered,
    /// The instruction was never typed: it goes out again as a new dispatch.
    NotDelivered,
}

impl DeliveryOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::NotDelivered => "not_delivered",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ResolveDeliveryPayload {
    outcome: DeliveryOutcome,
    /// The uncertain send the answer is about, as the goal view names it. Older clients leave
    /// it out.
    #[serde(default)]
    uncertain_request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DependPayload {
    #[serde(default)]
    child_goal_id: Option<String>,
    #[serde(default)]
    event_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct LessonPayload {
    lesson_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReportRulePayload {
    rule_id: String,
}

fn payload<T: for<'de> Deserialize<'de>>(value: &Value) -> Result<T, RequestFailure> {
    serde_json::from_value(value.clone()).map_err(RequestFailure::invalid)
}

fn require_text(label: &str, text: &str) -> Result<(), RequestFailure> {
    if text.trim().is_empty() {
        return Err(RequestFailure::invalid(format!("{label} is required")));
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(RequestFailure::invalid(format!(
            "{label} exceeds {MAX_TEXT_CHARS} characters"
        )));
    }
    Ok(())
}

/// Parses an envelope from raw JSON. Nothing is read or written.
pub fn parse_envelope(value: Value) -> Result<(Envelope, Action), RequestFailure> {
    let envelope: Envelope = serde_json::from_value(value).map_err(RequestFailure::invalid)?;
    let id = envelope.request_id.as_str();
    if id.trim().is_empty()
        || id.trim() != id
        || id.chars().count() > 256
        || id.chars().any(char::is_control)
    {
        return Err(RequestFailure::invalid(
            "requestId must be 1-256 printable characters",
        ));
    }
    let action = Action::parse(&envelope.action)
        .ok_or_else(|| RequestFailure::invalid(format!("unknown action {}", envelope.action)))?;
    if action.targets_goal() {
        if envelope.goal_id.is_none() || envelope.expected_revision.is_none() {
            return Err(RequestFailure::invalid(format!(
                "{} needs goalId and expectedRevision",
                envelope.action
            )));
        }
    } else if envelope.goal_id.is_some() || envelope.expected_revision.is_some() {
        return Err(RequestFailure::invalid(format!(
            "{} does not take goalId or expectedRevision",
            envelope.action
        )));
    }
    Ok((envelope, action))
}

/// Serves one request envelope. Every payload is validated before any read or write.
pub async fn handle(
    pool: &SqlitePool,
    context: &RequestContext,
    value: Value,
) -> Result<Value, RequestFailure> {
    let (envelope, action) = parse_envelope(value)?;
    match action {
        Action::Message | Action::Submit | Action::Adopt => {
            let mut answer = admit(pool, context, &envelope, action).await?;
            learn(pool, context, &envelope, action, &mut answer);
            Ok(answer)
        }
        Action::Teach => {
            let teach: TeachPayload = payload(&envelope.payload)?;
            require_text("text", &teach.text)?;
            if let Some(receipt) = &teach.replaces {
                require_text("replaces", receipt)?;
            }
            super::memory::teach(
                pool,
                context,
                &envelope.request_id,
                envelope.project_id.as_deref(),
                &teach,
            )
            .await
        }
        Action::Forget => {
            let forget: ForgetPayload = payload(&envelope.payload)?;
            require_text("memoryId", &forget.memory_id)?;
            if envelope.project_id.is_some() {
                return Err(RequestFailure::invalid(
                    "forget names a receipt, not a project",
                ));
            }
            super::memory::forget(pool, context, &envelope.request_id, &forget).await
        }
        Action::Correct
        | Action::Pause
        | Action::Resume
        | Action::Cancel
        | Action::Approve
        | Action::Retry
        | Action::ResolveDelivery
        | Action::Depend => {
            let mut answer = goal_action(pool, context, &envelope, action).await?;
            learn(pool, context, &envelope, action, &mut answer);
            Ok(answer)
        }
        Action::LessonsList => {
            let _: EmptyPayload = payload(&envelope.payload)?;
            let project_id = envelope
                .project_id
                .as_deref()
                .ok_or_else(|| RequestFailure::invalid("lessons_list needs projectId"))?;
            owned_project(pool, context, project_id).await?;
            let lessons = super::lessons::list(pool, project_id).await?;
            Ok(json!({"projectId": project_id, "lessons": lessons}))
        }
        Action::LessonRetire | Action::LessonPin => {
            let target: LessonPayload = payload(&envelope.payload)?;
            require_text("lessonId", &target.lesson_id)?;
            if envelope.project_id.is_some() {
                return Err(RequestFailure::invalid(
                    "a lesson action names a lesson, not a project",
                ));
            }
            let lesson = super::lessons::get(pool, &target.lesson_id)
                .await?
                .ok_or_else(|| {
                    RequestFailure::new(
                        "NOT_FOUND",
                        format!("lesson {} not found", target.lesson_id),
                    )
                })?;
            owned_project(pool, context, &lesson.project).await?;
            let changed = if action == Action::LessonRetire {
                super::lessons::retire(pool, &lesson.id).await?
            } else {
                super::lessons::pin(pool, &lesson.id).await?
            };
            let lesson = super::lessons::get(pool, &lesson.id).await?;
            Ok(json!({"changed": changed, "lesson": lesson}))
        }
        Action::ReportRulesList => {
            let _: EmptyPayload = payload(&envelope.payload)?;
            refuse_project(&envelope)?;
            owner_identity(pool, context).await?;
            report_rules_active(pool).await
        }
        Action::ReportRuleClose => {
            let target: ReportRulePayload = payload(&envelope.payload)?;
            require_text("ruleId", &target.rule_id)?;
            refuse_project(&envelope)?;
            owner_identity(pool, context).await?;
            report_rule_close(pool, &target.rule_id).await
        }
    }
}

/// Owner report rules are owner-wide, never a project's.
fn refuse_project(envelope: &Envelope) -> Result<(), RequestFailure> {
    if envelope.project_id.is_some() {
        return Err(RequestFailure::invalid(format!(
            "{} does not take projectId",
            envelope.action
        )));
    }
    Ok(())
}

/// The caller's project: 404 when unknown, 403 when another owner's.
async fn owned_project(
    pool: &SqlitePool,
    context: &RequestContext,
    project_id: &str,
) -> Result<(), RequestFailure> {
    let identity = owner_identity(pool, context).await?;
    let owner: Option<String> =
        sqlx::query_scalar("SELECT supervisor_id FROM supervisor_projects WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    match owner {
        None => Err(RequestFailure::new(
            "NOT_FOUND",
            format!("project {project_id} not found"),
        )),
        Some(owner) if owner != identity.supervisor_id => Err(RequestFailure::new(
            "FORBIDDEN",
            format!("project {project_id} belongs to another owner"),
        )),
        Some(_) => Ok(()),
    }
}

/// One `owner_report_rules` row as the request service reports it.
type ReportRuleRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    String,
);

/// The active owner report rules (not closed), newest first.
async fn report_rules_active(pool: &SqlitePool) -> Result<Value, RequestFailure> {
    let rows: Vec<ReportRuleRow> = sqlx::query_as(
        "SELECT id, source, sender_key, topic_key, pattern, effect, owner_words,
                origin_alert_ref, created_at
         FROM owner_report_rules WHERE closed_at IS NULL ORDER BY created_at DESC, id",
    )
    .fetch_all(pool)
    .await?;
    let rules: Vec<Value> = rows
        .into_iter()
        .map(
            |(id, source, sender_key, topic_key, pattern, effect, words, alert, at)| {
                json!({"id": id, "source": source, "senderKey": sender_key,
                    "topicKey": topic_key, "pattern": pattern, "effect": effect,
                    "ownerWords": words, "originAlertRef": alert, "createdAt": at})
            },
        )
        .collect();
    Ok(json!({"rules": rules}))
}

/// Closes one owner report rule (`closed_at`); the row is kept. `closed` is false when the
/// rule already was closed; an unknown rule is 404.
async fn report_rule_close(pool: &SqlitePool, rule_id: &str) -> Result<Value, RequestFailure> {
    let closed = sqlx::query(
        "UPDATE owner_report_rules SET closed_at = ? WHERE id = ? AND closed_at IS NULL",
    )
    .bind(crate::storage::now_rfc3339())
    .bind(rule_id)
    .execute(pool)
    .await?
    .rows_affected()
        > 0;
    if !closed {
        let known: Option<String> =
            sqlx::query_scalar("SELECT id FROM owner_report_rules WHERE id = ?")
                .bind(rule_id)
                .fetch_optional(pool)
                .await?;
        if known.is_none() {
            return Err(RequestFailure::new(
                "NOT_FOUND",
                format!("report rule {rule_id} not found"),
            ));
        }
    }
    Ok(json!({"ruleId": rule_id, "closed": closed}))
}

/// The owner-authored text of an accepted request, when it is one the owner writes in words:
/// a message, a submitted request or a correction. An adoption, a control action or a
/// dependency carries none.
fn owner_words(envelope: &Envelope, action: Action) -> Option<String> {
    let field = match action {
        Action::Message | Action::Correct => "text",
        Action::Submit => "request",
        _ => return None,
    };
    envelope
        .payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Owner learning of an accepted request's words, reported on its answer as `learning`.
fn learn(
    pool: &SqlitePool,
    context: &RequestContext,
    envelope: &Envelope,
    action: Action,
    answer: &mut Value,
) {
    let Some(text) = owner_words(envelope, action) else {
        return;
    };
    // A replayed request is the same source: the engine and the provenance row dedupe it.
    let learning = super::memory::learn_in_background(
        pool,
        context,
        &envelope.request_id,
        envelope.project_id.as_deref(),
        &text,
    );
    if let Some(fields) = answer.as_object_mut() {
        fields.insert("learning".into(), learning);
    }
}

/// Fills a work proposal's project from the envelope; a contradiction is refused.
fn with_project(
    proposed: &mut Option<String>,
    envelope: Option<&str>,
) -> Result<(), RequestFailure> {
    match (proposed.as_deref(), envelope) {
        (Some(work), Some(envelope)) if work != envelope => Err(RequestFailure::invalid(format!(
            "projectId {envelope} contradicts the work's projectId {work}"
        ))),
        (None, Some(envelope)) => {
            *proposed = Some(envelope.to_owned());
            Ok(())
        }
        _ => Ok(()),
    }
}

async fn admit(
    pool: &SqlitePool,
    context: &RequestContext,
    envelope: &Envelope,
    action: Action,
) -> Result<Value, RequestFailure> {
    // An archived goal's adoption (`archived:<supervisor>:<goal>`) is one source whichever
    // adapter re-sends it: the first adapter's dedupe row answers every replay.
    let mut adapter = context.adapter;
    if crate::archive::parse_archived_source(&envelope.request_id).is_some() {
        let earlier: Option<String> = sqlx::query_scalar(
            "SELECT source_adapter FROM supervisor_requests WHERE source_message_id = ? LIMIT 1",
        )
        .bind(&envelope.request_id)
        .fetch_optional(pool)
        .await?;
        if let Some(earlier) = earlier {
            adapter = earlier.parse::<ChannelProvider>()?;
        }
    }
    let actor = |source_body: String| ActorContext {
        principal: context.principal.clone(),
        source_adapter: adapter,
        source_message_id: envelope.request_id.clone(),
        source_body,
        original_body: None,
        channel_binding_id: context.channel_binding_id.clone(),
        choices: OwnerChoices::default(),
    };
    let project = envelope.project_id.as_deref();
    let outcome = match action {
        Action::Submit => {
            let mut submit: SubmitPayload = payload(&envelope.payload)?;
            with_project(&mut submit.work.project_id, project)?;
            let repo = submit.repo_identity.clone();
            if let (true, Some(repo)) = (submit.work.project_id.is_none(), repo) {
                let identity = owner_identity(pool, context).await?;
                submit.work.project_id = sqlx::query_scalar(
                    "SELECT project_id FROM supervisor_projects
                     WHERE supervisor_id = ? AND repo_identity = ?",
                )
                .bind(&identity.supervisor_id)
                .bind(repo)
                .fetch_optional(pool)
                .await?;
            }
            let actor = actor(submit.request);
            if submit.parts.is_empty() {
                admission::submit_work(pool, &context.runtime, &actor, &submit.work).await?
            } else {
                let parts = plan_parts::parse_parts(&submit.parts)
                    .map_err(|refusal| AdmissionError::from(PlanError::from(refusal)))?;
                admission::submit_turn_plan(
                    pool,
                    &context.runtime,
                    &actor,
                    &submit.work,
                    &parts,
                    admission::TurnSubmit::default(),
                )
                .await?
            }
        }
        Action::Message => {
            let mut message: MessagePayload = payload(&envelope.payload)?;
            if let Some(work) = message.work.as_mut() {
                with_project(&mut work.project_id, project)?;
            }
            // Not an engine turn: a caller here sends `correct` itself, so its follow-up is
            // admitted as it asks.
            admission::handle_message(
                pool,
                &context.runtime,
                &actor(message.text),
                message.work.as_ref(),
                false,
            )
            .await?
        }
        // One owner action adopts one old channel session (`sessionKey`) or one old lane
        // (`laneKey`) as one new goal contract.
        _ if envelope.payload.get("sessionKey").is_some() => {
            let mut adopt: AdoptSession = payload(&envelope.payload)?;
            with_project(&mut adopt.project_id, project)?;
            let body = format!("adopt session {}", adopt.session_key);
            admission::adopt_session(pool, &context.runtime, &actor(body), &adopt).await?
        }
        _ => {
            let mut adopt: AdoptWork = payload(&envelope.payload)?;
            with_project(&mut adopt.project_id, project)?;
            // A legacy lane left with the id of a pane that is gone is detached, not live: the
            // pane is probed and a dead one cleared, so the adoption below can take the lane. A
            // live pane stays and the adoption refuses it (LEGACY_LANE_LIVE).
            if let Some(control) = &context.control {
                let probe = crate::lanes::reconcile::AgentControlProbe(Arc::clone(control));
                crate::lanes::reconcile::detach_dead_pane(pool, &adopt.lane_key, &probe)
                    .await
                    .map_err(|error| RequestFailure::new("INTERNAL", error.to_string()))?;
            }
            let body = format!("adopt {}", adopt.lane_key);
            admission::adopt_work(pool, &context.runtime, &actor(body), &adopt).await?
        }
    };
    serde_json::to_value(&outcome)
        .map_err(|error| RequestFailure::new("INTERNAL", error.to_string()))
}

async fn owner_identity(
    pool: &SqlitePool,
    context: &RequestContext,
) -> Result<super::SupervisorIdentity, RequestFailure> {
    identity_of(pool, &context.principal).await?.ok_or_else(|| {
        RequestFailure::new(
            "UNAUTHORIZED",
            format!("{} is not the supervisor's owner", context.principal),
        )
    })
}

/// The goal, when the caller owns it.
async fn owned_goal(
    pool: &SqlitePool,
    context: &RequestContext,
    goal_id: &str,
    project_id: Option<&str>,
) -> Result<SupervisorGoal, RequestFailure> {
    let identity = owner_identity(pool, context).await?;
    let goal = goal_of(pool, goal_id)
        .await?
        .ok_or_else(|| RequestFailure::new("NOT_FOUND", format!("goal {goal_id} not found")))?;
    if goal.supervisor_id != identity.supervisor_id
        || goal.owner_principal != identity.owner_principal
    {
        return Err(RequestFailure::new(
            "FORBIDDEN",
            format!("goal {goal_id} belongs to another owner"),
        ));
    }
    if project_id.is_some_and(|project| project != goal.project_id) {
        return Err(RequestFailure::invalid(format!(
            "goal {goal_id} is not in project {}",
            project_id.unwrap_or_default()
        )));
    }
    Ok(goal)
}

fn check_revision(goal: &SupervisorGoal, expected: i64) -> Result<(), RequestFailure> {
    if goal.revision == expected {
        return Ok(());
    }
    Err(SupervisorError::RevisionConflict {
        goal_id: goal.goal_id.clone(),
        expected,
        actual: goal.revision,
    }
    .into())
}

/// Validated payload of a goal action, parsed before anything is read.
enum GoalPayload {
    Correct(CorrectPayload),
    Reason(Option<String>),
    Empty,
    Resolve(ResolveDeliveryPayload),
    Depend(WaitTarget),
}

fn goal_payload(action: Action, value: &Value) -> Result<GoalPayload, RequestFailure> {
    Ok(match action {
        Action::Correct => {
            let correct: CorrectPayload = payload(value)?;
            require_text("text", &correct.text)?;
            if let Some(requirements) = &correct.requirements {
                contract::validate(requirements, 1)?;
            }
            GoalPayload::Correct(correct)
        }
        Action::Pause | Action::Cancel => {
            let reason: ReasonPayload = payload(value)?;
            if let Some(text) = &reason.reason {
                require_text("reason", text)?;
            }
            GoalPayload::Reason(reason.reason)
        }
        Action::Resume | Action::Approve | Action::Retry => {
            let _: EmptyPayload = payload(value)?;
            GoalPayload::Empty
        }
        Action::ResolveDelivery => {
            let resolve: ResolveDeliveryPayload = payload(value)?;
            GoalPayload::Resolve(resolve)
        }
        Action::Depend => {
            let depend: DependPayload = payload(value)?;
            GoalPayload::Depend(match (depend.child_goal_id, depend.event_key) {
                (Some(child), None) => WaitTarget::ChildGoal(child),
                (None, Some(key)) => WaitTarget::ExternalEvent(key),
                _ => {
                    return Err(RequestFailure::invalid(
                        "depend needs exactly one of childGoalId or eventKey",
                    ))
                }
            })
        }
        _ => return Err(RequestFailure::invalid("not a goal action")),
    })
}

async fn goal_action(
    pool: &SqlitePool,
    context: &RequestContext,
    envelope: &Envelope,
    action: Action,
) -> Result<Value, RequestFailure> {
    let parsed = goal_payload(action, &envelope.payload)?;
    let goal_id = envelope.goal_id.as_deref().unwrap_or_default();
    let expected = envelope.expected_revision.unwrap_or_default();
    let goal = owned_goal(pool, context, goal_id, envelope.project_id.as_deref()).await?;
    check_revision(&goal, expected)?;
    let by = context.adapter.as_str();
    let mut extra = serde_json::Map::new();
    match parsed {
        GoalPayload::Reason(reason) if action == Action::Pause => {
            if goal.run_state.is_terminal() {
                return Err(SupervisorError::GoalClosed {
                    goal_id: goal_id.to_owned(),
                    state: goal.run_state,
                }
                .into());
            }
            let detail = match reason {
                Some(reason) => format!("{OWNER_PAUSED}: {reason} (by {by})"),
                None => format!("{OWNER_PAUSED}: by {by}"),
            };
            super::hold::confirm(pool, context, &goal).await?;
            extra.insert("hold".into(), json!({"confirmed": true, "detail": detail}));
            let mut parts = Vec::new();
            for part in plan_parts::open_parts(pool, goal_id).await? {
                if part.run_state != RunState::Paused {
                    let held = super::hold::confirm(pool, context, &part).await;
                    parts.push(part_result(&part.goal_id, held));
                }
            }
            insert_parts(&mut extra, parts);
        }
        GoalPayload::Reason(reason) => {
            let detail = match reason {
                Some(reason) => format!("{OWNER_CANCELLED}: {reason} (by {by})"),
                None => format!("{OWNER_CANCELLED}: by {by}"),
            };
            let stop = cancel_goal(
                pool,
                &context.runtime,
                &goal,
                expected,
                &detail,
                context.control.as_ref(),
            )
            .await?;
            extra.insert("workerStop".into(), stop);
        }
        GoalPayload::Empty if action == Action::Resume => {
            let restored = resume(pool, &context.runtime, &goal, expected, by).await?;
            extra.insert("restored".into(), json!(restored));
            let mut parts = Vec::new();
            for part in plan_parts::open_parts(pool, goal_id).await? {
                if part.run_state == RunState::Paused {
                    let resumed = resume(pool, &context.runtime, &part, part.revision, by).await;
                    parts.push(part_result(&part.goal_id, resumed.map(drop)));
                }
            }
            insert_parts(&mut extra, parts);
        }
        GoalPayload::Empty if action == Action::Retry => {
            retry(pool, &context.runtime, &goal, expected, by).await?;
        }
        GoalPayload::Empty => {
            // A plan held as a whole carries one hold; approving the parent releases it for
            // the parts too, in the same transaction.
            let parts: Vec<Value> = plan_parts::open_parts(pool, goal_id)
                .await?
                .into_iter()
                .filter(|part| {
                    part.run_state == RunState::AwaitingOwner
                        && part.state_detail == goal.state_detail
                })
                .map(|part| part_result(&part.goal_id, Ok(())))
                .collect();
            let mode_changed = approve(pool, &context.runtime, &goal, expected, by).await?;
            let grant = admission::goal_grant(pool, goal_id).await?;
            extra.insert("grant".into(), json!(grant));
            extra.insert("modeChanged".into(), json!(mode_changed));
            insert_parts(&mut extra, parts);
        }
        GoalPayload::Resolve(answer) => {
            let outcome = answer.outcome;
            let resolved = resolve_delivery(
                pool,
                &context.runtime,
                &goal,
                expected,
                answer,
                by,
                context.control.as_ref(),
            )
            .await?;
            extra.insert("outcome".into(), json!(outcome.as_str()));
            extra.insert("resolvedRequestId".into(), json!(resolved.uncertain));
            extra.insert("dispatchRequestId".into(), json!(resolved.resend));
        }
        GoalPayload::Correct(correct) if !correct.parts.is_empty() => {
            let parts = correct_parts(pool, &context.runtime, goal_id, &correct).await?;
            extra.insert("parts".into(), json!(parts));
        }
        GoalPayload::Correct(correct) => {
            let dispatch = correct_goal(pool, &context.runtime, &goal, expected, &correct).await?;
            extra.insert("dispatchRequestId".into(), json!(dispatch.request_id));
            extra.insert("carriedOriginal".into(), json!(dispatch.carried));
        }
        GoalPayload::Depend(target) => {
            let wait =
                wakes::add_dependency_at(pool, &context.runtime, goal_id, &target, Some(expected))
                    .await?;
            extra.insert("waitId".into(), json!(wait.wait_id));
        }
    }
    let mut receipt = goal_receipt(pool, goal_id).await?;
    if let Some(fields) = receipt.as_object_mut() {
        fields.insert("action".into(), json!(envelope.action));
        fields.extend(extra);
    }
    Ok(receipt)
}

fn part_result(goal_id: &str, result: Result<(), RequestFailure>) -> Value {
    match result {
        Ok(()) => json!({"goalId": goal_id, "applied": true}),
        Err(failure) => {
            json!({"goalId": goal_id, "applied": false, "error": failure.to_json()})
        }
    }
}

fn insert_parts(extra: &mut serde_json::Map<String, Value>, parts: Vec<Value>) {
    if !parts.is_empty() {
        extra.insert("parts".into(), Value::Array(parts));
    }
}

/// Corrects only the named parts of a plan. Every key is resolved before anything is written.
async fn correct_parts(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    parent_goal_id: &str,
    correct: &CorrectPayload,
) -> Result<Vec<Value>, RequestFailure> {
    let parts = plan_parts::parts_of(pool, parent_goal_id).await?;
    let mut named = Vec::with_capacity(correct.parts.len());
    for key in &correct.parts {
        let part = parts.iter().find(|part| part.key == *key).ok_or_else(|| {
            RequestFailure::new("PLAN_UNKNOWN_PART", format!("no part has the key {key:?}"))
        })?;
        let goal = goal_of(pool, &part.goal_id)
            .await?
            .ok_or_else(|| RequestFailure::new("NOT_FOUND", "the part's goal is gone"))?;
        if goal.run_state.is_terminal() {
            return Err(SupervisorError::GoalClosed {
                goal_id: goal.goal_id,
                state: goal.run_state,
            }
            .into());
        }
        named.push((key, goal));
    }
    let mut corrected = Vec::with_capacity(named.len());
    for (key, goal) in named {
        let dispatch = correct_goal(pool, rt, &goal, goal.revision, correct).await?;
        corrected.push(json!({"key": key, "goalId": goal.goal_id,
            "dispatchRequestId": dispatch.request_id}));
    }
    Ok(corrected)
}

/// Cancels `goal` at revision `expected` with `detail`, its open parts with it in one
/// transaction, then asks each live worker to stop through `control` (`None` reports
/// `not_available`). The goal-control `cancel` action and the hub's own cancels (a cron goal
/// whose job recovered by itself, `CRON_RECOVERED`) share this one path. A handed-over session
/// is the owner's own and is never stopped. Returns the worker stop's receipt.
pub async fn cancel_goal(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &SupervisorGoal,
    expected: i64,
    detail: &str,
    control: Option<&Arc<dyn AgentControl>>,
) -> Result<Value, RequestFailure> {
    let goal_id = goal.goal_id.as_str();
    let mut tx = pool.begin_write().await?;
    let cancel = Command::Cancel {
        revision: revision_of(expected),
        cancelled_with: Vec::new(),
    };
    let applied = command_in(&mut tx, rt, goal_id, cancel)
        .await
        .map_err(|error| refused(goal, expected, error))?;
    for work in applied.goals.iter().filter(|w| w.phase == Phase::Cancelled) {
        note_in(&mut tx, &work.goal_id, detail).await?;
    }
    // Every worker to stop is read with the cancel, so no later read can lose one.
    let target = stop_target(&mut tx, &applied, goal_id).await?;
    let mut parts = Vec::new();
    for work in applied.goals.iter().filter(|w| w.goal_id != goal_id) {
        if work.phase == Phase::Cancelled {
            let target = stop_target(&mut tx, &applied, &work.goal_id).await?;
            parts.push((work.goal_id.clone(), target));
        }
    }
    tx.commit().await?;
    // The run queue stops a hub run when it hears of the cancel.
    announce(rt, &applied);
    let mut stop = send_stop(control, target).await;
    let mut stops = Vec::new();
    for (part, target) in parts {
        let stopped = send_stop(control, target).await;
        stops.push(json!({"goalId": part, "workerStop": stopped}));
    }
    if let (false, Some(fields)) = (stops.is_empty(), stop.as_object_mut()) {
        fields.insert("parts".into(), Value::Array(stops));
    }
    Ok(stop)
}

/// The cancel detail of a failed goal the hub gives up on, so it cannot resume beside the goal
/// that replaces it. It tells the hub's own cancel from the owner's.
pub(crate) const FAILED_GOAL_CANCELLED: &str = "BACKLOG_FAILED_GOAL_REPLACED";

/// Cancels a failed goal under [`FAILED_GOAL_CANCELLED`]. The caller stores why it failed
/// first: the cancel replaces the goal's own detail.
pub(crate) async fn cancel_failed_goal(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &SupervisorGoal,
) -> Result<(), SupervisorError> {
    let control = super::owner_commands::agent_control();
    cancel_goal(
        pool,
        rt,
        goal,
        goal.revision,
        FAILED_GOAL_CANCELLED,
        control.as_ref(),
    )
    .await
    .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    Ok(())
}

/// Runs one owner command through the work store, inside the caller's write transaction.
pub(super) async fn command_in(
    conn: &mut sqlx::SqliteConnection,
    rt: &SupervisorRuntime,
    goal_id: &str,
    command: Command,
) -> Result<Applied, StoreError> {
    let context = Context {
        revocations: rt.revocations(),
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    apply_in(conn, &context, goal_id, command).await
}

/// A revision as a command carries it; a negative one matches no goal.
pub(super) fn revision_of(revision: i64) -> u64 {
    u64::try_from(revision).unwrap_or(u64::MAX)
}

/// Why the store refused an owner command on `goal`, in the codes the adapters answer with.
pub(super) fn refused(goal: &SupervisorGoal, expected: i64, error: StoreError) -> RequestFailure {
    match error {
        StoreError::Refused(Refusal::Stale) => SupervisorError::RevisionConflict {
            goal_id: goal.goal_id.clone(),
            expected,
            actual: goal.revision,
        }
        .into(),
        StoreError::Refused(Refusal::InvalidPhase(_)) => SupervisorError::GoalClosed {
            goal_id: goal.goal_id.clone(),
            state: goal.run_state,
        }
        .into(),
        StoreError::Refused(refusal) => {
            RequestFailure::new("ILLEGAL_TRANSITION", refusal.to_string())
        }
        other => SupervisorError::from(other).into(),
    }
}

/// What the committed commands changed: every waiter hears of it.
pub(super) fn announce(rt: &SupervisorRuntime, applied: &Applied) {
    for work in &applied.goals {
        rt.changes().announce(&work.goal_id);
    }
    rt.poke_wakes();
    rt.poke_dispatcher();
}

/// [`note_in`] for a release: only a goal nothing holds any more shows it; a remaining hold
/// keeps saying what it is about.
async fn note_released(
    conn: &mut sqlx::SqliteConnection,
    applied: &Applied,
    detail: &str,
) -> Result<(), sqlx::Error> {
    for work in applied.goals.iter().filter(|w| w.blocks.is_empty()) {
        // A run that already ended is checked, not run again: it keeps the words it always had.
        let detail = if work.phase == Phase::Checking {
            "TURN_SETTLED"
        } else {
            detail
        };
        note_in(conn, &work.goal_id, detail).await?;
    }
    Ok(())
}

/// The words the owner reads about the command he just gave. Nothing decides by them.
pub(super) async fn note_in(
    conn: &mut sqlx::SqliteConnection,
    goal_id: &str,
    detail: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE supervisor_goals SET state_detail = ? WHERE goal_id = ?")
        .bind(detail)
        .bind(goal_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// The owner's approval of a goal held in `awaiting_owner`, as the goal-control `approve`
/// action runs it, for an approval the owner gave through another owner-only surface (`ferryx
/// hub cron approve-rerun`, whose verified rerun releases a cron goal's publish hold). `by`
/// names that surface.
pub async fn approve_goal(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &SupervisorGoal,
    by: &str,
) -> Result<(), RequestFailure> {
    approve(pool, rt, goal, goal.revision, by).await.map(|_| ())
}

/// Owner resume of a paused goal: the pause blocks close and the goal goes on from the phase it
/// was in, with whatever else holds it still open. Returns the run state it shows now.
async fn resume(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &SupervisorGoal,
    expected: i64,
    by: &str,
) -> Result<&'static str, RequestFailure> {
    if goal.run_state != RunState::Paused {
        return Err(SupervisorError::StateConflict {
            goal_id: goal.goal_id.clone(),
            expected: RunState::Paused,
            actual: goal.run_state,
        }
        .into());
    }
    let goal_id = goal.goal_id.as_str();
    let mut tx = pool.begin_write().await?;
    let command = Command::Resume {
        revision: revision_of(expected),
    };
    let applied = command_in(&mut tx, rt, goal_id, command)
        .await
        .map_err(|error| refused(goal, expected, error))?;
    sqlx::query("INSERT INTO hub_meta(key, value) VALUES(?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
        .bind(format!("{}{}", super::hold::QUIET_KEY, goal_id))
        .bind(chrono::Utc::now().timestamp().to_string()).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM hub_meta WHERE key IN (?, ?)")
        .bind(format!("{}{}", super::ownership::NUDGE_KEY_PREFIX, goal_id))
        .bind(format!("{}{}", super::ownership::STALL_KEY_PREFIX, goal_id))
        .execute(&mut *tx)
        .await?;
    // The released lane starts a fresh active stretch: a hold set again alerts its lead again.
    super::hold::clear_active_in(&mut tx, &goal.lane_key).await?;
    clear_lane_pause(&mut tx, &goal.lane_key).await?;
    note_released(&mut tx, &applied, &format!("resumed by {by}")).await?;
    // Nothing can follow without the owner: say so in the words he has always read.
    for work in applied.goals.iter().filter(|work| {
        let nothing = Some(BlockRef::NothingToSend);
        work.blocks.iter().any(|block| block.reference == nothing)
    }) {
        let latest: Option<String> = sqlx::query_scalar(
            "SELECT state FROM supervisor_dispatches WHERE goal_id = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(&work.goal_id)
        .fetch_optional(&mut *tx)
        .await?;
        note_in(
            &mut tx,
            &work.goal_id,
            &format!(
                "{OWNER_DECISION_NEEDED}: the goal has no unsent instruction and no settled run to verify (latest dispatch: {}); correct, then approve",
                latest.as_deref().unwrap_or("none")
            ),
        )
        .await?;
    }
    tx.commit().await?;
    announce(rt, &applied);
    Ok(applied
        .goals
        .first()
        .map_or(RunState::Paused.as_str(), ferryx_hub_work::Work::run_state))
}

/// Closes the failed-step blocks of `goal` under its existing grant, and lets a waiting checker
/// ask again at once.
async fn retry(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &SupervisorGoal,
    expected: i64,
    by: &str,
) -> Result<(), RequestFailure> {
    let goal_id = goal.goal_id.as_str();
    let mut tx = pool.begin_write().await?;
    let command = Command::Retry {
        revision: revision_of(expected),
        grant_present: grant_present(&mut tx, goal_id).await?,
    };
    let applied = command_in(&mut tx, rt, goal_id, command)
        .await
        .map_err(|error| match error {
            StoreError::Refused(Refusal::GrantMissing) => RequestFailure::new(
                "FORBIDDEN",
                "a retry cannot restore a revoked grant".to_owned(),
            ),
            StoreError::Refused(Refusal::NotRetryable) => RequestFailure::new(
                NOTHING_TO_RELEASE,
                format!("there is nothing to retry: goal {goal_id} has no failed step"),
            ),
            other => refused(goal, expected, other),
        })?;
    // The checker's own backoff ends too, so a retry checks at once.
    sqlx::query(
        "UPDATE supervisor_goals SET verify_judge_failures = 0, verify_judge_retry_at_ms = NULL,
                verify_judge_first_failed_at_ms = NULL, verify_judge_alerted_at_ms = NULL
          WHERE goal_id = ?",
    )
    .bind(goal_id)
    .execute(&mut *tx)
    .await?;
    note_released(&mut tx, &applied, &format!("retried by {by}")).await?;
    tx.commit().await?;
    announce(rt, &applied);
    Ok(())
}

/// Releases every approvable hold of an `awaiting_owner` goal under the goal's existing grant,
/// and the same hold of its open parts, in one transaction with the switch of each released
/// lane to `full` (the dispatcher sends a non-full goal's turns only with the owner, so the
/// approval is the owner's standing approval for the remaining turns; reported as
/// `modeChanged`). A spent turn budget, a revoked grant that is still revoked and a hold an
/// approval cannot release are refused and nothing changes. Returns whether the mode changed.
async fn approve(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &SupervisorGoal,
    expected: i64,
    by: &str,
) -> Result<bool, RequestFailure> {
    if goal.run_state != RunState::AwaitingOwner {
        return Err(SupervisorError::StateConflict {
            goal_id: goal.goal_id.clone(),
            expected: RunState::AwaitingOwner,
            actual: goal.run_state,
        }
        .into());
    }
    let goal_id = goal.goal_id.as_str();
    let detail = goal.state_detail.as_deref().unwrap_or("");
    let mut tx = pool.begin_write().await?;
    let grant_present = grant_present(&mut tx, goal_id).await?;
    let blocks = open_blocks(&mut tx, goal_id)
        .await
        .map_err(SupervisorError::from)?;
    if blocks.iter().any(|b| b.kind == BlockKind::LimitReached) {
        return Err(RequestFailure::new(
            TURN_LIMIT,
            format!("the goal's turn budget is spent; an approval does not raise it: {detail}"),
        ));
    }
    // On a failed run the store's approval is the retry, so an older app's button still works.
    let command = Command::Approve {
        revision: revision_of(expected),
        grant_present,
    };
    let applied = command_in(&mut tx, rt, goal_id, command)
        .await
        .map_err(|error| match error {
            StoreError::Refused(Refusal::GrantMissing) => RequestFailure::new(
                "FORBIDDEN",
                format!("an approval cannot restore a revoked grant: {detail}"),
            ),
            StoreError::Refused(Refusal::NotApprovable)
                if blocks
                    .iter()
                    .any(|b| b.reference == Some(BlockRef::InstructionTooLong)) =>
            {
                RequestFailure::new(
                    INSTRUCTION_TOO_LONG,
                    format!(
                        "the next instruction would exceed {} characters, so an approval \
                         cannot send it; correct the goal instead",
                        super::MAX_BODY_CHARS
                    ),
                )
            }
            StoreError::Refused(Refusal::NotApprovable) => RequestFailure::new(
                NOTHING_TO_RELEASE,
                format!("approving would leave the goal with nothing to do: {detail}"),
            ),
            other => refused(goal, expected, other),
        })?;
    let mut mode_changed = false;
    for work in &applied.goals {
        let lane: Option<(String, String)> = sqlx::query_as(
            "SELECT g.lane_key, l.mode FROM supervisor_goals g
               JOIN lane_goal l ON l.lane_key = g.lane_key WHERE g.goal_id = ?",
        )
        .bind(&work.goal_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((lane_key, mode)) = lane {
            if mode != GoalMode::Full.as_str() {
                contract::set_mode_in(&mut tx, &lane_key, GoalMode::Full).await?;
                mode_changed |= work.goal_id == goal_id;
            }
        }
    }
    note_released(&mut tx, &applied, &format!("{OWNER_APPROVED}: by {by}")).await?;
    tx.commit().await?;
    announce(rt, &applied);
    Ok(mode_changed)
}

/// Whether what the dispatcher requires before it sends holds now: the supervisor's owner, a
/// readable grant and the project's mapping on the target host.
async fn grant_present(
    conn: &mut sqlx::SqliteConnection,
    goal_id: &str,
) -> Result<bool, RequestFailure> {
    // Its owner is still this supervisor's, and its project still has its bound host.
    let grant: Option<String> = sqlx::query_scalar(
        "SELECT g.operation_grant FROM supervisor_goals g
           JOIN supervisor_identity i
             ON i.owner_principal = g.owner_principal AND i.supervisor_id = g.supervisor_id
           JOIN supervisor_execution_bindings b ON b.goal_id = g.goal_id
           JOIN supervisor_project_hosts h
             ON h.host_id = b.host_id AND h.project_id = g.project_id
          WHERE g.goal_id = ? LIMIT 1",
    )
    .bind(goal_id)
    .fetch_optional(conn)
    .await?;
    Ok(grant.is_some_and(|grant| serde_json::from_str::<Vec<OperationClass>>(&grant).is_ok()))
}

/// What an owner resolution of an uncertain delivery wrote.
struct Resolved {
    /// The uncertain dispatch the owner answered for. Never transmitted again.
    uncertain: String,
    /// The new dispatch carrying the same instruction (`not_delivered` only).
    resend: Option<String>,
}

/// The owner's `not_delivered` answer for `goal`, at the revision it has now, when the command
/// arrives; not necessarily the one of the message he answers.
pub(crate) async fn resend_uncertain(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &SupervisorGoal,
    by: &str,
) -> Result<(), RequestFailure> {
    let control = super::owner_commands::agent_control();
    resolve_delivery(
        pool,
        rt,
        goal,
        goal.revision,
        ResolveDeliveryPayload {
            outcome: DeliveryOutcome::NotDelivered,
            uncertain_request_id: None,
        },
        by,
        control.as_ref(),
    )
    .await?;
    Ok(())
}

/// The owner's answer to a `delivery_uncertain` goal. `not_delivered` queues the instruction
/// again, with any correction waiting on it, under a new request id and asks a worker that may
/// still be live to stop; `delivered` sends nothing and has the run graded or watched.
async fn resolve_delivery(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &SupervisorGoal,
    expected: i64,
    answer: ResolveDeliveryPayload,
    by: &str,
    control: Option<&Arc<dyn AgentControl>>,
) -> Result<Resolved, RequestFailure> {
    let outcome = answer.outcome;
    let about = answer.uncertain_request_id.as_deref();
    let goal_id = goal.goal_id.as_str();
    let mut tx = pool.begin_write().await?;
    let current = super::require_goal(&mut tx, goal_id).await?;
    super::check_revision(&current, expected)?;
    if current.run_state != RunState::DeliveryUncertain {
        return Err(SupervisorError::StateConflict {
            goal_id: goal_id.to_owned(),
            expected: RunState::DeliveryUncertain,
            actual: current.run_state,
        }
        .into());
    }
    let nothing = || {
        RequestFailure::new(
            NOTHING_TO_RELEASE,
            format!("goal {goal_id} has no unresolved uncertain delivery to answer for"),
        )
    };
    let work = load(&mut tx, goal_id)
        .await
        .map_err(SupervisorError::from)?;
    let uncertain = work
        .attempt()
        .map(|d| (request_id(goal_id, d.request), d.request.revision))
        .ok_or_else(nothing)?;
    let (uncertain, sent_revision) = uncertain;
    check_answered_send(&mut tx, goal_id, &uncertain, sent_revision, about).await?;
    let command = Command::ResolveSend {
        revision: revision_of(expected),
        resolution: match outcome {
            DeliveryOutcome::Delivered => SendResolution::Delivered,
            DeliveryOutcome::NotDelivered => SendResolution::Resend,
        },
    };
    let applied = command_in(&mut tx, rt, goal_id, command)
        .await
        .map_err(|error| match error {
            StoreError::Refused(Refusal::InvalidCommand(_)) => nothing(),
            StoreError::Refused(Refusal::NoWorkerSession) => RequestFailure::new(
                NOTHING_TO_RELEASE,
                format!("goal {goal_id} has no bound worker session to grade"),
            ),
            StoreError::Supervisor(SupervisorError::Invalid(_)) => {
                RequestFailure::invalid(format!(
                    "the resent instruction with the queued correction would exceed {} \
                     characters; correct the goal instead",
                    super::MAX_BODY_CHARS
                ))
            }
            other => refused(goal, expected, other),
        })?;
    let queued = applied
        .goals
        .first()
        .and_then(ferryx_hub_work::Work::ready)
        .map(|d| request_id(goal_id, d.request));
    let (resend, note) = match (outcome, queued) {
        (DeliveryOutcome::NotDelivered, Some(queued)) => {
            let note = format!(
                "{OWNER_CONFIRMED_NOT_DELIVERED}: {uncertain} was not typed; {queued} carries \
                 the same instruction (by {by})"
            );
            (Some(queued), note)
        }
        (DeliveryOutcome::NotDelivered, None) => (
            None,
            format!("{OWNER_CONFIRMED_NOT_DELIVERED}: {uncertain} was not typed (by {by})"),
        ),
        (DeliveryOutcome::Delivered, _) => (
            None,
            format!(
                "{OWNER_CONFIRMED_DELIVERED}: {uncertain} reached the worker; its run is \
                 graded, nothing is resent (by {by})"
            ),
        ),
    };
    note_released(&mut tx, &applied, &note).await?;
    // The session is the one of the send answered for, and it is stopped before the
    // dispatcher hears that the instruction may go out again.
    let target = stop_target(&mut tx, &applied, goal_id).await?;
    tx.commit().await?;
    send_stop(control, target).await;
    announce(rt, &applied);
    Ok(Resolved { uncertain, resend })
}

/// An answer is about one send, and the revision does not move when it is sent again. An answer
/// that names its send must name the one still open; one that names none is taken only while no
/// earlier send of this revision was already answered.
async fn check_answered_send(
    conn: &mut sqlx::SqliteConnection,
    goal_id: &str,
    open: &str,
    revision: u64,
    about: Option<&str>,
) -> Result<(), RequestFailure> {
    let stale = |message: String| RequestFailure::new("REVISION_CONFLICT", message);
    if let Some(about) = about {
        return if about == open {
            Ok(())
        } else {
            Err(stale(format!(
                "goal {goal_id} no longer waits on the send {about}; reload and answer again"
            )))
        };
    }
    // A claimed attempt that was superseded at this revision is one the owner answered for.
    let answered: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches
          WHERE goal_id = ? AND goal_revision = ? AND state = 'superseded' AND run_id IS NOT NULL
            AND request_id <> ?)",
    )
    .bind(goal_id)
    .bind(i64::try_from(revision).unwrap_or(i64::MAX))
    .bind(open)
    .fetch_one(conn)
    .await?;
    if answered {
        return Err(stale(format!(
            "goal {goal_id} was already answered for an earlier send; reload and answer again"
        )));
    }
    Ok(())
}

fn request_id(goal_id: &str, request: RequestId) -> String {
    super::dispatch_request_id(
        goal_id,
        i64::try_from(request.revision).unwrap_or(i64::MAX),
        i64::from(request.ordinal),
    )
}

/// A correction's queued intent, and whether it carries the never-transmitted instruction it
/// replaced.
struct Corrected {
    request_id: String,
    carried: bool,
}

/// Owner correction, in one transaction under the revision compare-and-set: the new
/// requirements (when given) and the `Correct` command, which queues the corrected instruction
/// (with the never-transmitted one in front of it) and answers a question a run ended on. An
/// instruction over the body limit is refused before anything is written.
async fn correct_goal(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &SupervisorGoal,
    expected: i64,
    correct: &CorrectPayload,
) -> Result<Corrected, RequestFailure> {
    let goal_id = goal.goal_id.as_str();
    let mut tx = pool.begin_write().await?;
    let current = super::require_goal(&mut tx, goal_id).await?;
    super::check_revision(&current, expected)?;
    super::check_open(&current)?;
    let work = load(&mut tx, goal_id)
        .await
        .map_err(SupervisorError::from)?;
    let carried = work.latest.is_some_and(|latest| !latest.sent) && !work.awaits_replacement_text();
    if let Some(requirements) = &correct.requirements {
        let (mode, turn_limit): (String, i64) =
            sqlx::query_as("SELECT mode, turn_limit FROM lane_goal WHERE lane_key = ?")
                .bind(&goal.lane_key)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| RequestFailure::new("NOT_FOUND", "the goal has no contract"))?;
        let mode: GoalMode = mode.parse()?;
        let turn_limit = u32::try_from(turn_limit).unwrap_or(u32::MAX);
        contract::set_contract_in(&mut tx, &goal.lane_key, requirements, mode, turn_limit).await?;
    }
    // A run that ended on a question waits for exactly this correction.
    let answers = work
        .blocks
        .iter()
        .any(|b| b.kind == BlockKind::WorkerQuestion && b.reference.is_none());
    let command = Command::Correct {
        revision: revision_of(expected),
        text: corrected_instruction(carried, current.revision + 1, correct),
    };
    let applied = command_in(&mut tx, rt, goal_id, command)
        .await
        .map_err(|error| match error {
            StoreError::Supervisor(SupervisorError::Invalid(_)) => {
                RequestFailure::invalid(format!(
                    "the corrected instruction would exceed {} characters; shorten the \
                     correction",
                    super::MAX_BODY_CHARS
                ))
            }
            other => refused(goal, expected, other),
        })?;
    let queued = applied
        .goals
        .first()
        .and_then(ferryx_hub_work::Work::ready)
        .map(|d| request_id(goal_id, d.request))
        .ok_or_else(|| RequestFailure::new("INTERNAL", "the correction queued nothing"))?;
    if answers {
        let note = format!("{OWNER_ANSWERED}: the owner answered the worker's question");
        note_released(&mut tx, &applied, &note).await?;
    }
    tx.commit().await?;
    // A live hub run takes the correction now ([`super::run_queue`]).
    announce(rt, &applied);
    Ok(Corrected {
        request_id: queued,
        carried,
    })
}

/// What a correction adds to the worker's instruction: the owner's words verbatim and the
/// replacement requirements. The store puts the never-transmitted instruction it corrects
/// (`carried`) in front of it.
fn corrected_instruction(carried: bool, revision: i64, correct: &CorrectPayload) -> String {
    let mut text = String::new();
    text.push_str(&format!(
        "Owner correction at goal revision {revision} (verbatim):\n{}\n",
        correct.text.trim()
    ));
    if let Some(block) =
        super::memory::task_only_block(&super::memory::split_task_only(&correct.text).1)
    {
        text.push_str(&format!("\n{block}\n"));
    }
    if let Some(requirements) = &correct.requirements {
        text.push_str("\nThe requirements are now:\n");
        for requirement in requirements {
            text.push_str(&format!(
                "- {}: {} (verified by: {})\n",
                requirement.id.trim(),
                requirement.text.trim(),
                requirement.verifier.trim()
            ));
        }
    }
    text.push_str(if carried {
        "\nThe correction overrides the instruction above where they conflict."
    } else {
        "\nApply it to the current work; it overrides earlier instructions where they conflict."
    });
    text
}

/// The worker one attempt's stop is for, read with the command that asked for it.
pub(super) struct StopTarget {
    session: String,
    host: Option<String>,
    run_id: String,
}

/// The pane `applied` asks to stop for `goal_id`: none when nothing was asked, or when the run
/// queue stops its own run. Read inside the transaction that asked, never afterwards, when the
/// goal may already be bound to the next attempt's worker.
pub(super) async fn stop_target(
    conn: &mut sqlx::SqliteConnection,
    applied: &Applied,
    goal_id: &str,
) -> Result<Option<StopTarget>, sqlx::Error> {
    let Some((_, attempt)) = applied.stop_workers.iter().find(|(id, _)| id == goal_id) else {
        return Ok(None);
    };
    let bound: Option<(String, String)> = sqlx::query_as(
        "SELECT provider_session_id, host_id FROM supervisor_execution_bindings b
          WHERE goal_id = ? AND provider_session_id IS NOT NULL
            AND NOT EXISTS(SELECT 1 FROM supervisor_goal_runs r
                 WHERE r.fap_thread = b.provider_session_id)",
    )
    .bind(goal_id)
    .fetch_optional(conn)
    .await?;
    Ok(bound.map(|(session, host)| StopTarget {
        session,
        host: (host != LOCAL_HOST_ID).then_some(host),
        run_id: attempt.run_id.clone(),
    }))
}

/// Sends one stop and reports what became of it. The request id is the attempt's, so a repeat of
/// it is one stop and the next attempt's stop is another.
pub(super) async fn send_stop(
    control: Option<&Arc<dyn AgentControl>>,
    target: Option<StopTarget>,
) -> Value {
    let Some(StopTarget {
        session,
        host,
        run_id,
    }) = target
    else {
        return json!({"state": "no_live_run"});
    };
    let Some(control) = control else {
        return json!({"state": "not_available", "sessionId": session,
            "detail": "this process does not reach agent control; stop the worker explicitly"});
    };
    let op = AgentOp::Stop {
        session_id: session.clone(),
        request_id: format!("work-stop:{run_id}"),
    };
    match control.execute(host.as_deref(), op).await {
        Ok(_) => json!({"state": "sent", "sessionId": session}),
        Err(error) => json!({"state": "failed", "sessionId": session, "detail": error.to_string()}),
    }
}

/// [`stop_target`] and [`send_stop`] for a command already committed. A target that cannot be
/// read is reported, so the stops after it are still sent.
pub(super) async fn stop_worker(
    pool: &SqlitePool,
    control: Option<&Arc<dyn AgentControl>>,
    applied: &Applied,
    goal_id: &str,
) -> Value {
    let read = async { stop_target(&mut *pool.acquire().await?, applied, goal_id).await };
    match read.await {
        Ok(target) => send_stop(control, target).await,
        Err(error) => {
            tracing::warn!(%error, %goal_id, "a worker to stop was not read");
            json!({"state": "failed", "detail": error.to_string()})
        }
    }
}

/// Clears a legacy lane pause row on a supervisor goal's lane, with its history line, inside
/// the caller's transaction. False (nothing written) when the lane is not paused.
async fn clear_lane_pause(
    conn: &mut sqlx::SqliteConnection,
    lane_key: &str,
) -> Result<bool, RequestFailure> {
    let now = crate::storage::now_rfc3339();
    let cleared = sqlx::query(
        "UPDATE lane_pauses SET resumed_at = ? WHERE lane_key = ? AND resumed_at IS NULL",
    )
    .bind(&now)
    .bind(lane_key)
    .execute(&mut *conn)
    .await?;
    if cleared.rows_affected() == 0 {
        return Ok(false);
    }
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(lane_key)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(status) = status {
        sqlx::query(
            "INSERT INTO lane_history(lane_key, at, from_status, to_status, reason) VALUES (?, ?, ?, ?, 'resumed')",
        )
        .bind(lane_key)
        .bind(&now)
        .bind(&status)
        .bind(&status)
        .execute(&mut *conn)
        .await?;
    }
    Ok(true)
}

/// The legacy lane pause (`SupervisorSetPaused`, remote `POST /supervisor/pause`) as an
/// adapter to this service. `Ok(None)`: the lane is not a supervisor goal's, the legacy lane
/// pause applies unchanged. A supervisor goal's lane is paused or resumed through the goal
/// (`pause`/`resume` at its current revision: revision bump, `paused` run state, the pre-pause
/// state restored on resume); `Ok(Some(changed))` keeps the legacy answer, false when the goal
/// already was so. A legacy lane an adoption took over is `SUPERVISOR_OWNED`: its work goes on
/// in the adopting goal, which is paused instead.
pub async fn lane_pause(
    pool: &SqlitePool,
    context: &RequestContext,
    lane_key: &str,
    paused: bool,
) -> Result<Option<bool>, RequestFailure> {
    let goal_id: Option<String> =
        sqlx::query_scalar("SELECT goal_id FROM supervisor_goals WHERE lane_key = ?")
            .bind(lane_key)
            .fetch_optional(pool)
            .await?;
    let Some(goal_id) = goal_id else {
        if super::supervisor_owns_lane(pool, lane_key).await? {
            return Err(RequestFailure::new(
                super::SUPERVISOR_OWNED,
                format!(
                    "lane {lane_key} was adopted by a supervisor goal; pause that goal instead"
                ),
            ));
        }
        return Ok(None);
    };
    let goal = owned_goal(pool, context, &goal_id, None).await?;
    let action = match (paused, goal.run_state == RunState::Paused) {
        (true, true) => return Ok(Some(false)),
        (false, false) => {
            // A legacy lane pause row stranded on the goal's lane (the dispatcher would hold
            // the goal `LANE_PAUSED` on its next claim) is cleared; nothing else changes.
            let mut tx = pool.begin_write().await?;
            let cleared = clear_lane_pause(&mut tx, lane_key).await?;
            tx.commit().await?;
            if cleared {
                context.runtime.poke_dispatcher();
            }
            return Ok(Some(cleared));
        }
        (true, false) => "pause",
        (false, true) => "resume",
    };
    let envelope = json!({
        "requestId": format!("lane-{action}:{lane_key}:r{}", goal.revision),
        "goalId": goal_id,
        "expectedRevision": goal.revision,
        "action": action,
        "payload": {},
    });
    handle(pool, context, envelope).await?;
    Ok(Some(true))
}

/// The owner's native memory receipts with their provenance, as `GET /memory` serves them.
pub async fn memory_receipts(
    pool: &SqlitePool,
    context: &RequestContext,
) -> Result<Value, RequestFailure> {
    super::memory::receipts(pool, context, None).await
}

/// A goal's lane title and continuation budget (`mode`, `turn_limit`, `turns_used`), each
/// budget field null without a contract row.
type LaneTerms = (String, Option<String>, Option<i64>, Option<i64>);

/// One goal as every adapter reports it: identity, authoritative revision, run state, wait
/// reason, pending waits and the next persisted trigger, plus what the Supervisor views show
/// about it: the lane title, the continuation budget (`mode`, `turnLimit`, `turnsUsed`; null
/// without a contract row) and the persisted operation grant (null when it does not parse).
pub async fn goal_receipt(pool: &SqlitePool, goal_id: &str) -> Result<Value, RequestFailure> {
    let goal = goal_of(pool, goal_id)
        .await?
        .ok_or_else(|| RequestFailure::new("NOT_FOUND", format!("goal {goal_id} not found")))?;
    let waits: Vec<Value> = waits_of(pool, goal_id)
        .await?
        .into_iter()
        .filter(|wait| wait.state == WaitState::Pending)
        .map(|wait| {
            json!({"waitId": wait.wait_id, "kind": wait.kind, "childGoalId": wait.child_goal_id,
                "eventKey": wait.event_key})
        })
        .collect();
    let next_trigger: Option<String> = sqlx::query_scalar(
        "SELECT MIN(due_at) FROM supervisor_pending_wakes WHERE goal_id = ? AND consumed_at IS NULL",
    )
    .bind(goal_id)
    .fetch_one(pool)
    .await?;
    let lane: Option<LaneTerms> = sqlx::query_as(
        "SELECT l.title, g.mode, g.turn_limit, g.turns_used
         FROM lanes l LEFT JOIN lane_goal g ON g.lane_key = l.key WHERE l.key = ?",
    )
    .bind(&goal.lane_key)
    .fetch_optional(pool)
    .await?;
    let (title, mode, turn_limit, turns_used) = lane.unwrap_or((String::new(), None, None, None));
    let grant = admission::goal_grant(pool, goal_id).await.ok();
    let parts = plan_parts::parts_of(pool, goal_id).await?;
    let parent = plan_parts::parent_of(pool, goal_id).await?;
    let uncertain: Option<String> = sqlx::query_scalar(
        "SELECT request_id FROM supervisor_dispatches WHERE goal_id = ? AND state = 'uncertain'
          ORDER BY id DESC LIMIT 1",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await?;
    let mut view = json!({
        "parentGoalId": parent,
        "parts": parts,
        "goalId": goal.goal_id,
        "supervisorId": goal.supervisor_id,
        "projectId": goal.project_id,
        "laneKey": goal.lane_key,
        "title": title,
        "runState": goal.run_state,
        "stateDetail": goal.state_detail,
        "revision": goal.revision,
        "pendingWaits": waits,
        "nextTrigger": next_trigger,
        "updatedAt": goal.updated_at,
        "mode": mode,
        "turnLimit": turn_limit,
        // Rework one past the limit only raises `limit_reached`; it was never a turn.
        "turnsUsed": turns_used.map(|used| turn_limit.map_or(used, |limit| used.min(limit))),
        "grant": grant,
    });
    // What an answer to an uncertain send names.
    if let (Some(uncertain), Some(fields)) = (uncertain, view.as_object_mut()) {
        fields.insert("uncertainRequestId".into(), Value::String(uncertain));
    }
    Ok(view)
}

/// Supervisor goals for the snapshot: every open goal and the latest ended ones, and the
/// owner's projects (`{projectId, name}`, empty without a single identity) so a view can read
/// a project's conversation and submit into it.
pub async fn snapshot(pool: &SqlitePool) -> Result<Value, RequestFailure> {
    let identities: Vec<(String, String)> = sqlx::query_as(
        "SELECT supervisor_id, owner_principal FROM supervisor_identity ORDER BY created_at LIMIT 2",
    )
    .fetch_all(pool)
    .await?;
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_goals
         ORDER BY run_state IN ('completed','cancelled'), updated_at DESC LIMIT 100",
    )
    .fetch_all(pool)
    .await?;
    let mut goals = Vec::with_capacity(ids.len());
    for id in ids {
        goals.push(goal_receipt(pool, &id).await?);
    }
    let (identity, projects) = match identities.as_slice() {
        [(supervisor_id, owner)] => {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT project_id, name FROM supervisor_projects WHERE supervisor_id = ?
                 ORDER BY created_at, project_id",
            )
            .bind(supervisor_id)
            .fetch_all(pool)
            .await?;
            let projects: Vec<Value> = rows
                .into_iter()
                .map(|(project_id, name)| json!({"projectId": project_id, "name": name}))
                .collect();
            (
                json!({"supervisorId": supervisor_id, "ownerPrincipal": owner}),
                projects,
            )
        }
        _ => (Value::Null, Vec::new()),
    };
    Ok(json!({"identity": identity, "projects": projects, "goals": goals}))
}

/// The admitted owner messages of one project after a cursor, oldest first: the conversation
/// provenance the hub keeps. Engine replies are not persisted here.
pub async fn conversation(
    pool: &SqlitePool,
    context: &RequestContext,
    project_id: &str,
    after: i64,
) -> Result<Value, RequestFailure> {
    let identity = owner_identity(pool, context).await?;
    let owner: Option<String> =
        sqlx::query_scalar("SELECT supervisor_id FROM supervisor_projects WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    match owner {
        None => {
            return Err(RequestFailure::new(
                "NOT_FOUND",
                format!("project {project_id} not found"),
            ))
        }
        Some(owner) if owner != identity.supervisor_id => {
            return Err(RequestFailure::new(
                "FORBIDDEN",
                format!("project {project_id} belongs to another owner"),
            ))
        }
        Some(_) => {}
    }
    type Row = (i64, String, String, String, String, i64, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT r.id, r.source_adapter, r.source_message_id, r.body, r.goal_id,
                r.admitted_revision, r.created_at
         FROM supervisor_requests r JOIN supervisor_goals g ON g.goal_id = r.goal_id
         WHERE g.project_id = ? AND r.id > ? ORDER BY r.id LIMIT 200",
    )
    .bind(project_id)
    .bind(after)
    .fetch_all(pool)
    .await?;
    let next = rows.last().map_or(after, |row| row.0);
    let messages: Vec<Value> = rows
        .into_iter()
        .map(|(id, adapter, message_id, body, goal_id, revision, at)| {
            json!({"id": id, "sourceAdapter": adapter, "sourceMessageId": message_id, "body": body,
                "goalId": goal_id, "admittedRevision": revision, "createdAt": at})
        })
        .collect();
    Ok(json!({"projectId": project_id, "messages": messages, "next": next}))
}

#[cfg(test)]
mod lesson_and_rule_operations {
    use super::*;
    use crate::supervisor::lessons::{self, LessonDomain, LessonDraft};
    use crate::supervisor::{create_project, ensure_identity};

    const OWNER: &str = "slack:T1:U-owner";

    async fn setup() -> (SqlitePool, String) {
        let pool = crate::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, OWNER).await.unwrap();
        let project = create_project(&pool, &identity.supervisor_id, "ferryx", "github.com/x/f")
            .await
            .unwrap();
        (pool, project.project_id)
    }

    fn context(principal: &str) -> RequestContext {
        RequestContext {
            principal: principal.into(),
            adapter: ChannelProvider::DESKTOP,
            channel_binding_id: None,
            control: None,
            memory: None,
            runtime: SupervisorRuntime::of_test_thread(),
        }
    }

    async fn lesson(pool: &SqlitePool, project: &str) -> String {
        let draft = LessonDraft {
            domain: LessonDomain::Goal,
            project,
            rule: "run the focused test first",
            rationale: "earlier goal",
            keywords: "",
            evidence_ref: "goal:1",
        };
        lessons::record(pool, draft, |_| true)
            .await
            .unwrap()
            .unwrap()
            .id
    }

    async fn rule(pool: &SqlitePool, id: &str) {
        sqlx::query(
            "INSERT INTO owner_report_rules(id, source, effect, owner_words, created_at)
             VALUES (?, 'cron', 'mute', 'stop telling me', '2026-10-30T00:00:00Z')",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    fn envelope(action: &str, project: Option<&str>, payload: Value) -> Value {
        json!({"requestId": format!("r-{action}"), "projectId": project, "action": action,
            "payload": payload})
    }

    #[tokio::test]
    async fn lessons_list_returns_the_project_lessons() {
        let (pool, project) = setup().await;
        let id = lesson(&pool, &project).await;
        lesson(&pool, "another-project").await;
        let answer = handle(
            &pool,
            &context(OWNER),
            envelope("lessons_list", Some(&project), json!({})),
        )
        .await
        .unwrap();
        let listed = answer["lessons"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], id.as_str());
        let missing = handle(
            &pool,
            &context(OWNER),
            envelope("lessons_list", None, json!({})),
        )
        .await
        .unwrap_err();
        assert_eq!(missing.code, "INVALID_REQUEST");
        let stranger = handle(
            &pool,
            &context("slack:T1:U-stranger"),
            envelope("lessons_list", Some(&project), json!({})),
        )
        .await
        .unwrap_err();
        assert_eq!(stranger.code, "UNAUTHORIZED");
    }

    #[tokio::test]
    async fn lesson_retire_retires_an_owned_lesson() {
        let (pool, project) = setup().await;
        let id = lesson(&pool, &project).await;
        let answer = handle(
            &pool,
            &context(OWNER),
            envelope("lesson_retire", None, json!({"lessonId": id})),
        )
        .await
        .unwrap();
        assert_eq!(answer["changed"], true);
        assert_eq!(answer["lesson"]["state"], "retired");
        let unknown = handle(
            &pool,
            &context(OWNER),
            envelope("lesson_retire", None, json!({"lessonId": "nope"})),
        )
        .await
        .unwrap_err();
        assert_eq!(unknown.code, "NOT_FOUND");
    }

    #[tokio::test]
    async fn lesson_pin_pins_an_owned_lesson() {
        let (pool, project) = setup().await;
        let id = lesson(&pool, &project).await;
        let answer = handle(
            &pool,
            &context(OWNER),
            envelope("lesson_pin", None, json!({"lessonId": id})),
        )
        .await
        .unwrap();
        assert_eq!(answer["changed"], true);
        assert_eq!(answer["lesson"]["pinned"], true);
        let foreign = lesson(&pool, "unknown-project").await;
        let refused = handle(
            &pool,
            &context(OWNER),
            envelope("lesson_pin", None, json!({"lessonId": foreign})),
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, "NOT_FOUND");
        assert!(!lessons::get(&pool, &foreign).await.unwrap().unwrap().pinned);
    }

    #[tokio::test]
    async fn report_rules_list_returns_active_rules_only() {
        let (pool, _) = setup().await;
        rule(&pool, "rule-open").await;
        rule(&pool, "rule-closed").await;
        sqlx::query("UPDATE owner_report_rules SET closed_at = '2026-10-30T01:00:00Z' WHERE id = 'rule-closed'")
            .execute(&pool)
            .await
            .unwrap();
        let answer = handle(
            &pool,
            &context(OWNER),
            envelope("report_rules_list", None, json!({})),
        )
        .await
        .unwrap();
        let rules = answer["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0]["id"], "rule-open");
        assert_eq!(rules[0]["effect"], "mute");
    }

    #[tokio::test]
    async fn report_rule_close_sets_closed_at_once() {
        let (pool, _) = setup().await;
        rule(&pool, "rule-1").await;
        let close = || envelope("report_rule_close", None, json!({"ruleId": "rule-1"}));
        let first = handle(&pool, &context(OWNER), close()).await.unwrap();
        assert_eq!(first["closed"], true);
        let again = handle(&pool, &context(OWNER), close()).await.unwrap();
        assert_eq!(again["closed"], false);
        let closed_at: Option<String> =
            sqlx::query_scalar("SELECT closed_at FROM owner_report_rules WHERE id = 'rule-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(closed_at.is_some());
        let unknown = handle(
            &pool,
            &context(OWNER),
            envelope("report_rule_close", None, json!({"ruleId": "nope"})),
        )
        .await
        .unwrap_err();
        assert_eq!(unknown.code, "NOT_FOUND");
    }
}
