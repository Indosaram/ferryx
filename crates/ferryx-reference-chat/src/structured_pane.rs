//! Optional dual-mode structured session contract for user panes.
//!
//! Ferryx remains PTY-first by default (`PaneExecutionMode::Pty`). A user pane can
//! optionally opt into `PaneExecutionMode::Structured` to run turn-structured agent
//! sessions inside a managed worktree, switch models or harnesses mid-thread with a
//! bounded handoff summary, track exact per-turn and cumulative token/cost totals,
//! and drop back into a live `libghostty-vt` PTY at any moment via
//! [`StructuredPaneController::drop_to_pty_descriptor`] /
//! [`StructuredPaneController::drop_to_pty`].

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use ferryx_foundation::agent_session::{AgentProviderSession, AgentProviderSessionKey};
use ferryx_foundation::worktree_naming;
use ferryx_terminal::shell::resolve_agent_resume_plan;
use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;

/// Default maximum UTF-8 byte length of a serialized mid-thread handoff summary.
pub const DEFAULT_HANDOFF_MAX_BYTES: usize = 8 * 1024;

/// Maximum characters retained for an individual user/assistant excerpt inside a
/// handoff summary before trimming.
const HANDOFF_EXCERPT_MAX_CHARS: usize = 600;

/// Scale used for exact integer USD cost accumulation (1 nanodollar = $1e-9),
/// preventing IEEE-754 floating-point drift across multi-turn sessions.
const NANODOLLARS_PER_USD: f64 = 1_000_000_000.0;

/// Execution mode for a user pane. Defaults to [`PaneExecutionMode::Pty`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum PaneExecutionMode {
    #[default]
    Pty,
    #[serde(rename_all = "camelCase")]
    Structured {
        harness_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },
}

impl PaneExecutionMode {
    pub fn is_pty(&self) -> bool {
        matches!(self, Self::Pty)
    }

    pub fn is_structured(&self) -> bool {
        matches!(self, Self::Structured { .. })
    }

    pub fn harness_id(&self) -> Option<&str> {
        match self {
            Self::Pty => None,
            Self::Structured { harness_id, .. } => Some(harness_id.as_str()),
        }
    }

    pub fn model_id(&self) -> Option<&str> {
        match self {
            Self::Pty => None,
            Self::Structured { model_id, .. } => model_id.as_deref(),
        }
    }

    pub fn effort(&self) -> Option<&str> {
        match self {
            Self::Pty => None,
            Self::Structured { effort, .. } => effort.as_deref(),
        }
    }

    pub fn thread_id(&self) -> Option<&str> {
        match self {
            Self::Pty => None,
            Self::Structured { thread_id, .. } => thread_id.as_deref(),
        }
    }
}

/// Token and cost accounting for a single turn (or one usage delta inside a turn).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    /// USD cost when reported by the harness (`None` when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

impl TurnUsage {
    /// Builds a usage record when the host reports only an aggregate token count
    /// (matching `ferryx_hub_supervisor::supervisor::orchestration::RunEvent::Usage`).
    pub fn from_total_tokens(total_tokens: u64) -> Self {
        Self {
            total_tokens,
            ..Self::default()
        }
    }

    /// Builds a full token + cost usage record. If `total_tokens` is omitted (`0`),
    /// computes it as the saturating sum of the token buckets.
    pub fn new(
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        cost_usd: Option<f64>,
    ) -> Self {
        let total_tokens = input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        Self {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            total_tokens,
            cost_usd: sanitize_cost_usd(cost_usd),
        }
    }

    /// Returns `total_tokens` when explicitly provided, otherwise the saturating sum
    /// of the individual token buckets.
    pub fn effective_total_tokens(&self) -> u64 {
        if self.total_tokens > 0 {
            self.total_tokens
        } else {
            self.input_tokens
                .saturating_add(self.output_tokens)
                .saturating_add(self.cache_read_tokens)
                .saturating_add(self.cache_write_tokens)
        }
    }

    /// Returns a copy with `total_tokens` populated and `cost_usd` sanitized.
    pub fn normalized(&self) -> Self {
        Self {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            total_tokens: self.effective_total_tokens(),
            cost_usd: sanitize_cost_usd(self.cost_usd),
        }
    }

    /// Accumulates another usage sample into `self` with exact nanodollar summation.
    pub fn accumulate(&mut self, other: &Self) {
        let other = other.normalized();
        let current_total = self.effective_total_tokens();
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.total_tokens = current_total.saturating_add(other.total_tokens);
        self.cost_usd = sum_cost_usd(self.cost_usd, other.cost_usd);
    }

    pub fn is_empty(&self) -> bool {
        self.effective_total_tokens() == 0 && sanitize_cost_usd(self.cost_usd).is_none()
    }
}

/// Recorded per-turn usage attribution inside [`CumulativeUsage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedTurnUsage {
    pub turn_id: String,
    pub harness_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    pub usage: TurnUsage,
}

/// Cumulative token and USD cost totals across all turns of a structured pane,
/// including across mid-thread model/harness switches.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CumulativeUsage {
    pub turn_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cost_usd: Option<f64>,
    #[serde(default)]
    pub per_turn: Vec<RecordedTurnUsage>,
}

impl CumulativeUsage {
    pub fn record_turn(
        &mut self,
        turn_id: impl Into<String>,
        harness_id: impl Into<String>,
        model_id: Option<String>,
        usage: TurnUsage,
    ) {
        let normalized = usage.normalized();
        self.turn_count = self.turn_count.saturating_add(1);
        self.input_tokens = self.input_tokens.saturating_add(normalized.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(normalized.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(normalized.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(normalized.cache_write_tokens);
        self.total_tokens = self.total_tokens.saturating_add(normalized.total_tokens);
        self.total_cost_usd = sum_cost_usd(self.total_cost_usd, normalized.cost_usd);
        self.per_turn.push(RecordedTurnUsage {
            turn_id: turn_id.into(),
            harness_id: harness_id.into(),
            model_id,
            usage: normalized,
        });
    }

    /// Produces a non-mutating snapshot that includes an in-flight turn's accumulated usage.
    pub fn preview_with_pending(&self, pending: &TurnUsage) -> Self {
        let normalized = pending.normalized();
        let mut preview = self.clone();
        preview.input_tokens = preview.input_tokens.saturating_add(normalized.input_tokens);
        preview.output_tokens = preview
            .output_tokens
            .saturating_add(normalized.output_tokens);
        preview.cache_read_tokens = preview
            .cache_read_tokens
            .saturating_add(normalized.cache_read_tokens);
        preview.cache_write_tokens = preview
            .cache_write_tokens
            .saturating_add(normalized.cache_write_tokens);
        preview.total_tokens = preview.total_tokens.saturating_add(normalized.total_tokens);
        preview.total_cost_usd = sum_cost_usd(preview.total_cost_usd, normalized.cost_usd);
        preview
    }
}

fn sanitize_cost_usd(value: Option<f64>) -> Option<f64> {
    value.filter(|cost| cost.is_finite() && *cost >= 0.0)
}

fn usd_to_nanodollars(value: Option<f64>) -> Option<u64> {
    sanitize_cost_usd(value).map(|cost| (cost * NANODOLLARS_PER_USD).round() as u64)
}

fn nanodollars_to_usd(nanos: u64) -> f64 {
    nanos as f64 / NANODOLLARS_PER_USD
}

fn sum_cost_usd(left: Option<f64>, right: Option<f64>) -> Option<f64> {
    match (usd_to_nanodollars(left), usd_to_nanodollars(right)) {
        (None, None) => None,
        (Some(a), None) => Some(nanodollars_to_usd(a)),
        (None, Some(b)) => Some(nanodollars_to_usd(b)),
        (Some(a), Some(b)) => Some(nanodollars_to_usd(a.saturating_add(b))),
    }
}

/// Streamed turn events emitted by [`StructuredPaneController`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum StructuredTurnEvent {
    Delta {
        turn_id: String,
        text: String,
    },
    ToolCall {
        turn_id: String,
        call_id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
    },
    ToolResult {
        turn_id: String,
        call_id: String,
        name: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    Usage {
        turn_id: String,
        usage: TurnUsage,
        cumulative: CumulativeUsage,
    },
    ApprovalRequest {
        turn_id: String,
        request_id: String,
        prompt: Value,
    },
    Completed {
        turn_id: String,
        response: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
        usage: TurnUsage,
        cumulative: CumulativeUsage,
    },
    Error {
        turn_id: String,
        code: String,
        message: String,
    },
}

/// Request to switch model or harness mid-thread in the same managed worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MidThreadSwitchRequest {
    pub from_harness: String,
    pub to_harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_model: Option<String>,
    pub handoff_summary: String,
}

/// Result of applying a [`MidThreadSwitchRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MidThreadSwitchOutcome {
    pub mode: PaneExecutionMode,
    /// True when the switch crossed harnesses and started a fresh harness thread
    /// seeded with a bounded handoff summary.
    pub cross_harness: bool,
    /// True when the prior harness thread was preserved (same-harness model switch).
    pub preserved_thread: bool,
    /// Exact bounded handoff summary queued for the next turn (empty on same-harness switches).
    pub queued_handoff_summary: Option<String>,
}

/// Descriptor for transitioning a structured pane into a live `libghostty-vt` PTY.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DropToPtyDescriptor {
    /// Exact worktree working directory for the PTY.
    pub cwd: String,
    /// Managed worktree slug inferred via `ferryx_foundation::worktree_naming`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_slug: Option<String>,
    /// Agent/harness id to launch in the PTY.
    pub agent_id: String,
    /// Native provider conversation/session id when resuming the same harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    /// Authoritative provider session reference for Ferryx's PTY resume path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session: Option<AgentProviderSession>,
    /// Native CLI program resolved via `ferryx_terminal::shell::resolve_agent_resume_plan`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_program: Option<String>,
    /// Native CLI resume argv (e.g. `["--resume", "<id>"]` for Claude, `["resume", "<id>"]` for Codex).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resume_args: Vec<String>,
    /// Optional model id carried over from the structured session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Optional reasoning effort carried over from the structured session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// True when `resume_program` + `resume_args` perform a native resume of the active conversation.
    pub native_resume: bool,
    /// Bounded handoff summary when dropping to a *different* harness (or when native resume is unavailable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_summary: Option<String>,
}

