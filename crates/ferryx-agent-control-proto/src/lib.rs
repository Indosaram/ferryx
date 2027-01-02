//! Agent-control wire types: what the daemon, its paired hosts and the clients exchange. The
//! state services that act on them live in `ferryx` (`agent_control`), which re-exports these.

use serde::{Deserialize, Serialize};

use ferryx_remote_chat::types::ReferencePromptAnswer;

pub mod delivery;
pub mod events;
pub mod fence;
pub mod inbox;
pub mod policy;
pub mod result;
pub mod turn_result;

pub use result::{
    classify_exit_without_report, ChildExitContext, ChildResultReport, ChildResultStatus,
    ExitWithoutReportReason, AGENT_CONTROL_CHILD_RESULT_CAPABILITY, MAX_CHILD_RESULT_ARTIFACTS,
    MAX_CHILD_RESULT_ARTIFACT_CHARS, MAX_CHILD_RESULT_ID_CHARS, MAX_CHILD_RESULT_SUMMARY_CHARS,
};
pub use turn_result::{
    CloseRequestAnswer, TurnResult, TurnResultEvent, TurnResultNotice,
    AGENT_CONTROL_CLOSE_REQUEST_CAPABILITY, AGENT_CONTROL_TURN_RESULT_CAPABILITY,
    MAX_TURN_RESULT_MESSAGE_CHARS, MAX_TURN_RESULT_TEXT_CHARS, TURN_RESULT_AGENT_EXITED_CODE,
    TURN_RESULT_PROVIDER_ERROR_CODE, TURN_RESULT_QUOTA_EXCEEDED_CODE,
};

/// Inbox asks and answers (`AskPayload`, `InboxAnswerPayload`, `InboxCancelPayload`).
pub const INBOX_ASK_V1: &str = "inboxAskV1";
/// Session triage state (`TriagePayload`).
pub const SESSION_TRIAGE_V1: &str = "sessionTriageV1";
/// Scheduled and after-turn sends (`ScheduledSendPayload`).
pub const SCHEDULED_SEND_V1: &str = "scheduledSendV1";
/// Resource-pressure workload windows ([`WorkloadWindowAcquireReq`]).
pub const RESOURCE_PRESSURE_V1: &str = "resourcePressureV1";

/// Capability string the daemon advertises in `GetCapabilities` for local agent control.
pub const AGENT_CONTROL_CAPABILITY: &str = "agentControlV1";

/// Capability for relay routes, `wait`/`events`, and control of another host.
///
/// A peer that only advertises [`AGENT_CONTROL_CAPABILITY`] keeps the original local
/// list/read/send/answer/stop contract. Nothing here bumps the daemon protocol version.
pub const AGENT_CONTROL_REMOTE_CAPABILITY: &str = "agentControlRemoteV1";
pub const AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY: &str = "agentControlEpochCursorV1";

/// Capability for [`AgentControlOp::Deliver`]: a send whose reply carries this machine's own
/// causal start receipt. A paired host without it is never sent a supervisor dispatch.
pub const AGENT_CONTROL_RECEIPTS_CAPABILITY: &str = "agentControlReceiptsV1";

/// Capability for [`AgentControlOp::Acknowledge`]: the daemon owns one read state per session.
/// A peer without it is refused `UNSUPPORTED` and never sent the op.
pub const AGENT_CONTROL_ACK_CAPABILITY: &str = "agentControlAckV1";
pub const AGENT_CONTROL_EPISODE_ACK_CAPABILITY: &str = "agentControlEpisodeAckV1";

/// Capability for [`AgentControlOp::Spawn`]: open a new agent pane, optionally as the child of
/// another pane. A peer without it is never sent a spawn.
pub const AGENT_CONTROL_SPAWN_CAPABILITY: &str = "agentControlSpawnV1";

/// Capability for [`AgentControlOp::WaitMulti`]: multi-session `wait-any` and `wait-all` fan-in
/// with structured [`NextActionHint`] payloads.
pub const AGENT_CONTROL_WAIT_MULTI_CAPABILITY: &str = "agentControlWaitMultiV1";

/// Capability for enforcing an `expected_conversation_id` precondition on
/// `AgentControlOp::{Send, Deliver, ScheduledSend}` (and guarded terminal writes).
/// Paired hosts that do not advertise this capability fail closed with `CAPABILITY_UNSUPPORTED`
/// when a caller supplies `expected_conversation_id`.
pub const AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY: &str = "agentControlConversationGuardV1";

/// Structured error code returned when `expected_conversation_id` does not match the session's
/// currently active `provider_session_id`. Includes `{ expected, actual }` details; 0 bytes written.
pub const CONVERSATION_MISMATCH_CODE: &str = "CONVERSATION_MISMATCH";

/// Structured error code returned when `expected_conversation_id` is supplied but the session's
/// active `provider_session_id` is not yet known. Includes `{ expected, actual: null }`; 0 bytes written.
pub const CONVERSATION_IDENTITY_UNKNOWN_CODE: &str = "CONVERSATION_IDENTITY_UNKNOWN";

/// Structured error code returned when a paired host does not advertise
/// [`AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY`] and a caller supplies `expected_conversation_id`.
pub const CAPABILITY_UNSUPPORTED_CODE: &str = "CAPABILITY_UNSUPPORTED";

/// Maximum byte length accepted for `expected_conversation_id` preconditions.
pub const MAX_EXPECTED_CONVERSATION_ID_LEN: usize = 512;

/// Validates an `expected_conversation_id` precondition string.
/// Rejects empty/whitespace-only values, ASCII control characters (including NUL/CR/LF),
/// and values longer than [`MAX_EXPECTED_CONVERSATION_ID_LEN`] bytes.
pub fn validate_expected_conversation_id(raw: &str) -> Result<&str, &'static str> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("expected_conversation_id must not contain control characters");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("expected_conversation_id must not be empty");
    }
    if trimmed.len() > MAX_EXPECTED_CONVERSATION_ID_LEN {
        return Err("expected_conversation_id exceeds maximum length");
    }
    Ok(trimmed)
}

/// A spawned pane may be at most this many levels below a pane nobody spawned.
pub const SPAWN_MAX_DEPTH: u32 = 2;

