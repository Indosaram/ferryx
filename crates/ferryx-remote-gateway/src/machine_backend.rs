//! Headless daemon session authority seam for the remote gateway.
//!
//! Holds the pure layout/controller DTOs and helpers lifted out of `daemon::session_service`
//! alongside the [`MachineDaemonBackend`] trait and [`MachineServices`] handle that `src-tauri`'s
//! `DaemonSessionService` implements without creating a cycle back into `ferryx_lib`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::WebSocketUpgrade;
use axum::http::StatusCode;
use axum::response::Response;
use ferryx_agent_control::events::RemovalSink;
use ferryx_agent_control::ProviderReport;
use ferryx_agent_control_proto::Lineage;
use ferryx_daemon_client::daemon::agent_state::{AgentStateHub, AgentStateSubscription};
use ferryx_daemon_client::daemon::protocol::{AgentProviderSession, TerminalStartup};
use ferryx_daemon_client::remote::machine_protocol::{
    validate_shared_agent_type, validate_shared_file_rel_path, validate_shared_pane_kind,
    validate_shared_provider_session, validate_shared_tab_content, CreateSessionRequest,
    PaneMarkRead, RemoteTerminalTarget, Session, SessionDetail, Sessions, SharedLayout, SharedPane,
    SharedTab, WorkspaceView,
};
use ferryx_foundation::ipc_error::IpcError;
use ferryx_foundation::scoped_contracts::{Epoch, ScopeErrorCode};
use ferryx_terminal::output_hub::machine_output::{MachineAttachment, MachineOutputError};
use ferryx_terminal::{PtySession, PtySessionState};
use ferryx_terminal_runtime::paired_runtime::PairedRecoveryOutcome;
use ferryx_terminal_runtime::remote_backend::RemoteSessionBackend;
use ferryx_worktree::WorktreeIdentity;
use futures_util::future::BoxFuture;
use parking_lot::Mutex;

use crate::daemon::workspace_service::DaemonWorkspaceService;
use crate::remote::server::AuthQuery;

/// What a Reset Agent State did to one terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStateReset {
    /// This daemon's own terminal: its observed state is released and the caller clears its
    /// provider session id and outcome.
    Local,
    /// A terminal a legacy peer owns: released there; the caller acknowledges its outcome.
    Peer,
    /// A pane the supervisor's hub launched. Nothing is released or cleared: the hub reads that
    /// state to know whether a turn still runs, and its guarded writes need the provider session
    /// id, so a reset would end a turn early or make the hub restart the pane.
    RolePane,
}

/// One layout long-poll parks at most this long before it answers with the stored document.
pub const LAYOUT_LONG_POLL_TIMEOUT: Duration = Duration::from_secs(25);
pub const MAX_SHARED_LAYOUT_TABS: usize = 128;
pub const MAX_SHARED_PANE_DEPTH: usize = 16;
pub const MAX_SHARED_PANE_LEAVES: usize = 32;
pub const MAX_LAYOUT_BUCKETS: usize = 256;

/// Why a layout write was not accepted.
#[derive(Debug, Clone, PartialEq)]
pub enum LayoutPutError {
    /// The base revision is stale; carries the stored document.
    Conflict(SharedLayout),
    /// The write could not be saved, so the stored document is unchanged. Retryable.
    Unavailable,
}

/// Why a workspace view write was not accepted.
#[derive(Debug, Clone, PartialEq)]
pub enum ViewPutError {
    /// A worktree key, mark id or workspace id is not usable.
    Invalid,
    /// The base revision is stale; carries the stored document.
    Conflict(WorkspaceView),
    /// The write could not be saved, so the stored document is unchanged. Retryable.
    Unavailable,
}

pub fn validate_layout_workspace_id(id: &str) -> bool {
    !id.is_empty()
        && id == id.trim()
        && id.len() <= 128
        && !id.contains("..")
        && !id
            .chars()
            .any(|ch| ch.is_control() || ch == '/' || ch == '\\')
}

