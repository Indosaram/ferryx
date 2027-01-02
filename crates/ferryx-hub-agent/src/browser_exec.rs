//! Autonomous Browser Exec runtime and durable session store for Ferryx Hub.
//!
//! Provides:
//! - [`BrowserExecRequest`] / [`BrowserExecSession`] / [`BrowserExecTurn`] lifecycle types.
//! - [`BrowserExecSessionStore`]: atomic JSON-backed persistence at
//!   `<data>/browser/exec-sessions.json` (0600 on Unix; private/incognito sessions are strictly
//!   RAM-only and NEVER written to disk).
//! - [`build_browser_exec_instructions`]: deterministic system/user instruction builder binding
//!   the target profile, incognito privacy fence, permission policy, effort/speed directives, and
//!   browser bridge targeting.
//! - [`BrowserExecEngine`]: turn orchestrator with cooperative & forced cancellation for
//!   live `steer` interruption, FIFO `queue` draining, `WaitingUser` handoff/resume, timeout
//!   enforcement, and browser bridge execution.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::browser_bridge::{BrowserBridgeClient, BrowserBridgeConfig};
use crate::error::{HubError, Result};
use crate::harness::PermissionMode;

/// On-disk schema version for `<data>/browser/exec-sessions.json`.
pub const BROWSER_EXEC_STORE_VERSION: u32 = 1;
/// Default timeout for a single autonomous browser exec turn (5 minutes).
pub const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 300;
/// Maximum allowed timeout for a single autonomous browser exec turn (24 hours).
pub const MAX_EXEC_TIMEOUT_SECS: u64 = 86_400;
/// Maximum UTF-8 byte length of a browser exec prompt.
pub const MAX_EXEC_PROMPT_BYTES: usize = 64 * 1024;
/// Maximum UTF-8 byte length of a session title.
pub const MAX_EXEC_TITLE_BYTES: usize = 200;
/// Maximum number of queued follow-up prompts per session.
pub const MAX_QUEUED_PROMPTS: usize = 64;

/// Reasoning / browsing effort level for autonomous browser execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExecEffort {
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "minimal")]
    Minimal,
    #[serde(rename = "low")]
    Low,
    #[default]
    #[serde(rename = "medium")]
    Medium,
    #[serde(rename = "high")]
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    #[serde(rename = "max")]
    Max,
    #[serde(rename = "ultrabrowse")]
    Ultrabrowse,
}

impl ExecEffort {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultrabrowse => "ultrabrowse",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" | "x-high" | "x_high" => Ok(Self::XHigh),
            "max" => Ok(Self::Max),
            "ultrabrowse" | "ultra-browse" | "ultra_browse" => Ok(Self::Ultrabrowse),
            other => Err(HubError::config(format!(
                "invalid effort `{other}`: expected off, minimal, low, medium, high, xhigh, max, or ultrabrowse"
            ))),
        }
    }

    /// Behavioral directive embedded into the autonomous browser system prompt.
    pub const fn directive(self) -> &'static str {
        match self {
            Self::Off => "Execute the requested browser steps directly with minimal deliberation.",
            Self::Minimal => "Use brief single-pass verification and return concisely.",
            Self::Low => "Verify key page state before acting and keep exploration shallow.",
            Self::Medium => "Balance thoroughness and speed; inspect snapshots before mutating actions.",
            Self::High => "Inspect full page structure, verify outcomes after each step, and double-check details.",
            Self::XHigh => "Perform deep multi-step verification, cross-check edge cases, and validate every claim against live DOM/text snapshots.",
            Self::Max => "Exhaustively explore relevant links/views, verify all evidence, and provide a complete structured answer.",
            Self::Ultrabrowse => "Ultrabrowse mode: perform deep multi-page research and cross-verification across tabs/views, check primary sources thoroughly, and synthesize all verified findings with citations.",
        }
    }
}

impl fmt::Display for ExecEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Pacing preference for autonomous browser execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExecSpeed {
    #[default]
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "fast")]
    Fast,
    #[serde(rename = "ultrafast")]
    Ultrafast,
}

impl ExecSpeed {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Fast => "fast",
            Self::Ultrafast => "ultrafast",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "default" => Ok(Self::Default),
            "fast" => Ok(Self::Fast),
            "ultrafast" | "ultra-fast" | "ultra_fast" => Ok(Self::Ultrafast),
            other => Err(HubError::config(format!(
                "invalid speed `{other}`: expected default, fast, or ultrafast"
            ))),
        }
    }

    pub const fn directive(self) -> &'static str {
        match self {
            Self::Default => "Standard pacing: wait cleanly for page settlements between actions.",
            Self::Fast => "Fast pacing: minimize redundant snapshots and batch safe reads where possible.",
            Self::Ultrafast => "Ultrafast pacing: prefer compact text snapshots and minimal round-trips.",
        }
    }
}

impl fmt::Display for ExecSpeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Action approval / guardrail policy for autonomous browser execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExecPermission {
    #[serde(rename = "ask")]
    Ask,
    #[default]
    #[serde(rename = "guard")]
    Guard,
    #[serde(rename = "full-access")]
    FullAccess,
}

impl ExecPermission {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Guard => "guard",
            Self::FullAccess => "full-access",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ask" => Ok(Self::Ask),
            "guard" => Ok(Self::Guard),
            "full-access" | "full_access" | "fullaccess" => Ok(Self::FullAccess),
            other => Err(HubError::config(format!(
                "invalid permission `{other}`: expected ask, guard, or full-access"
            ))),
        }
    }

    /// Maps this browser exec permission policy onto the hub harness [`PermissionMode`].
    pub const fn to_harness_permission_mode(self) -> PermissionMode {
        match self {
            Self::Ask => PermissionMode::Supervised,
            Self::Guard => PermissionMode::Auto,
            Self::FullAccess => PermissionMode::FullAccess,
        }
    }

    pub const fn policy_instruction(self) -> &'static str {
        match self {
            Self::Ask => "ASK policy: read-only navigation and snapshots are permitted, but you MUST pause in WaitingUser state and ask for explicit user approval before any state-changing click, form submission, download, upload, login, purchase, or destructive action.",
            Self::Guard => "GUARD policy: routine navigation, reading, and non-destructive interactions are permitted, but you MUST pause in WaitingUser state before high-risk actions (authentication/2FA, CAPTCHA, payments/checkouts, credential entry, file uploads, account deletion, or permission grants).",
            Self::FullAccess => "FULL-ACCESS policy: autonomous browser interaction is permitted across allowed origins, while still honoring fail-closed SSRF/egress guardrails and never bypassing CAPTCHAs or OS security dialogs.",
        }
    }
}

impl fmt::Display for ExecPermission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle state of a [`BrowserExecSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserExecStatus {
    Queued,
    Running,
    WaitingUser,
    Completed,
    Failed,
    Stopped,
    Archived,
}

impl BrowserExecStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::WaitingUser => "waiting_user",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Archived => "archived",
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::WaitingUser)
    }
}

impl fmt::Display for BrowserExecStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Execution status of a single turn within a [`BrowserExecSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserExecTurnStatus {
    Running,
    Completed,
    Failed,
    Interrupted,
    Stopped,
}

/// One browser action / observation step recorded inside a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExecStep {
    pub step_index: u32,
    pub action: String,
    pub summary: String,
    pub timestamp_ms: i64,
}

/// One prompt/response turn executed inside a [`BrowserExecSession`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExecTurn {
    pub turn_id: String,
    pub prompt: String,
    #[serde(default)]
    pub steered: bool,
    pub status: BrowserExecTurnStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tab_id: Option<String>,
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<BrowserExecStep>,
}

/// Input parameters to create and execute an autonomous browser exec session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExecRequest {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default)]
    pub incognito: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: ExecEffort,
    #[serde(default)]
    pub speed: ExecSpeed,
    #[serde(default)]
    pub permission: ExecPermission,
    #[serde(default = "default_exec_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default = "default_true")]
    pub save_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
}

const fn default_exec_timeout_secs() -> u64 {
    DEFAULT_EXEC_TIMEOUT_SECS
}

const fn default_true() -> bool {
    true
}

impl Default for BrowserExecRequest {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            profile: None,
            incognito: false,
            host: None,
            model: None,
            effort: ExecEffort::default(),
            speed: ExecSpeed::default(),
            permission: ExecPermission::default(),
            timeout_secs: DEFAULT_EXEC_TIMEOUT_SECS,
            title: None,
            save_session: true,
            agent_label: None,
        }
    }
}

/// Returns `true` when `profile` names a private/incognito profile (`"private"`, `"private-*"`,
/// `"private:*"`, or `"subprofile:private:*"`, case-insensitively) that must never be persisted.
pub fn is_private_profile_name(profile: Option<&str>) -> bool {
    let Some(raw) = profile.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    lower == "private"
        || lower.starts_with("private-")
        || lower.starts_with("private:")
        || lower == "subprofile:private"
        || lower.starts_with("subprofile:private:")
}

/// Returns `true` when `host` targets the local desktop browser (`None`, blank, or `"local"`).
pub fn is_local_host_target(host: Option<&str>) -> bool {
    host.map(str::trim)
        .filter(|h| !h.is_empty())
        .is_none_or(|h| h.eq_ignore_ascii_case("local"))
}

impl BrowserExecRequest {
    /// Validates request parameters before creating a session.
    pub fn validate(&self) -> Result<()> {
        validate_prompt(&self.prompt)?;
        if self.timeout_secs == 0 || self.timeout_secs > MAX_EXEC_TIMEOUT_SECS {
            return Err(HubError::config(format!(
                "timeout_secs must be between 1 and {MAX_EXEC_TIMEOUT_SECS} seconds"
            )));
        }
        if let Some(profile) = self.profile.as_deref() {
            validate_identifier("profile", profile)?;
            if is_private_profile_name(Some(profile)) && self.save_session {
                return Err(HubError::config(
                    "cannot persist a private browser profile session (`saveSession=true` is not allowed for private profiles)",
                ));
            }
        }
        if let Some(host) = self.host.as_deref() {
            validate_identifier("host", host)?;
            if !is_local_host_target(Some(host)) {
                return Err(HubError::config(format!(
                    "remote-host browser exec (`host={}`) is not supported yet; omit `host` or use `local` to execute against the local browser",
                    host.trim()
                )));
            }
        }
        if let Some(title) = self.title.as_deref() {
            let trimmed = title.trim();
            if trimmed.len() > MAX_EXEC_TITLE_BYTES {
                return Err(HubError::config(format!(
                    "title must be at most {MAX_EXEC_TITLE_BYTES} bytes"
                )));
            }
            if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(HubError::config(
                    "title must not contain control characters",
                ));
            }
        }
        if let Some(agent_label) = self.agent_label.as_deref() {
            validate_identifier("agent_label", agent_label)?;
        }
        Ok(())
    }
}

/// Durable or RAM-only autonomous browser execution session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExecSession {
    pub id: String,
    pub title: String,
    pub status: BrowserExecStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default)]
    pub incognito: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: ExecEffort,
    #[serde(default)]
    pub speed: ExecSpeed,
    #[serde(default)]
    pub permission: ExecPermission,
    #[serde(default = "default_exec_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub save_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tab_id: Option<String>,
    #[serde(default)]
    pub turns: Vec<BrowserExecTurn>,
    #[serde(default)]
    pub queued_prompts: VecDeque<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_prompt: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Paginated list result returned by [`BrowserExecSessionStore::list_sessions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExecSessionList {
    pub sessions: Vec<BrowserExecSession>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub has_more: bool,
    pub save_sessions_default: bool,
}

/// Target binding metadata produced by [`build_browser_exec_instructions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserBridgeTarget {
    pub host: Option<String>,
    pub profile: Option<String>,
    pub incognito: bool,
    pub active_tab_id: Option<String>,
}

/// Fully rendered prompt/policy instructions for one autonomous browser turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExecInstructions {
    pub system_prompt: String,
    pub user_prompt: String,
    pub bridge_target: BrowserBridgeTarget,
    pub permission_mode: PermissionMode,
}

