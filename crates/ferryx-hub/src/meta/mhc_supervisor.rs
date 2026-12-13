//! The retained mhc supervisor runtime: one owned `mhc --mode rpc --multi-session` engine over
//! stdio, with role-scoped sessions.
//!
//! - The engine is checked with `get_protocol_info` before anything else is sent. A build that
//!   lacks a required capability is a named [`SupervisorFault::Capability`] and the runtime
//!   performs no automatic action (no session, no prompt) until a relaunch passes the check.
//! - One serialized owner-ingest session learns from owner-authored text. Conversations are
//!   retained per project/channel scope with memory writes denied and the typed work tools on.
//!   [`DECISION_SLOTS`] decision slots run memory-write-denied sessions without effect tools; an
//!   occupied slot never stalls another slot or owner cancellation. A convergence check always
//!   gets a fresh context.
//! - Durable session identities are persisted and verified on resume; a resumed session that
//!   returns another identity is refused. A session the engine closed (for any reason, known or
//!   not, e.g. `idle_evicted` or `host_shutdown`) is resumed on its next use.
//! - The engine's own exit timers are disabled at launch
//!   ([`super::mhc_profile::HOST_LIFECYCLE_ENV`], one day), so the hub decides when the engine
//!   ends. The lead engine sleeps after
//!   [`MhcProfileConfig::idle_sleep`] of continuous idleness with nothing outstanding (no turn,
//!   dialog, waking message, open question or open lane): its stdin is closed, the process ends
//!   and its sessions are kept. A hub-chosen sleep is not an engine fault and schedules no
//!   backoff; the next owner message or waking event relaunches the engine and resumes the same
//!   durable sessions.
//! - Faults are typed and secret-redacted. There is no model fallback: a provider failure is
//!   reported, never answered by another model, and an engine-side model fallback is refused.
//! - Only owner turns whose prompt bytes were never written can survive an engine relaunch.
//!   Written turns have unknown outcomes and are reported, never retransmitted.
//! - One process owns the profile at a time: the exclusive OS lock `<data>/mhc-supervisor.lock`
//!   is taken before the launch and released only once the owned child is reaped. A successor
//!   (a handover's new daemon) waits a bounded time for it, then reports
//!   [`SupervisorFault::ProfileBusy`] with nothing launched or sent.
//! - Teardown: the engine lives as long as a hub generation supervises it. When that
//!   generation ends (hub stop, handover retirement) the engine's stdin is closed, it gets
//!   [`SHUTDOWN_GRACE`] to exit, then it is killed and reaped; no call relaunches it until the
//!   next generation supervises again. A process that never owned the engine (the MCP server)
//!   reports [`SupervisorFault::NotRunning`] instead of using another model.
mod compaction;
pub mod pending;
mod work_tools;

pub use work_tools::{WorkScopeKind, WorkToolRouter};

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

use super::mhc_fault::{redact, SupervisorFault, TurnContext, TurnFault};
use super::mhc_profile::{
    profile_lock_held, ConversationScope, MhcProfile, MhcProfileConfig, PersistedSession,
    ProfileLock, RoleSpec, SessionRole, SessionStore, CLIENT_CAPABILITIES, DECISION_SLOTS,
};
use super::mhc_stdio::{
    BoxedReader, BoxedWriter, RequestError, StdioClient, WORK_REPLY_REQUEST, WORK_SEQUENCE_FIELD,
};
use crate::error::HubError;
use crate::lanes::kibitzer::ModelTurn;
use crate::supervisor::panel_contract::{FleetSession, PendingPrompt, SessionControl, SessionRef};

/// First relaunch delay after a failed launch or an early exit; doubled per failure up to
/// [`MAX_BACKOFF`].
pub const MIN_BACKOFF: Duration = Duration::from_secs(5);
pub const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// How long a stopping engine gets to exit after its stdin closes before it is killed.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// How long a killed engine gets to be reaped before its profile lock is released anyway.
pub const KILL_WAIT: Duration = Duration::from_secs(5);
/// An engine that exits sooner than this after its launch counts as a failed launch for the
/// relaunch backoff; one that ran longer resets the backoff.
pub const STABLE_UPTIME: Duration = Duration::from_secs(60);
/// Retry interval while another supervisor holds the profile lock.
const PROFILE_LOCK_POLL: Duration = Duration::from_millis(250);
/// Work-tool requests answered at once; further requests wait in the bounded work queue.
const MAX_WORK_IN_FLIGHT: usize = 8;
/// [`SupervisorHealth::detail`] of a lead that slept after an idle stretch.
const SLEEP_DETAIL: &str = "slept after an idle stretch; its sessions are kept";
/// [`Inner::run_state`] once the engine is stopped with the hub. `0` is unsupervised use
/// (tests, a direct start); any other value is the token of the supervising generation.
const STOPPED: u64 = u64::MAX;
const MAX_TURN_TEXT_BYTES: usize = 1024 * 1024;
const MAX_TURN_EVENTS: usize = 100_000;
/// Engine calls kept in memory while no usage sink is set.
const UNRECORDED_KEPT: usize = 256;
const DIALOG_METHODS: [&str; 6] = [
    "select",
    "confirm",
    "input",
    "editor",
    "question",
    "custom_unsupported",
];

/// Resolves when the owned engine process exits; `Some(true)` for a clean exit.
pub type ExitFuture = Pin<Box<dyn Future<Output = Option<bool>> + Send>>;

struct TurnLink<'a> {
    cancel: &'a mut watch::Receiver<u64>,
    epoch: u64,
    caller: &'a mut oneshot::Sender<TurnResult>,
}

/// A started engine: its stdout and stdin, and the owned process identity when there is one.
/// `exited` resolves once the owned process is reaped; sending on (or dropping) `kill` kills
/// it first.
pub struct Launched {
    pub reader: BoxedReader,
    pub writer: BoxedWriter,
    pub pid: Option<u32>,
    pub exited: Option<ExitFuture>,
    pub kill: Option<oneshot::Sender<()>>,
}

/// Starts the engine. Production spawns the owned child; tests script a stdio peer.
#[async_trait]
pub trait EngineLauncher: Send + Sync {
    async fn launch(&self, profile: &MhcProfile) -> Result<Launched, SupervisorFault>;
}

/// Spawns `mhc` with [`super::mhc_profile::LAUNCH_ARGS`] and the hub child environment, in the
/// profile directory, with piped stdio and stderr in an owner-only log.
pub struct ProcessLauncher {
    search_path: Option<OsString>,
    pathext: Option<OsString>,
}

impl Default for ProcessLauncher {
    fn default() -> Self {
        Self {
            search_path: None,
            pathext: crate::child_env::platform_pathext(),
        }
    }
}

/// What [`ProcessLauncher`] runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Set on top of the hub child environment.
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
}

impl ProcessLauncher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolves the executable on `path` with `pathext` instead of the hub child PATH.
    pub fn with_search_path(path: OsString, pathext: Option<OsString>) -> Self {
        Self {
            search_path: Some(path),
            pathext,
        }
    }

    fn resolve(&self, program: &str) -> Option<PathBuf> {
        let pathext = self.pathext.as_deref();
        match &self.search_path {
            Some(path) => crate::child_env::which_with_pathext(program, path, pathext),
            None => crate::child_env::which_with_pathext(
                program,
                crate::child_env::child_path(),
                pathext,
            ),
        }
    }

    pub fn spec(&self, profile: &MhcProfile) -> Result<LaunchSpec, SupervisorFault> {
        // The live launcher resolves the binary at every launch, so an mhc installed by hub
        // setup after the engine was built is used by the next (re)launch without a restart. A
        // launcher with an explicit search path (tests) resolves the configured name only.
        let binary = match self.search_path {
            None => super::supervisor::current_mhc_bin(&profile.config.binary),
            Some(_) => profile.config.binary.clone(),
        };
        let program = self
            .resolve(&binary)
            .ok_or_else(|| SupervisorFault::missing_executable(&binary))?;
        Ok(LaunchSpec {
            program,
            args: profile.launch_args(),
            env: profile.launch_env(),
            cwd: profile.cwd().to_path_buf(),
        })
    }
}

#[async_trait]
impl EngineLauncher for ProcessLauncher {
    async fn launch(&self, profile: &MhcProfile) -> Result<Launched, SupervisorFault> {
        let spec = self.spec(profile)?;
        profile
            .prepare()
            .map_err(|error| SupervisorFault::launch(&format!("profile directory: {error}")))?;
        let mut command = crate::child_env::command(&spec.program);
        command
            .args(&spec.args)
            .envs(spec.env.iter().map(|(key, value)| (key, value)))
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(target_os = "linux")]
        {
            let parent_pid = unsafe { libc::getpid() };
            // SAFETY: runs after fork() and calls only async-signal-safe syscalls.
            unsafe {
                command.pre_exec(move || {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    if libc::getppid() != parent_pid {
                        libc::raise(libc::SIGKILL);
                    }
                    Ok(())
                });
            }
        }
        match profile.open_log() {
            Some(log) => command.stderr(log),
            None => command.stderr(Stdio::null()),
        };
        let mut child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                SupervisorFault::missing_executable(&profile.config.binary)
            } else {
                SupervisorFault::launch(&error.to_string())
            }
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| SupervisorFault::launch("engine stdin was not piped"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SupervisorFault::launch("engine stdout was not piped"))?;
        let pid = child.id();
        if let Some(pid) = pid {
            if let Err(error) = profile.record_pid(pid) {
                tracing::warn!(%error, pid, "mhc supervisor pid was not recorded");
            }
        }
        let (kill, killed) = oneshot::channel::<()>();
        let exited: ExitFuture = Box::pin(async move {
            let waited = tokio::select! {
                status = child.wait() => Some(status),
                _ = killed => None,
            };
            let status = match waited {
                Some(status) => status,
                // Asked to stop, or every handle on the engine is gone: kill the whole
                // process group (created by `process_group(0)`) so grandchild tool processes
                // do not survive as orphans, then kill and reap the direct child.
                None => {
                    #[cfg(unix)]
                    if let Some(pgid) = pid.and_then(|p| i32::try_from(p).ok()).filter(|&p| p > 0) {
                        unsafe {
                            libc::kill(-pgid, libc::SIGKILL);
                        }
                    }
                    let _ = child.kill().await;
                    child.wait().await
                }
            };
            status.ok().map(|status| status.success())
        });
        Ok(Launched {
            reader: Box::new(stdout),
            writer: Box::new(stdin),
            pid,
            exited: Some(exited),
            kill: Some(kill),
        })
    }
}

/// What `get_protocol_info` reported. `server_version` is informational only and never
/// compared (development builds report a placeholder).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolInfo {
    pub protocol_version: u64,
    pub server_version: Option<String>,
    pub capabilities: Vec<String>,
}