/// A pane may have at most this many live spawned children at once.
pub const SPAWN_MAX_CHILDREN: usize = 8;

/// The error code of a spawn refused by the depth or child limit.
pub const SPAWN_LIMIT_CODE: &str = "SPAWN_LIMIT";

/// The error code of a spawn whose agent command is not installed on the host.
pub const AGENT_NOT_INSTALLED_CODE: &str = "AGENT_NOT_INSTALLED";

/// Where a spawned pane came from: its parent pane and how deep below an unspawned pane it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lineage {
    pub parent: String,
    pub depth: u32,
    /// The name the spawner gave the child, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// The depth a new child of a pane with `parent` lineage gets, or why it is refused.
///
/// A pane nobody spawned is depth 0, so its child is depth 1. A child deeper than
/// [`SPAWN_MAX_DEPTH`], or a parent that already has [`SPAWN_MAX_CHILDREN`] live children,
/// is refused.
pub fn spawn_child_depth(parent: Option<&Lineage>, live_children: usize) -> Result<u32, String> {
    let depth = parent.map_or(0, |lineage| lineage.depth).saturating_add(1);
    if depth > SPAWN_MAX_DEPTH {
        return Err(format!(
            "a spawned pane may be at most {SPAWN_MAX_DEPTH} levels deep"
        ));
    }
    if live_children >= SPAWN_MAX_CHILDREN {
        return Err(format!(
            "a pane may have at most {SPAWN_MAX_CHILDREN} live spawned children"
        ));
    }
    Ok(depth)
}

/// Multi-session wait fan-in mode for [`AgentControlOp::WaitMulti`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WaitMode {
    /// Wake as soon as any listed session matches `until` (or exits/fails).
    Any,
    /// Wait until all listed sessions match `until` (or exit/fail).
    All,
}

impl WaitMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::All => "all",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "any" => Some(Self::Any),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// Structured guidance telling an orchestrating agent or operator what to do next after a
/// `wait-any`, `wait-all`, `follow`, or child-exit observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NextActionHint {
    pub action: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_command: Option<String>,
}

/// Role of a launched agent pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LaunchRole {
    Supervisor,
    Channel,
    Worker,
    Job,
}

/// A pane the supervisor's hub launched, as a session listing names it: its role and the name it
/// was launched with (the channel's address for a channel pane, the task for a worker or job).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RolePane {
    pub role: LaunchRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Permission mode for a launched agent pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LaunchPermission {
    Supervised,
    #[serde(rename = "auto-accept-edits")]
    AutoAcceptEdits,
    Auto,
    #[serde(rename = "full-access")]
    FullAccess,
    ReadOnly,
}

impl LaunchPermission {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Supervised => "supervised",
            Self::AutoAcceptEdits => "auto-accept-edits",
            Self::Auto => "auto",
            Self::FullAccess => "full-access",
            Self::ReadOnly => "readOnly",
        }
    }
}

/// Per-launch MCP server entry passed in [`LaunchProfile`].
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchMcpServer {
    pub name: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
}

/// Arguments and environment values can carry secrets, so they never reach a log.
impl std::fmt::Debug for LaunchMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchMcpServer")
            .field("name", &self.name)
            .field("command", &self.command)
            .field("args", &self.args.len())
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Optional launch profile for an agent pane, stored and reapplied on resume.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchProfile {
    pub role: LaunchRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions_file: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<LaunchMcpServer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<LaunchPermission>,
    /// Variables that may be secrets. The pane reads each from a private file (`<NAME>_FILE`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    /// The hub's own variables for its panes, set as they are. Only this computer's hub sets them.
    #[serde(default, skip_serializing_if = "HubPaneEnv::is_empty")]
    pub hub_env: HubPaneEnv,
    #[serde(default)]
    pub vault: bool,
}

/// The account home a pane's agent signs in from.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "path", rename_all = "camelCase")]
pub enum PaneAccountHome {
    /// `CLAUDE_CONFIG_DIR`.
    Claude(String),
    /// `CODEX_HOME`.
    Codex(String),
}

impl PaneAccountHome {
    /// The variable the agent reads its home from, and that home.
    pub fn variable(&self) -> (&'static str, &str) {
        match self {
            Self::Claude(path) => ("CLAUDE_CONFIG_DIR", path),
            Self::Codex(path) => ("CODEX_HOME", path),
        }
    }

    /// The home that `name` (`CLAUDE_CONFIG_DIR` or `CODEX_HOME`) names, or `None`.
    pub fn from_variable(name: &str, path: &str) -> Option<Self> {
        match name {
            "CLAUDE_CONFIG_DIR" => Some(Self::Claude(path.to_owned())),
            "CODEX_HOME" => Some(Self::Codex(path.to_owned())),
            _ => None,
        }
    }
}

/// The variables a hub pane is started with as they are (none of them is a secret): its command
/// guard, the memory and the account its agent uses. Each has one typed place, so no other
/// variable can reach a pane this way.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubPaneEnv {
    /// The folder put first on the pane's `PATH`: the guard's programs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<String>,
    /// `FERRYX_GUARD_RUN`: the pane's guard id, which names its registration in the hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_run: Option<String>,
    /// Windows: the exported bash functions (`BASH_FUNC_<name>%%`, keyed by `<name>`) that send
    /// Git Bash's commands to the guard's programs.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub bash_functions: std::collections::BTreeMap<String, String>,
    /// `MAHO_MEMORY_HOME`: the agent's own memory folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_home: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_home: Option<PaneAccountHome>,
    /// The pane works in a folder the hub made (the owner session's memory folder, a channel's
    /// private folder): its agent starts there without its first-run question about the folder,
    /// trusting that folder for this run only and recording nothing in its own configuration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_folder: bool,
    /// The pane runs for someone other than the owner: its agent starts with none of the owner's
    /// own agent configuration beyond its login (global MCP servers, extensions, skills, prompt
    /// templates). An agent without such a launch is refused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub isolated: bool,
    /// A pane run for someone other than the owner: its agent folder, its conversations and its
    /// home are folders the hub keeps apart from the owner's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_agent: Option<PrivateAgentEnv>,
}

