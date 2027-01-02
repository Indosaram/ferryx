//! The `agent-hook <agent> <event>` reporter hook-style agents run on each lifecycle hook.
//!
//! The desktop binary runs it as `ferryx agent-hook` (`cli/agent_hook.rs`).
//!
//! On a pre-exec event the reporter also runs the local guard (`agent_guard_core`) and prints the
//! decision in the one deny shape that was measured, Claude's `PreToolUse` `permissionDecision`.
//! Every other agent gets a warning on stderr and a `guardEvent` in its report instead of a guessed
//! stdout payload. The decision is printed before the report is sent and never depends on it, so an
//! unreachable daemon cannot turn a deny into an allow.
//!
//! The agent pipes its hook payload (JSON) to stdin. The reporter maps the event to the activity
//! state the bundled omo extension reports and sends the same newline-delimited `agentState` line
//! (`resources/agent-extensions/ferryx-agent-state.ts`) to the daemon's ingress: the unix socket in
//! `FERRYX_AGENT_STATE_SOCKET`, or loopback TCP on `FERRYX_AGENT_STATE_PORT` with `FERRYX_AGENT_STATE_TOKEN`.
//!
//! Every failure is silent and exits 0: a hook that errors surfaces in the agent's own UI, and a
//! pane Ferryx did not spawn (no `FERRYX_SESSION_ID`) has nothing to report to.

use super::agent_guard_core::{
    self, CheckoutContext, GuardAction, GuardMode, GuardRule, LoadedGuardRules,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ferryx_foundation::constants::AGENT_INTEGRATION_ENV;
pub use ferryx_foundation::constants::{AGENT_HOOK_SUBCOMMAND, HOOK_AGENTS};

/// Upper bound on the payload read from stdin; a Stop payload carries the last assistant message.
const MAX_PAYLOAD_BYTES: u64 = 16 * 1024 * 1024;
/// Upper bound on the blocked text shown on an inbox row.
pub const MAX_DETAIL_CHARS: usize = 500;
/// The extension gives up on a stalled receiver after one second; so does the reporter.
const SEND_TIMEOUT: Duration = Duration::from_secs(1);
/// Most edited files one report names; the daemon's `AGENT_STATE_REPORT_MAX_FILES`.
pub const MAX_REPORT_FILES: usize = 32;
/// Longest file path one report names, in characters. A longer path is dropped, never cut, so a
/// report never names a file that does not exist.
pub const MAX_REPORT_FILE_CHARS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookState {
    Working,
    Blocked,
    Idle,
}

impl HookState {
    pub fn as_str(self) -> &'static str {
        match self {
            HookState::Working => "working",
            HookState::Blocked => "blocked",
            HookState::Idle => "idle",
        }
    }
}

/// The state one hook event reports, or `None` for an event this bridge does not report.
///
/// This is the event's candidate state. A few events only report for certain payloads, which
/// [`payload_reports`] decides once stdin has been read; `run` consults this table first so a hook
/// outside it costs nothing.
pub fn state_for(agent: &str, event: &str) -> Option<HookState> {
    match (agent, event) {
        // Claude runs `StopFailure` instead of `Stop` when an API error ends the turn.
        ("claude", "SessionStart" | "Stop" | "StopFailure" | "SessionEnd")
        | ("codex", "SessionStart" | "Stop" | "SessionEnd") => Some(HookState::Idle),
        ("claude" | "codex", "UserPromptSubmit" | "PreToolUse" | "PostToolUse") => {
            Some(HookState::Working)
        }
        ("claude" | "codex", "PermissionRequest") => Some(HookState::Blocked),
        ("grok", "SessionStart" | "Stop" | "StopFailure" | "StopCancelled" | "SessionEnd") => {
            Some(HookState::Idle)
        }
        ("grok", "UserPromptSubmit" | "PreToolUse" | "PostToolUse") => Some(HookState::Working),
        ("grok", "Notification") => Some(HookState::Blocked),
        ("cline", "TaskStart" | "TaskResume" | "PreToolUse" | "PostToolUse") => {
            Some(HookState::Working)
        }
        ("cline", "TaskComplete" | "TaskError") => Some(HookState::Idle),
        ("antigravity", "SessionStart" | "Stop") => Some(HookState::Idle),
        ("antigravity", "PreInvocation") => Some(HookState::Working),
        ("crush", "PreToolUse") => Some(HookState::Working),
        ("cursor", "sessionStart" | "stop") => Some(HookState::Idle),
        (
            "cursor",
            "beforeSubmitPrompt"
            | "preToolUse"
            | "beforeShellExecution"
            | "afterShellExecution"
            | "postToolUse",
        ) => Some(HookState::Working),
        _ => None,
    }
}

/// Grok and agy spell the same field two ways, so every lookup accepts both spellings.
fn field<'a>(payload: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    payload
        .get(camel)
        .or_else(|| payload.get(snake))
        .filter(|value| !value.is_null())
}

fn text<'a>(payload: &'a Value, camel: &str, snake: &str) -> Option<&'a str> {
    field(payload, camel, snake)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// Whether an antigravity hook payload belongs to a child (subagent / workflow / swarm worker)
/// conversation rather than the pane's root conversation.
fn antigravity_is_child_payload(payload: &Value) -> bool {
    let conv = text(payload, "conversationId", "conversation_id");
    if let Some(parent) = text(payload, "parentConversationId", "parent_conversation_id") {
        if conv != Some(parent) {
            return true;
        }
    }
    if let (Some(root), Some(conv)) = (
        text(payload, "rootConversationId", "root_conversation_id"),
        conv,
    ) {
        if root != conv {
            return true;
        }
    }
    // Fallback for older agy versions or worker conversations whose hook payload omits
    // `parentConversationId`/`rootConversationId`: check the sibling `conversation_summaries.db`.
    if let (Some(conv), Some(path)) = (
        conv,
        text(payload, "transcriptPath", "transcript_path")
            .or_else(|| text(payload, "artifactDirectoryPath", "artifact_directory_path")),
    ) {
        if let Some(store_root) = crate::agent_discovery::antigravity_store_root_from_path(path) {
            if crate::agent_discovery::antigravity_is_child_conversation_in_store(&store_root, conv)
            {
                return true;
            }
        }
    }
    false
}

/// Whether an event whose candidate state is [`state_for`] actually reports for this payload.
///
/// Three measured events carry their meaning in a field rather than in their name, so the table
/// alone would mislabel them. An unparsable payload reports `Value::Null` here, which fails every
/// test below: a state this bridge cannot confirm is better left to screen inference than guessed.
pub fn payload_reports(agent: &str, event: &str, payload: &Value) -> bool {
    match (agent, event) {
        // One grok hook file serves the root session and its subagents alike, and a subagent's
        // turn says nothing about what the pane is waiting on (remote-grok.md section 5).
        ("grok", _) if field(payload, "subagentType", "subagent_type").is_some() => false,
        // `permission_prompt` is grok's approval screen. `idle_prompt` and `task_complete` are
        // settled states the Stop events already report, about a minute sooner.
        ("grok", "Notification") => {
            text(payload, "notificationType", "notification_type") == Some("permission_prompt")
        }
        // One agy hooks.json serves the pane's root conversation and its subagents/workers alike.
        // Reporting a child conversation under the parent pane's `FERRYX_SESSION_ID` overwrites
        // the pane's `providerSession` with the child id and confuses the pane's state.
        ("antigravity", _) if antigravity_is_child_payload(payload) => false,
        // agy raises Stop at the end of every invocation, including ones another invocation
        // follows. Only `fullyIdle` means the pane is back with the user (local-2.md).
        ("antigravity", "Stop") => payload.get("fullyIdle").and_then(Value::as_bool) == Some(true),
        _ => true,
    }
}