/// Builds deterministic system and user instructions binding profile, incognito privacy fence,
/// permission policy, effort/speed directives, and browser bridge targeting.
pub fn build_browser_exec_instructions(
    session: &BrowserExecSession,
    current_prompt: &str,
) -> BrowserExecInstructions {
    let mut lines = Vec::new();
    lines.push("You are the Ferryx autonomous browser execution agent.".to_owned());
    lines.push(format!("Session ID: {}", session.id));

    if let Some(agent) = session.agent_label.as_deref() {
        lines.push(format!("Agent label: {agent}"));
    }
    if let Some(model) = session.model.as_deref() {
        lines.push(format!("Requested model: {model}"));
    }

    // Profile & strict incognito privacy fence.
    if session.incognito {
        lines.push(
            "PRIVACY FENCE (INCOGNITO): Run strictly in an isolated ephemeral incognito context. \
             NEVER read, inherit, or export persisted cookies, storage, or login state from any \
             saved profile. NEVER persist transcripts, artifacts, or session history to disk."
                .to_owned(),
        );
    } else {
        let profile_label = session.profile.as_deref().unwrap_or("default");
        lines.push(format!(
            "Target browser profile: `{profile_label}` (bind all browser bridge actions strictly to this profile)."
        ));
    }

    // Browser bridge targeting.
    match session.host.as_deref() {
        Some(host) => lines.push(format!(
            "Browser bridge target: paired remote host `{host}` via authenticated Ferryx browser bridge."
        )),
        None => lines.push(
            "Browser bridge target: local desktop `ferryx-browser` control bridge (fail-closed egress policy active)."
                .to_owned(),
        ),
    }
    if let Some(tab_id) = session.active_tab_id.as_deref() {
        lines.push(format!(
            "Active browser tab binding: `{tab_id}` (reuse this tab unless the task explicitly requires a new tab)."
        ));
    }

    // Permission, effort, and speed directives.
    lines.push(format!(
        "Permission policy ({}): {}",
        session.permission.as_str(),
        session.permission.policy_instruction()
    ));
    lines.push(format!(
        "Effort directive ({}): {}",
        session.effort.as_str(),
        session.effort.directive()
    ));
    lines.push(format!(
        "Speed directive ({}): {}",
        session.speed.as_str(),
        session.speed.directive()
    ));
    lines.push(format!(
        "Turn timeout budget: {}s. Report progress concisely and verify page outcomes before answering.",
        session.timeout_secs
    ));

    // Include bounded recent turn context for multi-turn continuity.
    let prior_completed: Vec<&BrowserExecTurn> = session
        .turns
        .iter()
        .filter(|turn| {
            matches!(
                turn.status,
                BrowserExecTurnStatus::Completed | BrowserExecTurnStatus::Interrupted
            )
        })
        .collect();
    if !prior_completed.is_empty() {
        lines.push("Prior session turn context:".to_owned());
        let start = prior_completed.len().saturating_sub(6);
        for turn in &prior_completed[start..] {
            let outcome = turn
                .answer
                .as_deref()
                .map(|a| truncate_utf8(a, 240))
                .unwrap_or_else(|| format!("[{:?}]", turn.status));
            lines.push(format!(
                "- Prompt: {} => Result: {}",
                truncate_utf8(&turn.prompt, 160),
                outcome
            ));
        }
    }

    BrowserExecInstructions {
        system_prompt: lines.join("\n"),
        user_prompt: current_prompt.trim().to_owned(),
        bridge_target: BrowserBridgeTarget {
            host: session.host.clone(),
            profile: if session.incognito {
                None
            } else {
                session.profile.clone()
            },
            incognito: session.incognito,
            active_tab_id: session.active_tab_id.clone(),
        },
        permission_mode: session.permission.to_harness_permission_mode(),
    }
}

/// Reason an in-flight turn cancellation token was triggered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnCancelReason {
    None,
    Steer(String),
    Stop,
    Timeout,
}

#[derive(Clone)]
struct ActiveTurnHandle {
    turn_id: String,
    cancel_tx: watch::Sender<TurnCancelReason>,
}

/// Cancellation receiver passed into [`BrowserExecTurnRunner::run_turn`].
#[derive(Clone)]
pub struct TurnCancelReceiver {
    rx: watch::Receiver<TurnCancelReason>,
}

impl TurnCancelReceiver {
    /// Returns the current cancellation reason without blocking.
    pub fn reason(&self) -> TurnCancelReason {
        self.rx.borrow().clone()
    }

    /// Returns `true` if cancellation (steer, stop, or timeout) has been signalled.
    pub fn is_cancelled(&self) -> bool {
        !matches!(*self.rx.borrow(), TurnCancelReason::None)
    }

    /// Waits until a non-`None` cancellation signal arrives.
    pub async fn cancelled(&mut self) -> TurnCancelReason {
        loop {
            {
                let current = self.rx.borrow().clone();
                if !matches!(current, TurnCancelReason::None) {
                    return current;
                }
            }
            if self.rx.changed().await.is_err() {
                return TurnCancelReason::Stop;
            }
        }
    }
}

/// On-disk JSON payload persisted at `<data>/browser/exec-sessions.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedExecStore {
    #[serde(default = "default_store_version")]
    version: u32,
    #[serde(default = "default_true")]
    save_sessions_default: bool,
    #[serde(default)]
    sessions: Vec<BrowserExecSession>,
}

const fn default_store_version() -> u32 {
    BROWSER_EXEC_STORE_VERSION
}

impl Default for PersistedExecStore {
    fn default() -> Self {
        Self {
            version: BROWSER_EXEC_STORE_VERSION,
            save_sessions_default: true,
            sessions: Vec::new(),
        }
    }
}

struct StoreInner {
    save_sessions_default: bool,
    sessions: HashMap<String, BrowserExecSession>,
    running_sessions: HashSet<String>,
    active_turns: HashMap<String, ActiveTurnHandle>,
    write_seq: u64,
}

/// RAII claim ensuring at most one `run_session` loop drives a session at a time, released
/// automatically even if the driving future is cancelled/dropped mid-turn.
struct SessionRunGuard {
    store: Arc<BrowserExecSessionStore>,
    session_id: String,
}

impl Drop for SessionRunGuard {
    fn drop(&mut self) {
        let mut guard = self
            .store
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.running_sessions.remove(&self.session_id);
    }
}

/// RAII guard spanning one active turn until `finish_turn_async` takes over; if the driving
/// future is cancelled/dropped mid-turn, `Drop` cleans up `active_turns` and settles any still
/// `Running` turn/session to `Stopped` so the session is never wedged.
struct ActiveTurnGuard {
    store: Arc<BrowserExecSessionStore>,
    session_id: String,
    turn_id: String,
    armed: bool,
}

impl ActiveTurnGuard {
    fn new(store: Arc<BrowserExecSessionStore>, session_id: String, turn_id: String) -> Self {
        Self {
            store,
            session_id,
            turn_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut guard = self
            .store
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if guard
            .active_turns
            .get(&self.session_id)
            .is_some_and(|handle| handle.turn_id == self.turn_id)
        {
            if let Some(handle) = guard.active_turns.remove(&self.session_id) {
                let _ = handle.cancel_tx.send(TurnCancelReason::Stop);
            }
        }
        let now = now_ms();
        let should_persist = if let Some(session) = guard.sessions.get_mut(&self.session_id) {
            let mut changed = false;
            if let Some(turn) = session
                .turns
                .iter_mut()
                .rev()
                .find(|t| t.turn_id == self.turn_id)
            {
                if turn.status == BrowserExecTurnStatus::Running {
                    turn.status = BrowserExecTurnStatus::Stopped;
                    turn.finished_at_ms.get_or_insert(now);
                    changed = true;
                }
            }
            if session.status == BrowserExecStatus::Running {
                session.status = BrowserExecStatus::Stopped;
                changed = true;
            }
            if changed {
                session.updated_at_ms = now;
            }
            changed
                && session.save_session
                && !session.incognito
                && !is_private_profile_name(session.profile.as_deref())
        } else {
            false
        };
        let pending = if should_persist {
            self.store.prepare_persist(&mut guard).ok().flatten()
        } else {
            None
        };
        drop(guard);
        if let Some(pending) = pending {
            let io_lock = Arc::clone(&self.store.io_lock);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = write_pending_persist(&io_lock, pending);
                });
            } else {
                let _ = write_pending_persist(&io_lock, pending);
            }
        }
    }
}

struct PendingPersist {
    path: PathBuf,
    seq: u64,
    bytes: Vec<u8>,
}

/// Thread-safe, durable session store for autonomous browser exec sessions.
///
/// Persists saved non-incognito sessions atomically to `<data>/browser/exec-sessions.json`
/// (mode `0600` on Unix). Incognito sessions and sessions with `save_session == false` stay
/// strictly in RAM and are NEVER written to disk.
pub struct BrowserExecSessionStore {
    storage_path: Option<PathBuf>,
    inner: Mutex<StoreInner>,
    /// Serializes disk writes (tracking last written `write_seq`) without holding `inner`
    /// across file I/O.
    io_lock: Arc<Mutex<u64>>,
}

