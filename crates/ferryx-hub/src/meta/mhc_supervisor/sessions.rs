use super::*;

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
            | WorkToolCall::RecommendOption { .. }
            | WorkToolCall::Secretary(_)
            | WorkToolCall::Directive { .. } => Err(WorkToolRejection::new(
                "SUPERVISOR_WORK_INVALID",
                "not a session tool",
            )),
        }
    }
}

/// The owner memory requests the engine serves on a memory-write-enabled session (mhc
/// `owner_memory.rs`, behind the `memory_receipts` and `memory_forget` capabilities).
pub const OWNER_MEMORY_REQUESTS: [&str; 3] = ["memory_receipts", "memory_forget", "memory_correct"];

/// Why an owner memory request did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryRequestError {
    /// The engine refused it with its own typed code (`receipt_not_found`, `source_conflict`,
    /// `memory_content_retained`, ...). Nothing more is known; it is not retried.
    Refused { code: String, message: String },
    /// The engine could not be reached or broke the contract.
    Fault(SupervisorFault),
}

impl std::fmt::Display for MemoryRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { code, message } => write!(formatter, "{code}: {message}"),
            Self::Fault(fault) => write!(formatter, "{}: {fault}", fault.code()),
        }
    }
}

/// Native owner memory as the hub's request service uses it: receipt-backed teach, forget,
/// correct and listing, and owner-ingest of authenticated owner text.
#[async_trait]
pub trait OwnerMemory: Send + Sync {
    /// One owner memory extension request ([`OWNER_MEMORY_REQUESTS`]) on the owner-ingest
    /// session, the only memory-write-enabled role.
    async fn memory_request(&self, name: &str, data: Value) -> Result<Value, MemoryRequestError>;
    /// Authenticated owner-authored text for learning, once per source message.
    async fn ingest_owner_text(
        &self,
        source_message_id: &str,
        text: &str,
    ) -> Result<IngestOutcome, SupervisorFault>;
}

#[async_trait]
impl OwnerMemory for MhcSupervisor {
    async fn memory_request(&self, name: &str, data: Value) -> Result<Value, MemoryRequestError> {
        self.owner_memory(name, data).await
    }

    async fn ingest_owner_text(
        &self,
        source_message_id: &str,
        text: &str,
    ) -> Result<IngestOutcome, SupervisorFault> {
        self.ingest_owner(source_message_id, text).await
    }
}

/// What an owner ingest did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    Learned {
        reply: String,
    },
    /// The source message was already ingested; nothing was sent.
    Duplicate,
}