/// The provider session the payload names, in the shape the daemon's resume plan accepts.
///
/// Every agent here resumes by id under the `session_id` key (`terminal/shell.rs`), but they do
/// not agree on where the id sits: claude, codex, crush and grok name it at the top level
/// (`session_id`, and `sessionId` too for grok), and so does cursor, whose `session_id` equals its
/// `conversation_id`, the chat id `cursor-agent --resume` takes. Cline nests it under
/// `sessionContext` because its
/// top-level `taskId` is per-turn, and agy calls it `conversationId`.
pub fn provider_session(agent: &str, payload: &Value) -> Option<Value> {
    let (id, transcript) = match agent {
        "cline" => (
            payload
                .get("sessionContext")
                .and_then(|context| text(context, "rootSessionId", "root_session_id")),
            None,
        ),
        "antigravity" => (
            text(payload, "conversationId", "conversation_id"),
            text(payload, "transcriptPath", "transcript_path"),
        ),
        // cursor's `transcript_path` (`~/.cursor/projects/<slug>/agent-transcripts/<id>/<id>.jsonl`)
        // is left out. The machine-session admission refuses any report that carries a path
        // (`daemon/session_metadata_provider.rs` `admit_agent_report`), so sending it would cost a
        // machine pane its identity. Remote history would also read that file with the generic
        // conversation reader (`remote/server.rs`), and cursor's format there is unmeasured.
        "cursor" => (text(payload, "sessionId", "session_id"), None),
        _ => (
            text(payload, "sessionId", "session_id"),
            text(payload, "transcriptPath", "transcript_path"),
        ),
    };
    let mut session = Map::new();
    session.insert("key".into(), Value::from("session_id"));
    session.insert("id".into(), Value::from(id?));
    if let Some(path) = transcript {
        session.insert("transcriptPath".into(), Value::from(path));
    }
    Some(Value::Object(session))
}

/// Longest model id a report carries, in characters.
const MAX_MODEL_CHARS: usize = 128;

/// The model a session-start payload says the agent runs: claude's and codex's SessionStart
/// carry `model` (measured: `claude-haiku-5-5`, `gpt-5.6-luna`). A supervisor lane with a pinned
/// model reads it back before it sends its brief. Every other event and agent reports none.
pub fn started_model(agent: &str, event: &str, payload: &Value) -> Option<String> {
    if !matches!((agent, event), ("claude" | "codex", "SessionStart")) {
        return None;
    }
    let model = text(payload, "model", "model")?;
    if model.chars().any(char::is_control) {
        return None;
    }
    Some(model.chars().take(MAX_MODEL_CHARS).collect())
}

/// What a blocked pane is waiting on: the tool and the agent's own description of the request.
///
/// Grok announces its approval screen with a `Notification` that names no tool, so the
/// notification's own `message` is the fallback.
pub fn blocked_detail(payload: &Value) -> Option<String> {
    let tool = text(payload, "toolName", "tool_name");
    let input = field(payload, "toolInput", "tool_input");
    let what = ["description", "command"]
        .iter()
        .find_map(|key| input.and_then(|input| text(input, key, key)));
    let detail = match (tool, what) {
        (Some(tool), Some(what)) => format!("{tool}: {what}"),
        (Some(tool), None) => format!("Permission required: {tool}"),
        (None, Some(what)) => what.to_string(),
        (None, None) => text(payload, "message", "message")?.to_string(),
    };
    Some(detail.chars().take(MAX_DETAIL_CHARS).collect())
}

/// Where the report goes. TCP wins when both halves are present, as in the extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    Tcp { port: u16, token: String },
    Socket(String),
}

pub fn endpoint(env: &impl Fn(&str) -> Option<String>) -> Option<Endpoint> {
    let port = env("FERRYX_AGENT_STATE_PORT")
        .and_then(|port| port.trim().parse::<u16>().ok())
        .filter(|port| *port > 0);
    let token = env("FERRYX_AGENT_STATE_TOKEN").filter(|token| !token.is_empty());
    if let (Some(port), Some(token)) = (port, token) {
        return Some(Endpoint::Tcp { port, token });
    }
    env("FERRYX_AGENT_STATE_SOCKET")
        .filter(|path| !path.is_empty())
        .map(Endpoint::Socket)
}

fn pane_session_id(env: &impl Fn(&str) -> Option<String>) -> Option<String> {
    env("FERRYX_SESSION_ID").filter(|id| !id.is_empty())
}

/// Grok also runs the hooks in `~/.claude/settings.json` (facts/remote-grok.md section 5), so
/// the claude entry fires inside grok panes too. Grok sets `GROK_HOOK_EVENT` for every hook it
/// runs. Without this check a grok pane would report as claude, with grok's session id.
fn runs_under_another_agent(agent: &str, env: &impl Fn(&str) -> Option<String>) -> bool {
    agent == "claude" && env("GROK_HOOK_EVENT").is_some()
}

/// The endpoint and the exact line to send for one hook invocation, or `None` when nothing is
/// reported: not a Ferryx pane, no endpoint, or an event outside the agent's table.
pub fn prepare(
    agent: &str,
    event: &str,
    stdin: &[u8],
    env: &impl Fn(&str) -> Option<String>,
) -> Option<(Endpoint, String)> {
    prepare_report(agent, event, stdin, env, None, 0)
}

/// Whether `event` is the hook that follows a finished tool call, whose payload names the files the
/// tool touched and what it did.
fn reports_tool_result(agent: &str, event: &str) -> bool {
    matches!(
        (agent, event),
        ("claude" | "codex" | "grok" | "cline", "PostToolUse")
            | ("cursor", "postToolUse" | "afterShellExecution")
    )
}

/// Whether `event` marks the start of an agent turn (prompt submitted / task started), allowing
/// the daemon to capture an automatic turn-boundary worktree checkpoint.
pub fn is_turn_start_event(agent: &str, event: &str) -> bool {
    matches!(
        (agent, event),
        ("claude" | "codex" | "grok", "UserPromptSubmit")
            | ("cursor", "beforeSubmitPrompt")
            | ("cline", "TaskStart" | "TaskResume")
            | ("antigravity", "PreInvocation")
    )
}

/// [`prepare`], plus the guard's decision for this invocation: a decision adds a sanitized
/// `lastAction`, the `degradedPolicyReason` when the custom policy failed to load, and a
/// `guardEvent` in the daemon's `AgentGuardEvent` wire shape, decided at `now_ms`.
pub fn prepare_report(
    agent: &str,
    event: &str,
    stdin: &[u8],
    env: &impl Fn(&str) -> Option<String>,
    guard: Option<&GuardDecisionOutput>,
    now_ms: u64,
) -> Option<(Endpoint, String)> {
    let session_id = pane_session_id(env)?;
    if runs_under_another_agent(agent, env) {
        return None;
    }
    let endpoint = endpoint(env)?;
    let state = state_for(agent, event)?;
    // An unreadable payload still reports the state; only the provider identity is lost.
    let payload = serde_json::from_slice::<Value>(stdin).unwrap_or(Value::Null);
    if !payload_reports(agent, event, &payload) {
        return None;
    }
    let guard_event = guard.and_then(|guard| guard.event_json(&session_id, now_ms));
    let mut report = Map::new();
    report.insert("type".into(), Value::from("agentState"));
    report.insert("sessionId".into(), Value::from(session_id));
    report.insert("state".into(), Value::from(state.as_str()));
    report.insert("agent".into(), Value::from(agent));
    if let Some(session) = provider_session(agent, &payload) {
        report.insert("providerSession".into(), session);
    }
    if state == HookState::Blocked {
        if let Some(detail) = blocked_detail(&payload) {
            report.insert("detail".into(), Value::from(detail));
        }
    }
    if reports_tool_result(agent, event) {
        let files = edited_files(&payload);
        if !files.is_empty() {
            report.insert("files".into(), Value::from(files));
        }
        if let Some(action) = last_action(&payload) {
            report.insert("lastAction".into(), Value::from(action));
        }
    }
    if let Some(guard) = guard {
        if let Some(action) = guard.last_action() {
            report.insert("lastAction".into(), Value::from(action));
        }
        if let Some(reason) = &guard.degraded_policy_reason {
            report.insert("degradedPolicyReason".into(), Value::from(reason.as_str()));
        }
        if let Some(guard_event) = guard_event {
            report.insert("guardEvent".into(), guard_event);
        }
    }
    if event == "StopFailure" {
        report.insert("turnFailed".into(), Value::from(true));
    }
    if is_turn_start_event(agent, event) {
        report.insert("turnStarted".into(), Value::from(true));
    }
    if let Some(model) = started_model(agent, event, &payload) {
        report.insert("model".into(), Value::from(model));
    }
    if let Endpoint::Tcp { token, .. } = &endpoint {
        report.insert("token".into(), Value::from(token.as_str()));
    }
    let mut line = serde_json::to_string(&Value::Object(report)).ok()?;
    line.push('\n');
    Some((endpoint, line))
}

