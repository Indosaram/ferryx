//! The one way the hub starts and drives an agent pane: the supervisor's own sessions
//! ([`super::pane_session`]), delegated workers and scheduled jobs all launch through
//! [`PaneLauncher`], and talk to their pane through the same [`PaneHost`].
//!
//! - **Host.** [`PaneHost`] is what the daemon does for the hub: open an agent pane with a launch
//!   profile (fresh or resuming a provider conversation), read it, queue a message for it, type one
//!   into a running turn, interrupt it, close it and read the result of one message by its request
//!   id. The daemon bridge implements it; tests use a fake. An agent whose transcript the daemon
//!   cannot read, or which gives no turn-end signal, is refused before anything starts
//!   ([`PaneHost::check_agent`]): its results could never be known.
//! - **Guard.** Every pane the launcher opens is guarded for its whole life
//!   ([`super::command_guard::pane`]): the guard is armed before the launch (a guard that cannot be
//!   armed refuses the launch), its shims go first on the pane's `PATH`, it is renewed after a hub
//!   start or a daemon handover, and dropped only once the pane itself is gone.
//! - **Request ids.** A launch carries its own spawn request id: the daemon answers a repeated spawn
//!   with the pane it already made, so a launch cut off by a crash is repeated, never doubled. A
//!   message carries the message request id everywhere.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::command_guard::pane::{self as guard, GuardLaunch, PaneSpec};
use super::command_guard::LiveRequest;
use super::orchestration::HarnessInfo;
use super::orchestration::McpServer;

/// A launch refused because the pane's command guard could not be armed.
pub const GUARD_UNAVAILABLE: &str = "GUARD_UNAVAILABLE";
/// An agent whose results the hub could never know: no transcript reader or no turn-end signal.
pub const AGENT_UNSUPPORTED: &str = "PANE_AGENT_UNSUPPORTED";
/// The daemon could not be asked, or answered something else.
pub const PANE_HOST_FAILED: &str = "PANE_HOST_FAILED";
/// A model or effort the agent cannot be started with.
pub const LAUNCH_CHOICE_UNSUPPORTED: &str = "PANE_LAUNCH_CHOICE_UNSUPPORTED";
/// The agent's program is not on this computer.
pub const AGENT_NOT_INSTALLED: &str = "PANE_AGENT_NOT_INSTALLED";

/// What a pane is for. It decides the vault default and how the panes are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PaneRole {
    Supervisor,
    Channel,
    Worker,
    Job,
    /// No role: an agent pane like one the owner opens himself (a continued History thread).
    Ordinary,
}

/// What the agent may do without asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PanePermission {
    Supervised,
    AutoAcceptEdits,
    Auto,
    FullAccess,
    ReadOnly,
}

/// Which of the agent's own memory a pane runs with. Every launch names it; an agent whose
/// launch cannot hold it to that is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "camelCase")]
pub enum AgentMemory {
    /// The owner's one named memory identity ([`PaneLauncher::with_owner_memory`]), the same in every
    /// folder and on every computer. The owner's sessions only.
    Owner,
    /// What the agent remembers in that folder, as when the owner starts it there himself:
    /// workers and jobs the owner ordered.
    Folder,
    /// A memory of this session's own, which never holds anything of the owner's.
    Session(String),
    /// No memory that outlives the pane or that anything else reads.
    Off,
}

impl AgentMemory {
    /// The pane runs for someone other than the owner (a channel, person or webhook session, a
    /// worker someone else ordered): its agent gets none of the owner's own configuration
    /// beyond its login. The owner's sessions and the work he ordered run with his own.
    pub fn runs_for_others(&self) -> bool {
        matches!(self, Self::Session(_) | Self::Off)
    }
}

