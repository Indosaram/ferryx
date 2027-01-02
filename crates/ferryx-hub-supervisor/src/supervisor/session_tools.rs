//! The session work tools: what a supervisor conversation may do to the fleet's agent sessions,
//! whichever harness it runs on.
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::panel_contract::{FleetSession, PendingPrompt, SessionControl};
use super::work_call::{WorkToolCall, WorkToolRejection, MAX_READ_LINES};
use crate::error::HubError;

/// The fleet the session tools list and look prompts up in.
#[async_trait]
pub trait FleetSource: Send + Sync {
    async fn list(&self) -> Result<Vec<FleetSession>, HubError>;
}

/// The decision gate for an answer the supervisor itself initiates. Owner taps on a card never
/// pass through it.
#[async_trait]
pub trait AnswerGate: Send + Sync {
    /// `Err(reason)` refuses to answer `prompt` of `session` with option `option_index`.
    async fn allow(
        &self,
        session: &FleetSession,
        prompt: &PendingPrompt,
        option_index: usize,
    ) -> Result<(), String>;
}

/// The default gate: with no decision installed the supervisor answers nothing by itself.
/// Production installs [`crate::supervisor::autonomy::DecisionGate`].
pub struct RefuseUnlearned;

#[async_trait]
impl AnswerGate for RefuseUnlearned {
    async fn allow(
        &self,
        _session: &FleetSession,
        _prompt: &PendingPrompt,
        _option_index: usize,
    ) -> Result<(), String> {
        Err("no answer decision is installed; the owner decides".to_owned())
    }
}

/// Executes the session work tools over agent control. Constructed with its dependencies like
/// the other work-tool services; the answer gate defaults to [`RefuseUnlearned`].
pub struct SessionTools {
    control: Arc<dyn SessionControl>,
    fleet: Arc<dyn FleetSource>,
    gate: Arc<dyn AnswerGate>,
}

impl SessionTools {
    pub fn new(control: Arc<dyn SessionControl>, fleet: Arc<dyn FleetSource>) -> Self {
        Self {
            control,
            fleet,
            gate: Arc::new(RefuseUnlearned),
        }
    }

    pub fn with_gate(mut self, gate: Arc<dyn AnswerGate>) -> Self {
        self.gate = gate;
        self
    }

    /// Every session of the fleet, as the list tool reports it.
    pub async fn fleet(&self) -> Result<Vec<FleetSession>, HubError> {
        self.fleet.list().await
    }

    /// Runs one session call; any other call is rejected as not a session tool.
    pub async fn execute(&self, call: WorkToolCall) -> Result<Value, WorkToolRejection> {
        let failed = |error: HubError| {
            WorkToolRejection::new("SUPERVISOR_SESSION_FAILED", &error.to_string())
        };
        match call {
            WorkToolCall::ListSessions => {
                let sessions = self.fleet().await.map_err(failed)?;
                Ok(json!({ "sessions": sessions }))
            }
            WorkToolCall::ReadSession { session_ref, lines } => {
                let lines = lines.clamp(1, MAX_READ_LINES);
                let tail = self
                    .control
                    .read_tail(&session_ref, lines)
                    .await
                    .map_err(failed)?;
                Ok(json!({ "sessionRef": session_ref, "tail": tail }))
            }
            WorkToolCall::AnswerPrompt {
                session_ref,
                prompt_id,
                screen_revision,
                option_index,
            } => {
                let sessions = self.fleet.list().await.map_err(failed)?;
                let not_found = || {
                    WorkToolRejection::new(
                        "SUPERVISOR_PROMPT_NOT_FOUND",
                        "the session has no such pending prompt",
                    )
                };
                let session = sessions
                    .iter()
                    .find(|session| session.session_ref == session_ref)
                    .ok_or_else(not_found)?;
                let prompt = session
                    .pending_prompt
                    .as_ref()
                    .filter(|prompt| prompt.prompt_id == prompt_id)
                    .ok_or_else(not_found)?;
                if option_index >= prompt.options.len() {
                    return Err(WorkToolRejection::new(
                        "SUPERVISOR_WORK_INVALID",
                        "optionIndex is not an option of the prompt",
                    ));
                }
                self.gate
                    .allow(session, prompt, option_index)
                    .await
                    .map_err(|reason| {
                        WorkToolRejection::new("SUPERVISOR_ANSWER_REFUSED", &reason)
                    })?;
                self.control
                    .answer(
                        &session_ref,
                        &prompt_id,
                        screen_revision.as_deref(),
                        option_index,
                    )
                    .await
                    .map_err(failed)?;
                Ok(json!({ "ok": true, "sessionRef": session_ref, "optionIndex": option_index }))
            }
            WorkToolCall::SendToSession { session_ref, text } => {
                self.control
                    .send(&session_ref, &text)
                    .await
                    .map_err(failed)?;
                Ok(json!({ "ok": true, "sessionRef": session_ref }))
            }
            WorkToolCall::StopSession { session_ref } => {
                self.control.stop(&session_ref).await.map_err(failed)?;
                Ok(json!({ "ok": true, "sessionRef": session_ref }))
            }
            WorkToolCall::Submit { .. }
            | WorkToolCall::SubmitPlan { .. }
            | WorkToolCall::Status { .. }
            | WorkToolCall::Correct { .. }
            | WorkToolCall::Cancel { .. }
            | WorkToolCall::RecommendOption { .. }
            | WorkToolCall::Secretary(_)
            | WorkToolCall::Memory(_)
            | WorkToolCall::Directive { .. }
            | WorkToolCall::BacklogAdd { .. }
            | WorkToolCall::BacklogList { .. }
            | WorkToolCall::BacklogUpdate { .. }
            | WorkToolCall::GoalVerdict { .. }
            | WorkToolCall::ActionItemResolve { .. } => Err(WorkToolRejection::new(
                "SUPERVISOR_WORK_INVALID",
                "not a session tool",
            )),
        }
    }
}