impl BrowserExecSessionStore {
    /// Opens (or initializes) a durable session store backed by `path`.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let persisted = read_store_file(&path)?;
        let mut sessions = HashMap::with_capacity(persisted.sessions.len());
        for mut session in persisted.sessions {
            // Defense in depth: never retain an incognito/private session if hand-edited onto disk.
            if session.incognito || is_private_profile_name(session.profile.as_deref()) {
                continue;
            }
            // Any turn left `Running` across a process crash is settled as `Stopped`.
            if session.status == BrowserExecStatus::Running {
                session.status = BrowserExecStatus::Stopped;
                for turn in &mut session.turns {
                    if turn.status == BrowserExecTurnStatus::Running {
                        turn.status = BrowserExecTurnStatus::Stopped;
                        turn.finished_at_ms.get_or_insert(session.updated_at_ms);
                    }
                }
            }
            sessions.insert(session.id.clone(), session);
        }
        Ok(Self {
            storage_path: Some(path),
            inner: Mutex::new(StoreInner {
                save_sessions_default: persisted.save_sessions_default,
                sessions,
                running_sessions: HashSet::new(),
                active_turns: HashMap::new(),
                write_seq: 0,
            }),
            io_lock: Arc::new(Mutex::new(0)),
        })
    }

    /// Opens the default durable store at `<data>/browser/exec-sessions.json`.
    pub fn open_default() -> Result<Self> {
        let path = default_exec_sessions_path().ok_or_else(|| {
            HubError::config(
                "cannot resolve Ferryx data directory for browser exec session store",
            )
        })?;
        Self::open(path)
    }

    /// Creates a purely in-memory store (no disk I/O).
    pub fn in_memory() -> Self {
        Self {
            storage_path: None,
            inner: Mutex::new(StoreInner {
                save_sessions_default: true,
                sessions: HashMap::new(),
                running_sessions: HashSet::new(),
                active_turns: HashMap::new(),
                write_seq: 0,
            }),
            io_lock: Arc::new(Mutex::new(0)),
        }
    }

    /// Backing file path, if durable persistence is enabled.
    pub fn path(&self) -> Option<&Path> {
        self.storage_path.as_deref()
    }

    /// Returns whether `id` currently has an active runner or turn running.
    pub fn is_session_running(&self, id: &str) -> bool {
        let trimmed = id.trim();
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.running_sessions.contains(trimmed) || guard.active_turns.contains_key(trimmed)
    }

    fn try_claim_runner(self: &Arc<Self>, session_id: &str) -> Result<SessionRunGuard> {
        let trimmed_id = session_id.trim();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !guard.sessions.contains_key(trimmed_id) {
            return Err(HubError::message(format!(
                "browser exec session `{trimmed_id}` not found"
            )));
        }
        if guard.active_turns.contains_key(trimmed_id)
            || !guard.running_sessions.insert(trimmed_id.to_owned())
        {
            return Err(HubError::message(format!(
                "browser exec session `{trimmed_id}` is busy: a turn is already running"
            )));
        }
        Ok(SessionRunGuard {
            store: Arc::clone(self),
            session_id: trimmed_id.to_owned(),
        })
    }

    /// Current default policy for persisting new non-incognito sessions.
    pub fn save_sessions_default(&self) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.save_sessions_default
    }

    fn set_save_sessions_default_in_memory(
        &self,
        enabled: bool,
    ) -> Result<(bool, Option<PendingPersist>)> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.save_sessions_default = enabled;
        let pending = self.prepare_persist(&mut guard)?;
        Ok((guard.save_sessions_default, pending))
    }

    /// Updates and persists the default `save_sessions_default` preference.
    pub fn set_save_sessions_default(&self, enabled: bool) -> Result<bool> {
        let (value, pending) = self.set_save_sessions_default_in_memory(enabled)?;
        self.commit_persist_sync(pending)?;
        Ok(value)
    }

    /// Async variant of [`Self::set_save_sessions_default`] offloading disk I/O to
    /// `tokio::task::spawn_blocking`.
    pub async fn set_save_sessions_default_async(&self, enabled: bool) -> Result<bool> {
        let (value, pending) = self.set_save_sessions_default_in_memory(enabled)?;
        self.commit_persist_async(pending).await?;
        Ok(value)
    }

    fn create_session_in_memory(
        &self,
        request: BrowserExecRequest,
    ) -> Result<(BrowserExecSession, Option<PendingPersist>)> {
        request.validate()?;
        let now = now_ms();
        let prompt = request.prompt.trim().to_owned();
        let title = request
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| derive_session_title(&prompt));

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        // Incognito and private-profile sessions are strictly RAM-only, even if the caller passed
        // save_session=true.
        let effective_incognito =
            request.incognito || is_private_profile_name(request.profile.as_deref());
        let save_session = if effective_incognito {
            false
        } else {
            request.save_session
        };

        let mut queued_prompts = VecDeque::new();
        queued_prompts.push_back(prompt);

        let session = BrowserExecSession {
            id: format!("bses_{}", uuid::Uuid::new_v4().simple()),
            title,
            status: BrowserExecStatus::Queued,
            profile: if effective_incognito {
                None
            } else {
                request
                    .profile
                    .map(|p| p.trim().to_owned())
                    .filter(|p| !p.is_empty())
            },
            incognito: effective_incognito,
            host: request
                .host
                .map(|h| h.trim().to_owned())
                .filter(|h| !h.is_empty()),
            model: request
                .model
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty()),
            effort: request.effort,
            speed: request.speed,
            permission: request.permission,
            timeout_secs: request.timeout_secs,
            save_session,
            agent_label: request
                .agent_label
                .map(|a| a.trim().to_owned())
                .filter(|a| !a.is_empty()),
            active_tab_id: None,
            turns: Vec::new(),
            queued_prompts,
            steer_prompt: None,
            created_at_ms: now,
            updated_at_ms: now,
            last_answer: None,
            error: None,
        };

        guard.sessions.insert(session.id.clone(), session.clone());
        let pending = if session.save_session && !session.incognito {
            self.prepare_persist(&mut guard)?
        } else {
            None
        };
        Ok((session, pending))
    }

    /// Creates a new browser exec session with a queued initial prompt.
    ///
    /// Security/privacy invariant: when `request.incognito` is `true`, `save_session` is
    /// unconditionally forced to `false` and the session is NEVER persisted to disk.
    pub fn create_session(&self, request: BrowserExecRequest) -> Result<BrowserExecSession> {
        let (session, pending) = self.create_session_in_memory(request)?;
        self.commit_persist_sync(pending)?;
        Ok(session)
    }

    /// Async variant of [`Self::create_session`] offloading disk I/O to
    /// `tokio::task::spawn_blocking`.
    pub async fn create_session_async(
        &self,
        request: BrowserExecRequest,
    ) -> Result<BrowserExecSession> {
        let (session, pending) = self.create_session_in_memory(request)?;
        self.commit_persist_async(pending).await?;
        Ok(session)
    }

    /// Lists sessions sorted newest-first with offset/limit pagination and archive/unsaved filters.
    pub fn list_sessions(
        &self,
        limit: usize,
        offset: usize,
        include_archived: bool,
        include_unsaved: bool,
    ) -> Result<BrowserExecSessionList> {
        self.list_sessions_filtered(limit, offset, include_archived, include_unsaved, None)
    }

    /// Lists sessions sorted newest-first with optional case-insensitive `host` filtering.
    pub fn list_sessions_filtered(
        &self,
        limit: usize,
        offset: usize,
        include_archived: bool,
        include_unsaved: bool,
        host: Option<&str>,
    ) -> Result<BrowserExecSessionList> {
        let host_filter = host.map(str::trim).filter(|h| !h.is_empty());
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut filtered: Vec<BrowserExecSession> = guard
            .sessions
            .values()
            .filter(|s| include_archived || s.status != BrowserExecStatus::Archived)
            .filter(|s| {
                include_unsaved
                    || (s.save_session
                        && !s.incognito
                        && !is_private_profile_name(s.profile.as_deref()))
            })
            .filter(|s| {
                host_filter.is_none_or(|h| {
                    s.host
                        .as_deref()
                        .is_some_and(|sh| sh.eq_ignore_ascii_case(h))
                })
            })
            .cloned()
            .collect();
        filtered.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
                .then_with(|| a.id.cmp(&b.id))
        });

        let total = filtered.len();
        let effective_limit = limit.clamp(1, 500);
        let page: Vec<BrowserExecSession> = filtered
            .into_iter()
            .skip(offset)
            .take(effective_limit)
            .collect();
        let has_more = offset.saturating_add(page.len()) < total;

        Ok(BrowserExecSessionList {
            sessions: page,
            total,
            limit: effective_limit,
            offset,
            has_more,
            save_sessions_default: guard.save_sessions_default,
        })
    }

    /// Returns full details for a single session by ID.
    pub fn inspect_session(&self, id: &str) -> Result<BrowserExecSession> {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return Err(HubError::config("session id must not be empty"));
        }
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard
            .sessions
            .get(trimmed)
            .cloned()
            .ok_or_else(|| HubError::message(format!("browser exec session `{trimmed}` not found")))
    }

    fn resume_session_in_memory_inner(
        &self,
        id: &str,
        prompt: Option<String>,
        claim_store: Option<&Arc<Self>>,
    ) -> Result<(
        BrowserExecSession,
        Option<PendingPersist>,
        Option<SessionRunGuard>,
    )> {
        let trimmed_id = id.trim();
        let cleaned_prompt = match prompt {
            Some(raw) => {
                validate_prompt(&raw)?;
                Some(raw.trim().to_owned())
            }
            None => None,
        };

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let already_running = guard.running_sessions.contains(trimmed_id)
            || guard.active_turns.contains_key(trimmed_id);
        let session = guard.sessions.get_mut(trimmed_id).ok_or_else(|| {
            HubError::message(format!("browser exec session `{trimmed_id}` not found"))
        })?;

        if session.status == BrowserExecStatus::Archived {
            return Err(HubError::message(format!(
                "cannot resume archived browser exec session `{trimmed_id}`"
            )));
        }

        if let Some(next_prompt) = cleaned_prompt {
            if session.queued_prompts.len() >= MAX_QUEUED_PROMPTS {
                return Err(HubError::message(format!(
                    "browser exec session `{trimmed_id}` queue is full (max {MAX_QUEUED_PROMPTS})"
                )));
            }
            session.queued_prompts.push_back(next_prompt);
        } else if session.steer_prompt.is_none() && session.queued_prompts.is_empty() {
            match session.status {
                BrowserExecStatus::WaitingUser => {
                    session
                        .queued_prompts
                        .push_back("Continue from where you paused after user handoff.".to_owned());
                }
                BrowserExecStatus::Stopped => {
                    let continuation = session
                        .turns
                        .iter()
                        .rev()
                        .find(|t| {
                            matches!(
                                t.status,
                                BrowserExecTurnStatus::Stopped | BrowserExecTurnStatus::Interrupted
                            )
                        })
                        .map(|t| t.prompt.clone())
                        .unwrap_or_else(|| "Continue the previous browser task.".to_owned());
                    session.queued_prompts.push_back(continuation);
                }
                BrowserExecStatus::Running => {}
                BrowserExecStatus::Queued if already_running => {}
                BrowserExecStatus::Queued
                | BrowserExecStatus::Completed
                | BrowserExecStatus::Failed
                | BrowserExecStatus::Archived => {
                    return Err(HubError::message(format!(
                        "browser exec session `{trimmed_id}` has no pending work; provide a follow-up prompt to resume"
                    )));
                }
            }
        }

        if session.status != BrowserExecStatus::Running {
            session.status = BrowserExecStatus::Queued;
        }
        session.error = None;
        session.updated_at_ms = now_ms();
        let snapshot = session.clone();
        let run_guard = match claim_store {
            Some(store_arc) if !already_running => {
                guard.running_sessions.insert(trimmed_id.to_owned());
                Some(SessionRunGuard {
                    store: Arc::clone(store_arc),
                    session_id: trimmed_id.to_owned(),
                })
            }
            _ => None,
        };
        let pending = if snapshot.save_session
            && !snapshot.incognito
            && !is_private_profile_name(snapshot.profile.as_deref())
        {
            self.prepare_persist(&mut guard)?
        } else {
            None
        };
        Ok((snapshot, pending, run_guard))
    }

    fn resume_session_in_memory(
        &self,
        id: &str,
        prompt: Option<String>,
    ) -> Result<(BrowserExecSession, Option<PendingPersist>)> {
        let (snapshot, pending, _) = self.resume_session_in_memory_inner(id, prompt, None)?;
        Ok((snapshot, pending))
    }

    async fn resume_session_and_claim_async(
        self: &Arc<Self>,
        id: &str,
        prompt: Option<String>,
    ) -> Result<(BrowserExecSession, Option<SessionRunGuard>)> {
        let (snapshot, pending, run_guard) =
            self.resume_session_in_memory_inner(id, prompt, Some(self))?;
        self.commit_persist_async(pending).await?;
        Ok((snapshot, run_guard))
    }

    /// Resumes an existing non-archived session, optionally appending a new prompt to execute.
    pub fn resume_session(
        &self,
        id: &str,
        prompt: Option<String>,
    ) -> Result<BrowserExecSession> {
        let (snapshot, pending) = self.resume_session_in_memory(id, prompt)?;
        self.commit_persist_sync(pending)?;
        Ok(snapshot)
    }

    /// Async variant of [`Self::resume_session`] offloading disk I/O to
    /// `tokio::task::spawn_blocking`.
    pub async fn resume_session_async(
        &self,
        id: &str,
        prompt: Option<String>,
    ) -> Result<BrowserExecSession> {
        let (snapshot, pending) = self.resume_session_in_memory(id, prompt)?;
        self.commit_persist_async(pending).await?;
        Ok(snapshot)
    }

    fn steer_session_in_memory(
        &self,
        id: &str,
        prompt: String,
    ) -> Result<(BrowserExecSession, Option<PendingPersist>)> {
        let trimmed_id = id.trim();
        validate_prompt(&prompt)?;
        let cleaned = prompt.trim().to_owned();

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(session) = guard.sessions.get_mut(trimmed_id) else {
            return Err(HubError::message(format!(
                "browser exec session `{trimmed_id}` not found"
            )));
        };

        if session.status == BrowserExecStatus::Archived {
            return Err(HubError::message(format!(
                "cannot steer archived browser exec session `{trimmed_id}`"
            )));
        }

        let now = now_ms();
        session.steer_prompt = Some(cleaned.clone());
        session.error = None;
        for turn in session.turns.iter_mut().rev() {
            if turn.status == BrowserExecTurnStatus::Running {
                turn.status = BrowserExecTurnStatus::Interrupted;
                turn.finished_at_ms.get_or_insert(now);
                break;
            }
        }
        if matches!(
            session.status,
            BrowserExecStatus::Completed
                | BrowserExecStatus::Failed
                | BrowserExecStatus::Stopped
                | BrowserExecStatus::WaitingUser
        ) {
            session.status = BrowserExecStatus::Queued;
        }
        session.updated_at_ms = now;
        let snapshot = session.clone();

        if let Some(handle) = guard.active_turns.get(trimmed_id) {
            let _ = handle.cancel_tx.send(TurnCancelReason::Steer(cleaned));
        }
        let pending = if snapshot.save_session && !snapshot.incognito {
            self.prepare_persist(&mut guard)?
        } else {
            None
        };
        Ok((snapshot, pending))
    }

    /// Interrupts any active turn token on `id` and injects a high-priority steering prompt.
    pub fn steer_session(&self, id: &str, prompt: String) -> Result<BrowserExecSession> {
        let (snapshot, pending) = self.steer_session_in_memory(id, prompt)?;
        self.commit_persist_sync(pending)?;
        Ok(snapshot)
    }

    /// Async variant of [`Self::steer_session`] offloading disk I/O to
    /// `tokio::task::spawn_blocking`.
    pub async fn steer_session_async(
        &self,
        id: &str,
        prompt: String,
    ) -> Result<BrowserExecSession> {
        let (snapshot, pending) = self.steer_session_in_memory(id, prompt)?;
        self.commit_persist_async(pending).await?;
        Ok(snapshot)
    }

    fn queue_session_in_memory(
        &self,
        id: &str,
        prompt: String,
    ) -> Result<(BrowserExecSession, Option<PendingPersist>)> {
        let trimmed_id = id.trim();
        validate_prompt(&prompt)?;
        let cleaned = prompt.trim().to_owned();

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(session) = guard.sessions.get_mut(trimmed_id) else {
            return Err(HubError::message(format!(
                "browser exec session `{trimmed_id}` not found"
            )));
        };

        if session.status == BrowserExecStatus::Archived {
            return Err(HubError::message(format!(
                "cannot queue prompt on archived browser exec session `{trimmed_id}`"
            )));
        }
        if session.queued_prompts.len() >= MAX_QUEUED_PROMPTS {
            return Err(HubError::message(format!(
                "browser exec session `{trimmed_id}` queue is full (max {MAX_QUEUED_PROMPTS})"
            )));
        }

        session.queued_prompts.push_back(cleaned);
        if matches!(
            session.status,
            BrowserExecStatus::Completed | BrowserExecStatus::Stopped | BrowserExecStatus::Failed
        ) {
            session.status = BrowserExecStatus::Queued;
        }
        session.updated_at_ms = now_ms();
        let snapshot = session.clone();
        let pending = if snapshot.save_session && !snapshot.incognito {
            self.prepare_persist(&mut guard)?
        } else {
            None
        };
        Ok((snapshot, pending))
    }

    /// Appends a follow-up prompt executed in FIFO order after the current turn finishes.
    pub fn queue_session(&self, id: &str, prompt: String) -> Result<BrowserExecSession> {
        let (snapshot, pending) = self.queue_session_in_memory(id, prompt)?;
        self.commit_persist_sync(pending)?;
        Ok(snapshot)
    }

    /// Async variant of [`Self::queue_session`] offloading disk I/O to
    /// `tokio::task::spawn_blocking`.
    pub async fn queue_session_async(
        &self,
        id: &str,
        prompt: String,
    ) -> Result<BrowserExecSession> {
        let (snapshot, pending) = self.queue_session_in_memory(id, prompt)?;
        self.commit_persist_async(pending).await?;
        Ok(snapshot)
    }

    fn stop_session_in_memory(
        &self,
        id: &str,
    ) -> Result<(BrowserExecSession, Option<PendingPersist>)> {
        let trimmed_id = id.trim();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(session) = guard.sessions.get_mut(trimmed_id) else {
            return Err(HubError::message(format!(
                "browser exec session `{trimmed_id}` not found"
            )));
        };

        if session.status == BrowserExecStatus::Archived {
            return Err(HubError::message(format!(
                "cannot stop archived browser exec session `{trimmed_id}`"
            )));
        }

        let now = now_ms();
        session.steer_prompt = None;
        session.status = BrowserExecStatus::Stopped;
        for turn in session.turns.iter_mut().rev() {
            if turn.status == BrowserExecTurnStatus::Running {
                turn.status = BrowserExecTurnStatus::Stopped;
                turn.finished_at_ms.get_or_insert(now);
            }
        }
        session.updated_at_ms = now;
        let snapshot = session.clone();

        if let Some(handle) = guard.active_turns.remove(trimmed_id) {
            let _ = handle.cancel_tx.send(TurnCancelReason::Stop);
        }
        let pending = if snapshot.save_session && !snapshot.incognito {
            self.prepare_persist(&mut guard)?
        } else {
            None
        };
        Ok((snapshot, pending))
    }

    /// Cancels any active turn and transitions the session to [`BrowserExecStatus::Stopped`].
    pub fn stop_session(&self, id: &str) -> Result<BrowserExecSession> {
        let (snapshot, pending) = self.stop_session_in_memory(id)?;
        self.commit_persist_sync(pending)?;
        Ok(snapshot)
    }

    /// Async variant of [`Self::stop_session`] offloading disk I/O to
    /// `tokio::task::spawn_blocking`.
    pub async fn stop_session_async(&self, id: &str) -> Result<BrowserExecSession> {
        let (snapshot, pending) = self.stop_session_in_memory(id)?;
        self.commit_persist_async(pending).await?;
        Ok(snapshot)
    }

    fn archive_session_in_memory(
        &self,
        id: &str,
    ) -> Result<(BrowserExecSession, Option<PendingPersist>)> {
        let trimmed_id = id.trim();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(session) = guard.sessions.get_mut(trimmed_id) else {
            return Err(HubError::message(format!(
                "browser exec session `{trimmed_id}` not found"
            )));
        };

        let now = now_ms();
        session.steer_prompt = None;
        session.status = BrowserExecStatus::Archived;
        for turn in session.turns.iter_mut().rev() {
            if turn.status == BrowserExecTurnStatus::Running {
                turn.status = BrowserExecTurnStatus::Stopped;
                turn.finished_at_ms.get_or_insert(now);
            }
        }
        session.updated_at_ms = now;
        let snapshot = session.clone();

        if let Some(handle) = guard.active_turns.remove(trimmed_id) {
            let _ = handle.cancel_tx.send(TurnCancelReason::Stop);
        }
        let pending = if snapshot.save_session && !snapshot.incognito {
            self.prepare_persist(&mut guard)?
        } else {
            None
        };
        Ok((snapshot, pending))
    }

    /// Stops any active turn and archives the session so it is hidden from default listings.
    pub fn archive_session(&self, id: &str) -> Result<BrowserExecSession> {
        let (snapshot, pending) = self.archive_session_in_memory(id)?;
        self.commit_persist_sync(pending)?;
        Ok(snapshot)
    }

    /// Async variant of [`Self::archive_session`] offloading disk I/O to
    /// `tokio::task::spawn_blocking`.
    pub async fn archive_session_async(&self, id: &str) -> Result<BrowserExecSession> {
        let (snapshot, pending) = self.archive_session_in_memory(id)?;
        self.commit_persist_async(pending).await?;
        Ok(snapshot)
    }

    fn delete_session_in_memory(&self, id: &str) -> Result<(bool, Option<PendingPersist>)> {
        let trimmed_id = id.trim();
        if trimmed_id.is_empty() {
            return Err(HubError::config("session id must not be empty"));
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(handle) = guard.active_turns.remove(trimmed_id) {
            let _ = handle.cancel_tx.send(TurnCancelReason::Stop);
        }
        let removed = guard.sessions.remove(trimmed_id);
        let Some(removed) = removed else {
            return Ok((false, None));
        };
        let pending = if removed.save_session && !removed.incognito {
            self.prepare_persist(&mut guard)?
        } else {
            None
        };
        Ok((true, pending))
    }

    /// Permanently deletes a session from RAM and disk. Returns `true` if the session existed.
    pub fn delete_session(&self, id: &str) -> Result<bool> {
        let (deleted, pending) = self.delete_session_in_memory(id)?;
        self.commit_persist_sync(pending)?;
        Ok(deleted)
    }

    /// Async variant of [`Self::delete_session`] offloading disk I/O to
    /// `tokio::task::spawn_blocking`.
    pub async fn delete_session_async(&self, id: &str) -> Result<bool> {
        let (deleted, pending) = self.delete_session_in_memory(id)?;
        self.commit_persist_async(pending).await?;
        Ok(deleted)
    }

    /// Takes the next prompt to execute (`steer_prompt` takes priority over FIFO `queued_prompts`)
    /// and opens a new `Running` turn with a fresh cancellation channel.
    ///
    /// Rejects overlapping runs when `session_id` already has an active turn so concurrent
    /// `run_session` calls never cancel each other.
    fn begin_next_turn_in_memory(
        &self,
        session_id: &str,
    ) -> Result<(
        Option<(BrowserExecSession, BrowserExecTurn, TurnCancelReceiver)>,
        Option<PendingPersist>,
    )> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if guard.active_turns.contains_key(session_id) {
            return Err(HubError::message(format!(
                "browser exec session `{session_id}` is busy: a turn is already running"
            )));
        }
        let Some(session) = guard.sessions.get_mut(session_id) else {
            return Err(HubError::message(format!(
                "browser exec session `{session_id}` not found"
            )));
        };

        if matches!(
            session.status,
            BrowserExecStatus::Stopped | BrowserExecStatus::Archived
        ) {
            return Ok((None, None));
        }

        let (prompt, steered) = if let Some(steer) = session.steer_prompt.take() {
            (steer, true)
        } else if let Some(queued) = session.queued_prompts.pop_front() {
            (queued, false)
        } else {
            return Ok((None, None));
        };

        let now = now_ms();
        let turn = BrowserExecTurn {
            turn_id: format!("bturn_{}", uuid::Uuid::new_v4().simple()),
            prompt,
            steered,
            status: BrowserExecTurnStatus::Running,
            answer: None,
            error: None,
            active_tab_id: session.active_tab_id.clone(),
            started_at_ms: now,
            finished_at_ms: None,
            steps: Vec::new(),
        };
        session.status = BrowserExecStatus::Running;
        session.error = None;
        session.turns.push(turn.clone());
        session.updated_at_ms = now;
        let snapshot = session.clone();

        let (cancel_tx, cancel_rx) = watch::channel(TurnCancelReason::None);
        guard.active_turns.insert(
            session_id.to_owned(),
            ActiveTurnHandle {
                turn_id: turn.turn_id.clone(),
                cancel_tx,
            },
        );
        let pending = if snapshot.save_session && !snapshot.incognito {
            self.prepare_persist(&mut guard)?
        } else {
            None
        };

        Ok((
            Some((snapshot, turn, TurnCancelReceiver { rx: cancel_rx })),
            pending,
        ))
    }

    async fn begin_next_turn_async(
        &self,
        session_id: &str,
    ) -> Result<Option<(BrowserExecSession, BrowserExecTurn, TurnCancelReceiver)>> {
        let (next, pending) = self.begin_next_turn_in_memory(session_id)?;
        self.commit_persist_async(pending).await?;
        Ok(next)
    }

    async fn begin_next_turn_guarded_async(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<
        Option<(
            BrowserExecSession,
            BrowserExecTurn,
            TurnCancelReceiver,
            ActiveTurnGuard,
        )>,
    > {
        let (next, pending) = self.begin_next_turn_in_memory(session_id)?;
        let Some((snapshot, turn, cancel_rx)) = next else {
            return Ok(None);
        };
        let guard = ActiveTurnGuard::new(
            Arc::clone(self),
            session_id.to_owned(),
            turn.turn_id.clone(),
        );
        self.commit_persist_async(pending).await?;
        Ok(Some((snapshot, turn, cancel_rx, guard)))
    }

    fn finish_turn_in_memory(
        &self,
        session_id: &str,
        turn_id: &str,
        outcome: TurnSettlement,
    ) -> Result<(BrowserExecSession, Option<PendingPersist>)> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if guard
            .active_turns
            .get(session_id)
            .is_some_and(|handle| handle.turn_id == turn_id)
        {
            guard.active_turns.remove(session_id);
        }

        let Some(session) = guard.sessions.get_mut(session_id) else {
            return Err(HubError::message(format!(
                "browser exec session `{session_id}` not found"
            )));
        };

        let now = now_ms();
        if let Some(turn) = session.turns.iter_mut().rev().find(|t| t.turn_id == turn_id) {
            match &outcome {
                TurnSettlement::Completed {
                    answer,
                    active_tab_id,
                    steps,
                } => {
                    turn.status = BrowserExecTurnStatus::Completed;
                    turn.answer = Some(answer.clone());
                    turn.active_tab_id = active_tab_id.clone().or_else(|| turn.active_tab_id.clone());
                    turn.steps = steps.clone();
                    turn.finished_at_ms = Some(now);
                }
                TurnSettlement::WaitingUser {
                    message,
                    active_tab_id,
                    steps,
                } => {
                    turn.status = BrowserExecTurnStatus::Completed;
                    turn.answer = Some(message.clone());
                    turn.active_tab_id = active_tab_id.clone().or_else(|| turn.active_tab_id.clone());
                    turn.steps = steps.clone();
                    turn.finished_at_ms = Some(now);
                }
                TurnSettlement::Interrupted { steps } => {
                    turn.status = BrowserExecTurnStatus::Interrupted;
                    turn.steps = steps.clone();
                    turn.finished_at_ms.get_or_insert(now);
                }
                TurnSettlement::Stopped { steps } => {
                    turn.status = BrowserExecTurnStatus::Stopped;
                    turn.steps = steps.clone();
                    turn.finished_at_ms.get_or_insert(now);
                }
                TurnSettlement::Failed { error, steps } => {
                    turn.status = BrowserExecTurnStatus::Failed;
                    turn.error = Some(error.clone());
                    turn.steps = steps.clone();
                    turn.finished_at_ms = Some(now);
                }
            }
        }

        match outcome {
            TurnSettlement::Completed {
                answer,
                active_tab_id,
                ..
            } => {
                session.last_answer = Some(answer);
                if let Some(tab) = active_tab_id {
                    session.active_tab_id = Some(tab);
                }
                let has_more =
                    session.steer_prompt.is_some() || !session.queued_prompts.is_empty();
                if !matches!(
                    session.status,
                    BrowserExecStatus::Stopped | BrowserExecStatus::Archived
                ) {
                    session.status = if has_more {
                        BrowserExecStatus::Queued
                    } else {
                        BrowserExecStatus::Completed
                    };
                }
            }
            TurnSettlement::WaitingUser {
                message,
                active_tab_id,
                ..
            } => {
                session.last_answer = Some(message);
                if let Some(tab) = active_tab_id {
                    session.active_tab_id = Some(tab);
                }
                if !matches!(
                    session.status,
                    BrowserExecStatus::Stopped | BrowserExecStatus::Archived
                ) {
                    // If a steering prompt arrived concurrently while this turn settled in
                    // WaitingUser, keep running the steer turn instead of parking.
                    session.status = if session.steer_prompt.is_some() {
                        BrowserExecStatus::Queued
                    } else {
                        BrowserExecStatus::WaitingUser
                    };
                }
            }
            TurnSettlement::Interrupted { .. } => {
                if !matches!(
                    session.status,
                    BrowserExecStatus::Stopped | BrowserExecStatus::Archived
                ) {
                    session.status = BrowserExecStatus::Queued;
                }
            }
            TurnSettlement::Stopped { .. } => {
                if session.status != BrowserExecStatus::Archived {
                    session.status = BrowserExecStatus::Stopped;
                }
            }
            TurnSettlement::Failed { error, .. } => {
                session.error = Some(error);
                if !matches!(
                    session.status,
                    BrowserExecStatus::Stopped | BrowserExecStatus::Archived
                ) {
                    session.status = BrowserExecStatus::Failed;
                }
            }
        }

        session.updated_at_ms = now;
        let snapshot = session.clone();
        let pending = if snapshot.save_session && !snapshot.incognito {
            self.prepare_persist(&mut guard)?
        } else {
            None
        };
        Ok((snapshot, pending))
    }

    async fn finish_turn_async(
        &self,
        session_id: &str,
        turn_id: &str,
        outcome: TurnSettlement,
    ) -> Result<BrowserExecSession> {
        let (snapshot, pending) = self.finish_turn_in_memory(session_id, turn_id, outcome)?;
        self.commit_persist_async(pending).await?;
        Ok(snapshot)
    }

    fn prepare_persist(&self, inner: &mut StoreInner) -> Result<Option<PendingPersist>> {
        let Some(path) = self.storage_path.as_deref() else {
            return Ok(None);
        };
        let mut persistable: Vec<BrowserExecSession> = inner
            .sessions
            .values()
            // Strict privacy fence: incognito, private-profile, and unsaved sessions are NEVER
            // written to disk.
            .filter(|s| {
                s.save_session && !s.incognito && !is_private_profile_name(s.profile.as_deref())
            })
            .cloned()
            .collect();
        persistable.sort_by(|a, b| a.created_at_ms.cmp(&b.created_at_ms).then_with(|| a.id.cmp(&b.id)));
        let payload = PersistedExecStore {
            version: BROWSER_EXEC_STORE_VERSION,
            save_sessions_default: inner.save_sessions_default,
            sessions: persistable,
        };
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|e| HubError::message(format!("failed to serialize browser exec store: {e}")))?;
        inner.write_seq = inner.write_seq.saturating_add(1);
        Ok(Some(PendingPersist {
            path: path.to_path_buf(),
            seq: inner.write_seq,
            bytes,
        }))
    }

    fn commit_persist_sync(&self, pending: Option<PendingPersist>) -> Result<()> {
        let Some(pending) = pending else {
            return Ok(());
        };
        write_pending_persist(&self.io_lock, pending)
    }

    async fn commit_persist_async(&self, pending: Option<PendingPersist>) -> Result<()> {
        let Some(pending) = pending else {
            return Ok(());
        };
        let io_lock = Arc::clone(&self.io_lock);
        tokio::task::spawn_blocking(move || write_pending_persist(&io_lock, pending))
            .await
            .map_err(|err| HubError::message(format!("browser exec store persist task failed: {err}")))?
    }
}

