//! Headless terminal IPC helpers, DTOs, CWD cache, capability checks, paired-spawn target/path
//! resolution, durable pending-create/cleanup reconcilers & reapers, and split helpers.
//!
//! 100% `tauri`- and `ferryx-daemon`-free: every daemon-client helper is generic over
//! `L: DaemonLifecycle` so both `src-tauri` (`ServerLifecycle`) and standalone tests
//! (`ConnectOnlyLifecycle` / `RegisteredLifecycle`) use the same implementation.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ferryx_daemon_client::daemon::client::{DaemonClient, DaemonLifecycle, DaemonSpawnResult};
use ferryx_daemon_client::daemon::protocol::{
    clip_stage_budget, DaemonSessionDetails, PaneAttachTuple, PaneContinuity, SplitOperationResult,
    TerminalStartup,
};
use ferryx_daemon_client::remote::machine_protocol::{self, Completeness};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::scoped_contracts::Epoch;
use ferryx_paired_host_runtime::client::{
    ClientError, Operation, OperationRequest, OperationResponse, OperationResult,
};
use ferryx_paired_host_runtime::client_error_map::map_client_error;
use ferryx_terminal::TerminalSignal;
use ferryx_worktree::{WorktreeError, WorktreeIdentity};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

pub const TERMINAL_LIFECYCLE_EVENT: &str = "terminal_lifecycle";

const CWD_CACHE_TTL: Duration = Duration::from_millis(500);

static CWD_CACHE: Mutex<Option<HashMap<String, (Instant, PathBuf)>>> = Mutex::new(None);

pub fn get_cached_cwd(session_id: &str) -> Option<PathBuf> {
    let mut guard = CWD_CACHE.lock();
    let map = guard.as_mut()?;
    if let Some((cached_at, cwd)) = map.get(session_id) {
        if cached_at.elapsed() < CWD_CACHE_TTL {
            return Some(cwd.clone());
        }
        map.remove(session_id);
    }
    None
}

pub fn update_cached_cwd(session_id: String, cwd: PathBuf) {
    let mut guard = CWD_CACHE.lock();
    let map = guard.get_or_insert_with(HashMap::new);
    map.insert(session_id, (Instant::now(), cwd));
}

pub fn invalidate_cached_cwd(session_id: &str) {
    let mut guard = CWD_CACHE.lock();
    if let Some(map) = guard.as_mut() {
        map.remove(session_id);
    }
}

/// A session cwd is only meaningful as an absolute path. A probe that captured command output
/// (`cwd|rtd info error: No such file or directory`), a relative leftover, or anything carrying
/// control characters must never be treated as a directory, served to callers, or inherited by
/// another pane's spawn.
pub fn is_plausible_absolute_cwd(path: &Path) -> bool {
    path.is_absolute() && !path.to_string_lossy().chars().any(char::is_control)
}

/// Shape check for a *stored* session cwd that may point at another host (an SSH/paired remote
/// root is a Windows path). Rejects the output-text shapes probes capture (`… error: No such file
/// or directory`) so a poisoned value is never served back to a pane as its cwd.
pub fn is_plausible_session_cwd_text(value: &str) -> bool {
    if value.is_empty() || value.chars().any(char::is_control) || value.contains('|') {
        return false;
    }
    if Path::new(value).is_absolute() || value.starts_with('/') {
        return true;
    }
    // Windows-style absolute paths are not `is_absolute()` when the host is POSIX.
    let bytes = value.as_bytes();
    (bytes.len() >= 3 && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/'))
        || value.starts_with("\\\\")
}

pub fn paired_resume_startup(startup: Option<&TerminalStartup>) -> machine_protocol::Startup {
    match startup {
        Some(TerminalStartup::AgentResume {
            agent_type,
            provider_session,
            ..
        }) => {
            // The owning daemon resolves its provider store by ID and proves cwd there; never
            // send a desktop-side transcript path as authority for a remote file.
            let mut provider_session = provider_session.clone();
            if crate::resume_cwd::machine_spawn_admits_agent(agent_type) {
                provider_session.transcript_path = None;
            }
            machine_protocol::Startup::AgentResume {
                agent_type: agent_type.clone(),
                provider_session,
            }
        }
        Some(TerminalStartup::AgentContinue {
            agent_type,
            provider_session,
            mode,
        }) => {
            let mut provider_session = provider_session.clone();
            if crate::resume_cwd::machine_spawn_admits_agent(agent_type) {
                provider_session.transcript_path = None;
            }
            machine_protocol::Startup::AgentContinue {
                agent_type: agent_type.clone(),
                provider_session,
                mode: *mode,
            }
        }
        _ => machine_protocol::Startup::Shell,
    }
}

/// Converts a desktop `TerminalStartup::AgentLaunch` (`command`, `args`, `account_id`) into a
/// host-validated `machine_protocol::Startup::AgentLaunch` (`agent_type`, `model`, `effort`,
/// `permission_mode`).
///
/// Returns `None` whenever the launch cannot be represented losslessly (custom executable path,
/// unrecognized agent command, custom/unknown CLI flag, or explicit `account_id`), so callers
/// refuse with `UNSUPPORTED` instead of silently dropping user arguments.
pub fn terminal_agent_launch_to_machine_startup(
    command: &str,
    args: &[String],
    account_id: Option<&str>,
) -> Option<machine_protocol::Startup> {
    if account_id.is_some_and(|id| !id.trim().is_empty()) {
        return None;
    }
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') {
        return None;
    }
    let base = trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .unwrap_or(trimmed);
    let spec = ferryx_agent_detect::registry::resolve(base)?;
    let agent_type = spec.id;

    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut permission_mode: Option<String> = None;
    let mut index = 0usize;
    while index < args.len() {
        let flag = args[index].as_str();
        match (agent_type, flag) {
            (
                "claude" | "codex" | "omo" | "maho" | "opencode" | "cline" | "antigravity"
                | "cursor" | "copilot" | "kimi",
                "--model",
            ) => {
                if model.is_some() || index + 1 >= args.len() {
                    return None;
                }
                model = Some(args[index + 1].clone());
                index += 2;
            }
            ("claude" | "antigravity", "--effort") => {
                if effort.is_some() || index + 1 >= args.len() {
                    return None;
                }
                effort = Some(args[index + 1].clone());
                index += 2;
            }
            ("omo" | "maho" | "cline", "--thinking") => {
                if effort.is_some() || index + 1 >= args.len() {
                    return None;
                }
                effort = Some(args[index + 1].clone());
                index += 2;
            }
            ("codex", "-c") => {
                if effort.is_some() || index + 1 >= args.len() {
                    return None;
                }
                let value = args[index + 1].strip_prefix("model_reasoning_effort=")?;
                effort = Some(value.to_string());
                index += 2;
            }
            ("claude", "--permission-mode") => {
                if permission_mode.is_some() || index + 1 >= args.len() {
                    return None;
                }
                let mapped = match args[index + 1].as_str() {
                    "acceptEdits" => "auto-accept-edits",
                    "auto" => "auto",
                    _ => return None,
                };
                permission_mode = Some(mapped.to_string());
                index += 2;
            }
            ("antigravity", "--mode") => {
                if permission_mode.is_some() || index + 1 >= args.len() {
                    return None;
                }
                let mapped = match args[index + 1].as_str() {
                    "accept-edits" => "auto-accept-edits",
                    "auto" => "auto",
                    _ => return None,
                };
                permission_mode = Some(mapped.to_string());
                index += 2;
            }
            ("antigravity", "--settings") => {
                if permission_mode.is_some()
                    || args.get(index + 1).map(String::as_str)
                        != Some(crate::launch_startup::AGY_SUPERVISED_SETTINGS)
                {
                    return None;
                }
                permission_mode = Some("supervised".to_string());
                index += 2;
            }
            ("claude" | "antigravity", "--dangerously-skip-permissions")
            | ("codex", "--dangerously-bypass-approvals-and-sandbox")
            | ("opencode", "--auto")
            | ("cline" | "cursor" | "kimi", "--yolo") => {
                if permission_mode.is_some() {
                    return None;
                }
                permission_mode = Some("full-access".to_string());
                index += 1;
            }
            ("codex", "-a") => {
                if permission_mode.is_some() || index + 1 >= args.len() {
                    return None;
                }
                if args[index + 1] != "on-request" {
                    return None;
                }
                permission_mode = Some("supervised".to_string());
                index += 2;
            }
            _ => return None,
        }
    }

    // Prove the remote host's `resolve_agent_launch_plan` accepts this exact tuple before sending.
    crate::launch_startup::resolve_agent_launch_plan(
        agent_type,
        model.as_deref(),
        effort.as_deref(),
        permission_mode.as_deref(),
    )
    .ok()?;

    Some(machine_protocol::Startup::AgentLaunch {
        agent_type: agent_type.to_string(),
        model,
        effort,
        permission_mode,
    })
}

pub fn paired_remote_startup(
    startup: Option<&TerminalStartup>,
) -> Result<machine_protocol::Startup, IpcError> {
    match startup {
        // A launch profile is this computer's alone; the machine protocol cannot carry it and a
        // pane must never start on another computer without it.
        Some(
            TerminalStartup::AgentLaunch {
                profile: Some(_), ..
            }
            | TerminalStartup::AgentResume {
                profile: Some(_), ..
            },
        ) => Err(IpcError::new(
            IpcErrorCode::Unsupported,
            "a launch profile (agentLaunchProfileV1) cannot be used on another computer",
        )),
        Some(TerminalStartup::AgentLaunch {
            command,
            args,
            account_id,
            profile: None,
        }) => terminal_agent_launch_to_machine_startup(command, args, account_id.as_deref())
            .ok_or_else(ferryx_ssh::projects::unsupported),
        Some(TerminalStartup::SetupCommand { .. } | TerminalStartup::Shell { .. }) => {
            Err(ferryx_ssh::projects::unsupported())
        }
        other => Ok(paired_resume_startup(other)),
    }
}

/// Maps remote capability/launch refusals on a `Startup::AgentLaunch` create back to structured
/// `IpcErrorCode::Unsupported` so the desktop UI can fall back cleanly to typing in a plain shell.
pub fn map_remote_agent_launch_error(err: IpcError, is_agent_launch: bool) -> IpcError {
    if !is_agent_launch {
        return err;
    }
    let unsupported = matches!(
        &err.code,
        IpcErrorCode::Custom(code)
            if code == "PAIRED_HOST_CAPABILITY_UNAVAILABLE"
                || code == crate::launch_startup::AGENT_LAUNCH_UNSUPPORTED
    );
    if unsupported {
        let mut mapped = IpcError::new(IpcErrorCode::Unsupported, err.message);
        if let Some(details) = err.details {
            mapped = mapped.with_details(details);
        }
        return mapped;
    }
    err
}

/// [`is_plausible_absolute_cwd`] plus a filesystem check. Blocking: call it only from
/// `run_blocking` contexts, never from the async request loop.
pub fn is_usable_terminal_cwd(path: &Path) -> bool {
    is_plausible_absolute_cwd(path) && path.is_dir()
}

/// Discards a requested cwd that is not an existing directory. An inherited cwd (or one pinned by
/// the frontend from stale state) can be a probe's captured error text rather than a path, and
/// treating that as a cwd aborts the spawn after its pane already exists, which strands the pane on
/// the "Shell exited" overlay. Returning `None` makes the caller fall back to the worktree root.
pub fn select_requested_cwd(requested: Option<PathBuf>) -> Option<PathBuf> {
    match requested {
        Some(cwd) if is_usable_terminal_cwd(&cwd) => Some(cwd),
        Some(rejected) => {
            eprintln!(
                "[cmd_terminal_spawn] stage=discard_cwd reason=not_a_directory value={:?}",
                rejected.to_string_lossy()
            );
            None
        }
        None => None,
    }
}

pub fn require_terminal_continue(supported: bool) -> Result<(), IpcError> {
    if supported {
        return Ok(());
    }
    Err(IpcError::new(
        IpcErrorCode::AgentContinueUnsupported,
        "terminalContinueV1 is not advertised by the owning host",
    ))
}

/// A daemon without the agent-launch capability gets a structured refusal, never the attempt.
pub fn require_agent_launch(supported: bool) -> Result<(), IpcError> {
    if supported {
        return Ok(());
    }
    Err(IpcError::new(
        IpcErrorCode::Unsupported,
        "The running daemon cannot start an agent as the pane's startup command",
    ))
}

/// A daemon without the setup-command capability gets a structured refusal, never the attempt.
pub fn require_setup_command(supported: bool) -> Result<(), IpcError> {
    if supported {
        return Ok(());
    }
    Err(IpcError::new(
        IpcErrorCode::Unsupported,
        "The running daemon cannot start a worktree setup command as the pane's startup command",
    ))
}

/// The startup of a plain local shell: the environment of the terminal profile in use, or `None`
/// when that profile sets no variables.
pub fn profile_shell_startup() -> Result<Option<TerminalStartup>, IpcError> {
    let env = ferryx_terminal::terminal_shell_env();
    if env.is_empty() {
        return Ok(None);
    }
    ferryx_terminal::shell::validate_shell_env(&env)
        .map_err(|reason| IpcError::new(IpcErrorCode::InvalidArgument, reason))?;
    Ok(Some(TerminalStartup::Shell { env }))
}

/// A daemon without the shell-environment capability gets a structured refusal: a shell that
/// silently lacks its profile's variables would run commands against the wrong settings.
pub fn require_shell_env(supported: bool) -> Result<(), IpcError> {
    if supported {
        return Ok(());
    }
    Err(IpcError::new(
        IpcErrorCode::Unsupported,
        "Ferryx's background service is too old to set a terminal profile's environment variables. Until it updates, use a profile without them",
    ))
}