pub fn parse_protocol_info(data: &Value) -> Result<ProtocolInfo, SupervisorFault> {
    let protocol_version = data
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .filter(|version| *version >= 1)
        .ok_or_else(|| SupervisorFault::protocol("get_protocol_info has no protocolVersion >= 1"))?;
    if data.get("mode").and_then(Value::as_str) != Some("multi") {
        return Err(SupervisorFault::protocol(
            "the engine is not a multi-session host",
        ));
    }
    let capabilities = data
        .get("capabilities")
        .and_then(Value::as_array)
        .ok_or_else(|| SupervisorFault::protocol("get_protocol_info has no capabilities list"))?
        .iter()
        .map(|name| {
            name.as_str()
                .map(str::to_owned)
                .ok_or_else(|| SupervisorFault::protocol("a capability is not a string"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ProtocolInfo {
        protocol_version,
        server_version: data
            .get("serverVersion")
            .and_then(Value::as_str)
            .map(str::to_owned),
        capabilities,
    })
}

fn request_fault(operation: &str, error: RequestError) -> SupervisorFault {
    match error {
        RequestError::Gone(reason) => SupervisorFault::engine_exited(&reason),
        RequestError::Timeout => SupervisorFault::timeout(operation),
        RequestError::Refused {
            command,
            error,
            code,
        } => SupervisorFault::from_refusal(&command, &error, code.as_deref()),
    }
}

/// Runtime state of the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthState {
    Stopped,
    /// Another supervisor still owns the profile lock; the launch waits for it to end.
    Waiting,
    Ready,
    /// The hub ended the engine after an idle stretch and kept its sessions. Not a fault and
    /// not a backoff: the next owner message or waking event relaunches it.
    Sleeping,
    /// The last launch failed; [`SupervisorHealth::fault`] names why. No automatic action runs.
    Degraded,
    /// The engine exited; the next use relaunches it.
    Exited,
}

impl HealthState {
    /// The state may take new work: a ready engine serves it now, and a sleeping or cleanly
    /// exited one relaunches on the next use (a hub-chosen sleep or exit is not a fault).
    pub fn takes_new_work(self) -> bool {
        matches!(self, Self::Ready | Self::Sleeping | Self::Exited)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorHealth {
    pub state: HealthState,
    /// Increments with every successful launch.
    pub generation: u64,
    pub pid: Option<u32>,
    pub capabilities: Vec<String>,
    pub server_version: Option<String>,
    pub fault: Option<SupervisorFault>,
    /// Redacted exit reason of the last engine.
    pub detail: Option<String>,
    /// Decisions waiting for a free decision slot.
    pub queued_decisions: usize,
}

impl SupervisorHealth {
    fn stopped() -> Self {
        Self {
            state: HealthState::Stopped,
            generation: 0,
            pid: None,
            capabilities: Vec::new(),
            server_version: None,
            fault: None,
            detail: None,
            queued_decisions: 0,
        }
    }
}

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
}

/// A work-tool call with the scope the hub resolved for the calling conversation. Actor,
/// grant and source message are derived by the service from that scope, never from the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkToolRequest {
    pub request_id: String,
    pub scope: ConversationScope,
    /// The caller's token of the conversation turn that emitted the request
    /// ([`MhcSupervisor::converse_in_turn`]); a request from any other turn is never passed on.
    pub turn: Option<u64>,
    /// The engine advertised [`crate::meta::mhc_profile::WORK_CORRECT_CAPABILITY`]: it has a
    /// tool that sends `correct`, so a submit in a thread with running work is refused and
    /// sent there instead. Without it a follow-up is admitted as new work, as before.
    pub engine_corrects: bool,
    pub call: WorkToolCall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkToolRejection {
    pub code: String,
    pub message: String,
}

impl WorkToolRejection {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.to_owned(),
            message: redact(message),
        }
    }
}

/// The supervisor service side of the typed work tools. The result is the persisted receipt
/// the conversation reports; execution happens only behind the hub's authorization boundary.
#[async_trait]
pub trait WorkToolHandler: Send + Sync {
    async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection>;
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

/// Lines `read_session` returns when the call names none.
pub const DEFAULT_READ_LINES: usize = 40;
/// Most lines one `read_session` call may return.
pub const MAX_READ_LINES: usize = 400;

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

pub(crate) fn parse_work_call(data: &Value) -> Result<WorkToolCall, WorkToolRejection> {
    let payload = data.get("payload").cloned().unwrap_or(Value::Null);
    let invalid = |error: serde_json::Error| {
        WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
    };
    match data.get("action").and_then(Value::as_str) {
        Some("submit") => {
            let payload: SubmitPayload = serde_json::from_value(payload).map_err(invalid)?;
            Ok(WorkToolCall::Submit {
                title: payload.title,
                requirements: payload.requirements,
                worker: payload.worker.unwrap_or(WorkerPreference::Any),
                project: payload.project,
                cwd: payload.cwd,
                checks: payload.checks,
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
        Some(action) if crate::secretary::is_action(action) => {
            crate::secretary::parse(action, payload).map(WorkToolCall::Secretary)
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
                    .map_err(|reason| WorkToolRejection::new("SUPERVISOR_ANSWER_REFUSED", &reason))?;
                self.control
                    .answer(&session_ref, &prompt_id, screen_revision.as_deref(), option_index)
                    .await
                    .map_err(failed)?;
                Ok(json!({ "ok": true, "sessionRef": session_ref, "optionIndex": option_index }))
            }
            WorkToolCall::SendToSession { session_ref, text } => {
                self.control.send(&session_ref, &text).await.map_err(failed)?;
                Ok(json!({ "ok": true, "sessionRef": session_ref }))
            }
            WorkToolCall::StopSession { session_ref } => {
                self.control.stop(&session_ref).await.map_err(failed)?;
                Ok(json!({ "ok": true, "sessionRef": session_ref }))
            }
            WorkToolCall::Submit { .. }
            | WorkToolCall::Status { .. }
            | WorkToolCall::Correct { .. }
            | WorkToolCall::RecommendOption { .. }
            | WorkToolCall::Secretary(_) => Err(
                WorkToolRejection::new("SUPERVISOR_WORK_INVALID", "not a session tool"),
            ),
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
    async fn ingest_owner_text(&self, source_message_id: &str, text: &str) -> Result<IngestOutcome, SupervisorFault>;
}

#[async_trait]
impl OwnerMemory for MhcSupervisor {
    async fn memory_request(&self, name: &str, data: Value) -> Result<Value, MemoryRequestError> {
        self.owner_memory(name, data).await
    }

    async fn ingest_owner_text(&self, source_message_id: &str, text: &str) -> Result<IngestOutcome, SupervisorFault> {
        self.ingest_owner(source_message_id, text).await
    }
}

/// What an owner ingest did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    Learned { reply: String },
    /// The source message was already ingested; nothing was sent.
    Duplicate,
}

#[derive(Debug, Clone)]
struct OpenSession {
    handle: String,
    durable_id: String,
}

struct Engine {
    client: Arc<StdioClient>,
    generation: u64,
    pid: Option<u32>,
    info: ProtocolInfo,
    /// Live routing handles of durable roles.
    handles: Mutex<HashMap<String, OpenSession>>,
    /// True when there is an owned process to wait for and kill.
    owned: bool,
    /// Kills the owned process; its exit watcher reaps it.
    kill: Mutex<Option<oneshot::Sender<()>>>,
    /// Turns true when the owned process was reaped.
    exited: watch::Receiver<bool>,
    /// The cross-process profile lock, held until the owned process is reaped.
    lock: Mutex<Option<ProfileLock>>,
    launched_at: tokio::time::Instant,
}

impl Engine {
    fn handles(&self) -> MutexGuard<'_, HashMap<String, OpenSession>> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The live handle of a role, unless the engine closed it (for any reason).
    fn live_handle(&self, key: &str) -> Option<OpenSession> {
        let mut handles = self.handles();
        let open = handles.get(key)?.clone();
        if let Some(reason) = self.client.closed_reason(&open.handle) {
            tracing::info!(role = key, reason = %redact(&reason), "the engine closed a supervisor session; it resumes on next use");
            handles.remove(key);
            self.client.forget_closed(&open.handle);
            return None;
        }
        Some(open)
    }

    fn forget(&self, key: &str) {
        self.handles().remove(key);
    }

    /// Closes stdin so the engine's stdio host ends on its own, waits up to `grace` for the
    /// owned process to exit (or, with no owned process, for its stdout to close), then kills
    /// and reaps whatever is left (bounded by [`KILL_WAIT`]). The profile lock is released only
    /// after that. Calling it again is harmless.
    async fn terminate(&self, grace: Duration) {
        self.client.close();
        if tokio::time::timeout(grace, self.ended()).await.is_err() {
            tracing::warn!(generation = self.generation, pid = ?self.pid, "mhc supervisor engine did not exit after stdin closed; it is killed");
            self.kill();
            if tokio::time::timeout(KILL_WAIT, self.ended()).await.is_err() {
                tracing::error!(generation = self.generation, pid = ?self.pid, "mhc supervisor engine was not reaped after the kill; its profile lock is released anyway");
            }
        }
        drop(
            self.lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }

    /// Resolves once the owned process was reaped, or with none, once its stdout closed.
    async fn ended(&self) {
        if self.owned {
            let mut exited = self.exited.clone();
            let _ = exited.wait_for(|done| *done).await;
        } else {
            self.client.closed().await;
        }
    }

    fn kill(&self) {
        let kill = self
            .kill
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(kill) = kill {
            let _ = kill.send(());
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // The last handle went without a terminate: kill the owned process, and keep the
        // profile lock until it is reaped so no successor launches beside it.
        let kill = self
            .kill
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(kill) = kill {
            let _ = kill.send(());
        }
        let lock = self
            .lock
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let (true, Some(lock)) = (self.owned, lock) {
            let mut exited = self.exited.clone();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = tokio::time::timeout(KILL_WAIT, exited.wait_for(|done| *done)).await;
                    drop(lock);
                });
            }
        }
    }
}

struct EngineState {
    current: Option<Arc<Engine>>,
    generation: u64,
    last_fault: Option<SupervisorFault>,
    retry_at: Option<tokio::time::Instant>,
    backoff: Duration,
}

/// Exclusive use of one role's context for one turn, released after any abort drain.
enum Lease {
    Slot {
        _permit: OwnedSemaphorePermit,
        slot: usize,
        inner: Arc<Inner>,
    },
    /// Held only so its drop releases the role's exclusive context.
    Exclusive { _guard: OwnedMutexGuard<()> },
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Runs before the permit is released, so the next holder finds the slot free.
        if let Lease::Slot { slot, inner, .. } = self {
            inner.free_slots().push(*slot);
        }
    }
}

/// A turn that must be aborted, drained or closed after its caller got the outcome.
struct Cleanup {
    engine: Arc<Engine>,
    handle: String,
    events: mpsc::UnboundedReceiver<Value>,
    abort: bool,
    close: bool,
    /// The turn's outcome is unknown (a prompt that may still be accepted late, or one the
    /// engine queued or handled instead of starting): a durable role forgets its handle and
    /// the session is closed, so nothing of this turn can reach the role's next turn.
    reset: bool,
}

enum Step {
    More,
    Settled(Result<String, SupervisorFault>),
    Closed(String),
    Refuse(SupervisorFault),
}

#[derive(Default)]
struct TurnCollector {
    text: String,
    error: Option<String>,
    events: usize,
    /// Usage summed over every assistant message of the turn; unreported counts stay unknown.
    usage: crate::usage::TokenUsage,
    /// Provider and model the engine reported answering with (the last assistant message).
    provider: Option<String>,
    model: Option<String>,
    /// The configured policy the answer must come from; `None` is the engine default.
    expected: Option<(String, String)>,
    /// Owner-pinned `provider/model` of the lane, checked against the engine's report.
    pinned: Option<String>,
}

fn assistant_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

impl TurnCollector {
    fn observe(&mut self, event: &Value) -> Step {
        self.events += 1;
        if self.events > MAX_TURN_EVENTS {
            return Step::Refuse(SupervisorFault::protocol("the turn exceeded the event limit"));
        }
        match event.get("type").and_then(Value::as_str) {
            Some("message_end") => {
                let Some(message) = event.get("message") else {
                    return Step::More;
                };
                if message.get("role").and_then(Value::as_str) != Some("assistant") {
                    return Step::More;
                }
                if let Some(usage) = message.get("usage") {
                    self.usage.add_engine_usage(usage);
                }
                let text_of = |key: &str| {
                    message
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                };
                if let Some(provider) = text_of("provider") {
                    self.provider = Some(provider);
                }
                if let Some(model) = text_of("model") {
                    self.model = Some(model);
                }
                // No silent routing change: an answer from another provider or model than the
                // configured policy is discarded, whatever made the engine switch.
                if let (Some((provider, model)), Some(seen_provider), Some(seen_model)) =
                    (&self.expected, &self.provider, &self.model)
                {
                    if seen_provider != provider || seen_model != model {
                        return Step::Refuse(SupervisorFault::provider(&format!(
                            "the engine answered with {seen_provider}/{seen_model}, not the configured {provider}/{model}; the turn was discarded"
                        )));
                    }
                }
                if let Some(pinned) = &self.pinned {
                    let reported = self.model.as_deref().map(|model| {
                        match self.provider.as_deref() {
                            Some(provider) if !provider.is_empty() => format!("{provider}/{model}"),
                            _ => model.to_owned(),
                        }
                    });
                    if let Err(error) = crate::spend_guard::check_model_pin(
                        Some(pinned), reported.as_deref(),
                    ) {
                        return Step::Refuse(SupervisorFault::provider(&error.to_string()));
                    }
                }
                match message.get("stopReason").and_then(Value::as_str) {
                    Some("error" | "aborted") => {
                        self.error = Some(
                            message
                                .get("errorMessage")
                                .and_then(Value::as_str)
                                .unwrap_or("the engine ended the turn with an error")
                                .to_owned(),
                        );
                    }
                    _ => {
                        let text = assistant_text(message);
                        if text.len() > MAX_TURN_TEXT_BYTES {
                            return Step::Refuse(SupervisorFault::protocol(
                                "the assistant text exceeds the size limit",
                            ));
                        }
                        self.text = text;
                        self.error = None;
                    }
                }
                Step::More
            }
            // The engine substituted a model: the plan forbids any fallback, so the answer is
            // discarded rather than attributed to the configured model.
            // Any model change outside the configured chain is a spend refusal, not a retry.
            Some("model_changed") => {
                let model = event.get("model").and_then(|m| {
                    m.get("id").and_then(Value::as_str).or_else(|| m.as_str())
                }).unwrap_or_default();
                if crate::spend_guard::refuse_model_switch(model).is_err() {
                    return Step::Refuse(SupervisorFault::provider(&format!(
                        "the engine fell back to {model} outside the configured fallback chain; the turn was discarded"
                    )));
                }
                Step::More
            }
            Some("agent_settled") => Step::Settled(match self.error.take() {
                Some(error) => Err(SupervisorFault::from_turn_error(&error)),
                None => Ok(std::mem::take(&mut self.text)),
            }),
            Some("session_closed") => Step::Closed(
                event
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unspecified")
                    .to_owned(),
            ),
            _ => Step::More,
        }
    }
}

/// True when a session record was emitted before the response that started a prompt (both
/// carry the reader's [`WORK_SEQUENCE_FIELD`] position). A record without a position is kept.
fn before_start(event: &Value, accepted_at: u64) -> bool {
    event
        .get(WORK_SEQUENCE_FIELD)
        .and_then(Value::as_u64)
        .is_some_and(|position| position < accepted_at)
}

/// A dialog a supervisor session raised is cancelled: nobody answers it, and no decision may
/// wait on a person.
fn ui_cancellation(event: &Value) -> Option<Value> {
    if event.get("type").and_then(Value::as_str) != Some("extension_ui_request") {
        return None;
    }
    let method = event.get("method").and_then(Value::as_str)?;
    if !DIALOG_METHODS.contains(&method) {
        return None;
    }
    let id = event.get("id")?;
    Some(json!({"type": "extension_ui_response", "id": id, "cancelled": true}))
}

/// Resolves when the cancel epoch moves past `epoch`; never when `enabled` is false.
async fn cancel_signal(cancel: &mut watch::Receiver<u64>, epoch: u64, enabled: bool) {
    if !enabled {
        return std::future::pending().await;
    }
    loop {
        if *cancel.borrow_and_update() != epoch {
            return;
        }
        if cancel.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

fn cleanup(
    engine: Arc<Engine>,
    handle: String,
    events: mpsc::UnboundedReceiver<Value>,
    abort: bool,
    close: bool,
    reset: bool,
) -> Option<Cleanup> {
    (abort || close || reset).then_some(Cleanup {
        engine,
        handle,
        events,
        abort,
        close,
        reset,
    })
}

/// The `provider/model` id of a role's route, as the availability breaker keys it.
fn route_id(provider: &str, model: &str) -> String {
    if provider.trim().is_empty() {
        model.trim().to_owned()
    } else {
        format!("{}/{}", provider.trim(), model.trim())
    }
}

/// mhc runs a prompt that starts with `/` as a slash command (`/model` would switch the
/// supervisor's model) instead of a turn; a leading space keeps such text an ordinary turn.
/// A prompt that trims to a bare `.` is mhc's manual-continue shortcut ("resume the most
/// recent intent") on any session with history. mhc trims before comparing, so a space does
/// not escape it; the dot is sent quoted instead.
fn escape_command(message: &str) -> Cow<'_, str> {
    if message.trim() == "." {
        Cow::Borrowed("\".\"")
    } else if message.starts_with('/') {
        Cow::Owned(format!(" {message}"))
    } else {
        Cow::Borrowed(message)
    }
}

/// Work the hub must keep the lead awake for. The lead engine may sleep only when none of it
/// exists: an open lane, an open owner question or a waking message nobody consumed yet. A
/// dialog or approval the engine is waiting on is part of the turn that asked for it, so the
/// turn in flight ([`Awake`]) already covers it.
#[async_trait]
pub trait LeadActivity: Send + Sync {
    /// Why the lead must stay awake, or `None` when nothing is outstanding. An unreadable state
    /// is an error: the lead never sleeps on a state the hub could not read.
    async fn outstanding(&self) -> Result<Option<&'static str>, HubError>;
}

/// [`LeadActivity`] over the hub's SQLite pool: open lanes, open owner questions, pending
/// approvals and pending wakes. The queries read only; nothing is written by a sleep check. An
/// engine dialog is not read here: it is asked and answered inside the turn that opened it, so
/// the turn in flight ([`Awake`]) already keeps the lead awake.
#[derive(Clone)]
pub struct SqliteLeadActivity {
    pool: sqlx::SqlitePool,
}

impl SqliteLeadActivity {
    pub fn new(pool: sqlx::SqlitePool) -> Self {
        Self { pool }
    }

    async fn exists(&self, query: &str) -> Result<bool, HubError> {
        let found: i64 = sqlx::query_scalar(query).fetch_one(&self.pool).await?;
        Ok(found != 0)
    }
}

#[async_trait]
impl LeadActivity for SqliteLeadActivity {
    async fn outstanding(&self) -> Result<Option<&'static str>, HubError> {
        if self
            .exists(
                "SELECT EXISTS(SELECT 1 FROM lanes WHERE status NOT IN ('verified_done','closed','failed'))",
            )
            .await?
        {
            return Ok(Some("open lane"));
        }
        if self
            .exists("SELECT EXISTS(SELECT 1 FROM supervisor_questions WHERE status = 'open')")
            .await?
        {
            return Ok(Some("open owner question"));
        }
        // An approval the owner has not answered yet: the lead is waiting on the owner, not idle.
        // Scoped to the owner-facing origins, so a stale legacy proposal (a loop or github row no
        // lead ever sees) can never hold the engine awake forever.
        if self
            .exists(
                "SELECT EXISTS(SELECT 1 FROM action_proposals
                 WHERE state = 'pending'
                   AND origin IN ('inbox','engine_approval','tool_approval'))",
            )
            .await?
        {
            return Ok(Some("pending approval"));
        }
        if self
            .exists("SELECT EXISTS(SELECT 1 FROM supervisor_pending_wakes WHERE consumed_at IS NULL)")
            .await?
        {
            return Ok(Some("pending waking message"));
        }
        if self
            .exists("SELECT EXISTS(SELECT 1 FROM supervisor_wake_turns WHERE state = 'pending')")
            .await?
        {
            return Ok(Some("pending waking message"));
        }
        Ok(None)
    }
}

/// One turn (and any dialog inside it) in flight: the lead never sleeps while one is, and its
/// idle clock restarts when the turn ends.
struct Awake {
    inner: Arc<Inner>,
}

impl Awake {
    fn enter(inner: Arc<Inner>) -> Self {
        inner.in_flight.fetch_add(1, Ordering::SeqCst);
        inner.note_activity();
        Self { inner }
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        self.inner.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.inner.note_activity();
    }
}

/// How one engine's watch ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeadWatch {
    /// The hub ended it after an idle stretch; its sessions are kept.
    Slept,
    /// Its transport ended on its own, or the runtime stopped.
    Ended,
}

struct Inner {
    profile: MhcProfile,
    launcher: Arc<dyn EngineLauncher>,
    store: Mutex<SessionStore>,
    engine: tokio::sync::Mutex<EngineState>,
    health: watch::Sender<SupervisorHealth>,
    slots: Arc<Semaphore>,
    free_slots: Mutex<Vec<usize>>,
    /// Held across a whole owner ingest (dedupe check, turn, record).
    ingest_order: tokio::sync::Mutex<()>,
    /// Held by the ingest turn until any abort drain is done.
    ingest_session: Arc<tokio::sync::Mutex<()>>,
    conversations: Mutex<HashMap<String, ConversationEntry>>,
    /// The turn each conversation is running, by conversation key.
    live: Mutex<HashMap<String, LiveTurn>>,
    turn_serial: AtomicU64,
    cancel: watch::Sender<u64>,
    /// The installed work-tool handler, with the supervisor runtime of the hub generation that
    /// installed it (whose turns its tools look a request's turn token up in).
    work: RwLock<(Arc<dyn WorkToolHandler>, Arc<crate::supervisor::SupervisorRuntime>)>,
    /// Decisions waiting for a slot; mirrored in [`SupervisorHealth::queued_decisions`].
    queued: AtomicUsize,
    /// `0` unsupervised, [`STOPPED`] after teardown, otherwise the supervising token.
    run_state: AtomicU64,
    next_token: AtomicU64,
    /// Where every engine call is recorded (`supervisor_model_calls`), with the hub
    /// generation whose role health each call is observed against; set by each generation.
    usage: RwLock<Option<(sqlx::SqlitePool, Arc<crate::supervisor::SupervisorRuntime>)>>,
    /// The bounded recovery summary injected into the lead's conversation context.
    lead_recovery: RwLock<Option<String>>,
    /// Calls the sink did not take (no pool yet, or a failed write), kept for inspection.
    unrecorded: Mutex<Vec<crate::usage::ModelCall>>,
    /// The spend guard shares the usage sink's pool: offers, fences and quota blocks are
    /// persisted beside the call log. `None` (tests, direct use) refuses no turn.
    spend: RwLock<Option<sqlx::SqlitePool>>,
    /// Turns in flight; the lead never sleeps while one is.
    in_flight: AtomicUsize,
    /// Bumped by every turn start and end and by every [`MhcSupervisor::poke_lead`]: each one
    /// restarts the lead's idle window. A watcher subscribes before it checks anything, so no
    /// bump can be lost between a check and a wait.
    activity: watch::Sender<u64>,
    /// What the hub knows must keep the lead awake; `None` is nothing outstanding.
    lead_activity: RwLock<Option<Arc<dyn LeadActivity>>>,
}

/// One conversation's scope and the lock serialising its turns.
type ConversationEntry = (ConversationScope, Arc<tokio::sync::Mutex<()>>);

/// The turn a conversation is running. A work request the engine emitted after `since` (the
/// transport position read just before the turn's prompt was sent) belongs to it and carries
/// its `token`. An earlier turn of the conversation was settled or drained before this one
/// took the conversation lock, so its requests precede `since` and are refused.
struct LiveTurn {
    serial: u64,
    token: Option<u64>,
    since: Option<u64>,
}

/// Ends a conversation's live turn when its caller is done or gone; never a later turn's.
struct LiveGuard {
    inner: Arc<Inner>,
    key: String,
    serial: u64,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        let mut live = self.inner.live();
        if live.get(&self.key).is_some_and(|turn| turn.serial == self.serial) {
            live.remove(&self.key);
        }
    }
}