pub fn validate_layout_tabs(tabs: &[SharedTab]) -> bool {
    if tabs.len() > MAX_SHARED_LAYOUT_TABS {
        return false;
    }
    let mut tab_ids = HashSet::new();
    for tab in tabs {
        if tab.id.trim().is_empty() || !tab_ids.insert(tab.id.as_str()) {
            return false;
        }
        if tab
            .content
            .as_ref()
            .is_some_and(|content| !validate_shared_tab_content(content))
        {
            return false;
        }
        let mut leaf_ids = HashSet::new();
        let mut pending = Vec::new();
        if let Some(tree) = &tab.pane_tree {
            pending.push((tree, 1));
        }
        while let Some((pane, depth)) = pending.pop() {
            if depth > MAX_SHARED_PANE_DEPTH {
                return false;
            }
            match pane {
                SharedPane::Leaf {
                    leaf_id,
                    pane_kind,
                    file_rel_path,
                    agent_type,
                    provider_session,
                    ..
                } => {
                    if leaf_id.trim().is_empty()
                        || !leaf_ids.insert(leaf_id.as_str())
                        || leaf_ids.len() > MAX_SHARED_PANE_LEAVES
                    {
                        return false;
                    }
                    // Additive leaf metadata is optional, but a value that is present must be
                    // one the contract can carry, or a paired reader would reject the document.
                    if pane_kind
                        .as_deref()
                        .is_some_and(|kind| !validate_shared_pane_kind(kind))
                    {
                        return false;
                    }
                    if file_rel_path
                        .as_deref()
                        .is_some_and(|path| !validate_shared_file_rel_path(path))
                    {
                        return false;
                    }
                    if agent_type
                        .as_deref()
                        .is_some_and(|agent| !validate_shared_agent_type(agent))
                    {
                        return false;
                    }
                    if provider_session
                        .as_ref()
                        .is_some_and(|session| !validate_shared_provider_session(session))
                    {
                        return false;
                    }
                }
                SharedPane::Split { first, second, .. } => {
                    pending.push((first.as_ref(), depth + 1));
                    pending.push((second.as_ref(), depth + 1));
                }
            }
        }
    }
    true
}

/// Replies a terminal emulator writes on its own (cursor position, device attributes, colour and
/// mode reports). They are not typing, so they never move the size driver.
pub fn is_terminal_report(data: &[u8]) -> bool {
    match data {
        [0x1b, b']' | b'P' | b'_', ..] => true,
        [0x1b, b'[', body @ .., last] => {
            matches!(last, b'R' | b'c' | b'n' | b't' | b'y' | b'I' | b'O')
                && body
                    .iter()
                    .all(|b| b.is_ascii_digit() || matches!(b, b';' | b'?' | b'>' | b'$' | b'='))
        }
        _ => false,
    }
}

/// Typed failure returned by [`MachineDaemonBackend::spawn_agent_pane`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnPaneFailure {
    pub code: ScopeErrorCode,
    pub wire: &'static str,
    pub message: String,
}

/// A refused spawn or pane retry: the wire code, and for an `AGENT_SESSION_CONFLICT` the live
/// session that already runs the conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineSpawnFailure {
    pub code: String,
    pub existing_session_id: Option<String>,
    /// The pid and command of an agent that runs without a session, for the user to end.
    pub survivor: Option<(u32, String)>,
}

impl From<String> for MachineSpawnFailure {
    fn from(code: String) -> Self {
        Self {
            code,
            existing_session_id: None,
            survivor: None,
        }
    }
}

impl From<&str> for MachineSpawnFailure {
    fn from(code: &str) -> Self {
        code.to_string().into()
    }
}

/// One agent-control pane spawn: the request that makes a retry idempotent, the agent and the
/// workspace it belongs to, the pane's cwd/startup, and the lineage it inherits.
pub struct AgentPaneRequest<'a> {
    pub client_request_id: &'a str,
    pub agent: &'a str,
    pub workspace_id: &'a str,
    pub worktree: Option<WorktreeIdentity>,
    pub cwd: String,
    pub command: String,
    pub args: Vec<String>,
    pub profile: Option<ferryx_agent_control_proto::LaunchProfile>,
    pub lineage: Option<Lineage>,
    /// The name a pane without a parent was launched with; a child's is in its lineage.
    pub name: Option<String>,
}

