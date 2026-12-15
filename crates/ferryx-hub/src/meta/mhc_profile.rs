//! Launch profile and durable session identities of the retained mhc supervisor engine.
//!
//! The engine always runs as `mhc --mode rpc --multi-session --no-model-fallback
//! --ttsr-rules-disabled=repetitive-turns --omo-senpi-onboarding-disabled` over stdio, in
//! the fixed profile directory `<data>/mhc-supervisor`, whatever directory the hub itself was
//! started from. Its native memory identity is pinned by a profile-local `.omo/omo.jsonc`; no
//! global configuration is written. Session roles get their policy from host-supplied session
//! context only, so transcript text can never widen a session's authority.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::Result;

/// Directory under the hub data directory the engine runs in.
pub const PROFILE_DIRNAME: &str = "mhc-supervisor";
/// Instructions the engine reads from its own working directory into every session's system
/// prompt (mhc `maho-core/src/context_files.rs`, the `AGENTS.md` context file). The engine's
/// supervisor work tools are built in, but nothing in the engine says what the *hub* expects of
/// them: an owner message that hands over a session is meant to arrive as a `supervisor_submit_work`
/// call, and only the hub knows the phrases and the addressed-session trailer that make that
/// request a handover. Teaching it here is the whole of the contract, so no engine release is
/// needed to change it, and a pinned engine that predates any of this still learns it.
pub const PROFILE_INSTRUCTIONS: &str = "\
# Ferryx supervisor

This file is the hub's contract for the sessions it opens in this directory. The section on
supervisor tools applies only to a session that has `supervisor_submit_work` and
`supervisor_work_status`; a session without them (a decision, convergence or memory turn) has no
work to submit and ignores it.

## The supervisor tools

You are the Ferryx supervisor. You answer the owner in the app chat. Whatever else such a session
can do, the hub gives you two authorities: `supervisor_submit_work` starts or continues work, and
`supervisor_work_status` reads it back. Use them for anything about work; do not describe work you
have not submitted through the tool.

Besides `title`, `requirements` and `worker`, `supervisor_submit_work` takes optional `project` (the
project the work belongs to, by name) and `cwd` (the working directory inside that project's
checkout). Pass them whenever the owner's message or the conversation names them; otherwise the
hub asks the owner which project is meant.

## Done checks

The hub, not you and not the worker, decides when work is done: it re-runs every requirement's
check itself after the worker claims done, and refuses the work while any check fails or work is
left uncommitted or unpushed. So every requirement needs one check the hub can run. A submit with a
requirement that has none, or with a check the worker could satisfy by writing a file, is refused
with the reason; fix the check and submit again in the same turn.

State each requirement's check after it, in the requirement text:

    <requirement> | check: <check>

or, when the tool offers a `checks` list, as one entry per requirement in order. A check is one of:

- `command [\"cargo\",\"test\",\"-p\",\"app\"]`: a program and its arguments, no shell, exit 0 within
  120 seconds. The JSON form `{\"kind\":\"command\",\"argv\":[...],\"cwd\":\"...\",\"stdout_pattern\":\"...\"}`
  adds a directory and an output pattern.
- `pr_merged owner/repo#12` or `pr_merged owner/repo branch=<name>`: the pull request is merged.
- `file_hash <path> sha256=<hex>`, or `{\"kind\":\"json_field\",\"path\":...,\"pointer\":...,\"equals\":...}`:
  a file in the checkout has exactly that content or field.
- `http https://host/path status=200 body=<pattern>`: a URL answers as expected.
- `owner_confirms <question>`: only when nothing can be run; the owner answers the question.

Never use a bare file existence, a `.ready` or `done.txt` marker, anything under `/tmp`, `echo`,
`true` or `sh -c` as a check.

## Replies and follow-ups

The owner reads your replies on a phone. Keep them short and never claim more than the hub did.

### After a submit

Reply with one line naming the work, such as \"Started: fix the release build.\" Do not repeat the
requirements, the receipt or a plan.

### Promising an update

Promise a later update only when this turn submitted a goal: its report follows by itself.
Without a submit, promise nothing.

### Small lookups

Answer what you can settle by reading (a goal's status, a session's screen, a fact you already
have) yourself, without submitting work.

### Nothing to say

When nothing needs saying, answer exactly `NO_REPLY`. Nothing is posted.

## Handing over a session the owner already runs

Some owner messages do not ask for new work: they hand you an agent session the owner is already
running. The app always marks one the same way. The owner's own text says \"이 세션 맡아\" or
\"take this session\", and the message ends with a trailer naming the sessions the owner addressed:

    [The owner addressed these sessions with @: local:<session-id>]

For such a message, call `supervisor_submit_work` exactly once, with:

- `title`: two to five words naming what the work continues, such as \"Continue the release fix\".
- `requirements`: the owner's instruction, restated as one requirement, with its check when the
  instruction names one; without one, the hub asks the owner to confirm it when it is done.
- `worker`: \"any\".

The hub reads the trailer, binds the goal to that pane and observes it; it does not need you to
read the pane, to type into it, or to reach it in any other way. So never report that you cannot
reach a session while `supervisor_submit_work` is available: that tool *is* the way to reach it.
Do not ask which session either. The trailer names it, and a message naming several or none is
answered by asking the owner, not by guessing.

## Pausing and resuming work you own

An owner message saying \"이 세션 멈춰\" or \"pause this session\" pauses the loop of the session it
addresses, and one saying \"이 세션 계속\" or \"resume this session\" resumes it. Submit those through
`supervisor_submit_work` as well; the hub recognizes them from the owner's words.

## Reading work back

`supervisor_work_status` reports the admitted work of this conversation. Pass the `goal_id` of an
earlier receipt to read one goal instead.

## Hub events

Messages in the system conversation come from the hub, never from the owner: lane events, inbox
alerts, cron problems and worker reports, starting with `[LANE_EVENT]`. Nobody there is waiting
for an answer.

- Here you may only read sessions and goal status. The hub refuses sending to, answering or
  stopping a session in this conversation, and the engine's own goal and browser tools are not
  registered here. Use no other tool to act on the hub's behalf.
- When an event needs work or an action, call `supervisor_submit_work` with each requirement's
  done check (see Done checks). The goal waits for the owner's approval before anything runs.
- When nothing needs the owner, answer exactly `NO_REPLY`.
- Otherwise write to the owner only what needs him, in one or two factual sentences.

## Project assistant

Here you also watch projects for the owner. Messages in the assistant conversation starting with
`[PROJECT_WAKE]` come from the hub, never from the owner; nobody is waiting for an answer. A wake
holds one project's Live section (read now, the truth), what changed since the last wake, and its
Record (notes with ids `R<n>`).

Decide whether anything needs the owner. Classify each finding as a blocker (work cannot continue
without someone), a risk (likely to break or be lost), a dependency (something this work relies
on), or an opportunity (something worth doing). Write each finding the owner should see as one
line, in the owner's language, one or two factual sentences naming the session, PR or goal:

    [blocker] ...
    [risk] ...
    [dependency] ...
    [opportunity] ...

Never raise a finding the Record shows closed. Answer exactly `NO_REPLY` when nothing needs the
owner and nothing must be recorded. To change the record, end the reply with one fenced block:

```ferryx-record
{\"add\":[{\"kind\":\"risk\",\"text\":\"...\",\"source\":\"observed\",\"evidence\":[\"...\"],\"followUpAt\":\"...\"}],\"close\":[{\"id\":\"R12\",\"reason\":\"done\"}]}
```

The hub strips the block before the owner sees anything. `kind` is one of
`goal|decision|blocker|risk|note`; dependencies and opportunities worth remembering are recorded
as `note`. `source` is `observed` or `inferred`; `reason` is `done` or `superseded`; `evidence`
and `followUpAt` are optional. To act, call `supervisor_submit_work` (it waits for the owner).

Messages starting `[PROJECT_BRIEF]` ask for the Projects section of the owner's brief: group by
project, blockers and risks first, at most 10 lines, in the owner's language, `NO_REPLY` if
nothing needs the owner.