type TurnResult = Result<String, SupervisorFault>;

/// What a caller gets from its turn's task. A task that ended without sending (it panicked, or
/// was dropped) is [`SupervisorFault::TaskLost`]: a failed call that its caller backs off from,
/// never the hub's cancellation.
fn turn_outcome(received: Result<TurnResult, oneshot::error::RecvError>) -> TurnResult {
    const LOST: &str = "the turn's task ended without an outcome";
    received.unwrap_or_else(|_| Err(SupervisorFault::task_lost(LOST)))
}

/// Counts one decision as queued for a slot until dropped.
struct Queued<'a> {
    inner: &'a Inner,
}

impl<'a> Queued<'a> {
    fn enter(inner: &'a Inner) -> Self {
        let queued = inner.queued.fetch_add(1, Ordering::SeqCst) + 1;
        inner
            .health
            .send_modify(|health| health.queued_decisions = queued);
        Self { inner }
    }
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        let queued = self.inner.queued.fetch_sub(1, Ordering::SeqCst) - 1;
        self.inner
            .health
            .send_modify(|health| health.queued_decisions = queued);
    }
}

impl Inner {
    fn store(&self) -> MutexGuard<'_, SessionStore> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn free_slots(&self) -> MutexGuard<'_, Vec<usize>> {
        self.free_slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn conversations(&self) -> MutexGuard<'_, HashMap<String, ConversationEntry>> {
        self.conversations.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn live(&self) -> MutexGuard<'_, HashMap<String, LiveTurn>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn work_handler(&self) -> Arc<dyn WorkToolHandler> {
        Arc::clone(&self.work.read().unwrap_or_else(PoisonError::into_inner).0)
    }

    /// Records one finished engine call. It never delays the turn's caller: the write runs in
    /// its own task. Without a sink the call is kept in memory (bounded) instead of dropped.
    fn meter(&self, call: crate::usage::ModelCall) {
        tracing::info!(
            role = %call.role,
            cause = %call.cause.cause,
            purpose = ?call.cause.purpose,
            goal = ?call.cause.goal_id,
            outcome = %call.outcome,
            input = ?call.usage.input,
            output = ?call.usage.output,
            cache_read = ?call.usage.cache_read,
            "supervisor engine call"
        );
        let pool = self
            .usage
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match pool {
            Some((pool, runtime)) => {
                tokio::spawn(async move {
                    if let Err(error) = crate::usage::record_call(&pool, runtime.roles(), &call).await {
                        tracing::warn!(%error, "a supervisor engine call was not recorded");
                    }
                });
            }
            None => {
                let mut kept = self.unrecorded.lock().unwrap_or_else(PoisonError::into_inner);
                if kept.len() >= UNRECORDED_KEPT {
                    kept.remove(0);
                }
                kept.push(call);
            }
        }
    }

    /// The spend-guard pool, when the hub has installed one.
    fn spend_pool(&self) -> Option<sqlx::SqlitePool> {
        self.spend.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Records an mhc spend offer and fences the role at the third offer in ten minutes.
    fn record_spend_offer(&self, role: &str, refusal: crate::spend_guard::Refusal, event: &Value) {
        let Some(pool) = self.spend_pool() else { return };
        let id = crate::spend_guard::offer_id(event);
        let detail = event.get("message").and_then(Value::as_str).unwrap_or_default().to_owned();
        let now = chrono::Utc::now().timestamp_millis();
        let role = role.to_owned();
        tokio::spawn(async move {
            match crate::spend_guard::record_offer(&pool, &role, refusal, id.as_deref(), &detail, now).await {
                Ok(true) => tracing::warn!(%role, kind = refusal.as_str(), "three spend offers in ten minutes; the session is fenced"),
                Ok(false) => tracing::info!(%role, kind = refusal.as_str(), "a spend offer was cancelled"),
                Err(error) => tracing::warn!(%error, %role, "a spend offer could not be recorded"),
            }
        });
    }

    /// Fences the role's session when the provider signals overage.
    fn fence_overage(&self, role: &str, event: &Value) {
        let Some(pool) = self.spend_pool() else { return };
        let reason = event.get("message").and_then(Value::as_str).unwrap_or("overage");
        let role = role.to_owned();
        let reason = reason.to_owned();
        tokio::spawn(async move {
            let now = chrono::Utc::now().timestamp_millis();
            if let Err(error) = crate::spend_guard::fence_overage(&pool, &role, "overage", now).await {
                tracing::warn!(%error, %role, "an overage signal could not be persisted: {reason}");
            }
        });
    }

    /// Marks a role's spend session quota-blocked when the turn cannot be attributed to a lane.
    /// The role key is a supervisor session, so no lane is mislabelled.
    fn mark_quota_blocked(&self, role: &str, event: &Value) {
        let Some(pool) = self.spend_pool() else { return };
        let reason = event.get("message").and_then(Value::as_str).unwrap_or("quota").to_owned();
        let role = role.to_owned();
        tokio::spawn(async move {
            let now = chrono::Utc::now().timestamp_millis();
            match crate::spend_guard::fence_overage(&pool, &role, "quota_blocked", now).await {
                Ok(()) => tracing::warn!(%role, detail = %reason, "the provider quota is exhausted"),
                Err(error) => tracing::warn!(%error, %role, "a quota block could not be persisted"),
            }
        });
    }

    /// Blocks a lane when its attributed turn reports an exhausted quota. The guard emits the
    /// lead notice once; repeated signals are idempotent.
    fn mark_lane_quota_blocked(&self, lane: &str, event: &Value) {
        let Some(pool) = self.spend_pool() else { return };
        let reason = event.get("message").and_then(Value::as_str).unwrap_or("quota").to_owned();
        let lane = lane.to_owned();
        tokio::spawn(async move {
            let now = chrono::Utc::now().timestamp_millis();
            match crate::spend_guard::mark_quota_blocked(&pool, &lane, &reason, now).await {
                Ok(notice) => tracing::warn!(%lane, detail = %reason, notice, "the provider quota is exhausted"),
                Err(error) => tracing::warn!(%error, %lane, "a lane quota block could not be persisted"),
            }
        });
    }

    fn is_stopped(&self) -> bool {
        self.run_state.load(Ordering::SeqCst) == STOPPED
    }

    /// Restarts the lead's idle window: every turn start and end is activity.
    fn note_activity(&self) {
        self.activity
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }

    /// Tells a lead kept awake by outstanding work to look again, after the hub settled that work
    /// (a lane ended, a question was answered). Its idle window then starts afresh, so the lead
    /// sleeps once the new window ends with nothing outstanding.
    fn poke(&self) {
        self.note_activity();
    }

    fn lead_activity(&self) -> Option<Arc<dyn LeadActivity>> {
        self.lead_activity
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Why the lead must stay awake, or `None` when nothing is outstanding. Without an installed
    /// source nothing is known to be outstanding (tests and unsupervised use).
    async fn outstanding(&self) -> Result<Option<&'static str>, HubError> {
        match self.lead_activity() {
            Some(activity) => activity.outstanding().await,
            None => Ok(None),
        }
    }

    /// Resolves once the lead has been idle for `window` with nothing outstanding, so it may
    /// sleep. Every turn start and end, and every [`MhcSupervisor::poke_lead`], restarts the
    /// window. While a turn runs, or while work is outstanding, no timer is armed at all: the
    /// check waits for the next activity instead. A busy lead therefore never polls its database,
    /// and a paused tokio clock never spins on a timer that re-arms itself.
    async fn idle_window_elapsed(&self, window: Duration) -> bool {
        // Subscribed before anything is checked: a bump that arrives between a check and a wait is
        // still seen by the next `changed()`.
        let mut activity = self.activity.subscribe();
        loop {
            let seen = *activity.borrow_and_update();
            if self.is_stopped() {
                return false;
            }
            if self.in_flight.load(Ordering::SeqCst) > 0 {
                // A turn (and any dialog inside it) runs: its end restarts the window.
                if activity.changed().await.is_err() {
                    return false;
                }
                continue;
            }
            let deadline = tokio::time::Instant::now() + window;
            let elapsed = tokio::select! {
                biased;
                changed = activity.changed() => {
                    if changed.is_err() {
                        return false;
                    }
                    false
                }
                () = tokio::time::sleep_until(deadline) => true,
            };
            if !elapsed {
                continue;
            }
            if self.is_stopped() {
                return false;
            }
            if self.in_flight.load(Ordering::SeqCst) > 0 {
                continue;
            }
            if *activity.borrow() != seen {
                // A turn started or ended inside this window: it restarts.
                continue;
            }
            match self.outstanding().await {
                Ok(None) => return true,
                Ok(Some(reason)) => {
                    tracing::debug!(reason, "the lead stays awake: work is outstanding");
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "the lead stays awake: its outstanding work could not be read"
                    );
                }
            }
            // Work is outstanding: no timer is armed until something changes, so a busy lead
            // never polls its database and a paused clock never spins on a re-armed timer.
            if activity.changed().await.is_err() {
                return false;
            }
        }
    }