/// What an earlier agent-control spawn with one request id asked for, read back for a retry.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentSpawnRecord {
    pub session_id: String,
    pub agent: Option<String>,
    pub parent: Option<String>,
    pub workspace_id: String,
    pub cwd: Option<String>,
    pub startup: Option<TerminalStartup>,
}

/// Parameters for a machine-scoped session close.
pub struct MachineClose<'a> {
    pub device: &'a str,
    pub request: &'a str,
    pub digest: &'a str,
    pub id: &'a str,
    pub expected_epoch: Epoch,
    /// A user close: any machine device may end the session, and its layout leaves go with it.
    pub remove_panes: bool,
    pub check: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
}

/// `end_pane`: the close is saved and will be sent again, but the pane's owner has not answered it.
pub const CLOSE_UNCONFIRMED: &str = "PANE_CLOSE_UNCONFIRMED";

/// A pane of one project, with or without a process.
pub struct WorkspacePane {
    pub id: String,
    /// Where the pane was opened. Unknown for an SSH pane whose target did not answer.
    pub cwd: Option<PathBuf>,
    /// The managed worktree its SSH target opened it in. The target tells the folder of such a pane
    /// relative to that worktree, so `cwd` is then set only when it was reported absolute.
    pub worktree: Option<crate::remote::machine_protocol::WorktreeIdentity>,
    /// The worktree key (`wt:` or `ext:`) of the saved layout it is in, when nothing else places it.
    pub layout_key: Option<String>,
    /// The session of an SSH target's own daemon behind the pane, when it is known.
    pub owner_session_id: Option<String>,
    /// Whether that daemon refused the pane here because another device controls it.
    pub held_elsewhere: bool,
}

/// Entries share disconnect state only with their own socket generation.
pub struct MachineController {
    pub device: String,
    pub generation: u64,
    pub geometry_fence: Arc<tokio::sync::Mutex<()>>,
    /// Set when this session's PTY has been moved off the desktop baseline and
    /// therefore owes a restore at teardown. It is carried across a takeover
    /// because the debt belongs to the session's geometry, not to the socket
    /// that created it: a holder that resizes and is then displaced never
    /// restores (it is no longer current), so a successor that never resizes
    /// would otherwise inherit an unrestored PTY and no record of it.
    pub resized: Arc<std::sync::atomic::AtomicBool>,
    pub cancelled: tokio::sync::watch::Sender<bool>,
    pub disconnected: Arc<Mutex<Option<tokio::time::Instant>>>,
    /// The generation at which this device's user took the session, kept over its reconnects;
    /// `None` for a device that attached by itself. A refusal passes it on (as 0 for `None`, so
    /// that only an owner too old to know leaves it out), so a client whose
    /// own "Use here" was not answered does not displace someone who took the session since.
    pub taken_generation: Option<u64>,
}

impl From<&str> for MachineController {
    fn from(device: &str) -> Self {
        Self {
            device: device.into(),
            generation: 0,
            geometry_fence: Arc::new(tokio::sync::Mutex::new(())),
            resized: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cancelled: tokio::sync::watch::channel(false).0,
            disconnected: Arc::new(Mutex::new(None)),
            taken_generation: None,
        }
    }
}

impl MachineController {
    pub fn reserved(&self) -> bool {
        self.reserved_at(tokio::time::Instant::now())
    }

    pub fn reserved_at(&self, now: tokio::time::Instant) -> bool {
        self.disconnected
            .lock()
            .is_none_or(|at| now.duration_since(at) < Duration::from_secs(15))
    }
}

pub struct MachineSocketLease {
    pub generation: u64,
    pub cancelled: tokio::sync::watch::Receiver<bool>,
    pub resized: Arc<std::sync::atomic::AtomicBool>,
    disconnected: Arc<Mutex<Option<tokio::time::Instant>>>,
}

impl Drop for MachineSocketLease {
    fn drop(&mut self) {
        *self.disconnected.lock() = Some(tokio::time::Instant::now());
    }
}