pub fn send(endpoint: &Endpoint, line: &str) -> std::io::Result<()> {
    match endpoint {
        Endpoint::Tcp { port, .. } => {
            let address = std::net::SocketAddr::from(([127, 0, 0, 1], *port));
            let mut stream = std::net::TcpStream::connect_timeout(&address, SEND_TIMEOUT)?;
            stream.set_write_timeout(Some(SEND_TIMEOUT))?;
            stream.write_all(line.as_bytes())
        }
        #[cfg(unix)]
        Endpoint::Socket(path) => {
            let mut stream = std::os::unix::net::UnixStream::connect(path)?;
            stream.set_write_timeout(Some(SEND_TIMEOUT))?;
            stream.write_all(line.as_bytes())
        }
        #[cfg(not(unix))]
        Endpoint::Socket(_) => Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
    }
}

/// Whether `event` is the session-start hook through which `agent` can hand the model extra
/// context. claude, codex and grok take `hookSpecificOutput.additionalContext` on SessionStart;
/// cursor takes a top-level `additional_context` on sessionStart. agy, cline and crush document
/// no context output, so they get nothing.
pub fn takes_session_context(agent: &str, event: &str) -> bool {
    matches!(
        (agent, event),
        ("claude" | "codex" | "grok", "SessionStart") | ("cursor", "sessionStart")
    )
}

/// The stdout one session-start hook prints to give the agent `context`, in that agent's hook
/// output shape, or `None` when the agent/event takes no context.
pub fn context_output(agent: &str, event: &str, context: &str) -> Option<String> {
    if !takes_session_context(agent, event) || context.trim().is_empty() {
        return None;
    }
    let mut output = Map::new();
    if agent == "cursor" {
        output.insert("additional_context".into(), Value::from(context));
    } else {
        let mut specific = Map::new();
        specific.insert("hookEventName".into(), Value::from("SessionStart"));
        specific.insert("additionalContext".into(), Value::from(context));
        output.insert("hookSpecificOutput".into(), Value::Object(specific));
    }
    serde_json::to_string(&Value::Object(output)).ok()
}

/// The directory a hook payload says the agent works in: `cwd`, else cursor's first workspace
/// root.
pub fn payload_cwd(payload: &Value) -> Option<String> {
    text(payload, "cwd", "cwd")
        .map(str::to_owned)
        .or_else(|| {
            field(payload, "workspaceRoots", "workspace_roots")
                .and_then(Value::as_array)
                .and_then(|roots| roots.iter().find_map(Value::as_str))
                .map(str::to_owned)
        })
        .filter(|dir| !dir.trim().is_empty())
}

/// Runs the reporter for the arguments after `agent-hook`. Always returns 0.
pub fn run(args: impl IntoIterator<Item = OsString>) -> i32 {
    run_with(args, |_, _, _| None, guard_decision)
}

/// [`run`], plus session context and the pre-exec guard. For an event that
/// [`takes_session_context`], `context(agent, event, payload)` may return text that is printed in
/// the agent's hook output shape; the desktop reporter asks its daemon (`cli/agent_hook.rs`). For a pre-exec event ([`deny_protocol`]), `decide` returns the
/// guard's decision, normally [`guard_decision`].
pub fn run_with(
    args: impl IntoIterator<Item = OsString>,
    context: impl FnOnce(&str, &str, &Value) -> Option<String>,
    decide: impl FnOnce(
        &str,
        &str,
        &Value,
        &dyn Fn(&str) -> Option<String>,
    ) -> Option<GuardDecisionOutput>,
) -> i32 {
    let args: Vec<String> = args
        .into_iter()
        .filter_map(|arg| arg.into_string().ok())
        .collect();
    let [agent, event] = args.as_slice() else {
        return 0;
    };
    let env = |key: &str| std::env::var(key).ok();
    if pane_session_id(&env).is_none() || state_for(agent, event).is_none() {
        return 0;
    }
    let nested = runs_under_another_agent(agent, &env);
    let reports = endpoint(&env).is_some();
    let wants_context = takes_session_context(agent, event) && !nested;
    let wants_guard = deny_protocol(agent, event).is_some() && !nested;
    if !reports && !wants_context && !wants_guard {
        return 0;
    }
    let mut stdin = Vec::new();
    let _ = std::io::stdin()
        .lock()
        .take(MAX_PAYLOAD_BYTES)
        .read_to_end(&mut stdin);
    let invocation = HookInvocation {
        agent,
        event,
        stdin: &stdin,
        env: &env,
        now_ms: now_ms(),
    };
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    run_hook(&invocation, context, decide, send, &mut stdout, &mut stderr)
}

/// One hook invocation: the agent and event from argv, the payload read from stdin, the
/// environment, and the wall clock the guard event is stamped with.
pub struct HookInvocation<'a> {
    pub agent: &'a str,
    pub event: &'a str,
    pub stdin: &'a [u8],
    pub env: &'a dyn Fn(&str) -> Option<String>,
    pub now_ms: u64,
}

/// The body of [`run_with`] over injected I/O. Always returns 0, so an infrastructure failure never
/// fails the agent's tool call.
///
/// The guard decides and prints first. Its output depends only on the payload, the policy and the
/// checkout, never on `send_report`: a daemon that is down or slow cannot suppress or delay a
/// `deny`. A claude hook that grok runs ([`runs_under_another_agent`]) decides nothing, so a grok
/// pane gets exactly one decision, from grok's own hook entry.
pub fn run_hook(
    invocation: &HookInvocation<'_>,
    context: impl FnOnce(&str, &str, &Value) -> Option<String>,
    decide: impl FnOnce(
        &str,
        &str,
        &Value,
        &dyn Fn(&str) -> Option<String>,
    ) -> Option<GuardDecisionOutput>,
    send_report: impl FnOnce(&Endpoint, &str) -> std::io::Result<()>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let HookInvocation {
        agent,
        event,
        stdin,
        env,
        now_ms,
    } = *invocation;
    let nested = runs_under_another_agent(agent, &env);
    let payload = serde_json::from_slice::<Value>(stdin).unwrap_or(Value::Null);
    let guard = if deny_protocol(agent, event).is_some() && !nested {
        decide(agent, event, &payload, env)
    } else {
        None
    };
    if let Some(guard) = &guard {
        if let Some(output) = guard.stdout() {
            write_line(stdout, &output);
        }
        if let Some(warning) = guard.warning() {
            write_line(stderr, &warning);
        }
        if let Some(reason) = &guard.degraded_policy_reason {
            write_line(
                stderr,
                &format!(
                    "ferryx guard: policy degraded ({reason}); the built-in baseline rules apply"
                ),
            );
        }
    }
    if let Some((endpoint, line)) =
        prepare_report(agent, event, stdin, &env, guard.as_ref(), now_ms)
    {
        let _ = send_report(&endpoint, &line);
    }
    if takes_session_context(agent, event) && !nested {
        if let Some(output) =
            context(agent, event, &payload).and_then(|text| context_output(agent, event, &text))
        {
            write_line(stdout, &output);
        }
    }
    0
}