/// The folders of [`HubPaneEnv::private_agent`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrivateAgentEnv {
    /// The agent folder: the login, the model settings and nothing else of the owner's.
    pub agent_dir: String,
    /// Where its conversations are kept (the owner's own for the pane's folder).
    pub session_dir: String,
    /// `HOME` (`USERPROFILE`, the XDG and Windows `APPDATA`/`LOCALAPPDATA` folders under it): the owner's home holds skills and
    /// instructions every agent reads (`~/.agents/skills`, `~/.claude`), and his git and ssh
    /// identity, none of which a pane for someone else gets.
    pub home: String,
}

/// Every variable maho takes its agent folder from (its brand's prefix first, then the legacy
/// ones), all set so that an owner's own value of one of them cannot win.
pub const AGENT_DIR_VARIABLES: [&str; 4] = [
    "MAHO_CODING_AGENT_DIR",
    "OMO_CODING_AGENT_DIR",
    "SENPI_CODING_AGENT_DIR",
    "PI_CODING_AGENT_DIR",
];
/// The same for the folder of its conversations.
pub const SESSION_DIR_VARIABLES: [&str; 4] = [
    "MAHO_CODING_AGENT_SESSION_DIR",
    "OMO_CODING_AGENT_SESSION_DIR",
    "SENPI_CODING_AGENT_SESSION_DIR",
    "PI_CODING_AGENT_SESSION_DIR",
];

impl PrivateAgentEnv {
    /// The folders this sets, for the absolute-path check.
    pub fn folders(&self) -> [&str; 3] {
        [&self.agent_dir, &self.session_dir, &self.home]
    }

    fn variables(&self) -> Vec<(String, String)> {
        let home = std::path::Path::new(&self.home);
        let under = |part: &[&str]| {
            part.iter()
                .fold(home.to_path_buf(), |path, part| path.join(part))
                .to_string_lossy()
                .into_owned()
        };
        AGENT_DIR_VARIABLES
            .iter()
            .map(|name| ((*name).to_owned(), self.agent_dir.clone()))
            .chain(
                SESSION_DIR_VARIABLES
                    .iter()
                    .map(|name| ((*name).to_owned(), self.session_dir.clone())),
            )
            .chain([
                ("HOME".to_owned(), self.home.clone()),
                ("USERPROFILE".to_owned(), self.home.clone()),
                ("XDG_CONFIG_HOME".to_owned(), under(&[".config"])),
                ("XDG_DATA_HOME".to_owned(), under(&[".local", "share"])),
                // Windows: where programs keep the user's settings and caches.
                ("APPDATA".to_owned(), under(&["AppData", "Roaming"])),
                ("LOCALAPPDATA".to_owned(), under(&["AppData", "Local"])),
            ])
            .collect()
    }
}

/// The guard id's variable ([`HubPaneEnv::guard_run`]).
pub const GUARD_RUN_VARIABLE: &str = "FERRYX_GUARD_RUN";
/// The memory folder's variable ([`HubPaneEnv::memory_home`]).
pub const MEMORY_HOME_VARIABLE: &str = "MAHO_MEMORY_HOME";

impl HubPaneEnv {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The variables the pane gets, apart from `PATH` and the account home.
    pub fn variables(&self) -> Vec<(String, String)> {
        let mut variables = Vec::new();
        if let Some(run) = &self.guard_run {
            variables.push((GUARD_RUN_VARIABLE.to_owned(), run.clone()));
        }
        for (name, body) in &self.bash_functions {
            variables.push((format!("BASH_FUNC_{name}%%"), body.clone()));
        }
        if let Some(home) = &self.memory_home {
            variables.push((MEMORY_HOME_VARIABLE.to_owned(), home.clone()));
        }
        if let Some(private) = &self.private_agent {
            variables.extend(private.variables());
        }
        variables
    }
}

impl std::fmt::Debug for LaunchProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchProfile")
            .field("role", &self.role)
            .field("instructions_file", &self.instructions_file)
            .field("mcp_servers", &self.mcp_servers)
            .field("permission", &self.permission)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("hub_env", &self.hub_env)
            .field("vault", &self.vault)
            .finish()
    }
}

impl LaunchProfile {
    /// The profile without any value that may be a secret, for stored metadata, inventory and
    /// request comparison: names stay, MCP arguments and every environment value are blanked.
    pub fn redacted(&self) -> Self {
        let mut profile = self.clone();
        for value in profile.env.values_mut() {
            value.clear();
        }
        for server in &mut profile.mcp_servers {
            server.args.iter_mut().for_each(String::clear);
            server.env.values_mut().for_each(String::clear);
        }
        profile
    }
}

/// Refusal of a launch profile that did not come from this computer's owner or hub.
pub const LAUNCH_PROFILE_REMOTE_REFUSED_CODE: &str = "LAUNCH_PROFILE_REMOTE_REFUSED";