/// True when `device` would be refused because a *different* device is holding `id`.
/// One predicate for both the refusal and the holder lookup, so the name reported to the
/// user can never disagree with the decision that refused them.
fn controller_conflict(
    controllers: &HashMap<String, MachineController>,
    id: &str,
    device: &str,
    takeover: bool,
) -> bool {
    controllers
        .get(id)
        .is_some_and(|previous| previous.device != device && previous.reserved() && !takeover)
}

/// The device id currently holding `id`, when `device` would be refused. Display only:
/// it is resolved to a name for the refusal message, never used as an authorization proof.
pub fn machine_controller_holder(
    controllers: &HashMap<String, MachineController>,
    id: &str,
    device: &str,
    takeover: bool,
) -> Option<String> {
    if !controller_conflict(controllers, id, device, takeover) {
        return None;
    }
    controllers.get(id).map(|holder| holder.device.clone())
}

/// Test-only convenience for the non-takeover admission path; production admission always
/// states its `takeover` intent through [`acquire_machine_controller_with`].
#[cfg(any(test, feature = "test-support"))]
pub fn acquire_machine_controller(
    controllers: &mut HashMap<String, MachineController>,
    id: &str,
    device: &str,
) -> Result<MachineSocketLease, String> {
    acquire_machine_controller_with(controllers, id, device, false)
}

/// `takeover` displaces a *reserved* foreign holder instead of refusing. It is a
/// single-attempt authorization from the caller, never a stored preference: a
/// reconnect that does not repeat the flag goes through ordinary admission and
/// gets `CONTROL_CONFLICT` again while the new holder is still connected.
pub fn acquire_machine_controller_with(
    controllers: &mut HashMap<String, MachineController>,
    id: &str,
    device: &str,
    takeover: bool,
) -> Result<MachineSocketLease, String> {
    let generation = if let Some(previous) = controllers.get(id) {
        if controller_conflict(controllers, id, device, takeover) {
            return Err("CONTROL_CONFLICT".into());
        }
        previous
            .generation
            .checked_add(1)
            .ok_or("CAPACITY_EXCEEDED")?
    } else {
        1
    };
    let (cancelled, receiver) = tokio::sync::watch::channel(false);
    let disconnected = Arc::new(Mutex::new(None));
    let resized = controllers
        .get(id)
        .map(|previous| previous.resized.clone())
        .unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let entry = MachineController {
        device: device.into(),
        generation,
        geometry_fence: controllers
            .get(id)
            .map(|previous| previous.geometry_fence.clone())
            .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(()))),
        resized: resized.clone(),
        cancelled,
        disconnected: disconnected.clone(),
        taken_generation: if takeover {
            Some(generation)
        } else {
            controllers
                .get(id)
                .filter(|previous| previous.device == device)
                .and_then(|previous| previous.taken_generation)
        },
    };
    if let Some(previous) = controllers.insert(id.into(), entry) {
        previous.cancelled.send_replace(true);
    }
    Ok(MachineSocketLease {
        generation,
        cancelled: receiver,
        resized,
        disconnected,
    })
}

/// The end the pane records hold for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndedPane {
    /// `closed` or `exited`.
    pub end: &'static str,
    /// A later start of the daemon can offer the pane again.
    pub may_return: bool,
}

impl EndedPane {
    /// Adds the end to the details of a not-found answer.
    pub fn describe(self, details: &mut serde_json::Map<String, serde_json::Value>) {
        details.insert("paneEnded".into(), self.end.into());
        details.insert("paneMayReturn".into(), self.may_return.into());
    }
}