fn write_line(out: &mut dyn Write, line: &str) {
    let _ = out
        .write_all(line.as_bytes())
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush());
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn cap_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

// --- pre-exec guard ---------------------------------------------------------------------------

/// How an agent can be told that the pre-exec guard refused a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderDenyProtocol {
    /// Claude's `PreToolUse` `hookSpecificOutput.permissionDecision`, the one measured contract.
    ClaudePreToolUseVerified,
    /// No measured deny output (codex, grok, cursor, cline, crush, agy). The decision goes to
    /// stderr and to the report's `guardEvent`; stdout stays empty rather than carry a guessed
    /// payload. Promote an agent only with a measured fixture under `cli/fixtures/agent_hook/`.
    UnverifiedWarnOnly,
}

/// The deny contract of a pre-exec hook event, or `None` for an event the guard does not run on.
pub fn deny_protocol(agent: &str, event: &str) -> Option<ProviderDenyProtocol> {
    match (agent, event) {
        ("claude", "PreToolUse") => Some(ProviderDenyProtocol::ClaudePreToolUseVerified),
        ("codex" | "grok" | "cline" | "crush", "PreToolUse")
        | ("cursor", "preToolUse" | "beforeShellExecution")
        | ("antigravity", "PreInvocation") => Some(ProviderDenyProtocol::UnverifiedWarnOnly),
        _ => None,
    }
}

/// What the guard decided for one tool call, and how this agent can be told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardDecisionOutput {
    pub action: GuardAction,
    pub rule_id: Option<String>,
    pub say: String,
    pub tool: String,
    /// The guarded command with credentials redacted, at most [`MAX_DETAIL_CHARS`].
    pub summary: String,
    pub degraded_policy_reason: Option<String>,
    pub protocol: ProviderDenyProtocol,
    pub mode: GuardMode,
}

impl GuardDecisionOutput {
    /// Whether the agent is made to follow a `deny` or `ask`.
    fn enforced(&self) -> bool {
        self.mode == GuardMode::Enforce
            && self.protocol == ProviderDenyProtocol::ClaudePreToolUseVerified
    }

    fn verdict(&self) -> Option<&'static str> {
        match self.action {
            GuardAction::Deny => Some("deny"),
            GuardAction::Ask => Some("ask"),
            GuardAction::Allow | GuardAction::Log | GuardAction::Warn => None,
        }
    }

    /// The hook stdout that makes the agent refuse or ask, only in a measured shape.
    pub fn stdout(&self) -> Option<String> {
        let verdict = self.verdict()?;
        if !self.enforced() {
            return None;
        }
        let output = serde_json::json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": verdict,
            "permissionDecisionReason": self.say,
        }});
        serde_json::to_string(&output).ok()
    }

    /// The stderr breadcrumb for a `deny` or `ask` that is not enforced.
    pub fn warning(&self) -> Option<String> {
        let verdict = self.verdict()?;
        if self.enforced() {
            return None;
        }
        let why = if self.mode == GuardMode::Enforce {
            "this agent's deny output is unmeasured"
        } else {
            "the guard is set to warn only"
        };
        Some(format!(
            "ferryx guard: {verdict} ({}): {} [not enforced: {why}]",
            self.rule_id.as_deref().unwrap_or("policy"),
            self.say
        ))
    }

    /// The session chip line for this decision. It names the tool and the rule's own words, never
    /// the command.
    fn last_action(&self) -> Option<String> {
        let verdict = match self.action {
            GuardAction::Deny => "denied",
            GuardAction::Ask => "held for review",
            GuardAction::Warn => "warned on",
            GuardAction::Allow | GuardAction::Log => return None,
        };
        let suffix = if self.enforced() || self.action == GuardAction::Warn {
            ""
        } else {
            " (not enforced)"
        };
        Some(cap_chars(
            &format!("Guard {verdict} {}{suffix}: {}", self.tool, self.say),
            MAX_DETAIL_CHARS,
        ))
    }

    /// The decision in the daemon's `AgentGuardEvent` wire shape, plus `toolName`, `say` and
    /// `enforced` for the decision card. Only `warn`, `ask` and `deny` are events.
    fn event_json(&self, session_id: &str, now_ms: u64) -> Option<Value> {
        let action = match self.action {
            GuardAction::Warn => "warn",
            _ => self.verdict()?,
        };
        let mut event = Map::new();
        event.insert(
            "eventId".into(),
            Value::from(self.event_id(session_id, now_ms)),
        );
        event.insert("sessionId".into(), Value::from(session_id));
        event.insert("action".into(), Value::from(action));
        if let Some(rule_id) = &self.rule_id {
            event.insert("ruleId".into(), Value::from(rule_id.as_str()));
        }
        event.insert("summary".into(), Value::from(self.summary.as_str()));
        event.insert("decidedAtMs".into(), Value::from(now_ms));
        if let Some(reason) = &self.degraded_policy_reason {
            event.insert("degradedPolicyReason".into(), Value::from(reason.as_str()));
        }
        event.insert("toolName".into(), Value::from(self.tool.as_str()));
        event.insert("say".into(), Value::from(self.say.as_str()));
        event.insert(
            "enforced".into(),
            Value::Bool(self.enforced() && self.verdict().is_some()),
        );
        Some(Value::Object(event))
    }

    fn event_id(&self, session_id: &str, now_ms: u64) -> String {
        let now = now_ms.to_string();
        let mut hasher = Sha256::new();
        for part in [
            session_id,
            &now,
            self.rule_id.as_deref().unwrap_or(""),
            &self.summary,
        ] {
            hasher.update(part.as_bytes());
            hasher.update([0u8]);
        }
        let mut id = String::with_capacity(32);
        for byte in &hasher.finalize()[..16] {
            let _ = write!(id, "{byte:02x}");
        }
        id
    }
}

/// The tool and shell command a pre-exec payload asks to run, or `None` when there is nothing for
/// the guard to judge: an edit tool, agy's invocation event, or cursor's `preToolUse` for a shell
/// command, which its `beforeShellExecution` then decides so the command is judged once.
fn guard_target(agent: &str, event: &str, payload: &Value) -> Option<(String, String)> {
    let (tool, input) = tool_parts(payload);
    if tool.is_some_and(is_edit_tool) {
        return None;
    }
    if agent == "cursor"
        && event == "preToolUse"
        && tool.is_some_and(|tool| tool.eq_ignore_ascii_case("shell"))
    {
        return None;
    }
    let command = shell_command(payload, input).filter(|command| !command.trim().is_empty())?;
    Some((tool.unwrap_or("shell").to_owned(), command))
}

/// Whether evaluating `command` may need the dirty-primary-checkout fact: a destructive git
/// subcommand (`baseline.dirty_primary`), or a custom `primary_checkout_only` rule whose pattern
/// matches some segment of it. Anything else never spawns git.
fn dirty_probe_candidate(command: &str, rules: &[GuardRule]) -> bool {
    let words: Vec<String> = command
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let git = words.iter().any(|word| word == "git" || word == "git.exe");
    if git
        && words.iter().any(|word| {
            matches!(
                word.as_str(),
                "reset" | "clean" | "stash" | "checkout" | "restore"
            )
        })
    {
        return true;
    }
    let custom: Vec<&GuardRule> = rules
        .iter()
        .filter(|rule| rule.primary_checkout_only && !rule.id.starts_with("baseline."))
        .collect();
    if custom.is_empty() {
        return false;
    }
    let unquoted: String = command
        .chars()
        .map(|c| {
            if matches!(c, '\'' | '"' | '`' | '(' | ')') {
                ' '
            } else {
                c
            }
        })
        .collect();
    [unquoted, agent_guard_core::blank_shell_quotes(command)]
        .iter()
        .any(|text| {
            text.split([';', '&', '|', '\n']).any(|segment| {
                std::iter::once(0)
                    .chain(
                        segment
                            .match_indices(char::is_whitespace)
                            .map(|(at, space)| at + space.len()),
                    )
                    .any(|start| {
                        let suffix = &segment[start..];
                        [suffix, suffix.trim()].iter().any(|candidate| {
                            !candidate.is_empty()
                                && custom.iter().any(|rule| {
                                    agent_guard_core::glob_matches(&rule.match_pattern, candidate)
                                })
                        })
                    })
            })
        })
}