    /// Ends the lead engine after an idle stretch, keeping every session: the process is gone
    /// (no resident cost) and the next use relaunches it and resumes the same durable sessions.
    /// A hub-chosen sleep is not an engine fault and schedules no relaunch backoff.
    async fn sleep_if_idle(&self, engine: &Arc<Engine>) -> bool {
        let mut state = self.engine.lock().await;
        // Checked under the engine lock: a turn bumps `in_flight` before it asks for the engine,
        // so a turn that started while the window ran is seen here, and an engine that ended on
        // its own is left to the exit path that records it.
        if self.in_flight.load(Ordering::SeqCst) > 0
            || self.is_stopped()
            || engine.client.is_gone()
        {
            return false;
        }
        let current = state.current.clone();
        if !current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, engine))
        {
            return false;
        }
        state.current = None;
        engine.terminate(SHUTDOWN_GRACE).await;
        if let Some(pid) = engine.pid {
            self.profile.forget_pid(pid);
        }
        // No backoff and no fault: this exit is the hub's, not the engine's.
        state.retry_at = None;
        state.last_fault = None;
        state.backoff = MIN_BACKOFF;
        self.health.send_modify(|health| {
            if health.generation != engine.generation {
                return;
            }
            health.state = HealthState::Sleeping;
            health.pid = None;
            health.fault = None;
            health.detail = Some(SLEEP_DETAIL.to_owned());
        });
        drop(state);
        tracing::info!(
            generation = engine.generation,
            idle_secs = self
                .profile
                .config
                .idle_sleep
                .map_or(0, |window| window.as_secs()),
            "mhc supervisor engine slept after an idle stretch; its sessions are kept"
        );
        true
    }

    /// Watches one engine until the hub ends it (`Slept`) or it ends on its own (`Ended`). The
    /// two are one race: an engine that closes its transport is never slept, and an engine the
    /// hub slept is never recorded as an exit.
    async fn watch_lead(self: Arc<Self>, engine: Arc<Engine>) -> LeadWatch {
        let Some(window) = self.profile.config.idle_sleep else {
            engine.client.closed().await;
            return LeadWatch::Ended;
        };
        loop {
            let elapsed = tokio::select! {
                biased;
                () = engine.client.closed() => return LeadWatch::Ended,
                elapsed = self.idle_window_elapsed(window) => elapsed,
            };
            if !elapsed {
                return LeadWatch::Ended;
            }
            if self.sleep_if_idle(&engine).await {
                return LeadWatch::Slept;
            }
            if engine.client.is_gone() || self.is_stopped() {
                return LeadWatch::Ended;
            }
            let current = self.engine.lock().await.current.clone();
            if !current
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &engine))
            {
                return LeadWatch::Ended;
            }
        }
    }

    /// Ends the current engine if the runtime is still stopped once the engine lock is held
    /// (a newer generation may have taken over meanwhile; then nothing happens).
    async fn stop_engine(&self) {
        let mut state = self.engine.lock().await;
        if !self.is_stopped() {
            return;
        }
        state.retry_at = None;
        state.last_fault = None;
        state.backoff = MIN_BACKOFF;
        if let Some(engine) = state.current.take() {
            engine.terminate(SHUTDOWN_GRACE).await;
            self.note_exit(&engine, None);
        }
        // Still under the engine lock: a successor launch cannot be overwritten as stopped.
        self.health.send_modify(|health| {
            health.state = HealthState::Stopped;
            health.pid = None;
            health.fault = None;
            health.detail = Some("stopped with the hub".to_owned());
        });
        drop(state);
        tracing::info!("mhc supervisor engine stopped with the hub");
    }

    /// The lowest free decision slot. A permit guarantees one is free.
    fn take_slot(&self) -> usize {
        let mut free = self.free_slots();
        free.sort_unstable_by(|a, b| b.cmp(a));
        free.pop().unwrap_or_else(|| {
            tracing::error!("a decision slot permit was held with no free slot");
            0
        })
    }

    /// The current engine, launching it when there is none. Within the backoff window after a
    /// failed launch or an early exit the last fault is returned without another launch.
    async fn engine(self: &Arc<Self>) -> Result<Arc<Engine>, SupervisorFault> {
        let mut state = self.engine.lock().await;
        if self.is_stopped() {
            if let Some(engine) = state.current.take() {
                engine.terminate(SHUTDOWN_GRACE).await;
                self.note_exit(&engine, None);
            }
            return Err(SupervisorFault::not_running(
                "the supervisor engine stopped with the hub",
            ));
        }
        if let Some(engine) = state.current.clone() {
            if !engine.client.is_gone() {
                return Ok(engine);
            }
            state.current = None;
            engine.terminate(SHUTDOWN_GRACE).await;
            self.record_exit(&mut state, &engine);
        }
        if let (Some(retry_at), Some(fault)) = (state.retry_at, state.last_fault.clone()) {
            if tokio::time::Instant::now() < retry_at {
                return Err(fault);
            }
        }
        let generation = state.generation + 1;
        match self.launch(generation).await {
            Ok(engine) => {
                state.generation = generation;
                state.current = Some(engine.clone());
                state.last_fault = None;
                state.retry_at = None;
                // The backoff resets once this engine has run for STABLE_UPTIME (record_exit),
                // so an engine that keeps exiting right after its launch still backs off.
                tracing::info!(generation, pid = ?engine.pid, server_version = ?engine.info.server_version, "mhc supervisor engine is ready");
                self.health.send_replace(SupervisorHealth {
                    state: HealthState::Ready,
                    generation,
                    pid: engine.pid,
                    capabilities: engine.info.capabilities.clone(),
                    server_version: engine.info.server_version.clone(),
                    fault: None,
                    detail: None,
                    queued_decisions: 0,
                });
                self.health.send_modify(|health| {
                    health.queued_decisions = self.queued.load(Ordering::SeqCst);
                });
                Ok(engine)
            }
            Err(fault) => {
                if self.is_stopped() {
                    // Stopped while waiting for the profile lock: nothing launched, and the
                    // stop owns the health state, so no backoff or degraded state is recorded.
                    return Err(fault);
                }
                tracing::warn!(%fault, "mhc supervisor engine is degraded; no automatic action runs");
                state.last_fault = Some(fault.clone());
                state.retry_at = Some(tokio::time::Instant::now() + state.backoff);
                state.backoff = (state.backoff * 2).min(MAX_BACKOFF);
                self.health.send_modify(|health| {
                    health.state = HealthState::Degraded;
                    health.pid = None;
                    health.fault = Some(fault.clone());
                });
                Err(fault)
            }
        }
    }

    async fn launch(self: &Arc<Self>, generation: u64) -> Result<Arc<Engine>, SupervisorFault> {
        let lock = self.acquire_profile_lock().await?;
        // The lock wait can last SHUTDOWN_GRACE + drain + KILL_WAIT; a runtime stopped
        // meanwhile launches nothing.
        if self.is_stopped() {
            drop(lock);
            return Err(SupervisorFault::not_running(
                "the supervisor engine stopped with the hub",
            ));
        }
        // Under the profile lock, reap any orphaned `mhc` left behind by a dead previous hub
        // before launching the replacement.
        if self
            .profile
            .read_pid_record()
            .is_some_and(|record| record.owner_pid != std::process::id())
        {
            let profile = self.profile.clone();
            let _ = tokio::task::spawn_blocking(move || profile.reap_stale_pid()).await;
        }
        // Another supervisor process may have written the store while it owned the profile.
        self.store().reload();
        let pending_store = pending::PendingStore::new(self.profile.state_dir());
        if let Ok(reconciled) = pending_store.reconcile_on_start("engine launch").await {
            if !reconciled.is_empty() {
                let (recoverable, interrupted): (Vec<_>, Vec<_>) =
                    reconciled.iter().partition(|turn| turn.is_recoverable());
                tracing::info!(
                    recoverable = recoverable.len(),
                    interrupted = interrupted.len(),
                    "reconciled pending turns on engine launch"
                );
            }
        }
        let Launched {
            reader,
            writer,
            pid,
            exited,
            kill,
        } = self.launcher.launch(&self.profile).await?;
        let owned = exited.is_some();
        let (exit_tx, exit_rx) = watch::channel(false);
        if let Some(exited) = exited {
            tokio::spawn(async move {
                let status = exited.await;
                tracing::info!(?status, "mhc supervisor engine process was reaped");
                exit_tx.send_replace(true);
            });
        }
        let (client, work) =
            StdioClient::start(reader, writer, self.profile.config.timeouts.max_line_bytes);
        let checked = handshake(&client, &self.profile).await;
        let mut engine = Engine {
            client,
            generation,
            pid,
            info: ProtocolInfo {
                protocol_version: 0,
                server_version: None,
                capabilities: Vec::new(),
            },
            handles: Mutex::new(HashMap::new()),
            owned,
            kill: Mutex::new(kill),
            exited: exit_rx,
            lock: Mutex::new(Some(lock)),
            launched_at: tokio::time::Instant::now(),
        };
        match checked {
            Ok(info) => {
                // Sessions read the contract from the profile when they open, so it matches
                // what this engine can do before the first one does: the follow-up rule only
                // for an engine that sends `correct`.
                let profile = self.profile.clone();
                let advertised = info.capabilities.clone();
                match tokio::task::spawn_blocking(move || profile.write_instructions(&advertised)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "the engine contract was not written for its capabilities")
                    }
                    Err(error) => {
                        tracing::warn!(%error, "the engine contract was not written for its capabilities")
                    }
                }
                engine.info = info;
            }
            Err(fault) => {
                // Nothing was sent past the handshake; the process is ended and reaped before
                // the profile lock is released.
                engine.terminate(SHUTDOWN_GRACE).await;
                if let Some(pid) = pid {
                    self.profile.forget_pid(pid);
                }
                return Err(fault);
            }
        }
        let engine = Arc::new(engine);
        tokio::spawn(serve_work(
            Arc::downgrade(self),
            Arc::downgrade(&engine),
            work,
        ));
        Ok(engine)
    }

    /// Takes the cross-process profile lock, waiting while another supervisor (a handover's
    /// retiring daemon) still owns the engine profile: at least [`SHUTDOWN_GRACE`] plus the
    /// abort drain plus [`KILL_WAIT`]. Past that the launch fails as
    /// [`SupervisorFault::ProfileBusy`] with nothing launched or sent.
    async fn acquire_profile_lock(&self) -> Result<ProfileLock, SupervisorFault> {
        let wait = SHUTDOWN_GRACE + self.profile.config.timeouts.drain + KILL_WAIT;
        let deadline = tokio::time::Instant::now() + wait;
        let mut waiting = false;
        loop {
            match self.profile.try_lock() {
                Ok(Some(lock)) => return Ok(lock),
                Ok(None) => {}
                Err(error) => {
                    return Err(SupervisorFault::launch(&format!(
                        "the profile lock {} could not be taken: {error}",
                        self.profile.lock_path().display()
                    )))
                }
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(SupervisorFault::profile_busy(&format!(
                    "another supervisor still owns {} after {}s",
                    self.profile.lock_path().display(),
                    wait.as_secs()
                )));
            }
            if !waiting {
                waiting = true;
                tracing::info!(lock = %self.profile.lock_path().display(), "another supervisor owns the engine profile; the launch waits for it to end");
                self.health.send_modify(|health| {
                    health.state = HealthState::Waiting;
                    health.pid = None;
                });
            }
            tokio::time::sleep(PROFILE_LOCK_POLL.min(deadline.saturating_duration_since(now)))
                .await;
        }
    }

    /// Marks the engine exited in health. `fault` is set when the exit counts as a failed
    /// launch ([`Self::record_exit`]), so a reader of health alone (the Slack gate) sees that
    /// the next use waits out the backoff instead of relaunching.
    fn note_exit(&self, engine: &Engine, fault: Option<SupervisorFault>) {
        let reason = engine
            .client
            .gone_reason()
            .unwrap_or_else(|| "engine transport ended".to_owned());
        tracing::warn!(generation = engine.generation, pid = ?engine.pid, reason = %redact(&reason), "mhc supervisor engine exited; only unwritten owner turns are resent");
        if let Some(pid) = engine.pid {
            self.profile.forget_pid(pid);
        }
        self.health.send_modify(|health| {
            if health.generation == engine.generation && health.state == HealthState::Ready {
                health.state = HealthState::Exited;
                health.pid = None;
                health.detail = Some(redact(&reason));
                health.fault = fault;
            }
        });
    }

    async fn engine_gone(&self, engine: &Arc<Engine>) {
        let mut state = self.engine.lock().await;
        if state
            .current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, engine))
        {
            state.current = None;
            engine.terminate(SHUTDOWN_GRACE).await;
            self.record_exit(&mut state, engine);
        }
    }

    /// Notes an engine that exited on its own. One that exited within [`STABLE_UPTIME`] of its
    /// launch counts as a failed launch: the next launch waits out the backoff, which doubles.
    /// Its fault is kept in health until a launch succeeds. One that ran longer resets the
    /// backoff and leaves health without a fault, so its next use relaunches it.
    fn record_exit(&self, state: &mut EngineState, engine: &Engine) {
        let uptime = engine.launched_at.elapsed();
        if uptime >= STABLE_UPTIME {
            self.note_exit(engine, None);
            state.backoff = MIN_BACKOFF;
            return;
        }
        let reason = engine
            .client
            .gone_reason()
            .unwrap_or_else(|| "engine transport ended".to_owned());
        let fault = SupervisorFault::engine_exited(&format!(
            "the engine exited {}s after its launch: {reason}",
            uptime.as_secs()
        ));
        tracing::warn!(%fault, backoff_secs = state.backoff.as_secs(), "mhc supervisor engine exited early; the relaunch backs off");
        self.note_exit(engine, Some(fault.clone()));
        state.last_fault = Some(fault);
        state.retry_at = Some(tokio::time::Instant::now() + state.backoff);
        state.backoff = (state.backoff * 2).min(MAX_BACKOFF);
    }

    async fn retry_delay(&self) -> Duration {
        let state = self.engine.lock().await;
        state
            .retry_at
            .map(|at| at.saturating_duration_since(tokio::time::Instant::now()))
            .unwrap_or(MIN_BACKOFF)
            .max(Duration::from_secs(1))
    }

    fn lead_recovery(&self) -> Option<String> {
        self.lead_recovery
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_lead_recovery(&self, summary: String) {
        *self
            .lead_recovery
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(summary);
    }

    /// Rebuilds the lead's recovery summary after a compaction, so the next session open
    /// carries the lanes as they are now rather than as they were at startup.
    async fn refresh_lead_recovery(&self) {
        let pool = self
            .usage
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some((pool, _)) = pool else {
            return;
        };
        match crate::lanes::reconcile::build_lead_recovery_summary(&pool).await {
            Ok(summary) => {
                if let Err(error) =
                    crate::lanes::reconcile::persist_lead_recovery_summary(&pool, &summary).await
                {
                    tracing::warn!(%error, "the lead recovery summary was not persisted after compaction");
                }
                // A lead compaction is the other moment the owner-message log is digested.
                crate::supervisor::owner_memory::request_digest(&pool).await;
                self.set_lead_recovery(summary);
            }
            Err(error) => {
                tracing::warn!(%error, "the lead recovery summary was not rebuilt after compaction")
            }
        }
    }

    /// The routing handle of a role's session: the live one, a resumed persisted one, or a new
    /// one. A resumed session must return the persisted identity or it is closed and refused.
    async fn session(&self, engine: &Engine, spec: &RoleSpec) -> Result<OpenSession, SupervisorFault> {
        // The lead opens with the recovery summary the hub built, refreshed after compaction.
        let mut scoped = spec.clone();
        if scoped.role == "conversation" {
            if let Some(summary) = self.lead_recovery() {
                scoped.context.insert("recovery_summary".to_owned(), summary);
            }
        }
        let spec = &scoped;
        // Checked before any command: a role the engine cannot scope opens nothing.
        let missing = self
            .profile
            .missing_role_capabilities(spec, &engine.info.capabilities);
        if !missing.is_empty() {
            return Err(SupervisorFault::Capability { missing });
        }
        if spec.durable {
            if let Some(open) = engine.live_handle(&spec.key) {
                return Ok(open);
            }
        }
        let persisted = if spec.durable {
            self.store().get(&spec.key).cloned()
        } else {
            None
        };
        let durable_id = persisted
            .as_ref()
            .map(|session| session.durable_session_id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let resume_path = persisted
            .as_ref()
            .and_then(|session| session.session_file.clone())
            .filter(|file| {
                let present = Path::new(file).is_file();
                if !present {
                    tracing::warn!(role = %spec.key, "the persisted supervisor session file is gone; the identity reopens without history");
                }
                present
            });
        let command = self.profile.open_session_command(
            spec,
            &durable_id,
            resume_path.as_deref(),
        );
        let data = engine
            .client
            .request(command, self.profile.config.timeouts.request)
            .await
            .map_err(|error| request_fault("open_session", error))?;
        let handle = data
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|handle| !handle.is_empty())
            .ok_or_else(|| SupervisorFault::protocol("open_session reply has no sessionId"))?
            .to_owned();
        let state = data.get("state").cloned().unwrap_or(Value::Null);
        let returned = state
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if returned != durable_id {
            engine.client.close_session(&handle);
            tracing::warn!(role = %spec.key, "a resumed supervisor session returned another identity; it was refused");
            return Err(SupervisorFault::SessionMismatch {
                role: spec.key.clone(),
                expected: durable_id,
                actual: redact(&returned),
            });
        }
        let open = OpenSession {
            handle,
            durable_id,
        };
        if spec.durable {
            let session_file = state
                .get("sessionFile")
                .and_then(Value::as_str)
                .filter(|file| Path::new(file).is_absolute())
                .map(str::to_owned);
            let persisted = PersistedSession {
                durable_session_id: open.durable_id.clone(),
                session_file,
                role: spec.role.to_owned(),
            };
            if let Err(error) = self.store().set(&spec.key, persisted) {
                tracing::warn!(%error, role = %spec.key, "the supervisor session identity was not persisted");
            }
            engine.handles().insert(spec.key.clone(), open.clone());
        }
        Ok(open)
    }

    /// Runs one turn in its own task, which owns the lease until any abort drain is done.
    /// The caller gets the outcome as soon as it is known; dropping the caller aborts the turn.
    /// A turn that needs no cleanup releases its lease before the outcome is delivered, so the
    /// caller's next turn finds the same context free.
    async fn run(
        self: Arc<Self>,
        role: SessionRole,
        message: String,
        lease: Lease,
        cancel: watch::Receiver<u64>,
        epoch: u64,
    ) -> TurnResult {
        // The lead never sleeps while a turn (or a dialog inside one) runs, and the idle clock
        // restarts when it ends. The guard lives in the turn's task, so it covers the abort
        // drain too: the engine's stdin is never closed under a turn being drained.
        let awake = Awake::enter(self.clone());
        let spec = self.profile.role_spec(&role);
        // Taken here: the turn's task does not inherit a test's scoped registry.
        let health = crate::model_health::handle();
        let model_id = spec.model.as_ref().map(|(provider, model)| route_id(provider, model));
        // A background role whose model's pool reported exhaustion is not sent at all until the
        // window ends; the owner's conversation still reaches the engine (it has no fallback
        // here, and the owner gets the provider's own answer).
        if !matches!(role, SessionRole::Conversation(_)) {
            if let Some(unavailable) = health
                .as_ref()
                .zip(model_id.as_deref())
                .and_then(|(health, model)| health.unavailable(model))
            {
                tracing::debug!(role = spec.role, model = %unavailable.model, "supervisor engine call skipped: model is marked unavailable");
                return Err(SupervisorFault::model_unavailable(&unavailable));
            }
        }
        let pending = match &role {
            SessionRole::Conversation(scope) => match pending::PendingTurn::create(self.profile.state_dir(), scope, &message).await {
                Ok(pending) => Some(pending),
                Err(fault) => return Err(fault),
            },
            SessionRole::OwnerIngest | SessionRole::Decision(_) | SessionRole::Convergence => None,
        };
        let (sender, receiver) = oneshot::channel();
        let cause = crate::usage::current_cause();
        tokio::spawn(async move {
            let mut sender = sender;
            let mut cancel = cancel;
            let mut call = crate::usage::ModelCall::start(spec.role, &message, cause);
            let started = std::time::Instant::now();
            let mut retried = false;
            let (mut outcome, after) = loop {
                let (outcome, after) = self
                    .execute(&spec, &message, TurnLink { cancel: &mut cancel, epoch, caller: &mut sender }, &mut call, pending.as_ref())
                    .await;
                let retry = !retried
                    && matches!(&outcome, Err(SupervisorFault::EngineExited { .. }))
                    && pending.as_ref().is_some_and(|turn| !turn.written())
                    && !self.is_stopped();
                if !retry {
                    break (outcome, after);
                }
                retried = true;
                if let Some(after) = after {
                    let old_engine = after.engine.clone();
                    self.finish(&spec, after).await;
                    self.engine_gone(&old_engine).await;
                } else {
                    let current = self.engine.lock().await.current.clone();
                    if let Some(engine) = current {
                        self.engine_gone(&engine).await;
                    }
                }
            };
            if let Some(pending) = &pending {
                if let Err(SupervisorFault::EngineExited { detail }) = &outcome {
                    if pending.written() {
                        outcome = Err(SupervisorFault::engine_exited(&format!(
                            "엔진이 재시작되어 작업이 중단됐습니다: {detail}"
                        )));
                    }
                }
                if let Err(error) = pending.complete().await {
                    tracing::warn!(%error, "owner turn delivery receipt was not retired");
                }
            }
            if matches!(&outcome, Err(SupervisorFault::EngineExited { .. })) {
                let current = self.engine.lock().await.current.clone();
                if let Some(engine) = current {
                    self.engine_gone(&engine).await;
                }
            }
            if let (Some(health), Err(fault)) = (&health, &outcome) {
                health.record_failure(model_id.as_deref(), &fault.to_string());
            }
            call.ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            call.outcome = match &outcome {
                Ok(_) => "ok".to_owned(),
                Err(fault) => fault.code().to_owned(),
            };
            if call.cause.cause == crate::supervisor::memory_import::OMO_MEMORY_CAUSE {
                if let Err(fault) = self.meter_import(call).await {
                    outcome = Err(fault);
                }
            } else {
                self.meter(call);
            }
            match after {
                None => {
                    drop(lease);
                    // Released before the caller resumes, so the idle clock restarts in order:
                    // a caller that then waits out the window is not racing this drop.
                    drop(awake);
                    let _ = sender.send(outcome);
                }
                Some(after) => {
                    let _ = sender.send(outcome);
                    self.finish(&spec, after).await;
                    drop(awake);
                    drop(lease);
                }
            }
        });
        turn_outcome(receiver.await)
    }

    async fn execute(
        self: &Arc<Self>,
        spec: &RoleSpec,
        message: &str,
        link: TurnLink<'_>,
        call: &mut crate::usage::ModelCall,
        pending: Option<&Arc<pending::PendingTurn>>,
    ) -> (TurnResult, Option<Cleanup>) {
        let TurnLink { cancel, epoch, caller } = link;
        if spec.cancellable && *cancel.borrow() != epoch {
            return (Err(SupervisorFault::Cancelled), None);
        }
        // A fenced session gets no provider request at all: check before the engine is
        // acquired, so an overage signal in the previous turn cannot buy another turn.
        if let Some(pool) = self.spend_pool() {
            match crate::spend_guard::guard_request(&pool, &spec.key).await {
                crate::spend_guard::Guard::Fenced { reason } => {
                    return (Err(SupervisorFault::quota(reason)), None);
                }
                crate::spend_guard::Guard::Allow => {}
            }
        }
        let engine = tokio::select! {
            engine = self.engine() => engine,
            () = cancel_signal(cancel, epoch, spec.cancellable) => return (Err(SupervisorFault::Cancelled), None),
            () = caller.closed() => return (Err(SupervisorFault::Cancelled), None),
        };
        // An engine that just exited is relaunched after its backoff; an owner's conversation
        // turn arriving inside that window waits for the relaunch once instead of answering
        // with an error. Nothing was sent to the exited engine, so this is not a
        // retransmission. Background roles keep failing fast.
        let engine = match engine {
            Ok(engine) => engine,
            Err(SupervisorFault::EngineExited { .. })
                if spec.role == "conversation" && !self.is_stopped() =>
            {
                let delay = self.retry_delay().await;
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = cancel_signal(cancel, epoch, spec.cancellable) => return (Err(SupervisorFault::Cancelled), None),
                    () = caller.closed() => return (Err(SupervisorFault::Cancelled), None),
                }
                match self.engine().await {
                    Ok(engine) => engine,
                    Err(fault) => return (Err(fault), None),
                }
            }
            Err(fault) => return (Err(fault), None),
        };
        let session = match self.session(&engine, spec).await {
            Ok(session) => session,
            Err(fault) => return (Err(fault), None),
        };
        let handle = session.handle;
        let close = !spec.durable;
        // A durable role whose turn outcome is unknown reopens with a fresh handle.
        let reset = spec.durable;
        let mut events = match engine.client.subscribe(&handle) {
            Ok(events) => events,
            Err(error) => return (Err(request_fault("subscribe", error)), None),
        };
        // Read before the prompt is sent: this turn's work requests can only follow it.
        if let Some(live) = self.live().get_mut(&spec.key) {
            live.since = Some(engine.client.position());
        }
        let client = engine.client.clone();
        let prompt = client.request_at_tracked(
            json!({"type": "prompt", "sessionId": handle, "message": escape_command(message)}),
            self.profile.config.timeouts.request,
            pending.cloned(),
        );
        let accepted = tokio::select! {
            accepted = prompt => accepted,
            () = cancel_signal(cancel, epoch, spec.cancellable) => {
                return (Err(SupervisorFault::Cancelled), cleanup(engine, handle, events, true, close, reset));
            }
            () = caller.closed() => {
                return (Err(SupervisorFault::Cancelled), cleanup(engine, handle, events, true, close, reset));
            }
        };
        let (data, accepted_at) = match accepted {
            Ok(accepted) => accepted,
            // No answer in time: the engine may still accept the prompt later, so the outcome
            // is unknown. The turn is aborted and drained, and the role reopens clean.
            Err(RequestError::Timeout) => {
                return (
                    Err(SupervisorFault::timeout("prompt")),
                    cleanup(engine, handle, events, true, close, reset),
                );
            }
            Err(error) => {
                let unknown = matches!(
                    &error,
                    RequestError::Refused { code: Some(code), .. }
                        if code == "unknown_session" || code == "session_closing"
                );
                if unknown {
                    engine.forget(&spec.key);
                }
                let fault = if call.cause.cause == crate::supervisor::memory_import::OMO_MEMORY_CAUSE
                    && spec.role == "owner_ingest" && compaction::refused(&error)
                {
                    // Admission was refused: no provider turn ran, so its spend is known zero.
                    call.usage.input = None;
                    call.usage.output = None;
                    match compaction::wait(&engine, &handle, &mut events, self.profile.config.timeouts.request).await {
                        Ok(()) => {
                            self.refresh_lead_recovery().await;
                            request_fault("prompt", error)
                        }
                        Err(fault) => fault,
                    }
                } else {
                    request_fault("prompt", error)
                };
                engine.client.unsubscribe(&handle);
                return (
                    Err(fault),
                    cleanup(engine, handle, events, false, close, false),
                );
            }
        };
        // Only a started turn produces this prompt's answer. A queued prompt would collect an
        // earlier turn's events; a handled one (a command) runs no turn at all.
        let disposition = data
            .get("disposition")
            .and_then(Value::as_str)
            .unwrap_or("unreported");
        if disposition != "started" {
            let fault = SupervisorFault::protocol(&format!(
                "the engine reported the prompt as {disposition}, not started; it was aborted"
            ));
            return (
                Err(fault),
                cleanup(engine, handle, events, true, close, reset),
            );
        }
        let deadline = tokio::time::Instant::now() + self.profile.config.timeouts.turn;
        // Whatever ends the loop, what the engine reported so far is metered.
        struct Meter<'a> {
            call: &'a mut crate::usage::ModelCall,
            collector: TurnCollector,
        }
        impl Drop for Meter<'_> {
            fn drop(&mut self) {
                self.call.usage = self.collector.usage;
                self.call.provider = self.collector.provider.take();
                self.call.model = self.collector.model.take();
            }
        }
        let goal_lane = match self.spend_pool() {
            Some(pool) => match call.cause.goal_id.as_deref() {
                Some(goal) => crate::spend_guard::lane_of_goal(&pool, goal).await.ok().flatten(),
                None => None,
            },
            None => None,
        };
        let pinned = match (&self.spend_pool(), &goal_lane) {
            (Some(pool), Some(lane)) => crate::spend_guard::pinned_model(pool, lane).await.ok().flatten(),
            _ => None,
        };
        let mut meter = Meter {
            call,
            collector: TurnCollector {
                expected: spec.model.clone(),
                pinned,
                ..TurnCollector::default()
            },
        };
        let collector = &mut meter.collector;
        loop {
            tokio::select! {
                () = cancel_signal(cancel, epoch, spec.cancellable) => {
                    return (Err(SupervisorFault::Cancelled), cleanup(engine, handle, events, true, close, false));
                }
                () = caller.closed() => {
                    return (Err(SupervisorFault::Cancelled), cleanup(engine, handle, events, true, close, false));
                }
                () = tokio::time::sleep_until(deadline) => {
                    return (Err(SupervisorFault::timeout("supervisor turn")), cleanup(engine, handle, events, true, close, false));
                }
                event = events.recv() => {
                    let Some(event) = event else {
                        let reason = engine.client.gone_reason().unwrap_or_else(|| "engine transport ended".to_owned());
                        return (Err(SupervisorFault::engine_exited(&reason)), None);
                    };
                    if let Some(reply) = ui_cancellation(&event) {
                        let _ = engine.client.send(&reply);
                    }
                    if let Some(decision) = crate::spend_guard::classify(&event) {
                        let _ = engine.client.send(&crate::spend_guard::cancel_reply(event.get("id")));
                        self.record_spend_offer(&spec.key, decision, &event);
                        return (
                            Err(SupervisorFault::provider(crate::spend_guard::RefusalError::of(decision).message)),
                            cleanup(engine, handle, events, true, close, false),
                        );
                    }
                    if crate::spend_guard::is_overage_signal(&event) {
                        self.fence_overage(&spec.key, &event);
                        return (
                            Err(SupervisorFault::quota("provider overage signal; the session is fenced before the next request")),
                            cleanup(engine, handle, events, true, close, false),
                        );
                    }
                    if crate::spend_guard::is_quota_exhausted(&event) {
                        match goal_lane.as_deref() {
                            Some(lane) => self.mark_lane_quota_blocked(lane, &event),
                            None => self.mark_quota_blocked(&spec.key, &event),
                        }
                    }
                    // Emitted before this prompt was started: the tail of a turn the engine
                    // ran on its own (an extension's triggered message) that this prompt
                    // waited behind. Its answer is not this prompt's.
                    if before_start(&event, accepted_at) {
                        continue;
                    }
                    match collector.observe(&event) {
                        Step::More => {}
                        Step::Settled(result) => {
                            engine.client.unsubscribe(&handle);
                            return (result, cleanup(engine, handle, events, false, close, false));
                        }
                        Step::Closed(reason) => {
                            engine.forget(&spec.key);
                            engine.client.forget_closed(&handle);
                            engine.client.unsubscribe(&handle);
                            return (Err(SupervisorFault::session_closed(&reason)), None);
                        }
                        Step::Refuse(fault) => {
                            return (Err(fault), cleanup(engine, handle, events, true, close, false));
                        }
                    }
                }
            }
        }
    }

    /// Aborts and drains a turn its caller no longer waits for, then closes a one-shot context.
    /// A context that does not settle in time, or whose turn outcome is unknown (`reset`), is
    /// dropped and closed, so its next use resumes cleanly with a fresh handle. A durable role
    /// also drops its persisted session: an engine session left in waiting_human/interrupted_run
    /// by an aborted turn answers no later prompt (todo12), so resuming it would wedge the role
    /// for good. Its next turn opens a fresh durable identity with no session file to resume.
    async fn finish(&self, spec: &RoleSpec, after: Cleanup) {
        let Cleanup {
            engine,
            handle,
            mut events,
            abort,
            close,
            reset,
        } = after;
        let settled = if abort {
            let _ = engine
                .client
                .send(&json!({"type": "abort", "sessionId": handle}));
            tokio::time::timeout(self.profile.config.timeouts.drain, async {
                while let Some(event) = events.recv().await {
                    if let Some(reply) = ui_cancellation(&event) {
                        let _ = engine.client.send(&reply);
                    }
                    match event.get("type").and_then(Value::as_str) {
                        Some("agent_settled") => return true,
                        Some("session_closed") => return false,
                        _ => {}
                    }
                }
                false
            })
            .await
            .unwrap_or(false)
        } else {
            true
        };
        if (reset || !settled) && !close {
            engine.forget(&spec.key);
            self.discard_persisted(&spec.key);
            engine.client.close_session(&handle);
        }
        engine.client.unsubscribe(&handle);
        if close {
            engine.client.close_session(&handle);
        }
    }

    /// Drops a role's persisted session binding, if any, and logs a failure to persist the
    /// drop: the next open would otherwise resume the same stuck session file.
    fn discard_persisted(&self, key: &str) {
        if let Err(error) = self.store().remove(key) {
            tracing::warn!(%error, role = key, "a dropped supervisor session identity was not persisted");
        }
    }

    /// Answers one typed work request. The scope comes from the hub's own record of which
    /// conversation owns the emitting session; a request from any other session is rejected.
    async fn answer_work(&self, engine: &Engine, record: Value) {
        let data = record.get("data").cloned().unwrap_or(Value::Null);
        let Some(request_id) = data.get("requestId").and_then(Value::as_str).map(str::to_owned)
        else {
            tracing::warn!("a supervisor work request without a requestId was ignored");
            return;
        };
        let durable = data
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let routed = record.get("sessionId").and_then(Value::as_str).map(str::to_owned);
        let owner = {
            let handles = engine.handles();
            handles
                .iter()
                .find(|(key, open)| key.starts_with("conversation-") && open.durable_id == durable)
                .map(|(key, open)| (key.clone(), open.handle.clone()))
        };
        let scope = owner.as_ref().and_then(|(key, handle)| {
            if routed.as_deref().is_some_and(|routed| routed != handle) {
                return None;
            }
            self.conversations().get(key).map(|(scope, _)| scope.clone())
        });
        let position = record
            .get(WORK_SEQUENCE_FIELD)
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let turn = owner.as_ref().and_then(|(key, _)| {
            self.live()
                .get(key)
                .filter(|live| live.since.is_some_and(|since| position > since))
                .map(|live| live.token)
        });
        let reply = match scope {
            None => Err(WorkToolRejection::new(
                "SUPERVISOR_WORK_SCOPE",
                "the request did not come from a supervisor conversation",
            )),
            Some(scope) => match (turn, parse_work_call(&data)) {
                (None, _) => Err(WorkToolRejection::new(
                    "SUPERVISOR_WORK_STALE",
                    "the request did not come from the conversation's current turn",
                )),
                (Some(_), Err(rejection)) => Err(rejection),
                (Some(turn), Ok(call)) => {
                    self.work_handler()
                        .handle(WorkToolRequest {
                            request_id: request_id.clone(),
                            engine_corrects: crate::meta::mhc_profile::engine_corrects(
                                &engine.info.capabilities,
                            ),
                            scope,
                            turn,
                            call,
                        })
                        .await
                }
            },
        };
        if let Err(rejection) = &reply {
            if matches!(
                rejection.code.as_str(),
                "SUPERVISOR_WORK_STALE" | "SUPERVISOR_WORK_SCOPE"
            ) {
                tracing::info!(
                    code = %rejection.code,
                    conversation = owner.as_ref().map_or("-", |(key, _)| key.as_str()),
                    request_id = %request_id,
                    "a supervisor work request was refused"
                );
            }
        }
        let Some(handle) = routed.or_else(|| owner.map(|(_, handle)| handle)) else {
            tracing::warn!("a supervisor work request names no session to answer");
            return;
        };
        let data = match reply {
            Ok(result) => json!({"requestId": request_id, "ok": true, "result": result}),
            Err(rejection) => json!({
                "requestId": request_id,
                "ok": false,
                "error": {"code": rejection.code, "message": rejection.message},
            }),
        };
        let command = json!({
            "type": "extension_request",
            "sessionId": handle,
            "name": WORK_REPLY_REQUEST,
            "data": data,
        });
        if let Err(error) = engine
            .client
            .request(command, self.profile.config.timeouts.request)
            .await
        {
            tracing::warn!(fault = %request_fault("extension_request", error), "a supervisor work reply was not delivered");
        }
    }
}