/// Headless daemon session authority trait implemented by `src-tauri`'s `DaemonSessionService`.
pub trait MachineDaemonBackend: RemoteSessionBackend + Send + Sync + 'static {
    /// Downcast escape hatch for `src-tauri`-only callers and integration tests.
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync);

    /// Returns this backend as an `Arc<dyn RemoteSessionBackend>` without extra indirection.
    fn as_session_backend(&self) -> Arc<dyn RemoteSessionBackend>;

    fn workspaces(&self) -> Arc<DaemonWorkspaceService>;

    fn set_session_removed_sink(&self, sink: RemovalSink);

    fn remote_sessions_store_path(&self) -> &Path;

    fn machine_only(&self, id: &str) -> bool;

    fn machine_only_async<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>>;

    fn owns_machine_session(&self, id: &str) -> bool;

    fn machine_pty(&self, id: &str) -> Option<Arc<PtySession>>;

    fn machine_exit_status(&self, id: &str) -> Option<PtySessionState>;

    fn agent_state_hub(&self) -> Arc<AgentStateHub>;

    /// Releases the daemon's observed agent state for a terminal, as the desktop's reset does.
    fn reset_agent_state<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<AgentStateReset, String>>;

    fn subscribe_agent_states(&self, session_id: &str) -> AgentStateSubscription;

    fn agent_control_report(&self, session_id: &str) -> Option<ProviderReport>;

    fn agent_control_failed(&self, session_id: &str) -> bool;

    fn lineage_for(&self, session_id: &str) -> Option<Lineage>;

    fn session_is_live(&self, session_id: &str) -> bool;

    /// Whether this daemon holds the pane at all (live or not): a PTY, a keeper session or a
    /// remote connection of its own. A pane it does not hold is one it cannot judge.
    fn session_is_held(&self, session_id: &str) -> bool;

    /// Whether a person may see the pane in a listing; false for every pane the supervisor's hub
    /// launched and the panes they started (the daemon's `shown_to_people`).
    fn shown_to_people(&self, session_id: &str) -> bool;

    /// Open hidden (supervisor/worker/job) panes held for restore with their recorded working
    /// directory, even while no process is running yet.
    fn hidden_open_panes(&self) -> Vec<(String, std::path::PathBuf)> {
        Vec::new()
    }

    /// The hub hands the supervisor on: no role pane (supervisor, channel or job) starts until
    /// [`Self::resume_role_spawns`], and every running one is closed. Returns the panes that
    /// could not be closed, with why. Ordinary panes and workers keep running.
    fn stop_role_panes<'a>(&'a self) -> BoxFuture<'a, Vec<(String, String)>>;

    /// Role panes may start again: this computer runs the supervisor (again).
    fn resume_role_spawns(&self);

    fn subscribe_lineage(&self) -> tokio::sync::watch::Receiver<u64>;

    fn has_lineage_children(&self) -> bool;

    fn session_activity_state(&self, session_id: &str) -> Option<String>;

    fn session_agent_type(&self, session_id: &str) -> Option<String>;

    fn session_agent_released(&self, session_id: &str) -> bool;

    fn session_provider_session(&self, session_id: &str) -> Option<AgentProviderSession>;

    fn session_launch_provider_session(&self, session_id: &str) -> Option<AgentProviderSession>;

    fn session_shown_provider_session(&self, session_id: &str) -> Option<AgentProviderSession>;

    /// When this daemon or its predecessor spawned the pane (epoch ms); `None` for adopted panes.
    fn session_created_at_unix_ms(&self, _session_id: &str) -> Option<u64> {
        None
    }

    /// Oldest write time a guessed (newest-in-folder) transcript of this session may have, or
    /// `None` when it must never be guessed.
    fn newest_transcript_floor(&self, session_id: &str) -> Option<std::time::SystemTime>;

    fn live_spawn_for_request(&self, client_request_id: &str) -> Option<AgentSpawnRecord>;

    fn live_spawned_children(&self, parent: &str) -> usize;

    fn spawn_parent_scope(&self, parent: &str) -> Option<(String, Option<WorktreeIdentity>)>;

    /// Opens a plain shell pane a remote device asked for: daemon-owned and shown to people,
    /// so the desktop adopts it. Returns the session id.
    fn spawn_shell_pane<'a>(
        &'a self,
        client_request_id: &'a str,
        workspace_id: &'a str,
        worktree: Option<WorktreeIdentity>,
        cwd: Option<String>,
    ) -> BoxFuture<'a, Result<String, String>>;

    fn spawn_agent_pane<'a>(
        &'a self,
        request: AgentPaneRequest<'a>,
    ) -> BoxFuture<'a, Result<String, SpawnPaneFailure>>;

    fn spawn_machine<'a>(
        &'a self,
        request: CreateSessionRequest,
        device: String,
        digest: String,
        target: RemoteTerminalTarget,
        deadline: Instant,
        check: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> BoxFuture<'a, Result<String, MachineSpawnFailure>>;

    /// Spawns a machine session and returns the committed `Session` directly from memory when
    /// available so HTTP `createSession` avoids a post-spawn `reconcile` blocking round trip.
    fn spawn_machine_committed<'a>(
        &'a self,
        request: CreateSessionRequest,
        device: String,
        digest: String,
        target: RemoteTerminalTarget,
        deadline: Instant,
        check: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> BoxFuture<'a, Result<Option<Session>, MachineSpawnFailure>> {
        Box::pin(async move {
            self.spawn_machine(request, device, digest, target, deadline, check)
                .await?;
            Ok(None)
        })
    }

    fn close_machine<'a>(&'a self, close: MachineClose<'a>) -> BoxFuture<'a, Result<(), String>>;

    fn retry_pane_restore<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), MachineSpawnFailure>>;

    /// The workspace of a pane held for restore without a process: restoring, interrupted or
    /// failed. `None` for closed, exited and unknown panes.
    fn held_pane_workspace(&self, _session_id: &str) -> Option<String> {
        None
    }

    /// Every pane this daemon holds for a project, those waiting for a restore included.
    fn workspace_panes<'a>(
        &'a self,
        workspace_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<WorkspacePane>, String>>;

    /// A user close: ends the pane and removes it from every layout.
    fn end_pane<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Result<(), String>>;

    /// The id that replaced a lost session.
    fn replaced_session(&self, session_id: &str) -> Option<String>;

    /// The end the pane records hold for `session_id`.
    fn ended_pane(&self, session_id: &str) -> Option<EndedPane>;

    fn machine_detail_routed<'a>(
        &'a self,
        id: &'a str,
        epoch: Epoch,
    ) -> BoxFuture<'a, Result<SessionDetail, String>>;

    fn machine_sessions_routed<'a>(
        &'a self,
        epoch: Epoch,
    ) -> BoxFuture<'a, Result<Sessions, String>>;

    fn merge_legacy_peer_sessions<'a>(
        &'a self,
        inventory: &'a mut Sessions,
        token: &'a str,
    ) -> BoxFuture<'a, ()>;

    fn machine_controllers(&self) -> &tokio::sync::Mutex<HashMap<String, MachineController>>;

    fn machine_input_generation(&self, id: &str) -> u64;

    fn validate_machine_input_generation(&self, id: &str, generation: u64) -> Result<(), String>;

    fn validate_machine_target<'a>(
        &'a self,
        target: &'a RemoteTerminalTarget,
    ) -> BoxFuture<'a, Result<Session, String>>;

    /// Combines target validation, output-hub attachment, and post-subscribe re-validation into
    /// one blocking admission step to avoid two `spawn_blocking` hops on every WS upgrade.
    fn admit_machine_terminal<'a>(
        &'a self,
        target: &'a RemoteTerminalTarget,
        after_sequence: Option<u64>,
        render_grid: bool,
    ) -> BoxFuture<'a, Result<(Session, MachineAttachment), String>> {
        Box::pin(async move {
            let session = self.validate_machine_target(target).await?;
            self.validate_session_ssh_target(&target.session_id)
                .await
                .map_err(|error| error.to_string())?;
            let attachment = self
                .attach_machine_output(&target.session_id, after_sequence)
                .ok_or_else(|| "SESSION_NOT_FOUND".to_string())?
                .map_err(|_| "CAPACITY_EXCEEDED".to_string())?;
            let attachment = if render_grid {
                attachment.without_history()
            } else {
                attachment
            };
            self.validate_machine_target(target).await?;
            Ok((session, attachment))
        })
    }

    fn validate_session_ssh_target<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), IpcError>>;

    fn attach_machine_output(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Option<Result<MachineAttachment, MachineOutputError>>;

    fn subscribe_machine_input_recovery(
        &self,
        id: &str,
    ) -> Option<tokio::sync::watch::Receiver<PairedRecoveryOutcome>>;

    fn write_machine_input<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>>;

    fn resize_machine_input<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<(), String>>;

    fn interrupt_machine_input<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
    ) -> BoxFuture<'a, Result<(), String>>;

    fn desktop_geometry(&self, session_id: &str) -> Option<(u16, u16)>;

    fn claim_remote_size(&self, session_id: &str, device: &str, generation: u64) -> bool;

    fn release_remote_size(&self, session_id: &str, device: &str, generation: u64) -> bool;

    fn remote_may_resume_size(&self, session_id: &str, device: &str) -> bool;

    /// `None`, here and for the other document reads: what the owner holds is unknown for now, as
    /// for an SSH machine without a link. Retryable.
    fn layout_for<'a>(
        &'a self,
        workspace_id: &'a str,
        worktree_key: Option<&'a str>,
    ) -> BoxFuture<'a, Option<SharedLayout>>;

    fn put_layout_for<'a>(
        &'a self,
        workspace_id: &'a str,
        worktree_key: Option<&'a str>,
        base_revision: u64,
        tabs: Vec<SharedTab>,
    ) -> BoxFuture<'a, Result<SharedLayout, LayoutPutError>>;

    fn wait_layout_for<'a>(
        &'a self,
        workspace_id: &'a str,
        worktree_key: Option<&'a str>,
        after_revision: u64,
        timeout: Duration,
    ) -> BoxFuture<'a, Option<SharedLayout>>;

    fn view_for<'a>(&'a self, workspace_id: &'a str) -> BoxFuture<'a, Option<WorkspaceView>>;

    fn put_view<'a>(
        &'a self,
        workspace_id: &'a str,
        base_revision: u64,
        worktree_order: Option<Vec<String>>,
        read: Vec<PaneMarkRead>,
    ) -> BoxFuture<'a, Result<WorkspaceView, ViewPutError>>;

    fn wait_view_for<'a>(
        &'a self,
        workspace_id: &'a str,
        after_revision: u64,
        timeout: Duration,
    ) -> BoxFuture<'a, Option<WorkspaceView>>;

    fn has_legacy_peer_for_session(&self, session_id: &str) -> bool;

    fn forward_metadata<'a>(
        &'a self,
        target: RemoteTerminalTarget,
        status: tokio::sync::watch::Sender<bool>,
    ) -> BoxFuture<'a, Result<(), String>>;

    fn try_close_legacy_peer_http<'a>(
        &'a self,
        session_id: &'a str,
        token: &'a str,
        body: &'a [u8],
    ) -> BoxFuture<'a, Option<Result<(u16, Vec<u8>), String>>>;

    fn upgrade_legacy_owner_socket<'a>(
        &'a self,
        ws: WebSocketUpgrade,
        session_id: String,
        query: AuthQuery,
        token: String,
        revoked: tokio::sync::watch::Receiver<bool>,
        json_refusal: bool,
    ) -> BoxFuture<'a, Result<Response, (StatusCode, String)>>;
}