fn write_pending_persist(io_lock: &Mutex<u64>, pending: PendingPersist) -> Result<()> {
    let mut last_seq = io_lock.lock().unwrap_or_else(|poison| poison.into_inner());
    if pending.seq <= *last_seq {
        return Ok(());
    }
    write_private_atomically(&pending.path, &pending.bytes)?;
    *last_seq = pending.seq;
    Ok(())
}

/// Context passed into [`BrowserExecTurnRunner::run_turn`].
#[derive(Debug, Clone)]
pub struct BrowserExecTurnContext {
    pub session: BrowserExecSession,
    pub turn_id: String,
    pub instructions: BrowserExecInstructions,
}

/// Result returned by a [`BrowserExecTurnRunner`] for a single turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed {
        answer: String,
        active_tab_id: Option<String>,
        steps: Vec<BrowserExecStep>,
    },
    WaitingUser {
        message: String,
        active_tab_id: Option<String>,
        steps: Vec<BrowserExecStep>,
    },
    Interrupted {
        steps: Vec<BrowserExecStep>,
    },
    Stopped {
        steps: Vec<BrowserExecStep>,
    },
}

enum TurnSettlement {
    Completed {
        answer: String,
        active_tab_id: Option<String>,
        steps: Vec<BrowserExecStep>,
    },
    WaitingUser {
        message: String,
        active_tab_id: Option<String>,
        steps: Vec<BrowserExecStep>,
    },
    Interrupted {
        steps: Vec<BrowserExecStep>,
    },
    Stopped {
        steps: Vec<BrowserExecStep>,
    },
    Failed {
        error: String,
        steps: Vec<BrowserExecStep>,
    },
}

