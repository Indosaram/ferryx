//! The typed work tools a supervisor conversation calls, and the parser of the wire request.
pub use super::turns::WorkToolRejection;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::autonomy::Resolution;
use crate::supervisor::admission::OperationClass;
use crate::supervisor::goal_verdict::Verdict;
use crate::supervisor::memory::MemoryCall;
use crate::supervisor::panel_contract::SessionRef;
use crate::supervisor::scope::ConversationScope;

/// Worker kind a conversation asked for; the hub decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerPreference {
    Mhc,
    Pty,
    Any,
}

/// One typed work-tool call. No field is a URL, command, path or free-form payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkToolCall {
    Submit {
        title: String,
        requirements: Vec<String>,
        worker: WorkerPreference,
        /// The model's hint at the project (name or repository basename); a hint naming no
        /// single project is ignored, never guessed.
        project: Option<String>,
        /// The model's hint at the working directory; it only counts inside a project checkout.
        cwd: Option<String>,
        /// Typed done checks ([`crate::lanes::checks`]), each an object with a `kind` (and an
        /// optional 1-based `requirement`) or a spec string. Empty when the engine forwards
        /// only `requirements`; then each requirement states its check inline.
        checks: Vec<Value>,
    },
    /// One command split into independent parts ([`crate::supervisor::plan_parts`]): the
    /// fields of `submit` describe the parent that checks the combined result, `parts` the
    /// child goals. Nothing is stored unless every part is valid.
    SubmitPlan {
        title: String,
        requirements: Vec<String>,
        worker: WorkerPreference,
        project: Option<String>,
        cwd: Option<String>,
        checks: Vec<Value>,
        /// Untrusted [`crate::supervisor::orchestration::PlanPart`] objects.
        parts: Vec<Value>,
    },
    Status {
        goal_id: Option<String>,
    },
    /// The owner's follow-up to a goal that is still open: an owner goal correction of
    /// `goal_id` at its current revision ([`crate::supervisor::request`] `correct`), never a
    /// second goal. `text` is the correction as the worker should read it.
    Correct {
        goal_id: String,
        text: String,
    },
    /// Stops a goal that is still open, with its parts and their live workers.
    Cancel {
        goal_id: String,
    },
    /// Every session of the fleet.
    ListSessions,
    ReadSession {
        session_ref: SessionRef,
        lines: usize,
    },
    AnswerPrompt {
        session_ref: SessionRef,
        prompt_id: String,
        screen_revision: Option<String>,
        option_index: usize,
    },
    SendToSession {
        session_ref: SessionRef,
        text: String,
    },
    StopSession {
        session_ref: SessionRef,
    },
    /// The model's recommendation for an owner question this conversation asked (a submit that
    /// needed a project or host choice): `option_index` is the 1-based option as the owner reads
    /// the list and `reason` one line saying why. The hub validates both; without this call a
    /// question recommends nothing.
    RecommendOption {
        question_id: String,
        option_index: usize,
        reason: String,
    },
    /// An owner secretary action ([`crate::secretary`]): reminders, watches, scheduled jobs,
    /// calendar reads and owner-approved calendar writes.
    Secretary(crate::secretary::SecretaryCall),
    /// An owner instruction that changes a setting ([`crate::owner_directives`]): the owner's
    /// `text` and, when the model typed it, the `effect`; without one the hub reads the words.
    Directive {
        text: String,
        effect: Option<crate::owner_directives::DirectiveEffect>,
    },
    /// Reading or writing the owner memory the hub keeps for every core.
    Memory(MemoryCall),
    BacklogAdd {
        title: String,
        requirements: Vec<String>,
        project: Option<String>,
        cwd: Option<String>,
        checks: Vec<Value>,
        priority: i64,
    },
    BacklogList {
        include_closed: bool,
    },
    BacklogUpdate {
        item_id: String,
        priority: Option<i64>,
        cancel: bool,
        answer: bool,
        reason: Option<String>,
    },
    /// The supervisor's verdict on `attempt` (a settled run) of `goal_id`, accepted only in the
    /// turn Ferryx asked for it ([`crate::supervisor::goal_verdict`]).
    GoalVerdict {
        goal_id: String,
        attempt: String,
        verdict: Verdict,
        reason: String,
        operations: Vec<OperationClass>,
    },
    /// Closes a self-handled action loop item handed to the lead.
    ActionItemResolve {
        item: String,
        resolution: Resolution,
    },
}