/// Implemented directly on concrete local session-service structs so `Arc<T>` satisfies
/// [`IntoMachineDaemonBackend`] without violating Rust orphan rules.
pub trait AsMachineDaemonBackend {
    fn as_machine_daemon_backend(self: Arc<Self>) -> Arc<dyn MachineDaemonBackend>;
}

/// Conversion into `Arc<dyn MachineDaemonBackend>` so `src-tauri` can pass
/// `Arc<DaemonSessionService>` directly to `RemoteGatewayState::with_machine_services`.
pub trait IntoMachineDaemonBackend {
    fn into_machine_daemon_backend(self) -> Arc<dyn MachineDaemonBackend>;
}

impl IntoMachineDaemonBackend for Arc<dyn MachineDaemonBackend> {
    fn into_machine_daemon_backend(self) -> Arc<dyn MachineDaemonBackend> {
        self
    }
}

impl<T: AsMachineDaemonBackend> IntoMachineDaemonBackend for Arc<T> {
    fn into_machine_daemon_backend(self) -> Arc<dyn MachineDaemonBackend> {
        self.as_machine_daemon_backend()
    }
}

/// Shared headless authority supplied only by the session-owning daemon.
pub struct MachineServices {
    pub sessions: Arc<dyn MachineDaemonBackend>,
    pub workspaces: Arc<DaemonWorkspaceService>,
}