/// Pluggable turn execution strategy used by [`BrowserExecEngine`].
#[async_trait]
pub trait BrowserExecTurnRunner: Send + Sync {
    async fn run_turn(
        &self,
        ctx: BrowserExecTurnContext,
        cancel: TurnCancelReceiver,
    ) -> Result<TurnOutcome>;
}

/// Production [`BrowserExecTurnRunner`] backed by [`BrowserBridgeClient`].
///
/// Navigates to an explicitly requested URL (validated fail-closed through `browser_bridge`) or
/// inspects the active tab snapshot over the authenticated `ferryx-browser` control bridge.
#[derive(Clone)]
pub struct BridgeBrowserExecRunner {
    bridge: BrowserBridgeClient,
}

impl BridgeBrowserExecRunner {
    pub fn new(bridge: BrowserBridgeClient) -> Self {
        Self { bridge }
    }

    pub fn from_env() -> Result<Self> {
        Ok(Self::new(BrowserBridgeClient::from_env()?))
    }

    pub fn with_config(config: BrowserBridgeConfig) -> Self {
        Self::new(BrowserBridgeClient::new(config))
    }
}

fn build_bridge_nav_args(
    session: &BrowserExecSession,
    active_tab_id: Option<&str>,
    url: &str,
) -> Value {
    let mut nav_args = json!({
        "action": "navigate",
        "url": url,
        "incognito": session.incognito,
    });
    if !session.incognito {
        if let Some(profile) = session.profile.as_deref() {
            nav_args["profile"] = Value::String(profile.to_owned());
        }
    }
    if let Some(host) = session.host.as_deref() {
        nav_args["host"] = Value::String(host.to_owned());
    }
    if let Some(tab) = active_tab_id {
        nav_args["browser_id"] = Value::String(tab.to_owned());
    }
    nav_args
}

fn build_bridge_snap_args(session: &BrowserExecSession, active_tab_id: Option<&str>) -> Value {
    let mut snap_args = json!({
        "action": "snapshot",
        "mode": "text",
        "max_chars": 8000,
        "incognito": session.incognito,
    });
    if !session.incognito {
        if let Some(profile) = session.profile.as_deref() {
            snap_args["profile"] = Value::String(profile.to_owned());
        }
    }
    if let Some(host) = session.host.as_deref() {
        snap_args["host"] = Value::String(host.to_owned());
    }
    if let Some(tab) = active_tab_id {
        snap_args["browser_id"] = Value::String(tab.to_owned());
    }
    snap_args
}

/// Evaluates whether `permission` requires pausing in `WaitingUser` before performing a mutating
/// or high-risk action described by `prompt` / `url`.
fn permission_gate_reason(
    permission: ExecPermission,
    prompt: &str,
    url: Option<&str>,
) -> Option<String> {
    if permission == ExecPermission::FullAccess {
        return None;
    }
    let prompt_lower = prompt.to_ascii_lowercase();
    let url_lower = url.unwrap_or("").to_ascii_lowercase();
    let has_word = |haystack: &str, needles: &[&str]| -> bool {
        needles.iter().any(|needle| {
            if needle.contains(' ') {
                haystack.contains(needle)
            } else {
                haystack
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
                    .any(|word| word == *needle)
            }
        })
    };

    const HIGH_RISK: &[&str] = &[
        "2fa",
        "mfa",
        "otp",
        "captcha",
        "checkout",
        "payment",
        "credit card",
        "purchase",
        "buy",
        "billing",
        "password",
        "credential",
        "login",
        "log in",
        "sign in",
        "signin",
        "oauth",
        "delete account",
        "remove account",
        "upload",
        "transfer",
        "wire",
        "permission",
    ];

    if has_word(&prompt_lower, HIGH_RISK)
        || (url.is_some()
            && ["checkout", "billing", "payment", "signin", "login", "oauth"]
                .iter()
                .any(|seg| url_lower.contains(seg)))
    {
        return Some(format!(
            "{} permission policy paused before a high-risk action; confirm and resume to continue.",
            permission.as_str().to_ascii_uppercase()
        ));
    }

    if permission == ExecPermission::Ask {
        const MUTATING: &[&str] = &[
            "click",
            "submit",
            "fill",
            "type",
            "download",
            "delete",
            "remove",
            "post",
            "send",
            "grant",
            "approve",
            "confirm",
            "create",
            "update",
            "edit",
            "save",
            "publish",
            "cancel",
        ];
        if has_word(&prompt_lower, MUTATING) {
            return Some(
                "ASK permission policy requires explicit user approval before state-changing browser actions; review and resume to proceed."
                    .to_owned(),
            );
        }
    }

    None
}

#[async_trait]
impl BrowserExecTurnRunner for BridgeBrowserExecRunner {
    async fn run_turn(
        &self,
        ctx: BrowserExecTurnContext,
        cancel: TurnCancelReceiver,
    ) -> Result<TurnOutcome> {
        if cancel.is_cancelled() {
            return Ok(match cancel.reason() {
                TurnCancelReason::Steer(_) => TurnOutcome::Interrupted { steps: Vec::new() },
                _ => TurnOutcome::Stopped { steps: Vec::new() },
            });
        }

        let mut steps = Vec::new();
        let mut active_tab_id = ctx.session.active_tab_id.clone();
        let target_url = extract_first_http_url(&ctx.instructions.user_prompt);

        if let Some(reason) = permission_gate_reason(
            ctx.session.permission,
            &ctx.instructions.user_prompt,
            target_url.as_deref(),
        ) {
            return Ok(TurnOutcome::WaitingUser {
                message: reason,
                active_tab_id,
                steps,
            });
        }

        if let Some(url) = target_url {
            let nav_args = build_bridge_nav_args(&ctx.session, active_tab_id.as_deref(), &url);
            let nav_resp = self.bridge.execute(&nav_args).await?;
            if let Some(bid) = nav_resp.get("browser_id").and_then(Value::as_str) {
                active_tab_id = Some(bid.to_owned());
            }
            steps.push(BrowserExecStep {
                step_index: 1,
                action: "navigate".to_owned(),
                summary: format!(
                    "Navigated to {}",
                    nav_resp
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or(&url)
                ),
                timestamp_ms: now_ms(),
            });
        }

        if cancel.is_cancelled() {
            return Ok(match cancel.reason() {
                TurnCancelReason::Steer(_) => TurnOutcome::Interrupted { steps },
                _ => TurnOutcome::Stopped { steps },
            });
        }

        // Preserve strict incognito privacy fence: never list or inspect persisted profile tabs
        // when an incognito session has no open isolated tab yet.
        if ctx.session.incognito && active_tab_id.is_none() {
            return Ok(TurnOutcome::WaitingUser {
                message: "Incognito browser exec requires an explicit http(s) URL to open an isolated tab.".to_owned(),
                active_tab_id: None,
                steps,
            });
        }

        let snap_args = build_bridge_snap_args(&ctx.session, active_tab_id.as_deref());
        let snap_resp = self.bridge.execute(&snap_args).await?;
        let step_idx = (steps.len() as u32) + 1;
        steps.push(BrowserExecStep {
            step_index: step_idx,
            action: "snapshot".to_owned(),
            summary: summarize_snapshot_response(&snap_resp),
            timestamp_ms: now_ms(),
        });

        let answer = format_bridge_turn_answer(&ctx.instructions, &snap_resp);
        Ok(TurnOutcome::Completed {
            answer,
            active_tab_id,
            steps,
        })
    }
}

/// High-level autonomous browser execution engine combining durable session management and
/// interruptible turn orchestration.
pub struct BrowserExecEngine {
    store: Arc<BrowserExecSessionStore>,
    runner: Arc<dyn BrowserExecTurnRunner>,
}

impl BrowserExecEngine {
    pub fn new(
        store: Arc<BrowserExecSessionStore>,
        runner: Arc<dyn BrowserExecTurnRunner>,
    ) -> Self {
        Self { store, runner }
    }

    pub fn with_default_bridge(store: Arc<BrowserExecSessionStore>) -> Result<Self> {
        let runner = Arc::new(BridgeBrowserExecRunner::from_env()?);
        Ok(Self::new(store, runner))
    }

    pub fn store(&self) -> &Arc<BrowserExecSessionStore> {
        &self.store
    }

    pub fn create_session(&self, request: BrowserExecRequest) -> Result<BrowserExecSession> {
        self.store.create_session(request)
    }

    pub async fn create_session_async(
        &self,
        request: BrowserExecRequest,
    ) -> Result<BrowserExecSession> {
        self.store.create_session_async(request).await
    }

    pub fn list_sessions(
        &self,
        limit: usize,
        offset: usize,
        include_archived: bool,
        include_unsaved: bool,
    ) -> Result<BrowserExecSessionList> {
        self.store
            .list_sessions(limit, offset, include_archived, include_unsaved)
    }

    pub fn list_sessions_filtered(
        &self,
        limit: usize,
        offset: usize,
        include_archived: bool,
        include_unsaved: bool,
        host: Option<&str>,
    ) -> Result<BrowserExecSessionList> {
        self.store
            .list_sessions_filtered(limit, offset, include_archived, include_unsaved, host)
    }

    pub fn inspect_session(&self, id: &str) -> Result<BrowserExecSession> {
        self.store.inspect_session(id)
    }

    pub fn resume_session(
        &self,
        id: &str,
        prompt: Option<String>,
    ) -> Result<BrowserExecSession> {
        self.store.resume_session(id, prompt)
    }

    pub async fn resume_session_async(
        &self,
        id: &str,
        prompt: Option<String>,
    ) -> Result<BrowserExecSession> {
        self.store.resume_session_async(id, prompt).await
    }

    pub fn steer_session(&self, id: &str, prompt: String) -> Result<BrowserExecSession> {
        self.store.steer_session(id, prompt)
    }

    pub async fn steer_session_async(
        &self,
        id: &str,
        prompt: String,
    ) -> Result<BrowserExecSession> {
        self.store.steer_session_async(id, prompt).await
    }

    pub fn queue_session(&self, id: &str, prompt: String) -> Result<BrowserExecSession> {
        self.store.queue_session(id, prompt)
    }

    pub async fn queue_session_async(
        &self,
        id: &str,
        prompt: String,
    ) -> Result<BrowserExecSession> {
        self.store.queue_session_async(id, prompt).await
    }