async fn handshake(client: &StdioClient, profile: &MhcProfile) -> Result<ProtocolInfo, SupervisorFault> {
    let timeout = profile.config.timeouts.request;
    let data = client
        .request(json!({"type": "get_protocol_info"}), timeout)
        .await
        .map_err(|error| request_fault("get_protocol_info", error))?;
    let info = parse_protocol_info(&data)?;
    let missing = profile.missing_capabilities(&info.capabilities);
    if !missing.is_empty() {
        return Err(SupervisorFault::Capability { missing });
    }
    client
        .request(
            json!({"type": "set_client_info", "width": 120, "capabilities": CLIENT_CAPABILITIES}),
            timeout,
        )
        .await
        .map_err(|error| request_fault("set_client_info", error))?;
    Ok(info)
}

/// Answers work requests, at most [`MAX_WORK_IN_FLIGHT`] at once; the rest wait in the bounded
/// work queue.
async fn serve_work(inner: Weak<Inner>, engine: Weak<Engine>, mut requests: mpsc::Receiver<Value>) {
    let limit = Arc::new(Semaphore::new(MAX_WORK_IN_FLIGHT));
    while let Some(record) = requests.recv().await {
        let Ok(permit) = limit.clone().acquire_owned().await else {
            return;
        };
        let (Some(inner), Some(engine)) = (inner.upgrade(), engine.upgrade()) else {
            return;
        };
        tokio::spawn(async move {
            inner.answer_work(&engine, record).await;
            drop(permit);
        });
    }
}