/// A work-tool call with the scope the hub resolved for the calling conversation. Actor,
/// grant and source message are derived by the service from that scope, never from the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkToolRequest {
    pub request_id: String,
    pub scope: ConversationScope,
    /// The caller's token of the conversation turn that emitted the request
    /// ; a request from any other turn is never passed on.
    pub turn: Option<u64>,
    /// The turn has a tool that sends `correct`, so a submit in a thread with running work is refused and
    /// sent there instead. Without it a follow-up is admitted as new work, as before.
    pub engine_corrects: bool,
    pub call: WorkToolCall,
}

/// The supervisor service side of the typed work tools. The result is the persisted receipt
/// the conversation reports; execution happens only behind the hub's authorization boundary.
#[async_trait]
pub trait WorkToolHandler: Send + Sync {
    async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection>;

    /// The engine ran the turn `turn` of `scope` to its end while the turn is still registered:
    /// finishes what the owner's message settled and no tool call finished. A turn that runs again
    /// after a failure is finished also when it failed, a streamed one only when it completed.
    async fn finish_turn(&self, _scope: &ConversationScope, _turn: u64) {}
}

/// Rejects every call until the supervisor service installs its handler.
pub struct UnavailableWorkTools;

#[async_trait]
impl WorkToolHandler for UnavailableWorkTools {
    async fn handle(&self, _request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
        Err(WorkToolRejection::new(
            "SUPERVISOR_WORK_UNAVAILABLE",
            "the supervisor work service is not installed",
        ))
    }
}

/// Lines `read_session` returns when the call names none.
pub const DEFAULT_READ_LINES: usize = 40;

/// Most lines one `read_session` call may return.
pub const MAX_READ_LINES: usize = 400;