/// Whether the agent integration is on for this pane. Read on every call, as the snapshot is, so a
/// change applies to panes that are already open.
fn integration_enabled(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env(AGENT_INTEGRATION_ENV).as_deref() != Some("off")
        && ferryx_foundation::remote_paths::resolve_canonical_remote_dir(|key| {
            env(key).map(OsString::from)
        })
        .is_none_or(|dir| {
            crate::agent_extension::read_integration_enabled(
                &dir.join(crate::agent_extension::AGENT_INTEGRATION_FILE_NAME),
            )
        })
}

/// The snapshot named by `FERRYX_GUARD_SNAPSHOT`, else the one in this host's data directory when
/// it exists.
fn guard_snapshot(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    env("FERRYX_GUARD_SNAPSHOT")
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            ferryx_foundation::worktree_naming::data_dir_with_env(|key| {
                env(key).map(OsString::from)
            })
            .map(|dir| crate::agent_extension::agent_guard_snapshot_path(&dir))
            .filter(|path| path.exists())
        })
}

/// Evaluates one pre-exec payload against the built-in baseline, merged with the owner's
/// [`guard_snapshot`]. Nothing is judged while the agent integration or the guard is off. `probe`
/// answers whether a directory is a dirty primary checkout; it runs only for a
/// [`dirty_probe_candidate`] command, at most once per directory. Returns `None` for a plain allow
/// under a healthy policy.
///
/// Path facts are read synchronously: the reporter is its own short-lived process, never an async
/// runtime thread.
pub fn load_and_evaluate(
    agent: &str,
    event: &str,
    payload: &Value,
    env: &dyn Fn(&str) -> Option<String>,
    now_ms: u64,
    probe: &dyn Fn(&Path) -> Option<bool>,
) -> Option<GuardDecisionOutput> {
    let protocol = deny_protocol(agent, event)?;
    let (tool, command) = guard_target(agent, event, payload)?;
    if !integration_enabled(env) {
        return None;
    }
    let loaded = guard_snapshot(env).map_or_else(LoadedGuardRules::baseline, |path| {
        agent_guard_core::load_effective_rules(&path, None, now_ms)
    });
    if loaded.settings.mode == GuardMode::Off {
        return None;
    }
    let cwd = payload_cwd(payload)
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())?;
    let context = CheckoutContext {
        cwd: &cwd,
        primary_checkout: None,
        resolve_path: &agent_guard_core::resolve_existing_ancestor,
    };
    let candidate = dirty_probe_candidate(&command, &loaded.rules);
    let probed: RefCell<Vec<(PathBuf, Option<bool>)>> = RefCell::new(Vec::new());
    let dirty = |dir: &Path| -> Option<bool> {
        if !candidate {
            return Some(false);
        }
        if let Some((_, known)) = probed.borrow().iter().find(|(seen, _)| seen == dir) {
            return *known;
        }
        let found = probe(dir);
        probed.borrow_mut().push((dir.to_path_buf(), found));
        found
    };
    let decision = loaded.evaluate(&command, &tool, &context, dirty);
    let degraded = decision
        .policy_degraded
        .map(|reason| cap_chars(&reason, MAX_DETAIL_CHARS));
    if matches!(decision.action, GuardAction::Allow | GuardAction::Log) && degraded.is_none() {
        return None;
    }
    Some(GuardDecisionOutput {
        action: decision.action,
        rule_id: decision.rule_id,
        say: decision.say,
        tool,
        summary: cap_chars(&redact_secrets(&command), MAX_DETAIL_CHARS),
        degraded_policy_reason: degraded,
        protocol,
        mode: loaded.settings.mode,
    })
}