/// Capabilities reported by a structured agent harness (mirrors `orchestration::HarnessInfo`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuredHarnessInfo {
    pub id: String,
    pub label: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    pub steer: bool,
    pub resume: bool,
    pub images: bool,
    pub mcp: bool,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub efforts: Vec<String>,
}

/// Run request dispatched to a [`StructuredAgentHost`] (mirrors `orchestration::RunRequest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredRunRequest {
    pub run_id: String,
    pub harness_id: String,
    pub model: Option<String>,
    pub cwd: String,
    pub prompt: String,
    pub thread: Option<String>,
    pub image_paths: Vec<String>,
    pub env: Vec<(String, String)>,
    pub permission: Option<String>,
    pub effort: Option<String>,
    pub vault_access: bool,
}

/// Raw host events returned by [`StructuredAgentHost::run`] (isomorphic to `orchestration::RunEvent`
/// with optional structured tool payloads and detailed token/cost usage).
#[derive(Debug, Clone, PartialEq)]
pub enum StructuredHostEvent {
    Started {
        thread_id: String,
    },
    Text(String),
    ToolStart {
        id: String,
        name: String,
        input: Option<Value>,
    },
    ToolEnd {
        id: String,
        name: String,
        ok: bool,
        output: Option<String>,
    },
    NeedsAnswer {
        request_id: String,
        prompt: Value,
    },
    Usage(TurnUsage),
    Ended(StructuredRunEnd),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StructuredRunEnd {
    Succeeded { response: String },
    Failed { code: String, message: String },
    Stopped,
}

/// Errors produced by [`StructuredPaneController`] and [`StructuredAgentHost`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StructuredPaneError {
    InvalidWorktree { cwd: String, reason: String },
    HarnessUnavailable { harness_id: String, reason: String },
    HarnessMismatch { expected: String, actual: String },
    NotInStructuredMode,
    TurnAlreadyRunning { turn_id: String },
    NoActiveThread,
    EmptyPrompt,
    Host { code: String, message: String },
}

impl StructuredPaneError {
    pub fn code(&self) -> &str {
        match self {
            Self::InvalidWorktree { .. } => "INVALID_WORKTREE",
            Self::HarnessUnavailable { .. } => "HARNESS_UNAVAILABLE",
            Self::HarnessMismatch { .. } => "HARNESS_MISMATCH",
            Self::NotInStructuredMode => "NOT_IN_STRUCTURED_MODE",
            Self::TurnAlreadyRunning { .. } => "TURN_ALREADY_RUNNING",
            Self::NoActiveThread => "NO_ACTIVE_THREAD",
            Self::EmptyPrompt => "EMPTY_PROMPT",
            Self::Host { code, .. } => code.as_str(),
        }
    }

    pub fn host(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Host {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for StructuredPaneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWorktree { cwd, reason } => {
                write!(f, "invalid worktree '{cwd}': {reason}")
            }
            Self::HarnessUnavailable { harness_id, reason } => {
                write!(f, "harness '{harness_id}' is unavailable: {reason}")
            }
            Self::HarnessMismatch { expected, actual } => {
                write!(
                    f,
                    "harness switch mismatch: expected active harness '{expected}', got '{actual}'"
                )
            }
            Self::NotInStructuredMode => write!(f, "pane is not in structured execution mode"),
            Self::TurnAlreadyRunning { turn_id } => {
                write!(f, "structured turn '{turn_id}' is already running")
            }
            Self::NoActiveThread => write!(f, "no active structured thread"),
            Self::EmptyPrompt => write!(f, "prompt cannot be empty"),
            Self::Host { code, message } => write!(f, "host error [{code}]: {message}"),
        }
    }
}

impl std::error::Error for StructuredPaneError {}

/// Async host trait matching `ferryx_hub_supervisor::supervisor::orchestration::AgentHost`.
///
/// Runtime adapters (`FapHost`, `WindowsAgentHost`, or an `AgentHost` bridge) implement
/// this trait directly; unit tests supply deterministic in-memory mocks.
pub trait StructuredAgentHost: Send + Sync {
    fn harnesses<'a>(
        &'a self,
    ) -> BoxFuture<'a, Result<Vec<StructuredHarnessInfo>, StructuredPaneError>>;

    fn run<'a>(
        &'a self,
        request: StructuredRunRequest,
    ) -> BoxFuture<'a, Result<mpsc::Receiver<StructuredHostEvent>, StructuredPaneError>>;

    fn steer<'a>(
        &'a self,
        thread_id: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, Result<(), StructuredPaneError>>;

    fn answer<'a>(
        &'a self,
        thread_id: &'a str,
        request_id: &'a str,
        answer: Value,
    ) -> BoxFuture<'a, Result<(), StructuredPaneError>>;

    fn stop<'a>(&'a self, thread_id: &'a str) -> BoxFuture<'a, Result<(), StructuredPaneError>>;

    fn close<'a>(&'a self, thread_id: &'a str) -> BoxFuture<'a, Result<(), StructuredPaneError>>;
}

impl<H: StructuredAgentHost + ?Sized> StructuredAgentHost for Arc<H> {
    fn harnesses<'a>(
        &'a self,
    ) -> BoxFuture<'a, Result<Vec<StructuredHarnessInfo>, StructuredPaneError>> {
        (**self).harnesses()
    }

    fn run<'a>(
        &'a self,
        request: StructuredRunRequest,
    ) -> BoxFuture<'a, Result<mpsc::Receiver<StructuredHostEvent>, StructuredPaneError>> {
        (**self).run(request)
    }

    fn steer<'a>(
        &'a self,
        thread_id: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, Result<(), StructuredPaneError>> {
        (**self).steer(thread_id, text)
    }

    fn answer<'a>(
        &'a self,
        thread_id: &'a str,
        request_id: &'a str,
        answer: Value,
    ) -> BoxFuture<'a, Result<(), StructuredPaneError>> {
        (**self).answer(thread_id, request_id, answer)
    }

    fn stop<'a>(&'a self, thread_id: &'a str) -> BoxFuture<'a, Result<(), StructuredPaneError>> {
        (**self).stop(thread_id)
    }

    fn close<'a>(&'a self, thread_id: &'a str) -> BoxFuture<'a, Result<(), StructuredPaneError>> {
        (**self).close(thread_id)
    }
}

/// Specification for launching a structured user chat pane in a managed worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredPaneLaunchSpec {
    pub pane_id: String,
    pub workspace_id: String,
    pub worktree_cwd: String,
    pub worktree_slug: Option<String>,
    pub harness_id: String,
    pub model_id: Option<String>,
    pub effort: Option<String>,
    pub permission: Option<String>,
    pub resume_thread_id: Option<String>,
    pub env: Vec<(String, String)>,
    pub vault_access: bool,
}

impl StructuredPaneLaunchSpec {
    pub fn new(
        pane_id: impl Into<String>,
        workspace_id: impl Into<String>,
        worktree_cwd: impl Into<String>,
        harness_id: impl Into<String>,
    ) -> Self {
        Self {
            pane_id: pane_id.into(),
            workspace_id: workspace_id.into(),
            worktree_cwd: worktree_cwd.into(),
            worktree_slug: None,
            harness_id: harness_id.into(),
            model_id: None,
            effort: None,
            permission: None,
            resume_thread_id: None,
            env: Vec::new(),
            vault_access: false,
        }
    }
}

/// Recorded tool invocation within a structured turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuredToolCallRecord {
    pub call_id: String,
    pub name: String,
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_excerpt: Option<String>,
}

/// Status of a settled structured turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum StructuredTurnStatus {
    Completed,
    Failed { code: String, message: String },
    Stopped,
}

/// Immutable history record of one structured turn in a user pane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuredTurnRecord {
    pub turn_id: String,
    pub harness_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub prompt: String,
    pub response: String,
    #[serde(default)]
    pub tool_calls: Vec<StructuredToolCallRecord>,
    pub usage: TurnUsage,
    pub status: StructuredTurnStatus,
    pub handoff_injected: bool,
}

/// Outcome returned by [`StructuredPaneController::run_turn`].
#[derive(Debug, Clone, PartialEq)]
pub struct CompletedTurn {
    pub turn: StructuredTurnRecord,
    pub events: Vec<StructuredTurnEvent>,
    pub cumulative_usage: CumulativeUsage,
}

#[derive(Debug, Clone)]
struct ActiveTurnState {
    turn_id: String,
    thread_id: Option<String>,
    pending_approvals: Vec<String>,
}

#[derive(Debug)]
struct PaneState {
    pane_id: String,
    workspace_id: String,
    cwd: String,
    worktree_slug: Option<String>,
    mode: PaneExecutionMode,
    permission: Option<String>,
    env: Vec<(String, String)>,
    vault_access: bool,
    turns: Vec<StructuredTurnRecord>,
    handoffs: Vec<MidThreadSwitchRequest>,
    pending_handoff: Option<String>,
    cumulative_usage: CumulativeUsage,
    active_turn: Option<ActiveTurnState>,
    handoff_max_bytes: usize,
    next_turn_seq: u64,
}

/// Controller for optional dual-mode (PTY / Structured) execution on a single user pane.
pub struct StructuredPaneController<H: StructuredAgentHost> {
    host: Arc<H>,
    state: Arc<Mutex<PaneState>>,
}

impl<H: StructuredAgentHost> Clone for StructuredPaneController<H> {
    fn clone(&self) -> Self {
        Self {
            host: Arc::clone(&self.host),
            state: Arc::clone(&self.state),
        }
    }
}