/// A QA run may pin the shell the product spawns panes with.
///
/// The QA harness serves the frontend on the same origin the host user's real app uses, and
/// WebView2 keeps localStorage in a shared profile an environment variable cannot redirect, so a
/// host user's stored shell preference reaches this process and can name a shell that is not
/// installed. Pinning makes a QA run independent of that; a normal launch leaves this unset and
/// the product default is unchanged.
pub fn qa_pinned_shell() -> Option<String> {
    std::env::var("FERRYX_QA_SHELL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Resolves the cwd a spawn will use. A discarded requested cwd makes the pane spawn in the
/// worktree root, while a requested cwd that exists but leaves the worktree still fails.
pub fn resolve_spawn_cwd(
    requested: Option<PathBuf>,
    worktree_root: PathBuf,
    canonicalize: impl FnOnce(&Path) -> Result<PathBuf, IpcError>,
) -> Result<PathBuf, IpcError> {
    let Some(requested) = select_requested_cwd(requested) else {
        return Ok(worktree_root);
    };
    let canonical = canonicalize(&requested)?;
    if canonical != worktree_root && !canonical.starts_with(&worktree_root) {
        return Err(IpcError::from(WorktreeError::PathOutsideWorkspace {
            path: requested,
            root: worktree_root,
        }));
    }
    if !canonical.is_dir() {
        return Err(IpcError::from(WorktreeError::InvalidPath {
            path: canonical,
            reason: "terminal cwd must be a directory".into(),
        }));
    }
    Ok(canonical)
}

/// Physical cell size from the native font manager, used by the frontend to derive the initial
/// PTY grid from a measured pane rect before spawning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalCellMetricsResponse {
    pub width_px: u32,
    pub height_px: u32,
}

pub const DEFAULT_SPAWN_COLS: u16 = 80;
pub const DEFAULT_SPAWN_ROWS: u16 = 24;

pub fn spawn_dimension(value: Option<u16>, default: u16, max: u16) -> u16 {
    match value {
        Some(value) if value > 0 && value <= max => value,
        _ => default,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnTerminalResponse {
    pub session_id: String,
    pub daemon_epoch: String,
    pub session: DaemonSessionDetails,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSessionSummary {
    pub session_id: String,
    pub worktree_path: Option<PathBuf>,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub daemon_epoch: Option<String>,
    #[serde(default)]
    pub incarnation: Option<String>,
    /// See `DaemonSessionDetails::target_epoch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_epoch: Option<String>,
    /// See `DaemonSessionDetails::continuity`.
    #[serde(
        default,
        deserialize_with = "ferryx_daemon_client::daemon::protocol::deserialize_lenient_continuity",
        skip_serializing_if = "Option::is_none"
    )]
    pub continuity: Option<PaneContinuity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalCwdResponse {
    pub cwd: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalReplayGap {
    pub requested_after_sequence: String,
    pub available_from_sequence: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachTerminalResponse {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_epoch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_start_sequence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_end_sequence: Option<String>,
    pub history: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap: Option<TerminalReplayGap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach_tuple: Option<PaneAttachTuple>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalLifecycleState {
    Started,
    Exited,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalLifecyclePayload {
    pub session_id: String,
    pub state: TerminalLifecycleState,
    pub exit_code: Option<i32>,
    /// Why the process ended, with an `exited` state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_reason: Option<ferryx_terminal::ExitReason>,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_epoch: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalSignalRequest {
    Interrupt,
    Terminate,
    Kill,
    Stop,
    Continue,
}

impl From<TerminalSignalRequest> for TerminalSignal {
    fn from(value: TerminalSignalRequest) -> Self {
        match value {
            TerminalSignalRequest::Interrupt => TerminalSignal::Interrupt,
            TerminalSignalRequest::Terminate => TerminalSignal::Terminate,
            TerminalSignalRequest::Kill => TerminalSignal::Kill,
            TerminalSignalRequest::Stop => TerminalSignal::Stop,
            TerminalSignalRequest::Continue => TerminalSignal::Continue,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnTerminalBatchRequest {
    pub spawns: Vec<ferryx_daemon_client::ipc::terminal::SpawnTerminalRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnTerminalBatchEntry {
    pub index: usize,
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn effective_paired_repo_root(repo_root: &Path, target_cwd: Option<&Path>) -> PathBuf {
    let repo_root_str = repo_root.to_string_lossy();
    if !repo_root.as_os_str().is_empty()
        && ferryx_worktree::naming::split_repo_root(&repo_root_str).is_none()
    {
        repo_root.to_path_buf()
    } else if let Some(cwd) = target_cwd {
        let s = cwd.to_string_lossy();
        if let Some(root) = ferryx_worktree::naming::split_repo_root(&s) {
            PathBuf::from(root)
        } else {
            repo_root.to_path_buf()
        }
    } else {
        repo_root.to_path_buf()
    }
}

/// The daemon epoch a paired spawn reports for the proxy session it just created.
///
/// It must be the paired machine's daemon epoch, never this machine's credential generation:
/// the host validates a target epoch (`validate_machine_target_blocking` rejects a stale one),
/// `proxy_backend_id` hashes it into the proxy's identity, `retry_owned` fences the recovery
/// tuple with it, and the pane's paired recovery compares it against `target.daemonEpoch` in the
/// remote status. Projecting `host.generation.0` here put a small credential counter (`4`) into a
/// field every one of those consumers reads as a millisecond epoch, so no comparison could ever
/// succeed and every paired pane died at the attach fence with `SESSION_NOT_FOUND`.
pub fn paired_spawn_epoch(remote_session: &machine_protocol::Session) -> u64 {
    remote_session.target.daemon_epoch.0
}

/// The epoch a spawned pane's binding carries: the paired machine's for a proxy, which includes
/// every new pane of an SSH project, and the serving daemon's for a local session.
pub fn spawn_epoch(spawned: &DaemonSpawnResult) -> String {
    spawned
        .session
        .target_epoch
        .clone()
        .unwrap_or_else(|| spawned.epoch.to_string())
}

pub fn infer_worktree_slug(
    request_worktree: Option<&WorktreeIdentity>,
    target_cwd: Option<&Path>,
) -> Option<String> {
    ferryx_foundation::worktree_naming::infer_worktree_slug(
        request_worktree.map(|w| w.slug.as_str()),
        target_cwd,
    )
}

pub fn resolve_paired_spawn_target(
    remote_workspace_id: &str,
    effective_repo_root: &Path,
    target_cwd: Option<&Path>,
    worktree_slug: Option<&str>,
) -> (
    String,
    Option<machine_protocol::WorktreeIdentity>,
    Option<String>,
) {
    if let Some(slug) = worktree_slug {
        let worktree_ident = machine_protocol::WorktreeIdentity {
            ws_id: remote_workspace_id.to_string(),
            slug: slug.to_string(),
        };
        // When worktree identity is provided, the remote daemon resolves default_cwd
        // to the worktree root itself. cwd_relative must only carry subdirectories
        // relative to the worktree root, NOT relative to repo_root.
        let sub_rel = if let Some(cwd_path) = target_cwd {
            let cwd_str = cwd_path.to_string_lossy();
            let cwd_norm = cwd_str.replace('\\', "/");
            let repo_root_str = effective_repo_root.to_string_lossy();
            // Only the part below the repo root is matched, so a managed dir name further up the
            // repo path itself is never mistaken for this worktree. Reject `..` segments and
            // external absolute paths instead of leaking unstripped paths into `managed_worktree_subdir`.
            let rel_owned = strip_paired_remote_prefix(&cwd_str, &repo_root_str);
            let rel = match &rel_owned {
                Some(Some(sub)) => Some(sub.as_str()),
                Some(None) => Some(""),
                None if (repo_root_str.is_empty()
                    || (!is_paired_remote_absolute_path(cwd_path)
                        && !cwd_norm.starts_with('/')))
                    && !cwd_norm.split('/').any(|seg| seg == "..") =>
                {
                    Some(cwd_norm.as_str())
                }
                None => None,
            };
            rel.and_then(|r| ferryx_worktree::naming::managed_worktree_subdir(r, slug).flatten())
        } else {
            None
        };
        (
            remote_workspace_id.to_string(),
            Some(worktree_ident),
            sub_rel,
        )
    } else if let Some(cwd_path) = target_cwd {
        let rel = strip_paired_remote_prefix(
            &cwd_path.to_string_lossy(),
            &effective_repo_root.to_string_lossy(),
        )
        .flatten();
        (remote_workspace_id.to_string(), None, rel)
    } else {
        (remote_workspace_id.to_string(), None, None)
    }
}

/// Transport-level paired-op failures where the host may or may not have applied
/// the request: the host journal dedups by request id, so resubmitting the same
/// id is idempotent and a journal reconcile is safe to attempt.
pub fn is_retryable_paired_transport_error(code: &str) -> bool {
    matches!(
        code,
        "PAIRED_HOST_INVALID_RESPONSE" | "TIMEOUT" | "HOST_UNAVAILABLE"
    )
}

/// Returns true when `path` is a Windows remote absolute path: a drive-letter path
/// (`C:\...` or `C:/...`) or a UNC share path (`\\server\share...` or `//server/share...`).
pub fn is_windows_remote_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    let is_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\');
    let is_unc = (path.starts_with("\\\\") && !path.starts_with("\\\\\\"))
        || (path.starts_with("//") && !path.starts_with("///"));
    is_drive || is_unc
}

#[derive(Debug, PartialEq, Eq)]
enum PairedRemoteRoot {
    Unix,
    Drive(u8),
    Unc(String, String),
}

fn parse_paired_remote_path(raw: &str) -> Option<(PairedRemoteRoot, Vec<String>)> {
    if raw.trim().is_empty() {
        return None;
    }
    let norm = raw.replace('\\', "/");
    let bytes = norm.as_bytes();
    let (root, rest) = if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2] == b'/'
    {
        (
            PairedRemoteRoot::Drive(bytes[0].to_ascii_uppercase()),
            &norm[3..],
        )
    } else if (raw.starts_with("\\\\") && !raw.starts_with("\\\\\\"))
        || (norm.starts_with("//") && !norm.starts_with("///"))
    {
        let mut parts = norm[2..].split('/').filter(|s| !s.is_empty());
        let server = parts.next()?;
        let share = parts.next()?;
        if matches!(server, "." | "..") || matches!(share, "." | "..") {
            return None;
        }
        let mut segments = Vec::new();
        for seg in parts {
            if seg == ".." {
                return None;
            }
            if seg != "." {
                segments.push(seg.to_owned());
            }
        }
        return Some((
            PairedRemoteRoot::Unc(server.to_ascii_lowercase(), share.to_ascii_lowercase()),
            segments,
        ));
    } else if norm.starts_with('/') {
        (PairedRemoteRoot::Unix, norm.trim_start_matches('/'))
    } else {
        return None;
    };

    let mut segments = Vec::new();
    for seg in rest.split('/').filter(|s| !s.is_empty()) {
        if seg == ".." {
            return None;
        }
        if seg != "." {
            segments.push(seg.to_owned());
        }
    }
    Some((root, segments))
}

/// Cross-platform paired-host containment and relative-path stripping.
///
/// Returns `Some(None)` when `target_cwd` equals `repo_root`, `Some(Some(rel))` with a
/// `/`-normalized relative path (free of `..` traversal segments) when `target_cwd` is strictly
/// inside `repo_root`, and `None` when outside `repo_root`, relative, empty, or containing `..`.
pub fn strip_paired_remote_prefix(target_cwd: &str, repo_root: &str) -> Option<Option<String>> {
    let (target_root, target_segments) = parse_paired_remote_path(target_cwd)?;
    let (repo_root_kind, repo_segments) = parse_paired_remote_path(repo_root)?;
    if target_root != repo_root_kind || target_segments.len() < repo_segments.len() {
        return None;
    }
    let case_insensitive = is_windows_remote_path(repo_root) || is_windows_remote_path(target_cwd);
    let matches_prefix = target_segments
        .iter()
        .zip(repo_segments.iter())
        .all(|(t, r)| {
            if case_insensitive {
                t.eq_ignore_ascii_case(r)
            } else {
                t == r
            }
        });
    if !matches_prefix {
        return None;
    }
    let rel = &target_segments[repo_segments.len()..];
    if rel.is_empty() {
        Some(None)
    } else {
        Some(Some(rel.join("/")))
    }
}

pub fn is_paired_remote_absolute_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    path.is_absolute() || s.starts_with(['/', '\\']) || is_windows_remote_path(&s)
}

/// Whether paired-host `cmd_terminal_spawn` must fetch `Operation::Projects` before
/// issuing `CreateSession`. Only an external absolute `cwd` outside `effective_repo_root`
/// (with no managed worktree slug) needs the remote project list up front to match an
/// already-registered workspace before calling `RegisterProject`. Common spawns (workspace
/// root, managed worktree, subdir of `effective_repo_root`, or relative cwd) skip the
/// pre-flight WAN RTT and lazily recover a rotated workspace id only if `CreateSession`
/// rejects the stored id.
pub fn paired_spawn_needs_preflight_projects(
    effective_repo_root: &Path,
    target_cwd: Option<&Path>,
    worktree_slug: Option<&str>,
) -> bool {
    if worktree_slug.is_some() {
        return false;
    }
    let Some(cwd_path) = target_cwd else {
        return false;
    };
    let repo_root_str = effective_repo_root.to_string_lossy();
    let cwd_str = cwd_path.to_string_lossy();
    if strip_paired_remote_prefix(&cwd_str, &repo_root_str).is_some() {
        return false;
    }
    is_paired_remote_absolute_path(cwd_path)
}

/// Whether a failed paired-host `CreateSession` should lazily fetch `Operation::Projects`
/// to recover a rotated `remote_workspace_id` and retry once.
pub fn should_attempt_paired_workspace_recovery(
    preflight_projects_fetched: bool,
    repo_root: &Path,
    effective_repo_root: &Path,
    ambiguous: bool,
    error_code: &str,
) -> bool {
    !preflight_projects_fetched
        && (!repo_root.as_os_str().is_empty() || !effective_repo_root.as_os_str().is_empty())
        && !ambiguous
        && matches!(
            error_code,
            "PROJECT_NOT_FOUND"
                | "WORKSPACE_NOT_FOUND"
                | "WORKSPACE_ID_MISMATCH"
                | "INVALID_WORKSPACE"
                | "NOT_FOUND"
        )
}

/// Updates a paired-host `CreateSessionRequest` with a lazily recovered remote workspace id
/// and a fresh request id (keeping `worktree.ws_id` aligned with `workspace_id`).
pub fn apply_recovered_paired_workspace_id(
    request: &mut machine_protocol::CreateSessionRequest,
    new_workspace_id: &str,
    new_request_id: String,
) {
    request.request_id = new_request_id;
    request.workspace_id = new_workspace_id.to_owned();
    if let Some(ref mut wt) = request.worktree {
        wt.ws_id = new_workspace_id.to_owned();
    }
}

pub async fn send_paired_create_session<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    host_id: &str,
    generation: Epoch,
    request: &machine_protocol::CreateSessionRequest,
) -> Result<OperationResponse, ClientError> {
    let mut op_resp = daemon_client
        .paired_host_operation(OperationRequest {
            host_id: host_id.to_owned(),
            generation,
            operation: Operation::CreateSession {
                request: request.clone(),
            },
        })
        .await;

    // Bounded transport retry: PAIRED_HOST_INVALID_RESPONSE / TIMEOUT / HOST_UNAVAILABLE
    // mean the response was lost or malformed, not that the request was rejected.
    // The host journal dedups by request id, so resubmitting the same id is
    // idempotent; without this, a transient tunnel hiccup surfaces as a failed
    // user action.
    let mut resubmits = 0;
    loop {
        let retryable = match &op_resp {
            Err(e) => is_retryable_paired_transport_error(&e.code),
            Ok(_) => false,
        };
        if !retryable || resubmits >= 2 {
            break;
        }
        resubmits += 1;
        tokio::time::sleep(Duration::from_millis(300 * resubmits)).await;
        op_resp = daemon_client
            .paired_host_operation(OperationRequest {
                host_id: host_id.to_owned(),
                generation,
                operation: Operation::CreateSession {
                    request: request.clone(),
                },
            })
            .await;
    }

    op_resp
}

/// A create response that never arrived intact is not proof the request was
/// rejected — the journal may still complete it. Such codes must flow into the
/// bounded journal reconcile instead of failing the user action outright.
pub fn should_reconcile_create_error(ambiguous: bool, code: &str) -> bool {
    ambiguous
        || matches!(
            code,
            "TIMEOUT" | "OPERATION_OUTCOME_UNKNOWN" | "PAIRED_HOST_INVALID_RESPONSE"
        )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PendingCreateStatus {
    Pending,
    Completed { session_id: String },
    Adopted { proxy_session_id: String },
    Cancelled,
    Failed { error: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingCreateRecord {
    pub request_id: String,
    pub host_id: String,
    pub generation: Epoch,
    pub workspace_id: Option<String>,
    pub cancelled: bool,
    pub status: PendingCreateStatus,
    pub session: Option<machine_protocol::Session>,
    /// When the record reached a terminal status. Process-local (never persisted): it only feeds
    /// the prune of resolved records so the in-memory map cannot grow for the daemon's lifetime.
    #[serde(skip)]
    pub resolved_at: Option<Instant>,
}

static PENDING_CREATES: std::sync::LazyLock<Mutex<HashMap<String, PendingCreateRecord>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn get_pending_creates() -> HashMap<String, PendingCreateRecord> {
    ensure_pending_creates_loaded();
    PENDING_CREATES.lock().clone()
}

pub fn get_pending_create(request_id: &str) -> Option<PendingCreateRecord> {
    ensure_pending_creates_loaded();
    PENDING_CREATES.lock().get(request_id).cloned()
}

pub fn cancel_pending_create(request_id: &str) {
    ensure_pending_creates_loaded();
    {
        let mut guard = PENDING_CREATES.lock();
        if let Some(record) = guard.get_mut(request_id) {
            record.cancelled = true;
        }
    }
    persist_pending_creates();
}

// P10 (round 2): pending creates survive process restarts. The paired host's
// operation journal is the durable record; the local file keeps the logical
// intent (adopt-or-cancel) so the reaper revisits records after a restart.
static PENDING_CREATES_STORE_LOADED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

#[cfg(not(any(test, feature = "test-support")))]
fn default_pending_creates_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("FERRYX_PAIRED_PENDING_CREATES_DIR") {
        return Some(PathBuf::from(dir).join("paired_pending_creates.json"));
    }
    ferryx_remote_core::auth::canonical_remote_dir()
        .map(|dir| dir.join("paired_pending_creates.json"))
}
#[cfg(any(test, feature = "test-support"))]
fn default_pending_creates_path() -> Option<PathBuf> {
    None
}

fn ensure_pending_creates_loaded() {
    if PENDING_CREATES_STORE_LOADED.set(()).is_err() {
        return;
    }
    let Some(path) = default_pending_creates_path() else {
        return;
    };
    let Ok(data) = std::fs::read(&path) else {
        return;
    };
    if let Ok(map) = serde_json::from_slice::<HashMap<String, PendingCreateRecord>>(&data) {
        PENDING_CREATES.lock().extend(map);
    } else {
        eprintln!("[ipc::terminal] pending-create store unreadable; starting empty");
    }
}

/// Serializes disk writes of the pending-creates store without holding `PENDING_CREATES` across
/// filesystem I/O. Lock order is always `PENDING_CREATES_WRITE_LOCK -> PENDING_CREATES`.
static PENDING_CREATES_WRITE_LOCK: Mutex<()> = Mutex::new(());

fn persist_pending_creates() {
    let _write_guard = PENDING_CREATES_WRITE_LOCK.lock();
    let snapshot = pending_create_persist_snapshot();
    write_pending_creates_snapshot(&snapshot);
}

/// Clones only the still-reconcilable records so the caller can write them to disk after the
/// `PENDING_CREATES` lock is released.
fn pending_create_persist_snapshot() -> HashMap<String, PendingCreateRecord> {
    let guard = PENDING_CREATES.lock();
    // Only still-reconcilable records belong on disk; terminal records are
    // dropped so the file never grows unboundedly.
    guard
        .iter()
        .filter(|(_, r)| matches!(r.status, PendingCreateStatus::Pending))
        .map(|(key, record)| (key.clone(), record.clone()))
        .collect()
}

fn write_pending_creates_snapshot(snapshot: &HashMap<String, PendingCreateRecord>) {
    let Some(path) = default_pending_creates_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(snapshot) {
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Snapshot-then-write off the async worker: the serialize + `fs::write` of the pending-create
/// store is disk I/O that must not block a Tokio worker while it settles a paired create.
/// Acquires `PENDING_CREATES_WRITE_LOCK` on the blocking thread before taking the snapshot so
/// concurrent writers never clobber `tmp.<pid>` or overwrite newer durable state.
async fn persist_pending_creates_offloaded() {
    let _ = run_blocking(move || {
        persist_pending_creates();
        Ok::<(), IpcError>(())
    })
    .await;
}

pub fn clear_pending_creates_for_test() {
    PENDING_CREATES.lock().clear();
}

const PENDING_CREATE_BACKGROUND_WINDOW_SECS: u64 = 600;
/// First poll delay. Later polls grow geometrically to `PENDING_CREATE_BACKGROUND_MAX_POLL_MS`, so
/// an operation that stays unknown for minutes costs a handful of journal reads instead of one
/// every 250 ms for the whole window.
const PENDING_CREATE_BACKGROUND_POLL_MS: u64 = 250;
const PENDING_CREATE_BACKGROUND_MAX_POLL_MS: u64 = 5_000;
/// How long a resolved record stays readable in memory before the sweep drops it.
const PENDING_CREATE_RESOLVED_TTL: Duration = Duration::from_secs(600);

/// P10: a create whose journal outcome stayed unknown after the inline burst is
/// NOT abandoned — the logical intent is retained and a bounded background
/// reconciler keeps polling until the remote journal becomes terminal.
pub fn register_pending_create(
    host_id: &str,
    generation: Epoch,
    request_id: &str,
    cancelled: bool,
) {
    ensure_pending_creates_loaded();
    {
        PENDING_CREATES.lock().insert(
            request_id.to_string(),
            PendingCreateRecord {
                request_id: request_id.to_string(),
                host_id: host_id.to_string(),
                generation,
                workspace_id: None,
                cancelled,
                status: PendingCreateStatus::Pending,
                session: None,
                resolved_at: None,
            },
        );
    }
    persist_pending_creates();
}

fn spawn_background_create_reconciler<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    host_id: &str,
    generation: Epoch,
    request_id: &str,
) {
    let client = daemon_client.clone();
    let host_id = host_id.to_string();
    let request_id = request_id.to_string();
    ferryx_foundation::task::spawn(async move {
        let deadline = Instant::now() + Duration::from_secs(PENDING_CREATE_BACKGROUND_WINDOW_SECS);
        let mut poll_delay_ms = PENDING_CREATE_BACKGROUND_POLL_MS;
        loop {
            tokio::time::sleep(Duration::from_millis(poll_delay_ms)).await;
            poll_delay_ms =
                (poll_delay_ms + poll_delay_ms / 2).min(PENDING_CREATE_BACKGROUND_MAX_POLL_MS);
            if Instant::now() >= deadline {
                // Window exhausted: leave the record Pending so a later pass
                // (or operator action) can still reconcile it.
                break;
            }
            let (cancelled, still_pending) = {
                let guard = PENDING_CREATES.lock();
                match guard.get(&request_id) {
                    Some(record) => (
                        record.cancelled,
                        matches!(record.status, PendingCreateStatus::Pending),
                    ),
                    None => return,
                }
            };
            if !still_pending {
                return;
            }
            let journal_req = OperationRequest {
                host_id: host_id.clone(),
                generation,
                operation: Operation::Operation {
                    request_id: request_id.clone(),
                },
            };
            let journal_resp = match client.paired_host_operation(journal_req).await {
                Ok(resp) => resp,
                Err(_) => continue,
            };
            let terminal = match journal_resp.result {
                OperationResult::Operation(machine_protocol::Operation::Completed {
                    outcome,
                    ..
                }) => Some(*outcome),
                _ => None,
            };
            let Some(outcome) = terminal else { continue };
            resolve_pending_create_terminal(
                client.clone(),
                host_id.clone(),
                generation,
                request_id.clone(),
                cancelled,
                outcome,
            )
            .await;
            return;
        }
    });
}

/// P10: shared terminal resolution for a pending create whose journal outcome
/// became known. Used by the bounded background reconciler and the long-lived
/// pending-create reaper so both adopt/close identically.
async fn resolve_pending_create_terminal<L: DaemonLifecycle>(
    client: DaemonClient<L>,
    host_id: String,
    generation: Epoch,
    request_id: String,
    cancelled: bool,
    outcome: machine_protocol::OperationOutcome,
) {
    match outcome {
        machine_protocol::OperationOutcome::Session { session } => {
            if cancelled {
                let close_req = machine_protocol::CloseSessionRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    daemon_epoch: session.target.daemon_epoch,
                    remove_panes: false,
                };
                let close_res = client
                    .paired_host_operation(OperationRequest {
                        host_id: host_id.clone(),
                        generation,
                        operation: Operation::CloseSession {
                            session_id: session.target.session_id.clone(),
                            request: close_req,
                        },
                    })
                    .await;
                {
                    let mut guard = PENDING_CREATES.lock();
                    if let Some(record) = guard.get_mut(&request_id) {
                        if close_res.is_ok() {
                            record.status = PendingCreateStatus::Cancelled;
                        } else {
                            record.session = Some(session);
                        }
                        record.resolved_at = Some(Instant::now());
                    }
                }
                persist_pending_creates_offloaded().await;
            } else {
                let descriptor = crate::paired_daemon::Descriptor {
                    host_id: host_id.clone(),
                    generation,
                    target: session.target.clone(),
                    after_sequence: None,
                };
                let _discovered_session_id = session.target.session_id.clone();
                let reattach = client.paired_terminal_reattach(descriptor).await;
                {
                    let mut guard = PENDING_CREATES.lock();
                    if let Some(record) = guard.get_mut(&request_id) {
                        match reattach {
                            Ok((proxy_session_id, _)) => {
                                record.session = Some(session);
                                record.status = PendingCreateStatus::Adopted { proxy_session_id };
                            }
                            Err(_) => {
                                record.session = Some(session);
                            }
                        }
                        record.resolved_at = Some(Instant::now());
                    }
                }
                persist_pending_creates_offloaded().await;
            }
        }
        machine_protocol::OperationOutcome::Error { error } => {
            {
                let mut guard = PENDING_CREATES.lock();
                if let Some(record) = guard.get_mut(&request_id) {
                    record.status = PendingCreateStatus::Failed {
                        error: error.message.clone(),
                    };
                    record.resolved_at = Some(Instant::now());
                }
            }
            persist_pending_creates_offloaded().await;
        }
        _ => {}
    }
}

const PENDING_CREATE_REAPER_INTERVAL_SECS: u64 = 60;

/// Drops resolved records once they have been readable for their TTL, so a long-lived daemon's
/// `PENDING_CREATES` map does not grow with every create it ever settled. Pending records are
/// never pruned: they are the durable intent the reaper keeps revisiting.
fn prune_resolved_pending_creates(records: &mut HashMap<String, PendingCreateRecord>) {
    records.retain(|_, record| {
        if matches!(record.status, PendingCreateStatus::Pending) {
            return true;
        }
        record
            .resolved_at
            .is_none_or(|resolved_at| resolved_at.elapsed() < PENDING_CREATE_RESOLVED_TTL)
    });
}

/// P10 (round 2): production scanner for still-pending creates. The bounded
/// background reconciler only covers the spawn window; this reaper keeps
/// revisiting records that stayed Pending — including ones loaded from disk
/// after a restart — so a late terminal journal outcome is adopted or closed
/// instead of leaking a live remote session.
pub async fn start_pending_create_reaper<L: DaemonLifecycle>(daemon_client: Arc<DaemonClient<L>>) {
    static REAPER_STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if REAPER_STARTED.set(()).is_err() {
        return;
    }
    ferryx_foundation::task::spawn(async move {
        loop {
            let pending: Vec<PendingCreateRecord> = {
                ensure_pending_creates_loaded();
                let mut guard = PENDING_CREATES.lock();
                prune_resolved_pending_creates(&mut guard);
                guard
                    .values()
                    .filter(|r| matches!(r.status, PendingCreateStatus::Pending))
                    .cloned()
                    .collect()
            };
            for record in pending {
                let journal_req = OperationRequest {
                    host_id: record.host_id.clone(),
                    generation: record.generation,
                    operation: Operation::Operation {
                        request_id: record.request_id.clone(),
                    },
                };
                let terminal = match daemon_client.paired_host_operation(journal_req).await {
                    Ok(resp) => match resp.result {
                        OperationResult::Operation(machine_protocol::Operation::Completed {
                            outcome,
                            ..
                        }) => Some(*outcome),
                        _ => None,
                    },
                    Err(_) => None,
                };
                if let Some(outcome) = terminal {
                    resolve_pending_create_terminal(
                        (*daemon_client).clone(),
                        record.host_id.clone(),
                        record.generation,
                        record.request_id.clone(),
                        record.cancelled,
                        outcome,
                    )
                    .await;
                }
            }
            tokio::time::sleep(Duration::from_secs(PENDING_CREATE_REAPER_INTERVAL_SECS)).await;
        }
    });
}

pub async fn reconcile_ambiguous_create<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    host_id: &str,
    generation: Epoch,
    request_id: &str,
    cancelled: bool,
) -> Result<Option<machine_protocol::Session>, IpcError> {
    const MAX_RECONCILE_ATTEMPTS: usize = 3;
    let mut attempts = 0;

    loop {
        attempts += 1;
        let journal_req = OperationRequest {
            host_id: host_id.to_string(),
            generation,
            operation: Operation::Operation {
                request_id: request_id.to_string(),
            },
        };

        match daemon_client.paired_host_operation(journal_req).await {
            Ok(op_resp) => match op_resp.result {
                OperationResult::Operation(machine_protocol::Operation::Completed {
                    outcome,
                    ..
                }) => match *outcome {
                    machine_protocol::OperationOutcome::Session { session } => {
                        if cancelled {
                            let close_req = machine_protocol::CloseSessionRequest {
                                request_id: uuid::Uuid::new_v4().to_string(),
                                daemon_epoch: session.target.daemon_epoch,
                                remove_panes: false,
                            };
                            let _ = daemon_client
                                .paired_host_operation(OperationRequest {
                                    host_id: host_id.to_string(),
                                    generation,
                                    operation: Operation::CloseSession {
                                        session_id: session.target.session_id.clone(),
                                        request: close_req,
                                    },
                                })
                                .await;
                            return Ok(None);
                        }
                        return Ok(Some(session));
                    }
                    machine_protocol::OperationOutcome::Error { error } => {
                        let client_err = ClientError {
                            code: error.code.clone(),
                            machine_error: Some(Box::new(error.clone())),
                            request_id: if error.request_id.is_empty() {
                                Some(request_id.to_string())
                            } else {
                                Some(error.request_id.clone())
                            },
                            ambiguous: false,
                        };
                        return Err(map_client_error(
                            &client_err,
                            Some(host_id),
                            Some(generation),
                        ));
                    }
                    _ => {
                        let unknown_err = ClientError {
                            code: "OPERATION_OUTCOME_UNKNOWN".to_string(),
                            machine_error: None,
                            request_id: Some(request_id.to_string()),
                            ambiguous: true,
                        };
                        return Err(map_client_error(
                            &unknown_err,
                            Some(host_id),
                            Some(generation),
                        ));
                    }
                },
                OperationResult::Operation(machine_protocol::Operation::Pending { .. })
                | OperationResult::Operation(machine_protocol::Operation::OutcomeUnknown {
                    ..
                }) => {
                    if attempts >= MAX_RECONCILE_ATTEMPTS {
                        register_pending_create(host_id, generation, request_id, cancelled);
                        spawn_background_create_reconciler(
                            daemon_client,
                            host_id,
                            generation,
                            request_id,
                        );
                        let unknown_err = ClientError {
                            code: "OPERATION_OUTCOME_UNKNOWN".to_string(),
                            machine_error: None,
                            request_id: Some(request_id.to_string()),
                            ambiguous: true,
                        };
                        return Err(map_client_error(
                            &unknown_err,
                            Some(host_id),
                            Some(generation),
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                _ => {
                    if attempts >= MAX_RECONCILE_ATTEMPTS {
                        register_pending_create(host_id, generation, request_id, cancelled);
                        spawn_background_create_reconciler(
                            daemon_client,
                            host_id,
                            generation,
                            request_id,
                        );
                        let unknown_err = ClientError {
                            code: "OPERATION_OUTCOME_UNKNOWN".to_string(),
                            machine_error: None,
                            request_id: Some(request_id.to_string()),
                            ambiguous: true,
                        };
                        return Err(map_client_error(
                            &unknown_err,
                            Some(host_id),
                            Some(generation),
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            Err(e) if e.code == "OPERATION_NOT_FOUND" => {
                return Err(map_client_error(&e, Some(host_id), Some(generation)));
            }
            Err(_e) if attempts < MAX_RECONCILE_ATTEMPTS => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            Err(e) => {
                register_pending_create(host_id, generation, request_id, cancelled);
                spawn_background_create_reconciler(daemon_client, host_id, generation, request_id);
                return Err(map_client_error(&e, Some(host_id), Some(generation)));
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CleanupOutcome {
    Success,
    Unknown {
        host_id: String,
        generation: Epoch,
        session_id: String,
        daemon_epoch: Epoch,
        cleanup_request_id: String,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupRecord {
    pub host_id: String,
    pub generation: Epoch,
    pub session_id: String,
    pub daemon_epoch: Epoch,
    pub cleanup_request_id: String,
    pub attempts: usize,
    pub resolved: bool,
}

static PENDING_CLEANUPS: Mutex<Vec<CleanupRecord>> = Mutex::new(Vec::new());
static EXHAUSTED_CLEANUPS: Mutex<Vec<CleanupRecord>> = Mutex::new(Vec::new());

#[cfg(not(any(test, feature = "test-support")))]
fn default_pending_cleanups_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("FERRYX_PAIRED_PENDING_CLEANUPS_DIR") {
        return Some(PathBuf::from(dir).join("paired_pending_cleanups.json"));
    }
    ferryx_remote_core::auth::canonical_remote_dir()
        .map(|dir| dir.join("paired_pending_cleanups.json"))
}
#[cfg(any(test, feature = "test-support"))]
fn default_pending_cleanups_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("FERRYX_PAIRED_PENDING_CLEANUPS_DIR") {
        return Some(PathBuf::from(dir).join("paired_pending_cleanups.json"));
    }
    None
}

fn ensure_pending_cleanups_loaded() {
    static LOADED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if LOADED.set(()).is_err() {
        return;
    }
    let Some(path) = default_pending_cleanups_path() else {
        return;
    };
    if !path.exists() {
        return;
    }
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(_) => return,
    };
    #[derive(Deserialize)]
    struct SavedCleanups {
        pending: Vec<CleanupRecord>,
        exhausted: Vec<CleanupRecord>,
    }
    if let Ok(saved) = serde_json::from_slice::<SavedCleanups>(&data) {
        PENDING_CLEANUPS.lock().extend(saved.pending);
        EXHAUSTED_CLEANUPS.lock().extend(saved.exhausted);
    } else {
        eprintln!("[ipc::terminal] pending-cleanup store unreadable; starting empty");
    }
}

fn persist_pending_cleanups() {
    let Some(path) = default_pending_cleanups_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    #[derive(Serialize)]
    struct SavedCleanups<'a> {
        pending: &'a Vec<CleanupRecord>,
        exhausted: &'a Vec<CleanupRecord>,
    }
    let pending_guard = PENDING_CLEANUPS.lock();
    let exhausted_guard = EXHAUSTED_CLEANUPS.lock();
    let saved = SavedCleanups {
        pending: &pending_guard,
        exhausted: &exhausted_guard,
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&saved) {
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

pub fn get_pending_cleanups() -> Vec<CleanupRecord> {
    ensure_pending_cleanups_loaded();
    PENDING_CLEANUPS.lock().clone()
}

pub fn get_exhausted_cleanups() -> Vec<CleanupRecord> {
    ensure_pending_cleanups_loaded();
    EXHAUSTED_CLEANUPS.lock().clone()
}

pub fn clear_pending_cleanups_for_test() {
    PENDING_CLEANUPS.lock().clear();
    EXHAUSTED_CLEANUPS.lock().clear();
}

pub fn clear_exhausted_cleanups_for_test() {
    EXHAUSTED_CLEANUPS.lock().clear();
}

/// Notes that a pane took the session over: attempts still running leave it open, and its retried
/// closes are dropped.
pub async fn forget_pending_cleanups(host_id: &str, session_id: &str) {
    ensure_pending_cleanups_loaded();
    for watched in WATCHED_SESSIONS.lock().iter() {
        if watched.is(host_id, session_id) {
            watched.attached.store(true, Ordering::SeqCst);
        }
    }
    let removed = {
        let mut guard = PENDING_CLEANUPS.lock();
        let before = guard.len();
        guard.retain(|record| record.host_id != host_id || record.session_id != session_id);
        guard.len() != before
    };
    if removed {
        let _ = run_blocking(|| {
            persist_pending_cleanups();
            Ok::<(), IpcError>(())
        })
        .await;
    }
}

pub async fn start_cleanup_reaper<L: DaemonLifecycle>(daemon_client: Arc<DaemonClient<L>>) {
    ensure_pending_cleanups_loaded();
    // P11: schedule the cleanup reaper from a real lifecycle. One reaper per
    // process; the first pass runs immediately so restart-time leftovers are
    // resolved without waiting for the tick interval.
    static REAPER_STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if REAPER_STARTED.set(()).is_err() {
        return;
    }
    ferryx_foundation::task::spawn(async move {
        loop {
            let resolved = reap_cleanup_unknowns(&daemon_client).await;
            if resolved > 0 {
                eprintln!("[ipc::terminal] cleanup reaper resolved {resolved} ambiguous close(s)");
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

struct WatchedSession {
    host_id: String,
    session_id: String,
    attached: AtomicBool,
    closing: AtomicBool,
}

impl WatchedSession {
    fn is(&self, host_id: &str, session_id: &str) -> bool {
        self.host_id == host_id && self.session_id == session_id
    }
}

static WATCHED_SESSIONS: Mutex<Vec<Arc<WatchedSession>>> = Mutex::new(Vec::new());

/// One attempt's hold on the host session it was handed, from before its attach to its end. A host
/// answers several attempts with the same session, so the one that gives up must not close a
/// session another attached meanwhile or is still attaching.
pub struct SessionWatch(Arc<WatchedSession>);

impl SessionWatch {
    /// Starts the watch of an attempt that is about to attach `descriptor`. A late create answer can
    /// name a session another attempt attached before this watch existed, which only the daemon's
    /// proxies still show. The daemon is asked before this attempt attaches, so the proxy found is
    /// never its own. An unanswered question counts as attached: a running pane outweighs an idle
    /// session.
    pub async fn before_attach<L: DaemonLifecycle>(
        daemon_client: &DaemonClient<L>,
        descriptor: &crate::paired_daemon::Descriptor,
    ) -> Self {
        let host_id = &descriptor.host_id;
        let session_id = &descriptor.target.session_id;
        let watch = Self::start(host_id, session_id);
        let attached = match machine_protocol::proxy_backend_id(host_id, &descriptor.target) {
            Ok(proxy_id) => daemon_client
                .paired_terminal_descriptor(proxy_id)
                .await
                .map(|held| held.is_some())
                .map_err(|error| error.code),
            Err(error) => Err(error.to_string()),
        };
        if attached.as_ref().copied().unwrap_or(true) {
            watch.0.attached.store(true, Ordering::SeqCst);
        }
        if let Err(error) = attached {
            tracing::warn!(
                %host_id,
                %session_id,
                %error,
                "Could not tell whether a pane holds the session; it stays open if this attach fails"
            );
        }
        watch
    }

    fn start(host_id: &str, session_id: &str) -> Self {
        let watched = Arc::new(WatchedSession {
            host_id: host_id.to_owned(),
            session_id: session_id.to_owned(),
            attached: AtomicBool::new(false),
            closing: AtomicBool::new(false),
        });
        WATCHED_SESSIONS.lock().push(watched.clone());
        Self(watched)
    }

    fn attached_elsewhere(&self) -> bool {
        self.0.attached.load(Ordering::SeqCst)
    }

    /// Whether closing the session falls to this attempt. Of several that give up, the last does.
    fn claim_close(&self) -> bool {
        let mut watched = WATCHED_SESSIONS.lock();
        let held = self.attached_elsewhere()
            || watched.iter().any(|other| {
                !Arc::ptr_eq(other, &self.0)
                    && other.is(&self.0.host_id, &self.0.session_id)
                    && !other.closing.load(Ordering::SeqCst)
            });
        if held {
            watched.retain(|other| !Arc::ptr_eq(other, &self.0));
        } else {
            self.0.closing.store(true, Ordering::SeqCst);
        }
        !held
    }
}

impl Drop for SessionWatch {
    fn drop(&mut self) {
        WATCHED_SESSIONS
            .lock()
            .retain(|other| !Arc::ptr_eq(other, &self.0));
    }
}

/// Closes the session of an attempt that could not attach it; `None` when it is left to a newer one.
pub async fn close_abandoned_session<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    watch: &SessionWatch,
    generation: Epoch,
    daemon_epoch: Epoch,
) -> Option<CleanupOutcome> {
    if !watch.claim_close() {
        return None;
    }
    let request_id = uuid::Uuid::new_v4().to_string();
    Some(send_cleanup_close(daemon_client, watch, generation, daemon_epoch, request_id).await)
}

pub async fn execute_cleanup_close<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    host_id: &str,
    generation: Epoch,
    session_id: &str,
    daemon_epoch: Epoch,
    cleanup_request_id: String,
) -> CleanupOutcome {
    let watch = SessionWatch::start(host_id, session_id);
    watch.0.closing.store(true, Ordering::SeqCst);
    send_cleanup_close(
        daemon_client,
        &watch,
        generation,
        daemon_epoch,
        cleanup_request_id,
    )
    .await
}

async fn send_cleanup_close<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    watch: &SessionWatch,
    generation: Epoch,
    daemon_epoch: Epoch,
    cleanup_request_id: String,
) -> CleanupOutcome {
    let WatchedSession {
        host_id,
        session_id,
        ..
    } = &*watch.0;
    let close_req = machine_protocol::CloseSessionRequest {
        request_id: cleanup_request_id.clone(),
        daemon_epoch,
        remove_panes: false,
    };
    let op_req = OperationRequest {
        host_id: host_id.clone(),
        generation,
        operation: Operation::CloseSession {
            session_id: session_id.clone(),
            request: close_req,
        },
    };

    match daemon_client.paired_host_operation(op_req).await {
        Ok(_) => CleanupOutcome::Success,
        Err(e) if e.code == "SESSION_NOT_FOUND" => CleanupOutcome::Success,
        Err(e)
            if e.ambiguous
                || matches!(e.code.as_str(), "TIMEOUT" | "OPERATION_OUTCOME_UNKNOWN") =>
        {
            let journal_req = OperationRequest {
                host_id: host_id.clone(),
                generation,
                operation: Operation::Operation {
                    request_id: cleanup_request_id.clone(),
                },
            };
            let journal = daemon_client.paired_host_operation(journal_req).await;
            let completed_no_content = matches!(
                journal.map(|response| response.result),
                Ok(OperationResult::Operation(machine_protocol::Operation::Completed {
                    ref outcome,
                    ..
                })) if matches!(**outcome, machine_protocol::OperationOutcome::NoContent)
            );
            if completed_no_content {
                return CleanupOutcome::Success;
            }
            {
                // Checked under the lock `forget_pending_cleanups` takes after it notes an attach.
                let mut pending = PENDING_CLEANUPS.lock();
                if !watch.attached_elsewhere() {
                    pending.push(CleanupRecord {
                        host_id: host_id.clone(),
                        generation,
                        session_id: session_id.clone(),
                        daemon_epoch,
                        cleanup_request_id: cleanup_request_id.clone(),
                        attempts: 1,
                        resolved: false,
                    });
                }
            }
            persist_pending_cleanups();
            CleanupOutcome::Unknown {
                host_id: host_id.clone(),
                generation,
                session_id: session_id.clone(),
                daemon_epoch,
                cleanup_request_id,
            }
        }
        Err(e) => CleanupOutcome::Failed { error: e.code },
    }
}

pub async fn reap_cleanup_unknowns<L: DaemonLifecycle>(daemon_client: &DaemonClient<L>) -> usize {
    ensure_pending_cleanups_loaded();
    // P11: the reaper works on a cloned snapshot while every unresolved record
    // stays in the authoritative pending vector — persistable at all times, so a
    // restart during any network await cannot lose an outstanding cleanup intent.
    let snapshot: Vec<CleanupRecord> = PENDING_CLEANUPS.lock().clone();

    let mut resolved_count = 0;
    const MAX_REAP_ATTEMPTS: usize = 3;

    for mut item in snapshot {
        if item.attempts >= MAX_REAP_ATTEMPTS {
            // P11: exhausted cleanups must be retained, not silently dropped —
            // the uncertainty is still real and must stay observable/diagnosable.
            retain_pending_cleanups(&item.cleanup_request_id);
            EXHAUSTED_CLEANUPS.lock().push(item);
            persist_pending_cleanups();
            continue;
        }
        item.attempts += 1;
        // Persist the attempt bump before the network await: a crash mid-await
        // keeps both the record and its attempt progression on disk.
        if !update_pending_cleanup(&item) {
            // A pane took the session over since the snapshot.
            continue;
        }
        persist_pending_cleanups();

        let journal_req = OperationRequest {
            host_id: item.host_id.clone(),
            generation: item.generation,
            operation: Operation::Operation {
                request_id: item.cleanup_request_id.clone(),
            },
        };

        match daemon_client.paired_host_operation(journal_req).await {
            Ok(resp) => {
                if let OperationResult::Operation(machine_protocol::Operation::Completed {
                    outcome,
                    ..
                }) = resp.result
                {
                    retain_pending_cleanups(&item.cleanup_request_id);
                    if matches!(*outcome, machine_protocol::OperationOutcome::Error { .. }) {
                        item.resolved = true;
                        EXHAUSTED_CLEANUPS.lock().push(item);
                    }
                    resolved_count += 1;
                    persist_pending_cleanups();
                    continue;
                }
            }
            Err(e) => {
                if e.code == "OPERATION_NOT_FOUND" && update_pending_cleanup(&item) {
                    let retry_req_id = uuid::Uuid::new_v4().to_string();
                    let close_req = machine_protocol::CloseSessionRequest {
                        request_id: retry_req_id,
                        daemon_epoch: item.daemon_epoch,
                        remove_panes: false,
                    };
                    let retry_op = OperationRequest {
                        host_id: item.host_id.clone(),
                        generation: item.generation,
                        operation: Operation::CloseSession {
                            session_id: item.session_id.clone(),
                            request: close_req,
                        },
                    };
                    if daemon_client.paired_host_operation(retry_op).await.is_ok() {
                        retain_pending_cleanups(&item.cleanup_request_id);
                        resolved_count += 1;
                        persist_pending_cleanups();
                        continue;
                    }
                }
            }
        }
    }
    resolved_count
}

fn retain_pending_cleanups(cleanup_request_id: &str) {
    PENDING_CLEANUPS
        .lock()
        .retain(|r| r.cleanup_request_id != cleanup_request_id);
}

/// Writes the record back; false when it is no longer pending.
fn update_pending_cleanup(record: &CleanupRecord) -> bool {
    let mut guard = PENDING_CLEANUPS.lock();
    let Some(existing) = guard
        .iter_mut()
        .find(|r| r.cleanup_request_id == record.cleanup_request_id)
    else {
        return false;
    };
    *existing = record.clone();
    true
}

pub fn split_stage_deadline(remaining_ms: u64, cap: u64) -> Result<tokio::time::Instant, IpcError> {
    let budget = clip_stage_budget(remaining_ms, cap);
    if budget == 0 {
        return Err(IpcError::new(
            IpcErrorCode::SpawnAttemptTimeout,
            "Split attempt budget exhausted",
        ));
    }
    Ok(tokio::time::Instant::now() + Duration::from_millis(budget))
}

/// The source pane's cwd is a hint, not a precondition: a source whose shell already exited
/// (the daemon answers SESSION_NOT_FOUND) must not fail the split, it starts at the worktree
/// root instead, as plain spawn does. Transport failures still fail the stage.
pub fn inherited_split_cwd(
    described: Result<DaemonSessionDetails, IpcError>,
) -> Result<Option<PathBuf>, IpcError> {
    match described {
        Ok(details) => Ok(details.cwd.map(PathBuf::from)),
        Err(error) if error.code == IpcErrorCode::SessionNotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn split_wire_epoch(operation: SplitOperationResult) -> SplitOperationResult<String> {
    use SplitOperationResult as R;
    match operation {
        R::Absent { can_create } => R::Absent { can_create },
        R::Pending { cancel_requested } => R::Pending { cancel_requested },
        R::Created {
            session_id,
            daemon_epoch,
            session,
            ownership,
        } => R::Created {
            session_id,
            daemon_epoch: daemon_epoch.to_string(),
            session,
            ownership,
        },
        R::Cancelled => R::Cancelled,
        R::Exited => R::Exited,
        R::Failed { error, no_child } => R::Failed { error, no_child },
        R::Unknown { reason } => R::Unknown { reason },
    }
}

pub async fn get_terminal_cwd<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    session_id: String,
) -> Result<TerminalCwdResponse, IpcError> {
    if let Some(cwd) = get_cached_cwd(&session_id) {
        if is_plausible_absolute_cwd(&cwd) {
            return Ok(TerminalCwdResponse { cwd });
        }
        invalidate_cached_cwd(&session_id);
    }

    let details = daemon_client.describe_session(&session_id).await?;
    let cwd_str = details
        .cwd
        .ok_or_else(|| IpcError::internal("terminal cwd is unavailable"))?;
    let cwd = PathBuf::from(cwd_str);
    if !is_plausible_absolute_cwd(&cwd) {
        return Err(IpcError::internal("terminal cwd is unavailable"));
    }
    update_cached_cwd(session_id, cwd.clone());
    Ok(TerminalCwdResponse { cwd })
}

/// The daemon's sessions, and whether it could describe every one it holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSessionInventory {
    pub completeness: Completeness,
    pub sessions: Vec<TerminalSessionSummary>,
}

pub async fn list_terminal_sessions<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
) -> Result<TerminalSessionInventory, IpcError> {
    use futures_util::stream::{self, StreamExt};
    if let Some(summaries) = daemon_client.list_session_summaries().await? {
        let sessions = summaries
            .sessions
            .into_iter()
            .map(|entry| TerminalSessionSummary {
                session_id: entry.session_id,
                worktree_path: entry.cwd.map(PathBuf::from),
                running: entry.running,
                daemon_epoch: entry.daemon_epoch,
                incarnation: entry.incarnation,
                target_epoch: entry.target_epoch,
                continuity: entry.continuity,
            })
            .collect();
        return Ok(TerminalSessionInventory {
            completeness: summaries.completeness,
            sessions,
        });
    }
    const DESCRIBE_CONCURRENCY: usize = 8;
    let session_ids = daemon_client.list_sessions().await?;
    let listed = session_ids.len();
    let sessions: Vec<TerminalSessionSummary> = stream::iter(session_ids)
        .map(|session_id| async move {
            let (details, daemon_epoch) = daemon_client
                .describe_session_identity(&session_id)
                .await
                .ok()?;
            Some(TerminalSessionSummary {
                session_id,
                worktree_path: details.cwd.map(PathBuf::from),
                running: details.running,
                daemon_epoch,
                incarnation: details.incarnation,
                target_epoch: details.target_epoch,
                continuity: details.continuity,
            })
        })
        .buffered(DESCRIBE_CONCURRENCY)
        .filter_map(std::future::ready)
        .collect()
        .await;
    let completeness = if sessions.len() == listed {
        Completeness::Complete
    } else {
        Completeness::Partial
    };
    Ok(TerminalSessionInventory {
        completeness,
        sessions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_core::framing::{
        encode_terminal_output_frame, TerminalReplayGapFields, TERMINAL_OUTPUT_FRAME_HAS_GAP,
    };
    use ferryx_daemon_client::daemon::protocol::{AgentLauncher, DaemonSessionDetailsParams};
    use ferryx_daemon_client::ipc::terminal::SpawnTerminalRequest;

    #[test]
    fn spawn_epoch_names_the_paired_machine_for_a_proxy_and_this_daemon_otherwise() {
        let mut details = DaemonSessionDetails::new(DaemonSessionDetailsParams {
            session_id: "session-1".into(),
            workspace_id: Some("ws-1".into()),
            worktree: None,
            cwd: Some("/repo".into()),
            cols: 80,
            rows: 24,
            running: true,
            start_sequence: None,
            end_sequence: None,
            last_output_age_ms: None,
            suspended: false,
        });
        details.incarnation = Some("inc-1".into());
        let mut spawned = DaemonSpawnResult {
            session_id: "session-1".into(),
            epoch: 41,
            session: details,
        };
        assert_eq!(spawn_epoch(&spawned), "41");
        spawned.session.target_epoch = Some("7".into());
        assert_eq!(spawn_epoch(&spawned), "7");
    }

    #[test]
    fn paired_resume_preserves_conversation_and_launcher_but_uses_host_store() {
        let startup = TerminalStartup::AgentResume {
            agent_type: "omo".into(),
            provider_session: serde_json::from_value(serde_json::json!({
                "key": "session_id", "id": "conversation-original", "launcher": "mhc",
                "transcriptPath": "/desktop/session.jsonl"
            }))
            .unwrap(),
            profile: None,
        };
        let machine_protocol::Startup::AgentResume {
            provider_session, ..
        } = paired_resume_startup(Some(&startup))
        else {
            panic!("agent startup must not become a shell");
        };
        assert_eq!(provider_session.id, "conversation-original");
        assert_eq!(provider_session.launcher, Some(AgentLauncher::Mhc));
        assert!(provider_session.transcript_path.is_none());
    }

    #[test]
    fn agent_launch_on_a_daemon_without_the_capability_is_refused_as_unsupported() {
        assert!(require_agent_launch(true).is_ok());
        let refusal = require_agent_launch(false).expect_err("older daemon must be refused");
        assert_eq!(refusal.code, IpcErrorCode::Unsupported);
    }

    #[test]
    fn paired_remote_startup_refuses_a_launch_profile() {
        let refused = paired_remote_startup(Some(&TerminalStartup::AgentLaunch {
            command: "claude".into(),
            args: Vec::new(),
            account_id: None,
            profile: Some(ferryx_agent_control_proto::LaunchProfile {
                role: ferryx_agent_control_proto::LaunchRole::Worker,
                instructions_file: None,
                mcp_servers: Vec::new(),
                permission: None,
                env: Default::default(),
                hub_env: Default::default(),
                vault: false,
            }),
        }))
        .expect_err("another computer never starts a profiled pane");
        assert_eq!(refused.code, IpcErrorCode::Unsupported);
    }

    #[test]
    fn paired_remote_startup_maps_confirmed_agent_launches_and_refuses_unmappable_ones() {
        use machine_protocol::Startup;

        let claude = paired_remote_startup(Some(&TerminalStartup::AgentLaunch {
            command: "claude".into(),
            args: vec![
                "--model".into(),
                "sonnet".into(),
                "--effort".into(),
                "high".into(),
                "--permission-mode".into(),
                "acceptEdits".into(),
            ],
            account_id: None,
            profile: None,
        }))
        .expect("claude launch maps");
        assert_eq!(
            claude,
            Startup::AgentLaunch {
                agent_type: "claude".into(),
                model: Some("sonnet".into()),
                effort: Some("high".into()),
                permission_mode: Some("auto-accept-edits".into()),
            }
        );

        let codex = paired_remote_startup(Some(&TerminalStartup::AgentLaunch {
            command: "codex.exe".into(),
            args: vec![
                "--model".into(),
                "gpt-5".into(),
                "-c".into(),
                "model_reasoning_effort=xhigh".into(),
                "-a".into(),
                "on-request".into(),
            ],
            account_id: None,
            profile: None,
        }))
        .expect("codex launch maps");
        assert_eq!(
            codex,
            Startup::AgentLaunch {
                agent_type: "codex".into(),
                model: Some("gpt-5".into()),
                effort: Some("xhigh".into()),
                permission_mode: Some("supervised".into()),
            }
        );

        let maho = paired_remote_startup(Some(&TerminalStartup::AgentLaunch {
            command: "mhc".into(),
            args: vec!["--thinking".into(), "medium".into()],
            account_id: None,
            profile: None,
        }))
        .expect("mhc resolves to maho");
        assert_eq!(
            maho,
            Startup::AgentLaunch {
                agent_type: "maho".into(),
                model: None,
                effort: Some("medium".into()),
                permission_mode: None,
            }
        );

        for unmappable in [
            TerminalStartup::AgentLaunch {
                command: "/opt/custom/claude".into(),
                args: Vec::new(),
                account_id: None,
                profile: None,
            },
            TerminalStartup::AgentLaunch {
                command: "claude".into(),
                args: vec!["--append-system-prompt".into(), "custom".into()],
                account_id: None,
                profile: None,
            },
            TerminalStartup::AgentLaunch {
                command: "claude".into(),
                args: Vec::new(),
                account_id: Some("acct-1".into()),
                profile: None,
            },
            TerminalStartup::SetupCommand {
                command: "npm install".into(),
            },
            TerminalStartup::Shell {
                env: [("EDITOR".to_string(), "vim".to_string())].into(),
            },
        ] {
            let err = paired_remote_startup(Some(&unmappable)).expect_err("must refuse");
            assert_eq!(err.code, IpcErrorCode::Unsupported, "{unmappable:?}");
        }
    }

    #[test]
    fn remote_agent_launch_capability_refusal_maps_to_unsupported() {
        let missing_cap = IpcError::new(
            IpcErrorCode::Custom("PAIRED_HOST_CAPABILITY_UNAVAILABLE".into()),
            "missing sessionAgentLaunchV1",
        );
        assert_eq!(
            map_remote_agent_launch_error(missing_cap.clone(), true).code,
            IpcErrorCode::Unsupported
        );
        assert_eq!(
            map_remote_agent_launch_error(missing_cap, false).code,
            IpcErrorCode::Custom("PAIRED_HOST_CAPABILITY_UNAVAILABLE".into())
        );

        let launch_unsupported = IpcError::new(
            IpcErrorCode::Custom(crate::launch_startup::AGENT_LAUNCH_UNSUPPORTED.into()),
            "unsupported flag",
        );
        assert_eq!(
            map_remote_agent_launch_error(launch_unsupported, true).code,
            IpcErrorCode::Unsupported
        );

        let other = IpcError::new(IpcErrorCode::HostUnavailable, "offline");
        assert_eq!(
            map_remote_agent_launch_error(other, true).code,
            IpcErrorCode::HostUnavailable
        );
    }

    #[test]
    fn setup_command_on_a_daemon_without_the_capability_is_refused_as_unsupported() {
        assert!(require_setup_command(true).is_ok());
        let refusal = require_setup_command(false).expect_err("older daemon must be refused");
        assert_eq!(refusal.code, IpcErrorCode::Unsupported);
    }

    #[test]
    fn profile_environment_on_a_daemon_without_the_capability_is_refused_as_unsupported() {
        assert!(require_shell_env(true).is_ok());
        let refusal = require_shell_env(false).expect_err("older daemon must be refused");
        assert_eq!(refusal.code, IpcErrorCode::Unsupported);
    }

    #[test]
    fn local_split_reliability_stage_budget_is_clipped() {
        assert!(split_stage_deadline(0, 9000).is_err());
        assert_eq!(clip_stage_budget(1000, 9000), 1000);
        assert_eq!(clip_stage_budget(9000, 3000), 3000);
    }

    #[test]
    fn split_cwd_inheritance_tolerates_an_exited_source_but_not_transport_failure() {
        let missing = IpcError::new(IpcErrorCode::SessionNotFound, "Session 'source' not found");
        assert_eq!(inherited_split_cwd(Err(missing)).unwrap(), None);
        let transport = IpcError::new(IpcErrorCode::SpawnAttemptTimeout, "timed out");
        assert_eq!(
            inherited_split_cwd(Err(transport)).unwrap_err().code,
            IpcErrorCode::SpawnAttemptTimeout
        );
    }

    fn spawn_size_from_wire(json: serde_json::Value) -> (u16, u16) {
        let request: SpawnTerminalRequest = serde_json::from_value(json).unwrap();
        (
            spawn_dimension(
                request.cols,
                DEFAULT_SPAWN_COLS,
                ferryx_terminal::protocol_dto::MAX_RESIZE_COLS,
            ),
            spawn_dimension(
                request.rows,
                DEFAULT_SPAWN_ROWS,
                ferryx_terminal::protocol_dto::MAX_RESIZE_ROWS,
            ),
        )
    }

    #[test]
    fn spawn_request_initial_size_reaches_spawn_and_rejects_invalid() {
        let base = serde_json::json!({ "workspaceId": "ws", "worktree": null });
        let with = |cols: serde_json::Value, rows: serde_json::Value| {
            let mut json = base.clone();
            json["cols"] = cols;
            json["rows"] = rows;
            json
        };
        assert_eq!(spawn_size_from_wire(with(132.into(), 40.into())), (132, 40));
        assert_eq!(spawn_size_from_wire(base.clone()), (80, 24));
        assert_eq!(
            spawn_size_from_wire(with(serde_json::Value::Null, serde_json::Value::Null)),
            (80, 24)
        );
        assert_eq!(spawn_size_from_wire(with(0.into(), 0.into())), (80, 24));
        assert_eq!(
            spawn_size_from_wire(with(1001.into(), 1001.into())),
            (80, 24)
        );
        assert_eq!(spawn_size_from_wire(with(1000.into(), 1.into())), (1000, 1));
        assert!(
            serde_json::from_value::<SpawnTerminalRequest>(with((-1).into(), 40.into())).is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn initial_spawn_wire_dimensions_are_visible_to_the_real_pty() {
        let (cols, rows) = spawn_size_from_wire(serde_json::json!({
            "workspaceId": "ws", "worktree": null, "cols": 132, "rows": 40,
        }));
        let manager = ferryx_terminal::PtyManager::new();
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args(["-c", "stty size"]);
        let (session_id, mut output) = manager.spawn(command, cols, rows).unwrap();
        let captured = tokio::time::timeout(Duration::from_secs(10), async {
            let mut bytes = Vec::new();
            while let Some(chunk) = output.recv().await {
                bytes.extend_from_slice(&chunk);
            }
            bytes
        })
        .await;
        if manager.has_session(&session_id) {
            manager.close_session(&session_id).await.unwrap();
        }
        let bytes = captured.expect("stty completes before timeout");
        let size = String::from_utf8(bytes).unwrap();
        assert_eq!(size.split_whitespace().collect::<Vec<_>>(), ["40", "132"]);
        eprintln!("INITIAL_PTY_SIZE={}", size.trim());
    }

    /// Serializes the tests that use the process-wide cleanup lists.
    #[cfg(unix)]
    static CLEANUPS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// The session the fake daemon answers every create with.
    #[cfg(unix)]
    fn created_session(workspace_id: String) -> machine_protocol::Session {
        machine_protocol::Session {
            title: None,
            agent_type: None,
            target: machine_protocol::RemoteTerminalTarget {
                machine_id: "machine".into(),
                daemon_epoch: Epoch(1),
                session_id: "created".into(),
            },
            workspace_id,
            worktree: None,
            cwd: "/remote".into(),
            cols: 80,
            rows: 24,
            running: true,
            provider_session: None,
            launch_provider_session: None,
            start_sequence: Epoch(0),
            end_sequence: Epoch(0),
            pid: None,
            thread_title: None,
            foreground: None,
            continuity: None,
        }
    }

    #[cfg(unix)]
    fn paired_host() -> ferryx_paired_host_runtime::inventory::HostView {
        use ferryx_paired_host_runtime::inventory::{AuthStatus, GrantScope, HostView};
        HostView {
            host_id: "host".into(),
            relay_origin: "https://relay.example".into(),
            machine_id: "machine".into(),
            display_label: "host".into(),
            grant_scope: GrantScope::Machine,
            generation: Epoch(1),
            auth_status: AuthStatus::Paired,
            online: true,
            ssh_host_id: None,
            device_id: None,
            unavailable_reason: None,
            published_origins: Vec::new(),
        }
    }

    /// A daemon that answers every close as ambiguous, every journal query as unknown and every
    /// attach as busy. With `attach` a pane attaches the session before the journal answer, and
    /// before a create is answered with it.
    #[cfg(unix)]
    fn serve_ambiguous_closes(
        listener: tokio::net::UnixListener,
        attach: Option<(&'static str, &'static str)>,
    ) -> Arc<std::sync::atomic::AtomicUsize> {
        use ferryx_daemon_client::daemon::protocol::{
            DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION,
        };
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let closes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let served = closes.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let closes = served.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let refuse = |code: &str, ambiguous: bool| {
                            DaemonResponse::PairedHostOperationError {
                                error: ClientError {
                                    code: code.into(),
                                    machine_error: None,
                                    ambiguous,
                                    request_id: None,
                                },
                            }
                        };
                        let response = match serde_json::from_str(&line).unwrap() {
                            DaemonRequest::Handshake { .. } => DaemonResponse::HandshakeOk {
                                version: DAEMON_PROTOCOL_VERSION,
                                pid: std::process::id(),
                                epoch: 1,
                                binary_path: None,
                                binary_mtime_ms: None,
                                daemon_version: None,
                                capabilities: Vec::new(),
                                admission_time_unix_ms: None,
                            },
                            DaemonRequest::GetCapabilities => DaemonResponse::CapabilitiesOk {
                                capabilities: vec!["pairedHostInventoryV1".into()],
                            },
                            DaemonRequest::PairedHostOperation { request } => {
                                match request.operation {
                                    Operation::CreateSession { request } => {
                                        if let Some((host_id, session_id)) = attach {
                                            let _newer = SessionWatch::start(host_id, session_id);
                                            forget_pending_cleanups(host_id, session_id).await;
                                        }
                                        DaemonResponse::PairedHostOperationOk {
                                            response: OperationResponse {
                                                host_id: "host".into(),
                                                generation: Epoch(1),
                                                result: OperationResult::CreateSession(
                                                    created_session(request.workspace_id),
                                                ),
                                            },
                                        }
                                    }
                                    Operation::CloseSession { .. } => {
                                        closes.fetch_add(1, Ordering::SeqCst);
                                        refuse("TIMEOUT", true)
                                    }
                                    Operation::Operation { .. } => {
                                        if let Some((host_id, session_id)) = attach {
                                            forget_pending_cleanups(host_id, session_id).await;
                                        }
                                        refuse("OPERATION_NOT_FOUND", false)
                                    }
                                    other => panic!("unexpected operation {other:?}"),
                                }
                            }
                            DaemonRequest::PairedHostList => DaemonResponse::PairedHostListOk {
                                hosts: vec![paired_host()],
                            },
                            DaemonRequest::PairedTerminalDescriptor { session_id } => {
                                let target = created_session("ws".into()).target;
                                let proxy_id =
                                    machine_protocol::proxy_backend_id("host", &target).unwrap();
                                assert_eq!(session_id, proxy_id);
                                DaemonResponse::PairedTerminalDescriptorOk {
                                    descriptor: attach.map(|_| crate::paired_daemon::Descriptor {
                                        host_id: "host".into(),
                                        generation: Epoch(1),
                                        target,
                                        after_sequence: None,
                                    }),
                                }
                            }
                            DaemonRequest::PairedTerminalReattach { .. } => {
                                refuse("PAIRED_PROXY_BUSY", false)
                            }
                            _ => panic!("unexpected request {line}"),
                        };
                        let mut bytes = serde_json::to_vec(&response).unwrap();
                        bytes.push(b'\n');
                        if write.write_all(&bytes).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        closes
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_abandoned_session_is_closed_only_by_the_last_attempt_that_failed_to_attach_it() {
        use ferryx_daemon_client::daemon::client::ConnectOnlyLifecycle;
        let _guard = CLEANUPS_LOCK.lock().await;
        clear_pending_cleanups_for_test();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("abandoned.sock");
        let closes = serve_ambiguous_closes(tokio::net::UnixListener::bind(&socket).unwrap(), None);
        let client = DaemonClient::<ConnectOnlyLifecycle>::new_with_socket(socket);
        let close = |watch| close_abandoned_session(&client, watch, Epoch(1), Epoch(1));

        // A newer attempt attached it.
        let older = SessionWatch::start("host", "attached");
        let newer = SessionWatch::start("host", "attached");
        forget_pending_cleanups("host", "attached").await;
        drop(newer);
        assert!(close(&older).await.is_none());

        // A newer attempt is still attaching it, and then fails as well.
        let older = SessionWatch::start("host", "shared");
        let newer = SessionWatch::start("host", "shared");
        assert!(close(&older).await.is_none());
        assert_eq!(closes.load(Ordering::SeqCst), 0);
        assert!(close(&newer).await.is_some());
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert_eq!(get_pending_cleanups().len(), 1);
        clear_pending_cleanups_for_test();
    }

    /// Spawns on the paired host with an attach that fails as busy; returns how many closes it sent.
    #[cfg(unix)]
    async fn closes_of_a_spawn_that_cannot_attach(
        attach: Option<(&'static str, &'static str)>,
    ) -> usize {
        use ferryx_daemon_client::daemon::client::ConnectOnlyLifecycle;
        let _guard = CLEANUPS_LOCK.lock().await;
        clear_pending_cleanups_for_test();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("spawn.sock");
        let closes =
            serve_ambiguous_closes(tokio::net::UnixListener::bind(&socket).unwrap(), attach);
        let client = DaemonClient::<ConnectOnlyLifecycle>::new_with_socket(socket);
        let request = SpawnTerminalRequest {
            workspace_id: "daemon:project".into(),
            worktree: None,
            cwd: None,
            cols: None,
            rows: None,
            client_request_id: None,
            shell: None,
            startup: Some(TerminalStartup::PairedDaemon {
                host_id: "host".into(),
                remote_workspace_id: "ws".into(),
            }),
            inherit_from_session_id: None,
            create_only: None,
            prepared_local_split: None,
            remaining_ms: None,
            session_id: None,
        };
        let error = crate::spawn_orchestrator::spawn_terminal_headless(
            &client,
            &ferryx_worktree::WorkspaceRegistry::new(),
            request,
            None,
            Some(dir.path().to_path_buf()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            serde_json::to_value(&error.code).unwrap(),
            "PAIRED_PROXY_BUSY"
        );
        clear_pending_cleanups_for_test();
        closes.load(Ordering::SeqCst)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_create_answer_later_than_another_attempts_attach_does_not_close_its_session() {
        let attached = Some(("host", "created"));
        assert_eq!(closes_of_a_spawn_that_cannot_attach(attached).await, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_created_session_that_no_pane_holds_is_closed_when_its_attach_fails() {
        assert_eq!(closes_of_a_spawn_that_cannot_attach(None).await, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_ambiguous_close_is_not_retried_once_a_pane_attached_the_session() {
        use ferryx_daemon_client::daemon::client::ConnectOnlyLifecycle;
        let _guard = CLEANUPS_LOCK.lock().await;
        clear_pending_cleanups_for_test();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("attached.sock");
        let closes = serve_ambiguous_closes(
            tokio::net::UnixListener::bind(&socket).unwrap(),
            Some(("host", "taken")),
        );
        let client = DaemonClient::<ConnectOnlyLifecycle>::new_with_socket(socket);

        let request_id = uuid::Uuid::new_v4().to_string();
        let outcome =
            execute_cleanup_close(&client, "host", Epoch(1), "taken", Epoch(1), request_id).await;

        assert!(matches!(outcome, CleanupOutcome::Unknown { .. }));
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert!(get_pending_cleanups().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p11_reap_keeps_unresolved_cleanup_in_authoritative_and_persisted_state() {
        use ferryx_daemon_client::daemon::client::ConnectOnlyLifecycle;
        let _env_guard = CLEANUPS_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("FERRYX_PAIRED_PENDING_CLEANUPS_DIR", dir.path());
        clear_pending_cleanups_for_test();
        clear_exhausted_cleanups_for_test();

        let record = |request_id: &str, attempts: usize| CleanupRecord {
            host_id: format!("host-{request_id}"),
            generation: Epoch(1),
            session_id: format!("sess-{request_id}"),
            daemon_epoch: Epoch(1),
            cleanup_request_id: request_id.to_string(),
            attempts,
            resolved: false,
        };
        PENDING_CLEANUPS.lock().push(record("cleanup-exhausted", 3));
        PENDING_CLEANUPS
            .lock()
            .push(record("cleanup-unresolved", 0));

        let socket = dir.path().join("never-answers.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let client = DaemonClient::<ConnectOnlyLifecycle>::new_with_socket(socket);

        let reap = reap_cleanup_unknowns(&client);
        let _ = tokio::time::timeout(Duration::from_millis(250), reap).await;

        assert!(get_pending_cleanups()
            .iter()
            .any(|r| r.cleanup_request_id == "cleanup-unresolved"));
        assert!(get_exhausted_cleanups()
            .iter()
            .any(|r| r.cleanup_request_id == "cleanup-exhausted"));

        let data = std::fs::read(dir.path().join("paired_pending_cleanups.json")).unwrap();
        #[derive(serde::Deserialize)]
        struct Saved {
            pending: Vec<serde_json::Value>,
            exhausted: Vec<serde_json::Value>,
        }
        let saved: Saved = serde_json::from_slice(&data).unwrap();
        assert!(saved
            .pending
            .iter()
            .any(|v| v.get("cleanup_request_id").and_then(|s| s.as_str())
                == Some("cleanup-unresolved")));
        assert!(saved
            .exhausted
            .iter()
            .any(|v| v.get("cleanup_request_id").and_then(|s| s.as_str())
                == Some("cleanup-exhausted")));

        std::env::remove_var("FERRYX_PAIRED_PENDING_CLEANUPS_DIR");
        clear_pending_cleanups_for_test();
        clear_exhausted_cleanups_for_test();
        drop(listener);
    }

    #[test]
    fn test_p08_client_error_surfaces_as_typed_ipc_error_code_and_not_internal() {
        // G009-A & P08: Assert that a daemon/paired failure (e.g. SESSION_NOT_FOUND)
        // surfaces as a TYPED IpcErrorCode variant,
        // preserving requestId, ambiguous, machineError, hostId, generation in details,
        // and FAILS if the mapping is reverted to IpcError::internal("...") (assert code != internal).
        let client_err = ClientError {
            code: "SESSION_NOT_FOUND".to_string(),
            machine_error: Some(Box::new(machine_protocol::MachineError {
                code: "SESSION_NOT_FOUND".to_string(),
                message: "Remote session terminated".to_string(),
                retryable: false,
                request_id: "req-test-123".to_string(),
                details: serde_json::Map::new(),
            })),
            request_id: Some("req-test-123".to_string()),
            ambiguous: false,
        };

        let ipc_err = map_client_error(&client_err, Some("paired-host-42"), Some(Epoch(10)));

        // Crucial mutation proof assertions:
        assert_eq!(ipc_err.code, IpcErrorCode::SessionNotFound);
        assert_ne!(ipc_err.code, IpcErrorCode::InternalError);
        assert_eq!(ipc_err.message, "Remote session terminated");

        let details = ipc_err.details.expect("expected structured details");
        assert_eq!(
            details.get("requestId").and_then(|v| v.as_str()),
            Some("req-test-123")
        );
        assert_eq!(
            details.get("ambiguous").and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(
            details.get("hostId").and_then(|v| v.as_str()),
            Some("paired-host-42")
        );
        assert_eq!(
            details.get("generation").and_then(|v| v.as_str()),
            Some("10")
        );
        assert!(details.get("machineError").is_some());
    }

    #[test]
    fn test_p08_client_error_variants_and_passthrough_mapping() {
        // Test various produced codes map to typed variants
        for (code, expected) in [
            ("SESSION_EXPIRED", IpcErrorCode::SessionExpired),
            (
                "PARENT_SESSION_MISMATCH",
                IpcErrorCode::ParentSessionMismatch,
            ),
            ("TIMEOUT", IpcErrorCode::Timeout),
            ("HOST_UNAVAILABLE", IpcErrorCode::HostUnavailable),
            (
                "OPERATION_OUTCOME_UNKNOWN",
                IpcErrorCode::OperationOutcomeUnknown,
            ),
        ] {
            let err = ClientError::local(code);
            let ipc = map_client_error(&err, None, None);
            assert_eq!(ipc.code, expected);
            assert_ne!(ipc.code, IpcErrorCode::InternalError);
            if matches!(
                code,
                "TIMEOUT" | "HOST_UNAVAILABLE" | "OPERATION_OUTCOME_UNKNOWN"
            ) {
                assert_ne!(
                    ipc.message, code,
                    "local transport error {code} must carry a readable message, not duplicate its code"
                );
            }
        }

        // Test unknown code keeps stable passthrough mapping (not INTERNAL_ERROR)
        let custom_err = ClientError::local("UNKNOWN_PAIRED_CODE_XYZ");
        let ipc = map_client_error(&custom_err, None, None);
        assert_ne!(ipc.code, IpcErrorCode::InternalError);
        let serialized_code = serde_json::to_value(&ipc.code).unwrap();
        assert_eq!(serialized_code, "UNKNOWN_PAIRED_CODE_XYZ");
    }

    #[test]
    fn test_encode_terminal_output_frame_v2_gap() {
        let session_id = "test-session-gap";
        let history = b"\x1b[32mhello replay\x1b[0m";
        let sequence = Some(500u64);
        let daemon_epoch = Some(42u64);
        let gap = TerminalReplayGapFields {
            requested_after_sequence: 100,
            available_from_sequence: 200,
            start_sequence: 201,
            end_sequence: 500,
        };

        let frame =
            encode_terminal_output_frame(session_id, history, sequence, daemon_epoch, Some(gap))
                .expect("frame should encode");

        // Version 2
        assert_eq!(frame[0], 2);
        // Flags: HAS_SEQUENCE (1<<0) | HAS_DAEMON_EPOCH (1<<1) | HAS_GAP (1<<2) = 7
        assert_eq!(
            frame[1] & TERMINAL_OUTPUT_FRAME_HAS_GAP,
            TERMINAL_OUTPUT_FRAME_HAS_GAP
        );
        assert_eq!(frame[1], (1 << 0) | (1 << 1) | (1 << 2));

        // Session ID length (u16le) at offset 2..4
        let session_id_len = u16::from_le_bytes(frame[2..4].try_into().unwrap()) as usize;
        assert_eq!(session_id_len, session_id.len());

        // Sequence (u64le) at offset 4..12
        let seq = u64::from_le_bytes(frame[4..12].try_into().unwrap());
        assert_eq!(seq, 500);

        // Daemon epoch (u64le) at offset 12..20
        let epoch = u64::from_le_bytes(frame[12..20].try_into().unwrap());
        assert_eq!(epoch, 42);

        // Session id bytes at 20..20+session_id_len
        assert_eq!(&frame[20..20 + session_id_len], session_id.as_bytes());

        // Gap fields (4x u64le) at offset 20+session_id_len .. 20+session_id_len+32
        let gap_offset = 20 + session_id_len;
        let req_after = u64::from_le_bytes(frame[gap_offset..gap_offset + 8].try_into().unwrap());
        assert_eq!(req_after, 100);
        let avail_from =
            u64::from_le_bytes(frame[gap_offset + 8..gap_offset + 16].try_into().unwrap());
        assert_eq!(avail_from, 200);
        let start_seq =
            u64::from_le_bytes(frame[gap_offset + 16..gap_offset + 24].try_into().unwrap());
        assert_eq!(start_seq, 201);
        let end_seq =
            u64::from_le_bytes(frame[gap_offset + 24..gap_offset + 32].try_into().unwrap());
        assert_eq!(end_seq, 500);

        // Data offset: immediately after the 32-byte gap block
        let data_offset = gap_offset + 32;
        assert_eq!(&frame[data_offset..], history);
        assert_eq!(frame.len(), data_offset + history.len());
    }

    #[test]
    fn test_encode_terminal_output_frame_v1_unchanged() {
        let session_id = "test-session-v1";
        let data = b"regular output";
        let sequence = Some(123u64);
        let daemon_epoch = Some(456u64);

        let frame = encode_terminal_output_frame(session_id, data, sequence, daemon_epoch, None)
            .expect("frame should encode");

        // Version 1
        assert_eq!(frame[0], 1);
        // Flags: HAS_SEQUENCE | HAS_DAEMON_EPOCH, no HAS_GAP
        assert_eq!(frame[1] & TERMINAL_OUTPUT_FRAME_HAS_GAP, 0);
        assert_eq!(frame[1], (1 << 0) | (1 << 1));

        let session_id_len = u16::from_le_bytes(frame[2..4].try_into().unwrap()) as usize;
        let data_offset = 20 + session_id_len;
        assert_eq!(&frame[data_offset..], data);
        assert_eq!(frame.len(), data_offset + data.len());
    }

    #[test]
    fn poisoned_session_cwd_is_never_treated_as_a_path() {
        let poisoned = PathBuf::from("cwd|rtd info error: No such file or directory");
        assert!(!is_plausible_absolute_cwd(&poisoned));
        assert!(!is_usable_terminal_cwd(&poisoned));
        assert!(!is_plausible_session_cwd_text(&poisoned.to_string_lossy()));
        assert_eq!(select_requested_cwd(Some(poisoned)), None);
    }

    #[test]
    fn relative_and_absent_cwds_fall_back_to_the_worktree_root() {
        assert_eq!(
            select_requested_cwd(Some(PathBuf::from("relative/path"))),
            None
        );
        assert_eq!(
            select_requested_cwd(Some(PathBuf::from("/ferryx-absent-cwd-for-test"))),
            None
        );
        let existing = std::env::temp_dir();
        assert_eq!(select_requested_cwd(Some(existing.clone())), Some(existing));
    }

    #[test]
    fn session_cwd_text_accepts_posix_and_windows_absolute_paths() {
        assert!(is_plausible_session_cwd_text("/home/indo/project"));
        assert!(is_plausible_session_cwd_text(
            "C:\\Users\\sook\\work\\steam"
        ));
        assert!(is_plausible_session_cwd_text("C:/Users/sook/work/steam"));
        assert!(is_plausible_session_cwd_text("\\\\host\\share"));
        assert!(!is_plausible_session_cwd_text(""));
        assert!(!is_plausible_session_cwd_text("relative/path"));
        assert!(!is_plausible_session_cwd_text(
            "cwd|rtd info error: No such file or directory"
        ));
        assert!(!is_plausible_session_cwd_text("/tmp/with\nnewline"));
    }

    #[test]
    fn poisoned_requested_cwd_spawns_in_the_worktree_root() {
        let root = PathBuf::from("/repo");
        let mut canonicalized = false;
        let resolved = resolve_spawn_cwd(
            Some(PathBuf::from(
                "cwd|rtd info error: No such file or directory",
            )),
            root.clone(),
            |_| {
                canonicalized = true;
                Ok(root.clone())
            },
        );
        assert_eq!(resolved, Ok(root));
        assert!(
            !canonicalized,
            "a discarded cwd must not reach canonicalization"
        );
    }

    #[test]
    fn usable_requested_cwd_is_canonicalized() {
        let root = tempfile::tempdir().expect("root");
        let inside = root.path().join("sub");
        std::fs::create_dir_all(&inside).expect("create sub dir");
        let canonical = std::fs::canonicalize(&inside).expect("canonicalize");
        let resolved =
            resolve_spawn_cwd(Some(inside), canonical.clone(), |_| Ok(canonical.clone()));
        assert_eq!(resolved, Ok(canonical));
    }

    #[test]
    fn existing_requested_cwd_outside_the_worktree_is_rejected() {
        let root = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        let outside_path = outside.path().to_path_buf();
        let err = resolve_spawn_cwd(
            Some(outside_path.clone()),
            root.path().to_path_buf(),
            |requested| Ok(requested.to_path_buf()),
        )
        .expect_err("an existing cwd outside the worktree must be rejected");
        assert_eq!(err.code, IpcErrorCode::PathOutsideWorkspace);
    }

    #[test]
    fn paired_spawn_common_paths_skip_preflight_projects_and_external_paths_require_it() {
        let repo_root = PathBuf::from("/home/indo/ferryx");
        let subdir = PathBuf::from("/home/indo/ferryx/src-tauri");
        let managed_wt = PathBuf::from("/home/indo/ferryx/.ferryx-worktrees/ws-1/feat-a");
        let relative = PathBuf::from("src-tauri/src");
        let external_unix = PathBuf::from("/home/indo/other-repo");
        let external_win = PathBuf::from(r"D:\work\other-repo");
        let external_unc = PathBuf::from(r"\\server\share\repo");

        // Common paths: no pre-flight Operation::Projects WAN RTT.
        assert!(!paired_spawn_needs_preflight_projects(
            &repo_root, None, None
        ));
        assert!(!paired_spawn_needs_preflight_projects(
            &repo_root,
            Some(&repo_root),
            None
        ));
        assert!(!paired_spawn_needs_preflight_projects(
            &repo_root,
            Some(&subdir),
            None
        ));
        assert!(!paired_spawn_needs_preflight_projects(
            &repo_root,
            Some(&relative),
            None
        ));
        assert!(!paired_spawn_needs_preflight_projects(
            &repo_root,
            None,
            Some("feat-a")
        ));
        assert!(!paired_spawn_needs_preflight_projects(
            &repo_root,
            Some(&managed_wt),
            Some("feat-a"),
        ));

        // External absolute paths outside repo_root still fetch Operation::Projects up front.
        assert!(paired_spawn_needs_preflight_projects(
            &repo_root,
            Some(&external_unix),
            None,
        ));
        assert!(paired_spawn_needs_preflight_projects(
            &repo_root,
            Some(&external_win),
            None,
        ));
        assert!(paired_spawn_needs_preflight_projects(
            &repo_root,
            Some(&external_unc),
            None,
        ));
        assert!(paired_spawn_needs_preflight_projects(
            Path::new(""),
            Some(&external_unix),
            None,
        ));
    }

    #[test]
    fn paired_spawn_lazy_workspace_recovery_triggers_only_on_unfetched_missing_workspace_errors() {
        let repo_root = PathBuf::from("/home/indo/ferryx");
        let empty = PathBuf::new();

        for code in [
            "PROJECT_NOT_FOUND",
            "WORKSPACE_NOT_FOUND",
            "WORKSPACE_ID_MISMATCH",
            "INVALID_WORKSPACE",
            "NOT_FOUND",
        ] {
            assert!(
                should_attempt_paired_workspace_recovery(
                    false, &repo_root, &repo_root, false, code
                ),
                "expected lazy recovery for {code}"
            );
            assert!(
                !should_attempt_paired_workspace_recovery(
                    true, &repo_root, &repo_root, false, code
                ),
                "must not refetch projects when already fetched for {code}"
            );
            assert!(
                !should_attempt_paired_workspace_recovery(
                    false, &repo_root, &repo_root, true, code
                ),
                "must not recover on ambiguous error {code}"
            );
            assert!(
                !should_attempt_paired_workspace_recovery(false, &empty, &empty, false, code),
                "must not recover without any repo_root for {code}"
            );
        }

        // Empty stored repo_root can still recover when effective_repo_root was inferred.
        assert!(should_attempt_paired_workspace_recovery(
            false,
            &empty,
            &repo_root,
            false,
            "PROJECT_NOT_FOUND",
        ));

        // Unrelated errors must not trigger Operation::Projects recovery.
        for code in [
            "SESSION_NOT_FOUND",
            "WORKTREE_NOT_FOUND",
            "TIMEOUT",
            "UNAUTHORIZED",
            "CAPACITY_EXCEEDED",
        ] {
            assert!(
                !should_attempt_paired_workspace_recovery(
                    false, &repo_root, &repo_root, false, code
                ),
                "unexpected lazy recovery for {code}"
            );
        }

        let mut req = machine_protocol::CreateSessionRequest {
            request_id: "old-req-id".into(),
            workspace_id: "stale-ws-id".into(),
            worktree: Some(machine_protocol::WorktreeIdentity {
                ws_id: "stale-ws-id".into(),
                slug: "feat-a".into(),
            }),
            worktree_path: None,
            cols: 120,
            rows: 40,
            inherit_from_session_id: None,
            cwd_relative: Some("sub".into()),
            startup: machine_protocol::Startup::Shell,
            shell: None,
            opener: None,
        };
        apply_recovered_paired_workspace_id(&mut req, "fresh-ws-id", "new-req-id".into());
        assert_eq!(req.request_id, "new-req-id");
        assert_eq!(req.workspace_id, "fresh-ws-id");
        let wt = req.worktree.expect("worktree preserved");
        assert_eq!(wt.ws_id, "fresh-ws-id");
        assert_eq!(wt.slug, "feat-a");
    }

    #[test]
    fn strip_paired_remote_prefix_handles_windows_and_unix_paths_cross_platform() {
        // Windows backslash root, trailing slash, mixed slashes, and drive-letter case.
        assert_eq!(
            strip_paired_remote_prefix(r"C:\Users\sook\ferryx", r"C:\Users\sook\ferryx"),
            Some(None)
        );
        assert_eq!(
            strip_paired_remote_prefix(r"C:\Users\sook\ferryx\", r"C:\Users\sook\ferryx"),
            Some(None)
        );
        assert_eq!(
            strip_paired_remote_prefix(r"c:/Users/sook/ferryx/", r"C:\Users\sook\ferryx\"),
            Some(None)
        );
        assert_eq!(
            strip_paired_remote_prefix(r"C:\Users\sook\ferryx\src-tauri", r"C:\Users\sook\ferryx"),
            Some(Some("src-tauri".to_string()))
        );
        assert_eq!(
            strip_paired_remote_prefix(
                r"c:/Users/sook/ferryx/src-tauri\src/",
                r"C:\Users\sook\ferryx\"
            ),
            Some(Some("src-tauri/src".to_string()))
        );
        // Drive root containment.
        assert_eq!(
            strip_paired_remote_prefix(r"C:\src-tauri", r"C:\"),
            Some(Some("src-tauri".to_string()))
        );
        assert_eq!(strip_paired_remote_prefix(r"c:/", r"C:\"), Some(None));

        // Non-matching sibling and different drive must never match.
        assert_eq!(
            strip_paired_remote_prefix(r"C:\Users\sook\ferryx-other", r"C:\Users\sook\ferryx"),
            None
        );
        assert_eq!(
            strip_paired_remote_prefix(
                r"C:\Users\sook\ferryx-other\src-tauri",
                r"C:\Users\sook\ferryx"
            ),
            None
        );
        assert_eq!(
            strip_paired_remote_prefix(r"D:\Users\sook\ferryx\src-tauri", r"C:\Users\sook\ferryx"),
            None
        );

        // Traversal segments are rejected.
        assert_eq!(
            strip_paired_remote_prefix(
                r"C:\Users\sook\ferryx\..\ferryx-other",
                r"C:\Users\sook\ferryx"
            ),
            None
        );
        assert_eq!(
            strip_paired_remote_prefix("/home/indo/ferryx/../other", "/home/indo/ferryx"),
            None
        );

        // UNC paths.
        assert_eq!(
            strip_paired_remote_prefix(
                r"\\server\share\ferryx\src-tauri",
                r"\\SERVER\Share\ferryx"
            ),
            Some(Some("src-tauri".to_string()))
        );
        assert_eq!(
            strip_paired_remote_prefix(r"\\server\share\ferryx-other", r"\\server\share\ferryx"),
            None
        );

        // Unix paths stay case-sensitive and enforce segment boundaries.
        assert_eq!(
            strip_paired_remote_prefix("/home/indo/ferryx/src-tauri/", "/home/indo/ferryx"),
            Some(Some("src-tauri".to_string()))
        );
        assert_eq!(
            strip_paired_remote_prefix("/home/indo/ferryx-other", "/home/indo/ferryx"),
            None
        );
        assert_eq!(
            strip_paired_remote_prefix("/home/indo/Ferryx/src-tauri", "/home/indo/ferryx"),
            None
        );
        assert_eq!(
            strip_paired_remote_prefix("/src-tauri", "/"),
            Some(Some("src-tauri".to_string()))
        );
        assert_eq!(strip_paired_remote_prefix("/", "/"), Some(None));
        assert_eq!(
            strip_paired_remote_prefix("src-tauri", "/home/indo/ferryx"),
            None
        );
    }

    #[test]
    fn paired_spawn_windows_paths_skip_preflight_inside_repo_and_require_it_for_siblings() {
        let win_repo = PathBuf::from(r"C:\Users\sook\ferryx");
        let win_repo_slash = PathBuf::from(r"C:\Users\sook\ferryx\");
        let win_subdir = PathBuf::from(r"C:\Users\sook\ferryx\src-tauri");
        let win_mixed = PathBuf::from(r"c:/Users/sook/ferryx/src-tauri/src/");
        let win_sibling = PathBuf::from(r"C:\Users\sook\ferryx-other");
        let win_traversal = PathBuf::from(r"C:\Users\sook\ferryx\..\ferryx-other");

        assert!(!paired_spawn_needs_preflight_projects(
            &win_repo,
            Some(&win_repo),
            None
        ));
        assert!(!paired_spawn_needs_preflight_projects(
            &win_repo,
            Some(&win_repo_slash),
            None
        ));
        assert!(!paired_spawn_needs_preflight_projects(
            &win_repo,
            Some(&win_subdir),
            None
        ));
        assert!(!paired_spawn_needs_preflight_projects(
            &win_repo_slash,
            Some(&win_mixed),
            None
        ));
        assert!(paired_spawn_needs_preflight_projects(
            &win_repo,
            Some(&win_sibling),
            None
        ));
        assert!(paired_spawn_needs_preflight_projects(
            &win_repo,
            Some(&win_traversal),
            None
        ));
    }

    #[test]
    fn resolve_paired_spawn_target_rejects_traversal_and_external_worktree_paths() {
        let win_repo = PathBuf::from(r"C:\Users\sook\ferryx");
        let traversal = PathBuf::from(r"C:\Users\sook\ferryx\.ferryx-worktrees\ws\feat-a\..\other");
        let (_, _, sub_rel) =
            resolve_paired_spawn_target("ws", &win_repo, Some(&traversal), Some("feat-a"));
        assert_eq!(sub_rel, None);

        let unix_repo = PathBuf::from("/home/.ferryx-worktrees/ws/feat-a/repo");
        let external = PathBuf::from("/home/.ferryx-worktrees/ws/feat-a/other/sub");
        let (_, _, external_sub) =
            resolve_paired_spawn_target("ws", &unix_repo, Some(&external), Some("feat-a"));
        assert_eq!(external_sub, None);

        let bs_rooted = PathBuf::from(r"\other\.ferryx-worktrees\ws\feat-a\sub");
        let (_, _, bs_sub) =
            resolve_paired_spawn_target("ws", &win_repo, Some(&bs_rooted), Some("feat-a"));
        assert_eq!(bs_sub, None);

        let triple_bs = PathBuf::from(r"\\\other\.ferryx-worktrees\ws\feat-a\sub");
        let (_, _, triple_sub) =
            resolve_paired_spawn_target("ws", &win_repo, Some(&triple_bs), Some("feat-a"));
        assert_eq!(triple_sub, None);

        let valid = PathBuf::from(r"C:\Users\sook\ferryx\.ferryx-worktrees\ws\feat-a\src-tauri");
        let (_, _, valid_sub) =
            resolve_paired_spawn_target("ws", &win_repo, Some(&valid), Some("feat-a"));
        assert_eq!(valid_sub.as_deref(), Some("src-tauri"));
    }
}