/// Whether `dir` is a primary checkout with uncommitted changes: `Some(false)` for a clean one or
/// a linked worktree, `None` when git cannot tell. Runs `git` (`FERRYX_REAL_GIT`, so the guarded
/// git shim is bypassed) with `GIT_OPTIONAL_LOCKS=0`, so the probe never takes the index lock the
/// agent's own git may need.
pub fn probe_dirty_primary(git: &str, dir: &Path) -> Option<bool> {
    if !dir.is_absolute() {
        return None;
    }
    let run = |args: &[&str]| -> Option<String> {
        let output = std::process::Command::new(git)
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let dirs = run(&["rev-parse", "--git-dir", "--git-common-dir"])?;
    let mut found = dirs
        .lines()
        .map(|line| std::fs::canonicalize(dir.join(line.trim())).ok());
    let (git_dir, common_dir) = (found.next()??, found.next()??);
    if git_dir != common_dir {
        return Some(false);
    }
    let status = run(&["status", "--porcelain"])?;
    Some(!status.trim().is_empty())
}

/// The production `decide` for [`run_with`]: [`load_and_evaluate`] on the wall clock with the git
/// probe, plus a JSONL breadcrumb next to the snapshot when the custom policy is degraded.
pub fn guard_decision(
    agent: &str,
    event: &str,
    payload: &Value,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<GuardDecisionOutput> {
    let git = env("FERRYX_REAL_GIT")
        .filter(|git| !git.trim().is_empty())
        .unwrap_or_else(|| "git".to_owned());
    let now = now_ms();
    let output = load_and_evaluate(agent, event, payload, env, now, &|dir: &Path| {
        probe_dirty_primary(&git, dir)
    })?;
    if let (Some(reason), Some(snapshot)) = (
        output.degraded_policy_reason.as_deref(),
        guard_snapshot(env),
    ) {
        let mut line = serde_json::json!({
            "atMs": now,
            "agent": agent,
            "event": event,
            "reason": reason,
            "action": output.action,
            "ruleId": &output.rule_id,
        })
        .to_string();
        line.push('\n');
        append_degraded_breadcrumb(&snapshot, &line);
    }
    Some(output)
}

/// Appends one line to `agent-guard-degraded.jsonl` beside the snapshot, owner-only. A link in its
/// place is refused, and any failure is silent: the breadcrumb is diagnostic only.
fn append_degraded_breadcrumb(snapshot: &Path, line: &str) {
    let Some(dir) = snapshot.parent().filter(|dir| !dir.as_os_str().is_empty()) else {
        return;
    };
    let path = dir.join("agent-guard-degraded.jsonl");
    let existing = std::fs::symlink_metadata(&path);
    if existing
        .as_ref()
        .is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let Ok(mut file) = options.open(&path) else {
        return;
    };
    if existing.is_err() && super::private_file(&path).is_err() {
        return;
    }
    let _ = file.write_all(line.as_bytes());
}

// --- tool evidence: edited files and the last action ----------------------------------------

/// Tools whose input names the files they change, lowercased: claude's, cline's and cursor's edit
/// tools, and patch tools whose input carries `*** Update File:` headers.
const EDIT_TOOLS: [&str; 14] = [
    "edit",
    "write",
    "multiedit",
    "notebookedit",
    "apply_patch",
    "applypatch",
    "patch",
    "edit_file",
    "write_file",
    "write_to_file",
    "replace_in_file",
    "create_file",
    "str_replace_editor",
    "search_replace",
];

fn is_edit_tool(tool: &str) -> bool {
    EDIT_TOOLS.contains(&tool.to_ascii_lowercase().as_str())
}

/// The tool name and input, at the top level (`tool_name`/`toolName`) or under cline's
/// `tool_call`/`tool_result`.
fn tool_parts(payload: &Value) -> (Option<&str>, Option<&Value>) {
    let nested = ["tool_call", "tool_result"]
        .iter()
        .find_map(|key| payload.get(*key).filter(|value| value.is_object()));
    let tool = text(payload, "toolName", "tool_name")
        .or_else(|| nested.and_then(|call| text(call, "name", "name")));
    let input = field(payload, "toolInput", "tool_input")
        .or_else(|| nested.and_then(|call| call.get("input")));
    (tool, input)
}

/// The shell command a payload carries: the tool input's `command` (or cline's `commands`, one per
/// line), else cursor's top-level `command`.
fn shell_command(payload: &Value, input: Option<&Value>) -> Option<String> {
    let from_input = input.and_then(|input| {
        text(input, "command", "command")
            .map(str::to_owned)
            .or_else(|| {
                let commands: Vec<&str> = input
                    .get("commands")?
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
                (!commands.is_empty()).then(|| commands.join("\n"))
            })
    });
    from_input.or_else(|| text(payload, "command", "command").map(str::to_owned))
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(path)
}

/// A reported path: `/`-separated, relative to `cwd` when inside it, without a leading `./`.
fn normalize_report_path(path: &str, cwd: Option<&str>) -> Option<String> {
    let path = path.trim();
    if path.is_empty() || path.chars().any(char::is_control) {
        return None;
    }
    let slashed = path.replace('\\', "/");
    let mut relative = slashed.as_str();
    if let Some(root) = cwd.map(|cwd| cwd.replace('\\', "/")) {
        if let Some(rest) = relative
            .strip_prefix(root.trim_end_matches('/'))
            .and_then(|rest| rest.strip_prefix('/'))
        {
            relative = rest;
        }
    }
    while let Some(rest) = relative.strip_prefix("./") {
        relative = rest;
    }
    if relative.is_empty() || relative.chars().count() > MAX_REPORT_FILE_CHARS {
        return None;
    }
    Some(relative.to_owned())
}

/// The file a tool input or one of its `edits` names.
fn path_field(value: &Value) -> Option<&str> {
    ["file_path", "filePath", "path", "notebook_path"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
}

/// The files an edit tool changed, from `file_path`/`path`, `edits[].file_path` and patch headers:
/// unique, at most [`MAX_REPORT_FILES`], each at most [`MAX_REPORT_FILE_CHARS`].
pub fn edited_files(payload: &Value) -> Vec<String> {
    let (Some(tool), Some(input)) = tool_parts(payload) else {
        return Vec::new();
    };
    if !is_edit_tool(tool) {
        return Vec::new();
    }
    let mut raw: Vec<&str> = path_field(input).into_iter().collect();
    if let Some(edits) = input.get("edits").and_then(Value::as_array) {
        raw.extend(edits.iter().filter_map(path_field));
    }
    if tool.to_ascii_lowercase().contains("patch") {
        let bodies = [
            input.as_str(),
            input.get("patch").and_then(Value::as_str),
            input.get("input").and_then(Value::as_str),
            input.get("command").and_then(Value::as_str),
        ];
        for body in bodies.into_iter().flatten() {
            raw.extend(body.lines().filter_map(|line| {
                [
                    "*** Add File: ",
                    "*** Update File: ",
                    "*** Delete File: ",
                    "*** Move to: ",
                ]
                .iter()
                .find_map(|header| line.strip_prefix(*header))
            }));
        }
    }
    let cwd = payload_cwd(payload);
    let mut files: Vec<String> = Vec::new();
    for path in raw {
        if files.len() == MAX_REPORT_FILES {
            break;
        }
        if let Some(path) = normalize_report_path(path, cwd.as_deref()) {
            if !files.contains(&path) {
                files.push(path);
            }
        }
    }
    files
}

/// A word safe to show on a session chip: short, plain, and not an option.
fn plain_word(word: &str) -> bool {
    !word.is_empty()
        && word.len() <= 32
        && !word.starts_with('-')
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The program and, when it is a plain word, its first argument (`cargo test`), after any leading
/// `NAME=value` assignments, which are where inline credentials live.
fn command_head(command: &str) -> String {
    let mut words = command
        .split_whitespace()
        .skip_while(|word| word.contains('=') && !word.starts_with('-'));
    let Some(program) = words
        .next()
        .map(basename)
        .filter(|program| plain_word(program))
    else {
        return "a command".to_owned();
    };
    match words.next().filter(|word| plain_word(word)) {
        Some(argument) => format!("{program} {argument}"),
        None => program.to_owned(),
    }
}

/// A one-line, deterministic summary of a finished tool call for the session chip (`Edited
/// auth.rs`, `Ran cargo test`, `Read protocol.rs`): a verb and a file name or the command's first
/// words, secret-redacted and at most [`MAX_DETAIL_CHARS`].
pub fn last_action(payload: &Value) -> Option<String> {
    let (tool, input) = tool_parts(payload);
    let lower = tool.map(str::to_ascii_lowercase).unwrap_or_default();
    let files = edited_files(payload);
    let action = if let Some(first) = files.first() {
        let verb = if matches!(
            lower.as_str(),
            "write" | "write_file" | "write_to_file" | "create_file"
        ) {
            "Wrote"
        } else {
            "Edited"
        };
        match files.len() {
            1 => format!("{verb} {}", basename(first)),
            count => format!("{verb} {} and {} more", basename(first), count - 1),
        }
    } else if let Some(command) = shell_command(payload, input) {
        format!("Ran {}", command_head(&command))
    } else if matches!(lower.as_str(), "read" | "read_file" | "view") {
        let path = input.and_then(|input| {
            ["file_path", "filePath", "path"]
                .iter()
                .find_map(|key| input.get(*key).and_then(Value::as_str))
        })?;
        format!("Read {}", basename(path))
    } else if matches!(
        lower.as_str(),
        "grep" | "glob" | "search" | "search_files" | "list_files" | "ls"
    ) {
        "Searched files".to_owned()
    } else {
        format!("Used {}", tool?)
    };
    let action = cap_chars(redact_secrets(&action).trim(), MAX_DETAIL_CHARS);
    (!action.is_empty()).then_some(action)
}

/// Name parts that mark a value as a credential: `API_KEY=`, `--token`, `Authorization:`.
const SECRET_NAME_MARKERS: [&str; 6] = ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASS", "AUTH"];

fn secret_name(name: &str) -> bool {
    let name = name
        .trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .to_ascii_uppercase();
    !name.is_empty()
        && SECRET_NAME_MARKERS
            .iter()
            .any(|marker| name.contains(marker))
}

fn redact_credential_url(word: &str) -> Option<String> {
    let scheme_end = word.find("://")? + 3;
    let rest = &word[scheme_end..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let at = rest[..authority_end].rfind('@')?;
    Some(format!("{}***@{}", &word[..scheme_end], &rest[at + 1..]))
}

/// `text` with credentials replaced by `***`: values of `NAME=value` and `--name value` whose name
/// holds KEY, TOKEN, SECRET, PASSWORD, PASS or AUTH, the word after `Bearer`/`Basic` or a secret
/// header name, and the user info of `scheme://user:pass@host` URLs. Whitespace collapses to
/// single spaces.
pub fn redact_secrets(text: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut redact_next = false;
    for word in text.split_whitespace() {
        let bare = word.trim_matches(|c: char| matches!(c, '"' | '\''));
        if bare.eq_ignore_ascii_case("bearer") || bare.eq_ignore_ascii_case("basic") {
            words.push(word.to_owned());
            redact_next = true;
            continue;
        }
        if redact_next {
            words.push("***".to_owned());
            redact_next = false;
            continue;
        }
        if let Some((name, _)) = word.split_once('=').filter(|(name, _)| secret_name(name)) {
            words.push(format!("{name}=***"));
            continue;
        }
        if let Some(url) = redact_credential_url(word) {
            words.push(url);
            continue;
        }
        if (bare.starts_with('-') || bare.ends_with(':')) && secret_name(bare) {
            redact_next = true;
        }
        words.push(word.to_owned());
    }
    words.join(" ")
}

/// The measured hook payloads (`cli/fixtures/agent_hook/`) and the state each must report.
#[cfg(any(test, feature = "test-support"))]
pub mod fixtures {
    pub fn fixture(name: &str) -> &'static str {
        match name {
            "claude-SessionStart" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/claude-SessionStart.json"
                )
            }
            "claude-UserPromptSubmit" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/claude-UserPromptSubmit.json")
            }
            "claude-PreToolUse" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/claude-PreToolUse.json"
                )
            }
            // Synthetic, not measured: the measured claude-PreToolUse/PostToolUse payloads with a
            // destructive command and an `Edit` tool call. Kept out of EXPECTED for that reason.
            "claude-PreToolUse-deny" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/claude-PreToolUse-deny.json"
                )
            }
            "claude-PostToolUse-edit" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/claude-PostToolUse-edit.json")
            }
            "claude-PostToolUse" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/claude-PostToolUse.json"
                )
            }
            "claude-PermissionRequest" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/claude-PermissionRequest.json")
            }
            "claude-Notification" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/claude-Notification.json"
                )
            }
            "claude-Stop" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/claude-Stop.json")
            }
            "claude-StopFailure" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/claude-StopFailure.json"
                )
            }
            "claude-SessionEnd" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/claude-SessionEnd.json"
                )
            }
            "claude-SubagentStop" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/claude-SubagentStop.json"
                )
            }
            "codex-SessionStart" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/codex-SessionStart.json"
                )
            }
            "codex-UserPromptSubmit" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/codex-UserPromptSubmit.json"
                )
            }
            "codex-PreToolUse" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/codex-PreToolUse.json"
                )
            }
            "codex-PostToolUse" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/codex-PostToolUse.json"
                )
            }
            "codex-PermissionRequest" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/codex-PermissionRequest.json")
            }
            "codex-Stop" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/codex-Stop.json")
            }
            "grok-SessionStart" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/grok-SessionStart.json"
                )
            }
            "grok-UserPromptSubmit" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/grok-UserPromptSubmit.json"
                )
            }
            "grok-PreToolUse" => include_str!(
                "../../../../src-tauri/src/cli/fixtures/agent_hook/grok-PreToolUse.json"
            ),
            "grok-PostToolUse" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/grok-PostToolUse.json"
                )
            }
            "grok-Notification" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/grok-Notification.json"
                )
            }
            "grok-Stop" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/grok-Stop.json")
            }
            "grok-StopCancelled" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/grok-StopCancelled.json"
                )
            }
            "grok-SessionEnd" => include_str!(
                "../../../../src-tauri/src/cli/fixtures/agent_hook/grok-SessionEnd.json"
            ),
            "cline-TaskStart" => include_str!(
                "../../../../src-tauri/src/cli/fixtures/agent_hook/cline-TaskStart.json"
            ),
            "cline-TaskResume" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/cline-TaskResume.json"
                )
            }
            "cline-PreToolUse" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/cline-PreToolUse.json"
                )
            }
            "cline-PostToolUse" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/cline-PostToolUse.json"
                )
            }
            "cline-TaskComplete" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/cline-TaskComplete.json"
                )
            }
            "cline-TaskError" => include_str!(
                "../../../../src-tauri/src/cli/fixtures/agent_hook/cline-TaskError.json"
            ),
            "antigravity-SessionStart" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/antigravity-SessionStart.json")
            }
            "antigravity-PreInvocation" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/antigravity-PreInvocation.json")
            }
            "antigravity-Stop" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/antigravity-Stop.json"
                )
            }
            "crush-PreToolUse" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/crush-PreToolUse.json"
                )
            }
            "cursor-sessionStart" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/cursor-sessionStart.json"
                )
            }
            "cursor-beforeSubmitPrompt" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/cursor-beforeSubmitPrompt.json")
            }
            "cursor-afterAgentThought" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/cursor-afterAgentThought.json")
            }
            "cursor-preToolUse" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/cursor-preToolUse.json"
                )
            }
            "cursor-beforeShellExecution" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/cursor-beforeShellExecution.json")
            }
            "cursor-afterShellExecution" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/cursor-afterShellExecution.json")
            }
            "cursor-postToolUse" => {
                include_str!(
                    "../../../../src-tauri/src/cli/fixtures/agent_hook/cursor-postToolUse.json"
                )
            }
            "cursor-stop" => {
                include_str!("../../../../src-tauri/src/cli/fixtures/agent_hook/cursor-stop.json")
            }
            other => panic!("no fixture {other}"),
        }
    }

    /// Every measured fixture, with the state its event must report. The desktop's tests
    /// (`cli/agent_hook.rs`) read it from here.
    pub const EXPECTED: [(&str, &str, &str, Option<&str>); 42] = [
        (
            "claude",
            "SessionStart",
            "claude-SessionStart",
            Some("idle"),
        ),
        (
            "claude",
            "UserPromptSubmit",
            "claude-UserPromptSubmit",
            Some("working"),
        ),
        ("claude", "PreToolUse", "claude-PreToolUse", Some("working")),
        (
            "claude",
            "PostToolUse",
            "claude-PostToolUse",
            Some("working"),
        ),
        (
            "claude",
            "PermissionRequest",
            "claude-PermissionRequest",
            Some("blocked"),
        ),
        ("claude", "Notification", "claude-Notification", None),
        ("claude", "Stop", "claude-Stop", Some("idle")),
        ("claude", "StopFailure", "claude-StopFailure", Some("idle")),
        ("claude", "SessionEnd", "claude-SessionEnd", Some("idle")),
        ("claude", "SubagentStop", "claude-SubagentStop", None),
        ("codex", "SessionStart", "codex-SessionStart", Some("idle")),
        (
            "codex",
            "UserPromptSubmit",
            "codex-UserPromptSubmit",
            Some("working"),
        ),
        ("codex", "PreToolUse", "codex-PreToolUse", Some("working")),
        ("codex", "PostToolUse", "codex-PostToolUse", Some("working")),
        (
            "codex",
            "PermissionRequest",
            "codex-PermissionRequest",
            Some("blocked"),
        ),
        ("codex", "Stop", "codex-Stop", Some("idle")),
        ("grok", "SessionStart", "grok-SessionStart", Some("idle")),
        (
            "grok",
            "UserPromptSubmit",
            "grok-UserPromptSubmit",
            Some("working"),
        ),
        ("grok", "PreToolUse", "grok-PreToolUse", Some("working")),
        ("grok", "PostToolUse", "grok-PostToolUse", Some("working")),
        ("grok", "Notification", "grok-Notification", Some("blocked")),
        ("grok", "Stop", "grok-Stop", Some("idle")),
        ("grok", "StopCancelled", "grok-StopCancelled", Some("idle")),
        ("grok", "SessionEnd", "grok-SessionEnd", Some("idle")),
        ("cline", "TaskStart", "cline-TaskStart", Some("working")),
        ("cline", "TaskResume", "cline-TaskResume", Some("working")),
        ("cline", "PreToolUse", "cline-PreToolUse", Some("working")),
        ("cline", "PostToolUse", "cline-PostToolUse", Some("working")),
        ("cline", "TaskComplete", "cline-TaskComplete", Some("idle")),
        ("cline", "TaskError", "cline-TaskError", Some("idle")),
        (
            "antigravity",
            "SessionStart",
            "antigravity-SessionStart",
            Some("idle"),
        ),
        (
            "antigravity",
            "PreInvocation",
            "antigravity-PreInvocation",
            Some("working"),
        ),
        ("antigravity", "Stop", "antigravity-Stop", Some("idle")),
        ("crush", "PreToolUse", "crush-PreToolUse", Some("working")),
        (
            "cursor",
            "sessionStart",
            "cursor-sessionStart",
            Some("idle"),
        ),
        (
            "cursor",
            "beforeSubmitPrompt",
            "cursor-beforeSubmitPrompt",
            Some("working"),
        ),
        (
            "cursor",
            "afterAgentThought",
            "cursor-afterAgentThought",
            None,
        ),
        ("cursor", "preToolUse", "cursor-preToolUse", Some("working")),
        (
            "cursor",
            "beforeShellExecution",
            "cursor-beforeShellExecution",
            Some("working"),
        ),
        (
            "cursor",
            "afterShellExecution",
            "cursor-afterShellExecution",
            Some("working"),
        ),
        (
            "cursor",
            "postToolUse",
            "cursor-postToolUse",
            Some("working"),
        ),
        ("cursor", "stop", "cursor-stop", Some("idle")),
    ];
}