impl<H: StructuredAgentHost + 'static> StructuredPaneController<H> {
    /// Creates a pane controller in the default [`PaneExecutionMode::Pty`] mode.
    pub fn new(
        host: H,
        pane_id: impl Into<String>,
        workspace_id: impl Into<String>,
        worktree_cwd: impl Into<String>,
        worktree_slug: Option<String>,
    ) -> Result<Self, StructuredPaneError> {
        let cwd = validate_worktree_cwd(&worktree_cwd.into())?;
        let resolved_slug = resolve_worktree_slug(worktree_slug.as_deref(), &cwd);
        Ok(Self {
            host: Arc::new(host),
            state: Arc::new(Mutex::new(PaneState {
                pane_id: pane_id.into(),
                workspace_id: workspace_id.into(),
                cwd,
                worktree_slug: resolved_slug,
                mode: PaneExecutionMode::Pty,
                permission: None,
                env: Vec::new(),
                vault_access: false,
                turns: Vec::new(),
                handoffs: Vec::new(),
                pending_handoff: None,
                cumulative_usage: CumulativeUsage::default(),
                active_turn: None,
                handoff_max_bytes: DEFAULT_HANDOFF_MAX_BYTES,
                next_turn_seq: 0,
            })),
        })
    }

    /// Launches a user chat pane directly in [`PaneExecutionMode::Structured`] inside a
    /// managed worktree after verifying harness availability.
    pub async fn launch_structured(
        host: H,
        spec: StructuredPaneLaunchSpec,
    ) -> Result<Self, StructuredPaneError> {
        let controller = Self::new(
            host,
            spec.pane_id,
            spec.workspace_id,
            spec.worktree_cwd,
            spec.worktree_slug,
        )?;
        controller
            .enter_structured(
                spec.harness_id,
                spec.model_id,
                spec.effort,
                spec.permission,
                spec.resume_thread_id,
                spec.env,
                spec.vault_access,
            )
            .await?;
        Ok(controller)
    }

    /// Overrides the maximum byte bound for generated mid-thread handoff summaries.
    pub fn set_handoff_max_bytes(&self, max_bytes: usize) {
        self.state.lock().handoff_max_bytes = max_bytes.max(128);
    }

    pub fn pane_id(&self) -> String {
        self.state.lock().pane_id.clone()
    }

    pub fn workspace_id(&self) -> String {
        self.state.lock().workspace_id.clone()
    }

    pub fn cwd(&self) -> String {
        self.state.lock().cwd.clone()
    }

    pub fn worktree_slug(&self) -> Option<String> {
        self.state.lock().worktree_slug.clone()
    }

    pub fn execution_mode(&self) -> PaneExecutionMode {
        self.state.lock().mode.clone()
    }

    pub fn turns(&self) -> Vec<StructuredTurnRecord> {
        self.state.lock().turns.clone()
    }

    pub fn handoff_history(&self) -> Vec<MidThreadSwitchRequest> {
        self.state.lock().handoffs.clone()
    }

    pub fn cumulative_usage(&self) -> CumulativeUsage {
        self.state.lock().cumulative_usage.clone()
    }

    pub fn is_turn_running(&self) -> bool {
        self.state.lock().active_turn.is_some()
    }

    pub fn pending_approval_ids(&self) -> Vec<String> {
        self.state
            .lock()
            .active_turn
            .as_ref()
            .map(|active| active.pending_approvals.clone())
            .unwrap_or_default()
    }

    /// Lists harnesses currently advertised by the underlying host.
    pub async fn available_harnesses(
        &self,
    ) -> Result<Vec<StructuredHarnessInfo>, StructuredPaneError> {
        self.host.harnesses().await
    }

    /// Switches the pane from [`PaneExecutionMode::Pty`] into [`PaneExecutionMode::Structured`].
    #[allow(clippy::too_many_arguments)]
    pub async fn enter_structured(
        &self,
        harness_id: impl Into<String>,
        model_id: Option<String>,
        effort: Option<String>,
        permission: Option<String>,
        resume_thread_id: Option<String>,
        env: Vec<(String, String)>,
        vault_access: bool,
    ) -> Result<PaneExecutionMode, StructuredPaneError> {
        let harness_id = normalize_harness_id(&harness_id.into())?;
        self.ensure_harness_available(&harness_id).await?;

        let mut guard = self.state.lock();
        if let Some(active) = &guard.active_turn {
            return Err(StructuredPaneError::TurnAlreadyRunning {
                turn_id: active.turn_id.clone(),
            });
        }
        let next_mode = PaneExecutionMode::Structured {
            harness_id,
            model_id: trim_non_empty(model_id),
            effort: trim_non_empty(effort),
            thread_id: trim_non_empty(resume_thread_id),
        };
        guard.mode = next_mode.clone();
        guard.permission = trim_non_empty(permission);
        guard.env = env;
        guard.vault_access = vault_access;
        Ok(next_mode)
    }

    /// Starts one structured turn and returns a bounded stream of [`StructuredTurnEvent`]s.
    ///
    /// While events stream, callers may concurrently invoke [`Self::answer_approval`],
    /// [`Self::steer`], or [`Self::stop_turn`].
    pub async fn start_turn(
        &self,
        prompt: impl Into<String>,
    ) -> Result<mpsc::Receiver<StructuredTurnEvent>, StructuredPaneError> {
        let raw_prompt = prompt.into();
        if raw_prompt.trim().is_empty() {
            return Err(StructuredPaneError::EmptyPrompt);
        }

        let (
            turn_id,
            harness_id,
            model_id,
            effort,
            thread_id,
            cwd,
            permission,
            env,
            vault_access,
            pending_handoff,
        ) = {
            let mut guard = self.state.lock();
            if let Some(active) = &guard.active_turn {
                return Err(StructuredPaneError::TurnAlreadyRunning {
                    turn_id: active.turn_id.clone(),
                });
            }
            let (harness_id, model_id, effort, thread_id) = match &guard.mode {
                PaneExecutionMode::Pty => return Err(StructuredPaneError::NotInStructuredMode),
                PaneExecutionMode::Structured {
                    harness_id,
                    model_id,
                    effort,
                    thread_id,
                } => (
                    harness_id.clone(),
                    model_id.clone(),
                    effort.clone(),
                    thread_id.clone(),
                ),
            };
            guard.next_turn_seq = guard.next_turn_seq.saturating_add(1);
            let turn_id = format!("turn-{}", guard.next_turn_seq);
            let pending_handoff = guard.pending_handoff.take();
            guard.active_turn = Some(ActiveTurnState {
                turn_id: turn_id.clone(),
                thread_id: thread_id.clone(),
                pending_approvals: Vec::new(),
            });
            (
                turn_id,
                harness_id,
                model_id,
                effort,
                thread_id,
                guard.cwd.clone(),
                guard.permission.clone(),
                guard.env.clone(),
                guard.vault_access,
                pending_handoff,
            )
        };

        let handoff_injected = pending_handoff.is_some();
        let prompt_for_host = match &pending_handoff {
            Some(summary) if !summary.trim().is_empty() => format!(
                "[Mid-thread handoff context]\n{}\n\n[User request]\n{}",
                summary.trim(),
                raw_prompt
            ),
            _ => raw_prompt.clone(),
        };

        let run_request = StructuredRunRequest {
            run_id: turn_id.clone(),
            harness_id: harness_id.clone(),
            model: model_id.clone(),
            cwd,
            prompt: prompt_for_host,
            thread: thread_id.clone(),
            image_paths: Vec::new(),
            env,
            permission: if thread_id.is_none() {
                permission
            } else {
                None
            },
            effort,
            vault_access,
        };

        let mut host_rx = match self.host.run(run_request).await {
            Ok(rx) => rx,
            Err(error) => {
                let mut guard = self.state.lock();
                guard.active_turn = None;
                if pending_handoff.is_some() {
                    guard.pending_handoff = pending_handoff;
                }
                return Err(error);
            }
        };

        let (event_tx, event_rx) = mpsc::channel(256);
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let mut response_buf = String::new();
            let mut tool_calls: Vec<StructuredToolCallRecord> = Vec::new();
            let mut turn_usage = TurnUsage::default();
            let mut current_thread_id = thread_id;
            let mut settled = false;

            while let Some(host_event) = host_rx.recv().await {
                match host_event {
                    StructuredHostEvent::Started { thread_id } => {
                        let cleaned = thread_id.trim().to_string();
                        if !cleaned.is_empty() {
                            current_thread_id = Some(cleaned.clone());
                            let mut guard = state.lock();
                            if let PaneExecutionMode::Structured {
                                thread_id: slot, ..
                            } = &mut guard.mode
                            {
                                *slot = Some(cleaned.clone());
                            }
                            if let Some(active) = &mut guard.active_turn {
                                active.thread_id = Some(cleaned);
                            }
                        }
                    }
                    StructuredHostEvent::Text(text) => {
                        response_buf.push_str(&text);
                        let _ = event_tx
                            .send(StructuredTurnEvent::Delta {
                                turn_id: turn_id.clone(),
                                text,
                            })
                            .await;
                    }
                    StructuredHostEvent::ToolStart { id, name, input } => {
                        tool_calls.push(StructuredToolCallRecord {
                            call_id: id.clone(),
                            name: name.clone(),
                            ok: None,
                            output_excerpt: None,
                        });
                        let _ = event_tx
                            .send(StructuredTurnEvent::ToolCall {
                                turn_id: turn_id.clone(),
                                call_id: id,
                                name,
                                input,
                            })
                            .await;
                    }
                    StructuredHostEvent::ToolEnd {
                        id,
                        name,
                        ok,
                        output,
                    } => {
                        let excerpt = output
                            .as_deref()
                            .map(|text| truncate_chars(text.trim(), 200));
                        if let Some(existing) =
                            tool_calls.iter_mut().rev().find(|call| call.call_id == id)
                        {
                            existing.ok = Some(ok);
                            existing.output_excerpt = excerpt;
                        } else {
                            tool_calls.push(StructuredToolCallRecord {
                                call_id: id.clone(),
                                name: name.clone(),
                                ok: Some(ok),
                                output_excerpt: excerpt,
                            });
                        }
                        let _ = event_tx
                            .send(StructuredTurnEvent::ToolResult {
                                turn_id: turn_id.clone(),
                                call_id: id,
                                name,
                                ok,
                                output,
                            })
                            .await;
                    }
                    StructuredHostEvent::NeedsAnswer { request_id, prompt } => {
                        {
                            let mut guard = state.lock();
                            if let Some(active) = &mut guard.active_turn {
                                if !active.pending_approvals.contains(&request_id) {
                                    active.pending_approvals.push(request_id.clone());
                                }
                            }
                        }
                        let _ = event_tx
                            .send(StructuredTurnEvent::ApprovalRequest {
                                turn_id: turn_id.clone(),
                                request_id,
                                prompt,
                            })
                            .await;
                    }
                    StructuredHostEvent::Usage(delta_usage) => {
                        turn_usage.accumulate(&delta_usage);
                        let cumulative = {
                            let guard = state.lock();
                            guard.cumulative_usage.preview_with_pending(&turn_usage)
                        };
                        let _ = event_tx
                            .send(StructuredTurnEvent::Usage {
                                turn_id: turn_id.clone(),
                                usage: turn_usage.normalized(),
                                cumulative,
                            })
                            .await;
                    }
                    StructuredHostEvent::Ended(end) => {
                        settled = true;
                        let normalized_usage = turn_usage.normalized();
                        match end {
                            StructuredRunEnd::Succeeded { response } => {
                                let final_response = if response.is_empty() {
                                    response_buf.clone()
                                } else {
                                    response
                                };
                                let cumulative = {
                                    let mut guard = state.lock();
                                    guard.cumulative_usage.record_turn(
                                        turn_id.clone(),
                                        harness_id.clone(),
                                        model_id.clone(),
                                        normalized_usage.clone(),
                                    );
                                    guard.turns.push(StructuredTurnRecord {
                                        turn_id: turn_id.clone(),
                                        harness_id: harness_id.clone(),
                                        model_id: model_id.clone(),
                                        thread_id: current_thread_id.clone(),
                                        prompt: raw_prompt.clone(),
                                        response: final_response.clone(),
                                        tool_calls: tool_calls.clone(),
                                        usage: normalized_usage.clone(),
                                        status: StructuredTurnStatus::Completed,
                                        handoff_injected,
                                    });
                                    guard.active_turn = None;
                                    guard.cumulative_usage.clone()
                                };
                                let _ = event_tx
                                    .send(StructuredTurnEvent::Completed {
                                        turn_id: turn_id.clone(),
                                        response: final_response,
                                        thread_id: current_thread_id.clone(),
                                        usage: normalized_usage,
                                        cumulative,
                                    })
                                    .await;
                            }
                            StructuredRunEnd::Failed { code, message } => {
                                {
                                    let mut guard = state.lock();
                                    if !normalized_usage.is_empty() {
                                        guard.cumulative_usage.record_turn(
                                            turn_id.clone(),
                                            harness_id.clone(),
                                            model_id.clone(),
                                            normalized_usage.clone(),
                                        );
                                    }
                                    guard.turns.push(StructuredTurnRecord {
                                        turn_id: turn_id.clone(),
                                        harness_id: harness_id.clone(),
                                        model_id: model_id.clone(),
                                        thread_id: current_thread_id.clone(),
                                        prompt: raw_prompt.clone(),
                                        response: response_buf.clone(),
                                        tool_calls: tool_calls.clone(),
                                        usage: normalized_usage,
                                        status: StructuredTurnStatus::Failed {
                                            code: code.clone(),
                                            message: message.clone(),
                                        },
                                        handoff_injected,
                                    });
                                    guard.active_turn = None;
                                }
                                let _ = event_tx
                                    .send(StructuredTurnEvent::Error {
                                        turn_id: turn_id.clone(),
                                        code,
                                        message,
                                    })
                                    .await;
                            }
                            StructuredRunEnd::Stopped => {
                                {
                                    let mut guard = state.lock();
                                    if !normalized_usage.is_empty() {
                                        guard.cumulative_usage.record_turn(
                                            turn_id.clone(),
                                            harness_id.clone(),
                                            model_id.clone(),
                                            normalized_usage.clone(),
                                        );
                                    }
                                    guard.turns.push(StructuredTurnRecord {
                                        turn_id: turn_id.clone(),
                                        harness_id: harness_id.clone(),
                                        model_id: model_id.clone(),
                                        thread_id: current_thread_id.clone(),
                                        prompt: raw_prompt.clone(),
                                        response: response_buf.clone(),
                                        tool_calls: tool_calls.clone(),
                                        usage: normalized_usage,
                                        status: StructuredTurnStatus::Stopped,
                                        handoff_injected,
                                    });
                                    guard.active_turn = None;
                                }
                                let _ = event_tx
                                    .send(StructuredTurnEvent::Error {
                                        turn_id: turn_id.clone(),
                                        code: "TURN_STOPPED".to_string(),
                                        message: "Turn stopped by user".to_string(),
                                    })
                                    .await;
                            }
                        }
                        break;
                    }
                }
            }

            if !settled {
                let normalized_usage = turn_usage.normalized();
                {
                    let mut guard = state.lock();
                    if !normalized_usage.is_empty() {
                        guard.cumulative_usage.record_turn(
                            turn_id.clone(),
                            harness_id.clone(),
                            model_id.clone(),
                            normalized_usage.clone(),
                        );
                    }
                    guard.turns.push(StructuredTurnRecord {
                        turn_id: turn_id.clone(),
                        harness_id,
                        model_id,
                        thread_id: current_thread_id,
                        prompt: raw_prompt,
                        response: response_buf,
                        tool_calls,
                        usage: normalized_usage,
                        status: StructuredTurnStatus::Failed {
                            code: "STREAM_CLOSED".to_string(),
                            message: "Host event stream closed before turn settled".to_string(),
                        },
                        handoff_injected,
                    });
                    guard.active_turn = None;
                }
                let _ = event_tx
                    .send(StructuredTurnEvent::Error {
                        turn_id,
                        code: "STREAM_CLOSED".to_string(),
                        message: "Host event stream closed before turn settled".to_string(),
                    })
                    .await;
            }
        });

        Ok(event_rx)
    }

    /// Runs a single turn to completion and returns its collected events, turn record,
    /// and updated cumulative token/cost totals.
    pub async fn run_turn(
        &self,
        prompt: impl Into<String>,
    ) -> Result<CompletedTurn, StructuredPaneError> {
        let mut rx = self.start_turn(prompt).await?;
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        let guard = self.state.lock();
        let turn = guard.turns.last().cloned().ok_or_else(|| {
            StructuredPaneError::host("MISSING_TURN", "Turn record was not persisted")
        })?;
        Ok(CompletedTurn {
            turn,
            events,
            cumulative_usage: guard.cumulative_usage.clone(),
        })
    }

    /// Answers an active approval / question prompt emitted by [`StructuredTurnEvent::ApprovalRequest`].
    pub async fn answer_approval(
        &self,
        request_id: &str,
        answer: Value,
    ) -> Result<(), StructuredPaneError> {
        let thread_id = self.active_or_mode_thread_id()?;
        self.host.answer(&thread_id, request_id, answer).await?;
        let mut guard = self.state.lock();
        if let Some(active) = &mut guard.active_turn {
            active.pending_approvals.retain(|id| id != request_id);
        }
        Ok(())
    }

    /// Sends mid-turn steering input to the active structured thread.
    pub async fn steer(&self, text: &str) -> Result<(), StructuredPaneError> {
        if text.trim().is_empty() {
            return Err(StructuredPaneError::EmptyPrompt);
        }
        let thread_id = self.active_or_mode_thread_id()?;
        self.host.steer(&thread_id, text).await
    }

    /// Requests interruption of the active structured turn.
    pub async fn stop_turn(&self) -> Result<(), StructuredPaneError> {
        let thread_id = self.active_or_mode_thread_id()?;
        self.host.stop(&thread_id).await
    }

    /// Prepares a [`MidThreadSwitchRequest`] with a bounded handoff context summary of
    /// prior turns so callers/UI can preview and confirm before applying.
    pub fn prepare_mid_thread_switch(
        &self,
        to_harness: impl Into<String>,
        to_model: Option<String>,
    ) -> Result<MidThreadSwitchRequest, StructuredPaneError> {
        let to_harness = normalize_harness_id(&to_harness.into())?;
        let guard = self.state.lock();
        let from_harness = match &guard.mode {
            PaneExecutionMode::Pty => return Err(StructuredPaneError::NotInStructuredMode),
            PaneExecutionMode::Structured { harness_id, .. } => harness_id.clone(),
        };
        let cross_harness = !from_harness.eq_ignore_ascii_case(&to_harness);
        let handoff_summary = if cross_harness {
            build_handoff_summary(
                &guard.turns,
                &guard.cwd,
                &from_harness,
                &to_harness,
                guard.handoff_max_bytes,
            )
        } else {
            String::new()
        };
        Ok(MidThreadSwitchRequest {
            from_harness,
            to_harness,
            to_model: trim_non_empty(to_model),
            handoff_summary,
        })
    }

    /// Applies a mid-thread model or harness switch in the same managed worktree without
    /// losing turn history or cumulative usage.
    ///
    /// - Same harness (`from_harness == to_harness`): updates `model_id` (and optional `effort`)
    ///   while preserving the active `thread_id`.
    /// - Different harness (e.g. `claude` -> `codex`): closes the previous harness thread,
    ///   queues the bounded `handoff_summary` for injection on the next turn, clears `thread_id`
    ///   so the new harness creates its own thread, and keeps all prior turns and usage totals.
    pub async fn apply_mid_thread_switch(
        &self,
        request: MidThreadSwitchRequest,
        to_effort: Option<String>,
    ) -> Result<MidThreadSwitchOutcome, StructuredPaneError> {
        let from_harness = normalize_harness_id(&request.from_harness)?;
        let to_harness = normalize_harness_id(&request.to_harness)?;
        let to_model = trim_non_empty(request.to_model);

        let (current_harness, current_thread, current_effort, max_bytes, prior_turns, cwd) = {
            let guard = self.state.lock();
            if let Some(active) = &guard.active_turn {
                return Err(StructuredPaneError::TurnAlreadyRunning {
                    turn_id: active.turn_id.clone(),
                });
            }
            match &guard.mode {
                PaneExecutionMode::Pty => return Err(StructuredPaneError::NotInStructuredMode),
                PaneExecutionMode::Structured {
                    harness_id,
                    effort,
                    thread_id,
                    ..
                } => (
                    harness_id.clone(),
                    thread_id.clone(),
                    effort.clone(),
                    guard.handoff_max_bytes,
                    guard.turns.clone(),
                    guard.cwd.clone(),
                ),
            }
        };

        if !current_harness.eq_ignore_ascii_case(&from_harness) {
            return Err(StructuredPaneError::HarnessMismatch {
                expected: current_harness,
                actual: from_harness,
            });
        }

        self.ensure_harness_available(&to_harness).await?;

        let cross_harness = !current_harness.eq_ignore_ascii_case(&to_harness);
        if cross_harness {
            if let Some(old_thread) = current_thread.as_deref() {
                // Best-effort close on the outgoing harness thread; do not fail the switch if
                // the old thread already terminated.
                let _ = self.host.close(old_thread).await;
            }
        }

        let next_effort = trim_non_empty(to_effort).or(current_effort);
        let bounded_handoff = if cross_harness {
            let source = if request.handoff_summary.trim().is_empty() {
                build_handoff_summary(&prior_turns, &cwd, &current_harness, &to_harness, max_bytes)
            } else {
                bound_utf8_bytes(request.handoff_summary.trim(), max_bytes)
            };
            (!source.is_empty()).then_some(source)
        } else {
            None
        };

        let next_mode = PaneExecutionMode::Structured {
            harness_id: to_harness.clone(),
            model_id: to_model.clone(),
            effort: next_effort,
            thread_id: if cross_harness { None } else { current_thread },
        };

        let recorded_request = MidThreadSwitchRequest {
            from_harness: current_harness,
            to_harness,
            to_model,
            handoff_summary: bounded_handoff.clone().unwrap_or_default(),
        };

        {
            let mut guard = self.state.lock();
            guard.mode = next_mode.clone();
            guard.handoffs.push(recorded_request);
            if cross_harness {
                guard.pending_handoff = bounded_handoff.clone();
            }
        }

        Ok(MidThreadSwitchOutcome {
            mode: next_mode,
            cross_harness,
            preserved_thread: !cross_harness,
            queued_handoff_summary: bounded_handoff,
        })
    }

    /// Computes the [`DropToPtyDescriptor`] for dropping this structured pane into a
    /// live `libghostty-vt` PTY.
    ///
    /// When `target_harness` is `None` or matches the active structured harness and a
    /// native `thread_id` exists, resolves the agent's native `--resume` / conversation
    /// command via `ferryx_terminal::shell::resolve_agent_resume_plan`.
    pub fn drop_to_pty_descriptor(
        &self,
        target_harness: Option<&str>,
    ) -> Result<DropToPtyDescriptor, StructuredPaneError> {
        let guard = self.state.lock();
        let (active_harness, model_id, effort, thread_id) = match &guard.mode {
            PaneExecutionMode::Pty => return Err(StructuredPaneError::NotInStructuredMode),
            PaneExecutionMode::Structured {
                harness_id,
                model_id,
                effort,
                thread_id,
            } => (
                harness_id.clone(),
                model_id.clone(),
                effort.clone(),
                thread_id.clone(),
            ),
        };

        let resolved_agent = match target_harness.map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => explicit.to_ascii_lowercase(),
            None => active_harness.clone(),
        };
        let same_harness = resolved_agent.eq_ignore_ascii_case(&active_harness);

        let (conversation_id, provider_session, resume_program, resume_args, native_resume) =
            if same_harness {
                if let Some(tid) = thread_id.clone().filter(|id| !id.trim().is_empty()) {
                    let provider_session = AgentProviderSession {
                        key: AgentProviderSessionKey::SessionId,
                        id: tid.clone(),
                        transcript_path: None,
                        launcher: None,
                    };
                    match resolve_agent_resume_plan(&resolved_agent, &provider_session) {
                        Ok(plan) => (
                            Some(tid),
                            Some(provider_session),
                            Some(plan.program),
                            plan.args,
                            true,
                        ),
                        Err(_) => (Some(tid), Some(provider_session), None, Vec::new(), false),
                    }
                } else {
                    (None, None, None, Vec::new(), false)
                }
            } else {
                (None, None, None, Vec::new(), false)
            };

        let handoff_summary = if !native_resume && !guard.turns.is_empty() {
            let summary = build_handoff_summary(
                &guard.turns,
                &guard.cwd,
                &active_harness,
                &resolved_agent,
                guard.handoff_max_bytes,
            );
            (!summary.is_empty()).then_some(summary)
        } else {
            None
        };

        Ok(DropToPtyDescriptor {
            cwd: guard.cwd.clone(),
            worktree_slug: guard.worktree_slug.clone(),
            agent_id: resolved_agent,
            conversation_id,
            provider_session,
            resume_program,
            resume_args,
            model_id: if same_harness { model_id } else { None },
            effort: if same_harness { effort } else { None },
            native_resume,
            handoff_summary,
        })
    }

    /// Executes the one-click `"Drop to raw terminal"` transition:
    /// computes [`DropToPtyDescriptor`], stops/closes the structured thread on the host,
    /// and transitions the pane back to [`PaneExecutionMode::Pty`].
    pub async fn drop_to_pty(
        &self,
        target_harness: Option<&str>,
    ) -> Result<DropToPtyDescriptor, StructuredPaneError> {
        let descriptor = self.drop_to_pty_descriptor(target_harness)?;
        let (active_turn_thread, mode_thread) = {
            let guard = self.state.lock();
            (
                guard
                    .active_turn
                    .as_ref()
                    .and_then(|active| active.thread_id.clone()),
                guard.mode.thread_id().map(str::to_string),
            )
        };

        if let Some(running_thread) = active_turn_thread.as_deref() {
            let _ = self.host.stop(running_thread).await;
        }
        if let Some(thread) = mode_thread.as_deref().or(active_turn_thread.as_deref()) {
            let _ = self.host.close(thread).await;
        }

        let mut guard = self.state.lock();
        guard.mode = PaneExecutionMode::Pty;
        guard.active_turn = None;
        guard.pending_handoff = None;
        Ok(descriptor)
    }

    fn active_or_mode_thread_id(&self) -> Result<String, StructuredPaneError> {
        let guard = self.state.lock();
        guard
            .active_turn
            .as_ref()
            .and_then(|active| active.thread_id.clone())
            .or_else(|| guard.mode.thread_id().map(str::to_string))
            .ok_or(StructuredPaneError::NoActiveThread)
    }

    async fn ensure_harness_available(&self, harness_id: &str) -> Result<(), StructuredPaneError> {
        let harnesses = self.host.harnesses().await?;
        let found = harnesses
            .iter()
            .find(|info| info.id.eq_ignore_ascii_case(harness_id));
        match found {
            Some(info) if info.available => Ok(()),
            Some(info) => Err(StructuredPaneError::HarnessUnavailable {
                harness_id: harness_id.to_string(),
                reason: info
                    .unavailable_reason
                    .clone()
                    .unwrap_or_else(|| "harness is marked unavailable".to_string()),
            }),
            None => Err(StructuredPaneError::HarnessUnavailable {
                harness_id: harness_id.to_string(),
                reason: "harness is not registered on this host".to_string(),
            }),
        }
    }
}