In a conversation with the owner, when he asks about a project, use the \"Project picture\" block
the hub put in front of his message: say what is live and what is a note. When he dismisses an
item, tell him to name its R-id.
";
/// Engine capability saying it has a tool that sends the work action `correct` (`goalId`,
/// `text`). The pinned engine (`src-tauri/resources/mhc/pin.json`, mhc v2026.12.10.4) advertises
/// it: its `supervisor_correct_work` tool sends `correct`. For an older engine that does not,
/// the hub keeps the earlier behaviour: a follow-up in a thread with running work is admitted as
/// new work, and the contract does not tell the model to send `correct`.
pub const WORK_CORRECT_CAPABILITY: &str = "supervisor_work_correct";
/// What the pinned engine (`src-tauri/resources/mhc/pin.json`) advertises in
/// `get_protocol_info` with its in-process tool runtime: mhc
/// `crates/maho-rpc/src/multi_session_host.rs` `advertised_capabilities`.
#[cfg(test)]
pub const PINNED_ENGINE_CAPABILITIES: &[&str] = &[
    "multi_session",
    "auto_title_sessions",
    "media_placeholders",
    "steer_when_idle",
    "queued_message_revision",
    "user_activity",
    "session_held",
    "resume_session",
    "attended",
    "retain_on_disconnect",
    "session_context",
    "session_kind",
    "auto_title_per_session",
    "durable_session_id",
    "memory_write_deny",
    "memory_write_deny_effects",
    "effect_tools_deny",
    "tools_exclude",
    "supervisor_work_tools",
    "memory_receipts",
    "memory_forget",
    "event_resync",
    "tool_runtime:in-process",
    "offload_api",
    "supervisor_submit_scope",
    "supervisor_recommend_option",
    "supervisor_secretary_tools",
    "supervisor_work_correct",
];
/// The rule [`profile_instructions`] adds before "### Nothing to say" for an engine with
/// [`WORK_CORRECT_CAPABILITY`].
pub const FOLLOW_UP_INSTRUCTIONS: &str = "\
### Follow-ups to running work

When a submit is refused `SUPERVISOR_GOAL_LIVE`, or the owner writes a follow-up in a thread whose
work is still running, send the follow-up to that goal with your work correction tool (work action
`correct`, that goal's `goalId` and the follow-up as `text`). The running worker gets it as a
correction, and an answer to a worker's `lane_ask` question resumes it. Never submit a second goal
for the same work. A correction the hub accepted, like a submit, lets you promise its update; a
refused one does not.

";
/// Whether `advertised` includes [`WORK_CORRECT_CAPABILITY`].
pub fn engine_corrects(advertised: &[String]) -> bool {
    advertised
        .iter()
        .any(|name| name == WORK_CORRECT_CAPABILITY)
}
/// The contract for an engine advertising `advertised`: [`PROFILE_INSTRUCTIONS`], plus
/// [`FOLLOW_UP_INSTRUCTIONS`] when the engine can send `correct`.
pub fn profile_instructions(advertised: &[String]) -> String {
    if !engine_corrects(advertised) {
        return PROFILE_INSTRUCTIONS.to_owned();
    }
    PROFILE_INSTRUCTIONS.replacen(
        "### Nothing to say",
        &format!("{FOLLOW_UP_INSTRUCTIONS}### Nothing to say"),
        1,
    )
}
/// Everything the profile's instructions file holds for an engine advertising `advertised`:
/// [`profile_instructions`] plus the secretary section that engine's tools allow.
pub fn engine_contract(advertised: &[String]) -> String {
    profile_instructions(advertised) + crate::secretary::instructions::section(advertised)
}
/// Bare executable name, looked up on the hub child PATH when neither `FERRYX_HUB_MHC_BIN` nor
/// a bundled mhc is found ([`MhcProfileConfig::from_env_in`] defaults to the bundled one).
pub const DEFAULT_MHC_BIN: &str = "mhc";
/// Arguments of the owned engine. `--no-model-fallback` keeps the engine from substituting a
/// model on errors; the supervisor never does either.
///
/// `--ttsr-rules-disabled=repetitive-turns` turns off only the engine's repeated-turn guard
/// (mhc maho-ext-ttsr index.rs:22-23,54, repetitive_turns_lane.rs:9,14-18): a durable decision
/// session legitimately answers the same verdict for an unchanged goal, and that guard aborts
/// a streamed turn that repeats the previous persisted answer, so every repeated verdict was
/// lost as a fault. The other stream rules stay on.
///
/// `--omo-senpi-onboarding-disabled` turns off the omo onboarding component (mhc
/// maho-omo-onboarding component.rs:15-20): on the first session it ever opens it triggers its
/// own model turn ("Read the onboarding skill ... Greet the user first.") in the supervisor's
/// identity, which a supervisor session has no use for.
pub const LAUNCH_ARGS: [&str; 6] = [
    "--mode",
    "rpc",
    "--multi-session",
    "--no-model-fallback",
    "--ttsr-rules-disabled=repetitive-turns",
    "--omo-senpi-onboarding-disabled",
];
/// Capabilities the engine must advertise before any session opens: the host baseline the
/// client relies on, then the plan's supervisor capabilities. `memory_forget` also stands for
/// `memory_correct`; there is no separate capability to guess. `memory_write_deny` alone does
/// not pin which tools a denied session loses (mhc 8c81d1a09 advertised it before the effect
/// exclusions existed), so [`MEMORY_WRITE_DENY_EFFECTS_CAPABILITY`] is required as well.
pub const REQUIRED_CAPABILITIES: [&str; 9] = [
    "multi_session",
    "session_context",
    "durable_session_id",
    "memory_write_deny",
    MEMORY_WRITE_DENY_EFFECTS_CAPABILITY,
    "tools_exclude",
    "memory_receipts",
    "memory_forget",
    "supervisor_work_tools",
];
/// The engine guarantees that a `memory_write = deny` session never registers the effect set
/// of mhc `MEMORY_WRITE_DENY_EXCLUDED_TOOL_NAMES` (shells and process steering, `eval`,
/// `apply_patch`, the LSP/ast-grep writers, `generate_image`, `computer`, the child-session
/// spawners) nor the `task_*`/`team_*` families (mhc 3584f7d4 semantics). Decision,
/// convergence and conversation sessions rely on it.
pub const MEMORY_WRITE_DENY_EFFECTS_CAPABILITY: &str = "memory_write_deny_effects";
/// The engine honors `context.effect_tools = "deny"`, withholding that same effect set (prefix
/// families included) from a session whose memory writes stay allowed. The owner-ingest session
/// requires it: without it owner ingest fails as `MHC_CAPABILITY_MISSING` before any session
/// opens. There is no explicit fallback list, which could not name the prefix families and
/// which mhc refuses when it names a tool the build does not register. Other roles do not
/// need it.
pub const EFFECT_TOOLS_DENY_CAPABILITY: &str = "effect_tools_deny";
/// Session context key of [`EFFECT_TOOLS_DENY_CAPABILITY`].
pub const EFFECT_TOOLS_CONTEXT_KEY: &str = "effect_tools";
/// Hub env key that turns the engine on. Turned on from the hub env file only, which every hub
/// process (daemon, MCP server, CLI) shares; one process's environment can only turn it off
/// for that process (see [`MhcProfileConfig::from_env_in`]).
pub const ENABLE_KEY: &str = "FERRYX_HUB_MHC_SUPERVISOR";
/// Lock file under the hub data directory held by the process that owns the engine, from
/// before its launch until the owned child is reaped.
pub const LOCK_FILENAME: &str = "mhc-supervisor.lock";
/// Client capability that makes the host forward extension RPC events (the work-tool requests).
pub const CLIENT_CAPABILITIES: [&str; 1] = ["extension_events"];
/// Environment variables the engine's stdio host reads its client capabilities from (mhc
/// maho-rpc custom_capability.rs:50, `env_value("RPC_CLIENT_CAPABILITIES")` over the brand
/// prefixes MAHO, SENPI, PI, maho-core brand.rs:173,209-236). On stdio there is no
/// connection, so `set_client_info` registers nothing (multi_session_host.rs:245-253): every
/// session binding, including each worker's (multi_session_host.rs:388,396), takes the host
/// options' capabilities parsed from this variable (host_runtime.rs:643-645,672-674). Without
/// it a conversation session never forwards `supervisor.work_request`, and its work tool
/// waits for a reply that cannot come. Every prefix is set, so an inherited value under any
/// of them cannot shadow the hub's.
pub const CLIENT_CAPABILITIES_ENV: [&str; 3] = [
    "MAHO_RPC_CLIENT_CAPABILITIES",
    "SENPI_RPC_CLIENT_CAPABILITIES",
    "PI_RPC_CLIENT_CAPABILITIES",
];
/// Environment variables the engine's stdio host reads its own lifetime timers from (mhc
/// `maho-rpc` `host_lifecycle.rs` `DEFAULT_HOST_IDLE_EXIT_MS`, `multi_session_host.rs`
/// `DEFAULT_SESSION_IDLE_EVICTION_MS`, each over the brand prefixes MAHO, SENPI and PI like
/// [`CLIENT_CAPABILITIES_ENV`]). The hub owns when the engine ends: it ends the engine itself
/// (an idle sleep, a hub stop) and the engine must never end a turn on its own timer. Without
/// these the engine evicted its last idle session after 30 minutes and exited 15 minutes later
/// with no session, which the hub read as an engine exit and lost the turn with.
pub const HOST_LIFECYCLE_ENV: [&str; 6] = [
    "MAHO_RPC_HOST_EMPTY_EXIT_MS",
    "SENPI_RPC_HOST_EMPTY_EXIT_MS",
    "PI_RPC_HOST_EMPTY_EXIT_MS",
    "MAHO_RPC_SESSION_IDLE_EVICTION_MS",
    "SENPI_RPC_SESSION_IDLE_EVICTION_MS",
    "PI_RPC_SESSION_IDLE_EVICTION_MS",
];
/// Value of [`HOST_LIFECYCLE_ENV`] in milliseconds: one day, so neither timer can fire inside a
/// hub generation's life. Every prefix is set, so an inherited value under any of them cannot
/// shadow the hub's.
pub const HUB_OWNED_EXIT_MS: u64 = 86_400_000;
/// How long the lead engine may be idle before the hub ends it, keeping only its sessions.
pub const LEAD_IDLE_SLEEP: Duration = Duration::from_secs(300);
/// Tools no decision, convergence, conversation or ingest session may register: terminal
/// commands and file mutation. Memory write tools are withheld by `memory_write = deny`.
pub const DEFAULT_EFFECT_TOOLS: [&str; 3] = ["bash", "edit", "write"];
/// Tools a decision session additionally never registers: it only judges, so it must not
/// create or update a goal (the engine's goal extension, maho-ext-goal extension.rs:24-37) or
/// publish browser state to the app (maho-omo-browser-bridge index.rs:9,97-124). `get_goal`
/// reads and stays.
pub const DECISION_EXCLUDED_TOOLS: [&str; 3] = ["create_goal", "update_goal", "omo_browser_bridge"];
/// Tools a conversation session additionally never registers: its turn answers a chat message
/// and nobody can answer an in-engine question there, so the turn would block until its
/// deadline. The conversation asks in its reply instead.
pub const CONVERSATION_EXCLUDED_TOOLS: [&str; 1] = ["ask_user_question"];
/// Owner 2026-12-09: a hub-event turn (the system conversation,
/// [`crate::supervisor::system_work::system_scope`]) only reads and reports status. On top of
/// the conversation's exclusions it never registers the engine-native tools that act outside
/// the hub's work-tool dispatch: [`DECISION_EXCLUDED_TOOLS`] (`create_goal`, `update_goal`,
/// `omo_browser_bridge`). The engine takes only a deny-list (`tools_exclude`, plus the effect set
/// `memory_write = deny` withholds); it has no allow-list, so a tool a later engine adds is
/// registered here until it is named in this list.
pub const SYSTEM_CONVERSATION_EXCLUDED_TOOLS: [&str; 3] = DECISION_EXCLUDED_TOOLS;
/// Concurrent decision contexts.
pub const DECISION_SLOTS: usize = 4;
/// Most recent owner source message ids remembered for idempotent ingest.
pub const INGESTED_IDS_KEPT: usize = 2048;
/// Session `context` limits of the engine (`rpc_input_validation.rs`).
pub const CONTEXT_MAX_KEYS: usize = 32;
pub const CONTEXT_MAX_VALUE_BYTES: usize = 16 * 1024;
pub const CONTEXT_MAX_TOTAL_BYTES: usize = 32 * 1024;

/// Operator configuration, read from the hub environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MhcProfileConfig {
    pub binary: String,
    /// Provider/model of conversation sessions (the owner's own conversations). Never changed
    /// at runtime; `None` leaves the engine default.
    pub conversation_model: Option<(String, String)>,
    /// Provider/model of every other role (owner ingest, decision and convergence) only when
    /// the operator set `FERRYX_HUB_MHC_BACKGROUND_PROVIDER` + `FERRYX_HUB_MHC_BACKGROUND_MODEL`
    /// explicitly. `None` (the default) runs those roles on [`Self::conversation_model`]: owner
    /// decision 2026-12-10, every supervisor role runs on the high-capability model. Never
    /// changed at runtime.
    pub background_model: Option<(String, String)>,
    pub thinking_level: Option<String>,
    /// Tool names withheld from every supervisor session, [`DEFAULT_EFFECT_TOOLS`] included.
    pub effect_tools: Vec<String>,
    /// How long the lead may be idle (no turn, dialog, waking message, open question or open
    /// lane) before the hub ends the engine and keeps only its sessions. [`LEAD_IDLE_SLEEP`] in
    /// production; `None` disables the sleep and arms no timer at all.
    pub idle_sleep: Option<Duration>,
    pub timeouts: MhcTimeouts,
}