/// Why `agent` cannot start a pane for someone other than the owner: it has no launch that leaves
/// out the owner's own MCP servers and extensions (with the hub's tools, `with_tools`).
pub fn isolation_refusal(agent: &str, with_tools: bool) -> String {
    if with_tools {
        crate::locale::text(
            &format!("{agent}은(는) 수퍼바이저 도구를 붙인 채 소유자의 전역 MCP 서버와 확장을 빼고 시작할 수 없어서, 소유자가 아닌 사람의 세션(채널, 개인 대화)을 맡을 수 없습니다. 이 세션에는 그렇게 시작할 수 있는 에이전트를 고르세요."),
            &format!("{agent} cannot start with the supervisor's tools while leaving out the owner's global MCP servers and extensions, so it cannot run a session for anyone but the owner (a channel or a person's direct messages). Pick an agent that can start that way for this session."),
        )
    } else {
        crate::locale::text(
            &format!("{agent}은(는) 소유자의 전역 MCP 서버와 확장을 빼고 시작할 수 없어서, 소유자가 아닌 사람을 위한 패널을 맡을 수 없습니다."),
            &format!("{agent} cannot start without the owner's global MCP servers and extensions, so it cannot run a pane for anyone but the owner."),
        )
    }
}

/// The agent whose own memory a launch can bind (`MAHO_MEMORY_HOME` and its project config).
pub const MEMORY_AGENT: &str = "maho";
/// The named memory identity of the default bot's owner sessions
/// ([`crate::supervisor::MEMORY_NAME`]); another bot's is its own ([`PaneLauncher::with_owner_memory`]).
pub const OWNER_MEMORY_AGENT: &str = crate::supervisor::MEMORY_NAME;

/// One pane to open.
#[derive(Clone)]
pub struct PaneLaunch {
    /// The daemon spawn request id: the same id again returns the same pane.
    pub launch_request: String,
    /// Registry id of the agent (`maho`, `claude`, `codex`, ...).
    pub agent: String,
    pub cwd: String,
    pub role: PaneRole,
    /// The tab title.
    pub title: String,
    pub instructions_file: Option<PathBuf>,
    pub mcp_servers: Vec<McpServer>,
    pub permission: Option<PanePermission>,
    /// Environment of the agent. Values may be secrets: they never reach a log.
    pub env: BTreeMap<String, String>,
    /// Whether the pane may use the vault. Off for channel, person, webhook and job panes, and for
    /// workers a non-owner ordered.
    pub vault: bool,
    pub memory: AgentMemory,
    /// Appended to the agent's command line (a job's tool limits).
    pub args: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The provider conversation to continue; `None` starts a new one.
    pub resume: Option<String>,
    /// Typed once the new agent first reads idle (a new conversation's seed).
    pub prompt: Option<String>,
}

impl std::fmt::Debug for PaneLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaneLaunch")
            .field("launch_request", &self.launch_request)
            .field("agent", &self.agent)
            .field("cwd", &self.cwd)
            .field("role", &self.role)
            .field("title", &self.title)
            .field("instructions_file", &self.instructions_file)
            .field("mcp_servers", &self.mcp_servers.len())
            .field("permission", &self.permission)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("vault", &self.vault)
            .field("memory", &self.memory)
            .field("args", &self.args)
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("resume", &self.resume)
            .field("prompt", &self.prompt.as_ref().map(String::len))
            .finish()
    }
}

/// A pane the daemon opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedPane {
    pub session_id: String,
    pub agent: String,
}

/// The agent's activity as the pane reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PaneActivity {
    Working,
    Blocked,
    Idle,
    Unknown,
}

impl PaneActivity {
    /// The activity in agent control's `Read` answer (`{"session": {"state": ...}}`), the one
    /// parse every reader shares. A shape that does not fit is an error, never a quiet pane.
    pub fn of_read(reply: &serde_json::Value) -> Result<Self, String> {
        let state = reply
            .get("session")
            .ok_or("the read answer carries no session")?
            .get("state");
        match state.and_then(serde_json::Value::as_str) {
            Some("working") => Ok(Self::Working),
            Some("blocked") => Ok(Self::Blocked),
            Some("idle") => Ok(Self::Idle),
            Some("unknown") => Ok(Self::Unknown),
            None if state.is_none_or(serde_json::Value::is_null) => Ok(Self::Unknown),
            _ => Err(format!("the session's state does not fit: {state:?}")),
        }
    }
}