/// Serializes prior turns into a deterministic, UTF-8-safe, byte-bounded handoff summary
/// for mid-thread cross-harness switching.
///
/// Prioritizes the most recent turns when the history exceeds `max_bytes` and records
/// how many earlier turns were omitted.
pub fn build_handoff_summary(
    turns: &[StructuredTurnRecord],
    cwd: &str,
    from_harness: &str,
    to_harness: &str,
    max_bytes: usize,
) -> String {
    let cap = max_bytes.max(128);
    let header = format!(
        "Handoff from {from_harness} to {to_harness} in worktree {cwd} ({} prior turn{}):",
        turns.len(),
        if turns.len() == 1 { "" } else { "s" }
    );
    if turns.is_empty() {
        return bound_utf8_bytes(&header, cap);
    }

    let formatted_blocks: Vec<String> = turns
        .iter()
        .enumerate()
        .map(|(idx, turn)| {
            let mut block = format!(
                "\n--- Turn {} ({}{}) ---\nUser: {}",
                idx + 1,
                turn.harness_id,
                turn.model_id
                    .as_deref()
                    .map(|m| format!("/{m}"))
                    .unwrap_or_default(),
                truncate_chars(turn.prompt.trim(), HANDOFF_EXCERPT_MAX_CHARS),
            );
            if !turn.tool_calls.is_empty() {
                let tools: Vec<String> = turn
                    .tool_calls
                    .iter()
                    .map(|call| match call.ok {
                        Some(true) => format!("{}(ok)", call.name),
                        Some(false) => format!("{}(failed)", call.name),
                        None => format!("{}(pending)", call.name),
                    })
                    .collect();
                block.push_str(&format!("\nTools: {}", tools.join(", ")));
            }
            if !turn.response.trim().is_empty() {
                block.push_str(&format!(
                    "\nAssistant: {}",
                    truncate_chars(turn.response.trim(), HANDOFF_EXCERPT_MAX_CHARS)
                ));
            }
            block
        })
        .collect();

    // Retain as many of the most recent turns as fit within `cap`.
    let mut kept_rev: Vec<&str> = Vec::new();
    let reserve_for_omission_note = 64usize;
    let mut used = header.len();

    for (rev_idx, block) in formatted_blocks.iter().rev().enumerate() {
        let remaining_earlier = formatted_blocks.len().saturating_sub(rev_idx + 1);
        let overhead = if remaining_earlier > 0 {
            reserve_for_omission_note
        } else {
            0
        };
        if used + block.len() + overhead <= cap {
            kept_rev.push(block.as_str());
            used += block.len();
        } else {
            break;
        }
    }

    let omitted = formatted_blocks.len().saturating_sub(kept_rev.len());
    let mut out = String::with_capacity(cap.min(used + 96));
    out.push_str(&header);
    if omitted > 0 {
        out.push_str(&format!(
            "\n[... {omitted} earlier turn{} omitted for brevity ...]",
            if omitted == 1 { "" } else { "s" }
        ));
    }
    if kept_rev.is_empty() {
        // Even the latest single turn exceeded `cap`; include a bounded excerpt of it.
        if let Some(last) = formatted_blocks.last() {
            out.push_str(last);
        }
    } else {
        for block in kept_rev.into_iter().rev() {
            out.push_str(block);
        }
    }

    bound_utf8_bytes(&out, cap)
}