/// The retained supervisor engine and its role-scoped sessions.
#[derive(Clone)]
pub struct MhcSupervisor {
    inner: Arc<Inner>,
}

impl MhcSupervisor {
    pub fn new(profile: MhcProfile, launcher: Arc<dyn EngineLauncher>) -> Self {
        let store = SessionStore::load(profile.sessions_path());
        let (health, _) = watch::channel(SupervisorHealth::stopped());
        let (cancel, _) = watch::channel(0u64);
        Self {
            inner: Arc::new(Inner {
                profile,
                launcher,
                store: Mutex::new(store),
                engine: tokio::sync::Mutex::new(EngineState {
                    current: None,
                    generation: 0,
                    last_fault: None,
                    retry_at: None,
                    backoff: MIN_BACKOFF,
                }),
                health,
                slots: Arc::new(Semaphore::new(DECISION_SLOTS)),
                free_slots: Mutex::new((0..DECISION_SLOTS).collect()),
                ingest_order: tokio::sync::Mutex::new(()),
                ingest_session: Arc::new(tokio::sync::Mutex::new(())),
                conversations: Mutex::new(HashMap::new()),
                live: Mutex::new(HashMap::new()),
                turn_serial: AtomicU64::new(0),
                cancel,
                work: RwLock::new((
                    Arc::new(UnavailableWorkTools),
                    crate::supervisor::SupervisorRuntime::new(),
                )),
                queued: AtomicUsize::new(0),
                run_state: AtomicU64::new(0),
                next_token: AtomicU64::new(1),
                usage: RwLock::new(None),
                lead_recovery: RwLock::new(None),
                unrecorded: Mutex::new(Vec::new()),
                spend: RwLock::new(None),
                in_flight: AtomicUsize::new(0),
                activity: watch::channel(0u64).0,
                lead_activity: RwLock::new(None),
            }),
        }
    }