/// One reading of a live pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneReading {
    /// The pane's process runs.
    pub running: bool,
    /// The agent runs in it (`None`: not known). A pane whose agent left is a shell.
    pub agent_present: Option<bool>,
    pub agent: Option<String>,
    pub activity: PaneActivity,
    /// The provider conversation the agent is in now.
    pub conversation: Option<String>,
    /// A question or approval is open in the pane.
    pub prompt_open: bool,
    /// Its id, when the daemon names it.
    pub prompt_id: Option<String>,
    /// The open prompt as agent control reads it (question, options), when it can be read.
    pub prompt: Option<super::pane_prompt::OpenPrompt>,
    /// The newest compaction the agent marked, `None` when it marks none that can be read.
    pub compaction: Option<Option<String>>,
}

impl PaneReading {
    /// The agent is there to take a message.
    pub fn agent_alive(&self) -> bool {
        self.running && self.agent_present != Some(false)
    }
}

/// What became of a message handed to the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handover {
    /// It is typed into the pane.
    Typed,
    /// It waits in the daemon's queue of the pane (busy, booting, a draft, a prompt).
    Queued { reason: String },
    /// Nothing was typed; the same request id may be handed over again.
    Refused { code: String, message: String },
    /// It may have been typed. It is never handed over again.
    Unknown { code: String, message: String },
}

/// The result of one message, read from the agent's own record of its turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TurnOutcome {
    Running,
    Finished {
        text: String,
        #[serde(default)]
        truncated: bool,
        /// Tokens of exactly this turn; `None` is unknown, never zero.
        #[serde(default)]
        usage: Option<u64>,
    },
    Failed {
        code: String,
        message: String,
    },
    Stopped,
    Unknown {
        #[serde(default)]
        reason: Option<String>,
    },
    /// The pane closed before the turn settled: its outcome cannot be known.
    PaneGone,
}

impl TurnOutcome {
    pub fn is_settled(&self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// What the agent said in a turn it started itself (woken by the notice of work it had moved to
/// the background), or after its message's result was settled: no message's result carries it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaterAnswer {
    /// Names the text in its conversation: the same text read again has the same id.
    pub answer_id: String,
    pub text: String,
    /// The text's transcript stamp (epoch ms).
    pub at_ms: u64,
    /// The message it belongs to; `None` when no message's work explains it.
    #[serde(default)]
    pub request_id: Option<String>,
    /// The daemon saw no input reach the pane before the turn: nobody typed into the pane
    /// himself, so it may be posted where its message came from. Otherwise it is the owner's at
    /// most, shown only in his app.
    #[serde(default)]
    pub outside: bool,
}

/// A refusal or failure of the pane host, with its code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneError {
    pub code: String,
    pub message: String,
}

impl PaneError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for PaneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PaneError {}

/// What the daemon does for the hub's panes.
#[async_trait]
pub trait PaneHost: Send + Sync {
    /// Refuses an agent the hub cannot run in a pane: no transcript reader, no turn-end signal,
    /// or a model or effort it cannot be started with.
    fn check_agent(
        &self,
        agent: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), PaneError>;

    /// Refuses an agent whose read-only launch was never proven (webhook sessions run read-only).
    fn check_read_only(&self, agent: &str) -> Result<(), PaneError>;

    /// Refuses an agent that cannot start without the owner's own configuration beyond its login
    /// (global MCP servers, extensions), `with_tools` keeping the launch's own MCP servers: a pane
    /// that runs for someone other than the owner ([`AgentMemory::runs_for_others`]).
    fn check_isolated(&self, agent: &str, with_tools: bool) -> Result<(), PaneError>;

    /// The agents installed on this computer, as the app's agent list finds them, each
    /// unavailable with the reason [`Self::check_agent`] gives when it cannot run in a pane.
    /// Delegated work and reviews choose among these.
    async fn agents(&self) -> Result<Vec<HarnessInfo>, PaneError>;

    /// What a pane of `agent` is given so that it signs in as the owner's account `account`; the
    /// error says why it cannot and names the accounts there are.
    async fn account_env(
        &self,
        agent: &str,
        account: &str,
    ) -> Result<Vec<(String, String)>, PaneError>;