fn validate_worktree_cwd(cwd: &str) -> Result<String, StructuredPaneError> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return Err(StructuredPaneError::InvalidWorktree {
            cwd: cwd.to_string(),
            reason: "worktree path cannot be empty".to_string(),
        });
    }
    if trimmed.contains(['\0', '\r', '\n']) {
        return Err(StructuredPaneError::InvalidWorktree {
            cwd: cwd.to_string(),
            reason: "worktree path contains control characters".to_string(),
        });
    }
    if !is_absolute_cross_platform_path(trimmed) {
        return Err(StructuredPaneError::InvalidWorktree {
            cwd: cwd.to_string(),
            reason: "worktree path must be absolute".to_string(),
        });
    }
    if let Some(repo_root) = worktree_naming::split_repo_root(trimmed) {
        if worktree_naming::is_retired_checkout(Path::new(repo_root), Path::new(trimmed)) {
            return Err(StructuredPaneError::InvalidWorktree {
                cwd: cwd.to_string(),
                reason: "worktree path points to a retired archive or trash checkout".to_string(),
            });
        }
    }
    Ok(trimmed.to_string())
}

fn resolve_worktree_slug(explicit: Option<&str>, cwd: &str) -> Option<String> {
    let explicit_clean = explicit.map(str::trim).filter(|s| !s.is_empty());
    worktree_naming::infer_worktree_slug(explicit_clean, Some(Path::new(cwd)))
        .or_else(|| worktree_naming::slug_from_worktree_path(cwd))
}