#[cfg(test)]
mod shared_tests {
    use super::fixtures::{fixture, EXPECTED};
    use super::*;

    fn socket_env(key: &str) -> Option<String> {
        match key {
            "FERRYX_SESSION_ID" => Some("pane-1".into()),
            "FERRYX_AGENT_STATE_SOCKET" => Some("/tmp/ferryx-agent-pane-1.sock".into()),
            _ => None,
        }
    }

    fn tcp_env(key: &str) -> Option<String> {
        match key {
            "FERRYX_SESSION_ID" => Some("pane-1".into()),
            "FERRYX_AGENT_STATE_PORT" => Some("41234".into()),
            "FERRYX_AGENT_STATE_TOKEN" => Some("tcp-token".into()),
            _ => None,
        }
    }

    /// Every table agent must keep a reporting row, so dropping one agent's mapping fails here.
    #[test]
    fn every_measured_fixture_reports_the_same_line_on_both_remote_endpoints() {
        for (agent, _) in HOOK_AGENTS {
            assert!(
                EXPECTED
                    .iter()
                    .any(|(name, _, _, state)| *name == agent && state.is_some()),
                "{agent} lost its reporting fixtures"
            );
        }
        for (agent, event, name, expected) in EXPECTED {
            let direct = prepare(agent, event, fixture(name).as_bytes(), &socket_env);
            let tcp = prepare(agent, event, fixture(name).as_bytes(), &tcp_env);
            let Some(state) = expected else {
                assert!(direct.is_none() && tcp.is_none(), "{name} must not report");
                continue;
            };
            let (endpoint, line) = direct.unwrap_or_else(|| panic!("{name} must report"));
            assert_eq!(
                endpoint,
                Endpoint::Socket("/tmp/ferryx-agent-pane-1.sock".into())
            );
            let report: Value = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(report["state"], state, "{name}");
            assert_eq!(report["agent"], agent, "{name}");
            assert_eq!(report["sessionId"], "pane-1", "{name}");
            let failed = report.get("turnFailed") == Some(&Value::from(true));
            assert_eq!(failed, event == "StopFailure", "{name}");
            let started = report.get("turnStarted") == Some(&Value::from(true));
            assert_eq!(started, is_turn_start_event(agent, event), "{name}");
            // A pane with only the loopback TCP ingress sends the token; otherwise the line is the
            // same report.
            let (endpoint, line) = tcp.unwrap_or_else(|| panic!("{name} must report over TCP"));
            assert_eq!(
                endpoint,
                Endpoint::Tcp {
                    port: 41234,
                    token: "tcp-token".into()
                }
            );
            let mut over_tcp: Value = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(over_tcp["token"], "tcp-token");
            over_tcp.as_object_mut().unwrap().remove("token");
            assert_eq!(over_tcp, report, "{name}");
        }
    }