/// One control operation, carried inside `DaemonRequest::AgentControl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum AgentControlOp {
    List,
    Read {
        session_id: String,
    },
    Send {
        session_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_conversation_id: Option<String>,
        /// The sender will ask with `CloseRequest` whether this id arrived: nothing is typed
        /// unless its record is written. A daemon that does not know the field ignores it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        receipt: bool,
    },
    Answer {
        session_id: String,
        prompt_id: String,
        screen_revision: String,
        answer: ReferencePromptAnswer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    Stop {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    /// Send once, then report from this machine's observer whether the pane started a turn
    /// that only this request can have caused (`agent_control::delivery::deliver`). The reply
    /// is `{delivery}`; a refusal or an unknown outcome is an error exactly as for `Send`.
    /// `observe_ms` bounds the wait for the start (0 is the default deadline).
    Deliver {
        session_id: String,
        text: String,
        request_id: String,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        observe_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_conversation_id: Option<String>,
    },
    /// Block until the observer publishes a matching reading, or the log reports a gap.
    ///
    /// `timeout_ms` is clamped to five minutes by the handler. `after` is the event sequence
    /// already seen. `after_revision` skips a reading whose screen revision the caller already has.
    Wait {
        session_id: String,
        until: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_revision: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        after: u64,
        timeout_ms: u64,
    },
    /// Block until either any (`WaitMode::Any`) or all (`WaitMode::All`) listed sessions reach
    /// `until` (or exit/fail), or `timeout_ms` elapses.
    WaitMulti {
        session_ids: Vec<String>,
        mode: WaitMode,
        until: String,
        timeout_ms: u64,
    },
    /// The outcome of the message delivered (or queued) under `request_id`.
    TurnResult {
        request_id: String,
    },
    /// Closes `request_id` against late delivery and says whether it had been received.
    /// `age_ms` is how long ago the caller sent it, so two clocks are never compared.
    CloseRequest {
        request_id: String,
        age_ms: u64,
    },
    /// Replay observer readings after `after`. A cursor that fell out of the log is a gap.
    Events {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        after: u64,
    },
    /// Mark the session's current attention episode read for every client. Never answers or
    /// resolves an open prompt; a new prompt id or a new completion is unread again.
    Acknowledge {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_episode: Option<String>,
    },
    /// Open a new agent pane in `cwd`. With `parent_session_id` the pane is that pane's child:
    /// it inherits the parent's workspace and worktree and records its lineage. `command` and
    /// `args` are the caller's resolved launch; without them the agent's registry command runs
    /// with no args. `prompt` is delivered once the new pane first reads idle. Never creates a
    /// worktree. The reply is `{session:{sessionId,parentSessionId,depth,...}}`.
    Spawn {
        agent: String,
        cwd: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<LaunchProfile>,
        request_id: String,
    },
    /// An agent's question to the person, recorded in the inbox. Allowed while the machine's
    /// agent-control switch is off: it types nothing into any pane.
    Ask(AskPayload),
    /// The person's answer to one inbox ask; a detached or non-blocking ask is mailed to its
    /// pane once, on the pane's next idle edge.
    InboxAnswer(InboxAnswerPayload),
    InboxCancel(InboxCancelPayload),
    /// Done / snooze / undo for the session's current attention episode.
    Triage(TriagePayload),
    /// A send that waits for its moment (`agent_control::send_queue`). Types into the pane.
    ScheduledSend(ScheduledSendPayload),
    /// Resolves a send held with an unknown outcome and drops the unknown human draft.
    ClearUnknownDraft(ClearUnknownDraftPayload),
    /// Reads the machine's resource pressure for lane placement. Changes nothing; a paired host
    /// answers it from `GET /api/v1/resources`.
    HostResources(HostResourcesPayload),
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

impl AgentControlOp {
    /// Returns the optional `expected_conversation_id` precondition carried by `Send`, `Deliver`,
    /// `ScheduledSend`, or `Ask` operations.
    pub fn expected_conversation_id(&self) -> Option<&str> {
        match self {
            Self::Send {
                expected_conversation_id,
                ..
            }
            | Self::Deliver {
                expected_conversation_id,
                ..
            }
            | Self::ScheduledSend(ScheduledSendPayload {
                expected_conversation_id,
                ..
            })
            | Self::Ask(AskPayload {
                expected_conversation_id,
                ..
            }) => expected_conversation_id.as_deref(),
            _ => None,
        }
    }

    /// Send, Answer, Stop, Deliver, Spawn, and `Ask` with `deliver_to_session: true` type into
    /// the pane. They are never retried with a new request id.
    pub fn is_input_mutation(&self) -> bool {
        match self {
            Self::Send { .. }
            | Self::Answer { .. }
            | Self::Stop { .. }
            | Self::Deliver { .. }
            | Self::Spawn { .. } => true,
            Self::Ask(payload) if payload.deliver_to_session => true,
            Self::List
            | Self::Read { .. }
            | Self::Wait { .. }
            | Self::WaitMulti { .. }
            | Self::TurnResult { .. }
            | Self::CloseRequest { .. }
            | Self::Events { .. }
            | Self::Acknowledge { .. } => false,
            Self::HostResources(_) => false,
            Self::Ask(_)
            | Self::InboxAnswer(_)
            | Self::InboxCancel(_)
            | Self::Triage(_)
            | Self::ScheduledSend(_)
            | Self::ClearUnknownDraft(_) => self
                .team_machine_op()
                .is_some_and(TeamMachineOp::is_input_mutation),
        }
    }

    /// Whether an accepted op changed a pane or stored state; the rest only read.
    pub fn mutates(&self) -> bool {
        self.is_input_mutation()
            || matches!(self, Self::Acknowledge { .. } | Self::CloseRequest { .. })
            || self
                .team_machine_op()
                .is_some_and(TeamMachineOp::is_state_mutation)
    }

    pub fn mutation_request_id(&self) -> Option<String> {
        let id = match self {
            Self::Send { request_id, .. }
            | Self::Answer { request_id, .. }
            | Self::Stop { request_id, .. } => request_id.clone(),
            Self::Deliver { request_id, .. } | Self::Spawn { request_id, .. } => {
                Some(request_id.clone())
            }
            Self::Ask(AskPayload { request_id, .. })
            | Self::InboxAnswer(InboxAnswerPayload { request_id, .. })
            | Self::InboxCancel(InboxCancelPayload { request_id, .. })
            | Self::Triage(TriagePayload { request_id, .. })
            | Self::ScheduledSend(ScheduledSendPayload { request_id, .. })
            | Self::ClearUnknownDraft(ClearUnknownDraftPayload { request_id, .. }) => {
                Some(request_id.clone())
            }
            Self::List
            | Self::Read { .. }
            | Self::Wait { .. }
            | Self::WaitMulti { .. }
            | Self::TurnResult { .. }
            | Self::CloseRequest { .. }
            | Self::Events { .. }
            | Self::Acknowledge { .. }
            | Self::HostResources(_) => None,
        };
        id.filter(|id| !id.is_empty())
    }

    /// The team-machine operation this op carries, `None` for the original control surface.
    pub fn team_machine_op(&self) -> Option<TeamMachineOp> {
        match self {
            Self::Ask(_) => Some(TeamMachineOp::Ask),
            Self::InboxAnswer(_) => Some(TeamMachineOp::InboxAnswer),
            Self::InboxCancel(_) => Some(TeamMachineOp::InboxCancel),
            Self::Triage(_) => Some(TeamMachineOp::Triage),
            Self::ScheduledSend(_) => Some(TeamMachineOp::ScheduledSend),
            Self::ClearUnknownDraft(_) => Some(TeamMachineOp::ClearUnknownDraft),
            Self::HostResources(_) => Some(TeamMachineOp::HostResources),
            Self::List
            | Self::Read { .. }
            | Self::Send { .. }
            | Self::Answer { .. }
            | Self::Stop { .. }
            | Self::Deliver { .. }
            | Self::Wait { .. }
            | Self::WaitMulti { .. }
            | Self::TurnResult { .. }
            | Self::CloseRequest { .. }
            | Self::Events { .. }
            | Self::Acknowledge { .. }
            | Self::Spawn { .. } => None,
        }
    }

    /// The pane a team-machine op names, when it names one. An inbox answer or cancel names its
    /// ask, never a pane.
    pub fn team_session_id(&self) -> Option<&str> {
        match self {
            Self::Ask(AskPayload { session_id, .. })
            | Self::Triage(TriagePayload { session_id, .. })
            | Self::ScheduledSend(ScheduledSendPayload { session_id, .. })
            | Self::ClearUnknownDraft(ClearUnknownDraftPayload { session_id, .. }) => {
                Some(session_id)
            }
            Self::InboxAnswer(_) | Self::InboxCancel(_) | Self::HostResources(_) => None,
            Self::List
            | Self::Read { .. }
            | Self::Send { .. }
            | Self::Answer { .. }
            | Self::Stop { .. }
            | Self::Deliver { .. }
            | Self::Wait { .. }
            | Self::WaitMulti { .. }
            | Self::TurnResult { .. }
            | Self::CloseRequest { .. }
            | Self::Events { .. }
            | Self::Acknowledge { .. }
            | Self::Spawn { .. } => None,
        }
    }
}

// Team-machine operation payloads. They are frozen here as standalone tagged structs; the
// `AgentControlOp` variants that carry them land together with their dispatchers.

/// An agent's question to the person, recorded in the inbox until answered or cancelled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskPayload {
    pub request_id: String,
    pub session_id: String,
    pub question: String,
    /// Choices the person may pick from; empty for a free-text answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// When `true`, also deliver the human's clicked/typed answer into `session_id` via `Deliver`
    /// (enforcing the exact same agent-control/pane-write policy checks as `Deliver` plus any
    /// `expected_conversation_id` precondition). Defaults to `false`, returning the structured
    /// answer directly to the awaiting CLI/MCP caller even when PTY typing is disabled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deliver_to_session: bool,
    /// Optional active conversation/provider session ID precondition. Checked before opening the
    /// ask and again before delivering the answer to the session when `deliver_to_session` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_conversation_id: Option<String>,
    /// `blocking`, `replaceKey` and `secretRequest`, flattened beside the fields above; each is
    /// defaulted and left off the wire when unset.
    #[serde(flatten)]
    pub hold: AskHold,
}

/// How `ferryx ask` wants its ask held, sent beside the [`AskPayload`] fields of one `ask` op.
/// A daemon that predates these fields ignores them and records a plain non-blocking question,
/// which the CLI detects from the reply and refuses instead of waiting forever.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskHold {
    /// Hold the connection until the ask is answered; closing it marks the caller detached.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_request: Option<AskSecretRequest>,
}