fn is_absolute_cross_platform_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with("\\\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'))
}

fn normalize_harness_id(raw: &str) -> Result<String, StructuredPaneError> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(StructuredPaneError::HarnessUnavailable {
            harness_id: String::new(),
            reason: "harness id cannot be empty".to_string(),
        });
    }
    Ok(normalized)
}

fn trim_non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn bound_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    const ELLIPSIS: &str = "…";
    if max_bytes <= ELLIPSIS.len() {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let mut end = max_bytes - ELLIPSIS.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ELLIPSIS}", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::VecDeque;

    #[derive(Debug, Clone)]
    struct RecordedAnswer {
        thread_id: String,
        request_id: String,
        answer: Value,
    }

    struct MockHostState {
        harnesses: Vec<StructuredHarnessInfo>,
        scripted_runs: VecDeque<Vec<StructuredHostEvent>>,
        requests: Vec<StructuredRunRequest>,
        answers: Vec<RecordedAnswer>,
        steers: Vec<(String, String)>,
        stopped: Vec<String>,
        closed: Vec<String>,
        /// Optional gate: when `Some`, an approval-waiting run pauses until `answer` notifies it.
        approval_gate: Option<Arc<tokio::sync::Notify>>,
    }

    #[derive(Clone)]
    struct MockStructuredHost {
        inner: Arc<Mutex<MockHostState>>,
    }

    impl MockStructuredHost {
        fn new(harnesses: Vec<StructuredHarnessInfo>) -> Self {
            Self {
                inner: Arc::new(Mutex::new(MockHostState {
                    harnesses,
                    scripted_runs: VecDeque::new(),
                    requests: Vec::new(),
                    answers: Vec::new(),
                    steers: Vec::new(),
                    stopped: Vec::new(),
                    closed: Vec::new(),
                    approval_gate: None,
                })),
            }
        }

        fn with_default_harnesses() -> Self {
            Self::new(vec![
                StructuredHarnessInfo {
                    id: "claude".into(),
                    label: "Claude Code".into(),
                    available: true,
                    unavailable_reason: None,
                    steer: true,
                    resume: true,
                    images: true,
                    mcp: true,
                    models: vec!["claude-sonnet-4-6".into(), "claude-opus-4-6".into()],
                    permissions: vec!["supervised".into(), "auto".into()],
                    efforts: vec!["low".into(), "medium".into(), "high".into()],
                },
                StructuredHarnessInfo {
                    id: "codex".into(),
                    label: "Codex".into(),
                    available: true,
                    unavailable_reason: None,
                    steer: true,
                    resume: true,
                    images: true,
                    mcp: true,
                    models: vec!["gpt-5.4".into(), "gpt-5.4-mini".into()],
                    permissions: vec!["supervised".into(), "auto".into()],
                    efforts: vec!["low".into(), "medium".into(), "high".into()],
                },
                StructuredHarnessInfo {
                    id: "offline-agent".into(),
                    label: "Offline".into(),
                    available: false,
                    unavailable_reason: Some("CLI not installed".into()),
                    ..StructuredHarnessInfo::default()
                },
            ])
        }

        fn enqueue_run(&self, events: Vec<StructuredHostEvent>) {
            self.inner.lock().scripted_runs.push_back(events);
        }

        fn enable_approval_gate(&self) -> Arc<tokio::sync::Notify> {
            let notify = Arc::new(tokio::sync::Notify::new());
            self.inner.lock().approval_gate = Some(Arc::clone(&notify));
            notify
        }

        fn recorded_requests(&self) -> Vec<StructuredRunRequest> {
            self.inner.lock().requests.clone()
        }

        fn recorded_closed(&self) -> Vec<String> {
            self.inner.lock().closed.clone()
        }

        fn recorded_stopped(&self) -> Vec<String> {
            self.inner.lock().stopped.clone()
        }

        fn recorded_answers(&self) -> Vec<RecordedAnswer> {
            self.inner.lock().answers.clone()
        }

        fn recorded_steers(&self) -> Vec<(String, String)> {
            self.inner.lock().steers.clone()
        }
    }

    impl StructuredAgentHost for MockStructuredHost {
        fn harnesses<'a>(
            &'a self,
        ) -> BoxFuture<'a, Result<Vec<StructuredHarnessInfo>, StructuredPaneError>> {
            let list = self.inner.lock().harnesses.clone();
            Box::pin(async move { Ok(list) })
        }

        fn run<'a>(
            &'a self,
            request: StructuredRunRequest,
        ) -> BoxFuture<'a, Result<mpsc::Receiver<StructuredHostEvent>, StructuredPaneError>>
        {
            let (events, gate) = {
                let mut guard = self.inner.lock();
                guard.requests.push(request);
                let events = guard.scripted_runs.pop_front().unwrap_or_else(|| {
                    vec![StructuredHostEvent::Ended(StructuredRunEnd::Failed {
                        code: "NO_SCRIPT".into(),
                        message: "No scripted events enqueued".into(),
                    })]
                });
                let gate = guard.approval_gate.clone();
                (events, gate)
            };
            let (tx, rx) = mpsc::channel(64);
            tokio::spawn(async move {
                for event in events {
                    let needs_wait = matches!(event, StructuredHostEvent::NeedsAnswer { .. });
                    if tx.send(event).await.is_err() {
                        break;
                    }
                    if needs_wait {
                        if let Some(notify) = &gate {
                            notify.notified().await;
                        }
                    }
                }
            });
            Box::pin(async move { Ok(rx) })
        }

        fn steer<'a>(
            &'a self,
            thread_id: &'a str,
            text: &'a str,
        ) -> BoxFuture<'a, Result<(), StructuredPaneError>> {
            self.inner
                .lock()
                .steers
                .push((thread_id.to_string(), text.to_string()));
            Box::pin(async { Ok(()) })
        }

        fn answer<'a>(
            &'a self,
            thread_id: &'a str,
            request_id: &'a str,
            answer: Value,
        ) -> BoxFuture<'a, Result<(), StructuredPaneError>> {
            let gate = {
                let mut guard = self.inner.lock();
                guard.answers.push(RecordedAnswer {
                    thread_id: thread_id.to_string(),
                    request_id: request_id.to_string(),
                    answer,
                });
                guard.approval_gate.clone()
            };
            if let Some(notify) = gate {
                notify.notify_one();
            }
            Box::pin(async { Ok(()) })
        }

        fn stop<'a>(
            &'a self,
            thread_id: &'a str,
        ) -> BoxFuture<'a, Result<(), StructuredPaneError>> {
            self.inner.lock().stopped.push(thread_id.to_string());
            Box::pin(async { Ok(()) })
        }

        fn close<'a>(
            &'a self,
            thread_id: &'a str,
        ) -> BoxFuture<'a, Result<(), StructuredPaneError>> {
            self.inner.lock().closed.push(thread_id.to_string());
            Box::pin(async { Ok(()) })
        }
    }

    #[test]
    fn default_execution_mode_is_pty_and_roundtrips_json() {
        assert_eq!(PaneExecutionMode::default(), PaneExecutionMode::Pty);
        assert!(PaneExecutionMode::default().is_pty());
        assert!(!PaneExecutionMode::default().is_structured());

        let pty_json = serde_json::to_string(&PaneExecutionMode::Pty).unwrap();
        assert_eq!(pty_json, r#"{"mode":"pty"}"#);
        assert_eq!(
            serde_json::from_str::<PaneExecutionMode>(&pty_json).unwrap(),
            PaneExecutionMode::Pty
        );

        let structured = PaneExecutionMode::Structured {
            harness_id: "claude".into(),
            model_id: Some("claude-sonnet-4-6".into()),
            effort: Some("high".into()),
            thread_id: Some("thread-42".into()),
        };
        let json = serde_json::to_string(&structured).unwrap();
        let decoded: PaneExecutionMode = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, structured);
        assert_eq!(decoded.harness_id(), Some("claude"));
        assert_eq!(decoded.model_id(), Some("claude-sonnet-4-6"));
        assert_eq!(decoded.effort(), Some("high"));
        assert_eq!(decoded.thread_id(), Some("thread-42"));
    }

    #[tokio::test]
    async fn launches_structured_pane_in_managed_worktree_and_validates_paths() {
        let host = MockStructuredHost::with_default_harnesses();
        let cwd = format!("/repo/{}/ws-1/feature-auth", worktree_naming::WORKTREE_DIR);
        let mut spec = StructuredPaneLaunchSpec::new("pane-1", "ws-1", &cwd, "claude");
        spec.model_id = Some("claude-sonnet-4-6".into());
        spec.effort = Some("medium".into());

        let controller = StructuredPaneController::launch_structured(host.clone(), spec)
            .await
            .expect("launch structured pane");
        assert_eq!(controller.cwd(), cwd);
        assert_eq!(controller.worktree_slug().as_deref(), Some("feature-auth"));
        assert_eq!(
            controller.execution_mode(),
            PaneExecutionMode::Structured {
                harness_id: "claude".into(),
                model_id: Some("claude-sonnet-4-6".into()),
                effort: Some("medium".into()),
                thread_id: None,
            }
        );

        // Windows-style managed worktree path also validates cleanly on all platforms.
        let win_cwd = format!(
            r"C:\code\repo\{}\ws-2\win-fix",
            worktree_naming::WORKTREE_DIR
        );
        let win_ctrl =
            StructuredPaneController::new(host.clone(), "pane-w", "ws-2", &win_cwd, None)
                .expect("windows path valid");
        assert!(win_ctrl.execution_mode().is_pty());
        assert_eq!(win_ctrl.worktree_slug().as_deref(), Some("win-fix"));

        // Retired archive worktree is refused.
        let retired = format!(
            "/repo/{}/{}/ws-1/old-123",
            worktree_naming::WORKTREE_DIR,
            worktree_naming::WORKTREE_ARCHIVE_DIR
        );
        let err = StructuredPaneController::new(host.clone(), "pane-r", "ws-1", &retired, None)
            .err()
            .expect("retired checkout must fail");
        assert_eq!(err.code(), "INVALID_WORKTREE");

        // Unavailable harness is refused.
        let unavailable_spec =
            StructuredPaneLaunchSpec::new("pane-2", "ws-1", "/repo", "offline-agent");
        let err = StructuredPaneController::launch_structured(host, unavailable_spec)
            .await
            .err()
            .expect("unavailable harness must fail");
        assert_eq!(err.code(), "HARNESS_UNAVAILABLE");
    }

    #[tokio::test]
    async fn streams_turn_events_handles_approval_and_tracks_exact_token_and_cost_totals() {
        let host = MockStructuredHost::with_default_harnesses();
        let _notify = host.enable_approval_gate();
        host.enqueue_run(vec![
            StructuredHostEvent::Started {
                thread_id: "claude-sess-001".into(),
            },
            StructuredHostEvent::Text("Inspecting ".into()),
            StructuredHostEvent::ToolStart {
                id: "call-1".into(),
                name: "read_file".into(),
                input: Some(json!({ "path": "src/lib.rs" })),
            },
            StructuredHostEvent::NeedsAnswer {
                request_id: "apr-1".into(),
                prompt: json!({ "question": "Allow cargo test?" }),
            },
            StructuredHostEvent::ToolEnd {
                id: "call-1".into(),
                name: "read_file".into(),
                ok: true,
                output: Some("ok".into()),
            },
            StructuredHostEvent::Usage(TurnUsage::new(1000, 250, 100, 0, Some(0.001))),
            StructuredHostEvent::Text("done.".into()),
            StructuredHostEvent::Usage(TurnUsage::new(500, 150, 0, 50, Some(0.002))),
            StructuredHostEvent::Ended(StructuredRunEnd::Succeeded {
                response: "Inspecting done.".into(),
            }),
        ]);

        let spec = StructuredPaneLaunchSpec::new("pane-1", "ws-1", "/repo", "claude");
        let controller = StructuredPaneController::launch_structured(host.clone(), spec)
            .await
            .unwrap();

        let mut rx = controller.start_turn("Run checks").await.unwrap();
        let mut collected = Vec::new();
        while let Some(event) = rx.recv().await {
            if let StructuredTurnEvent::ApprovalRequest { ref request_id, .. } = event {
                // Concurrent steer + approval answer while turn is running.
                controller.steer("focus on unit tests").await.unwrap();
                controller
                    .answer_approval(request_id, json!({ "approved": true }))
                    .await
                    .unwrap();
            }
            collected.push(event);
        }

        assert!(collected.iter().any(
            |e| matches!(e, StructuredTurnEvent::Delta { text, .. } if text == "Inspecting ")
        ));
        assert!(collected.iter().any(
            |e| matches!(e, StructuredTurnEvent::ToolCall { call_id, name, .. } if call_id == "call-1" && name == "read_file")
        ));
        assert!(collected.iter().any(
            |e| matches!(e, StructuredTurnEvent::ToolResult { call_id, ok: true, .. } if call_id == "call-1")
        ));
        assert!(collected.iter().any(
            |e| matches!(e, StructuredTurnEvent::ApprovalRequest { request_id, .. } if request_id == "apr-1")
        ));

        let completed = collected
            .iter()
            .find_map(|e| match e {
                StructuredTurnEvent::Completed {
                    response,
                    thread_id,
                    usage,
                    cumulative,
                    ..
                } => Some((response, thread_id, usage, cumulative)),
                _ => None,
            })
            .expect("completed event");

        assert_eq!(completed.0, "Inspecting done.");
        assert_eq!(completed.1.as_deref(), Some("claude-sess-001"));
        // 1000+500 input, 250+150 output, 100 cache_read, 50 cache_write = 2050 total; $0.001+$0.002 = $0.003 exact.
        assert_eq!(completed.2.input_tokens, 1500);
        assert_eq!(completed.2.output_tokens, 400);
        assert_eq!(completed.2.cache_read_tokens, 100);
        assert_eq!(completed.2.cache_write_tokens, 50);
        assert_eq!(completed.2.total_tokens, 2050);
        assert_eq!(completed.2.cost_usd, Some(0.003));
        assert_eq!(completed.3.turn_count, 1);
        assert_eq!(completed.3.total_tokens, 2050);
        assert_eq!(completed.3.total_cost_usd, Some(0.003));

        assert_eq!(host.recorded_answers().len(), 1);
        assert_eq!(host.recorded_answers()[0].thread_id, "claude-sess-001");
        assert_eq!(host.recorded_answers()[0].request_id, "apr-1");
        assert_eq!(
            host.recorded_answers()[0].answer,
            json!({ "approved": true })
        );
        assert!(controller.pending_approval_ids().is_empty());
        assert_eq!(
            host.recorded_steers(),
            vec![(
                "claude-sess-001".to_string(),
                "focus on unit tests".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn mid_thread_model_switch_keeps_thread_and_cross_harness_switch_preserves_history_with_bounded_handoff(
    ) {
        let host = MockStructuredHost::with_default_harnesses();
        let cwd = format!("/repo/{}/ws-1/dual-mode", worktree_naming::WORKTREE_DIR);

        // Turn 1 on Claude Sonnet
        host.enqueue_run(vec![
            StructuredHostEvent::Started {
                thread_id: "claude-thread-1".into(),
            },
            StructuredHostEvent::Text("Audited workspaceStore.ts".into()),
            StructuredHostEvent::Usage(TurnUsage::new(400, 100, 0, 0, Some(0.0015))),
            StructuredHostEvent::Ended(StructuredRunEnd::Succeeded {
                response: "Audited workspaceStore.ts".into(),
            }),
        ]);
        // Turn 2 after same-harness model switch to Claude Opus (same thread_id)
        host.enqueue_run(vec![
            StructuredHostEvent::Text("Designed structured_pane.rs".into()),
            StructuredHostEvent::Usage(TurnUsage::new(600, 200, 0, 0, Some(0.0045))),
            StructuredHostEvent::Ended(StructuredRunEnd::Succeeded {
                response: "Designed structured_pane.rs".into(),
            }),
        ]);
        // Turn 3 after cross-harness switch Claude -> Codex (fresh thread + handoff context)
        host.enqueue_run(vec![
            StructuredHostEvent::Started {
                thread_id: "codex-thread-9".into(),
            },
            StructuredHostEvent::Text("Implemented tests on Codex".into()),
            StructuredHostEvent::Usage(TurnUsage::new(800, 300, 0, 0, Some(0.004))),
            StructuredHostEvent::Ended(StructuredRunEnd::Succeeded {
                response: "Implemented tests on Codex".into(),
            }),
        ]);

        let mut spec = StructuredPaneLaunchSpec::new("pane-1", "ws-1", &cwd, "claude");
        spec.model_id = Some("claude-sonnet-4-6".into());
        let controller = StructuredPaneController::launch_structured(host.clone(), spec)
            .await
            .unwrap();

        controller
            .run_turn("Audit workspaceStore.ts")
            .await
            .unwrap();

        // 1. Same-harness model switch preserves thread_id and queues no handoff.
        let same_req = controller
            .prepare_mid_thread_switch("claude", Some("claude-opus-4-6".into()))
            .unwrap();
        assert_eq!(same_req.from_harness, "claude");
        assert_eq!(same_req.to_harness, "claude");
        assert!(same_req.handoff_summary.is_empty());

        let same_out = controller
            .apply_mid_thread_switch(same_req, Some("high".into()))
            .await
            .unwrap();
        assert!(!same_out.cross_harness);
        assert!(same_out.preserved_thread);
        assert_eq!(same_out.mode.thread_id(), Some("claude-thread-1"));
        assert_eq!(same_out.mode.model_id(), Some("claude-opus-4-6"));
        assert!(host.recorded_closed().is_empty());

        controller.run_turn("Design the contract").await.unwrap();
        assert_eq!(
            host.recorded_requests()[1].thread.as_deref(),
            Some("claude-thread-1")
        );
        assert_eq!(
            host.recorded_requests()[1].model.as_deref(),
            Some("claude-opus-4-6")
        );

        // 2. Cross-harness switch Claude -> Codex with bounded handoff summary.
        controller.set_handoff_max_bytes(420);
        let cross_req = controller
            .prepare_mid_thread_switch("codex", Some("gpt-5.4".into()))
            .unwrap();
        assert_eq!(cross_req.from_harness, "claude");
        assert_eq!(cross_req.to_harness, "codex");
        assert!(!cross_req.handoff_summary.is_empty());
        assert!(cross_req.handoff_summary.len() <= 420);
        assert!(cross_req.handoff_summary.contains("claude"));
        assert!(cross_req.handoff_summary.contains("codex"));

        let cross_out = controller
            .apply_mid_thread_switch(cross_req, None)
            .await
            .unwrap();
        assert!(cross_out.cross_harness);
        assert!(!cross_out.preserved_thread);
        assert_eq!(cross_out.mode.harness_id(), Some("codex"));
        assert_eq!(cross_out.mode.model_id(), Some("gpt-5.4"));
        assert_eq!(cross_out.mode.thread_id(), None);
        assert_eq!(host.recorded_closed(), vec!["claude-thread-1".to_string()]);

        // Prior turns remain intact in controller history before and after Codex turn.
        assert_eq!(controller.turns().len(), 2);

        let turn3 = controller.run_turn("Write unit tests").await.unwrap();
        assert_eq!(controller.turns().len(), 3);
        assert!(turn3.turn.handoff_injected);
        assert_eq!(turn3.turn.prompt, "Write unit tests");

        // Verify Codex received the handoff envelope + new thread (`thread: None`) in the same cwd.
        let codex_req = &host.recorded_requests()[2];
        assert_eq!(codex_req.harness_id, "codex");
        assert_eq!(codex_req.cwd, cwd);
        assert_eq!(codex_req.thread, None);
        assert!(codex_req.prompt.contains("[Mid-thread handoff context]"));
        assert!(codex_req
            .prompt
            .contains("[User request]\nWrite unit tests"));

        // Cumulative usage across all 3 turns (500 + 800 + 1100 = 2400 tokens; $0.0015+$0.0045+$0.004 = $0.01 exact).
        let cumulative = controller.cumulative_usage();
        assert_eq!(cumulative.turn_count, 3);
        assert_eq!(cumulative.input_tokens, 1800);
        assert_eq!(cumulative.output_tokens, 600);
        assert_eq!(cumulative.total_tokens, 2400);
        assert_eq!(cumulative.total_cost_usd, Some(0.01));
        assert_eq!(cumulative.per_turn.len(), 3);
        assert_eq!(cumulative.per_turn[0].harness_id, "claude");
        assert_eq!(cumulative.per_turn[2].harness_id, "codex");
        assert_eq!(controller.handoff_history().len(), 2);
    }

    #[tokio::test]
    async fn drop_to_pty_descriptor_resolves_native_resume_for_same_harness_and_handoff_for_other_harness(
    ) {
        let host = MockStructuredHost::with_default_harnesses();
        let cwd = format!("/repo/{}/ws-9/drop-demo", worktree_naming::WORKTREE_DIR);

        host.enqueue_run(vec![
            StructuredHostEvent::Started {
                thread_id: "c18f-uuid-456".into(),
            },
            StructuredHostEvent::Text("Ready to hand over".into()),
            StructuredHostEvent::Usage(TurnUsage::from_total_tokens(320)),
            StructuredHostEvent::Ended(StructuredRunEnd::Succeeded {
                response: "Ready to hand over".into(),
            }),
        ]);

        let mut spec = StructuredPaneLaunchSpec::new("pane-drop", "ws-9", &cwd, "claude");
        spec.model_id = Some("claude-sonnet-4-6".into());
        spec.effort = Some("high".into());
        let controller = StructuredPaneController::launch_structured(host.clone(), spec)
            .await
            .unwrap();
        controller.run_turn("Prepare patch").await.unwrap();

        // Same-harness drop returns exact cwd, agent id, conversation id, and native `claude --resume <id>`.
        let same = controller.drop_to_pty_descriptor(None).unwrap();
        assert_eq!(same.cwd, cwd);
        assert_eq!(same.worktree_slug.as_deref(), Some("drop-demo"));
        assert_eq!(same.agent_id, "claude");
        assert_eq!(same.conversation_id.as_deref(), Some("c18f-uuid-456"));
        assert_eq!(same.resume_program.as_deref(), Some("claude"));
        assert_eq!(same.resume_args, vec!["--resume", "c18f-uuid-456"]);
        assert_eq!(same.model_id.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(same.effort.as_deref(), Some("high"));
        assert!(same.native_resume);
        assert!(same.handoff_summary.is_none());

        // Cross-harness drop omits native resume and attaches bounded handoff summary.
        let cross = controller.drop_to_pty_descriptor(Some("codex")).unwrap();
        assert_eq!(cross.cwd, cwd);
        assert_eq!(cross.agent_id, "codex");
        assert_eq!(cross.conversation_id, None);
        assert!(cross.resume_program.is_none());
        assert!(cross.resume_args.is_empty());
        assert!(!cross.native_resume);
        assert!(cross
            .handoff_summary
            .as_deref()
            .is_some_and(|s| s.contains("Prepare patch")));

        // Full drop_to_pty closes the structured thread and returns the pane to Pty mode.
        let dropped = controller.drop_to_pty(None).await.unwrap();
        assert_eq!(dropped, same);
        assert_eq!(controller.execution_mode(), PaneExecutionMode::Pty);
        assert_eq!(host.recorded_closed(), vec!["c18f-uuid-456".to_string()]);
        assert_eq!(
            controller.drop_to_pty_descriptor(None).unwrap_err(),
            StructuredPaneError::NotInStructuredMode
        );
    }

    #[tokio::test]
    async fn drop_to_pty_descriptor_uses_codex_resume_subcommand() {
        let host = MockStructuredHost::with_default_harnesses();
        let mut spec = StructuredPaneLaunchSpec::new("pane-codex", "ws-1", "/repo", "codex");
        spec.resume_thread_id = Some("0196-codex-thread".into());
        let controller = StructuredPaneController::launch_structured(host, spec)
            .await
            .unwrap();

        let descriptor = controller.drop_to_pty_descriptor(None).unwrap();
        assert_eq!(descriptor.agent_id, "codex");
        assert_eq!(descriptor.resume_program.as_deref(), Some("codex"));
        assert_eq!(descriptor.resume_args, vec!["resume", "0196-codex-thread"]);
        assert!(descriptor.native_resume);
    }

    #[test]
    fn handoff_summary_respects_utf8_boundaries_and_byte_budget() {
        let turns: Vec<StructuredTurnRecord> = (1..=6)
            .map(|i| StructuredTurnRecord {
                turn_id: format!("turn-{i}"),
                harness_id: "claude".into(),
                model_id: Some("claude-sonnet-4-6".into()),
                thread_id: Some("th-1".into()),
                prompt: format!(
                    "작업 {i}: 멀티바이트 한글 요약 테스트 🚀 {}",
                    "가".repeat(80)
                ),
                response: format!("완료 {i}: {}", "나".repeat(80)),
                tool_calls: vec![StructuredToolCallRecord {
                    call_id: format!("c-{i}"),
                    name: "edit_file".into(),
                    ok: Some(true),
                    output_excerpt: None,
                }],
                usage: TurnUsage::from_total_tokens(100),
                status: StructuredTurnStatus::Completed,
                handoff_injected: false,
            })
            .collect();

        let summary = build_handoff_summary(&turns, "/repo", "claude", "codex", 360);
        assert!(summary.len() <= 360);
        assert!(summary.contains("earlier turn"));
        // Verify valid UTF-8 slicing (inherent in `String`) and non-empty meaningful header.
        assert!(summary.starts_with("Handoff from claude to codex"));
    }

    #[tokio::test]
    async fn failed_and_stopped_turns_emit_error_events_and_clear_active_state() {
        let host = MockStructuredHost::with_default_harnesses();
        host.enqueue_run(vec![
            StructuredHostEvent::Started {
                thread_id: "t-err".into(),
            },
            StructuredHostEvent::Usage(TurnUsage::new(100, 20, 0, 0, Some(0.0005))),
            StructuredHostEvent::Ended(StructuredRunEnd::Failed {
                code: "RATE_LIMITED".into(),
                message: "Try again later".into(),
            }),
        ]);
        host.enqueue_run(vec![StructuredHostEvent::Ended(StructuredRunEnd::Stopped)]);

        let spec = StructuredPaneLaunchSpec::new("pane-err", "ws-1", "/repo", "claude");
        let controller = StructuredPaneController::launch_structured(host.clone(), spec)
            .await
            .unwrap();

        let failed = controller.run_turn("Do work").await.unwrap();
        assert!(!controller.is_turn_running());
        assert!(failed.events.iter().any(|e| matches!(
            e,
            StructuredTurnEvent::Error { code, .. } if code == "RATE_LIMITED"
        )));
        assert_eq!(controller.cumulative_usage().total_tokens, 120);
        assert_eq!(controller.cumulative_usage().total_cost_usd, Some(0.0005));

        let stopped = controller.run_turn("Retry").await.unwrap();
        assert!(!controller.is_turn_running());
        assert!(stopped.events.iter().any(|e| matches!(
            e,
            StructuredTurnEvent::Error { code, .. } if code == "TURN_STOPPED"
        )));
        assert!(host.recorded_stopped().is_empty());
    }

    #[tokio::test]
    async fn enforces_mode_and_harness_mismatch_guards() {
        let host = MockStructuredHost::with_default_harnesses();
        let controller =
            StructuredPaneController::new(host.clone(), "pane-pty", "ws-1", "/repo", None)
                .expect("pty controller");

        assert_eq!(
            controller.run_turn("hi").await.unwrap_err(),
            StructuredPaneError::NotInStructuredMode
        );

        controller
            .enter_structured("claude", None, None, None, None, Vec::new(), false)
            .await
            .unwrap();

        let bad_switch = MidThreadSwitchRequest {
            from_harness: "codex".into(),
            to_harness: "claude".into(),
            to_model: None,
            handoff_summary: String::new(),
        };
        assert_eq!(
            controller
                .apply_mid_thread_switch(bad_switch, None)
                .await
                .unwrap_err()
                .code(),
            "HARNESS_MISMATCH"
        );
    }

    #[test]
    fn structured_turn_events_and_requests_roundtrip_json() {
        let usage = TurnUsage::new(10, 20, 0, 0, Some(0.001));
        let mut cumulative = CumulativeUsage::default();
        cumulative.record_turn(
            "turn-1",
            "claude",
            Some("claude-sonnet-4-6".into()),
            usage.clone(),
        );

        let events = vec![
            StructuredTurnEvent::Delta {
                turn_id: "turn-1".into(),
                text: "hello".into(),
            },
            StructuredTurnEvent::ToolCall {
                turn_id: "turn-1".into(),
                call_id: "c1".into(),
                name: "bash".into(),
                input: Some(json!({ "cmd": "ls" })),
            },
            StructuredTurnEvent::ToolResult {
                turn_id: "turn-1".into(),
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                output: Some("Cargo.toml".into()),
            },
            StructuredTurnEvent::Usage {
                turn_id: "turn-1".into(),
                usage: usage.clone(),
                cumulative: cumulative.clone(),
            },
            StructuredTurnEvent::ApprovalRequest {
                turn_id: "turn-1".into(),
                request_id: "req-1".into(),
                prompt: json!({ "title": "Allow command?" }),
            },
            StructuredTurnEvent::Completed {
                turn_id: "turn-1".into(),
                response: "hello".into(),
                thread_id: Some("th-1".into()),
                usage,
                cumulative,
            },
            StructuredTurnEvent::Error {
                turn_id: "turn-1".into(),
                code: "ERR".into(),
                message: "boom".into(),
            },
        ];

        for event in events {
            let encoded = serde_json::to_string(&event).unwrap();
            let decoded: StructuredTurnEvent = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, event);
        }

        let switch = MidThreadSwitchRequest {
            from_harness: "claude".into(),
            to_harness: "codex".into(),
            to_model: Some("gpt-5.4".into()),
            handoff_summary: "prior context".into(),
        };
        let encoded = serde_json::to_string(&switch).unwrap();
        assert_eq!(
            serde_json::from_str::<MidThreadSwitchRequest>(&encoded).unwrap(),
            switch
        );
    }
}