    #[test]
    fn antigravity_child_hook_payloads_do_not_report() {
        let root = "11111111-1111-4111-8111-111111111111";
        let child = "22222222-2222-4222-8222-222222222222";
        for (event, fixture_name) in [
            ("SessionStart", "antigravity-SessionStart"),
            ("PreInvocation", "antigravity-PreInvocation"),
            ("Stop", "antigravity-Stop"),
        ] {
            let mut with_parent: Value = serde_json::from_str(fixture(fixture_name)).unwrap();
            with_parent["conversationId"] = Value::from(child);
            with_parent["parentConversationId"] = Value::from(root);
            assert!(
                prepare(
                    "antigravity",
                    event,
                    with_parent.to_string().as_bytes(),
                    &socket_env
                )
                .is_none(),
                "{event} with parentConversationId must not report"
            );

            let mut with_snake_parent: Value = serde_json::from_str(fixture(fixture_name)).unwrap();
            with_snake_parent["conversationId"] = Value::from(child);
            with_snake_parent["parent_conversation_id"] = Value::from(root);
            assert!(
                prepare(
                    "antigravity",
                    event,
                    with_snake_parent.to_string().as_bytes(),
                    &socket_env
                )
                .is_none(),
                "{event} with parent_conversation_id must not report"
            );

            let mut with_root_only: Value = serde_json::from_str(fixture(fixture_name)).unwrap();
            with_root_only["conversationId"] = Value::from(child);
            with_root_only["parentConversationId"] = Value::from("");
            with_root_only["rootConversationId"] = Value::from(root);
            assert!(
                prepare(
                    "antigravity",
                    event,
                    with_root_only.to_string().as_bytes(),
                    &socket_env
                )
                .is_none(),
                "{event} with differing rootConversationId must not report"
            );

            // Top-level conversation with matching rootConversationId and empty parent still reports.
            let mut root_payload: Value = serde_json::from_str(fixture(fixture_name)).unwrap();
            root_payload["conversationId"] = Value::from(root);
            root_payload["parentConversationId"] = Value::from("");
            root_payload["rootConversationId"] = Value::from(root);
            let (_, line) = prepare(
                "antigravity",
                event,
                root_payload.to_string().as_bytes(),
                &socket_env,
            )
            .unwrap_or_else(|| panic!("{event} for root conversation must report"));
            let report: Value = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(report["providerSession"]["id"], root);
        }
    }

    #[test]
    fn antigravity_child_hook_falls_back_to_summaries_db_when_parent_fields_absent() {
        let dir = tempfile::tempdir().expect("temp home");
        let store = dir.path().join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&store).expect("store dir");
        let conn =
            rusqlite::Connection::open(store.join("conversation_summaries.db")).expect("open db");
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                spawner_conversation_id TEXT NOT NULL DEFAULT '',
                non_top_level NUMERIC NOT NULL DEFAULT 0
            );",
        )
        .expect("create table");
        let root = "11111111-1111-4111-8111-111111111111";
        let worker = "22222222-2222-4222-8222-222222222222";
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, '', '', 0), (?2, '', ?1, 1)",
            rusqlite::params![root, worker],
        )
        .expect("insert rows");
        drop(conn);

        let transcript = |id: &str| {
            store
                .join(format!(
                    "brain/{id}/.system_generated/logs/transcript_full.jsonl"
                ))
                .to_string_lossy()
                .into_owned()
        };
        let worker_payload = serde_json::json!({
            "conversationId": worker,
            "transcriptPath": transcript(worker),
            "fullyIdle": true,
        });
        assert!(prepare(
            "antigravity",
            "Stop",
            worker_payload.to_string().as_bytes(),
            &socket_env,
        )
        .is_none());

        let root_payload = serde_json::json!({
            "conversationId": root,
            "transcriptPath": transcript(root),
            "fullyIdle": true,
        });
        let (_, line) = prepare(
            "antigravity",
            "Stop",
            root_payload.to_string().as_bytes(),
            &socket_env,
        )
        .expect("root Stop must report");
        let report: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(report["providerSession"]["id"], root);
    }
}