    /// Opens the pane. The same `launch_request` again answers with the same pane.
    async fn launch(&self, launch: &PaneLaunch) -> Result<LaunchedPane, PaneError>;

    /// Reads the pane; `None` when it is gone.
    async fn read(&self, session_id: &str) -> Result<Option<PaneReading>, PaneError>;

    /// Queues `text` for the pane, typed once its running turn ends, under `request_id`. Asking
    /// again with the same request id and text answers with what became of it.
    async fn hand_over(
        &self,
        session_id: &str,
        request_id: &str,
        text: &str,
        conversation: Option<&str>,
    ) -> Handover;

    /// Types `text` into the running turn now (steering), under `request_id`, as a person typing
    /// it would: never with the interrupt key, so the turn goes on. An agent that cannot take it
    /// now (booting, an open prompt) answers `Refused` with the reason and keeps nothing.
    async fn steer(
        &self,
        session_id: &str,
        request_id: &str,
        text: &str,
        conversation: Option<&str>,
    ) -> Handover;

    /// The result of the message `request_id`.
    async fn turn_result(&self, request_id: &str) -> Result<TurnOutcome, PaneError>;

    /// The later answers in the conversation of the settled message `request_id`, oldest first.
    /// A host whose agents' transcripts show no turn the agent started itself has none.
    async fn later_answers(&self, _request_id: &str) -> Result<Vec<LaterAnswer>, PaneError> {
        Ok(Vec::new())
    }

    /// Waits for the message `request_id` in the pane `session_id` to settle, woken by the
    /// daemon's agent events (no polling): its outcome, [`TurnOutcome::PaneGone`] once the pane
    /// closed, or [`TurnOutcome::Running`] when `timeout` passed first.
    async fn wait_result(
        &self,
        session_id: &str,
        request_id: &str,
        timeout: std::time::Duration,
    ) -> Result<TurnOutcome, PaneError>;

    /// Answers the open `prompt` of the pane with `answer` (`optionIndex` or `customText`), under
    /// `request_id`; the daemon refuses it when the screen moved on since it was read.
    async fn answer(
        &self,
        session_id: &str,
        prompt: &super::pane_prompt::OpenPrompt,
        answer: serde_json::Value,
        request_id: &str,
    ) -> Result<(), PaneError>;

    /// The agent's interrupt key: ends the running turn, leaves the pane.
    async fn interrupt(&self, session_id: &str, request_id: &str) -> Result<(), PaneError>;

    /// Ends the pane and its process; `how` says whether it is a stop of the pane's work.
    async fn close(&self, session_id: &str, how: PaneClose) -> Result<(), PaneError>;
}

/// Why the hub closes a pane. A stop of its work (the supervisor's Stop, Stop everything, a worker
/// or scheduled-job stop) also ends what the agent started in the background; a pane closed once
/// its work is done or for a restart keeps the terminal's ordinary close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneClose {
    Done,
    Stop,
}

static INSTALLED: Mutex<Option<Arc<PaneLauncher>>> = Mutex::new(None);

/// Makes `launcher` the one of the running hub generation (`None` at its end). Each generation
/// installs its own, replacing the previous one.
pub fn install(launcher: Option<Arc<PaneLauncher>>) {
    *INSTALLED.lock().unwrap_or_else(PoisonError::into_inner) = launcher;
}