/// A request for one named secret, answered only with a `SealedSecretEnvelope` for
/// `ephemeral_pubkey_b64` and bound to `machine_attach_pubkey_b64` (both standard base64).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskSecretRequest {
    pub secret_name: String,
    pub ephemeral_pubkey_b64: String,
    pub machine_attach_pubkey_b64: String,
}

/// The person's answer to one inbox ask. Records the answer; typing it is a separate send.
/// A secret request is answered only with `sealed_payload` and an empty `answer`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxAnswerPayload {
    pub request_id: String,
    pub ask_id: String,
    #[serde(default)]
    pub answer: String,
    /// The picked option, when the ask offered options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_payload: Option<inbox::SealedSecretEnvelope>,
}

impl std::fmt::Debug for InboxAnswerPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InboxAnswerPayload")
            .field("request_id", &self.request_id)
            .field("ask_id", &self.ask_id)
            .field("answer", &self.answer)
            .field("option_index", &self.option_index)
            .field(
                "sealed_payload",
                &self.sealed_payload.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Withdraws one inbox ask without answering it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxCancelPayload {
    pub request_id: String,
    pub ask_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Where a session sits in the person's triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TriageState {
    Open,
    Snoozed,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TriagePayload {
    pub request_id: String,
    pub session_id: String,
    pub state: TriageState,
    /// Required by `Snoozed`, ignored otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze_until_ms: Option<u64>,
    /// The attention episode the caller triaged. A different current episode is a
    /// `REQUEST_CONFLICT`: a new episode is never settled by a mark meant for an older one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_episode: Option<String>,
    /// The triage revision the caller saw. `Open` with a revision is an undo of the last mark;
    /// a revision that moved on since is a `REQUEST_CONFLICT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

/// When a scheduled send types its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SendMode {
    /// Now, interrupting a running turn.
    Interrupt,
    /// Once the running turn ends.
    AfterTurn,
    /// Now, into the running turn, as a person typing it would: never with the interrupt key,
    /// and never into a shell, a booting or stopped agent, or an open prompt. A pane that cannot
    /// take it now does not keep it: the send fails with the reason, having typed nothing.
    Now,
    /// When the host next wakes the session.
    NextWake,
    /// At this wall-clock time, in Unix milliseconds.
    AtMs(u64),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledSendPayload {
    pub request_id: String,
    pub session_id: String,
    pub text: String,
    pub mode: SendMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_conversation_id: Option<String>,
    /// As on `AgentControlOp::Send`: the sender will ask with `CloseRequest` whether this id
    /// arrived, so nothing is typed unless its record is written. A daemon that does not know the
    /// field ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub receipt: bool,
}

/// Drops a draft held because its send ended with an unknown outcome. Types nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearUnknownDraftPayload {
    pub request_id: String,
    pub session_id: String,
    /// The request id of the send whose outcome is unknown.
    pub draft_request_id: String,
}

/// Reads the host's resource pressure. Changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostResourcesPayload {
    pub request_id: String,
}

/// The team-machine operations, one per payload above, with their frozen mutation class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamMachineOp {
    Ask,
    InboxAnswer,
    InboxCancel,
    Triage,
    ScheduledSend,
    ClearUnknownDraft,
    HostResources,
}