/// Bounded deadlines of the engine client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MhcTimeouts {
    /// One command and its response.
    pub request: Duration,
    /// One prompt until `agent_settled`.
    pub turn: Duration,
    /// Waiting for an aborted turn to settle before its context is reused.
    pub drain: Duration,
    /// Longest accepted JSONL line from the engine.
    pub max_line_bytes: usize,
}

impl Default for MhcTimeouts {
    fn default() -> Self {
        Self {
            request: Duration::from_secs(30),
            turn: Duration::from_secs(600),
            drain: Duration::from_secs(30),
            max_line_bytes: 8 * 1024 * 1024,
        }
    }
}

impl Default for MhcProfileConfig {
    fn default() -> Self {
        Self {
            binary: DEFAULT_MHC_BIN.to_owned(),
            conversation_model: None,
            background_model: None,
            thinking_level: None,
            effect_tools: DEFAULT_EFFECT_TOOLS
                .iter()
                .map(|tool| (*tool).to_owned())
                .collect(),
            idle_sleep: Some(LEAD_IDLE_SLEEP),
            timeouts: MhcTimeouts::default(),
        }
    }
}

/// `key` from this process's environment, else from the hub env file entries `shared`.
fn env_text(key: &str, shared: &BTreeMap<String, String>) -> Option<String> {
    std::env::var(key)
        .ok()
        .or_else(|| shared.get(key).cloned())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// `provider/model` split at the first `/`; `None` when either side is empty.
fn split_model(value: &str) -> Option<(String, String)> {
    let (provider, model) = value.trim().split_once('/')?;
    let (provider, model) = (provider.trim(), model.trim());
    (!provider.is_empty() && !model.is_empty()).then(|| (provider.to_owned(), model.to_owned()))
}

/// The explicit `provider_key` + `model_key` pair. Both or neither: a half-set pair is ignored
/// with a warning.
fn explicit_pair(
    provider_key: &str,
    model_key: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<(String, String)> {
    match (lookup(provider_key), lookup(model_key)) {
        (Some(provider), Some(model)) => Some((provider, model)),
        (None, None) => None,
        _ => {
            tracing::warn!(
                "{provider_key} and {model_key} must be set together; the pair was ignored"
            );
            None
        }
    }
}

/// `key` (`provider/model`) from `lookup`; a value without both parts is ignored with a
/// warning.
fn split_route(key: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Option<(String, String)> {
    let value = lookup(key)?;
    let route = split_model(&value);
    if route.is_none() {
        tracing::warn!(value = %value, "{key} is not provider/model; the supervisor engine ignored it");
    }
    route
}

/// 1/true/yes/on, any case, surrounding whitespace ignored.
fn is_on(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// 0/false/no/off, any case, surrounding whitespace ignored.
fn is_off(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// A tool name the engine accepts in `tools_exclude` (`^[A-Za-z0-9_.-]{1,64}$`).
pub fn is_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

impl MhcProfileConfig {
    /// True when the shared hub env (the hub env file entries) turns the engine on
    /// (1/true/yes/on).
    pub fn enabled_in(shared: &BTreeMap<String, String>) -> bool {
        shared.get(ENABLE_KEY).is_some_and(|value| is_on(value))
    }

    /// [`Self::from_env_in`] over the hub env file entries as they are on disk now (re-read on
    /// every call, so a hub generation restarted after the file changed sees the change) and
    /// this process's [`ENABLE_KEY`].
    pub fn from_env() -> Option<Self> {
        let process = std::env::var(ENABLE_KEY).ok();
        Self::from_env_in(&crate::hub_env::read_file_env(), process.as_deref())
    }

    /// `None` unless [`ENABLE_KEY`] in the shared hub env file entries (`shared`) turns the
    /// engine on, so every hub process agrees on whether the supervisor is mhc. An explicit
    /// disable (0/false/no/off) in this process's environment (`process`) wins over the file
    /// and keeps this process from launching the engine; the shared file still names mhc, so
    /// its judge holds as `MHC_NOT_RUNNING` instead of switching to another model. A process
    /// value never turns the engine on. `FERRYX_HUB_MHC_BIN`, the per-role models of
    /// [`Self::route_models`], `FERRYX_HUB_MHC_THINKING` and `FERRYX_HUB_MHC_EFFECT_TOOLS`
    /// (extra comma-separated names)
    /// refine it for the owning daemon (this process's environment first, then `shared`).
    /// Without `FERRYX_HUB_MHC_BIN` the engine is the mhc bundled next to the running
    /// executable, else the one hub setup installed, else bare `mhc` on the hub child PATH
    /// ([`crate::meta::supervisor::resolve_mhc_bin`]); a bare `mhc` is resolved again at every
    /// launch ([`crate::meta::supervisor::current_mhc_bin`]).
    pub fn from_env_in(shared: &BTreeMap<String, String>, process: Option<&str>) -> Option<Self> {
        let process_off = process.is_some_and(is_off);
        if !Self::enabled_in(shared) {
            if process.is_some_and(|value| !value.trim().is_empty() && !is_off(value)) {
                tracing::warn!(
                    "FERRYX_HUB_MHC_SUPERVISOR turns the engine on from the hub env file only; the process environment value was ignored"
                );
            }
            return None;
        }
        if process_off {
            tracing::warn!(
                "FERRYX_HUB_MHC_SUPERVISOR in the process environment disables the engine the hub env file turns on; supervisor decisions hold as MHC_NOT_RUNNING"
            );
            return None;
        }
        let mut config = Self {
            binary: crate::meta::supervisor::resolve_mhc_bin(
                env_text("FERRYX_HUB_MHC_BIN", shared),
                std::env::current_exe().ok().as_deref(),
                crate::meta::supervisor::installed_mhc_dir().as_deref(),
            ),
            ..Self::default()
        };
        config.route_models(&|key: &str| env_text(key, shared));
        config.thinking_level = env_text("FERRYX_HUB_MHC_THINKING", shared);
        if let Some(extra) = env_text("FERRYX_HUB_MHC_EFFECT_TOOLS", shared) {
            config.add_effect_tools(&extra);
        }
        Some(config)
    }

    /// Resolves the model of each role from `lookup` (trimmed, non-empty values). Every role
    /// runs on the conversation model by default: `FERRYX_HUB_MHC_PROVIDER` +
    /// `FERRYX_HUB_MHC_MODEL`, else `OMON_DEFAULT_MODEL` (owner decision 2026-12-10; the
    /// small background model failed every decision turn on 2026-12-09 while the conversation
    /// model worked). Owner ingest, decision and convergence move to a separate model only
    /// when `FERRYX_HUB_MHC_BACKGROUND_PROVIDER` + `FERRYX_HUB_MHC_BACKGROUND_MODEL` are both
    /// set; it is never derived from `OMON_BACKGROUND_MODEL` or `OMON_MODEL_SMALL`, which keep
    /// governing only cron and other hub-started turns ([`crate::model_policy`]). Each explicit
    /// pair is both or neither: a half-set pair is ignored with a warning. With no model at
    /// all, every role runs on the engine default.
    pub fn route_models(&mut self, lookup: &dyn Fn(&str) -> Option<String>) {
        self.conversation_model =
            explicit_pair("FERRYX_HUB_MHC_PROVIDER", "FERRYX_HUB_MHC_MODEL", lookup)
                .or_else(|| split_route("OMON_DEFAULT_MODEL", lookup));
        self.background_model = explicit_pair(
            "FERRYX_HUB_MHC_BACKGROUND_PROVIDER",
            "FERRYX_HUB_MHC_BACKGROUND_MODEL",
            lookup,
        );
    }

    /// Adds valid comma-separated tool names; the defaults are never removed.
    pub fn add_effect_tools(&mut self, extra: &str) {
        for name in extra
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if !is_tool_name(name) {
                tracing::warn!(tool = %name, "ignored an invalid supervisor effect tool name");
                continue;
            }
            if !self.effect_tools.iter().any(|existing| existing == name) {
                self.effect_tools.push(name.to_owned());
            }
        }
    }
}

/// A conversation scope: the project and channel binding the hub resolved for the session.
/// It is derived by the hub, never from model or transcript text.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationScope {
    pub project_id: Option<String>,
    /// Provider, workspace, account and channel/thread of the binding, as one stable key.
    pub channel_key: String,
}

impl ConversationScope {
    /// Stable opaque key of the scope; the raw channel identifiers never reach the engine.
    pub fn key(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(self.project_id.as_deref().unwrap_or("").as_bytes());
        digest.update([0u8]);
        digest.update(self.channel_key.as_bytes());
        let hash = digest.finalize();
        hash.iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// What a supervisor session is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRole {
    /// The one serialized session that learns from authenticated owner-authored text.
    OwnerIngest,
    /// A retained per-scope conversation; memory writes denied, typed work tools allowed.
    Conversation(ConversationScope),
    /// One of the bounded decision slots; memory writes denied, no effect tools.
    Decision(usize),
    /// A fresh one-shot decision context for a convergence check.
    Convergence,
}

/// The resolved session policy of one role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleSpec {
    /// Durable key in the session store (`owner-ingest`, `decision-0`, `conversation-<hash>`).
    pub key: String,
    pub role: &'static str,
    /// Host-supplied session context: the only source of the session's policy.
    pub context: BTreeMap<String, String>,
    /// Resumed across restarts under a persisted identity.
    pub durable: bool,
    /// Owner cancellation reaches it.
    pub cancellable: bool,
    /// Provider/model the role's sessions open with and its answers must come from
    /// ([`MhcProfile::model_for`]); `None` is the engine default.
    pub model: Option<(String, String)>,
}

/// Paths and policy of the owned engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MhcProfile {
    state_dir: PathBuf,
    cwd: PathBuf,
    pub config: MhcProfileConfig,
}

impl MhcProfile {
    /// Profile under the hub data directory. A relative data directory is resolved against the
    /// current directory once, here; everything after uses the absolute result.
    pub fn new(data_dir: &Path, config: MhcProfileConfig) -> Self {
        let parent = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::resolve(data_dir, &parent, config)
    }

    /// [`Self::new`] with the parent directory given explicitly.
    pub fn resolve(data_dir: &Path, parent_cwd: &Path, config: MhcProfileConfig) -> Self {
        let state_dir = if data_dir.is_absolute() {
            data_dir.to_path_buf()
        } else {
            parent_cwd.join(data_dir)
        };
        Self {
            cwd: state_dir.join(PROFILE_DIRNAME),
            state_dir,
            config,
        }
    }

    /// The engine's working directory, `<data>/mhc-supervisor`.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn sessions_path(&self) -> PathBuf {
        self.state_dir.join("mhc-supervisor-sessions.json")
    }

    pub fn pid_path(&self) -> PathBuf {
        self.state_dir.join("mhc-supervisor.pid")
    }

    pub fn log_path(&self) -> PathBuf {
        self.state_dir.join("mhc-supervisor.log")
    }

    /// `<data>/mhc-supervisor.lock`, the cross-process engine ownership lock.
    pub fn lock_path(&self) -> PathBuf {
        self.state_dir.join(LOCK_FILENAME)
    }

    /// Takes the exclusive OS lock on [`Self::lock_path`] without waiting. `Ok(None)` while
    /// another holder (any process, or another handle in this one) owns it.
    pub fn try_lock(&self) -> std::io::Result<Option<ProfileLock>> {
        std::fs::create_dir_all(&self.state_dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.lock_path())?;
        match file.try_lock() {
            Ok(()) => Ok(Some(ProfileLock { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }

    /// Profile-local omo config that pins the native memory identity.
    pub fn memory_config_path(&self) -> PathBuf {
        self.cwd.join(".omo").join("omo.jsonc")
    }

    pub fn launch_args(&self) -> Vec<String> {
        LAUNCH_ARGS.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// Environment the engine is launched with on top of the hub child environment: the client
    /// capabilities of this transport and the exit timers the hub, not the engine, owns.
    pub fn launch_env(&self) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = CLIENT_CAPABILITIES_ENV
            .iter()
            .map(|name| ((*name).to_owned(), CLIENT_CAPABILITIES.join(",")))
            .collect();
        env.extend(
            HOST_LIFECYCLE_ENV
                .iter()
                .map(|name| ((*name).to_owned(), HUB_OWNED_EXIT_MS.to_string())),
        );
        env
    }

    /// Required capabilities the engine did not advertise, in [`REQUIRED_CAPABILITIES`] order.
    pub fn missing_capabilities(&self, advertised: &[String]) -> Vec<String> {
        REQUIRED_CAPABILITIES
            .iter()
            .filter(|required| !advertised.iter().any(|name| name == *required))
            .map(|required| (*required).to_owned())
            .collect()
    }

    /// Capabilities beyond [`REQUIRED_CAPABILITIES`] that the role of `spec` needs and
    /// `advertised` lacks: the owner-ingest session needs [`EFFECT_TOOLS_DENY_CAPABILITY`].
    pub fn missing_role_capabilities(&self, spec: &RoleSpec, advertised: &[String]) -> Vec<String> {
        let needed: &[&str] = if spec.role == "owner_ingest" {
            &[EFFECT_TOOLS_DENY_CAPABILITY]
        } else {
            &[]
        };
        needed
            .iter()
            .filter(|needed| !advertised.iter().any(|name| name == *needed))
            .map(|needed| (*needed).to_owned())
            .collect()
    }

    /// `<profile>/AGENTS.md`: the hub's supervisor contract, read into every session's system
    /// prompt by the engine.
    pub fn instructions_path(&self) -> PathBuf {
        self.cwd.join("AGENTS.md")
    }

    /// Creates the profile directory (owner-only on unix), the profile-local memory identity
    /// config and the instructions the engine loads from its working directory. Nothing outside
    /// `<data>` is written.
    pub fn prepare(&self) -> Result<()> {
        std::fs::create_dir_all(&self.cwd)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.cwd, std::fs::Permissions::from_mode(0o700))?;
        }
        let path = self.memory_config_path();
        let wanted = memory_identity_config();
        if std::fs::read_to_string(&path).ok().as_deref() != Some(wanted.as_str()) {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, wanted)?;
        }
        // The contract every engine can follow; the handshake adds what the launched engine's
        // capabilities allow ([`Self::write_instructions`]) before any session opens.
        self.write_instructions(&[])
    }

    /// Writes the contract for an engine advertising `advertised` ([`engine_contract`]).
    /// Rewritten whenever it changes, so a hub upgrade or a different engine reaches sessions
    /// opened out of this profile directory afterwards.
    pub fn write_instructions(&self, advertised: &[String]) -> Result<()> {
        let wanted = engine_contract(advertised);
        let instructions = self.instructions_path();
        if std::fs::read_to_string(&instructions).ok().as_deref() != Some(wanted.as_str()) {
            std::fs::write(&instructions, wanted)?;
        }
        Ok(())
    }

    /// Owner-only append log for the engine's stderr, rotated past 10 MiB.
    pub fn open_log(&self) -> Option<std::fs::File> {
        let path = self.log_path();
        std::fs::create_dir_all(&self.state_dir).ok()?;
        if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 10 * 1024 * 1024) {
            let _ = std::fs::rename(&path, path.with_extension("log.1"));
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            options.mode(0o600);
            let file = options.open(&path).ok()?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .ok()?;
            Some(file)
        }
        #[cfg(not(unix))]
        {
            options.open(&path).ok()
        }
    }

    /// Records the owned child as `<pid> <hub pid>`.
    pub fn record_pid(&self, pid: u32) -> Result<()> {
        std::fs::create_dir_all(&self.state_dir)?;
        std::fs::write(self.pid_path(), format!("{pid} {}", std::process::id()))?;
        Ok(())
    }

    /// Reads and parses `<mhc_pid> <owner_pid>` from [`Self::pid_path`].
    pub fn read_pid_record(&self) -> Option<PidRecord> {
        let text = std::fs::read_to_string(self.pid_path()).ok()?;
        parse_pid_record(&text)
    }

    /// The recorded owned child, when the record belongs to this hub process.
    pub fn owned_pid(&self) -> Option<u32> {
        let record = self.read_pid_record()?;
        (record.owner_pid == std::process::id()).then_some(record.mhc_pid)
    }

    pub fn forget_pid(&self, pid: u32) {
        if self.owned_pid() == Some(pid) {
            let _ = std::fs::remove_file(self.pid_path());
        }
    }

    /// Must be called under the exclusive profile lock before launching a replacement `mhc`.
    /// If `pid_path()` records an `mhc` whose owning hub PID is no longer alive and the recorded
    /// `mhc` PID is still a live `mhc` process (not a recycled PID), terminates its process group
    /// and clears the stale PID file.
    pub fn reap_stale_pid(&self) {
        #[cfg(unix)]
        {
            let Some(record) = self.read_pid_record() else {
                return;
            };
            let current_pid = std::process::id();
            if record.owner_pid == current_pid {
                return;
            }
            let owner_alive = process_alive(record.owner_pid);
            let mhc_alive = !owner_alive && process_alive(record.mhc_pid);
            let mhc_cmdline = mhc_alive.then(|| process_cmdline(record.mhc_pid)).flatten();
            match decide_stale_pid(
                record,
                current_pid,
                owner_alive,
                mhc_alive,
                mhc_cmdline.as_deref(),
            ) {
                StalePidAction::Reap(mhc_pid) => {
                    tracing::warn!(
                        mhc_pid,
                        dead_owner_pid = record.owner_pid,
                        "reaping orphaned mhc supervisor process from dead hub owner"
                    );
                    terminate_process_group(mhc_pid);
                    let _ = std::fs::remove_file(self.pid_path());
                }
                StalePidAction::Ignore(_) => {
                    if !owner_alive {
                        let _ = std::fs::remove_file(self.pid_path());
                    }
                }
            }
        }
    }

    /// The provider/model a role runs on: conversations on the owner's conversation model;
    /// every other role on the explicitly configured background model, else on the same
    /// conversation model ([`MhcProfileConfig::route_models`]).
    pub fn model_for(&self, role: &SessionRole) -> Option<(String, String)> {
        match role {
            SessionRole::Conversation(_) => self.config.conversation_model.clone(),
            SessionRole::OwnerIngest | SessionRole::Decision(_) | SessionRole::Convergence => self
                .config
                .background_model
                .clone()
                .or_else(|| self.config.conversation_model.clone()),
        }
    }

    fn effect_tools(&self) -> String {
        self.config.effect_tools.join(",")
    }

    /// The session policy of a role. The owner-ingest session learns (memory writes allowed)
    /// but asks the engine to withhold the whole effect set ([`EFFECT_TOOLS_DENY_CAPABILITY`]).
    pub fn role_spec(&self, role: &SessionRole) -> RoleSpec {
        let mut context = BTreeMap::new();
        let (key, name, durable, cancellable) = match role {
            SessionRole::OwnerIngest => {
                context.insert("tools_exclude".to_owned(), self.effect_tools());
                context.insert(EFFECT_TOOLS_CONTEXT_KEY.to_owned(), "deny".to_owned());
                ("owner-ingest".to_owned(), "owner_ingest", true, false)
            }
            SessionRole::Conversation(scope) => {
                let scope_key = scope.key();
                let hub_events = scope.project_id.is_none()
                    && scope.channel_key == crate::supervisor::system_work::SYSTEM_CHANNEL;
                let system_tools: &[&str] = if hub_events {
                    &SYSTEM_CONVERSATION_EXCLUDED_TOOLS
                } else {
                    &[]
                };
                let tools = std::iter::once(self.effect_tools())
                    .chain(
                        CONVERSATION_EXCLUDED_TOOLS
                            .iter()
                            .map(|tool| (*tool).to_owned()),
                    )
                    .chain(system_tools.iter().map(|tool| (*tool).to_owned()))
                    .collect::<Vec<_>>()
                    .join(",");
                context.insert("tools_exclude".to_owned(), tools);
                context.insert("memory_write".to_owned(), "deny".to_owned());
                context.insert("supervisor_tools".to_owned(), "work".to_owned());
                context.insert("ferryx_scope".to_owned(), scope_key.clone());
                (
                    format!("conversation-{scope_key}"),
                    "conversation",
                    true,
                    false,
                )
            }
            SessionRole::Decision(slot) => {
                let tools = std::iter::once(self.effect_tools())
                    .chain(
                        DECISION_EXCLUDED_TOOLS
                            .iter()
                            .map(|tool| (*tool).to_owned()),
                    )
                    .collect::<Vec<_>>()
                    .join(",");
                context.insert("tools_exclude".to_owned(), tools);
                context.insert("memory_write".to_owned(), "deny".to_owned());
                (format!("decision-{slot}"), "decision", true, true)
            }
            SessionRole::Convergence => {
                context.insert("tools_exclude".to_owned(), self.effect_tools());
                context.insert("memory_write".to_owned(), "deny".to_owned());
                ("convergence".to_owned(), "convergence", false, true)
            }
        };
        context.insert("ferryx_role".to_owned(), name.to_owned());
        RoleSpec {
            key,
            role: name,
            context,
            durable,
            cancellable,
            model: self.model_for(role),
        }
    }

    /// `open_session` for a role. The engine's mixed wire casing is kept: `retain_on_disconnect`
    /// and `auto_title` are snake_case, the rest camelCase.
    pub fn open_session_command(
        &self,
        spec: &RoleSpec,
        durable_session_id: &str,
        session_path: Option<&str>,
    ) -> Value {
        let mut command = json!({
            "type": "open_session",
            "cwd": self.cwd.to_string_lossy(),
            "auto_title": false,
            "retain_on_disconnect": false,
            "durableSessionId": durable_session_id,
            "context": spec.context,
        });
        if let Some(path) = session_path {
            command["sessionPath"] = json!(path);
        }
        if let Some((provider, model)) = &spec.model {
            command["provider"] = json!(provider);
            command["modelId"] = json!(model);
        }
        if let Some(level) = &self.config.thinking_level {
            command["thinkingLevel"] = json!(level);
        }
        command
    }
}

/// Parsed `<mhc_pid> <owner_pid>` record from [`MhcProfile::pid_path`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PidRecord {
    pub mhc_pid: u32,
    pub owner_pid: u32,
}