/// The launcher installed now, lease or not: what a generation compares against when it ends.
pub fn installed() -> Option<Arc<PaneLauncher>> {
    INSTALLED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The launcher of the running hub generation; `None` before one is installed and on a computer
/// that does not hold the supervisor lease, which launches nothing.
pub fn launcher() -> Option<Arc<PaneLauncher>> {
    if !crate::holder::is_holder_now() {
        return None;
    }
    installed()
}

static JOBS: Mutex<Option<Arc<PaneLauncher>>> = Mutex::new(None);

/// [`PaneLauncher::role_root`] of a launcher whose guard state lives in `state_dir`.
pub fn role_root(state_dir: &Path) -> PathBuf {
    state_dir.join("role-panes")
}

/// The folder under [`role_root`] that holds the private working folder of each channel, person
/// and webhook session ([`PaneLauncher::private_folder`]): never the home folder, so a turn
/// deletes only inside its own folder without a rule (decision 7).
pub fn channel_folder(state_dir: &Path) -> PathBuf {
    role_root(state_dir).join("channels")
}

/// Makes `launcher` the one scheduled agent jobs run through (`None` when the scheduler stops).
/// The scheduler installs it on every lease role, over a host that sends as a scheduled job.
pub fn install_jobs(launcher: Option<Arc<PaneLauncher>>) {
    *JOBS.lock().unwrap_or_else(PoisonError::into_inner) = launcher;
}

/// The launcher of this computer's scheduled agent jobs. Unlike [`launcher`] it does not
/// depend on the supervisor lease: an agent job assigned to this computer runs here whether or
/// not it holds the lease (the daemon admits only the job role this way).
pub fn job_launcher() -> Option<Arc<PaneLauncher>> {
    JOBS.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// What the launcher arms a pane's guard with.
#[derive(Clone)]
pub struct GuardContext {
    pub pool: SqlitePool,
    pub state_dir: PathBuf,
    /// The `PATH` an agent gets without the guard.
    pub search_path: OsString,
}

/// One guarded pane: what its guard is renewed with.
#[derive(Clone)]
struct Guarded {
    guard_id: String,
    cwd: String,
    goal_id: Option<String>,
    live_request: LiveRequest,
}

/// A pane the launcher opened, with the id of its guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedGuarded {
    pub pane: LaunchedPane,
    pub guard_id: String,
}

/// Launches guarded panes through one [`PaneHost`]. Shared by every role.
pub struct PaneLauncher {
    host: Arc<dyn PaneHost>,
    guard: GuardContext,
    /// The named memory identity of the owner's sessions ([`Self::with_owner_memory`]).
    owner_memory: String,
    /// Daemon session id of each pane it guards.
    panes: Mutex<HashMap<String, Guarded>>,
}

impl PaneLauncher {
    pub fn new(host: Arc<dyn PaneHost>, guard: GuardContext) -> Self {
        Self {
            host,
            guard,
            owner_memory: OWNER_MEMORY_AGENT.to_owned(),
            panes: Mutex::default(),
        }
    }

    /// Names the owner's memory identity: the one the earlier supervisor core of this bot
    /// remembered under ([`crate::supervisor::memory_name_for`]), so the owner's pane session
    /// keeps what it learned. [`OWNER_MEMORY_AGENT`] (the default bot's) until set.
    pub fn with_owner_memory(mut self, name: String) -> Self {
        self.owner_memory = name;
        self
    }

    pub fn host(&self) -> &Arc<dyn PaneHost> {
        &self.host
    }

    /// The daemon session of the pane whose session holds `credential` (decision 3): the daemon
    /// admits a pane process's tool call only when the caller runs in that pane. `None` for a
    /// credential no pane session holds, or one whose pane is not known yet.
    pub async fn pane_of_credential(&self, credential: &str) -> Option<String> {
        let digest = super::core_tools::digest(credential);
        let pane: String = sqlx::query_scalar(
            "SELECT pane FROM supervisor_pane_credentials WHERE credential_sha256 = ?",
        )
        .bind(&digest[..])
        .fetch_optional(&self.guard.pool)
        .await
        .map_err(|error| tracing::warn!(%error, "a pane credential was not looked up"))
        .ok()??;
        let pane = crate::supervisor::panel_contract::SessionRef::parse(&pane).ok()?;
        (pane.host_id() == crate::agent_control::LOCAL_HOST_ID)
            .then(|| pane.backend_session_id().to_owned())
    }

    /// The hub's own folder for the panes of the supervisor's sessions: the owner session's
    /// memory folder and the private working folder of channel and person sessions live in it,
    /// and the daemon shows those panes in one workspace rooted here instead of a project of
    /// their own (E2E-5).
    pub fn role_root(&self) -> PathBuf {
        role_root(&self.guard.state_dir)
    }

    /// [`channel_folder`] of this launcher's guard state.
    pub fn channel_folder(&self) -> PathBuf {
        channel_folder(&self.guard.state_dir)
    }

    /// The private working folder of the session `session` (R2A-2), made if missing with rights
    /// for the owner's own user only: no other session shares it.
    pub async fn private_folder(&self, session: &str) -> Result<PathBuf, PaneError> {
        let parent = self.channel_folder();
        let folder = parent.join(&super::sha256_hex(session)[..16]);
        let failed = |error: std::io::Error| {
            PaneError::new(
                PANE_HOST_FAILED,
                format!("the session's private folder could not be made: {error}"),
            )
        };
        tokio::fs::create_dir_all(&folder).await.map_err(failed)?;
        #[cfg(unix)]
        for dir in [&parent, &folder] {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .await
                .map_err(failed)?;
        }
        Ok(folder)
    }

    fn spec(&self, cwd: &str, goal_id: Option<String>, live_request: LiveRequest) -> PaneSpec {
        PaneSpec {
            pool: self.guard.pool.clone(),
            state_dir: self.guard.state_dir.clone(),
            search_path: self.guard.search_path.clone(),
            cwd: cwd.to_owned(),
            goal_id,
            live_request,
        }
    }

    /// The environment that runs a pane guarded by `armed`.
    fn guarded_env(&self, armed: &GuardLaunch, env: &mut BTreeMap<String, String>) {
        let mut path = vec![armed.path_prefix.clone()];
        path.extend(std::env::split_paths(&self.guard.search_path));
        if let Ok(joined) = std::env::join_paths(path) {
            env.insert("PATH".to_owned(), joined.to_string_lossy().into_owned());
        }
        for (name, value) in &armed.env {
            env.insert(name.clone(), value.clone());
        }
    }

    /// Opens a guarded pane. `goal_id` is the goal a worker works for; `live_request` names the
    /// message whose turn is live in the pane, `None` between turns and without the lease. The
    /// agent is checked first, then the guard is armed; a launch that fails drops the guard.
    pub async fn launch(
        &self,
        mut launch: PaneLaunch,
        goal_id: Option<String>,
        live_request: LiveRequest,
    ) -> Result<LaunchedGuarded, PaneError> {
        self.host.check_agent(
            &launch.agent,
            launch.model.as_deref(),
            launch.effort.as_deref(),
        )?;
        if launch.memory.runs_for_others() {
            self.host
                .check_isolated(&launch.agent, !launch.mcp_servers.is_empty())?;
        }
        self.bind_memory(&mut launch).await?;
        let spec = self.spec(&launch.cwd, goal_id.clone(), Arc::clone(&live_request));
        let armed = guard::create(spec)
            .await
            .map_err(|error| PaneError::new(GUARD_UNAVAILABLE, error.to_string()))?;
        self.guarded_env(&armed, &mut launch.env);
        let pane = match self.host.launch(&launch).await {
            Ok(pane) => pane,
            Err(error) => {
                guard::drop_pane(&armed.pane_id);
                return Err(error);
            }
        };
        self.lock().insert(
            pane.session_id.clone(),
            Guarded {
                guard_id: armed.pane_id.clone(),
                cwd: launch.cwd.clone(),
                goal_id,
                live_request,
            },
        );
        Ok(LaunchedGuarded {
            pane,
            guard_id: armed.pane_id,
        })
    }

    /// Holds the agent's own memory to `launch.memory`. Only maho's can be bound per launch: its
    /// memory root (`MAHO_MEMORY_HOME`) moves to a folder of the session's own, and the owner's
    /// sessions run in a folder whose project config names his one identity. Any other agent
    /// runs only with [`AgentMemory::Folder`].
    async fn bind_memory(&self, launch: &mut PaneLaunch) -> Result<(), PaneError> {
        let memory_root = self.guard.state_dir.join("agent-memory");
        let root = match &launch.memory {
            AgentMemory::Folder => return Ok(()),
            _ if launch.agent != MEMORY_AGENT => {
                return Err(PaneError::new(
                    AGENT_UNSUPPORTED,
                    format!(
                        "{} cannot be held to {:?} memory at launch; only {MEMORY_AGENT}'s own memory can",
                        launch.agent, launch.memory
                    ),
                ))
            }
            AgentMemory::Owner => {
                let home = self.role_root().join("owner");
                let config = home.join(".omo");
                let failed = |error: std::io::Error| {
                    PaneError::new(
                        PANE_HOST_FAILED,
                        format!("the owner session's memory config could not be written: {error}"),
                    )
                };
                tokio::fs::create_dir_all(&config).await.map_err(failed)?;
                let document =
                    serde_json::json!({ "memory": { "agent": self.owner_memory.as_str() } });
                tokio::fs::write(config.join("omo.jsonc"), document.to_string())
                    .await
                    .map_err(failed)?;
                launch.cwd = home.to_string_lossy().into_owned();
                return Ok(());
            }
            AgentMemory::Session(session) => memory_root
                .join("sessions")
                .join(&super::sha256_hex(session)[..16]),
            AgentMemory::Off => memory_root
                .join("off")
                .join(&super::sha256_hex(&launch.launch_request)[..16]),
        };
        tokio::fs::create_dir_all(&root).await.map_err(|error| {
            PaneError::new(
                PANE_HOST_FAILED,
                format!("the pane's own memory folder could not be made: {error}"),
            )
        })?;
        launch.env.insert(
            "MAHO_MEMORY_HOME".to_owned(),
            root.to_string_lossy().into_owned(),
        );
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Guarded>> {
        self.panes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes over the guard of a pane a previous hub process launched (`guard_id`, stored by its
    /// owner) and renews it for this hub. `Ok(false)` when the guard ended, as it does once its
    /// pane exits.
    pub async fn adopt(
        &self,
        session_id: &str,
        guard_id: &str,
        cwd: &str,
        goal_id: Option<String>,
        live_request: LiveRequest,
    ) -> Result<bool, PaneError> {
        let spec = self.spec(cwd, goal_id.clone(), Arc::clone(&live_request));
        match guard::renew(guard_id, spec).await {
            None => Ok(false),
            Some(Err(error)) => Err(PaneError::new(GUARD_UNAVAILABLE, error.to_string())),
            Some(Ok(_)) => {
                self.lock().insert(
                    session_id.to_owned(),
                    Guarded {
                        guard_id: guard_id.to_owned(),
                        cwd: cwd.to_owned(),
                        goal_id,
                        live_request,
                    },
                );
                Ok(true)
            }
        }
    }

    /// Renews every guard this launcher holds, after a hub start or a daemon handover. Returns the
    /// panes whose guard could not be renewed; their governed commands stay refused.
    pub async fn renew_all(&self) -> Vec<(String, PaneError)> {
        let held: Vec<(String, Guarded)> = self
            .lock()
            .iter()
            .map(|(session, guarded)| (session.clone(), guarded.clone()))
            .collect();
        let mut failed = Vec::new();
        for (session, guarded) in held {
            let spec = self.spec(
                &guarded.cwd,
                guarded.goal_id.clone(),
                Arc::clone(&guarded.live_request),
            );
            match guard::renew(&guarded.guard_id, spec).await {
                Some(Ok(_)) => {}
                Some(Err(error)) => failed.push((
                    session,
                    PaneError::new(GUARD_UNAVAILABLE, error.to_string()),
                )),
                // Its pane exited meanwhile.
                None => {
                    self.lock().remove(&session);
                }
            }
        }
        failed
    }

    /// The pane `session_id` is gone: its guard ends for good.
    pub fn pane_gone(&self, session_id: &str) {
        if let Some(guarded) = self.lock().remove(session_id) {
            guard::drop_pane(&guarded.guard_id);
        }
    }

    /// Closes the pane `session_id` and ends its guard once it is gone.
    pub async fn close(&self, session_id: &str) -> Result<(), PaneError> {
        self.end(session_id, PaneClose::Done).await
    }

    /// [`Self::close`] for a stop of the pane's work: what its agent started ends with it.
    pub async fn stop(&self, session_id: &str) -> Result<(), PaneError> {
        self.end(session_id, PaneClose::Stop).await
    }

    async fn end(&self, session_id: &str, how: PaneClose) -> Result<(), PaneError> {
        self.host.close(session_id, how).await?;
        self.pane_gone(session_id);
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod tests;