impl TeamMachineOp {
    pub const ALL: [Self; 7] = [
        Self::Ask,
        Self::InboxAnswer,
        Self::InboxCancel,
        Self::Triage,
        Self::ScheduledSend,
        Self::ClearUnknownDraft,
        Self::HostResources,
    ];

    /// The `op` tag the operation will carry inside `DaemonRequest::AgentControl`.
    pub fn op_name(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::InboxAnswer => "inboxAnswer",
            Self::InboxCancel => "inboxCancel",
            Self::Triage => "triage",
            Self::ScheduledSend => "scheduledSend",
            Self::ClearUnknownDraft => "clearUnknownDraft",
            Self::HostResources => "hostResources",
        }
    }

    /// Whether the operation types into a pane, exactly as [`AgentControlOp::is_input_mutation`]:
    /// such an operation is never retried with a new request id. Only a scheduled send types.
    pub fn is_input_mutation(self) -> bool {
        match self {
            Self::ScheduledSend => true,
            Self::Ask
            | Self::InboxAnswer
            | Self::InboxCancel
            | Self::Triage
            | Self::ClearUnknownDraft
            | Self::HostResources => false,
        }
    }

    /// The capability a peer must advertise before this operation is sent to it.
    pub fn capability(self) -> &'static str {
        match self {
            Self::Ask | Self::InboxAnswer | Self::InboxCancel => INBOX_ASK_V1,
            Self::Triage => SESSION_TRIAGE_V1,
            Self::ScheduledSend | Self::ClearUnknownDraft => SCHEDULED_SEND_V1,
            Self::HostResources => RESOURCE_PRESSURE_V1,
        }
    }

    /// Whether the operation changes stored state without typing into a pane.
    pub fn is_state_mutation(self) -> bool {
        match self {
            Self::Ask
            | Self::InboxAnswer
            | Self::InboxCancel
            | Self::Triage
            | Self::ClearUnknownDraft => true,
            Self::ScheduledSend | Self::HostResources => false,
        }
    }
}

/// The capability a peer must advertise before this operation is sent.
///
/// Local list/read/send/answer/stop stay on `agentControlV1`, anything that crosses a host
/// requires `agentControlRemoteV1`, and the observer stream (`wait`, `events`) requires the
/// epoch cursor wherever it runs.
pub fn required_capability(op: &AgentControlOp, host_id: Option<&str>) -> &'static str {
    if op.expected_conversation_id().is_some() {
        return AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY;
    }
    if let Some(team) = op.team_machine_op() {
        return team.capability();
    }
    if matches!(op, AgentControlOp::Deliver { .. }) {
        return AGENT_CONTROL_RECEIPTS_CAPABILITY;
    }
    if matches!(op, AgentControlOp::Acknowledge { .. }) {
        return if matches!(
            op,
            AgentControlOp::Acknowledge {
                expected_episode: Some(_),
                ..
            }
        ) {
            AGENT_CONTROL_EPISODE_ACK_CAPABILITY
        } else {
            AGENT_CONTROL_ACK_CAPABILITY
        };
    }
    if matches!(op, AgentControlOp::Spawn { .. }) {
        return AGENT_CONTROL_SPAWN_CAPABILITY;
    }
    if matches!(op, AgentControlOp::WaitMulti { .. }) {
        return AGENT_CONTROL_WAIT_MULTI_CAPABILITY;
    }
    if matches!(op, AgentControlOp::TurnResult { .. }) {
        return AGENT_CONTROL_TURN_RESULT_CAPABILITY;
    }
    if matches!(op, AgentControlOp::CloseRequest { .. }) {
        return AGENT_CONTROL_CLOSE_REQUEST_CAPABILITY;
    }
    if matches!(
        op,
        AgentControlOp::Wait { .. } | AgentControlOp::Events { .. }
    ) {
        return AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY;
    }
    if host_id.is_some() {
        AGENT_CONTROL_REMOTE_CAPABILITY
    } else {
        AGENT_CONTROL_CAPABILITY
    }
}

pub fn capability_advertised(capabilities: &[String], required: &str) -> bool {
    capabilities.iter().any(|name| name == required)
}

/// How faithful control of a session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentTier {
    /// The agent reports its own state through the Ferryx extension.
    Native,
    /// Only the reconstructed screen is known.
    Screen,
}

/// The session's activity, in one vocabulary for every agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentControlState {
    Working,
    Blocked,
    Idle,
    Unknown,
}