pub fn parse_work_call(data: &Value) -> Result<WorkToolCall, WorkToolRejection> {
    let payload = data.get("payload").cloned().unwrap_or(Value::Null);
    let invalid = |error: serde_json::Error| {
        WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
    };
    match data.get("action").and_then(Value::as_str) {
        Some("submit") => {
            let payload: SubmitPayload = serde_json::from_value(payload).map_err(invalid)?;
            if !payload.parts.is_empty() {
                return Err(WorkToolRejection::new(
                    "SUPERVISOR_WORK_INVALID",
                    "submit takes no parts; send them with submit_plan",
                ));
            }
            Ok(WorkToolCall::Submit {
                title: payload.title,
                requirements: payload.requirements,
                worker: payload.worker.unwrap_or(WorkerPreference::Any),
                project: payload.project,
                cwd: payload.cwd,
                checks: payload.checks,
            })
        }
        Some("submit_plan") => {
            let payload: SubmitPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::SubmitPlan {
                title: payload.title,
                requirements: payload.requirements,
                worker: payload.worker.unwrap_or(WorkerPreference::Any),
                project: payload.project,
                cwd: payload.cwd,
                checks: payload.checks,
                parts: payload.parts,
            })
        }
        Some("status") => {
            let payload: StatusPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::Status {
                goal_id: payload.goal_id,
            })
        }
        Some("correct") => {
            let payload: CorrectPayload = serde_json::from_value(payload).map_err(invalid)?;
            if payload.goal_id.trim().is_empty() || payload.text.trim().is_empty() {
                return Err(WorkToolRejection::new(
                    "SUPERVISOR_WORK_INVALID",
                    "correct needs a goalId and a non-empty text",
                ));
            }
            Ok(WorkToolCall::Correct {
                goal_id: payload.goal_id.trim().to_owned(),
                text: payload.text,
            })
        }
        Some("cancel") => {
            let payload: CancelPayload = serde_json::from_value(payload).map_err(invalid)?;
            if payload.goal_id.trim().is_empty() {
                return Err(WorkToolRejection::new(
                    "SUPERVISOR_WORK_INVALID",
                    "cancel needs a goalId",
                ));
            }
            Ok(WorkToolCall::Cancel {
                goal_id: payload.goal_id.trim().to_owned(),
            })
        }
        Some("list_sessions") => Ok(WorkToolCall::ListSessions),
        Some("read_session") => {
            let payload: ReadPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::ReadSession {
                session_ref: session_ref(&payload.session_ref)?,
                lines: payload.lines.unwrap_or(DEFAULT_READ_LINES),
            })
        }
        Some("answer_prompt") => {
            let payload: AnswerPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::AnswerPrompt {
                session_ref: session_ref(&payload.session_ref)?,
                prompt_id: payload.prompt_id,
                screen_revision: payload.screen_revision,
                option_index: payload.option_index,
            })
        }
        Some("send_to_session") => {
            let payload: SendPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::SendToSession {
                session_ref: session_ref(&payload.session_ref)?,
                text: payload.text,
            })
        }
        Some("stop_session") => {
            let payload: StopPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::StopSession {
                session_ref: session_ref(&payload.session_ref)?,
            })
        }
        Some("recommend_option") => {
            let payload: RecommendPayload = serde_json::from_value(payload).map_err(invalid)?;
            if payload.question_id.trim().is_empty() || payload.option_index == 0 {
                return Err(WorkToolRejection::new(
                    "SUPERVISOR_WORK_INVALID",
                    "recommend_option needs a questionId and a 1-based optionIndex",
                ));
            }
            Ok(WorkToolCall::RecommendOption {
                question_id: payload.question_id.trim().to_owned(),
                option_index: payload.option_index,
                reason: payload.reason,
            })
        }
        Some("apply_directive" | "supervisor_apply_directive") => {
            let payload: DirectivePayload = serde_json::from_value(payload).map_err(invalid)?;
            if payload.text.trim().is_empty() {
                return Err(WorkToolRejection::new(
                    "SUPERVISOR_WORK_INVALID",
                    "apply_directive needs the owner's words as text",
                ));
            }
            let effect = payload
                .effect
                .filter(|effect| !effect.is_null())
                .map(|effect| crate::owner_directives::DirectiveEffect::from_json(&effect))
                .transpose()
                .map_err(|error| {
                    WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                })?;
            Ok(WorkToolCall::Directive {
                text: payload.text,
                effect,
            })
        }
        Some("remember") => {
            let payload: RememberPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::Memory(MemoryCall::Remember {
                text: payload.text,
                replaces: payload.replaces,
            }))
        }
        Some("forget") => {
            let payload: ForgetMemoryPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::Memory(MemoryCall::Forget {
                memory_id: payload.memory_id,
            }))
        }
        Some("recall") => {
            let payload: RecallPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::Memory(MemoryCall::Recall {
                query: payload.query,
            }))
        }
        Some(action) if crate::secretary::is_action(action) => {
            crate::secretary::parse(action, payload).map(WorkToolCall::Secretary)
        }
        Some("backlog_add") => {
            let payload: BacklogAddPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::BacklogAdd {
                title: payload.title,
                requirements: payload.requirements,
                project: payload.project,
                cwd: payload.cwd,
                checks: payload.checks,
                priority: payload
                    .priority
                    .unwrap_or(crate::supervisor::backlog::DEFAULT_PRIORITY),
            })
        }
        Some("backlog_list") => {
            let payload: BacklogListPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::BacklogList {
                include_closed: payload.include_closed,
            })
        }
        Some("backlog_update") => {
            let payload: BacklogUpdatePayload = serde_json::from_value(payload).map_err(invalid)?;
            if payload.item_id.trim().is_empty() {
                return Err(WorkToolRejection::new(
                    "SUPERVISOR_WORK_INVALID",
                    "backlog_update needs an itemId",
                ));
            }
            Ok(WorkToolCall::BacklogUpdate {
                item_id: payload.item_id.trim().to_owned(),
                priority: payload.priority,
                cancel: payload.cancel,
                answer: payload.answer,
                reason: payload.reason,
            })
        }
        Some("goal_verdict") => {
            let payload: GoalVerdictPayload = serde_json::from_value(payload).map_err(invalid)?;
            if [&payload.goal_id, &payload.attempt, &payload.reason]
                .iter()
                .any(|field| field.trim().is_empty())
            {
                return Err(WorkToolRejection::new(
                    "SUPERVISOR_WORK_INVALID",
                    "goal_verdict needs a goalId, an attempt and a reason",
                ));
            }
            Ok(WorkToolCall::GoalVerdict {
                goal_id: payload.goal_id.trim().to_owned(),
                attempt: payload.attempt.trim().to_owned(),
                verdict: payload.verdict,
                reason: payload.reason.trim().to_owned(),
                operations: payload.operations,
            })
        }
        Some("action_item_resolve") => {
            let payload: ActionItemPayload = serde_json::from_value(payload).map_err(invalid)?;
            let filled =
                |text: String| Some(text.trim().to_owned()).filter(|text| !text.is_empty());
            let resolution = match (payload.goal, payload.dismissed, payload.told_owner) {
                (Some(goal), None, None) => filled(goal).map(Resolution::Goal),
                (None, Some(reason), None) => filled(reason).map(Resolution::Dismissed),
                (None, None, Some(true)) => Some(Resolution::ToldOwner),
                _ => None,
            };
            let (Some(item), Some(resolution)) = (filled(payload.item), resolution) else {
                return Err(WorkToolRejection::new(
                    "SUPERVISOR_WORK_INVALID",
                    "action_item_resolve needs an item and exactly one of goal, dismissed or told_owner: true",
                ));
            };
            Ok(WorkToolCall::ActionItemResolve { item, resolution })
        }
        _ => Err(WorkToolRejection::new(
            "SUPERVISOR_WORK_UNKNOWN_ACTION",
            "the work request names no known action",
        )),
    }
}