    pub fn stop_session(&self, id: &str) -> Result<BrowserExecSession> {
        self.store.stop_session(id)
    }

    pub async fn stop_session_async(&self, id: &str) -> Result<BrowserExecSession> {
        self.store.stop_session_async(id).await
    }

    pub fn archive_session(&self, id: &str) -> Result<BrowserExecSession> {
        self.store.archive_session(id)
    }

    pub async fn archive_session_async(&self, id: &str) -> Result<BrowserExecSession> {
        self.store.archive_session_async(id).await
    }

    pub fn delete_session(&self, id: &str) -> Result<bool> {
        self.store.delete_session(id)
    }

    pub async fn delete_session_async(&self, id: &str) -> Result<bool> {
        self.store.delete_session_async(id).await
    }

    pub fn set_save_sessions_default(&self, enabled: bool) -> Result<bool> {
        self.store.set_save_sessions_default(enabled)
    }

    pub async fn set_save_sessions_default_async(&self, enabled: bool) -> Result<bool> {
        self.store.set_save_sessions_default_async(enabled).await
    }

    /// Creates a session and drives all queued / steered turns until completion, user handoff,
    /// stop, or failure.
    pub async fn execute(&self, request: BrowserExecRequest) -> Result<BrowserExecSession> {
        let created = self.store.create_session_async(request).await?;
        self.run_session(&created.id).await
    }

    /// Drives pending prompts (steering prompt first, then FIFO queue) for `session_id`.
    pub async fn run_session(&self, session_id: &str) -> Result<BrowserExecSession> {
        let run_guard = self.store.try_claim_runner(session_id)?;
        self.run_session_with_guard(run_guard).await
    }

    async fn run_session_with_guard(
        &self,
        run_guard: SessionRunGuard,
    ) -> Result<BrowserExecSession> {
        let session_id = run_guard.session_id.as_str();
        loop {
            let Some((session_snapshot, turn, mut cancel_watch, mut turn_guard)) =
                self.store.begin_next_turn_guarded_async(session_id).await?
            else {
                return self.store.inspect_session(session_id);
            };

            let instructions = build_browser_exec_instructions(&session_snapshot, &turn.prompt);
            let ctx = BrowserExecTurnContext {
                session: session_snapshot.clone(),
                turn_id: turn.turn_id.clone(),
                instructions,
            };
            let timeout = Duration::from_secs(session_snapshot.timeout_secs);
            let runner_cancel = cancel_watch.clone();

            let settlement = tokio::select! {
                biased;
                reason = cancel_watch.cancelled() => match reason {
                    TurnCancelReason::Steer(_) => TurnSettlement::Interrupted { steps: Vec::new() },
                    TurnCancelReason::Stop => TurnSettlement::Stopped { steps: Vec::new() },
                    TurnCancelReason::Timeout => TurnSettlement::Failed {
                        error: format!(
                            "browser exec timed out after {}s",
                            session_snapshot.timeout_secs
                        ),
                        steps: Vec::new(),
                    },
                    TurnCancelReason::None => TurnSettlement::Stopped { steps: Vec::new() },
                },
                timed = tokio::time::timeout(timeout, self.runner.run_turn(ctx, runner_cancel)) => {
                    match timed {
                        Ok(Ok(TurnOutcome::Completed {
                            answer,
                            active_tab_id,
                            steps,
                        })) => TurnSettlement::Completed {
                            answer,
                            active_tab_id,
                            steps,
                        },
                        Ok(Ok(TurnOutcome::WaitingUser {
                            message,
                            active_tab_id,
                            steps,
                        })) => TurnSettlement::WaitingUser {
                            message,
                            active_tab_id,
                            steps,
                        },
                        Ok(Ok(TurnOutcome::Interrupted { steps })) => {
                            TurnSettlement::Interrupted { steps }
                        }
                        Ok(Ok(TurnOutcome::Stopped { steps })) => TurnSettlement::Stopped { steps },
                        Ok(Err(error)) => TurnSettlement::Failed {
                            error: error.to_string(),
                            steps: Vec::new(),
                        },
                        Err(_) => TurnSettlement::Failed {
                            error: format!(
                                "browser exec timed out after {}s",
                                session_snapshot.timeout_secs
                            ),
                            steps: Vec::new(),
                        },
                    }
                }
            };

            let should_continue = matches!(
                settlement,
                TurnSettlement::Completed { .. }
                    | TurnSettlement::Interrupted { .. }
                    | TurnSettlement::WaitingUser { .. }
            );
            turn_guard.disarm();
            let updated = self
                .store
                .finish_turn_async(session_id, &turn.turn_id, settlement)
                .await?;
            if !should_continue {
                return Ok(updated);
            }
            if matches!(
                updated.status,
                BrowserExecStatus::Completed
                    | BrowserExecStatus::WaitingUser
                    | BrowserExecStatus::Failed
                    | BrowserExecStatus::Stopped
                    | BrowserExecStatus::Archived
            ) {
                return Ok(updated);
            }
        }
    }

    /// Resumes `session_id` with an optional follow-up prompt and executes queued turns.
    ///
    /// Atomically claims the session runner under the store lock so concurrent `resume_and_run`
    /// calls queue onto the active runner instead of racing into `SESSION_BUSY`.
    pub async fn resume_and_run(
        &self,
        session_id: &str,
        prompt: Option<String>,
    ) -> Result<BrowserExecSession> {
        let (resumed, run_guard) = self
            .store
            .resume_session_and_claim_async(session_id, prompt)
            .await?;
        let Some(run_guard) = run_guard else {
            return Ok(resumed);
        };
        self.run_session_with_guard(run_guard).await
    }
}

/// Resolves the canonical store file path: `<data>/browser/exec-sessions.json`.
pub fn default_exec_sessions_path() -> Option<PathBuf> {
    default_data_dir().map(|dir| dir.join("browser").join("exec-sessions.json"))
}

fn default_data_dir() -> Option<PathBuf> {
    if let Some(dir) = crate::hub_env::var_os("FERRYX_DATA_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    #[cfg(windows)]
    {
        crate::hub_env::var_os("LOCALAPPDATA")
            .filter(|d| !d.is_empty())
            .map(|base| PathBuf::from(base).join("Ferryx"))
            .or_else(|| {
                crate::hub_env::var_os("USERPROFILE")
                    .filter(|d| !d.is_empty())
                    .map(|base| PathBuf::from(base).join(".ferryx"))
            })
    }
    #[cfg(not(windows))]
    {
        crate::hub_env::home_dir().map(|base| base.join(".ferryx"))
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn validate_prompt(prompt: &str) -> Result<()> {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return Err(HubError::config("browser exec prompt must not be empty"));
    }
    if trimmed.len() > MAX_EXEC_PROMPT_BYTES {
        return Err(HubError::config(format!(
            "browser exec prompt exceeds maximum size ({MAX_EXEC_PROMPT_BYTES} bytes)"
        )));
    }
    Ok(())
}

fn validate_identifier(field: &str, value: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(HubError::config(format!("{field} must not be empty")));
    }
    if trimmed.len() > 128 {
        return Err(HubError::config(format!(
            "{field} must be at most 128 bytes"
        )));
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(HubError::config(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(())
}

fn derive_session_title(prompt: &str) -> String {
    let single_line: String = prompt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    truncate_utf8(&single_line, 80)
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

fn extract_first_http_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| {
            matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | '.')
        });
        if cleaned.starts_with("https://") || cleaned.starts_with("http://") {
            if let Ok(parsed) = url::Url::parse(cleaned) {
                return Some(parsed.into());
            }
        }
    }
    None
}

fn summarize_snapshot_response(resp: &Value) -> String {
    if let Some(count) = resp.get("active_pages_count").and_then(Value::as_u64) {
        return format!("Listed {count} active browser page(s)");
    }
    if let Some(title) = resp
        .get("title")
        .or_else(|| resp.get("snapshot").and_then(|s| s.get("title")))
        .and_then(Value::as_str)
    {
        return format!("Captured snapshot for `{}`", truncate_utf8(title, 80));
    }
    "Captured browser snapshot".to_owned()
}

fn format_bridge_turn_answer(instructions: &BrowserExecInstructions, resp: &Value) -> String {
    if let Some(text) = resp
        .get("text")
        .or_else(|| resp.get("snapshot").and_then(|s| s.get("text")))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return truncate_utf8(text.trim(), 4000);
    }
    if let Some(count) = resp.get("active_pages_count").and_then(Value::as_u64) {
        return format!(
            "Observed {count} open browser tab(s) for prompt: {}",
            truncate_utf8(&instructions.user_prompt, 120)
        );
    }
    serde_json::to_string_pretty(resp).unwrap_or_else(|_| "ok".to_owned())
}

fn read_store_file(path: &Path) -> Result<PersistedExecStore> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PersistedExecStore::default());
        }
        Err(error) => {
            return Err(HubError::message(format!(
                "failed to read browser exec store {}: {error}",
                path.display()
            )));
        }
    };
    let parsed: PersistedExecStore = serde_json::from_slice(&bytes).map_err(|error| {
        HubError::message(format!(
            "failed to parse browser exec store {}: {error}",
            path.display()
        ))
    })?;
    if parsed.version > BROWSER_EXEC_STORE_VERSION {
        return Err(HubError::message(format!(
            "browser exec store {} uses unsupported newer version {} (max {})",
            path.display(),
            parsed.version,
            BROWSER_EXEC_STORE_VERSION
        )));
    }
    Ok(parsed)
}

fn write_private_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| HubError::message("browser exec store path has no parent directory"))?;
    create_private_dir(parent)?;

    let tmp_name = format!(
        ".exec-sessions.json.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = parent.join(tmp_name);
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path).map_err(|e| {
            HubError::message(format!(
                "failed to open temporary store file {}: {e}",
                tmp_path.display()
            ))
        })?;
        file.write_all(bytes).map_err(|e| {
            HubError::message(format!(
                "failed to write temporary store file {}: {e}",
                tmp_path.display()
            ))
        })?;
        file.sync_all().map_err(|e| {
            HubError::message(format!(
                "failed to fsync temporary store file {}: {e}",
                tmp_path.display()
            ))
        })?;
    }
    restrict_file_mode(&tmp_path, 0o600)?;
    std::fs::rename(&tmp_path, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        HubError::message(format!(
            "failed to atomically replace browser exec store {}: {e}",
            path.display()
        ))
    })?;
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn create_private_dir(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(dir).map_err(|e| {
            HubError::message(format!("failed to create directory {}: {e}", dir.display()))
        })?;
    }
    restrict_file_mode(dir, 0o700)
}

#[cfg(unix)]
fn restrict_file_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|e| {
        HubError::message(format!(
            "failed to set permissions {:o} on {}: {e}",
            mode,
            path.display()
        ))
    })
}