    pub fn profile(&self) -> &MhcProfile {
        &self.inner.profile
    }

    pub fn health(&self) -> SupervisorHealth {
        self.inner.health.borrow().clone()
    }

    pub fn subscribe_health(&self) -> watch::Receiver<SupervisorHealth> {
        self.inner.health.subscribe()
    }

    /// Read-only view of the engine for operators and QA: health, the profile cwd, the
    /// persisted role bindings (durable session id and session file per role key) and the
    /// session context a decision slot opens with, and the native memory identity the engine
    /// reads from the profile's `.omo/omo.jsonc` (`memoryAgent`, null when the file is absent
    /// or names none). Sends nothing to the engine, never launches it and writes no file.
    /// It waits for the engine state lock, so it never shows half of a launch or
    /// exit: every transition the engine logs under that lock (ready, degraded, exited) is
    /// visible to a snapshot taken after the log line. `retryInMs` is how long until a
    /// relaunch is allowed after a failed launch or an early exit.
    pub async fn engine_snapshot(&self) -> Value {
        let (retry_in_ms, health) = {
            let state = self.inner.engine.lock().await;
            let retry = state.retry_at.map(|at| {
                u64::try_from(
                    at.saturating_duration_since(tokio::time::Instant::now())
                        .as_millis(),
                )
                .unwrap_or(u64::MAX)
            });
            (retry, self.health())
        };
        let sessions = self.inner.store().sessions().clone();
        let decision = self.inner.profile.role_spec(&SessionRole::Decision(0));
        let memory_agent = tokio::fs::read_to_string(self.inner.profile.memory_config_path())
            .await
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|config| config.pointer("/memory/agent").cloned())
            .unwrap_or(Value::Null);
        json!({
            "state": health.state,
            "generation": health.generation,
            "pid": health.pid,
            "capabilities": health.capabilities,
            "serverVersion": health.server_version,
            "faultCode": health.fault.as_ref().map(SupervisorFault::code),
            "fault": health.fault,
            "detail": health.detail,
            "queuedDecisions": health.queued_decisions,
            "retryInMs": retry_in_ms,
            "profileCwd": self.inner.profile.cwd().to_string_lossy(),
            "sessions": sessions,
            "decisionContext": decision.context,
            "memoryAgent": memory_agent,
        })
    }

    /// Malformed engine lines the current transport skipped.
    pub async fn malformed_lines(&self) -> u64 {
        let state = self.inner.engine.lock().await;
        state
            .current
            .as_ref()
            .map_or(0, |engine| engine.client.malformed_lines())
    }

    /// Replaces the bounded recovery summary the lead's conversation is opened with.
    pub fn set_lead_recovery_context(&self, summary: impl Into<String>) {
        self.inner.set_lead_recovery(summary.into());
    }

    /// The recovery summary currently held for the lead.
    pub fn lead_recovery_context(&self) -> Option<String> {
        self.inner.lead_recovery()
    }

    /// Records every engine call in `pool` (`supervisor_model_calls`) from now on, observing
    /// role health against `runtime`, the hub generation that set the sink. The calls made
    /// before a sink existed are written before this returns.
    pub async fn set_usage_sink(
        &self,
        pool: sqlx::SqlitePool,
        runtime: Arc<crate::supervisor::SupervisorRuntime>,
    ) {
        let kept = std::mem::take(
            &mut *self
                .inner
                .unrecorded
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        *self
            .inner
            .usage
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some((pool.clone(), Arc::clone(&runtime)));
        match crate::lanes::reconcile::load_lead_recovery_summary(&pool).await {
            Ok(Some(summary)) => self.inner.set_lead_recovery(summary),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "the lead recovery summary was not loaded"),
        }
        *self
            .inner
            .spend
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(pool.clone());
        for call in kept {
            if let Err(error) = crate::usage::record_call(&pool, runtime.roles(), &call).await {
                tracing::warn!(%error, "a supervisor engine call was not recorded");
            }
        }
    }

    /// Engine calls made while no usage sink was set (bounded, oldest first).
    pub fn unrecorded_calls(&self) -> Vec<crate::usage::ModelCall> {
        self.inner
            .unrecorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Installs the supervisor service's work-tool handler (todo 7 provides it) for the hub
    /// generation whose supervisor runtime is `runtime`: the handler's tools resolve a turn
    /// token in that runtime's turns.
    pub fn set_work_handler(
        &self,
        handler: Arc<dyn WorkToolHandler>,
        runtime: Arc<crate::supervisor::SupervisorRuntime>,
    ) {
        *self
            .inner
            .work
            .write()
            .unwrap_or_else(PoisonError::into_inner) = (handler, runtime);
    }

    /// The supervisor runtime of the hub generation that installed the work-tool handler; one
    /// no generation shares until a handler is installed.
    pub fn runtime(&self) -> Arc<crate::supervisor::SupervisorRuntime> {
        Arc::clone(&self.inner.work.read().unwrap_or_else(PoisonError::into_inner).1)
    }

    /// The turns of [`Self::runtime`]: a turn that converses through this engine registers there
    /// ([`crate::supervisor::app_work::AppTurnGuard`]), so its token is one the installed
    /// handler's tools know. A handler a later generation installs knows none of an earlier
    /// generation's tokens.
    pub fn turns(&self) -> Arc<crate::supervisor::app_work::TurnRegistry> {
        Arc::clone(self.runtime().turns())
    }

    /// Installs the source of what must keep the lead awake (open lanes, open owner questions,
    /// pending waking messages). Without one the lead sleeps after an idle stretch with nothing
    /// outstanding; the hub installs [`SqliteLeadActivity`] over its pool.
    pub fn set_lead_activity(&self, activity: Arc<dyn LeadActivity>) {
        *self
            .inner
            .lead_activity
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(activity);
    }

    /// Why the lead must stay awake now, or `None` when nothing is outstanding. Reads only.
    pub async fn lead_outstanding(&self) -> Result<Option<&'static str>, HubError> {
        self.inner.outstanding().await
    }

    /// Tells a lead kept awake by outstanding work to look again: the hub calls it when it
    /// settles the work that was holding the lead awake (a lane ended, a question was answered).
    /// The idle window then starts afresh, so the lead sleeps once a whole idle window passes
    /// with nothing outstanding.
    pub fn poke_lead(&self) {
        self.inner.poke();
    }

    /// Launches and checks the engine now instead of on first use.
    pub async fn start(&self) -> Result<(), SupervisorFault> {
        self.inner.engine().await.map(|_| ())
    }

    /// Reconciles persisted pending conversation turns left from an earlier process or exit.
    pub async fn reconcile_pending(
        &self,
        reason: &str,
    ) -> Result<Vec<pending::ReconciledTurn>, SupervisorFault> {
        let store = pending::PendingStore::new(self.inner.profile.state_dir());
        store.reconcile_on_start(reason).await
    }

    /// Resends a recoverable turn on the relaunched supervisor and clears its receipt.
    /// Interrupted turns are never resent to the engine.
    pub async fn resend_recovered(
        &self,
        turn: &pending::ReconciledTurn,
    ) -> Result<String, SupervisorFault> {
        match turn {
            pending::ReconciledTurn::Recoverable { scope, message, .. } => {
                let outcome = self.converse(scope, message).await;
                let _ = turn.clear().await;
                outcome
            }
            pending::ReconciledTurn::Interrupted { notice, .. } => {
                let _ = turn.clear().await;
                Err(SupervisorFault::engine_exited(notice))
            }
        }
    }

    async fn decision_turn(&self, prompt: &str, fresh: bool) -> TurnResult {
        let inner = &self.inner;
        let mut cancel = inner.cancel.subscribe();
        let epoch = *cancel.borrow_and_update();
        let permit = match inner.slots.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let queued = Queued::enter(inner);
                let permit = tokio::select! {
                    permit = inner.slots.clone().acquire_owned() => permit
                        .map_err(|_| SupervisorFault::engine_exited("decision slots are closed"))?,
                    () = cancel_signal(&mut cancel, epoch, true) => return Err(SupervisorFault::Cancelled),
                };
                drop(queued);
                permit
            }
        };
        let slot = inner.take_slot();
        let role = if fresh {
            SessionRole::Convergence
        } else {
            SessionRole::Decision(slot)
        };
        let lease = Lease::Slot {
            _permit: permit,
            slot,
            inner: inner.clone(),
        };
        inner
            .clone()
            .run(role, prompt.to_owned(), lease, cancel, epoch)
            .await
    }

    /// One judgment in a retained decision slot: memory writes denied, no effect tools.
    pub async fn decide(&self, prompt: &str) -> TurnResult {
        self.decision_turn(prompt, false).await
    }

    /// One judgment in a fresh context that sees only `prompt` (contract and attested evidence),
    /// never earlier assessments. The context is closed afterwards.
    pub async fn converge(&self, prompt: &str) -> TurnResult {
        self.decision_turn(prompt, true).await
    }

    /// One turn in the retained conversation of `scope`. The conversation may call the typed
    /// work tools; its memory writes are denied.
    pub async fn converse(&self, scope: &ConversationScope, message: &str) -> TurnResult {
        self.converse_in_turn(scope, None, message).await
    }

    /// [`Self::converse`] for a caller that tracks its own turns: every work request this turn
    /// emits reaches the work handler with `turn`, and a request emitted by an earlier turn of
    /// the conversation (one aborted while its tool call was queued) is refused.
    pub async fn converse_in_turn(
        &self,
        scope: &ConversationScope,
        turn: Option<u64>,
        message: &str,
    ) -> TurnResult {
        let key = self
            .inner
            .profile
            .role_spec(&SessionRole::Conversation(scope.clone()))
            .key;
        let lock = {
            let mut conversations = self.inner.conversations();
            let entry = conversations
                .entry(key.clone())
                .or_insert_with(|| (scope.clone(), Arc::new(tokio::sync::Mutex::new(()))));
            if entry.0 != *scope {
                return Err(SupervisorFault::protocol(
                    "two conversation scopes share one key; the conversation was refused",
                ));
            }
            entry.1.clone()
        };
        let guard = lock.lock_owned().await;
        let serial = self.inner.turn_serial.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.live().insert(
            key.clone(),
            LiveTurn {
                serial,
                token: turn,
                since: None,
            },
        );
        let _live = LiveGuard {
            inner: self.inner.clone(),
            key,
            serial,
        };
        let cancel = self.inner.cancel.subscribe();
        let epoch = *cancel.borrow();
        let message = self.with_owner_memory(scope, message).await;
        let cause = crate::usage::current_cause()
            .unwrap_or_else(|| crate::usage::CallCause::new("conversation"));
        crate::usage::with_cause(
            cause,
            self.inner.clone().run(
                SessionRole::Conversation(scope.clone()),
                message,
                Lease::Exclusive { _guard: guard },
                cancel,
                epoch,
            ),
        )
        .await
    }

    /// `message` with the hub-side owner memory relevant to it in front
    /// ([`crate::supervisor::owner_memory::conversation_message`]). The hub's own events (the
    /// system scope) are not owner messages and carry none; without the hub's pool the message
    /// is sent as it is.
    async fn with_owner_memory(&self, scope: &ConversationScope, message: &str) -> String {
        let pool = self
            .inner
            .usage
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(pool, _)| pool.clone());
        match pool {
            Some(pool) if *scope != crate::supervisor::system_work::system_scope() => {
                crate::supervisor::owner_memory::conversation_message(&pool, message).await
            }
            _ => message.to_owned(),
        }
    }

    /// Sends authenticated owner-authored text to the serialized owner-ingest session, once per
    /// source message id. The caller has already excluded quoted/forwarded content, worker
    /// reports, supervisor replies and task-only overrides.
    pub async fn ingest_owner(&self, source_message_id: &str, text: &str) -> Result<IngestOutcome, SupervisorFault> {
        let source = source_message_id.trim();
        if source.is_empty() || source.len() > 256 || source.chars().any(char::is_control) {
            return Err(SupervisorFault::protocol(
                "an owner source message id must be 1-256 printable characters",
            ));
        }
        let _order = self.inner.ingest_order.lock().await;
        if self.inner.store().was_ingested(source) {
            return Ok(IngestOutcome::Duplicate);
        }
        let guard = self.inner.ingest_session.clone().lock_owned().await;
        let cancel = self.inner.cancel.subscribe();
        let epoch = *cancel.borrow();
        let cause = crate::usage::current_cause()
            .unwrap_or_else(|| crate::usage::CallCause::new("owner_ingest"))
            .events([source.to_owned()]);
        let reply = crate::usage::with_cause(
            cause,
            self.inner.clone().run(
                SessionRole::OwnerIngest,
                format!("[ferryx owner message {source}]\n{text}"),
                Lease::Exclusive { _guard: guard },
                cancel,
                epoch,
            ),
        )
        .await?;
        if let Err(error) = self.inner.store().note_ingested(source) {
            tracing::warn!(%error, "an ingested owner message id was not persisted");
        }
        Ok(IngestOutcome::Learned { reply })
    }

    /// One owner memory extension request on the owner-ingest session: `memory_receipts`
    /// (teach, get, list), `memory_forget` or `memory_correct`. Serialized with owner ingest, so
    /// a teach never interleaves with an ingest turn of the same identity. The engine is
    /// idempotent by the request's `sourceId`; a request whose answer is lost is safe to repeat
    /// with the same source id. Never sent to a memory-write-denied session.
    pub async fn owner_memory(&self, name: &str, data: Value) -> Result<Value, MemoryRequestError> {
        if !OWNER_MEMORY_REQUESTS.contains(&name) {
            return Err(MemoryRequestError::Fault(SupervisorFault::protocol(&format!(
                "{name} is not an owner memory request"
            ))));
        }
        let inner = &self.inner;
        let _order = inner.ingest_order.lock().await;
        let _session = inner.ingest_session.clone().lock_owned().await;
        // A memory request is a use of the engine: the lead never sleeps under it.
        let _awake = Awake::enter(inner.clone());
        let engine = inner.engine().await.map_err(MemoryRequestError::Fault)?;
        let spec = inner.profile.role_spec(&SessionRole::OwnerIngest);
        let open = inner
            .session(&engine, &spec)
            .await
            .map_err(MemoryRequestError::Fault)?;
        let command = json!({
            "type": "extension_request",
            "sessionId": open.handle,
            "name": name,
            "data": data,
        });
        match engine
            .client
            .request(command, inner.profile.config.timeouts.request)
            .await
        {
            Ok(value) => Ok(value),
            Err(RequestError::Refused {
                code: Some(code), ..
            }) if code == "unknown_session" || code == "session_closing" => {
                engine.forget(&spec.key);
                Err(MemoryRequestError::Fault(SupervisorFault::session_closed(&code)))
            }
            Err(RequestError::Refused {
                code: Some(code),
                error,
                ..
            }) => Err(MemoryRequestError::Refused {
                code,
                message: redact(&error),
            }),
            Err(error) => Err(MemoryRequestError::Fault(request_fault(
                "extension_request",
                error,
            ))),
        }
    }

    /// Owner cancellation: every running or queued decision ends as
    /// [`SupervisorFault::Cancelled`] and its engine turn is aborted. Never waits on a slot.
    pub fn cancel_decisions(&self) {
        self.inner.cancel.send_modify(|epoch| *epoch += 1);
    }

    /// Marks the supervisor stopped and cancels in-flight decisions without waiting on the
    /// engine lock. Call before aborting a [`Self::supervise`] task when the caller will
    /// explicitly await [`Self::stop_engine`], avoiding a redundant detached `StopOnDrop`.
    pub fn begin_stop(&self) {
        self.inner.run_state.store(STOPPED, Ordering::SeqCst);
        self.cancel_decisions();
    }

    /// Stops the retained engine explicitly so callers (such as hub generation teardown) can
    /// await shutdown with a bounded timeout instead of relying on detached `StopOnDrop`.
    pub async fn stop_engine(&self) {
        self.shutdown().await;
    }

    /// Stops the engine with the hub: decisions are cancelled, stdin is closed, the process
    /// gets [`SHUTDOWN_GRACE`] and is then killed. Nothing relaunches it until
    /// [`Self::supervise`] runs again.
    pub async fn shutdown(&self) {
        self.inner.run_state.store(STOPPED, Ordering::SeqCst);
        self.cancel_decisions();
        self.inner.stop_engine().await;
    }

    /// The [`ModelTurn`] the supervisor judge uses.
    pub fn model(&self) -> MhcModel {
        MhcModel {
            supervisor: self.clone(),
        }
    }

    /// Keeps the engine supervised: launches it, watches the owned process, retries failed
    /// launches with a 5s..300s backoff. Only an unwritten owner turn in flight when the engine exits
    /// is resent after relaunch; written turns are interrupted with an unknown outcome.
    /// After an exit the engine relaunches on its next use, and after an early exit
    /// ([`STABLE_UPTIME`]) also once its backoff ends.
    ///
    /// Calling it re-enables a stopped runtime at once (before the future is polled), so the
    /// new hub generation's first decision does not race it. Dropping the future (the hub
    /// generation's tasks are aborted on stop or handover) stops the engine, unless a newer
    /// generation has started supervising meanwhile.
    pub fn supervise(self) -> impl Future<Output = ()> + Send + 'static {
        let token = self.inner.next_token.fetch_add(1, Ordering::SeqCst);
        self.inner.run_state.store(token, Ordering::SeqCst);
        let guard = StopOnDrop {
            inner: self.inner.clone(),
            token,
        };
        async move {
            let _guard = guard;
            let mut health = self.inner.health.subscribe();
            loop {
                match self.inner.engine().await {
                    Ok(engine) => {
                        // Whichever comes first ends this engine's watch: its transport going
                        // away, or the hub's own idle sleep. A sleep is not a fault and
                        // schedules no backoff, so the next use relaunches at once.
                        match self.inner.clone().watch_lead(engine.clone()).await {
                            LeadWatch::Slept => {
                                // Health says Sleeping: nothing relaunches until a turn or a
                                // waking event asks for the engine again.
                                if health
                                    .wait_for(|current| current.state != HealthState::Sleeping)
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            LeadWatch::Ended => {
                                // A hub stop owns the engine: it takes and ends it itself.
                                if self.inner.is_stopped() {
                                    return;
                                }
                                let generation = engine.generation;
                                self.inner.engine_gone(&engine).await;
                                drop(engine);
                                // An early exit leaves its fault in health: the loop then
                                // relaunches once the backoff ends, since health alone keeps
                                // Slack turns off it.
                                let changed = health
                                    .wait_for(|current| {
                                        current.generation != generation
                                            || current.state == HealthState::Degraded
                                            || current.fault.is_some()
                                    })
                                    .await;
                                if changed.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Err(_) => {
                        if self.inner.is_stopped() {
                            // An explicit shutdown: nothing is relaunched until the next
                            // supervise call.
                            return;
                        }
                        let delay = self.inner.retry_delay().await;
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
    }
}

/// Stops the engine when the supervising generation's future is dropped.
struct StopOnDrop {
    inner: Arc<Inner>,
    token: u64,
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let ours = self
            .inner
            .run_state
            .compare_exchange(self.token, STOPPED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if !ours {
            return;
        }
        self.inner.cancel.send_modify(|epoch| *epoch += 1);
        let inner = self.inner.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move { inner.stop_engine().await });
            }
            Err(_) => tracing::warn!(
                "mhc supervisor stopped outside a runtime; its engine ends when stdin closes with this process"
            ),
        }
    }
}

/// [`ModelTurn`] over the supervisor's decision slots. It never substitutes another model.
#[derive(Clone)]
pub struct MhcModel {
    supervisor: MhcSupervisor,
}

#[async_trait]
impl ModelTurn for MhcModel {
    async fn complete(&self, prompt: &str) -> crate::error::Result<String> {
        self.supervisor.decide(prompt).await.map_err(HubError::from)
    }

    async fn complete_typed(&self, prompt: &str, context: TurnContext) -> Result<String, TurnFault> {
        let result = match context {
            TurnContext::Retained => self.supervisor.decide(prompt).await,
            TurnContext::Fresh => self.supervisor.converge(prompt).await,
        };
        result.map_err(TurnFault::Supervisor)
    }

    /// Every supervisor turn is bounded by [`MhcTimeouts::turn`](crate::meta::mhc_profile::MhcTimeouts)
    /// and reports a typed timeout itself.
    fn owns_deadline(&self) -> bool {
        true
    }

    fn is_supervisor_engine(&self) -> bool {
        true
    }
}

/// [`ModelTurn`] that resolves the process-wide supervisor at call time. A judge built before
/// the hub installed the engine, or in a process that never owns it, reports
/// [`SupervisorFault::NotRunning`] rather than reaching for another model.
pub struct InstalledModel;

impl InstalledModel {
    fn supervisor() -> Result<MhcSupervisor, SupervisorFault> {
        installed().ok_or_else(|| {
            SupervisorFault::not_running(
                "the mhc supervisor engine is owned by the hub daemon, not this process",
            )
        })
    }
}

#[async_trait]
impl ModelTurn for InstalledModel {
    async fn complete(&self, prompt: &str) -> crate::error::Result<String> {
        let supervisor = Self::supervisor().map_err(HubError::from)?;
        supervisor.model().complete(prompt).await
    }

    async fn complete_typed(&self, prompt: &str, context: TurnContext) -> Result<String, TurnFault> {
        let supervisor = Self::supervisor().map_err(TurnFault::Supervisor)?;
        supervisor.model().complete_typed(prompt, context).await
    }

    fn owns_deadline(&self) -> bool {
        true
    }

    fn is_supervisor_engine(&self) -> bool {
        true
    }
}

static INSTALLED: OnceLock<MhcSupervisor> = OnceLock::new();

/// The process-wide supervisor, created by `make` on first call. Later hub generations reuse it.
pub fn install_with(make: impl FnOnce() -> MhcSupervisor) -> MhcSupervisor {
    INSTALLED.get_or_init(make).clone()
}

pub fn installed() -> Option<MhcSupervisor> {
    INSTALLED.get().cloned()
}

/// Tells the installed supervisor's lead to look at its outstanding work again, after the hub
/// settled work that was keeping it awake (a lane ended, a question was answered). A no-op in a
/// process that owns no engine; cheap enough for a lane status change.
pub fn poke_installed_lead() {
    if let Some(supervisor) = INSTALLED.get() {
        supervisor.poke_lead();
    }
}

/// The installed supervisor as the request service's native owner memory.
pub fn installed_memory() -> Option<Arc<dyn OwnerMemory>> {
    installed().map(|supervisor| Arc::new(supervisor) as Arc<dyn OwnerMemory>)
}

/// [`MhcSupervisor::engine_snapshot`] of the engine installed in this process, or
/// [`SupervisorFault::NotRunning`] when this process owns none.
pub async fn installed_engine_snapshot() -> Result<Value, SupervisorFault> {
    match installed() {
        Some(supervisor) => Ok(supervisor.engine_snapshot().await),
        None => Err(SupervisorFault::not_running(
            "no mhc supervisor engine is installed in this process",
        )),
    }
}

/// The supervisor judge's model when the mhc supervisor is configured for this hub; `None`
/// otherwise. It is then the only model: it never falls back to the omo app-server. Besides an
/// engine installed in this process, the decision reads only sources every hub process shares
/// (see [`configured_in`]), never one process's environment, so the MCP server and CLI agree
/// with the daemon and report [`SupervisorFault::NotRunning`] instead of using the omo model.
/// The shared sources are files, so they are read on the blocking pool, never on a runtime
/// worker.
pub async fn configured_model() -> Option<Arc<dyn ModelTurn>> {
    // Tests never read the developer's hub env file or data directory. The file is read fresh,
    // so an engine turned on after this process started is seen without a restart.
    configured_model_with(|| {
        !cfg!(test)
            && configured_in(
                &crate::hub_env::read_file_env(),
                super::supervisor::state_dir_from_home().as_deref(),
            )
    })
    .await
}

/// [`configured_model`] with the blocking shared-source read given (tests pass their own).
/// A read that cannot finish (its task panicked or was cancelled) counts as not configured.
pub(crate) async fn configured_model_with(
    shared: impl FnOnce() -> bool + Send + 'static,
) -> Option<Arc<dyn ModelTurn>> {
    if installed().is_some() {
        return model_when(true);
    }
    let configured = tokio::task::spawn_blocking(shared).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "the hub env file was not read; the supervisor engine counts as not configured");
        false
    });
    model_when(configured)
}

/// Whether this hub's supervisor is mhc, from shared sources only:
/// [`crate::meta::mhc_profile::ENABLE_KEY`] in the hub env file entries (`shared_env`), or a live
/// engine owner holding the profile lock under `state_dir` (covers a daemon that still runs the
/// engine after the file changed).
pub fn configured_in(shared_env: &BTreeMap<String, String>, state_dir: Option<&Path>) -> bool {
    MhcProfileConfig::enabled_in(shared_env) || state_dir.is_some_and(profile_lock_held)
}

/// The judge model for a hub whose supervisor is (or is not) mhc.
pub fn model_when(configured: bool) -> Option<Arc<dyn ModelTurn>> {
    configured.then(|| Arc::new(InstalledModel) as Arc<dyn ModelTurn>)
}

#[cfg(test)]
pub(crate) mod tests;