/// Decision for a recorded `mhc` PID left by a previous hub process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StalePidAction {
    /// Terminate the stale `mhc` process group before launching a replacement.
    Reap(u32),
    /// Leave the PID untouched (same owner, live owner, exited child, or recycled PID).
    Ignore(&'static str),
}

/// Parses `<mhc_pid> <owner_pid>` from a PID file; rejects malformed or zero entries.
pub fn parse_pid_record(text: &str) -> Option<PidRecord> {
    let mut parts = text.split_whitespace();
    let mhc_pid: u32 = parts.next()?.parse().ok()?;
    let owner_pid: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || mhc_pid == 0 || owner_pid == 0 {
        return None;
    }
    Some(PidRecord { mhc_pid, owner_pid })
}

fn is_mhc_exe(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return false;
    }
    let name = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    name == DEFAULT_MHC_BIN || name.eq_ignore_ascii_case("mhc.exe")
}

/// True when a process command line (NUL-delimited from `/proc/<pid>/cmdline` or space-delimited
/// from `ps -o command=`) identifies an `mhc` binary rather than a recycled unrelated process.
pub fn is_mhc_cmdline(cmdline: &str) -> bool {
    let trimmed = cmdline.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('\0') {
        return trimmed.split('\0').next().is_some_and(is_mhc_exe);
    }
    if trimmed.split_whitespace().next().is_some_and(is_mhc_exe) {
        return true;
    }
    if let Some((head, _)) = trimmed.split_once(" --mode ") {
        if is_mhc_exe(head) {
            return true;
        }
    }
    false
}