#[cfg(not(unix))]
fn restrict_file_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;

    struct MockRunner {
        started: Arc<Notify>,
        release: Arc<Notify>,
        slow_first_turn: bool,
        executed_prompts: Arc<Mutex<Vec<(String, bool)>>>,
    }

    impl MockRunner {
        fn immediate() -> Self {
            Self {
                started: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
                slow_first_turn: false,
                executed_prompts: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn blocking_first() -> Self {
            Self {
                started: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
                slow_first_turn: true,
                executed_prompts: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait]
    impl BrowserExecTurnRunner for MockRunner {
        async fn run_turn(
            &self,
            ctx: BrowserExecTurnContext,
            mut cancel: TurnCancelReceiver,
        ) -> Result<TurnOutcome> {
            let prompt = ctx.instructions.user_prompt.clone();
            let steered = ctx
                .session
                .turns
                .iter()
                .find(|t| t.turn_id == ctx.turn_id)
                .map(|t| t.steered)
                .unwrap_or(false);
            let idx = {
                let mut log = self.executed_prompts.lock().unwrap();
                log.push((prompt.clone(), steered));
                log.len()
            };
            self.started.notify_one();

            if self.slow_first_turn && idx == 1 {
                tokio::select! {
                    reason = cancel.cancelled() => {
                        return Ok(match reason {
                            TurnCancelReason::Steer(_) => TurnOutcome::Interrupted { steps: Vec::new() },
                            _ => TurnOutcome::Stopped { steps: Vec::new() },
                        });
                    }
                    _ = self.release.notified() => {}
                }
            }

            if prompt.contains("NEEDS_USER") {
                return Ok(TurnOutcome::WaitingUser {
                    message: "Please complete 2FA in the browser.".to_owned(),
                    active_tab_id: Some("tab-42".to_owned()),
                    steps: Vec::new(),
                });
            }

            Ok(TurnOutcome::Completed {
                answer: format!("done:{prompt}"),
                active_tab_id: Some(format!("tab-{idx}")),
                steps: vec![BrowserExecStep {
                    step_index: 1,
                    action: "snapshot".to_owned(),
                    summary: format!("processed {prompt}"),
                    timestamp_ms: now_ms(),
                }],
            })
        }
    }

    #[test]
    fn persists_saved_sessions_atomically_with_0600_and_never_persists_incognito() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("browser").join("exec-sessions.json");
        let store = BrowserExecSessionStore::open(&store_path).unwrap();

        let saved = store
            .create_session(BrowserExecRequest {
                prompt: "Check release status on GitHub".into(),
                profile: Some("work".into()),
                incognito: false,
                save_session: true,
                effort: ExecEffort::High,
                speed: ExecSpeed::Fast,
                permission: ExecPermission::Guard,
                ..BrowserExecRequest::default()
            })
            .unwrap();
        assert!(saved.id.starts_with("bses_"));
        assert!(saved.save_session);
        assert!(!saved.incognito);

        // Even if caller sets save_session: true alongside incognito: true, incognito MUST NOT
        // be persisted to disk.
        let private = store
            .create_session(BrowserExecRequest {
                prompt: "SUPER_SECRET_INCOGNITO_PROMPT".into(),
                profile: Some("work".into()),
                incognito: true,
                save_session: true,
                title: Some("SECRET_TITLE".into()),
                ..BrowserExecRequest::default()
            })
            .unwrap();
        assert!(private.incognito);
        assert!(!private.save_session);
        assert!(private.profile.is_none());

        // Visible in RAM when include_unsaved=true, hidden when include_unsaved=false.
        let default_list = store.list_sessions(20, 0, false, false).unwrap();
        assert_eq!(default_list.total, 1);
        assert_eq!(default_list.sessions[0].id, saved.id);

        let all_ram = store.list_sessions(20, 0, false, true).unwrap();
        assert_eq!(all_ram.total, 2);

        // Verify disk contents never contain the incognito session.
        let on_disk = std::fs::read_to_string(&store_path).unwrap();
        assert!(on_disk.contains(&saved.id));
        assert!(!on_disk.contains(&private.id));
        assert!(!on_disk.contains("SUPER_SECRET_INCOGNITO_PROMPT"));
        assert!(!on_disk.contains("SECRET_TITLE"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&store_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Re-opening from disk restores only the saved non-incognito session.
        let reopened = BrowserExecSessionStore::open(&store_path).unwrap();
        assert!(reopened.inspect_session(&saved.id).is_ok());
        assert!(reopened.inspect_session(&private.id).is_err());
    }

    #[tokio::test]
    async fn steer_interrupts_active_turn_and_replaces_with_steered_turn() {
        let store = Arc::new(BrowserExecSessionStore::in_memory());
        let runner = Arc::new(MockRunner::blocking_first());
        let engine = Arc::new(BrowserExecEngine::new(store.clone(), runner.clone()));

        let created = engine
            .create_session(BrowserExecRequest {
                prompt: "initial slow task".into(),
                ..BrowserExecRequest::default()
            })
            .unwrap();

        let engine_task = engine.clone();
        let sid = created.id.clone();
        let handle = tokio::spawn(async move { engine_task.run_session(&sid).await });

        runner.started.notified().await;
        let steered = engine
            .steer_session(&created.id, "pivot to pricing page".into())
            .unwrap();
        assert_eq!(
            steered.steer_prompt.as_deref(),
            Some("pivot to pricing page")
        );

        let final_session = handle.await.unwrap().unwrap();
        assert_eq!(final_session.status, BrowserExecStatus::Completed);
        assert_eq!(
            final_session.last_answer.as_deref(),
            Some("done:pivot to pricing page")
        );
        assert_eq!(final_session.turns.len(), 2);
        assert_eq!(
            final_session.turns[0].status,
            BrowserExecTurnStatus::Interrupted
        );
        assert!(!final_session.turns[0].steered);
        assert_eq!(
            final_session.turns[1].status,
            BrowserExecTurnStatus::Completed
        );
        assert!(final_session.turns[1].steered);
        assert_eq!(final_session.turns[1].prompt, "pivot to pricing page");
    }

    #[tokio::test]
    async fn queued_prompts_drain_in_strict_fifo_order() {
        let store = Arc::new(BrowserExecSessionStore::in_memory());
        let runner = Arc::new(MockRunner::immediate());
        let engine = BrowserExecEngine::new(store, runner.clone());

        let created = engine
            .create_session(BrowserExecRequest {
                prompt: "step-1".into(),
                ..BrowserExecRequest::default()
            })
            .unwrap();
        engine.queue_session(&created.id, "step-2".into()).unwrap();
        engine.queue_session(&created.id, "step-3".into()).unwrap();

        let completed = engine.run_session(&created.id).await.unwrap();
        assert_eq!(completed.status, BrowserExecStatus::Completed);
        assert_eq!(completed.last_answer.as_deref(), Some("done:step-3"));
        assert!(completed.queued_prompts.is_empty());

        let seen: Vec<String> = runner
            .executed_prompts
            .lock()
            .unwrap()
            .iter()
            .map(|(p, _)| p.clone())
            .collect();
        assert_eq!(seen, vec!["step-1", "step-2", "step-3"]);
    }

    #[tokio::test]
    async fn waiting_user_pauses_until_resume_and_stop_cancels_running_turn() {
        let store = Arc::new(BrowserExecSessionStore::in_memory());
        let runner = Arc::new(MockRunner::immediate());
        let engine = BrowserExecEngine::new(store.clone(), runner);

        let paused = engine
            .execute(BrowserExecRequest {
                prompt: "NEEDS_USER login".into(),
                ..BrowserExecRequest::default()
            })
            .await
            .unwrap();
        assert_eq!(paused.status, BrowserExecStatus::WaitingUser);
        assert_eq!(paused.active_tab_id.as_deref(), Some("tab-42"));

        let resumed = engine
            .resume_and_run(&paused.id, Some("continue after 2FA".into()))
            .await
            .unwrap();
        assert_eq!(resumed.status, BrowserExecStatus::Completed);
        assert_eq!(
            resumed.last_answer.as_deref(),
            Some("done:continue after 2FA")
        );

        // Stop cancels an active running turn cleanly.
        let slow_runner = Arc::new(MockRunner::blocking_first());
        let stop_engine = Arc::new(BrowserExecEngine::new(store, slow_runner.clone()));
        let running = stop_engine
            .create_session(BrowserExecRequest {
                prompt: "long running".into(),
                ..BrowserExecRequest::default()
            })
            .unwrap();
        let task_engine = stop_engine.clone();
        let sid = running.id.clone();
        let handle = tokio::spawn(async move { task_engine.run_session(&sid).await });
        slow_runner.started.notified().await;
        stop_engine.stop_session(&running.id).unwrap();
        let stopped = handle.await.unwrap().unwrap();
        assert_eq!(stopped.status, BrowserExecStatus::Stopped);
        assert_eq!(stopped.turns[0].status, BrowserExecTurnStatus::Stopped);
    }

    #[test]
    fn archive_delete_pagination_and_default_save_setting_work() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("exec-sessions.json");
        let store = BrowserExecSessionStore::open(&store_path).unwrap();

        assert!(store.save_sessions_default());
        assert!(!store.set_save_sessions_default(false).unwrap());
        assert!(!BrowserExecSessionStore::open(&store_path)
            .unwrap()
            .save_sessions_default());
        assert!(store.set_save_sessions_default(true).unwrap());

        let mut ids = Vec::new();
        for i in 0..5 {
            let s = store
                .create_session(BrowserExecRequest {
                    prompt: format!("task {i}"),
                    save_session: true,
                    ..BrowserExecRequest::default()
                })
                .unwrap();
            ids.push(s.id);
        }

        // Archive one session.
        let archived = store.archive_session(&ids[0]).unwrap();
        assert_eq!(archived.status, BrowserExecStatus::Archived);
        assert!(store.resume_session(&ids[0], Some("more".into())).is_err());
        assert!(store.steer_session(&ids[0], "pivot".into()).is_err());
        assert!(store.queue_session(&ids[0], "later".into()).is_err());

        // Pagination without archived returns 4 total.
        let page1 = store.list_sessions(2, 0, false, false).unwrap();
        assert_eq!(page1.total, 4);
        assert_eq!(page1.sessions.len(), 2);
        assert!(page1.has_more);

        let page2 = store.list_sessions(2, 2, false, false).unwrap();
        assert_eq!(page2.sessions.len(), 2);
        assert!(!page2.has_more);

        // Include archived returns all 5.
        let with_archived = store.list_sessions(10, 0, true, false).unwrap();
        assert_eq!(with_archived.total, 5);

        // Delete removes permanently from RAM and disk.
        assert!(store.delete_session(&ids[1]).unwrap());
        assert!(!store.delete_session(&ids[1]).unwrap());
        assert!(store.inspect_session(&ids[1]).is_err());
        assert!(BrowserExecSessionStore::open(&store_path)
            .unwrap()
            .inspect_session(&ids[1])
            .is_err());
    }

    #[test]
    fn instruction_builder_and_validation_enforce_policy_and_incognito_fence() {
        // Validation rejects empty prompt, zero timeout, excessive timeout, and control chars.
        assert!(BrowserExecRequest {
            prompt: "   ".into(),
            ..BrowserExecRequest::default()
        }
        .validate()
        .is_err());
        assert!(BrowserExecRequest {
            prompt: "ok".into(),
            timeout_secs: 0,
            ..BrowserExecRequest::default()
        }
        .validate()
        .is_err());
        assert!(BrowserExecRequest {
            prompt: "ok".into(),
            timeout_secs: MAX_EXEC_TIMEOUT_SECS + 1,
            ..BrowserExecRequest::default()
        }
        .validate()
        .is_err());
        assert!(BrowserExecRequest {
            prompt: "ok".into(),
            profile: Some("bad\nprofile".into()),
            ..BrowserExecRequest::default()
        }
        .validate()
        .is_err());

        let store = BrowserExecSessionStore::in_memory();
        let normal = store
            .create_session(BrowserExecRequest {
                prompt: "Audit dashboard".into(),
                profile: Some("ops".into()),
                host: Some("local".into()),
                model: Some("claude-sonnet".into()),
                effort: ExecEffort::Ultrabrowse,
                speed: ExecSpeed::Ultrafast,
                permission: ExecPermission::Ask,
                agent_label: Some("qa-bot".into()),
                ..BrowserExecRequest::default()
            })
            .unwrap();
        let instr = build_browser_exec_instructions(&normal, "Audit dashboard");
        assert!(instr.system_prompt.contains("Target browser profile: `ops`"));
        assert!(instr.system_prompt.contains("ASK policy"));
        assert!(instr.system_prompt.contains("Ultrabrowse mode"));
        assert!(instr.system_prompt.contains("Ultrafast pacing"));
        assert_eq!(instr.permission_mode, PermissionMode::Supervised);
        assert_eq!(instr.bridge_target.profile.as_deref(), Some("ops"));
        assert!(!instr.bridge_target.incognito);

        let incog = store
            .create_session(BrowserExecRequest {
                prompt: "Private search".into(),
                profile: Some("ops".into()),
                incognito: true,
                permission: ExecPermission::FullAccess,
                ..BrowserExecRequest::default()
            })
            .unwrap();
        let incog_instr = build_browser_exec_instructions(&incog, "Private search");
        assert!(incog_instr
            .system_prompt
            .contains("PRIVACY FENCE (INCOGNITO)"));
        assert!(incog_instr.system_prompt.contains("FULL-ACCESS policy"));
        assert_eq!(incog_instr.permission_mode, PermissionMode::FullAccess);
        assert!(incog_instr.bridge_target.incognito);
        assert!(incog_instr.bridge_target.profile.is_none());
    }

    #[test]
    fn effort_speed_and_permission_parsers_handle_all_variants() {
        for raw in [
            "off",
            "minimal",
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultrabrowse",
        ] {
            let parsed = ExecEffort::parse(raw).unwrap();
            assert_eq!(parsed.as_str(), raw);
        }
        assert!(ExecEffort::parse("turbo").is_err());

        for raw in ["default", "fast", "ultrafast"] {
            let parsed = ExecSpeed::parse(raw).unwrap();
            assert_eq!(parsed.as_str(), raw);
        }
        assert!(ExecSpeed::parse("ludicrous").is_err());

        for raw in ["ask", "guard", "full-access"] {
            let parsed = ExecPermission::parse(raw).unwrap();
            assert_eq!(parsed.as_str(), raw);
        }
        assert!(ExecPermission::parse("root").is_err());
    }

    #[tokio::test]
    async fn overlapping_run_session_returns_busy_without_cancelling_active_turn() {
        let store = Arc::new(BrowserExecSessionStore::in_memory());
        let runner = Arc::new(MockRunner::blocking_first());
        let engine = Arc::new(BrowserExecEngine::new(store, runner.clone()));

        let created = engine
            .create_session_async(BrowserExecRequest {
                prompt: "primary work".into(),
                ..BrowserExecRequest::default()
            })
            .await
            .unwrap();
        engine
            .queue_session_async(&created.id, "follow up".into())
            .await
            .unwrap();

        let eng1 = engine.clone();
        let sid1 = created.id.clone();
        let first = tokio::spawn(async move { eng1.run_session(&sid1).await });
        runner.started.notified().await;

        // Second overlapping run_session must fail busy and NOT disturb the active turn.
        let busy_err = engine.run_session(&created.id).await.unwrap_err();
        assert!(busy_err.to_string().contains("busy"), "{busy_err}");

        runner.release.notify_one();
        let done = first.await.unwrap().unwrap();
        assert_eq!(done.status, BrowserExecStatus::Completed);
        assert_eq!(done.turns.len(), 2);
        assert_eq!(done.turns[0].status, BrowserExecTurnStatus::Completed);
        assert_eq!(done.turns[1].status, BrowserExecTurnStatus::Completed);
    }

    #[tokio::test]
    async fn waiting_user_with_pending_steer_runs_steer_and_promptless_resume_continues() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            BrowserExecSessionStore::open(dir.path().join("exec-sessions.json")).unwrap(),
        );
        let runner = Arc::new(MockRunner::immediate());
        let engine = BrowserExecEngine::new(store.clone(), runner);

        // 1. WaitingUser outcome while a steer_prompt is already present keeps executing the steer turn.
        let s = engine
            .create_session_async(BrowserExecRequest {
                prompt: "NEEDS_USER check".into(),
                ..BrowserExecRequest::default()
            })
            .await
            .unwrap();
        let (_, turn, _) = store.begin_next_turn_async(&s.id).await.unwrap().unwrap();
        engine
            .steer_session_async(&s.id, "pivot after steer".into())
            .await
            .unwrap();
        let settled = store
            .finish_turn_async(
                &s.id,
                &turn.turn_id,
                TurnSettlement::WaitingUser {
                    message: "paused".into(),
                    active_tab_id: Some("tab-1".into()),
                    steps: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(settled.status, BrowserExecStatus::Queued);
        assert_eq!(settled.steer_prompt.as_deref(), Some("pivot after steer"));
        let ran = engine.run_session(&s.id).await.unwrap();
        assert_eq!(ran.status, BrowserExecStatus::Completed);
        assert_eq!(ran.last_answer.as_deref(), Some("done:pivot after steer"));

        // 2. Promptless resume on WaitingUser enqueues a continuation prompt instead of stranding in Queued.
        let paused = engine
            .execute(BrowserExecRequest {
                prompt: "NEEDS_USER approval".into(),
                ..BrowserExecRequest::default()
            })
            .await
            .unwrap();
        assert_eq!(paused.status, BrowserExecStatus::WaitingUser);
        let resumed = engine.resume_and_run(&paused.id, None).await.unwrap();
        assert_eq!(resumed.status, BrowserExecStatus::Completed);
        assert!(resumed
            .last_answer
            .as_deref()
            .unwrap_or("")
            .contains("Continue"));
    }

    #[test]
    fn bridge_args_forward_profile_incognito_host_and_enforce_ask_guard_permissions() {
        let store = BrowserExecSessionStore::in_memory();
        let work_session = store
            .create_session(BrowserExecRequest {
                prompt: "Open https://example.com".into(),
                profile: Some("work".into()),
                host: Some("local".into()),
                permission: ExecPermission::Guard,
                ..BrowserExecRequest::default()
            })
            .unwrap();
        let nav = build_bridge_nav_args(&work_session, None, "https://example.com/");
        assert_eq!(nav["profile"], "work");
        assert_eq!(nav["incognito"], false);
        assert_eq!(nav["host"], "local");

        let incog_session = store
            .create_session(BrowserExecRequest {
                prompt: "Open https://example.com".into(),
                profile: Some("work".into()),
                incognito: true,
                host: Some("local".into()),
                permission: ExecPermission::FullAccess,
                ..BrowserExecRequest::default()
            })
            .unwrap();
        let incog_nav = build_bridge_nav_args(&incog_session, None, "https://example.com/");
        assert_eq!(incog_nav["incognito"], true);
        assert!(incog_nav.get("profile").is_none());
        assert_eq!(incog_nav["host"], "local");

        // Ask blocks mutating actions; allows read-only checks.
        assert!(permission_gate_reason(
            ExecPermission::Ask,
            "Click submit on the order form",
            Some("https://example.com/")
        )
        .is_some());
        assert!(permission_gate_reason(
            ExecPermission::Ask,
            "Inspect https://example.com/status",
            Some("https://example.com/status")
        )
        .is_none());

        // Guard allows routine interaction but blocks high-risk checkout/login/2FA/upload.
        assert!(permission_gate_reason(
            ExecPermission::Guard,
            "Click next page on docs",
            Some("https://docs.example.com/")
        )
        .is_none());
        assert!(permission_gate_reason(
            ExecPermission::Guard,
            "Complete checkout payment",
            Some("https://shop.example.com/checkout")
        )
        .is_some());

        // FullAccess does not pause on permission gate.
        assert!(permission_gate_reason(
            ExecPermission::FullAccess,
            "Complete checkout payment",
            Some("https://shop.example.com/checkout")
        )
        .is_none());
    }

    #[tokio::test]
    async fn cancelled_run_session_future_drops_active_turn_and_stays_resumable() {
        let store = Arc::new(BrowserExecSessionStore::in_memory());
        let blocking_runner = Arc::new(MockRunner::blocking_first());
        let engine = Arc::new(BrowserExecEngine::new(store.clone(), blocking_runner.clone()));

        let created = engine
            .create_session_async(BrowserExecRequest {
                prompt: "in-flight task".into(),
                ..BrowserExecRequest::default()
            })
            .await
            .unwrap();

        let eng_clone = engine.clone();
        let sid = created.id.clone();
        let handle = tokio::spawn(async move { eng_clone.run_session(&sid).await });
        blocking_runner.started.notified().await;
        assert!(store.is_session_running(&created.id));

        // Simulate client disconnect / task cancellation dropping `run_session` mid-turn.
        handle.abort();
        let _ = handle.await;

        assert!(
            !store.is_session_running(&created.id),
            "ActiveTurnGuard and SessionRunGuard must clean up when future is dropped"
        );
        let settled = store.inspect_session(&created.id).unwrap();
        assert_eq!(settled.status, BrowserExecStatus::Stopped);
        assert_eq!(settled.turns.len(), 1);
        assert_eq!(settled.turns[0].status, BrowserExecTurnStatus::Stopped);

        // Session is no longer wedged and resumes cleanly on the next call.
        let fresh_engine = BrowserExecEngine::new(store, Arc::new(MockRunner::immediate()));
        let resumed = fresh_engine
            .resume_and_run(&created.id, Some("follow up after cancel".into()))
            .await
            .unwrap();
        assert_eq!(resumed.status, BrowserExecStatus::Completed);
        assert_eq!(
            resumed.last_answer.as_deref(),
            Some("done:follow up after cancel")
        );
    }

    #[tokio::test]
    async fn concurrent_resume_and_run_avoids_busy_toctou_and_drains_both_prompts() {
        let store = Arc::new(BrowserExecSessionStore::in_memory());
        let seed_engine = BrowserExecEngine::new(store.clone(), Arc::new(MockRunner::immediate()));

        // Seed a session into WaitingUser with an empty queue so only resumed prompts run.
        let paused = seed_engine
            .execute(BrowserExecRequest {
                prompt: "NEEDS_USER initial pause".into(),
                ..BrowserExecRequest::default()
            })
            .await
            .unwrap();
        assert_eq!(paused.status, BrowserExecStatus::WaitingUser);
        assert!(paused.queued_prompts.is_empty());

        let runner = Arc::new(MockRunner::blocking_first());
        let engine = Arc::new(BrowserExecEngine::new(store.clone(), runner.clone()));

        // 1. Pre-turn TOCTOU window: runner claim is held before `begin_next_turn`, and a
        //    concurrent `resume_and_run` queues onto the session instead of returning SESSION_BUSY.
        {
            let pre_claim = store.try_claim_runner(&paused.id).unwrap();
            let queued = engine
                .resume_and_run(&paused.id, Some("queued-under-claim".into()))
                .await
                .expect("resume_and_run must not fail busy while runner claim is held");
            assert_eq!(queued.queued_prompts.back().map(String::as_str), Some("queued-under-claim"));
            drop(pre_claim);
        }
        // Drain that queued prompt cleanly via immediate runner before testing concurrent active run.
        let drained = seed_engine.run_session(&paused.id).await.unwrap();
        assert_eq!(drained.status, BrowserExecStatus::Completed);
        assert_eq!(drained.last_answer.as_deref(), Some("done:queued-under-claim"));

        // 2. Concurrent active-turn `resume_and_run`: first caller claims runner and blocks in
        //    turn 1; second caller queues follow-up without SESSION_BUSY and returns immediately;
        //    first caller drains both prompts in order once unblocked.
        let e1 = engine.clone();
        let id1 = paused.id.clone();
        let t1 = tokio::spawn(async move { e1.resume_and_run(&id1, Some("first".into())).await });
        runner.started.notified().await;

        let r2 = engine
            .resume_and_run(&paused.id, Some("second".into()))
            .await
            .expect("second resume_and_run must queue cleanly instead of returning SESSION_BUSY");
        assert_eq!(r2.queued_prompts.back().map(String::as_str), Some("second"));

        runner.release.notify_one();
        let r1 = t1
            .await
            .unwrap()
            .expect("first resume_and_run must drain both prompts cleanly");
        assert_eq!(r1.status, BrowserExecStatus::Completed);
        assert_eq!(r1.last_answer.as_deref(), Some("done:second"));

        let ran: Vec<String> = runner
            .executed_prompts
            .lock()
            .unwrap()
            .iter()
            .map(|(p, _)| p.clone())
            .collect();
        assert_eq!(ran, vec!["first".to_string(), "second".to_string()]);
    }

    #[test]
    fn non_local_host_fails_closed_in_validation_and_create_session() {
        let store = BrowserExecSessionStore::in_memory();
        for remote in ["air", "studio-mac", "cloud-box-1"] {
            let req = BrowserExecRequest {
                prompt: "Inspect page".into(),
                host: Some(remote.into()),
                ..BrowserExecRequest::default()
            };
            let err = req.validate().unwrap_err();
            assert!(matches!(err, HubError::Config(_)), "{err:?}");
            assert!(
                err.to_string().contains("not supported"),
                "expected clear unsupported message, got: {err}"
            );
            assert!(matches!(
                store.create_session(req),
                Err(HubError::Config(_))
            ));
        }

        // Local host targets remain permitted.
        for local in [None, Some("local"), Some("LOCAL")] {
            let req = BrowserExecRequest {
                prompt: "Inspect local page".into(),
                host: local.map(str::to_owned),
                ..BrowserExecRequest::default()
            };
            assert!(store.create_session(req).is_ok());
        }
    }

    #[test]
    fn private_profile_name_privacy_fence_rejects_save_normalizes_and_never_persists() {
        assert!(is_private_profile_name(Some("private")));
        assert!(is_private_profile_name(Some("Private")));
        assert!(is_private_profile_name(Some("PRIVATE")));
        assert!(is_private_profile_name(Some("private-qa")));
        assert!(is_private_profile_name(Some("private:tab1")));
        assert!(is_private_profile_name(Some("subprofile:private:work")));
        assert!(!is_private_profile_name(None));
        assert!(!is_private_profile_name(Some("default")));
        assert!(!is_private_profile_name(Some("work")));
        assert!(!is_private_profile_name(Some("privateer")));

        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("browser").join("exec-sessions.json");
        let store = BrowserExecSessionStore::open(&store_path).unwrap();

        // Private profile + save_session=true must be rejected in validation.
        for bad_profile in ["private", "Private", "private-1", "private:abc"] {
            let req = BrowserExecRequest {
                prompt: "secret".into(),
                profile: Some(bad_profile.into()),
                save_session: true,
                ..BrowserExecRequest::default()
            };
            assert!(
                matches!(req.validate(), Err(HubError::Config(_))),
                "profile `{bad_profile}` with save_session=true must be rejected"
            );
        }

        // Private profile with save_session=false normalizes to incognito RAM-only session.
        let normalized = store
            .create_session(BrowserExecRequest {
                prompt: "PRIVATE_PROFILE_SECRET".into(),
                profile: Some("Private-QA".into()),
                incognito: false,
                save_session: false,
                ..BrowserExecRequest::default()
            })
            .unwrap();
        assert!(normalized.incognito);
        assert!(normalized.profile.is_none());
        assert!(!normalized.save_session);

        // Save one normal session so the store file is written, then verify no private leakage.
        let normal = store
            .create_session(BrowserExecRequest {
                prompt: "normal task".into(),
                profile: Some("work".into()),
                save_session: true,
                ..BrowserExecRequest::default()
            })
            .unwrap();
        let on_disk = std::fs::read_to_string(&store_path).unwrap();
        assert!(on_disk.contains(&normal.id));
        assert!(!on_disk.contains(&normalized.id));
        assert!(!on_disk.contains("PRIVATE_PROFILE_SECRET"));

        // Defense in depth: hand-edited on-disk session with profile="private" is dropped on open.
        let poisoned = json!({
            "version": BROWSER_EXEC_STORE_VERSION,
            "saveSessionsDefault": true,
            "sessions": [
                {
                    "id": "bses_poisoned_private",
                    "title": "Poisoned",
                    "status": "completed",
                    "profile": "Private",
                    "incognito": false,
                    "saveSession": true,
                    "createdAtMs": 1,
                    "updatedAtMs": 1
                }
            ]
        });
        std::fs::write(&store_path, serde_json::to_vec(&poisoned).unwrap()).unwrap();
        let reopened = BrowserExecSessionStore::open(&store_path).unwrap();
        assert!(reopened.inspect_session("bses_poisoned_private").is_err());
    }
}