/// Where the state was read from, so policy can trust a provider report over a screen guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentStateSource {
    Provider,
    Screen,
    None,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_v1_only_peer_keeps_local_control_and_refuses_remote_and_wait() {
        let advertised = vec![AGENT_CONTROL_CAPABILITY.to_string()];
        assert!(capability_advertised(
            &advertised,
            required_capability(&AgentControlOp::List, None)
        ));
        assert!(!capability_advertised(
            &advertised,
            required_capability(&AgentControlOp::List, Some("other-host"))
        ));
        assert!(!capability_advertised(
            &advertised,
            required_capability(
                &AgentControlOp::Wait {
                    session_id: "s-1".into(),
                    until: "idle".into(),
                    instance: None,
                    after_revision: None,
                    after: 0,
                    timeout_ms: 1_000,
                },
                None,
            )
        ));
        assert!(!capability_advertised(
            &[AGENT_CONTROL_REMOTE_CAPABILITY.to_string()],
            required_capability(
                &AgentControlOp::Events {
                    instance: None,
                    after: 0
                },
                None
            )
        ));
        assert!(capability_advertised(
            &[AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY.to_string()],
            required_capability(
                &AgentControlOp::Events {
                    instance: None,
                    after: 0
                },
                None
            )
        ));
    }

    #[test]
    fn spawn_requires_its_own_capability_locally_and_on_a_host() {
        let op = AgentControlOp::Spawn {
            agent: "claude".into(),
            cwd: "/w".into(),
            workspace_id: None,
            parent_session_id: None,
            name: None,
            prompt: None,
            command: None,
            args: Vec::new(),
            request_id: "r".into(),
            profile: None,
        };
        assert_eq!(
            required_capability(&op, None),
            AGENT_CONTROL_SPAWN_CAPABILITY
        );
        assert_eq!(
            required_capability(&op, Some("host-a")),
            AGENT_CONTROL_SPAWN_CAPABILITY
        );
        let older = vec![
            AGENT_CONTROL_CAPABILITY.to_string(),
            AGENT_CONTROL_REMOTE_CAPABILITY.to_string(),
            AGENT_CONTROL_RECEIPTS_CAPABILITY.to_string(),
        ];
        assert!(!capability_advertised(
            &older,
            required_capability(&op, Some("host-a"))
        ));
        let json = serde_json::to_value(&op).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "op": "spawn", "agent": "claude", "cwd": "/w", "requestId": "r" })
        );
    }

    #[test]
    fn spawn_depth_cap_refuses_a_third_level() {
        assert_eq!(spawn_child_depth(None, 0), Ok(1));
        let first = Lineage {
            parent: "root".into(),
            depth: 1,
            name: None,
        };
        assert_eq!(spawn_child_depth(Some(&first), 0), Ok(2));
        let second = Lineage {
            parent: "first".into(),
            depth: 2,
            name: None,
        };
        assert!(
            spawn_child_depth(Some(&second), 0).is_err(),
            "a third level is refused"
        );
    }

    #[test]
    fn spawn_child_cap_refuses_a_ninth_live_child() {
        assert_eq!(spawn_child_depth(None, SPAWN_MAX_CHILDREN - 1), Ok(1));
        assert!(spawn_child_depth(None, SPAWN_MAX_CHILDREN).is_err());
    }

    #[test]
    fn the_request_round_trips_team_machine_payloads() {
        let send = ScheduledSendPayload {
            request_id: "r-1".into(),
            session_id: "s-1".into(),
            text: "go on".into(),
            mode: SendMode::AtMs(1_700_000_000_000),
            expected_conversation_id: None,
            receipt: false,
        };
        let json = serde_json::to_value(&send).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"requestId":"r-1","sessionId":"s-1","text":"go on","mode":{"atMs":1_700_000_000_000_u64}})
        );
        assert_eq!(
            serde_json::from_value::<ScheduledSendPayload>(json).unwrap(),
            send
        );
        for (mode, wire) in [
            (SendMode::Interrupt, "interrupt"),
            (SendMode::AfterTurn, "afterTurn"),
            (SendMode::Now, "now"),
            (SendMode::NextWake, "nextWake"),
        ] {
            assert_eq!(serde_json::to_value(mode).unwrap(), serde_json::json!(wire));
        }

        // Unset optional fields stay off the wire.
        let ask = AskPayload {
            request_id: "r-2".into(),
            session_id: "s-1".into(),
            question: "Ship it?".into(),
            options: Vec::new(),
            expires_at_ms: None,
            deliver_to_session: false,
            expected_conversation_id: None,
            hold: AskHold::default(),
        };
        assert_eq!(
            serde_json::to_value(&ask).unwrap(),
            serde_json::json!({"requestId":"r-2","sessionId":"s-1","question":"Ship it?"})
        );
        let triage: TriagePayload = serde_json::from_value(
            serde_json::json!({"requestId":"r-3","sessionId":"s-1","state":"snoozed","snoozeUntilMs":5}),
        )
        .unwrap();
        assert_eq!(triage.state, TriageState::Snoozed);

        // A payload without its request id is refused, never defaulted.
        assert!(serde_json::from_value::<InboxAnswerPayload>(
            serde_json::json!({"askId":"a-1","answer":"yes"})
        )
        .is_err());
        assert!(serde_json::from_value::<HostResourcesPayload>(serde_json::json!({})).is_err());
    }

    #[test]
    fn the_mutation_class_of_team_machine_ops_is_frozen() {
        assert!(!TeamMachineOp::Ask.is_input_mutation());
        assert!(!TeamMachineOp::HostResources.is_input_mutation());
        assert!(TeamMachineOp::ScheduledSend.is_input_mutation());
        for op in [
            TeamMachineOp::InboxAnswer,
            TeamMachineOp::Triage,
            TeamMachineOp::InboxCancel,
        ] {
            assert!(!op.is_input_mutation(), "{op:?}");
            assert!(op.is_state_mutation(), "{op:?}");
        }
        assert!(!TeamMachineOp::HostResources.is_state_mutation());
        for op in TeamMachineOp::ALL {
            assert!(
                !(op.is_input_mutation() && op.is_state_mutation()),
                "{op:?}"
            );
        }
    }

    #[test]
    fn conversation_guard_serde_round_trip_and_backward_compat() {
        // Legacy Send/Deliver/ScheduledSend JSON without expectedConversationId deserializes cleanly.
        let legacy_send: AgentControlOp = serde_json::from_value(serde_json::json!({
            "op": "send",
            "sessionId": "s-1",
            "text": "hello"
        }))
        .unwrap();
        assert_eq!(legacy_send.expected_conversation_id(), None);
        assert!(serde_json::to_value(&legacy_send)
            .unwrap()
            .get("expectedConversationId")
            .is_none());

        let legacy_deliver: AgentControlOp = serde_json::from_value(serde_json::json!({
            "op": "deliver",
            "sessionId": "s-1",
            "text": "hello",
            "requestId": "req-1"
        }))
        .unwrap();
        assert_eq!(legacy_deliver.expected_conversation_id(), None);

        let legacy_sched: AgentControlOp = serde_json::from_value(serde_json::json!({
            "op": "scheduledSend",
            "requestId": "req-2",
            "sessionId": "s-1",
            "text": "hello",
            "mode": "afterTurn"
        }))
        .unwrap();
        assert_eq!(legacy_sched.expected_conversation_id(), None);

        // Guarded variants serialize with camelCase expectedConversationId and require guard capability.
        let guarded_send = AgentControlOp::Send {
            session_id: "s-1".into(),
            text: "hi".into(),
            request_id: Some("r-1".into()),
            expected_conversation_id: Some("conv-A".into()),
            receipt: false,
        };
        let wire = serde_json::to_value(&guarded_send).unwrap();
        assert_eq!(wire["expectedConversationId"], "conv-A");
        assert_eq!(
            serde_json::from_value::<AgentControlOp>(wire).unwrap(),
            guarded_send
        );
        assert_eq!(
            required_capability(&guarded_send, None),
            AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY
        );
        assert_eq!(
            required_capability(&legacy_send, None),
            AGENT_CONTROL_CAPABILITY
        );

        let guarded_deliver = AgentControlOp::Deliver {
            session_id: "s-1".into(),
            text: "hi".into(),
            request_id: "r-2".into(),
            observe_ms: 0,
            expected_conversation_id: Some("conv-A".into()),
        };
        assert_eq!(
            required_capability(&guarded_deliver, Some("host-1")),
            AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY
        );

        let guarded_sched = AgentControlOp::ScheduledSend(ScheduledSendPayload {
            request_id: "r-3".into(),
            session_id: "s-1".into(),
            text: "hi".into(),
            mode: SendMode::AfterTurn,
            expected_conversation_id: Some("conv-A".into()),
            receipt: false,
        });
        let sched_wire = serde_json::to_value(&guarded_sched).unwrap();
        assert_eq!(sched_wire["expectedConversationId"], "conv-A");
        assert_eq!(
            required_capability(&guarded_sched, Some("host-1")),
            AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY
        );
    }

    #[test]
    fn conversation_guard_validates_malformed_inputs() {
        assert_eq!(validate_expected_conversation_id("conv-A"), Ok("conv-A"));
        assert_eq!(
            validate_expected_conversation_id("  conv-A  "),
            Ok("conv-A")
        );
        assert!(validate_expected_conversation_id("").is_err());
        assert!(validate_expected_conversation_id("   ").is_err());
        assert!(validate_expected_conversation_id("conv\x00A").is_err());
        assert!(validate_expected_conversation_id("conv\nA").is_err());
        assert!(validate_expected_conversation_id("conv\rA").is_err());
        assert!(validate_expected_conversation_id(
            &"x".repeat(MAX_EXPECTED_CONVERSATION_ID_LEN + 1)
        )
        .is_err());
        assert!(
            validate_expected_conversation_id(&"x".repeat(MAX_EXPECTED_CONVERSATION_ID_LEN))
                .is_ok()
        );
    }

    #[test]
    fn multi_wait_follow_proto_round_trip_and_capability() {
        let op = AgentControlOp::WaitMulti {
            session_ids: vec!["s-1".into(), "s-2".into()],
            mode: WaitMode::Any,
            until: "idle".into(),
            timeout_ms: 15_000,
        };
        assert!(!op.is_input_mutation());
        assert!(!op.mutates());
        assert_eq!(op.mutation_request_id(), None);
        assert_eq!(
            required_capability(&op, None),
            AGENT_CONTROL_WAIT_MULTI_CAPABILITY
        );
        let wire = serde_json::to_value(&op).unwrap();
        assert_eq!(wire["op"], "waitMulti");
        assert_eq!(wire["mode"], "any");
        assert_eq!(wire["sessionIds"], serde_json::json!(["s-1", "s-2"]));
        assert_eq!(serde_json::from_value::<AgentControlOp>(wire).unwrap(), op);

        assert_eq!(WaitMode::parse("any"), Some(WaitMode::Any));
        assert_eq!(WaitMode::parse("ALL"), Some(WaitMode::All));
        assert_eq!(WaitMode::parse("other"), None);

        let hint = NextActionHint {
            action: "answer".into(),
            reason: "agent is waiting for input".into(),
            suggested_command: Some("ferryx agents answer s-1 <text>".into()),
        };
        let hint_wire = serde_json::to_value(&hint).unwrap();
        assert_eq!(
            hint_wire["suggestedCommand"],
            "ferryx agents answer s-1 <text>"
        );
        assert_eq!(
            serde_json::from_value::<NextActionHint>(hint_wire).unwrap(),
            hint
        );
    }

    #[test]
    fn ask_user_payload_serde_and_mutation_class() {
        // Legacy payload without deliverToSession or expectedConversationId deserializes cleanly.
        let legacy: AskPayload = serde_json::from_value(serde_json::json!({
            "requestId": "req-1",
            "sessionId": "s-1",
            "question": "Pick one?",
            "options": ["A", "B"],
            "blocking": true
        }))
        .expect("legacy AskPayload should deserialize");
        assert!(!legacy.deliver_to_session);
        assert_eq!(legacy.expected_conversation_id, None);
        assert!(legacy.hold.blocking);

        let plain_op = AgentControlOp::Ask(legacy.clone());
        assert!(!plain_op.is_input_mutation());
        assert_eq!(plain_op.expected_conversation_id(), None);

        // deliver_to_session: true classifies Ask as an input mutation (same as Deliver)
        // and carries expected_conversation_id through the conversation guard accessor.
        let guarded_ask = AskPayload {
            request_id: "req-2".into(),
            session_id: "s-1".into(),
            question: "Deploy to prod?".into(),
            options: vec!["Yes".into(), "No".into()],
            expires_at_ms: Some(99_999),
            deliver_to_session: true,
            expected_conversation_id: Some("conv-42".into()),
            hold: AskHold {
                blocking: true,
                replace_key: None,
                secret_request: None,
            },
        };
        let wire = serde_json::to_value(&guarded_ask).unwrap();
        assert_eq!(wire["deliverToSession"], true);
        assert_eq!(wire["expectedConversationId"], "conv-42");
        let round_trip: AskPayload = serde_json::from_value(wire).unwrap();
        assert_eq!(round_trip, guarded_ask);

        let guarded_op = AgentControlOp::Ask(guarded_ask);
        assert!(guarded_op.is_input_mutation());
        assert_eq!(guarded_op.expected_conversation_id(), Some("conv-42"));
        assert_eq!(
            required_capability(&guarded_op, Some("host-1")),
            AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY
        );
    }
}