/// Pure decision for whether a recorded `mhc` PID should be reaped as an orphan.
pub fn decide_stale_pid(
    record: PidRecord,
    current_pid: u32,
    owner_alive: bool,
    mhc_alive: bool,
    mhc_cmdline: Option<&str>,
) -> StalePidAction {
    if record.owner_pid == current_pid {
        return StalePidAction::Ignore("same owner");
    }
    if owner_alive {
        return StalePidAction::Ignore("owner alive");
    }
    if !mhc_alive {
        return StalePidAction::Ignore("mhc already exited");
    }
    match mhc_cmdline {
        Some(cmdline) if is_mhc_cmdline(cmdline) => StalePidAction::Reap(record.mhc_pid),
        _ => StalePidAction::Ignore("pid recycled or not mhc"),
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 probes existence without delivering a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(target_os = "linux")]
fn process_cmdline(pid: u32) -> Option<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn process_cmdline(pid: u32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

#[cfg(unix)]
fn terminate_process_group(pid: u32) {
    let Ok(pgid) = i32::try_from(pid) else {
        return;
    };
    if pgid <= 0 {
        return;
    }
    // SAFETY: positive pgid negated targets only that process group; fallback to direct PID
    // only on ESRCH (e.g. an orphan launched by an older hub without process_group(0)).
    unsafe {
        let rc = libc::kill(-pgid, libc::SIGKILL);
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            libc::kill(pgid, libc::SIGKILL);
        }
    }
}

/// The exclusive engine ownership lock; released when dropped.
#[derive(Debug)]
pub struct ProfileLock {
    _file: std::fs::File,
}

/// True while some holder owns `<state_dir>/mhc-supervisor.lock`: a live engine owner exists.
/// A missing or free lock file is false. The probe takes the lock only for an instant.
pub fn profile_lock_held(state_dir: &Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(state_dir.join(LOCK_FILENAME))
    else {
        return false;
    };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// `{"memory":{"agent":"ferryx-supervisor"}}`: the omo memory component resolves the native
/// identity from this explicit value, so it is the same from any parent directory.
pub fn memory_identity_config() -> String {
    format!(
        "{}\n",
        json!({"memory": {"agent": crate::supervisor::MEMORY_NAME}})
    )
}

/// Engine session `context` limits: key shape, count and sizes.
pub fn context_error(context: &BTreeMap<String, String>) -> Option<String> {
    if context.len() > CONTEXT_MAX_KEYS {
        return Some(format!("context has more than {CONTEXT_MAX_KEYS} keys"));
    }
    let mut total = 0usize;
    for (key, value) in context {
        let mut chars = key.chars();
        let shaped = chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !shaped {
            return Some(format!("context key {key:?} is not ^[a-z][a-z0-9_]*$"));
        }
        if value.len() > CONTEXT_MAX_VALUE_BYTES {
            return Some(format!(
                "context value of {key} exceeds {CONTEXT_MAX_VALUE_BYTES} bytes"
            ));
        }
        total += key.len() + value.len();
    }
    (total > CONTEXT_MAX_TOTAL_BYTES)
        .then(|| format!("context exceeds {CONTEXT_MAX_TOTAL_BYTES} bytes"))
}

/// One persisted session identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedSession {
    pub durable_session_id: String,
    pub session_file: Option<String>,
    pub role: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionStoreFile {
    version: u32,
    #[serde(default)]
    sessions: BTreeMap<String, PersistedSession>,
    #[serde(default)]
    ingested: Vec<String>,
}

/// Durable session identities by role key, plus ingested owner source ids.
#[derive(Debug, Clone)]
pub struct SessionStore {
    path: PathBuf,
    file: SessionStoreFile,
}

impl SessionStore {
    /// Loads the store. A missing file is empty; an unreadable one is set aside as
    /// `.corrupt` (never silently overwritten) and the store starts empty. Entries whose id is
    /// not a UUID or whose session file is not absolute are dropped.
    pub fn load(path: PathBuf) -> Self {
        let file = match std::fs::read_to_string(&path) {
            Err(_) => SessionStoreFile::default(),
            Ok(text) => match serde_json::from_str::<SessionStoreFile>(&text) {
                Ok(mut file) => {
                    file.sessions.retain(|_, session| {
                        uuid::Uuid::parse_str(&session.durable_session_id).is_ok()
                            && session
                                .session_file
                                .as_deref()
                                .is_none_or(|file| Path::new(file).is_absolute())
                    });
                    file
                }
                Err(error) => {
                    tracing::warn!(%error, path = %path.display(), "mhc supervisor session store is unreadable; it was set aside");
                    let _ = std::fs::rename(&path, path.with_extension("json.corrupt"));
                    SessionStoreFile::default()
                }
            },
        };
        Self { path, file }
    }

    pub fn get(&self, key: &str) -> Option<&PersistedSession> {
        self.file.sessions.get(key)
    }

    /// Every persisted role binding, by role key.
    pub fn sessions(&self) -> &BTreeMap<String, PersistedSession> {
        &self.file.sessions
    }

    /// Re-reads the store from disk: another supervisor process may have written it while it
    /// owned the profile.
    pub fn reload(&mut self) {
        *self = Self::load(self.path.clone());
    }

    /// The role key persisted under `durable_session_id`.
    pub fn key_of(&self, durable_session_id: &str) -> Option<&str> {
        self.file
            .sessions
            .iter()
            .find(|(_, session)| session.durable_session_id == durable_session_id)
            .map(|(key, _)| key.as_str())
    }

    pub fn set(&mut self, key: &str, session: PersistedSession) -> Result<()> {
        if self.file.sessions.get(key) == Some(&session) {
            return Ok(());
        }
        self.file.sessions.insert(key.to_owned(), session);
        self.save()
    }

    /// Drops a role binding and persists the drop, so the role's next open starts a fresh
    /// durable identity with no session file to resume.
    pub fn remove(&mut self, key: &str) -> Result<bool> {
        if self.file.sessions.remove(key).is_none() {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    pub fn was_ingested(&self, source_id: &str) -> bool {
        self.file.ingested.iter().any(|id| id == source_id)
    }

    pub fn note_ingested(&mut self, source_id: &str) -> Result<()> {
        if self.was_ingested(source_id) {
            return Ok(());
        }
        self.file.ingested.push(source_id.to_owned());
        let excess = self.file.ingested.len().saturating_sub(INGESTED_IDS_KEPT);
        if excess > 0 {
            self.file.ingested = self.file.ingested.split_off(excess);
        }
        self.save()
    }

    /// Writes through a uniquely named temporary file and a rename, owner-only on unix, so two
    /// writers never share a temporary file.
    fn save(&mut self) -> Result<()> {
        self.file.version = 1;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(&self.file)
            .map_err(|error| crate::error::HubError::message(error.to_string()))?;
        let temp = self.path.with_extension(format!(
            "json.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&temp, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(error) =
                std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
            {
                let _ = std::fs::remove_file(&temp);
                return Err(error.into());
            }
        }
        if let Err(error) = std::fs::rename(&temp, &self.path) {
            let _ = std::fs::remove_file(&temp);
            return Err(error.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("ferryx-mhc-profile-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn routed(entries: &[(&str, &str)]) -> MhcProfileConfig {
        let env: BTreeMap<String, String> = entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        let mut config = MhcProfileConfig::default();
        config.route_models(&|key: &str| {
            env.get(key)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        });
        config
    }

    fn pair(provider: &str, model: &str) -> Option<(String, String)> {
        Some((provider.to_owned(), model.to_owned()))
    }

    fn scope() -> SessionRole {
        SessionRole::Conversation(ConversationScope {
            project_id: None,
            channel_key: "app:owner".to_owned(),
        })
    }

    const BACKGROUND_ROLES: [SessionRole; 3] = [
        SessionRole::OwnerIngest,
        SessionRole::Decision(0),
        SessionRole::Convergence,
    ];

    const OWNER_ENV: [(&str, &str); 2] = [
        ("OMON_DEFAULT_MODEL", "mahoquot/claude-opus-5-5"),
        ("OMON_BACKGROUND_MODEL", "mahoquot/gpt-6-luna"),
    ];

    fn profile(config: MhcProfileConfig) -> MhcProfile {
        MhcProfile::resolve(Path::new("/data"), Path::new("/parent"), config)
    }

    /// Owner 2026-12-09: the system (hub-event) conversation also drops the engine-native goal
    /// and browser tools; the app conversation keeps its policy unchanged.
    #[test]
    fn the_system_conversation_excludes_the_engine_goal_and_browser_tools_and_the_app_does_not() {
        let profile = profile(MhcProfileConfig::default());
        let excluded = |channel: &str| {
            let spec = profile.role_spec(&SessionRole::Conversation(ConversationScope {
                project_id: None,
                channel_key: channel.to_owned(),
            }));
            spec.context["tools_exclude"].clone()
        };
        assert_eq!(
            excluded(crate::supervisor::system_work::SYSTEM_CHANNEL),
            "bash,edit,write,ask_user_question,create_goal,update_goal,omo_browser_bridge"
        );
        assert_eq!(excluded("app"), "bash,edit,write,ask_user_question");
        // A project-scoped "system" channel is not the hub's conversation.
        let project = profile.role_spec(&SessionRole::Conversation(ConversationScope {
            project_id: Some("p-1".into()),
            channel_key: crate::supervisor::system_work::SYSTEM_CHANNEL.into(),
        }));
        assert_eq!(
            project.context["tools_exclude"],
            "bash,edit,write,ask_user_question"
        );
        let system = profile.role_spec(&SessionRole::Conversation(
            crate::supervisor::system_work::system_scope(),
        ));
        assert_eq!(system.context["memory_write"], "deny");
    }

    #[test]
    fn the_conversation_runs_on_the_owner_default_model_without_explicit_settings() {
        let profile = profile(routed(&OWNER_ENV));
        assert_eq!(
            profile.model_for(&scope()),
            pair("mahoquot", "claude-opus-5-5")
        );
        // Split at the first '/': the model id keeps any further slashes.
        let nested = routed(&[("OMON_DEFAULT_MODEL", " router/vendor/model-x ")]);
        assert_eq!(nested.conversation_model, pair("router", "vendor/model-x"));
    }

    /// Owner decision 2026-12-10: `OMON_BACKGROUND_MODEL` (and `OMON_MODEL_SMALL`) never pick
    /// a supervisor role's model; every role runs on the conversation model unless the
    /// background pair is set explicitly.
    #[test]
    fn every_role_runs_on_the_conversation_model_by_default() {
        let mut env = OWNER_ENV.to_vec();
        env.push(("OMON_MODEL_SMALL", "mahoquot/gpt-6-luna"));
        let config = routed(&env);
        assert_eq!(config.background_model, None);
        let profile = profile(config);
        for role in &BACKGROUND_ROLES {
            assert_eq!(
                profile.model_for(role),
                pair("mahoquot", "claude-opus-5-5"),
                "{role:?}"
            );
            let spec = profile.role_spec(role);
            assert_eq!(spec.model, pair("mahoquot", "claude-opus-5-5"), "{role:?}");
            let command = profile.open_session_command(&spec, "id", None);
            assert_eq!(command["provider"], json!("mahoquot"), "{role:?}");
            assert_eq!(command["modelId"], json!("claude-opus-5-5"), "{role:?}");
        }
        let command = profile.open_session_command(&profile.role_spec(&scope()), "id", None);
        assert_eq!(command["provider"], json!("mahoquot"));
        assert_eq!(command["modelId"], json!("claude-opus-5-5"));
    }

    #[test]
    fn explicit_settings_override_the_owner_models_per_role() {
        let mut env = OWNER_ENV.to_vec();
        env.extend([
            ("FERRYX_HUB_MHC_BACKGROUND_PROVIDER", "judge"),
            ("FERRYX_HUB_MHC_BACKGROUND_MODEL", "small"),
        ]);
        let config = routed(&env);
        assert_eq!(config.background_model, pair("judge", "small"));
        assert_eq!(
            config.conversation_model,
            pair("mahoquot", "claude-opus-5-5")
        );
        let explicit = profile(config.clone());
        for role in &BACKGROUND_ROLES {
            assert_eq!(explicit.model_for(role), pair("judge", "small"), "{role:?}");
        }
        assert_eq!(
            explicit.model_for(&scope()),
            pair("mahoquot", "claude-opus-5-5")
        );

        env.extend([
            ("FERRYX_HUB_MHC_PROVIDER", "owner"),
            ("FERRYX_HUB_MHC_MODEL", "large"),
        ]);
        let config = routed(&env);
        assert_eq!(config.conversation_model, pair("owner", "large"));
        assert_eq!(config.background_model, pair("judge", "small"));
    }

    #[test]
    fn a_half_set_pair_is_ignored_and_the_owner_model_applies() {
        let mut env = OWNER_ENV.to_vec();
        env.extend([
            ("FERRYX_HUB_MHC_BACKGROUND_PROVIDER", "judge"),
            ("FERRYX_HUB_MHC_MODEL", "large"),
        ]);
        let config = routed(&env);
        assert_eq!(config.background_model, None);
        assert_eq!(
            config.conversation_model,
            pair("mahoquot", "claude-opus-5-5")
        );
        let profile = profile(config);
        for role in &BACKGROUND_ROLES {
            assert_eq!(
                profile.model_for(role),
                pair("mahoquot", "claude-opus-5-5"),
                "{role:?}"
            );
        }
    }

    #[test]
    fn without_any_model_setting_every_role_uses_the_engine_default() {
        let config = routed(&[
            ("OMON_BACKGROUND_MODEL", "mahoquot/gpt-6-luna"),
            ("OMON_DEFAULT_MODEL", " "),
        ]);
        assert_eq!(config.conversation_model, None);
        assert_eq!(config.background_model, None);
        let profile = profile(config);
        for role in BACKGROUND_ROLES.iter().cloned().chain([scope()]) {
            let command = profile.open_session_command(&profile.role_spec(&role), "id", None);
            assert!(command.get("provider").is_none() && command.get("modelId").is_none());
        }
    }

    /// The engine reads `<cwd>/AGENTS.md` into the system prompt of every session it opens in
    /// this directory, so that file is the only channel the hub has for teaching the supervisor
    /// tools without an engine release. Proven on a real engine: a sentinel line written there
    /// reached the conversation session's system prompt verbatim
    /// (`context_files.rs` on mhc 2026.11.16).
    #[test]
    fn prepare_writes_the_contract_where_the_engine_reads_instructions() {
        let dir = TempDir::new();
        let profile = MhcProfile::new(dir.path(), routed(&OWNER_ENV));
        profile.prepare().unwrap();
        let path = profile.instructions_path();
        assert_eq!(path, profile.cwd().join("AGENTS.md"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            PROFILE_INSTRUCTIONS
        );
        // The pinned engine can send `correct` and gets the follow-up rule; an older one does not.
        profile.write_instructions(&pinned()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            engine_contract(&pinned())
        );
        profile.write_instructions(&older()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            engine_contract(&older())
        );
        assert_ne!(engine_contract(&pinned()), engine_contract(&older()));
    }

    fn pinned() -> Vec<String> {
        PINNED_ENGINE_CAPABILITIES
            .iter()
            .map(|capability| (*capability).to_owned())
            .collect()
    }

    /// The pinned engine's capabilities without [`WORK_CORRECT_CAPABILITY`]: an engine older
    /// than mhc v2026.12.10.4, which has no tool that sends `correct`.
    fn older() -> Vec<String> {
        pinned()
            .into_iter()
            .filter(|name| name != WORK_CORRECT_CAPABILITY)
            .collect()
    }

    /// The project assistant section teaches the tokens the hub's wake and brief messages and
    /// its record fence carry, in the written AGENTS.md the engine reads.
    #[test]
    fn the_contract_teaches_the_project_assistant_tokens() {
        let dir = TempDir::new();
        let profile = MhcProfile::new(dir.path(), routed(&OWNER_ENV));
        profile.prepare().unwrap();
        let path = profile.instructions_path();
        let written = std::fs::read_to_string(&path).unwrap();
        let header = "## Project assistant";
        let start = written.find(header).expect("section is written");
        let events = written.find("## Hub events").expect("events are written");
        assert!(start > events);
        let rest = &written[start..];
        let end = rest[header.len()..].find("\n## ");
        let section = &rest[..end.map_or(rest.len(), |at| header.len() + at)];
        for token in [
            "[PROJECT_WAKE]",
            "[PROJECT_BRIEF]",
            "ferryx-record",
            "[blocker]",
            "[risk]",
            "[dependency]",
            "[opportunity]",
        ] {
            assert!(section.contains(token), "missing token {token}");
        }
        // The record block teaches the kinds the hub's record store parses, not the finding
        // line tags: a kind the store rejects would make every taught record block invalid.
        let kinds = ["goal", "decision", "blocker", "risk", "note"];
        for kind in kinds {
            assert!(
                crate::supervisor::project_record::Kind::parse(kind).is_ok(),
                "record store must accept taught kind {kind}"
            );
        }
        let kind_list = kinds.join("|");
        assert!(
            section.contains(&kind_list),
            "missing record kind list {kind_list}"
        );
        eprintln!("--- SECTION BEGIN ---\n{section}\n--- SECTION END ---");
        assert!(section.lines().count() < 45, "must be under 45 lines");
    }

    /// The contract teaches the inline check separator admission splits a requirement on.
    #[test]
    fn the_contract_teaches_the_inline_check_separator() {
        assert!(PROFILE_INSTRUCTIONS.contains(crate::lanes::checks::INLINE_CHECK));
    }

    /// The two work tools every engine advertising `supervisor_work_tools` registers are named
    /// in the contract (`maho-cli/src/cli/supervisor_work_tools.rs` `SUPERVISOR_WORK_TOOL_NAMES`).
    #[test]
    fn the_contract_names_the_tools_the_pinned_engine_registers() {
        for tool in ["supervisor_submit_work", "supervisor_work_status"] {
            assert!(
                PROFILE_INSTRUCTIONS.contains(tool),
                "the contract must name {tool}"
            );
        }
    }

    /// The reply rules (plan todo 15): each rule header appears exactly once. The follow-up rule
    /// (the `correct` action and the refusal that calls for it) is there only for an engine
    /// advertising [`WORK_CORRECT_CAPABILITY`], as the pinned engine does; an older engine has
    /// no tool that sends `correct`, so its contract never names one.
    #[test]
    fn the_contract_states_each_reply_rule_once() {
        let base = profile_instructions(&older());
        assert!(!engine_corrects(&older()));
        assert_eq!(base, PROFILE_INSTRUCTIONS);
        assert!(engine_corrects(&pinned()));
        let correcting = profile_instructions(&pinned());
        for header in [
            "## Replies and follow-ups",
            "### After a submit",
            "### Promising an update",
            "### Small lookups",
            "### Nothing to say",
        ] {
            for contract in [&base, &correcting] {
                assert_eq!(
                    contract.matches(header).count(),
                    1,
                    "{header:?} must appear exactly once"
                );
            }
        }
        let follow_up = "### Follow-ups to running work";
        assert_eq!(correcting.matches(follow_up).count(), 1);
        assert!(correcting.find(follow_up) < correcting.find("### Nothing to say"));
        for term in ["one line naming the work", "answer exactly `NO_REPLY`"] {
            assert!(base.contains(term), "the contract must say {term:?}");
        }
        for term in [
            crate::supervisor::admission::SUPERVISOR_GOAL_LIVE,
            "`correct`",
            "`goalId`",
        ] {
            assert!(
                correcting.contains(term),
                "the correcting contract must say {term:?}"
            );
            assert!(
                !base.contains(term),
                "an older engine's contract must not say {term:?}"
            );
        }
        assert!(!base.contains(follow_up));
        assert!(crate::chat::reply::is_explicit_silence("NO_REPLY"));
    }

    /// A handover is recognized by the owner's own words plus the addressed-session trailer, so
    /// the contract has to teach exactly those. Pinned against the hub's own matchers: a phrase
    /// the hub stopped honouring, or a trailer it stopped writing, would leave the model
    /// instructed to submit a request the hub never treats as a handover.
    #[test]
    fn the_contract_teaches_the_phrases_and_trailer_the_hub_matches() {
        for phrase in crate::supervisor::app_work::handover_phrases() {
            assert!(
                PROFILE_INSTRUCTIONS.contains(phrase),
                "the contract must teach the handover phrase {phrase:?}"
            );
        }
        for phrase in crate::supervisor::app_work::ownership_phrases() {
            assert!(
                PROFILE_INSTRUCTIONS.contains(phrase),
                "the contract must teach the ownership phrase {phrase:?}"
            );
        }
        // The trailer is written by `transcript::turn_message`; the contract teaches its shape.
        let trailer = crate::supervisor::transcript::turn_message(
            "take this session",
            &[crate::supervisor::panel_contract::SessionRef::new(
                "local", "s-1",
            )],
        );
        let marker = trailer
            .rfind('[')
            .map(|at| &trailer[at..])
            .and_then(|trail| trail.split_once(" local:s-1").map(|(head, _)| head))
            .expect("the trailer names the addressed session after its opening marker");
        assert!(
            PROFILE_INSTRUCTIONS.contains(marker),
            "the contract must teach the trailer {marker:?}"
        );
    }

    #[test]
    fn stale_pid_parsing_and_decision_logic() {
        assert_eq!(
            parse_pid_record("12345 67890\n"),
            Some(PidRecord {
                mhc_pid: 12345,
                owner_pid: 67890,
            })
        );
        assert_eq!(parse_pid_record(""), None);
        assert_eq!(parse_pid_record("12345"), None);
        assert_eq!(parse_pid_record("0 67890"), None);
        assert_eq!(parse_pid_record("12345 0"), None);
        assert_eq!(parse_pid_record("12345 67890 extra"), None);
        assert_eq!(parse_pid_record("abc 67890"), None);

        assert!(is_mhc_cmdline("mhc"));
        assert!(is_mhc_cmdline(
            "/usr/local/bin/mhc --mode rpc --multi-session"
        ));
        assert!(is_mhc_cmdline(
            "/Applications/Ferryx Dev/mhc --mode rpc --multi-session"
        ));
        assert!(is_mhc_cmdline("/opt/bin/mhc\0--mode\0rpc\0"));
        assert!(is_mhc_cmdline(
            r"C:\Program Files\Ferryx\mhc.exe --mode rpc"
        ));
        assert!(!is_mhc_cmdline(""));
        assert!(!is_mhc_cmdline("/bin/zsh"));
        assert!(!is_mhc_cmdline("python3 /tmp/script.py /path/mhc"));
        assert!(!is_mhc_cmdline("/usr/bin/mhc-helper --mode rpc"));

        let record = PidRecord {
            mhc_pid: 4200,
            owner_pid: 1000,
        };
        assert_eq!(
            decide_stale_pid(record, 1000, false, true, Some("/usr/bin/mhc --mode rpc")),
            StalePidAction::Ignore("same owner")
        );
        assert_eq!(
            decide_stale_pid(record, 2000, true, true, Some("/usr/bin/mhc --mode rpc")),
            StalePidAction::Ignore("owner alive")
        );
        assert_eq!(
            decide_stale_pid(record, 2000, false, false, Some("/usr/bin/mhc --mode rpc")),
            StalePidAction::Ignore("mhc already exited")
        );
        assert_eq!(
            decide_stale_pid(record, 2000, false, true, Some("/bin/sleep 60")),
            StalePidAction::Ignore("pid recycled or not mhc")
        );
        assert_eq!(
            decide_stale_pid(record, 2000, false, true, None),
            StalePidAction::Ignore("pid recycled or not mhc")
        );
        assert_eq!(
            decide_stale_pid(
                record,
                2000,
                false,
                true,
                Some("/opt/bin/mhc --mode rpc --multi-session"),
            ),
            StalePidAction::Reap(4200)
        );
    }
}