fn session_ref(raw: &str) -> Result<SessionRef, WorkToolRejection> {
    SessionRef::parse(raw)
        .map_err(|error| WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RememberPayload {
    text: String,
    #[serde(default)]
    replaces: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ForgetMemoryPayload {
    memory_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecallPayload {
    #[serde(default)]
    query: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BacklogAddPayload {
    title: String,
    requirements: Vec<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    checks: Vec<Value>,
    #[serde(default)]
    priority: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BacklogListPayload {
    #[serde(default)]
    include_closed: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BacklogUpdatePayload {
    item_id: String,
    #[serde(default)]
    priority: Option<i64>,
    #[serde(default)]
    cancel: bool,
    #[serde(default)]
    answer: bool,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitPayload {
    title: String,
    requirements: Vec<String>,
    #[serde(default)]
    worker: Option<WorkerPreference>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    /// Optional, so an engine that sends only `title`/`requirements`/`worker` still parses.
    #[serde(default)]
    checks: Vec<Value>,
    /// The parts of a `submit_plan`.
    #[serde(default)]
    parts: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct StatusPayload {
    #[serde(default)]
    goal_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CorrectPayload {
    goal_id: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CancelPayload {
    goal_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GoalVerdictPayload {
    goal_id: String,
    attempt: String,
    verdict: Verdict,
    reason: String,
    #[serde(default)]
    operations: Vec<OperationClass>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionItemPayload {
    item: String,
    #[serde(default)]
    goal: Option<String>,
    #[serde(default)]
    dismissed: Option<String>,
    #[serde(default)]
    told_owner: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReadPayload {
    session_ref: String,
    #[serde(default)]
    lines: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AnswerPayload {
    session_ref: String,
    prompt_id: String,
    #[serde(default)]
    screen_revision: Option<String>,
    option_index: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SendPayload {
    session_ref: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct StopPayload {
    session_ref: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RecommendPayload {
    question_id: String,
    option_index: usize,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectivePayload {
    text: String,
    #[serde(default)]
    effect: Option<Value>,
}
