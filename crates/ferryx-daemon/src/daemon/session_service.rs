use super::workspace_service::DaemonWorkspaceService;
use crate::remote::machine_protocol::{
    drop_retired_shared_panes, LayoutBase, SharedLayout, SharedPane, SharedTab,
};
#[path = "predecessor_retire.rs"]
pub mod predecessor_retire;
#[path = "retained_recovery.rs"]
mod retained_recovery;
use crate::daemon::agent_state::AgentStateHub;
use crate::daemon::pane_continuity::placement;
use crate::daemon::pane_continuity::records::{
    PaneRecorder, RestoreSpawn, SpawnedPane, MAX_ENDED_RECORDS,
};
use crate::daemon::pane_continuity::recovery::{self, RecoveryPlan};
use crate::daemon::pane_continuity::store::{
    pane_sessions, PaneContinuityStore, PaneLayouts, PaneProcess, PaneState, PaneStoreError,
};
use crate::daemon::protocol::{
    AgentProviderSessionKey, DaemonRemoteEvent, DaemonResponse, DaemonSessionDetails,
    TerminalStartup,
};
use crate::session::{load_session_from_path, save_session_to_path};
use crate::terminal::{PtySessionState, TerminalService};
use crate::worktree::WorktreeIdentity;
use parking_lot::{Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Weak,
    },
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

pub use ferryx_foundation::util::normalize_process_cwd;

#[path = "machine_owner.rs"]
mod machine_owner;
#[path = "session_metadata_events.rs"]
pub mod session_metadata_events;
#[path = "session_metadata_forward.rs"]
mod session_metadata_forward;
#[path = "session_metadata_provider.rs"]
pub mod session_metadata_provider;
pub use ferryx_daemon_client::daemon::session_service::{
    PaneSpawnOptions, SpawnOptions, WithPaneEnv, WorktreeCustodyCallback,
};
pub(crate) use session_metadata_provider::AgentReportObservation;

const SPAWN_REQUEST_TTL: Duration = Duration::from_secs(30);

/// Upper bound on how long a local spawn may wait for the per-workspace worktree gate before it
/// reports TIMEOUT instead of blocking indefinitely.
const LOCAL_SPAWN_GATE_BUDGET: Duration = Duration::from_secs(10);

/// The request id of a held close, and the answer that lets it go on or refuses it.
#[cfg(any(test, feature = "test-support"))]
pub type HeldClose = (String, tokio::sync::oneshot::Sender<Result<(), String>>);

pub use ferryx_remote_gateway::machine_backend::{
    acquire_machine_controller_with, is_terminal_report, machine_controller_holder,
    validate_layout_tabs, validate_layout_workspace_id, AgentPaneRequest, AgentSpawnRecord,
    LayoutPutError, MachineClose, MachineController, MachineSocketLease, MachineSpawnFailure,
    SpawnPaneFailure, ViewPutError, LAYOUT_LONG_POLL_TIMEOUT, MAX_LAYOUT_BUCKETS,
    MAX_SHARED_LAYOUT_TABS, MAX_SHARED_PANE_DEPTH, MAX_SHARED_PANE_LEAVES,
};

/// One document's identity: the workspace, scoped to a worktree when the publisher named one.
/// `None` is the workspace-level document legacy `layoutSyncV1` clients publish and read.
pub(super) type LayoutKey = (String, Option<String>);

// The counter lives outside the map so forgetting/evicting buckets cannot rewind recency.
static LAYOUT_ACCESS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Keeps the names people gave the tabs of `stored` where `tabs`, from a client that does not know
/// them, says nothing about them.
fn keep_names(tabs: &mut [SharedTab], stored: &[SharedTab]) {
    for tab in tabs.iter_mut().filter(|tab| tab.custom_label.is_none()) {
        tab.custom_label = stored
            .iter()
            .find(|other| other.id == tab.id)
            .and_then(|other| other.custom_label.clone());
    }
}

/// The name a person gave the tab that shows each session.
fn tab_names(layouts: &[SharedLayout]) -> HashMap<&str, &str> {
    let mut names = HashMap::new();
    for tab in layouts.iter().flat_map(|layout| &layout.tabs) {
        let Some(name) = tab.custom_label.as_deref().filter(|name| !name.is_empty()) else {
            continue;
        };
        let mut pending: Vec<_> = tab.pane_tree.iter().collect();
        while let Some(pane) = pending.pop() {
            match pane {
                SharedPane::Leaf {
                    backend_session_id, ..
                } => {
                    names.insert(backend_session_id.as_str(), name);
                }
                SharedPane::Split { first, second, .. } => pending.extend([&**first, &**second]),
            }
        }
    }
    names
}

pub(super) fn layout_key(workspace_id: &str, worktree_key: Option<&str>) -> LayoutKey {
    (workspace_id.to_owned(), worktree_key.map(str::to_owned))
}

/// When each stored document was last read or written. A document not used since this daemon
/// started has no entry and counts as older than any that does.
pub(super) type LayoutRecency = Arc<Mutex<HashMap<LayoutKey, u64>>>;

pub(super) fn touch_layout(recency: &LayoutRecency, key: LayoutKey) {
    let access = LAYOUT_ACCESS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    recency.lock().insert(key, access);
}

/// Whether a write that is under way lost its project. The list of SSH projects is asked before it.
fn is_refused(file: &super::pane_continuity::store::PaneLayouts, workspace_id: &str) -> bool {
    file.removed.contains(workspace_id) && !crate::ssh::projects::is_remote(workspace_id)
}

pub(super) fn bump_layout_generation(sender: &tokio::sync::watch::Sender<u64>) {
    sender.send_modify(|generation| {
        *generation = generation.wrapping_add(1);
    });
}

pub(super) fn is_layout_of(layout: &SharedLayout, key: &LayoutKey) -> bool {
    layout.workspace_id == key.0 && layout.worktree_key == key.1
}

/// Blocking work off the runtime; false when the layouts could not be written.
async fn write_pane_removal(
    store: &Arc<PaneContinuityStore>,
    generation: &tokio::sync::watch::Sender<u64>,
    session_ids: &[String],
) -> bool {
    let (store, generation) = (Arc::clone(store), generation.clone());
    let session_ids = session_ids.to_vec();
    let written = ferryx_foundation::task::spawn_blocking(move || {
        let records = store.records();
        let written = store.update_layouts_blocking(|file| {
            let mut changed = false;
            for layout in &mut file.layouts {
                let mut tabs = layout.tabs.clone();
                recovery::name_current_ids(&mut tabs, &records.records);
                recovery::remove_leaves(&mut tabs, &|id| {
                    session_ids.iter().any(|closed| closed == id)
                });
                if tabs != layout.tabs {
                    layout.tabs = tabs;
                    layout.revision = layout.revision.saturating_add(1);
                    changed = true;
                }
            }
            Ok::<_, std::convert::Infallible>(changed)
        });
        if matches!(written, Ok(Ok(true))) {
            bump_layout_generation(&generation);
        }
        written.map(drop)
    })
    .await;
    match written {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            tracing::warn!(%error, "Could not remove a closed pane from the shared layouts");
            false
        }
        Err(error) => {
            tracing::error!(%error, "The pane removal task failed");
            false
        }
    }
}

fn layout_shows(layout: &SharedLayout, sessions: &HashSet<String>) -> bool {
    layout.tabs.iter().any(|tab| {
        tab.pane_tree
            .as_ref()
            .is_some_and(|pane| layout_holds_session(pane, sessions))
    })
}

fn layout_holds_session(pane: &SharedPane, sessions: &HashSet<String>) -> bool {
    match pane {
        SharedPane::Leaf {
            backend_session_id, ..
        } => sessions.contains(backend_session_id),
        SharedPane::Split { first, second, .. } => {
            layout_holds_session(first, sessions) || layout_holds_session(second, sessions)
        }
    }
}

/// The document to drop from a full store: the least recently used one that shows no session in
/// `kept`, or the least recently used one when all do. Ties go to the one written longest ago.
fn eviction_victim(
    layouts: &[SharedLayout],
    recency: &HashMap<LayoutKey, u64>,
    kept: &HashSet<String>,
) -> Option<usize> {
    layouts
        .iter()
        .enumerate()
        .min_by_key(|(_, layout)| {
            let key = (layout.workspace_id.clone(), layout.worktree_key.clone());
            (layout_shows(layout, kept), recency.get(&key).copied())
        })
        .map(|(index, _)| index)
}

/// The document a full store drops for a new one, for a write that replaces none (`position`).
pub(super) struct Eviction {
    index: usize,
    /// It shows a session that is live, or that a record can still bring back; so does every other.
    pub(super) shows_open: bool,
}

/// `None` when nothing has to go.
pub(super) fn eviction_for(
    file: &PaneLayouts,
    position: Option<usize>,
    store: &PaneContinuityStore,
    recency: &LayoutRecency,
    metadata: &RwLock<SessionMetaTable>,
    terminals: &TerminalService,
) -> Option<Eviction> {
    if position.is_some() || file.layouts.len() < MAX_LAYOUT_BUCKETS {
        return None;
    }
    let mut kept: HashSet<String> = metadata.read().keys().cloned().collect();
    kept.extend(terminals.list_sessions());
    for (session_id, record) in &store.records().records {
        if !matches!(record.state, PaneState::Closed | PaneState::Exited) {
            kept.insert(session_id.clone());
            kept.extend(record.replacement_id.clone());
        }
    }
    let index = eviction_victim(&file.layouts, &recency.lock(), &kept)?;
    Some(Eviction {
        index,
        shows_open: layout_shows(&file.layouts[index], &kept),
    })
}

pub(super) fn new_layout_start() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Puts `next` in place of the document at `position`, or appends it after `eviction`. Returns the
/// evicted one. A document this daemon starts gets its `start_id` here at the latest.
pub(super) fn store_bucket(
    file: &mut PaneLayouts,
    position: Option<usize>,
    mut next: SharedLayout,
    eviction: Option<Eviction>,
    recency: &LayoutRecency,
) -> Option<LayoutKey> {
    if position.is_none() {
        next.start_id.get_or_insert_with(new_layout_start);
    }
    store_as_is(file, position, next, eviction, recency)
}

/// The same for a document that another daemon owns, which names its start itself.
fn store_as_is(
    file: &mut PaneLayouts,
    position: Option<usize>,
    next: SharedLayout,
    eviction: Option<Eviction>,
    recency: &LayoutRecency,
) -> Option<LayoutKey> {
    if let Some(index) = position {
        file.layouts.remove(index);
    }
    let evicted = eviction.map(|eviction| {
        let layout = file.layouts.remove(eviction.index);
        file.note_evicted(&layout, MAX_LAYOUT_BUCKETS);
        let key = (layout.workspace_id, layout.worktree_key);
        recency.lock().remove(&key);
        key
    });
    file.layouts.push(next);
    evicted
}

/// What runs a local machine session's process on this daemon (see
/// [`DaemonSessionService::machine_process`]).
pub(crate) enum MachineProcess {
    /// This daemon holds the PTY master, spawned here or adopted across a rolling handover.
    Pty(Arc<crate::terminal::PtySession>),
    /// This daemon's keeper holds the master and serves the session's I/O.
    Keeper,
}

/// Whether a remote (SSH) transport state still names a live target.
///
/// `Connected` is live, and `Reconnecting` is the same target between redials: the helper keeps
/// the session and its output, only the link is being re-established. `Disconnected` has lost the
/// transport and `Expired` has ended the target, so neither may admit input. `None` means this
/// session has no SSH transport at all, so the predicate has no opinion about it.
fn ssh_transport_is_live(state: Option<crate::terminal::remote::RemoteConnectionState>) -> bool {
    matches!(
        state,
        Some(
            crate::terminal::remote::RemoteConnectionState::Connected
                | crate::terminal::remote::RemoteConnectionState::Reconnecting
        )
    )
}

/// The managed account home a manual agent launch names (`AgentLaunch.account_id`). The
/// account must exist and belong to the provider the launch command starts; a launch without
/// an account keeps the default home. A refusal keeps the account's typed code. Account homes
/// live on this machine, so an SSH project's launch cannot name one.
async fn launch_account_pane(
    workspace_id: &str,
    startup: Option<&TerminalStartup>,
) -> Result<PaneSpawnOptions, SpawnError> {
    // A restored conversation runs under the account its pane was launched with.
    let restored = RESTORE_SPAWN
        .try_with(|restore| restore.account_id.clone())
        .ok()
        .flatten();
    let (account_id, program) = match (startup, restored) {
        (
            Some(TerminalStartup::AgentLaunch {
                command,
                account_id: Some(account_id),
                ..
            }),
            _,
        ) => (account_id.clone(), command.trim().to_string()),
        (
            Some(TerminalStartup::AgentResume {
                agent_type,
                provider_session,
                ..
            }),
            Some(account_id),
        ) => {
            let plan =
                crate::terminal::shell::resolve_agent_resume_plan(agent_type, provider_session)
                    .map_err(|error| SpawnError::InvalidAgentResume(error.to_string()))?;
            (account_id, plan.program)
        }
        _ => return Ok(PaneSpawnOptions::default()),
    };
    if crate::ssh::projects::is_remote(workspace_id) {
        return Err(SpawnError::Structured(ferryx_foundation::ipc_error::IpcError::new(
            ferryx_foundation::ipc_error::IpcErrorCode::Unsupported,
            "ACCOUNT_REMOTE_UNSUPPORTED: an account can be picked only for agents on this computer",
        )));
    }
    let program = vec![program];
    let (account_id, home) = ferryx_foundation::blocking::run_blocking(move || {
        let store = crate::agent_accounts::AgentAccountStore::from_env()?;
        let profile = store.profile(&account_id)?;
        if crate::agent_accounts::AccountProvider::from_command(&program) != Some(profile.provider)
        {
            return Err(crate::agent_accounts::AccountError::ProviderMismatch.into());
        }
        let home = store.resolve_account_home(&account_id)?;
        Ok((account_id, home))
    })
    .await
    .map_err(SpawnError::Structured)?;
    Ok(PaneSpawnOptions {
        account_id: Some(account_id),
        resolved_account_home: Some(home),
        ..Default::default()
    })
}

/// Names this daemon runtime in the pane custody ledger: its socket path, shared by every
/// handover generation of one runtime and distinct for a development build.
pub(crate) fn pane_custody_owner() -> String {
    super::get_socket_path().to_string_lossy().into_owned()
}

/// The daemon's own worktree custody hooks: a pane whose cwd lies in a managed checkout holds it
/// (lock reason `ferryx:<session id>`) from spawn to exit, recorded in `ledger` so a crash is
/// reconciled at the next start. A cwd outside every managed checkout is a no-op, and a custody
/// failure is logged without failing the spawn or the exit. Both hooks block (Git and the
/// ledger); the spawn path calls them on its blocking worker.
pub fn pane_custody_callbacks(
    ledger: PathBuf,
    owner: String,
) -> (WorktreeCustodyCallback, WorktreeCustodyCallback) {
    let spawn_ledger = ledger.clone();
    let on_spawn: WorktreeCustodyCallback = Arc::new(move |session_id: &str, path: &Path| {
        let now_ms = crate::agent_accounts::now_ms();
        if let Err(error) = crate::worktree::custody::acquire_for_pane(
            &spawn_ledger,
            &owner,
            path,
            session_id,
            now_ms,
        ) {
            tracing::warn!(session_id, path = %path.display(), %error, "Worktree custody was not taken; the pane runs without it");
        }
    });
    let on_exit: WorktreeCustodyCallback = Arc::new(move |session_id: &str, path: &Path| {
        let now_ms = crate::agent_accounts::now_ms();
        if let Err(error) = crate::worktree::custody::release_for_pane(&ledger, session_id, now_ms)
        {
            tracing::warn!(session_id, path = %path.display(), %error, "Worktree custody was not released; the next start reconciles it");
        }
    });
    (on_spawn, on_exit)
}

pub(super) struct RemoteSpawnTarget {
    pub project: crate::ssh::projects::RemoteProject,
    pub host: crate::ssh::SshHost,
}

pub(crate) struct MachineSpawn {
    pub request: crate::remote::machine_protocol::CreateSessionRequest,
    pub device: String,
    pub digest: String,
    pub target: crate::remote::machine_protocol::RemoteTerminalTarget,
    pub deadline: Instant,
    pub check: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
}

tokio::task_local! { pub(crate) static MACHINE_SPAWN: Arc<MachineSpawn>; }
tokio::task_local! { static LOCAL_SPLIT_SPAWN: tokio::time::Instant; }
#[derive(Clone)]
struct AgentPaneContext {
    opener: crate::remote::machine_protocol::SessionOpener,
    agent: String,
    lineage: Option<ferryx_agent_control_proto::Lineage>,
    name: Option<String>,
}

// Who asks for a pane through agent control, and the metadata settled at insert so hidden
// panes never appear in a listing or `sessionStarted` before `spawn_agent_pane` returns.
tokio::task_local! { static AGENT_PANE_CONTEXT: AgentPaneContext; }
tokio::task_local! { static REQUESTED_SESSION_ID: Option<String>; }
// Set around a spawn asked for by a vault-off pane: the new pane is vault-off too.
tokio::task_local! { pub(crate) static VAULT_BARRED_CALLER: (); }

/// Runs `work` as a request from a vault-off pane, as the request dispatch does.
#[cfg(feature = "test-support")]
pub async fn as_vault_barred_caller<F: std::future::Future>(work: F) -> F::Output {
    VAULT_BARRED_CALLER.scope((), work).await
}
tokio::task_local! { pub(crate) static RESTORE_SPAWN: RestoreSpawn; }
// The claim the recovery plan holds for a restore spawn, which uses it instead of claiming.
tokio::task_local! { pub(crate) static RESTORE_CLAIM: Mutex<Option<SpawnClaim>>; }

#[cfg(feature = "test-support")]
pub struct SettlementTestBarrier {
    pub reached: tokio::sync::mpsc::UnboundedSender<&'static str>,
    pub proceed: tokio::sync::Semaphore,
}

#[cfg(feature = "test-support")]
tokio::task_local! { pub static SETTLEMENT_TEST_BARRIER: Arc<SettlementTestBarrier>; }

#[cfg(feature = "test-support")]
impl SettlementTestBarrier {
    async fn checkpoint(&self, stage: &'static str) {
        self.reached.send(stage).unwrap();
        self.proceed.acquire().await.unwrap().forget();
    }
}

#[derive(Clone)]
pub(super) struct SpawnCacheEntry {
    session_id: String,
    created_at: Instant,
    fingerprint: SpawnRequestFingerprint,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StoredSessionMeta {
    #[serde(default)]
    pub machine_session: Option<crate::remote::machine_protocol::Session>,
    pub client_request_id: String,
    pub workspace_id: String,
    pub worktree: Option<WorktreeIdentity>,
    pub cwd: PathBuf,
    pub provider_claim: Option<ProviderSessionClaimKey>,
    pub spawn_fingerprint: SpawnRequestFingerprint,
    /// Set when agent control spawned this pane as another pane's child. Older records have none.
    #[serde(default)]
    pub lineage: Option<ferryx_agent_control_proto::Lineage>,
    /// The registry agent agent control spawned in this pane, so a retried request id can be
    /// checked against what it first asked for. Older records and other panes have none.
    #[serde(default)]
    pub spawned_agent: Option<String>,
    /// Optional launch profile for this pane, stored and reapplied on resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_profile: Option<crate::daemon::launch_profiles::StoredLaunchProfile>,
    /// The name agent control launched a pane without a parent with (a child's is in its
    /// lineage). Older records have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_name: Option<String>,
    /// When this daemon or its predecessor spawned the pane. Older and adopted records have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_unix_ms: Option<u64>,
    /// The pane record is not on disk, so the pane will not be restored after a crash.
    #[serde(default)]
    pub continuity_not_saved: bool,
}

fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// See [`SessionService::newest_transcript_floor`].
pub fn transcript_floor_of(meta: Option<&StoredSessionMeta>) -> Option<std::time::SystemTime> {
    if meta.and_then(role_pane_of).is_some() {
        return None;
    }
    let created = meta.and_then(|meta| meta.created_at_unix_ms).unwrap_or(0);
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_millis(created))
}

/// Whether a person may see this pane in a listing, as its metadata tells: the half of the one
/// visibility rule ([`DaemonSessionService::shown_to_people`]) every listing meant for people
/// applies (the desktop's session summaries, the machine inventory the phone, remote and paired
/// clients read, `ferryx-cli session list` and the panes a worktree delete counts and ends). A pane the supervisor's hub launched,
/// whatever its role, lives in the hub's own workspace and is left out, so a client that knows
/// nothing of roles never shows or adopts it. A pane a person opened stays listed, also while the
/// supervisor writes to it, and so does a continued History chat (it has no role). The supervisor
/// screen reaches its own pane by id, never through a listing. A pane a hidden pane started (a
/// worker's helper) is part of the same work and is hidden with it.
pub fn shown_to_people(records: &HashMap<String, StoredSessionMeta>, session_id: &str) -> bool {
    let mut id = session_id;
    // Lineage is bounded by the spawn depth limit; the guard only stops a corrupt cycle.
    for _ in 0..64 {
        let Some(meta) = records.get(id) else {
            return true;
        };
        if role_pane_of(meta).is_some() {
            return false;
        }
        match &meta.lineage {
            Some(lineage) => id = &lineage.parent,
            None => return true,
        }
    }
    true
}

/// See [`SessionService::role_pane`].
pub fn role_pane_of(meta: &StoredSessionMeta) -> Option<ferryx_agent_control_proto::RolePane> {
    if meta.lineage.is_some() || meta.spawned_agent.is_none() {
        return None;
    }
    let profile = &meta.launch_profile.as_ref()?.profile;
    Some(ferryx_agent_control_proto::RolePane {
        role: profile.role,
        name: meta.pane_name.clone(),
    })
}

/// Session ownership records keyed by session id, with an index by `client_request_id` for the
/// spawn idempotency replay. Reads go through `Deref`; every mutation goes through the methods
/// below so the index never drifts from the records.
#[derive(Default)]
pub struct SessionMetaTable {
    records: HashMap<String, StoredSessionMeta>,
    by_request: HashMap<String, Vec<String>>,
}

impl std::ops::Deref for SessionMetaTable {
    type Target = HashMap<String, StoredSessionMeta>;

    fn deref(&self) -> &Self::Target {
        &self.records
    }
}

impl SessionMetaTable {
    pub fn insert(
        &mut self,
        session_id: String,
        meta: StoredSessionMeta,
    ) -> Option<StoredSessionMeta> {
        let request = meta.client_request_id.clone();
        let previous = self.records.insert(session_id.clone(), meta);
        if let Some(previous) = &previous {
            self.unindex(&previous.client_request_id, &session_id);
        }
        self.by_request.entry(request).or_default().push(session_id);
        previous
    }

    pub fn remove(&mut self, session_id: &str) -> Option<StoredSessionMeta> {
        let removed = self.records.remove(session_id)?;
        self.unindex(&removed.client_request_id, session_id);
        Some(removed)
    }

    /// `client_request_id` is the index key and must not be changed through this reference.
    pub fn get_mut(&mut self, session_id: &str) -> Option<&mut StoredSessionMeta> {
        self.records.get_mut(session_id)
    }

    pub fn sessions_for_request(&self, client_request_id: &str) -> &[String] {
        self.by_request
            .get(client_request_id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn unindex(&mut self, client_request_id: &str, session_id: &str) {
        if let Some(ids) = self.by_request.get_mut(client_request_id) {
            ids.retain(|id| id != session_id);
            if ids.is_empty() {
                self.by_request.remove(client_request_id);
            }
        }
    }
}

/// What a spawn in flight reserves until it has published its session or failed. See
/// `docs/perf/spawn-lock.md`.
#[derive(Clone)]
pub struct SpawnClaimKeys {
    request: String,
    requested_session: Option<String>,
    /// `(agent type, provider session id)` of a resume or continue.
    conversation: Option<(String, String)>,
}

impl SpawnClaimKeys {
    pub fn new(
        client_request_id: &str,
        requested_session: Option<String>,
        startup: Option<&TerminalStartup>,
    ) -> Self {
        let conversation = match startup {
            Some(
                TerminalStartup::AgentResume {
                    agent_type,
                    provider_session,
                    ..
                }
                | TerminalStartup::AgentContinue {
                    agent_type,
                    provider_session,
                    ..
                },
            ) => Some((
                agent_type.trim().to_ascii_lowercase(),
                provider_session.id.trim().to_string(),
            )),
            Some(TerminalStartup::AgentLaunch { command, args, .. }) => {
                launched_conversation(command, args).map(|(agent, id)| (agent.to_string(), id))
            }
            _ => None,
        };
        Self {
            request: client_request_id.to_string(),
            requested_session,
            conversation,
        }
    }

    pub fn collides(&self, other: &Self) -> bool {
        self.request == other.request
            || (self.requested_session.is_some()
                && self.requested_session == other.requested_session)
            || (self.conversation.is_some() && self.conversation == other.conversation)
    }
}

/// Spawns in flight. A claim is taken together with the idempotency replay and released when its
/// spawn has published its session or failed; `released` ticks on every release.
pub struct SpawnClaims {
    inflight: Mutex<Vec<(u64, SpawnClaimKeys)>>,
    next_id: std::sync::atomic::AtomicU64,
    released: tokio::sync::watch::Sender<u64>,
}

impl SpawnClaims {
    /// Spawns waiting for another one's claim.
    #[cfg(feature = "test-support")]
    pub fn waiters(&self) -> usize {
        self.released.receiver_count()
    }

    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            inflight: Mutex::new(Vec::new()),
            next_id: std::sync::atomic::AtomicU64::new(0),
            released: tokio::sync::watch::channel(0).0,
        })
    }

    #[cfg(feature = "test-support")]
    pub fn in_flight(&self) -> usize {
        self.inflight.lock().len()
    }

    /// Takes a claim without waiting; `None` while a colliding one is held.
    pub(crate) fn hold(self: &Arc<Self>, keys: SpawnClaimKeys) -> Option<SpawnClaim> {
        let mut inflight = self.inflight.lock();
        if inflight.iter().any(|(_, held)| held.collides(&keys)) {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        inflight.push((id, keys));
        Some(SpawnClaim {
            claims: Arc::clone(self),
            id,
        })
    }
}

/// A held spawn claim, released on drop.
pub struct SpawnClaim {
    claims: Arc<SpawnClaims>,
    id: u64,
}

impl Drop for SpawnClaim {
    fn drop(&mut self) {
        self.claims.inflight.lock().retain(|(id, _)| *id != self.id);
        self.claims
            .released
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }
}

/// A spawn waits at most this long for the login-shell PATH resolved at daemon boot.
const SEARCH_PATHS_WAIT: Duration = Duration::from_secs(2);

#[cfg(feature = "test-support")]
pub type LocalSpawnHook = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Serves a stored session cwd only when it can be a real local absolute path. A probe that captured
/// command output planted values like `cwd|rtd info error: No such file or directory` on sessions,
/// and serving such a value back made panes inherit a cwd they cannot spawn a shell from, so it is
/// replaced by the worktree path.
pub fn serveable_local_cwd(
    stored: &std::path::Path,
    worktree_cwd: Option<String>,
) -> Option<String> {
    if crate::terminal::paired_startup::is_plausible_absolute_cwd(stored) {
        Some(stored.to_string_lossy().to_string())
    } else {
        worktree_cwd
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SpawnRequestFingerprint {
    pub workspace_id: String,
    pub worktree: Option<WorktreeIdentity>,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub shell: Option<String>,
    pub provider_claim: Option<ProviderSessionClaimKey>,
    pub startup: Option<TerminalStartup>,
    /// The session id the client asked for, when the spawn carried one. It belongs in the
    /// fingerprint because two spawns differing only here are DIFFERENT requests: the id is what
    /// makes a replayed spawn idempotent instead of a second session.
    pub requested_session_id: Option<String>,
}

/// The program a launch command names, without its directory or extension.
pub(crate) fn command_name(command: &str) -> &str {
    std::path::Path::new(command)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(command)
}

/// The agent and the conversation that launch arguments name with one of the agent's resume
/// flags. A fork starts a new conversation, so it names none.
pub(crate) fn launched_conversation(
    command: &str,
    args: &[String],
) -> Option<(&'static str, String)> {
    let forks =
        |arg: &String| arg == "--fork-session" || arg == "--fork" || arg.starts_with("--fork=");
    if args.iter().any(forks) {
        return None;
    }
    let agent = ferryx_agent_detect::registry::resolve(command_name(command))?.id;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let id = ferryx_scope::agent_discovery::resume_id_from_tokens(agent, &args)?;
    Some((agent, id))
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ProviderSessionClaimKey {
    agent_type: String,
    provider_key: AgentProviderSessionKey,
    provider_id: String,
    transcript_path: Option<String>,
}

/// Lets the continuity harness show that its duplicate check fails without the claim.
#[cfg(feature = "test-support")]
pub(crate) fn resume_claims_are_off() -> bool {
    std::env::var_os("FERRYX_TEST_SKIP_RESUME_CLAIM").is_some()
}

/// The conversation id names the claim; the transcript path stands in only where there is none.
impl PartialEq for ProviderSessionClaimKey {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }
}

impl Eq for ProviderSessionClaimKey {}

impl std::hash::Hash for ProviderSessionClaimKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.identity().hash(state);
    }
}

impl ProviderSessionClaimKey {
    pub(crate) fn conversation(&self) -> &str {
        &self.provider_id
    }

    fn identity(&self) -> (&str, AgentProviderSessionKey, &str, Option<&str>) {
        let transcript = self
            .transcript_path
            .as_deref()
            .filter(|_| self.provider_id.is_empty());
        (
            &self.agent_type,
            self.provider_key,
            &self.provider_id,
            transcript,
        )
    }

    /// The resume startup that names this conversation.
    pub(crate) fn resume_startup(&self) -> TerminalStartup {
        TerminalStartup::AgentResume {
            agent_type: self.agent_type.clone(),
            provider_session: ferryx_foundation::agent_session::AgentProviderSession {
                launcher: None,
                key: self.provider_key,
                id: self.provider_id.clone(),
                transcript_path: None,
            },
            profile: None,
        }
    }

    pub fn from_startup(startup: Option<&TerminalStartup>) -> Option<Self> {
        #[cfg(feature = "test-support")]
        if resume_claims_are_off() {
            return None;
        }
        if let Some(TerminalStartup::AgentLaunch { command, args, .. }) = startup {
            let (agent, provider_id) = launched_conversation(command, args)?;
            return Some(Self {
                agent_type: agent.to_string(),
                provider_key: AgentProviderSessionKey::SessionId,
                provider_id,
                transcript_path: None,
            });
        }
        let (agent_type, provider_session) = match startup? {
            TerminalStartup::AgentResume {
                agent_type,
                provider_session,
                ..
            }
            | TerminalStartup::AgentContinue {
                agent_type,
                provider_session,
                mode: crate::daemon::protocol::ContinueMode::Resume,
            } => (agent_type, provider_session),
            _ => return None,
        };
        let agent_type = agent_type.trim().to_ascii_lowercase();
        let transcript_path = if matches!(agent_type.as_str(), "pi" | "prime-agent") {
            provider_session
                .transcript_path
                .as_deref()
                .map(str::trim)
                .map(str::to_string)
        } else {
            None
        };
        Some(Self {
            agent_type,
            provider_key: provider_session.key,
            provider_id: provider_session.id.trim().to_string(),
            transcript_path,
        })
    }
}

/// Provider session published on a newly created pane. Resume is the same conversation, so the
/// request's id stays. A fork is a new native session and must stay unset until its own hook
/// reports one; stamping the source id binds chat to the parent until then.
pub(super) fn published_create_provider_session(
    mode: Option<crate::daemon::protocol::ContinueMode>,
    provider_session: &crate::daemon::protocol::AgentProviderSession,
) -> Option<crate::daemon::protocol::AgentProviderSession> {
    if matches!(mode, Some(crate::daemon::protocol::ContinueMode::Fork)) {
        None
    } else {
        Some(provider_session.clone())
    }
}

/// `provider_session` written onto the machine createSession journal row.
pub fn published_create_provider_session_for_startup(
    startup: &crate::remote::machine_protocol::Startup,
) -> Option<crate::daemon::protocol::AgentProviderSession> {
    match startup {
        crate::remote::machine_protocol::Startup::Shell
        | crate::remote::machine_protocol::Startup::AgentLaunch { .. } => None,
        crate::remote::machine_protocol::Startup::AgentResume {
            provider_session, ..
        } => published_create_provider_session(None, provider_session),
        crate::remote::machine_protocol::Startup::AgentContinue {
            provider_session,
            mode,
            ..
        } => published_create_provider_session(Some(*mode), provider_session),
    }
}

fn launched_agent_for_startup(
    startup: &crate::remote::machine_protocol::Startup,
) -> Option<String> {
    match startup {
        crate::remote::machine_protocol::Startup::AgentLaunch { agent_type, .. } => Some(
            crate::agent_detect::registry::by_id(agent_type)
                .map(|spec| spec.id.to_string())
                .unwrap_or_else(|| agent_type.trim().to_ascii_lowercase()),
        ),
        _ => None,
    }
}

/// A spawn refused because this daemon is draining after a handover.
pub const SPAWN_REFUSED_DRAINING: &str =
    "Daemon is in draining mode and does not accept new sessions";
/// A spawn refused because a handover is prepared or committing.
pub const SPAWN_REFUSED_HANDOVER: &str =
    "Daemon handover is in progress and does not accept new sessions";
/// The tail of a spawn refused because its client request id already names a different spawn.
pub const SPAWN_REQUEST_REUSED: &str = "was reused with a different spawn request";

/// The typed refusal of a pane without vault access that cannot be given its mark.
fn vault_off_unmarkable(reason: String) -> SpawnError {
    SpawnError::Structured(ferryx_foundation::ipc_error::IpcError::new(
        ferryx_foundation::ipc_error::IpcErrorCode::Custom(
            crate::terminal::pty::VAULT_OFF_UNMARKABLE.into(),
        ),
        reason,
    ))
}

/// The role pane refusal code `code` names, as the constant the daemon refuses with.
fn role_pane_code(code: &str) -> Option<&'static str> {
    use ferryx_foundation::role_pane_codes::{
        ROLE_PANE_BACKOFF, ROLE_PANE_CLAIMED, ROLE_PANE_HUB_ONLY, ROLE_PANE_STANDBY,
        ROLE_PANE_SURVIVOR, ROLE_PANE_UNKNOWN_EXIT,
    };
    [
        ROLE_PANE_STANDBY,
        ROLE_PANE_SURVIVOR,
        ROLE_PANE_CLAIMED,
        ROLE_PANE_HUB_ONLY,
        ROLE_PANE_BACKOFF,
        ROLE_PANE_UNKNOWN_EXIT,
    ]
    .into_iter()
    .find(|known| *known == code)
}

/// Why agent control could not open a pane: the scope code, the wire code the caller sees
/// The typed refusal for one spawn failure, classified like `spawn_machine` classifies them,
/// so a draining daemon, a handover or a reused request id is never an invalid request.
pub fn classify_spawn_failure(error: SpawnError) -> SpawnPaneFailure {
    use crate::scoped_contracts::ScopeErrorCode;
    let failure = |code, wire, message: String| SpawnPaneFailure {
        code,
        wire,
        message,
    };
    match error {
        SpawnError::Structured(error) => match error.code {
            ferryx_foundation::ipc_error::IpcErrorCode::DaemonRetiring => failure(
                ScopeErrorCode::InventoryIncomplete,
                "DAEMON_RETIRING",
                error.message,
            ),
            ferryx_foundation::ipc_error::IpcErrorCode::SessionIdConflict => failure(
                ScopeErrorCode::RequestConflict,
                "REQUEST_CONFLICT",
                error.message,
            ),
            ferryx_foundation::ipc_error::IpcErrorCode::Custom(code)
                if code == crate::terminal::launch_startup::AGENT_LAUNCH_UNSUPPORTED =>
            {
                failure(
                    ScopeErrorCode::Unsupported,
                    crate::terminal::launch_startup::AGENT_LAUNCH_UNSUPPORTED,
                    error.message,
                )
            }
            ferryx_foundation::ipc_error::IpcErrorCode::Custom(code)
                if code == crate::terminal::launch_startup::LAUNCH_PROFILE_EXPIRED =>
            {
                failure(
                    ScopeErrorCode::Unsupported,
                    crate::terminal::launch_startup::LAUNCH_PROFILE_EXPIRED,
                    error.message,
                )
            }
            ferryx_foundation::ipc_error::IpcErrorCode::Custom(code)
                if code == crate::terminal::launch_startup::LAUNCH_PROFILE_HUB_ONLY =>
            {
                failure(
                    ScopeErrorCode::Unsupported,
                    crate::terminal::launch_startup::LAUNCH_PROFILE_HUB_ONLY,
                    error.message,
                )
            }
            ferryx_foundation::ipc_error::IpcErrorCode::Custom(code)
                if code == crate::terminal::pty::VAULT_OFF_UNMARKABLE =>
            {
                failure(
                    ScopeErrorCode::Unsupported,
                    crate::terminal::pty::VAULT_OFF_UNMARKABLE,
                    error.message,
                )
            }
            // A role pane refusal keeps its own code: the hub decides by it whether to resume
            // later, and a refused caller is told it may not start a role pane at all. Collapsed
            // into INVALID_REQUEST, the agent-control route lost all of them.
            ferryx_foundation::ipc_error::IpcErrorCode::Custom(code)
                if role_pane_code(&code).is_some() =>
            {
                let wire = role_pane_code(&code).unwrap_or_default();
                let scope = if wire == ferryx_foundation::role_pane_codes::ROLE_PANE_HUB_ONLY {
                    ScopeErrorCode::Forbidden
                } else {
                    ScopeErrorCode::RequestConflict
                };
                failure(scope, wire, error.message)
            }
            _ => failure(
                ScopeErrorCode::InvalidRequest,
                "INVALID_REQUEST",
                error.message,
            ),
        },
        SpawnError::AgentSessionConflict { .. }
        | SpawnError::ContinueConflict { .. }
        | SpawnError::AgentSurvived { .. } => failure(
            ScopeErrorCode::RequestConflict,
            "REQUEST_CONFLICT",
            error.to_string(),
        ),
        SpawnError::ContinueUnsupported | SpawnError::InvalidAgentResume(_) => failure(
            ScopeErrorCode::InvalidRequest,
            "INVALID_REQUEST",
            error.to_string(),
        ),
        SpawnError::Other(message) => match message.as_str() {
            "TIMEOUT" => failure(ScopeErrorCode::Timeout, "TIMEOUT", message),
            "MACHINE_SERVICE_UNAVAILABLE" => failure(
                ScopeErrorCode::InventoryIncomplete,
                "MACHINE_SERVICE_UNAVAILABLE",
                message,
            ),
            "WORKTREE_NOT_FOUND" | "PROJECT_NOT_FOUND" => {
                failure(ScopeErrorCode::NotFound, "NOT_FOUND", message)
            }
            _ if message.starts_with("Workspace '") && message.ends_with("' is not registered") => {
                failure(ScopeErrorCode::NotFound, "NOT_FOUND", message)
            }
            "REQUEST_CONFLICT" => {
                failure(ScopeErrorCode::RequestConflict, "REQUEST_CONFLICT", message)
            }
            SPAWN_REFUSED_DRAINING => failure(
                ScopeErrorCode::InventoryIncomplete,
                "DAEMON_DRAINING",
                message,
            ),
            SPAWN_REFUSED_HANDOVER => failure(
                ScopeErrorCode::InventoryIncomplete,
                "HANDOVER_BUSY",
                message,
            ),
            _ if message.contains(SPAWN_REQUEST_REUSED) => {
                failure(ScopeErrorCode::RequestConflict, "REQUEST_CONFLICT", message)
            }
            // A cwd the request named that does not exist, is not a directory or leaves the
            // workspace is the caller's mistake.
            _ if message.starts_with("CWD ")
                || message.starts_with("Cannot canonicalize CWD ")
                || message.starts_with("clientRequestId cannot be empty") =>
            {
                failure(ScopeErrorCode::InvalidRequest, "INVALID_REQUEST", message)
            }
            // Anything else failed on this daemon (the PTY did not start, the registry could
            // not be read): not the caller's request, and no pane was created.
            _ => failure(ScopeErrorCode::InventoryIncomplete, "SPAWN_FAILED", message),
        },
    }
}

/// Resolves the directory a spawn will run in against the pane's resolved worktree root.
///
/// A cwd the caller typed must stay inside that root: the jail is what keeps a pane from starting
/// in an unrelated checkout. A cwd recovered from the agent's own session store is not caller
/// input, it is the project the session actually ran in, so a resume has to land there even when
/// it is a different checkout from the pane's workspace. That one is admitted on ownership
/// instead of containment, so a store record cannot hand the pane another user's tree.
pub fn resolve_spawn_cwd(
    custom_cwd_str: &str,
    canonical: &Path,
    default_cwd: &Path,
    mgr: &crate::worktree::WorktreeManager,
    from_session_store: bool,
    external_worktree_verified: bool,
) -> Result<PathBuf, String> {
    if from_session_store {
        if let Some(error) = store_cwd_owner_error(canonical) {
            return Err(error);
        }
        return Ok(canonical.to_path_buf());
    }
    // A machine spawn into a registered worktree outside the repo root has already been verified
    // against the worktree registry, so only the containment check below applies to it.
    let allowed = if external_worktree_verified {
        canonical.to_path_buf()
    } else {
        mgr.canonical_allowed_path(canonical)
            .map_err(|e| format!("CWD '{custom_cwd_str}' is outside workspace: {e}"))?
    };
    if allowed.as_path() != default_cwd && !allowed.starts_with(default_cwd) {
        return Err(format!(
            "CWD '{custom_cwd_str}' is outside the resolved workspace/worktree root '{}'",
            default_cwd.display()
        ));
    }
    Ok(allowed)
}

/// Rejects a session-store cwd that cannot be read or that this user does not own; `None` means
/// it is admissible. Every OS refuses a cwd it cannot stat. Windows has no POSIX owner to
/// compare, so there a readable store cwd is admitted.
fn store_cwd_owner_error(canonical: &Path) -> Option<String> {
    let shown = canonical.display();
    let metadata = match fs::metadata(canonical) {
        Ok(metadata) => metadata,
        Err(error) => return Some(format!("CWD '{shown}' cannot be read: {error}")),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: getuid takes no arguments, dereferences nothing and cannot fail.
        let uid = unsafe { libc::getuid() };
        if metadata.uid() != uid {
            return Some(format!("CWD '{shown}' belongs to another user"));
        }
    }
    #[cfg(not(unix))]
    let _ = metadata;
    None
}

#[derive(Debug, thiserror::Error)]
pub enum SpawnError {
    #[error(
        "AgentSessionConflict: {agent_type} {provider_key:?} '{provider_id}' is already owned by session '{existing_session_id}'"
    )]
    AgentSessionConflict {
        agent_type: String,
        provider_key: AgentProviderSessionKey,
        provider_id: String,
        existing_session_id: String,
    },
    #[error("{0}")]
    InvalidAgentResume(String),
    #[error("AGENT_CONTINUE_UNSUPPORTED")]
    ContinueUnsupported,
    #[error("AGENT_CONTINUE_CONFLICT")]
    ContinueConflict { existing_session_id: String },
    /// A conflict with an agent that runs without a session here.
    #[error("The agent of session '{existing_session_id}' is still running as process {pid} ({command}); end that process to resume here")]
    AgentSurvived {
        /// Whether the refused start was a continue rather than a resume.
        continued: bool,
        existing_session_id: String,
        pid: u32,
        command: String,
    },
    #[error("{0}")]
    Structured(ferryx_foundation::ipc_error::IpcError),
    #[error("{0}")]
    Other(String),
}

impl SpawnError {
    #[cfg(all(feature = "test-support", unix))]
    pub fn contains(&self, needle: &str) -> bool {
        self.to_string().contains(needle)
    }
}

impl From<String> for SpawnError {
    fn from(value: String) -> Self {
        Self::Other(value)
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DurableRemoteSession {
    pub descriptor: crate::terminal::remote::RemoteSessionDescriptor,
    pub metadata: Option<StoredSessionMeta>,
    #[serde(default)]
    pub terminal: bool,
}

impl DurableRemoteSession {
    pub fn checkpoint_key(&self) -> Self {
        let mut key = self.clone();
        key.descriptor.remote_cursor = crate::ssh::bridge::RemoteCursor(0);
        key
    }
}

/// Blocking cross-process guard for durable remote snapshot read-modify-write
/// cycles. During a drain chain two live daemons share one durable file; the
/// in-process tokio mutex cannot serialize across processes.
pub struct RemoteSnapshotFileLock(std::fs::File);

impl RemoteSnapshotFileLock {
    pub fn acquire(path: &std::path::Path) -> std::io::Result<Self> {
        let with_path = |error: std::io::Error| {
            std::io::Error::new(error.kind(), format!("{}: {error}", path.display()))
        };
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(with_path)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .map_err(with_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;

            // SAFETY:
            // Category: Foreign Function Interface (FFI) / Invalid File Descriptor.
            // Invariant: `file.as_raw_fd()` returns a valid open file descriptor
            // borrowed from `file`, which remains open and valid for the duration of
            // the `libc::flock` call. The blocking variant waits instead of failing
            // because snapshot cycles are short and contention is rare.
            let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if ret != 0 {
                return Err(with_path(std::io::Error::last_os_error()));
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::HANDLE;
            use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK};
            use windows_sys::Win32::System::IO::OVERLAPPED;

            let handle = file.as_raw_handle() as HANDLE;
            // SAFETY:
            // Category: Uninitialized Memory.
            // Invariant: `OVERLAPPED` is a C-compatible repr(C) struct whose all-zero
            // bit pattern is valid memory representing zero offset and null hEvent.
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };

            // SAFETY:
            // Category: Foreign Function Interface (FFI) / Invalid Handle Dereference.
            // Invariant: `handle` is a valid open Win32 file handle owned by `file`,
            // which remains open and valid for the duration of the LockFileEx call.
            // Without LOCKFILE_FAIL_IMMEDIATELY the call blocks until the range is free.
            let ret =
                unsafe { LockFileEx(handle, LOCKFILE_EXCLUSIVE_LOCK, 0, 1, 0, &mut overlapped) };
            if ret == 0 {
                return Err(with_path(std::io::Error::last_os_error()));
            }
        }
        Ok(Self(file))
    }
}

#[cfg(unix)]
impl Drop for RemoteSnapshotFileLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;

        // SAFETY:
        // Category: Foreign Function Interface (FFI) / Invalid File Descriptor.
        // Invariant: `self.0.as_raw_fd()` is a valid open file descriptor owned by
        // `self.0`, which has not been closed yet; clearing the flock before the
        // descriptor is closed by the `File` drop.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(windows)]
impl Drop for RemoteSnapshotFileLock {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let handle = self.0.as_raw_handle() as HANDLE;
        // SAFETY:
        // Category: Uninitialized Memory.
        // Invariant: `OVERLAPPED` is a C-compatible repr(C) struct whose all-zero bit
        // pattern is valid memory representing zero offset and null hEvent.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };

        // SAFETY:
        // Category: Foreign Function Interface (FFI) / Invalid Handle Dereference.
        // Invariant: `handle` is a valid open Win32 file handle owned by `self.0`;
        // the unlock range (0, 1 byte) exactly matches the locked range.
        unsafe {
            UnlockFileEx(handle, 0, 1, 0, &mut overlapped);
        }
    }
}

/// The size a session returns to when a remote viewer leaves.
#[derive(Clone, Copy, Debug)]
pub struct DesktopGeometry {
    cols: u16,
    rows: u16,
    /// The size a remote device spawned the session at; no desktop has sized it.
    remote_spawn: bool,
}

/// Who sets a session's PTY size when the desktop and a paired remote view it at different sizes.
/// The side that last typed drives; the other renders at the driver's size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SizeDriver {
    Desktop,
    Remote {
        device: String,
        generation: u64,
    },
    /// This device drove until its socket closed. The desktop size applies, and the device gets
    /// its size back if it reconnects before anyone else types.
    Released {
        device: String,
    },
}

/// Per-workspace admission gates, taken by local splits and local spawns before their worktree
/// gate. An entry lives only while a create or spawn holds or waits on its gate: the last
/// [`SplitGate`] to drop removes it, so a daemon that spawns in many workspaces does not keep one
/// mutex per workspace it has ever seen.
#[derive(Default)]
pub struct SplitAdmission {
    gates: Arc<Mutex<HashMap<String, SplitGateEntry>>>,
}

/// A workspace gate and the number of live [`SplitGate`] handles on it. The count only changes
/// under the map lock, so the handle that takes it to zero is the last one and evicts the entry
/// whatever order concurrent handles drop in.
struct SplitGateEntry {
    gate: Arc<tokio::sync::Mutex<()>>,
    handles: usize,
}

impl SplitAdmission {
    pub fn gate(&self, workspace: &str) -> SplitGate {
        let mut gates = self.gates.lock();
        let entry = gates
            .entry(workspace.into())
            .or_insert_with(|| SplitGateEntry {
                gate: Arc::new(tokio::sync::Mutex::new(())),
                handles: 0,
            });
        entry.handles += 1;
        let gate = Arc::clone(&entry.gate);
        drop(gates);
        SplitGate {
            gates: Arc::clone(&self.gates),
            workspace: workspace.into(),
            gate,
        }
    }

    #[cfg(feature = "test-support")]
    pub fn len(&self) -> usize {
        self.gates.lock().len()
    }
}

/// One create's or spawn's handle on its workspace gate, whether it holds the lock, waits for it
/// or gave up.
pub struct SplitGate {
    gates: Arc<Mutex<HashMap<String, SplitGateEntry>>>,
    workspace: String,
    gate: Arc<tokio::sync::Mutex<()>>,
}

/// A held workspace gate that can move into a blocking spawn worker. The lock guard is declared
/// first so the gate is unlocked before its handle can evict it from the map.
pub struct OwnedSplitGuard {
    _guard: tokio::sync::OwnedMutexGuard<()>,
    _gate: SplitGate,
}

impl SplitGate {
    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.gate.lock().await
    }

    /// Waits for the gate untimed, like the global spawn lock it replaces.
    pub async fn lock_owned(self) -> OwnedSplitGuard {
        let guard = Arc::clone(&self.gate).lock_owned().await;
        OwnedSplitGuard {
            _guard: guard,
            _gate: self,
        }
    }
}

impl Drop for SplitGate {
    fn drop(&mut self) {
        let mut gates = self.gates.lock();
        // Handles are counted under this map lock rather than read off the gate's strong count:
        // an Arc released after the lock lets two last handles each see the other still alive.
        let Some(entry) = gates.get_mut(&self.workspace) else {
            return;
        };
        entry.handles -= 1;
        if entry.handles == 0 {
            gates.remove(&self.workspace);
        }
    }
}

/// Thread-safe daemon holder for desktop presence pushed over `UpdateDesktopPresence`.
#[derive(Debug, Default)]
pub struct DesktopPresenceState {
    inner: parking_lot::RwLock<Option<(crate::daemon::protocol::DesktopPresenceUpdate, Instant)>>,
}

impl DesktopPresenceState {
    pub fn update(&self, update: crate::daemon::protocol::DesktopPresenceUpdate) {
        *self.inner.write() = Some((update, Instant::now()));
    }

    pub fn set_legacy_focused(&self, focused: bool) {
        let mut guard = self.inner.write();
        let privacy_silence = guard
            .as_ref()
            .is_some_and(|(existing, _)| existing.privacy_silence);
        let update = crate::daemon::protocol::DesktopPresenceUpdate {
            any_focused: focused,
            active_recently: focused,
            observed_session: None,
            windows: Default::default(),
            privacy_silence,
        };
        *guard = Some((update, Instant::now()));
    }

    pub fn snapshot(&self) -> Option<(crate::daemon::protocol::DesktopPresenceUpdate, Instant)> {
        self.inner.read().clone()
    }

    pub fn summary(&self, stale_after: Duration) -> ferryx_notify::DesktopPresenceSummary {
        let guard = self.inner.read();
        let Some((update, at)) = guard.as_ref() else {
            return ferryx_notify::DesktopPresenceSummary::default();
        };
        if at.elapsed() > stale_after {
            return ferryx_notify::DesktopPresenceSummary::default();
        }
        ferryx_notify::DesktopPresenceSummary {
            any_focused: update.any_focused,
            active_recently: update.active_recently,
            privacy_silence: update.privacy_silence,
        }
    }
}

/// Headless session authority; owns metadata, claims and spawn idempotency.
/// Holds no server/gateway or AppHandle. Handover is weak to avoid a callback cycle.
pub struct DaemonSessionService {
    /// Lets a close run on its own task, so a caller that goes away cannot stop it half way.
    pub(super) this: Weak<DaemonSessionService>,
    pub epoch: u64,
    pub(super) machine_identity_dir: Option<PathBuf>,
    pub workspace_service: Arc<DaemonWorkspaceService>,
    pub terminal_service: Arc<TerminalService>,
    pub(super) vault: Arc<crate::vault::VaultBrokerSlot>,
    pub(super) session_router: Arc<super::proxy::SessionRouter>,
    pub(super) handover_manager: Weak<super::handover::HandoverManager>,
    pub remote_event_tx: broadcast::Sender<DaemonRemoteEvent>,
    pub(super) spawn_idempotency_cache: Arc<Mutex<HashMap<String, SpawnCacheEntry>>>,
    pub split_admission: SplitAdmission,
    /// Held by machine and SSH spawns for their whole life and by every other spawn only for
    /// its idempotency replay and claim (`docs/perf/spawn-lock.md`).
    pub spawn_lock: Arc<tokio::sync::Mutex<()>>,
    pub spawn_claims: Arc<SpawnClaims>,
    /// Set when a session exits; the next spawn then sweeps dead spawn ownership once.
    pub(super) spawn_prune_pending: Arc<std::sync::atomic::AtomicBool>,
    /// Sole authority shared by socket replacement, input, resize and HTTP close.
    pub machine_controllers: tokio::sync::Mutex<HashMap<String, MachineController>>,
    /// Turns true once everything a spawned session's end sets off, its pane record included, is
    /// done. Every session spawned here has one until then, a desktop pane too.
    pub machine_lifecycles: Arc<Mutex<HashMap<String, tokio::sync::watch::Receiver<bool>>>>,
    pub remote_persistence_lock: Arc<tokio::sync::Mutex<()>>,
    pub remote_sessions_path: PathBuf,
    /// Set once the daemon keeps the launch profiles of reported conversations.
    pub(super) launch_profiles_watched: std::sync::atomic::AtomicBool,
    /// Capability record a test gives its stand-in agent.
    #[cfg(feature = "test-support")]
    pub launch_capability_override:
        Mutex<Option<crate::terminal::launch_startup::AgentLaunchCapabilityRecord>>,
    /// Durable pane layouts and records, beside `remote_sessions_path`.
    pub pane_continuity: Arc<crate::daemon::pane_continuity::store::PaneContinuityStore>,
    /// Writes each daemon-owned pane's life into `pane_continuity`.
    pub pane_records: Arc<PaneRecorder>,
    /// Bounded, redacted on-disk terminal scrollback tail persistence across restarts/reboots.
    pub scrollback_persistence: Arc<crate::daemon::scrollback_persistence::ScrollbackPersistence>,
    /// What this start restores; filled before any client is accepted.
    pub recovery: RecoveryPlan,
    pub(super) ssh_store_path: PathBuf,
    /// The paired-host inventory new SSH panes open their target daemon session through. Set once
    /// the daemon has installed the inventory's event sinks.
    pub(super) paired_hosts: Mutex<Option<crate::paired_host::service::PairedHostService>>,
    /// Per-pane locks of SSH panes being moved or closed.
    pub(super) ssh_pane_moves: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// What each SSH target last listed, for its panes another device controls.
    pub(super) held_ssh_lists: Arc<crate::ssh::daemon_route::HeldSessionLists>,
    /// Documents of `ssh:` workspaces are served from their target's daemon.
    pub(super) ssh_documents: Mutex<super::ssh_layouts::SshDocuments>,
    pub session_metadata: Arc<RwLock<SessionMetaTable>>,
    pub provider_session_claims: Arc<Mutex<HashMap<ProviderSessionClaimKey, String>>>,
    pub desktop_geometries: Arc<Mutex<HashMap<String, DesktopGeometry>>>,
    pub size_drivers: Arc<Mutex<HashMap<String, SizeDriver>>>,
    /// Use order of the layout documents, one per workspace and worktree. The documents live in
    /// `pane_continuity`, so they survive a restart and a handover; eviction keeps at most
    /// MAX_LAYOUT_BUCKETS of them, and an evicted bucket starts again at revision 0.
    pub(super) layout_recency: LayoutRecency,
    /// What Git said about the worktrees that clients name by the digest of their path.
    pub(super) digests:
        Mutex<HashMap<LayoutKey, super::pane_continuity::document_key::KnownDigest>>,
    #[cfg(feature = "test-support")]
    pub(super) worktree_listings: std::sync::atomic::AtomicUsize,
    /// Sessions closed with `removePanes`, including those that have no pane record.
    pub(super) close_pending: Arc<tokio::sync::Notify>,
    pub(super) close_gates: Mutex<HashMap<String, Arc<super::paired_close::CloseGate>>>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) machine_close_hook: Mutex<Option<tokio::sync::mpsc::UnboundedSender<HeldClose>>>,
    pub(super) removed_panes: Arc<Mutex<VecDeque<String>>>,
    /// Ticked by every saved layout write (including eviction); layout long-polls park on this
    /// shared channel, so no per-bucket notifier survives an evicted/forgotten document.
    pub layout_generation: tokio::sync::watch::Sender<u64>,
    /// Worktree order and pane marks per workspace, also kept in `pane_continuity`.
    pub workspace_views: Arc<crate::daemon::pane_continuity::view::WorkspaceViewService>,
    /// Ticked whenever a child session with spawn lineage is recorded; `parent_notice` parks on
    /// it while no watched children exist instead of waking every 2s.
    pub(super) lineage_generation: tokio::sync::watch::Sender<u64>,
    pub agent_states: Arc<AgentStateHub>,
    /// Installed once the gateway's observer exists. Sessions spawned before that are caught by
    /// `watch_live` at install time.
    pub(super) agent_watch: Mutex<Option<Arc<crate::daemon::agent_observer::AgentObserverHub>>>,
    /// Explicit pane removal, never an agent exit inside a still-open shell.
    pub(super) session_removed_sink: Mutex<Option<crate::agent_control::events::RemovalSink>>,
    /// Authoritative per-window desktop presence synced via `UpdateDesktopPresence`.
    pub desktop_presence: DesktopPresenceState,
    #[cfg(feature = "test-support")]
    pub(super) test_shell_command: parking_lot::Mutex<Option<portable_pty::CommandBuilder>>,
    /// Runs in the spawn worker of a local spawn right before the PTY fork.
    #[cfg(feature = "test-support")]
    pub local_spawn_hook: parking_lot::Mutex<Option<LocalSpawnHook>>,
}

/// A pane's worktree identity as the machine protocol names it.
pub(crate) fn wire_worktree(
    identity: &WorktreeIdentity,
) -> crate::remote::machine_protocol::WorktreeIdentity {
    crate::remote::machine_protocol::WorktreeIdentity {
        ws_id: identity.ws_id.clone(),
        slug: identity.slug.clone(),
    }
}

impl DaemonSessionService {
    /// Releases a terminal's observed agent state, on the legacy peer that still owns it when
    /// there is one. A pane the supervisor's hub launched is left as it is, whoever asks.
    pub(super) async fn reset_agent_state(
        &self,
        session_id: &str,
    ) -> Result<ferryx_remote_gateway::machine_backend::AgentStateReset, String> {
        use ferryx_remote_gateway::machine_backend::AgentStateReset;
        if self.role_pane(session_id).is_some() {
            tracing::info!(session_id, "agent state reset skipped for a role pane");
            return Ok(AgentStateReset::RolePane);
        }
        let local = self.session_router.is_local_session(session_id)
            || self.agent_states.current(session_id).is_some();
        if !local {
            if let Some(peer) = self.session_router.find_legacy_peer_for_session(session_id) {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    peer.reset_agent_state(session_id),
                )
                .await
                {
                    Ok(result) => result?,
                    Err(_) => {
                        tracing::warn!(
                            session_id,
                            "peer reset_agent_state timed out; releasing locally"
                        )
                    }
                }
            }
        }
        self.agent_states.release_manual(session_id);
        Ok(if local {
            AgentStateReset::Local
        } else {
            AgentStateReset::Peer
        })
    }
}

/// Thin `Arc<DaemonSessionService>` adapter implementing `ferryx_remote_gateway::machine_backend::MachineDaemonBackend`.
pub struct DaemonSessionBackend(pub Arc<DaemonSessionService>);

/// Downcasts a `MachineDaemonBackend` trait object back to `DaemonSessionService` for
/// `src-tauri`-only daemon/hub callers and integration tests.
pub fn daemon_sessions(
    backend: &dyn ferryx_remote_gateway::machine_backend::MachineDaemonBackend,
) -> &DaemonSessionService {
    backend
        .as_any()
        .downcast_ref::<DaemonSessionBackend>()
        .map(|wrapper| wrapper.0.as_ref())
        .or_else(|| backend.as_any().downcast_ref::<DaemonSessionService>())
        .expect("gateway machine_services backed by DaemonSessionService")
}

/// Clones the owning `Arc<DaemonSessionService>` out of a `MachineDaemonBackend` trait object.
pub fn daemon_sessions_arc(
    backend: &dyn ferryx_remote_gateway::machine_backend::MachineDaemonBackend,
) -> Arc<DaemonSessionService> {
    Arc::clone(
        &backend
            .as_any()
            .downcast_ref::<DaemonSessionBackend>()
            .expect("gateway machine_services backed by DaemonSessionBackend")
            .0,
    )
}

impl ferryx_remote_gateway::machine_backend::AsMachineDaemonBackend for DaemonSessionService {
    fn as_machine_daemon_backend(
        self: Arc<Self>,
    ) -> Arc<dyn ferryx_remote_gateway::machine_backend::MachineDaemonBackend> {
        Arc::new(DaemonSessionBackend(self))
    }
}

impl crate::remote::backend::RemoteSessionBackend for DaemonSessionBackend {
    fn acknowledge_agent_outcome<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<(), crate::remote::backend::OutcomeAckError>>
    {
        self.0.acknowledge_agent_outcome(session_id)
    }
    fn recovery<'a>(
        &'a self,
        id: &'a str,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<Option<crate::remote::backend::RecoveryStream>, String>,
    > {
        self.0.recovery(id)
    }
    fn write_generation<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        data: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.0.write_generation(id, generation, data)
    }
    fn resize_generation<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        cols: u16,
        rows: u16,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.0.resize_generation(id, generation, cols, rows)
    }
    fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
        crate::remote::backend::RemoteSessionBackend::list_sessions(&*self.0)
    }
    fn grid_hub(&self, id: &str) -> Option<Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        self.0.grid_hub(id)
    }
    fn screen_hub(&self, id: &str) -> Option<Arc<crate::terminal::output_hub::TerminalOutputHub>> {
        self.0.screen_hub(id)
    }
    fn describe_session<'a>(
        &'a self,
        id: &'a str,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<crate::remote::backend::RemoteSessionDetails, String>,
    > {
        self.0.describe_session(id)
    }
    fn live_cwd<'a>(&'a self, id: &'a str) -> futures_util::future::BoxFuture<'a, Option<PathBuf>> {
        self.0.live_cwd(id)
    }
    fn pty_incarnation(&self, id: &str) -> Option<String> {
        self.0.pty_incarnation(id)
    }
    fn paired_recovery_outcome<'a>(
        &'a self,
        id: &'a str,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<Option<crate::remote::backend::RemotePairedRecoveryOutcome>, String>,
    > {
        self.0.paired_recovery_outcome(id)
    }
    fn attach_with_sequence<'a>(
        &'a self,
        id: &'a str,
        after: Option<u64>,
    ) -> futures_util::future::BoxFuture<'a, Result<crate::terminal::SessionAttachment, String>>
    {
        self.0.attach_with_sequence(id, after)
    }
    fn snapshot_with_sequence<'a>(
        &'a self,
        id: &'a str,
        after: Option<u64>,
    ) -> futures_util::future::BoxFuture<'a, Result<crate::terminal::AttachmentSnapshot, String>>
    {
        self.0.snapshot_with_sequence(id, after)
    }
    fn write_input<'a>(
        &'a self,
        id: &'a str,
        data: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.0.write_input(id, data)
    }
    fn resize<'a>(
        &'a self,
        id: &'a str,
        cols: u16,
        rows: u16,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.0.resize(id, cols, rows)
    }
    fn signal<'a>(
        &'a self,
        id: &'a str,
        signal: crate::terminal::TerminalSignal,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.0.signal(id, signal)
    }
    fn restore_desktop_geometry<'a>(
        &'a self,
        id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.0.restore_desktop_geometry(id)
    }
}

impl ferryx_remote_gateway::machine_backend::MachineDaemonBackend for DaemonSessionBackend {
    fn reset_agent_state<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<ferryx_remote_gateway::machine_backend::AgentStateReset, String>,
    > {
        Box::pin(self.0.reset_agent_state(session_id))
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }

    fn as_session_backend(&self) -> Arc<dyn crate::remote::backend::RemoteSessionBackend> {
        Arc::clone(&self.0) as Arc<dyn crate::remote::backend::RemoteSessionBackend>
    }

    fn workspaces(&self) -> Arc<DaemonWorkspaceService> {
        Arc::clone(&self.0.workspace_service)
    }

    fn set_session_removed_sink(&self, sink: crate::agent_control::events::RemovalSink) {
        self.0.set_session_removed_sink(sink);
    }

    fn remote_sessions_store_path(&self) -> &std::path::Path {
        self.0.remote_sessions_store_path()
    }

    fn machine_only(&self, id: &str) -> bool {
        self.0.machine_only(id)
    }

    fn machine_only_async<'a>(
        &'a self,
        id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<bool, String>> {
        Box::pin(self.0.machine_only_async(id))
    }

    fn owns_machine_session(&self, id: &str) -> bool {
        self.0.owns_machine_session(id)
    }

    fn machine_pty(&self, id: &str) -> Option<Arc<crate::terminal::PtySession>> {
        self.0.machine_pty(id)
    }

    fn machine_exit_status(&self, id: &str) -> Option<crate::terminal::PtySessionState> {
        self.0.machine_exit_status(id)
    }

    fn agent_state_hub(&self) -> Arc<AgentStateHub> {
        self.0.agent_state_hub()
    }

    fn subscribe_agent_states(
        &self,
        session_id: &str,
    ) -> crate::daemon::agent_state::AgentStateSubscription {
        self.0.subscribe_agent_states(session_id)
    }

    fn agent_control_report(
        &self,
        session_id: &str,
    ) -> Option<crate::agent_control::ProviderReport> {
        self.0.agent_control_report(session_id)
    }

    fn agent_control_failed(&self, session_id: &str) -> bool {
        self.0.agent_control_failed(session_id)
    }

    fn lineage_for(&self, session_id: &str) -> Option<ferryx_agent_control_proto::Lineage> {
        self.0.lineage_for(session_id)
    }

    fn session_is_live(&self, session_id: &str) -> bool {
        self.0.session_is_live(session_id)
    }

    fn session_is_held(&self, session_id: &str) -> bool {
        self.0.session_is_held(session_id)
    }

    fn shown_to_people(&self, session_id: &str) -> bool {
        self.0.shown_to_people(session_id)
    }

    fn hidden_open_panes(&self) -> Vec<(String, std::path::PathBuf)> {
        self.0.pane_records.open_background_panes()
    }

    fn stop_role_panes<'a>(&'a self) -> futures_util::future::BoxFuture<'a, Vec<(String, String)>> {
        Box::pin(self.0.stop_role_panes())
    }

    fn resume_role_spawns(&self) {
        crate::daemon::role_panes::resume_role_spawns();
    }

    fn subscribe_lineage(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.subscribe_lineage()
    }

    fn has_lineage_children(&self) -> bool {
        self.0.has_lineage_children()
    }

    fn session_activity_state(&self, session_id: &str) -> Option<String> {
        self.0.session_activity_state(session_id)
    }

    fn session_agent_type(&self, session_id: &str) -> Option<String> {
        self.0.session_agent_type(session_id)
    }

    fn session_agent_released(&self, session_id: &str) -> bool {
        self.0.session_agent_released(session_id)
    }

    fn session_provider_session(
        &self,
        session_id: &str,
    ) -> Option<crate::daemon::protocol::AgentProviderSession> {
        self.0.session_provider_session(session_id)
    }

    fn session_launch_provider_session(
        &self,
        session_id: &str,
    ) -> Option<crate::daemon::protocol::AgentProviderSession> {
        self.0.session_launch_provider_session(session_id)
    }

    fn session_shown_provider_session(
        &self,
        session_id: &str,
    ) -> Option<crate::daemon::protocol::AgentProviderSession> {
        self.0.session_shown_provider_session(session_id)
    }

    fn session_created_at_unix_ms(&self, session_id: &str) -> Option<u64> {
        self.0.session_created_at_unix_ms(session_id)
    }

    fn newest_transcript_floor(&self, session_id: &str) -> Option<std::time::SystemTime> {
        self.0.newest_transcript_floor(session_id)
    }

    fn live_spawn_for_request(&self, client_request_id: &str) -> Option<AgentSpawnRecord> {
        self.0.live_spawn_for_request(client_request_id)
    }

    fn live_spawned_children(&self, parent: &str) -> usize {
        self.0.live_spawned_children(parent)
    }

    fn spawn_parent_scope(&self, parent: &str) -> Option<(String, Option<WorktreeIdentity>)> {
        self.0.spawn_parent_scope(parent)
    }

    fn spawn_agent_pane<'a>(
        &'a self,
        request: AgentPaneRequest<'a>,
    ) -> futures_util::future::BoxFuture<'a, Result<String, SpawnPaneFailure>> {
        Box::pin(self.0.spawn_agent_pane(request))
    }

    fn spawn_machine<'a>(
        &'a self,
        request: crate::remote::machine_protocol::CreateSessionRequest,
        device: String,
        digest: String,
        target: crate::remote::machine_protocol::RemoteTerminalTarget,
        deadline: Instant,
        check: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> futures_util::future::BoxFuture<'a, Result<String, MachineSpawnFailure>> {
        Box::pin(
            self.0
                .spawn_machine_reporting(request, device, digest, target, deadline, check),
        )
    }

    fn spawn_machine_committed<'a>(
        &'a self,
        request: crate::remote::machine_protocol::CreateSessionRequest,
        device: String,
        digest: String,
        target: crate::remote::machine_protocol::RemoteTerminalTarget,
        deadline: Instant,
        check: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<Option<crate::remote::machine_protocol::Session>, MachineSpawnFailure>,
    > {
        Box::pin(async move {
            let session_id = self
                .0
                .spawn_machine_reporting(request, device, digest, target, deadline, check)
                .await?;
            Ok(self
                .0
                .session_metadata
                .read()
                .get(&session_id)
                .and_then(|meta| meta.machine_session.clone()))
        })
    }

    fn close_machine<'a>(
        &'a self,
        close: MachineClose<'a>,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(self.0.close_machine(close))
    }

    fn retry_pane_restore<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<(), MachineSpawnFailure>> {
        Box::pin(self.0.retry_pane_restore(session_id))
    }

    fn held_pane_workspace(&self, session_id: &str) -> Option<String> {
        self.0.held_pane_workspace(session_id)
    }

    fn workspace_panes<'a>(
        &'a self,
        workspace_id: &'a str,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<Vec<ferryx_remote_gateway::machine_backend::WorkspacePane>, String>,
    > {
        Box::pin(self.0.workspace_panes(workspace_id))
    }

    fn end_pane<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(self.0.end_pane(session_id))
    }

    fn replaced_session(&self, session_id: &str) -> Option<String> {
        self.0.known_replacement(session_id)
    }

    fn ended_pane(
        &self,
        session_id: &str,
    ) -> Option<ferryx_remote_gateway::machine_backend::EndedPane> {
        self.0.ended_pane(session_id)
    }

    fn machine_detail_routed<'a>(
        &'a self,
        id: &'a str,
        epoch: crate::scoped_contracts::Epoch,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<crate::remote::machine_protocol::SessionDetail, String>,
    > {
        Box::pin(self.0.machine_detail_routed(id, epoch))
    }

    fn machine_sessions_routed<'a>(
        &'a self,
        epoch: crate::scoped_contracts::Epoch,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<crate::remote::machine_protocol::Sessions, String>,
    > {
        Box::pin(self.0.machine_sessions_routed(epoch))
    }

    fn merge_legacy_peer_sessions<'a>(
        &'a self,
        inventory: &'a mut crate::remote::machine_protocol::Sessions,
        token: &'a str,
    ) -> futures_util::future::BoxFuture<'a, ()> {
        Box::pin(self.0.merge_legacy_peer_sessions(inventory, token))
    }

    fn machine_controllers(&self) -> &tokio::sync::Mutex<HashMap<String, MachineController>> {
        &self.0.machine_controllers
    }

    fn machine_input_generation(&self, id: &str) -> u64 {
        self.0.machine_input_generation(id)
    }

    fn validate_machine_input_generation(&self, id: &str, generation: u64) -> Result<(), String> {
        self.0.validate_machine_input_generation(id, generation)
    }

    fn validate_machine_target<'a>(
        &'a self,
        target: &'a crate::remote::machine_protocol::RemoteTerminalTarget,
    ) -> futures_util::future::BoxFuture<'a, Result<crate::remote::machine_protocol::Session, String>>
    {
        Box::pin(self.0.validate_machine_target(target))
    }

    fn admit_machine_terminal<'a>(
        &'a self,
        target: &'a crate::remote::machine_protocol::RemoteTerminalTarget,
        after_sequence: Option<u64>,
        render_grid: bool,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<
            (
                crate::remote::machine_protocol::Session,
                crate::terminal::output_hub::machine_output::MachineAttachment,
            ),
            String,
        >,
    > {
        Box::pin(
            self.0
                .admit_machine_terminal(target, after_sequence, render_grid),
        )
    }

    fn validate_session_ssh_target<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<(), ferryx_foundation::ipc_error::IpcError>>
    {
        Box::pin(self.0.validate_session_ssh_target(session_id))
    }

    fn attach_machine_output(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Option<
        Result<
            crate::terminal::output_hub::machine_output::MachineAttachment,
            crate::terminal::output_hub::machine_output::MachineOutputError,
        >,
    > {
        self.0.attach_machine_output(session_id, after_sequence)
    }

    fn subscribe_machine_input_recovery(
        &self,
        id: &str,
    ) -> Option<tokio::sync::watch::Receiver<crate::terminal::paired_runtime::PairedRecoveryOutcome>>
    {
        self.0.subscribe_machine_input_recovery(id)
    }

    fn write_machine_input<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        data: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(self.0.write_machine_input(id, generation, data))
    }

    fn resize_machine_input<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
        cols: u16,
        rows: u16,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(self.0.resize_machine_input(id, generation, cols, rows))
    }

    fn interrupt_machine_input<'a>(
        &'a self,
        id: &'a str,
        generation: u64,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(self.0.interrupt_machine_input(id, generation))
    }

    fn desktop_geometry(&self, session_id: &str) -> Option<(u16, u16)> {
        self.0.desktop_geometry(session_id)
    }

    fn claim_remote_size(&self, session_id: &str, device: &str, generation: u64) -> bool {
        self.0.claim_remote_size(session_id, device, generation)
    }

    fn release_remote_size(&self, session_id: &str, device: &str, generation: u64) -> bool {
        self.0.release_remote_size(session_id, device, generation)
    }

    fn remote_may_resume_size(&self, session_id: &str, device: &str) -> bool {
        self.0.remote_may_resume_size(session_id, device)
    }

    fn layout_for<'a>(
        &'a self,
        workspace_id: &'a str,
        worktree_key: Option<&'a str>,
    ) -> futures_util::future::BoxFuture<'a, Option<crate::remote::machine_protocol::SharedLayout>>
    {
        Box::pin(self.0.read_layout(workspace_id, worktree_key))
    }

    fn put_layout_for<'a>(
        &'a self,
        workspace_id: &'a str,
        worktree_key: Option<&'a str>,
        base: LayoutBase,
        tabs: Vec<crate::remote::machine_protocol::SharedTab>,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<crate::remote::machine_protocol::SharedLayout, LayoutPutError>,
    > {
        Box::pin(self.0.write_layout(workspace_id, worktree_key, base, tabs))
    }

    fn wait_layout_for<'a>(
        &'a self,
        workspace_id: &'a str,
        worktree_key: Option<&'a str>,
        after_revision: u64,
        timeout: Duration,
    ) -> futures_util::future::BoxFuture<'a, Option<crate::remote::machine_protocol::SharedLayout>>
    {
        Box::pin(
            self.0
                .await_layout(workspace_id, worktree_key, after_revision, &[], timeout),
        )
    }

    fn view_for<'a>(
        &'a self,
        workspace_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Option<crate::remote::machine_protocol::WorkspaceView>>
    {
        self.0.read_view(workspace_id)
    }

    fn put_view<'a>(
        &'a self,
        workspace_id: &'a str,
        base_revision: u64,
        worktree_order: Option<Vec<String>>,
        read: Vec<crate::remote::machine_protocol::PaneMarkRead>,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<crate::remote::machine_protocol::WorkspaceView, ViewPutError>,
    > {
        self.0
            .write_view(workspace_id, base_revision, worktree_order, read)
    }

    fn wait_view_for<'a>(
        &'a self,
        workspace_id: &'a str,
        after_revision: u64,
        timeout: Duration,
    ) -> futures_util::future::BoxFuture<'a, Option<crate::remote::machine_protocol::WorkspaceView>>
    {
        self.0.await_view(workspace_id, after_revision, timeout)
    }

    fn has_legacy_peer_for_session(&self, session_id: &str) -> bool {
        self.0
            .session_router
            .find_legacy_peer_for_session(session_id)
            .is_some()
    }

    fn forward_metadata<'a>(
        &'a self,
        target: crate::remote::machine_protocol::RemoteTerminalTarget,
        status: tokio::sync::watch::Sender<bool>,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(self.0.forward_metadata(target, status))
    }

    fn try_close_legacy_peer_http<'a>(
        &'a self,
        session_id: &'a str,
        token: &'a str,
        body: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Option<Result<(u16, Vec<u8>), String>>> {
        Box::pin(async move {
            let peer = self
                .0
                .session_router
                .find_legacy_peer_for_session(session_id)?;
            let (id, token, body) = (session_id.to_string(), token.to_string(), body.to_vec());
            let remove_panes = serde_json::from_slice::<serde_json::Value>(&body)
                .is_ok_and(|value| value["removePanes"] == true);
            let close = async move {
                let answer = peer.close_machine_http(&id, &token, &body).await?;
                if !remove_panes {
                    return Ok::<_, String>(answer);
                }
                // A predecessor with the closed key list of an older release refuses the flag.
                let answer = if answer.0 == 400 {
                    let mut value: serde_json::Value =
                        serde_json::from_slice(&body).map_err(|_| "INVALID_REQUEST")?;
                    if let Some(fields) = value.as_object_mut() {
                        fields.remove("removePanes");
                    }
                    let bare = serde_json::to_vec(&value).map_err(|_| "INVALID_REQUEST")?;
                    peer.close_machine_http(&id, &token, &bare).await?
                } else {
                    answer
                };
                let gone = serde_json::from_slice::<serde_json::Value>(&answer.1)
                    .is_ok_and(|value| value["error"]["code"] == "SESSION_NOT_FOUND");
                Ok::<_, String>(if gone { (204, Vec::new()) } else { answer })
            };
            let closed = self
                .0
                .pane_records
                .closing(
                    session_id,
                    close,
                    |closed| !matches!(closed, Ok((status, _)) if (200..300).contains(status)),
                )
                .await;
            if remove_panes && matches!(&closed, Ok(Ok((status, _))) if (200..300).contains(status))
            {
                self.0.remove_panes_of(vec![session_id.to_string()]).await;
            }
            Some(match closed {
                Ok(closed) => closed,
                Err(error) => Err(format!("PANE_CLOSE_NOT_SAVED: {error}")),
            })
        })
    }

    fn upgrade_legacy_owner_socket<'a>(
        &'a self,
        ws: axum::extract::ws::WebSocketUpgrade,
        session_id: String,
        query: crate::remote::server::AuthQuery,
        token: String,
        revoked: tokio::sync::watch::Receiver<bool>,
        json_refusal: bool,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<axum::response::Response, (axum::http::StatusCode, String)>,
    > {
        Box::pin(async move {
            let peer = self
                .0
                .session_router
                .find_legacy_peer_for_session(&session_id)
                .ok_or_else(|| crate::remote::server::machine_socket_error("HOST_UNAVAILABLE"))?;
            crate::remote::server::machine_owner_socket::upgrade(
                ws,
                peer,
                session_id,
                query,
                token,
                revoked,
                json_refusal,
            )
            .await
        })
    }
}

impl DaemonSessionService {
    /// Where this daemon records the worktree custody its panes hold, beside its other durable
    /// state.
    pub(crate) fn pane_custody_ledger(&self) -> PathBuf {
        self.remote_sessions_path
            .with_file_name(crate::worktree::custody::PANE_LEDGER_FILE)
    }

    #[cfg(feature = "test-support")]
    pub fn set_test_shell_command(&self, cmd: portable_pty::CommandBuilder) {
        *self.test_shell_command.lock() = Some(cmd);
    }

    /// The workspace's layout document; revision 0 with no tabs before the first publish.
    #[cfg(feature = "test-support")]
    pub fn layout(&self, workspace_id: &str) -> SharedLayout {
        self.layout_for(workspace_id, None)
    }

    /// The document of one worktree bucket; `None` is the workspace-level document.
    /// Heals a read after a failed layout write: leaves of panes closed with `removePanes` go.
    fn without_removed(&self, mut layout: SharedLayout) -> SharedLayout {
        let records = self.pane_continuity.records();
        recovery::remove_leaves(&mut layout.tabs, &|id| {
            records
                .records
                .get(id)
                .is_some_and(|record| record.state == PaneState::Closed && record.remove_panes)
        });
        layout
    }

    pub fn layout_for(&self, workspace_id: &str, worktree_key: Option<&str>) -> SharedLayout {
        let key = layout_key(workspace_id, worktree_key);
        let stored = self.pane_continuity.layouts();
        match stored
            .layouts
            .iter()
            .find(|layout| is_layout_of(layout, &key))
        {
            Some(layout) => {
                touch_layout(&self.layout_recency, key);
                self.without_removed(layout.clone())
            }
            None => SharedLayout::empty_for(workspace_id, worktree_key),
        }
    }

    /// Keeps the document a forwarded workspace's owner answered with, under its revision.
    pub(super) async fn cache_layout(&self, layout: SharedLayout) {
        let key = layout_key(&layout.workspace_id, layout.worktree_key.as_deref());
        let store = Arc::clone(&self.pane_continuity);
        let recency = Arc::clone(&self.layout_recency);
        let metadata = Arc::clone(&self.session_metadata);
        let terminals = Arc::clone(&self.terminal_service);
        let generation = self.layout_generation.clone();
        let written = ferryx_foundation::task::spawn_blocking(move || {
            let written = store.update_layouts_evicting(|file| {
                let position = file
                    .layouts
                    .iter()
                    .position(|stored| is_layout_of(stored, &key));
                if position.is_some_and(|index| file.layouts[index] == layout) {
                    touch_layout(&recency, key.clone());
                    return Ok::<_, std::convert::Infallible>(((false, None), None));
                }
                let eviction =
                    eviction_for(file, position, &store, &recency, &metadata, &terminals);
                let evicted = store_as_is(file, position, layout, eviction, &recency);
                touch_layout(&recency, key.clone());
                Ok(((true, evicted.clone()), evicted))
            });
            if matches!(written, Ok(Ok((true, _)))) {
                bump_layout_generation(&generation);
            }
            written
        })
        .await;
        match written {
            Ok(Ok(Ok((_, Some((workspace_id, Some(worktree_key))))))) => {
                self.ssh_documents
                    .lock()
                    .forget_worktree(&workspace_id, &worktree_key);
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(%error, "Could not keep a forwarded layout"),
            Err(error) => tracing::error!(%error, "The forwarded layout write task failed"),
        }
    }

    /// Stores `tabs` as revision `base_revision + 1` of the workspace-level document. A caller
    /// whose base is stale, or of another start of the document, receives the stored document instead, so it can rebase without a
    /// second read.
    #[cfg(feature = "test-support")]
    pub async fn put_layout(
        &self,
        workspace_id: &str,
        base_revision: u64,
        tabs: Vec<SharedTab>,
    ) -> Result<SharedLayout, LayoutPutError> {
        self.put_layout_for(workspace_id, None, base_revision, tabs)
            .await
    }

    /// The same compare-and-set on one worktree bucket. Buckets are independent: a write to
    /// `wt:feature-a` never advances the revision `main` reads. The new revision is on disk
    /// before it is served or returned.
    pub async fn put_layout_for(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        base: impl Into<LayoutBase>,
        tabs: Vec<SharedTab>,
    ) -> Result<SharedLayout, LayoutPutError> {
        let base = base.into();
        // A late open may rewrite the layouts, so the client sends its edit again afterwards.
        if self.recovery_unopened() {
            return Err(LayoutPutError::Unavailable);
        }
        if !self.takes_layouts_of(workspace_id).await {
            return Err(LayoutPutError::Unavailable);
        }
        let key = self.document_of(workspace_id, worktree_key).await;
        let named_as = |layout: SharedLayout| SharedLayout {
            worktree_key: worktree_key.map(str::to_owned),
            ..layout
        };
        let store = Arc::clone(&self.pane_continuity);
        let recency = Arc::clone(&self.layout_recency);
        let removed = Arc::clone(&self.removed_panes);
        let intents_path = self.close_intents_path();
        let metadata = Arc::clone(&self.session_metadata);
        let terminals = Arc::clone(&self.terminal_service);
        let generation = self.layout_generation.clone();
        let mut tabs = drop_retired_shared_panes(tabs);
        let service = self.owned();
        // The waiters are woken from the writing task, so a caller that goes away cannot leave a
        // saved revision unannounced.
        let written = ferryx_foundation::task::spawn_blocking(move || {
            // A window that was away can still show a pane whose end is on record.
            let ended = service.finally_ended(pane_sessions(&tabs).into_iter());
            drop(service);
            let written = store.update_layouts_evicting(|file| {
                let position = file
                    .layouts
                    .iter()
                    .position(|layout| is_layout_of(layout, &key));
                let current = match position {
                    Some(index) => {
                        touch_layout(&recency, key.clone());
                        file.layouts[index].clone()
                    }
                    None => SharedLayout::empty_for(&key.0, key.1.as_deref()),
                };
                if !base.is(&current) || is_refused(file, &key.0) {
                    return Err(current);
                }
                // A client that has not seen a recovery still names the replaced ids.
                let records = store.records();
                recovery::name_current_ids(&mut tabs, &records.records);
                match super::paired_close::load(&intents_path) {
                    Ok(intents) => {
                        super::paired_close::restore_hidden(&mut tabs, &current.tabs, &intents)
                    }
                    Err(error) => tracing::warn!(%error, "Could not read the pending closes"),
                }
                keep_names(&mut tabs, &current.tabs);
                let removed = removed.lock();
                recovery::remove_leaves(&mut tabs, &|session_id| {
                    removed.iter().any(|id| id == session_id)
                        || records
                            .records
                            .get(session_id)
                            .is_some_and(|record| record.remove_panes)
                });
                drop(removed);
                // The document that shows how a pane ended keeps it; another does not get it back.
                let shown = pane_sessions(&current.tabs);
                recovery::remove_leaves(&mut tabs, &|session_id| {
                    ended.contains(session_id) && !shown.contains(session_id)
                });
                placement::keep_one_place(file, &key, &current.tabs, &mut tabs, &records.records);
                let next = SharedLayout {
                    workspace_id: key.0.clone(),
                    worktree_key: key.1.clone(),
                    revision: current.revision.saturating_add(1),
                    start_id: match position {
                        Some(_) => current.start_id,
                        None => Some(new_layout_start()),
                    },
                    tabs,
                };
                let eviction =
                    eviction_for(file, position, &store, &recency, &metadata, &terminals);
                let evicted = store_bucket(file, position, next.clone(), eviction, &recency);
                touch_layout(&recency, key.clone());
                Ok((next, evicted))
            });
            if matches!(written, Ok(Ok(_))) {
                bump_layout_generation(&generation);
            }
            written
        })
        .await;
        match written {
            Ok(Ok(Ok(layout))) => {
                let stored = layout_key(&layout.workspace_id, layout.worktree_key.as_deref());
                if !self.pane_continuity.layouts().unlisted.contains(&stored) {
                    self.pane_records.mark_named(&layout).await;
                }
                self.take_rest(&stored).await;
                Ok(named_as(layout))
            }
            Ok(Ok(Err(_))) if is_refused(&self.pane_continuity.layouts(), workspace_id) => {
                Err(LayoutPutError::Unavailable)
            }
            Ok(Ok(Err(current))) => Err(LayoutPutError::Conflict(named_as(current))),
            Ok(Err(error)) => {
                tracing::warn!(%error, workspace_id, "Could not save a shared layout");
                Err(LayoutPutError::Unavailable)
            }
            Err(error) => {
                tracing::error!(%error, workspace_id, "The shared layout write task failed");
                Err(LayoutPutError::Unavailable)
            }
        }
    }

    /// Removes every leaf naming one of `session_ids` from every layout document, raising each
    /// changed revision. Call it only after the close of those sessions succeeded.
    /// `false` when the leaves are not written yet; a retry is then running.
    pub async fn remove_panes_of(&self, session_ids: Vec<String>) -> bool {
        {
            let mut removed = self.removed_panes.lock();
            removed.extend(session_ids.iter().cloned());
            // Only panes without a record depend on this list; the oldest ones are forgotten.
            let excess = removed.len().saturating_sub(MAX_ENDED_RECORDS);
            removed.drain(..excess);
        }
        self.pane_records
            .mark_remove_panes(session_ids.clone())
            .await;
        let store = Arc::clone(&self.pane_continuity);
        let generation = self.layout_generation.clone();
        if write_pane_removal(&store, &generation, &session_ids).await {
            return true;
        }
        // The session has ended: its leaves must still go once the layouts can be written.
        ferryx_foundation::task::spawn(async move {
            let mut delay = Duration::from_millis(100);
            loop {
                tokio::time::sleep(delay).await;
                // Writes closed by a handover reopen only if it fails.
                store.writes_open().await;
                if write_pane_removal(&store, &generation, &session_ids).await {
                    break;
                }
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        });
        false
    }

    /// Answers at once when the stored revision is already past `after_revision`, else parks
    /// until a write lands or `timeout` elapses and answers with whatever is stored.
    #[cfg(feature = "test-support")]
    pub async fn wait_layout(
        &self,
        workspace_id: &str,
        after_revision: u64,
        timeout: Duration,
    ) -> SharedLayout {
        self.wait_layout_for(workspace_id, None, after_revision, timeout)
            .await
    }

    /// The same long-poll on one worktree bucket.
    pub async fn wait_layout_for(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        after_revision: u64,
        timeout: Duration,
    ) -> SharedLayout {
        // A document that is dropped and begun again can be back at the same revision by the next read.
        let start_id = self.layout_for(workspace_id, worktree_key).start_id;
        crate::daemon::pane_continuity::store::wait_while_held(
            self.layout_generation.subscribe(),
            timeout,
            || self.layout_for(workspace_id, worktree_key),
            |layout| layout.revision == after_revision && layout.start_id == start_id,
        )
        .await
    }

    /// Forgets every document of a workspace, all worktree buckets included, when that workspace
    /// is unregistered. Waiters parked on any of them wake and read revision 0 again. A daemon
    /// that handed its files to a successor has nothing to forget.
    pub async fn forget_layout(&self, workspace_id: &str) -> Result<(), String> {
        let store = Arc::clone(&self.pane_continuity);
        let recency = Arc::clone(&self.layout_recency);
        let generation = self.layout_generation.clone();
        let workspace = workspace_id.to_owned();
        let forgotten = ferryx_foundation::task::spawn_blocking(move || {
            let forgotten = store.update_layouts_blocking(|file| {
                let before = file.layouts.len();
                file.layouts
                    .retain(|layout| layout.workspace_id != workspace);
                file.unlisted.retain(|key| key.0 != workspace);
                file.evicted.retain(|it| it.document.0 != workspace);
                Ok::<_, std::convert::Infallible>(before != file.layouts.len())
            });
            if matches!(forgotten, Ok(Ok(true))) {
                recency.lock().retain(|key, _| key.0 != workspace);
                bump_layout_generation(&generation);
            }
            forgotten
        })
        .await;
        self.ssh_documents.lock().forget_workspace(workspace_id);
        self.digests.lock().retain(|key, _| key.0 != workspace_id);
        match forgotten {
            Ok(Ok(_)) | Ok(Err(PaneStoreError::HandedOver)) => Ok(()),
            Ok(Err(error)) => {
                tracing::warn!(%error, workspace_id, "Could not forget the shared layouts");
                Err(format!("MACHINE_SERVICE_UNAVAILABLE: {error}"))
            }
            Err(error) => Err(format!("MACHINE_SERVICE_UNAVAILABLE: {error}")),
        }
    }

    fn is_removed(&self, workspace_id: &str) -> bool {
        self.pane_continuity
            .layouts()
            .removed
            .contains(workspace_id)
    }

    /// Keeps a window that still lists a project from writing its layouts again, which it does when
    /// it reads that they are gone. Call it once the catalog dropped the project.
    async fn refuse_layouts_of(&self, workspace_id: &str) {
        let workspace = workspace_id.to_owned();
        let refused = self
            .pane_continuity
            .update_layouts(move |file| {
                file.removed.insert(workspace);
                Ok::<_, std::convert::Infallible>(())
            })
            .await;
        if let Err(error) = refused {
            tracing::warn!(%error, workspace_id, "A removed project may get layouts again");
        }
    }

    /// Whether the layouts of a project may be written: not after its removal, until it is added again.
    pub(super) async fn takes_layouts_of(&self, workspace_id: &str) -> bool {
        if !self.is_removed(workspace_id) {
            return true;
        }
        if !self.is_added(workspace_id).await {
            return false;
        }
        // The list of SSH projects drops one only after its removal here, so the mark has to outlast
        // a write in between. It refuses nothing while the project is in that list.
        if crate::ssh::projects::is_remote(workspace_id) {
            return true;
        }
        let workspace = workspace_id.to_owned();
        let taken = self
            .pane_continuity
            .update_layouts(move |file| {
                file.removed.remove(&workspace);
                Ok::<_, std::convert::Infallible>(())
            })
            .await;
        taken.is_ok()
    }

    /// Whether the project is one of this machine, or in its list of SSH projects.
    async fn is_added(&self, workspace_id: &str) -> bool {
        let (workspaces, ssh_store) = (
            Arc::clone(&self.workspace_service),
            self.ssh_store_path.clone(),
        );
        let workspace = workspace_id.to_owned();
        let is_back = ferryx_foundation::task::spawn_blocking(move || {
            if crate::ssh::projects::is_remote(&workspace) {
                return crate::ssh::projects::resolve(&ssh_store, &workspace).is_ok();
            }
            let catalog = workspaces.catalog();
            catalog.is_ok_and(|catalog| placement::project_root(&catalog, &workspace).is_some())
        });
        is_back.await.unwrap_or_else(|error| {
            tracing::error!(%error, workspace_id, "Looking for a removed project failed");
            false
        })
    }

    /// Records on disk that a project is being removed, before the catalog drops it.
    pub async fn record_removal(&self, workspace_id: &str) -> Result<(), String> {
        let workspace = workspace_id.to_owned();
        let recorded = self
            .pane_continuity
            .update_layouts(move |file| {
                file.removals.insert(workspace);
                Ok::<_, std::convert::Infallible>(())
            })
            .await;
        match recorded {
            Ok(Ok(())) | Err(PaneStoreError::HandedOver) => Ok(()),
            Err(error) => {
                tracing::warn!(%error, workspace_id, "Could not record a project removal");
                Err(format!(
                    "The project removal could not be recorded: {error}"
                ))
            }
        }
    }

    /// Drops the records of removals that have nothing left to do.
    async fn clear_removals(
        &self,
        workspace_ids: std::collections::BTreeSet<String>,
    ) -> Result<(), String> {
        let cleared = self
            .pane_continuity
            .update_layouts(move |file| {
                file.removals.retain(|id| !workspace_ids.contains(id));
                Ok::<_, std::convert::Infallible>(())
            })
            .await;
        match cleared {
            Ok(Ok(())) | Err(PaneStoreError::HandedOver) => Ok(()),
            Err(error) => Err(format!(
                "The records of the project removal could not be cleared: {error}"
            )),
        }
    }

    /// The recorded removals whose project the catalog still holds, and those it no longer does.
    pub(crate) async fn recorded_removals(
        &self,
    ) -> Result<
        (
            std::collections::BTreeSet<String>,
            std::collections::BTreeSet<String>,
        ),
        String,
    > {
        let recorded = self.pane_continuity.layouts().removals.clone();
        if recorded.is_empty() {
            return Ok(Default::default());
        }
        let workspaces = Arc::clone(&self.workspace_service);
        ferryx_foundation::task::spawn_blocking(move || {
            let catalog = workspaces.catalog()?;
            let held = |id: &String| {
                catalog.workspaces.contains_key(id)
                    || catalog
                        .desktop_local_projects
                        .iter()
                        .flatten()
                        .any(|project| &project.workspace_id == id)
            };
            Ok::<(std::collections::BTreeSet<_>, std::collections::BTreeSet<_>), String>(
                recorded.into_iter().partition(held),
            )
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string()))
    }

    /// Finishes the removals that were cut off: forgets the layouts and closes the panes of a
    /// recorded project the catalog no longer holds, then drops its record. The record of a
    /// project the catalog still holds is dropped alone. Returns the removals that could not be
    /// finished, all of them while the catalog is unreadable; their records stay.
    ///
    /// The closes can take long, so they do not hold `spawn_lock`: until the record is gone the
    /// project cannot be added, so nothing can start in it.
    pub async fn finish_recorded_removals(&self) -> std::collections::BTreeSet<String> {
        if self.pane_continuity.layouts().removals.is_empty() {
            return Default::default();
        }
        let _finishing = self.recovery.finishing_removals.lock().await;
        let gone = {
            // A removal in progress holds this until its own record is gone.
            let _spawn_guard = Arc::clone(&self.spawn_lock).lock_owned().await;
            match self.recorded_removals().await {
                Ok((held, gone)) => {
                    if !held.is_empty() {
                        if let Err(error) = self.clear_removals(held).await {
                            tracing::warn!(%error, "Could not drop the records of undone project removals");
                        }
                    }
                    gone
                }
                Err(error) => {
                    tracing::warn!(%error, "Could not finish the recorded project removals");
                    return self.pane_continuity.layouts().removals.clone();
                }
            }
        };
        let mut pending = std::collections::BTreeSet::new();
        for workspace_id in gone {
            if let Err(error) = self.finish_removal(&workspace_id).await {
                tracing::warn!(%error, workspace_id, "Could not finish a project removal");
                pending.insert(workspace_id);
            } else if !self
                .pane_continuity
                .layouts()
                .removals
                .contains(&workspace_id)
            {
                // A sync left the project out until now.
                let _ = self.remote_event_tx.send(DaemonRemoteEvent {
                    event: "desktop_local_projects_resync".into(),
                    payload: serde_json::Value::Null,
                });
            }
        }
        pending
    }

    async fn finish_removal(&self, workspace_id: &str) -> Result<(), String> {
        self.refuse_layouts_of(workspace_id).await;
        self.forget_workspace_panes(workspace_id).await?;
        self.pane_records
            .close_exited_of(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        self.clear_removals([workspace_id.to_owned()].into()).await
    }

    /// Takes over the desktop's project list. A project whose removal is still pending is left out:
    /// listed, it would count as present and its removal as undone, which would bring its panes
    /// back. The removal is finished in the background, and the desktop is then asked to send its
    /// list again; it is not kept waiting, since its other requests share the connection.
    pub async fn sync_desktop_local_projects(
        &self,
        mut projects: Vec<crate::remote::workspace_catalog::DesktopLocalProject>,
    ) -> Result<(), String> {
        let _listing = self.recovery.project_list.lock().await;
        let (_, pending) = self.recorded_removals().await?;
        projects.retain(|project| !pending.contains(&project.workspace_id));
        if !pending.is_empty() && self.recovery.finishing_removals.try_lock().is_ok() {
            let service = self.owned();
            ferryx_foundation::task::spawn(async move {
                service.finish_recorded_removals().await;
            });
        }
        // A window sends what it lists at each focus, and may not have heard of a removal. Adding a
        // project registers it first.
        let mut listed = Vec::with_capacity(projects.len());
        for project in projects {
            if self.takes_layouts_of(&project.workspace_id).await {
                listed.push(project);
            }
        }
        let service = Arc::clone(&self.workspace_service);
        ferryx_foundation::blocking::run_blocking(move || {
            service
                .sync_desktop_local_projects(listed)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| error.to_string())
    }

    /// Whether an earlier removal of the workspace is unfinished and cannot be finished now.
    /// Adding the project again would bring back the panes that removal still has to close.
    pub async fn removal_pending(&self, workspace_id: &str) -> bool {
        self.pane_continuity
            .layouts()
            .removals
            .contains(workspace_id)
            && self.finish_recorded_removals().await.contains(workspace_id)
    }

    pub fn agent_state_hub(&self) -> Arc<AgentStateHub> {
        Arc::clone(&self.agent_states)
    }

    pub fn install_agent_watch(&self, hub: Arc<crate::daemon::agent_observer::AgentObserverHub>) {
        let metadata = Arc::clone(&self.session_metadata);
        hub.set_workspace_lookup(Arc::new(move |session_id: &str| {
            metadata
                .read()
                .get(session_id)
                .map(|meta| meta.workspace_id.clone())
        }));
        *self.agent_watch.lock() = Some(Arc::clone(&hub));
        hub.watch_live();
    }

    pub(crate) fn watch_agent_session(&self, session_id: &str) {
        if let Some(hub) = self.agent_watch.lock().clone() {
            hub.watch(session_id);
        }
    }

    pub(crate) fn unwatch_agent_session(&self, session_id: &str) {
        if let Some(hub) = self.agent_watch.lock().clone() {
            hub.unwatch(session_id);
        }
    }

    pub(crate) fn set_session_removed_sink(&self, sink: crate::agent_control::events::RemovalSink) {
        *self.session_removed_sink.lock() = Some(sink);
    }

    pub(super) fn session_removed(&self, session_id: &str) {
        if let Some(hub) = self.agent_watch.lock().clone() {
            hub.unwatch(session_id);
        }
        let sink = self.session_removed_sink.lock().clone();
        if let Some(sink) = sink {
            sink(session_id);
        }
    }

    pub(crate) fn admission_time_unix_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    pub(crate) async fn split_status(
        &self,
        request_id: &str,
        origin_epoch: u64,
        current_epoch: u64,
        expires_at_unix_ms: u64,
    ) -> Result<crate::daemon::protocol::SplitOperationResult, ferryx_foundation::ipc_error::IpcError>
    {
        let root = self.split_root();
        let key = Self::split_key(request_id, origin_epoch);
        let now = self.admission_time_unix_ms();
        let operation = ferryx_foundation::blocking::run_blocking(move || {
            use crate::daemon::protocol::{SplitOperationResult as R, SplitUnknownReason};
            let cancellations = super::split_journal::SplitJournal::open(&root.join("cancelled"))
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            if cancellations
                .load(&key)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                .is_some()
            {
                return Ok(R::Cancelled);
            }
            let mut reserved = false;
            if root.exists() {
                for scope in
                    fs::read_dir(&root).map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                {
                    let scope = scope.map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                    if !scope
                        .file_type()
                        .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                        .is_dir()
                    {
                        continue;
                    }
                    let journal = super::split_journal::SplitJournal::open(&scope.path())
                        .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                    if let Some(record) = journal
                        .load(&key)
                        .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                    {
                        reserved = true;
                        if let Some(outcome) = record.outcome {
                            return Ok(outcome);
                        }
                    }
                }
            }
            if reserved {
                return Ok(R::Unknown {
                    reason: SplitUnknownReason::PublicationUncertain,
                });
            }
            if origin_epoch != current_epoch {
                return Ok(R::Unknown {
                    reason: SplitUnknownReason::EpochChanged,
                });
            }
            Ok(R::Absent {
                can_create: expires_at_unix_ms > now,
            })
        })
        .await?;
        if let crate::daemon::protocol::SplitOperationResult::Created {
            session_id,
            session: recorded,
            ownership,
            ..
        } = &operation
        {
            match self.handle_describe_session(session_id) {
                DaemonResponse::DescribeSessionOk { session, .. }
                    if recorded.incarnation.is_some()
                        && recorded.incarnation == session.incarnation
                        && recorded.workspace_id == session.workspace_id
                        && recorded.worktree == session.worktree =>
                {
                    let rebound = crate::daemon::protocol::SplitOperationResult::Created {
                        session_id: session_id.clone(),
                        daemon_epoch: current_epoch,
                        session: Box::new(session),
                        ownership: *ownership,
                    };
                    let root = self.split_root();
                    let key = Self::split_key(request_id, origin_epoch);
                    let outcome = rebound.clone();
                    let cancelled = ferryx_foundation::blocking::run_blocking(move || {
                        let cancellations =
                            super::split_journal::SplitJournal::open(&root.join("cancelled"))
                                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                        if cancellations
                            .load(&key)
                            .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                            .is_some()
                        {
                            return Ok(true);
                        }
                        for scope in fs::read_dir(root)
                            .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                        {
                            let scope =
                                scope.map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                            if !scope
                                .file_type()
                                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                                .is_dir()
                            {
                                continue;
                            }
                            let journal =
                                super::split_journal::SplitJournal::open(&scope.path())
                                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                            if let Some(mut record) = journal
                                .load(&key)
                                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                            {
                                record.outcome = Some(outcome.clone());
                                journal
                                    .upsert(&record)
                                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                            }
                        }
                        Ok(false)
                    })
                    .await?;
                    if cancelled {
                        return Ok(crate::daemon::protocol::SplitOperationResult::Cancelled);
                    }
                    return Ok(rebound);
                }
                _ => {
                    return Ok(crate::daemon::protocol::SplitOperationResult::Unknown {
                        reason: crate::daemon::protocol::SplitUnknownReason::PublicationUncertain,
                    })
                }
            }
        }
        Ok(operation)
    }

    pub fn split_root(&self) -> PathBuf {
        self.remote_sessions_path
            .with_file_name("local-split-operations")
    }

    pub fn split_key(request: &str, epoch: u64) -> String {
        use sha2::{Digest, Sha256};
        format!("{epoch}-{:x}", Sha256::digest(request.as_bytes()))
    }

    fn split_workspace_dir(&self, workspace: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        self.split_root()
            .join(format!("{:x}", Sha256::digest(workspace.as_bytes())))
    }

    pub async fn create_split(
        &self,
        request_id: &str,
        workspace: &str,
        options: SpawnOptions,
        envelope: crate::daemon::protocol::LocalSplitEnvelope,
        current_epoch: u64,
    ) -> Result<crate::daemon::protocol::SplitOperationResult, ferryx_foundation::ipc_error::IpcError>
    {
        let SpawnOptions {
            worktree,
            cwd,
            cols,
            rows,
            shell,
        } = options;
        use crate::daemon::protocol::{SplitOperationResult as R, SplitUnknownReason};
        if envelope.origin_epoch != current_epoch {
            return Ok(R::Unknown {
                reason: SplitUnknownReason::EpochChanged,
            });
        }
        if crate::ssh::projects::is_remote(workspace) {
            return Err(ferryx_foundation::ipc_error::IpcError::internal(
                "Local split cannot target an SSH workspace",
            ));
        }
        let gate = self.split_admission.gate(workspace);
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(
                envelope
                    .remaining_ms
                    .min(crate::daemon::protocol::STAGE_CREATE_OR_STATUS_MAX_MS),
            );
        let _guard = tokio::time::timeout_at(deadline, gate.lock())
            .await
            .map_err(|_| {
                ferryx_foundation::ipc_error::IpcError::internal(
                    "Local split admission budget exhausted",
                )
            })?;
        let fingerprint = serde_json::to_string(&(workspace, &worktree, &cwd, cols, rows, &shell))
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
        let request_directory = self.split_root().join("requests");
        let request_key = Self::split_key(request_id, current_epoch);
        let expected_fingerprint = fingerprint.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            let journal = super::split_journal::SplitJournal::open(&request_directory)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            if let Some(previous) = journal
                .load(&request_key)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
            {
                if previous.fingerprint != expected_fingerprint {
                    return Err(
                        ferryx_foundation::ipc_error::IpcError::spawn_request_conflict(
                            "Split request identity was reused with different parameters",
                        ),
                    );
                }
            }
            Ok(())
        })
        .await?;
        let previous = self
            .split_status(
                request_id,
                envelope.origin_epoch,
                current_epoch,
                envelope.expires_at_unix_ms,
            )
            .await?;
        if !matches!(previous, R::Absent { can_create: true }) {
            return Ok(previous);
        }
        if deadline <= tokio::time::Instant::now() {
            return Err(ferryx_foundation::ipc_error::IpcError::internal(
                "Local split create budget exhausted",
            ));
        }
        let directory = self.split_workspace_dir(workspace);
        let key = Self::split_key(request_id, current_epoch);
        let mut entry = super::split_journal::SplitJournalEntry {
            request_id: key.clone(),
            fingerprint,
            expires_at_unix_ms: envelope.expires_at_unix_ms,
            session_id: None,
            cancel_requested: false,
            tombstone: false,
            outcome: None,
        };
        let begin_dir = self.split_root().join("requests");
        let begin_entry = entry.clone();
        let reserved = ferryx_foundation::blocking::run_blocking(move || {
            super::split_journal::SplitJournal::open(&begin_dir)
                .and_then(|journal| journal.begin(&begin_entry))
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await?;
        if !reserved {
            return self
                .split_status(
                    request_id,
                    current_epoch,
                    current_epoch,
                    envelope.expires_at_unix_ms,
                )
                .await;
        }
        let workspace_directory = directory.clone();
        let workspace_entry = entry.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            super::split_journal::SplitJournal::open(&workspace_directory)
                .and_then(|journal| journal.upsert(&workspace_entry))
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await?;
        let result = LOCAL_SPLIT_SPAWN
            .scope(
                deadline,
                self.handle_spawn(
                    request_id,
                    workspace,
                    crate::daemon::session_service::SpawnOptions {
                        worktree,
                        cwd,
                        cols,
                        rows,
                        shell,
                    },
                    None,
                ),
            )
            .await;
        entry.outcome = Some(match result {
            Ok(session_id) => {
                entry.session_id = Some(session_id.clone());
                match self.handle_describe_session(&session_id) {
                    DaemonResponse::DescribeSessionOk { session, .. } => R::Created {
                        session_id,
                        daemon_epoch: current_epoch,
                        session: Box::new(session),
                        ownership: crate::daemon::protocol::SplitOwnership::Created,
                    },
                    _ => R::Unknown {
                        reason: SplitUnknownReason::PublicationUncertain,
                    },
                }
            }
            Err(error) => {
                tracing::warn!(%error, "Split creation requires authoritative reconciliation");
                R::Unknown {
                    reason: SplitUnknownReason::PublicationUncertain,
                }
            }
        });
        let cancellation_root = self.split_root().join("cancelled");
        let request_root = self.split_root().join("requests");
        let publish = entry.clone();
        let cancelled = ferryx_foundation::blocking::run_blocking(move || {
            let journal = super::split_journal::SplitJournal::open(&directory)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            journal
                .upsert(&publish)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            super::split_journal::SplitJournal::open(&request_root)
                .and_then(|journal| journal.upsert(&publish))
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            let cancelled = super::split_journal::SplitJournal::open(&cancellation_root)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                .load(&key)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                .is_some();
            Ok(cancelled)
        })
        .await?;
        if cancelled {
            return self
                .cancel_split(request_id, current_epoch, current_epoch)
                .await;
        }
        entry.outcome.ok_or_else(|| {
            ferryx_foundation::ipc_error::IpcError::internal("Split outcome missing")
        })
    }

    pub(crate) async fn cancel_split(
        &self,
        request_id: &str,
        origin_epoch: u64,
        current_epoch: u64,
    ) -> Result<crate::daemon::protocol::SplitOperationResult, ferryx_foundation::ipc_error::IpcError>
    {
        if origin_epoch != current_epoch {
            let status = self
                .split_status(request_id, origin_epoch, current_epoch, 0)
                .await?;
            if !matches!(
                status,
                crate::daemon::protocol::SplitOperationResult::Created { .. }
                    | crate::daemon::protocol::SplitOperationResult::Cancelled
            ) {
                return Ok(status);
            }
        }
        let root = self.split_root();
        let key = Self::split_key(request_id, origin_epoch);
        // Publish intent first, including cancel-before-create. Creation checks this
        // fence again after publication and closes only its own returned child.
        let owned = ferryx_foundation::blocking::run_blocking(move || {
            let cancellations = super::split_journal::SplitJournal::open(&root.join("cancelled"))
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            cancellations
                .tombstone(&key, "")
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            let mut owned = Vec::new();
            for scope in
                fs::read_dir(root).map_err(ferryx_foundation::ipc_error::IpcError::internal)?
            {
                let scope = scope.map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                if !scope
                    .file_type()
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                    .is_dir()
                {
                    continue;
                }
                let journal = super::split_journal::SplitJournal::open(&scope.path())
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                if let Some(record) = journal
                    .load(&key)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                {
                    if let Some(session) = record.session_id {
                        owned.push(session);
                    }
                    journal
                        .tombstone(&key, &record.fingerprint)
                        .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                }
            }
            Ok(owned)
        })
        .await?;
        let mut owned = owned;
        owned.sort_unstable();
        owned.dedup();
        for session_id in owned {
            if self
                .session_metadata
                .read()
                .get(&session_id)
                .is_some_and(|meta| meta.client_request_id == request_id)
            {
                self.handle_close(&session_id)
                    .await
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            }
        }
        Ok(crate::daemon::protocol::SplitOperationResult::Cancelled)
    }

    pub(crate) fn subscribe_agent_states(
        &self,
        session_id: &str,
    ) -> crate::daemon::agent_state::AgentStateSubscription {
        self.agent_states.subscribe(session_id)
    }

    #[cfg(feature = "test-support")]
    pub fn publish_agent_state_for_test(&self, state: crate::daemon::agent_state::AgentState) {
        self.agent_states.publish_canonical(state);
    }

    pub fn ensure_agent_sink(&self) {
        // Bind, then unsize: `Arc::clone` cannot coerce through `&Arc<_>` at the call site.
        let sink: Arc<dyn crate::terminal::remote::AgentStateSink> = self.agent_states.clone();
        self.terminal_service.remote().set_agent_sink(sink.clone());
        self.terminal_service.set_paired_agent_sink(sink);
    }

    pub(in crate::daemon) fn launch_profile_store(
        &self,
    ) -> crate::daemon::launch_profiles::LaunchProfileStore {
        crate::daemon::launch_profiles::LaunchProfileStore::beside(&self.remote_sessions_path)
    }

    /// A role pane this daemon closes is never resumed: its record goes before its process is
    /// ended, so neither a crash in between nor the exit's own cleanup can make it look killed.
    async fn forget_role_pane_before_close(&self, session_id: &str) {
        let role = self
            .session_metadata
            .read()
            .get(session_id)
            .and_then(|meta| meta.launch_profile.as_ref())
            .is_some_and(|stored| crate::daemon::role_panes::is_role(stored.profile.role));
        if !role {
            return;
        }
        let panes = self.role_panes();
        let id = session_id.to_owned();
        if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
            panes.ended(&id);
            Ok(())
        })
        .await
        {
            tracing::warn!(%error, session_id, "a closed role pane's record was not removed");
        }
    }

    pub(in crate::daemon) fn role_panes(&self) -> crate::daemon::role_panes::RolePanes {
        crate::daemon::role_panes::RolePanes::beside(&self.remote_sessions_path)
    }

    /// The daemon start, after its sessions were restored or handed over: holds the role panes an
    /// earlier run left until the hub resumes them (`role_panes`).
    pub async fn hold_role_panes_for_resume(self: &Arc<Self>) {
        let service = Arc::downgrade(self);
        let running: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |session_id| {
            service.upgrade().is_some_and(|service| {
                service.session_is_live(session_id)
                    || service
                        .session_router
                        .find_legacy_peer_for_session(session_id)
                        .is_some()
            })
        });
        let panes = self.role_panes();
        let report = panes.boot(|session_id| running(session_id)).await;
        panes.hold_until_resumed(&report, running);
    }

    /// Stops role spawns and closes every running role pane (`MachineDaemonBackend::
    /// stop_role_panes`). A pane handed to a successor is not this daemon's to close, and an agent
    /// job's pane is this computer's whatever the lease does.
    pub async fn stop_role_panes(&self) -> Vec<(String, String)> {
        crate::daemon::role_panes::pause_role_spawns();
        let panes: Vec<String> = self
            .session_metadata
            .read()
            .iter()
            .filter(|(_, meta)| {
                meta.launch_profile.as_ref().is_some_and(|stored| {
                    crate::daemon::role_panes::is_role(stored.profile.role)
                        && stored.profile.role != ferryx_agent_control_proto::LaunchRole::Job
                })
            })
            .map(|(session_id, _)| session_id.clone())
            .filter(|session_id| self.session_is_live(session_id))
            .collect();
        let mut unstopped = Vec::new();
        for session_id in panes {
            let pid = self
                .terminal_service
                .get_session(&session_id)
                .and_then(|session| session.pid());
            let process = match pid {
                Some(pid) => Some((
                    pid,
                    ferryx_foundation::blocking::run_blocking(move || {
                        Ok(ferryx_foundation::util::process_start_time(pid))
                    })
                    .await,
                )),
                None => None,
            };
            if let Err(error) = self.handle_close(&session_id).await {
                unstopped.push((session_id, error.to_string()));
                continue;
            }
            let Some((pid, started)) = process else {
                continue;
            };
            let started = match started {
                Ok(started) => started,
                Err(error) => {
                    unstopped.push((
                        session_id,
                        format!("whether its process ended cannot be told: {error}"),
                    ));
                    continue;
                }
            };
            if !crate::daemon::role_panes::process_ends_within(
                pid,
                started,
                crate::daemon::role_panes::STOP_WAIT,
            )
            .await
            {
                unstopped.push((session_id, "its process still runs after the close".into()));
            }
        }
        unstopped
    }

    /// An adopted pane has no spawn task of this daemon to clean up after it: removes its launch
    /// profile files once `ended` closes, which its output pump does when the child is gone.
    pub fn watch_adopted_launch_profile(
        &self,
        session_id: String,
        mut ended: tokio::sync::watch::Receiver<()>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let pty = self.terminal_service.get_session(&session_id)?;
        self.session_metadata
            .read()
            .get(&session_id)?
            .launch_profile
            .as_ref()?;
        let store = self.launch_profile_store();
        let metadata = Arc::clone(&self.session_metadata);
        let states = Arc::clone(&self.agent_states);
        Some(ferryx_foundation::task::spawn(async move {
            // The sender only ever closes; a change is never published.
            while ended.changed().await.is_ok() {}
            if pty.is_relinquished() {
                return;
            }
            let stored = metadata
                .write()
                .get_mut(&session_id)
                .and_then(|meta| meta.launch_profile.take());
            let Some(stored) = stored else {
                return;
            };
            let last_state = states.retained_state(&session_id);
            // An adopted pane's status is read when this daemon parents it, and not otherwise.
            let exit = crate::daemon::role_panes::PaneExit::from_status(
                match pty.state() {
                    PtySessionState::Exited { code } => code,
                    _ => None,
                },
                pty.exit_signal().as_deref(),
            );
            let removed = ferryx_foundation::task::spawn_blocking(move || {
                store.end_pane(&session_id, &stored, last_state.as_ref(), Some(exit))
            });
            if let Err(error) = removed.await {
                tracing::warn!(%error, "Launch profile cleanup failed");
            }
        }))
    }

    /// Keeps the launch profile of every conversation a profiled pane reports.
    pub fn watch_launch_profiles(&self) {
        self.launch_profile_store().watch_conversations(
            &self.launch_profiles_watched,
            Arc::clone(&self.agent_states),
            Arc::clone(&self.session_metadata),
        );
    }

    /// The profile a local spawn runs with (requested, or its conversation's), translated and
    /// written to its files.
    async fn prepare_launch_profile(
        &self,
        startup: Option<&TerminalStartup>,
        inherits_vault_off: bool,
    ) -> Result<Option<crate::daemon::launch_profiles::PreparedLaunch>, SpawnError> {
        use crate::daemon::launch_profiles::{refused, requested_profile, startup_agent_id};
        // The hub's own variables (its guard, its agent's memory and account) come only from the
        // hub this daemon runs: no other caller may point a pane at them.
        if requested_profile(startup).is_some_and(|profile| !profile.hub_env.is_empty())
            && !crate::daemon::role_panes::is_this_daemon_caller()
        {
            return Err(SpawnError::Structured(refused(
                "the hub's pane variables come only from this computer's hub".into(),
            )));
        }
        let store = self.launch_profile_store();
        let agent = startup_agent_id(startup);
        #[cfg(feature = "test-support")]
        let override_record = self.launch_capability_override.lock().clone();
        #[cfg(not(feature = "test-support"))]
        let override_record = None;
        let startup = startup.cloned();
        let prepared = ferryx_foundation::blocking::run_blocking(move || {
            let mut profile = store.effective(startup.as_ref())?;
            // An agent pane keeps the inherited bar in its profile, so a resume has it too.
            if inherits_vault_off && agent.is_some() {
                profile
                    .get_or_insert_with(crate::daemon::launch_profiles::vault_off)
                    .vault = false;
            }
            let Some(profile) = profile else {
                return Ok(None);
            };
            let agent = agent.ok_or_else(|| refused("this startup names no known agent".into()))?;
            let capability = override_record
                .or_else(|| crate::terminal::launch_startup::launch_capability_for_agent(agent));
            store.prepare(agent, profile, capability.as_ref()).map(Some)
        })
        .await
        .map_err(SpawnError::Structured)?;
        if prepared.is_some() {
            self.watch_launch_profiles();
        }
        Ok(prepared)
    }

    pub fn record_desktop_geometry(&self, session_id: &str, cols: u16, rows: u16) {
        // Restore refuses a zero dimension, so recording one advertises a baseline
        // teardown can never apply.
        if cols == 0 || rows == 0 {
            return;
        }
        self.desktop_geometries.lock().insert(
            session_id.to_string(),
            DesktopGeometry {
                cols,
                rows,
                remote_spawn: false,
            },
        );
    }

    pub fn desktop_geometry(&self, session_id: &str) -> Option<(u16, u16)> {
        self.desktop_geometries
            .lock()
            .get(session_id)
            .map(|geometry| (geometry.cols, geometry.rows))
    }

    /// A desktop resize applies unless a paired remote typed into the session more recently.
    pub fn desktop_drives_size(&self, session_id: &str) -> bool {
        !matches!(
            self.size_drivers.lock().get(session_id),
            Some(SizeDriver::Remote { .. })
        )
    }

    /// Desktop input takes the size back. Returns the desktop geometry to restore when a
    /// remote held it, or had it last: a viewer whose socket another device replaced leaves the
    /// PTY at its own size.
    pub fn claim_desktop_size(&self, session_id: &str) -> Option<(u16, u16)> {
        let previous = self
            .size_drivers
            .lock()
            .insert(session_id.to_string(), SizeDriver::Desktop);
        if matches!(
            previous,
            Some(SizeDriver::Remote { .. } | SizeDriver::Released { .. })
        ) {
            self.desktop_geometry(session_id)
        } else {
            None
        }
    }

    /// Remote input takes the size. True when this socket was not already the driver.
    pub fn claim_remote_size(&self, session_id: &str, device: &str, generation: u64) -> bool {
        let next = SizeDriver::Remote {
            device: device.to_string(),
            generation,
        };
        let mut drivers = self.size_drivers.lock();
        if drivers.get(session_id) == Some(&next) {
            return false;
        }
        drivers.insert(session_id.to_string(), next);
        true
    }

    /// Whether a reconnecting device gets the size it remembered: it typed last, or no desktop
    /// sized the session or typed into it since a remote device spawned it.
    pub fn remote_may_resume_size(&self, session_id: &str, device: &str) -> bool {
        let driver = self.size_drivers.lock().get(session_id).cloned();
        let typed_last = matches!(
            &driver,
            Some(SizeDriver::Remote { device: d, .. } | SizeDriver::Released { device: d })
                if d == device
        );
        let desktop_typed = driver == Some(SizeDriver::Desktop);
        let geometry = self.desktop_geometries.lock().get(session_id).copied();
        typed_last || geometry.is_none_or(|size| size.remote_spawn && !desktop_typed)
    }

    /// A closing remote socket hands the size back to the desktop until its device returns.
    /// True when it was the driver.
    pub fn release_remote_size(&self, session_id: &str, device: &str, generation: u64) -> bool {
        let mut drivers = self.size_drivers.lock();
        let held = matches!(
            drivers.get(session_id),
            Some(SizeDriver::Remote { device: d, generation: g }) if d == device && *g == generation
        );
        if held {
            drivers.insert(
                session_id.to_string(),
                SizeDriver::Released {
                    device: device.to_string(),
                },
            );
        }
        held
    }

    /// Desktop typing takes the size back from a paired remote and restores the desktop geometry.
    pub async fn take_desktop_size(&self, session_id: &str, data: &[u8]) {
        if is_terminal_report(data) {
            return;
        }
        if let Some((cols, rows)) = self.claim_desktop_size(session_id) {
            if let Err(error) = self.resize_session(session_id, cols, rows).await {
                tracing::warn!(session_id, %error, "desktop size restore after desktop input failed");
            }
        }
    }

    /// The same source order teardown restoration uses, so an inventory row can never
    /// advertise a geometry that a later restore would disagree with. The spawn
    /// fingerprint is last and may legitimately be `0x0` for an adopted session.
    pub fn projection_geometry(&self, session_id: &str, fingerprint: (u16, u16)) -> (u16, u16) {
        self.desktop_geometry(session_id)
            .or_else(|| self.terminal_service.output_hub().initial_size(session_id))
            .unwrap_or(fingerprint)
    }

    pub fn refuse_unsafe_continue(
        &self,
        startup: Option<&TerminalStartup>,
    ) -> Result<(), SpawnError> {
        let Some(TerminalStartup::AgentContinue {
            agent_type,
            provider_session,
            mode,
        }) = startup
        else {
            return Ok(());
        };
        let surface = if MACHINE_SPAWN.try_with(|_| ()).is_ok() {
            crate::terminal::continue_startup::ContinueSurface::Machine
        } else {
            crate::terminal::continue_startup::ContinueSurface::Local
        };
        crate::terminal::continue_startup::continue_supported(
            &[crate::daemon::protocol::TERMINAL_CONTINUE_CAPABILITY],
            agent_type,
            *mode,
            surface,
        )
        .map_err(|_| SpawnError::ContinueUnsupported)?;
        let agent = agent_type.trim().to_ascii_lowercase();
        let id = provider_session.id.trim();
        let mut sources = Vec::new();
        for (key, session_id) in self.provider_session_claims.lock().iter() {
            if key.agent_type == agent && key.provider_id == id {
                sources.push(crate::terminal::continue_startup::ContinueSource {
                    session_id: session_id.clone(),
                    running: self.session_is_live(session_id),
                    working: self.session_activity_state(session_id).as_deref() == Some("working"),
                });
            }
        }
        for state in self.agent_states.continue_sources() {
            let same_id = state
                .provider_session
                .as_ref()
                .is_some_and(|provider| provider.id.trim() == id);
            let same_agent = state
                .agent
                .as_deref()
                .is_none_or(|name| name.trim().eq_ignore_ascii_case(&agent));
            if same_id
                && same_agent
                && sources
                    .iter()
                    .all(|source| source.session_id != state.session_id)
            {
                sources.push(crate::terminal::continue_startup::ContinueSource {
                    session_id: state.session_id.clone(),
                    running: self.session_is_live(&state.session_id),
                    working: crate::daemon::agent_state::is_working(&state.state),
                });
            }
        }
        crate::terminal::continue_startup::admit_continue(*mode, &sources).map_err(
            |existing_session_id| SpawnError::ContinueConflict {
                existing_session_id,
            },
        )
    }

    /// The activity word a remote client is shown for this session: the kernel whitelist, plus
    /// `idle`, which the daemon knows first-hand (a word handed in by a peer stays filtered).
    pub fn session_activity_state(&self, session_id: &str) -> Option<String> {
        let current = self.agent_states.current(session_id)?;
        let state = current.state.trim();
        if state.eq_ignore_ascii_case("idle") {
            return Some("idle".to_string());
        }
        ferryx_core::protocol_kernels::sanitize_activity_state(state).map(str::to_string)
    }

    /// The agent the daemon knows runs in this PTY: one that reported itself, or one the process
    /// table sighted. `None` once the agent process has left the pane, so a shell that outlived
    /// its agent is never served as that agent.
    pub fn session_agent_type(&self, session_id: &str) -> Option<String> {
        let current = self.agent_states.current(session_id)?;
        if current.origin == crate::daemon::protocol::AgentStateOrigin::ProcessReleased {
            return None;
        }
        current.agent.filter(|agent| !agent.trim().is_empty())
    }

    /// Whether the daemon saw the agent process leave this PTY (and none has owned it since).
    pub fn session_agent_released(&self, session_id: &str) -> bool {
        self.agent_states.current(session_id).is_some_and(|state| {
            state.origin == crate::daemon::protocol::AgentStateOrigin::ProcessReleased
        })
    }

    /// Whether telemetry says the agent died mid-turn: the daemon released the pane after the
    /// agent's own last report still said `working`. Cleared when a new agent owns the pane.
    pub fn agent_control_failed(&self, session_id: &str) -> bool {
        self.agent_states.current(session_id).is_some_and(|state| {
            state.origin == crate::daemon::protocol::AgentStateOrigin::ProcessReleased
                && state.outcome == Some(crate::daemon::protocol::AgentOutcome::Error)
        })
    }

    /// Where a spawned pane came from: its parent pane and depth. `None` for a pane agent
    /// control did not spawn as a child (depth 0, owned by the person).
    pub fn lineage_for(&self, session_id: &str) -> Option<ferryx_agent_control_proto::Lineage> {
        self.session_metadata
            .read()
            .get(session_id)?
            .lineage
            .clone()
    }

    /// Subscribes to child-lineage registrations so `parent_notice` can park with zero timer
    /// wakeups when no spawned child panes exist and exit immediately on service drop.
    pub(super) fn subscribe_lineage(&self) -> tokio::sync::watch::Receiver<u64> {
        self.lineage_generation.subscribe()
    }

    /// True when at least one session in metadata carries spawn lineage.
    pub(super) fn has_lineage_children(&self) -> bool {
        self.session_metadata
            .read()
            .values()
            .any(|meta| meta.lineage.is_some())
    }

    /// How many live panes name `parent` as their spawn parent.
    pub(crate) fn live_spawned_children(&self, parent: &str) -> usize {
        let children: Vec<String> = self
            .session_metadata
            .read()
            .iter()
            .filter(|(_, meta)| {
                meta.lineage
                    .as_ref()
                    .is_some_and(|lineage| lineage.parent == parent)
            })
            .map(|(id, _)| id.clone())
            .collect();
        children
            .iter()
            .filter(|id| self.session_is_live(id))
            .count()
    }

    /// The workspace and worktree a live local pane runs in, for a child spawned beside it.
    pub(crate) fn spawn_parent_scope(
        &self,
        parent: &str,
    ) -> Option<(String, Option<WorktreeIdentity>)> {
        if !self.session_is_live(parent) {
            return None;
        }
        let metadata = self.session_metadata.read();
        let meta = metadata.get(parent)?;
        Some((meta.workspace_id.clone(), meta.worktree.clone()))
    }

    /// What the live pane an earlier spawn with this request id created was asked for, if any.
    pub(crate) fn live_spawn_for_request(
        &self,
        client_request_id: &str,
    ) -> Option<AgentSpawnRecord> {
        let metadata = self.session_metadata.read();
        let candidates: Vec<AgentSpawnRecord> = metadata
            .sessions_for_request(client_request_id)
            .iter()
            .filter_map(|id| metadata.get(id).map(|meta| (id, meta)))
            .map(|(id, meta)| AgentSpawnRecord {
                session_id: id.clone(),
                agent: meta.spawned_agent.clone(),
                parent: meta.lineage.as_ref().map(|lineage| lineage.parent.clone()),
                workspace_id: meta.workspace_id.clone(),
                cwd: meta.spawn_fingerprint.cwd.clone(),
                startup: meta.spawn_fingerprint.startup.clone(),
            })
            .collect();
        drop(metadata);
        candidates
            .into_iter()
            .find(|record| self.session_is_live(&record.session_id))
    }

    /// Spawn one agent pane for agent control, exactly as `DaemonRequest::Spawn` does with an
    /// `AgentLaunch` startup, and record its agent and lineage. Never creates a worktree:
    /// `worktree` names an existing one (the parent's) or none.
    pub(crate) async fn spawn_agent_pane(
        &self,
        request: AgentPaneRequest<'_>,
    ) -> Result<String, SpawnPaneFailure> {
        let AgentPaneRequest {
            client_request_id,
            agent,
            workspace_id,
            worktree,
            cwd,
            command,
            args,
            profile,
            lineage,
            name,
        } = request;
        // A child of a vault-off pane is vault-off, whoever asked for it.
        let parent_barred = lineage
            .as_ref()
            .is_some_and(|lineage| self.launch_profile_store().is_barred(&lineage.parent));
        // A launch profile comes only from the supervisor's hub: no layout waits for the tab of a
        // pane it opens for itself. A child of any hidden pane (including a role pane with no
        // continuity record) is hidden in its own durable Background record too.
        let opener = if (profile.is_some() && lineage.is_none())
            || lineage
                .as_ref()
                .is_some_and(|lineage| !self.shown_to_people(&lineage.parent))
        {
            crate::remote::machine_protocol::SessionOpener::Supervisor
        } else {
            self.pane_records
                .opener_below(lineage.as_ref().map(|lineage| lineage.parent.as_str()))
        };
        let pane_context = AgentPaneContext {
            opener,
            agent: agent.to_string(),
            lineage: lineage.clone(),
            name: name.clone(),
        };
        let spawn = AGENT_PANE_CONTEXT.scope(
            pane_context,
            self.handle_spawn_requested(
                client_request_id,
                workspace_id,
                SpawnOptions {
                    worktree,
                    cwd: Some(cwd),
                    cols: 120,
                    rows: 32,
                    shell: None,
                },
                Some(TerminalStartup::AgentLaunch {
                    command,
                    args,
                    account_id: None,
                    profile,
                }),
                None,
            ),
        );
        let session_id = if parent_barred {
            VAULT_BARRED_CALLER.scope((), spawn).await
        } else {
            spawn.await
        }
        .map_err(classify_spawn_failure)?;
        if let Some(meta) = self.session_metadata.write().get_mut(&session_id) {
            meta.spawned_agent.get_or_insert_with(|| agent.to_string());
            if lineage.is_none() {
                meta.pane_name = meta.pane_name.take().or(name);
            }
            if let Some(lineage) = lineage {
                meta.lineage.get_or_insert(lineage);
                self.lineage_generation
                    .send_modify(|generation| *generation = generation.wrapping_add(1));
            }
        }
        Ok(session_id)
    }

    /// The supervisor role of a pane its hub launched: one agent control spawned without a parent
    /// and with a launch profile. A child of a vault-off pane also gets a profile, but it has a
    /// parent, and a pane any client spawned has neither, so neither is a role pane.
    pub fn role_pane(&self, session_id: &str) -> Option<ferryx_agent_control_proto::RolePane> {
        let metadata = self.session_metadata.read();
        role_pane_of(metadata.get(session_id)?)
    }

    /// See [`shown_to_people`]. A pane whose continuity record says the supervisor started it for
    /// its own work (a worker, a pane a worker started, a lane shell) is hidden too: that record
    /// outlives the process, so such a pane stays out of every listing while it waits for its
    /// restore after a crash, when its metadata is gone.
    pub fn shown_to_people(&self, session_id: &str) -> bool {
        shown_to_people(&self.session_metadata.read(), session_id)
            && !self
                .pane_records
                .get(session_id)
                .is_some_and(|record| super::pane_continuity::records::is_background(&record))
    }

    /// Whether a pane whose conversation is not known yet may be shown the newest transcript of
    /// its folder, and how old that transcript may be. `None` for a supervisor, channel, person,
    /// worker or job pane: another pane's chat, the owner's private one included, could be there.
    pub fn newest_transcript_floor(&self, session_id: &str) -> Option<std::time::SystemTime> {
        transcript_floor_of(self.session_metadata.read().get(session_id))
    }

    /// The agent extension's last report for this PTY, for the agent-control surface.
    pub fn agent_control_report(
        &self,
        session_id: &str,
    ) -> Option<crate::agent_control::ProviderReport> {
        let current = self.agent_states.current(session_id)?;
        Some(crate::agent_control::ProviderReport {
            agent: current.agent,
            state: current.state,
            self_reported: current.origin.is_provider_report(),
            detail: current.detail,
            outcome: current.outcome,
        })
    }

    /// The agent's own session identity, when its extension reported one. A transcript file is
    /// named after that id, so preferring it resolves a session to its own conversation instead of
    /// to whichever transcript in the same cwd happened to be written last.
    pub fn session_provider_session(
        &self,
        session_id: &str,
    ) -> Option<crate::daemon::protocol::AgentProviderSession> {
        self.agent_states.current(session_id)?.provider_session
    }

    /// The conversation this session's agent was started with, when that is all this daemon knows
    /// (`AgentStateHub::launch_argv_session`). It only picks what to show.
    pub(crate) fn session_launch_provider_session(
        &self,
        session_id: &str,
    ) -> Option<crate::daemon::protocol::AgentProviderSession> {
        self.agent_states.launch_argv_session(session_id)
    }

    /// The conversation to show for this session: the agent's own, else the one it was started
    /// with.
    pub(crate) fn session_shown_provider_session(
        &self,
        session_id: &str,
    ) -> Option<crate::daemon::protocol::AgentProviderSession> {
        self.session_provider_session(session_id)
            .or_else(|| self.session_launch_provider_session(session_id))
    }

    /// When this daemon spawned the pane (epoch ms); `None` for older and adopted panes.
    pub(crate) fn session_created_at_unix_ms(&self, session_id: &str) -> Option<u64> {
        self.session_metadata
            .read()
            .get(session_id)
            .and_then(|meta| meta.created_at_unix_ms)
    }

    /// Fill the labels an inventory listing reads live and never journals: the name of the
    /// session's tab, the screen's OSC title where the record has none, the agent or program in the
    /// pane's foreground, and an agent conversation's first prompt, plus the conversation it was
    /// started with where the record names none. Every source that cannot answer leaves its field
    /// empty, so a client falls back exactly as it does for an older host. One process listing
    /// serves the pass.
    pub(crate) fn label_inventory_sessions(
        &self,
        sessions: &mut [crate::remote::machine_protocol::Session],
    ) {
        let layouts = self.pane_continuity.layouts();
        let names = tab_names(&layouts.layouts);
        for session in sessions.iter_mut() {
            let name = names.get(session.target.session_id.as_str());
            session.tab_name = name.map(|name| (*name).to_owned());
        }
        let mut listing: Option<Option<crate::terminal::foreground::ProcessSnapshot>> = None;
        for session in sessions.iter_mut().filter(|session| session.running) {
            let id = session.target.session_id.clone();
            if session.provider_session.is_none() {
                session.launch_provider_session = self.session_launch_provider_session(&id);
            }
            if session.title.is_none() {
                session.title = self
                    .terminal_service
                    .output_hub()
                    .screen_title(&id)
                    .map(|(_, title)| title.trim().to_owned())
                    .filter(|title| !title.is_empty());
            }
            if let Some(pty) = self.terminal_service.get_session(&id) {
                let snapshot = listing.get_or_insert_with(|| {
                    crate::terminal::foreground::capture_process_snapshot().ok()
                });
                match snapshot.as_ref().and_then(|snapshot| {
                    crate::terminal::foreground::foreground_label(&pty, snapshot)
                }) {
                    // The listing is positive process evidence: an agent pane the observer has
                    // not sampled since this daemon started (an idle pane) is still that agent.
                    Some(crate::terminal::foreground::ForegroundLabel::Agent(agent)) => {
                        session.agent_type.get_or_insert(agent);
                    }
                    Some(crate::terminal::foreground::ForegroundLabel::Program(program)) => {
                        session.foreground = Some(program);
                    }
                    None => {}
                }
            }
            if let Some(agent) = session.agent_type.clone() {
                session.thread_title = self.agent_thread_title(session, &agent);
            }
        }
    }

    /// The conversation whose first prompt titles this row: the one the row names, else the one
    /// shown for the session. The hub's copy of the row's own conversation may add its transcript.
    pub fn thread_title_provider(
        &self,
        session: &crate::remote::machine_protocol::Session,
    ) -> Option<crate::daemon::protocol::AgentProviderSession> {
        let shown = self.session_shown_provider_session(&session.target.session_id);
        match &session.provider_session {
            Some(named) if shown.as_ref().is_none_or(|shown| shown.id != named.id) => {
                Some(named.clone())
            }
            _ => shown,
        }
    }

    /// The first prompt of the conversation `agent` holds in this pane, read from the same store
    /// the reference-chat history route resolves. A conversation's first prompt never changes, so
    /// a found title is kept per provider session and the store is read once. Negative (`None`)
    /// misses are cached for [`AGENT_THREAD_TITLE_MISS_TTL`] so untitled sessions do not re-scan
    /// the filesystem on every `label_inventory_sessions()` tick while still picking up a newly
    /// written first prompt within seconds.
    fn agent_thread_title(
        &self,
        session: &crate::remote::machine_protocol::Session,
        agent: &str,
    ) -> Option<String> {
        static TITLES: std::sync::OnceLock<AgentThreadTitleCache> = std::sync::OnceLock::new();
        let provider = self.thread_title_provider(session)?;
        let key = (agent.to_owned(), provider.id.clone());
        let titles = TITLES.get_or_init(AgentThreadTitleCache::default);
        let now = Instant::now();
        if let Some(cached) = titles.get_at(&key, now) {
            return cached;
        }
        use crate::remote::reference_chat::{history, ReferenceTargetRef};
        let target = ReferenceTargetRef::with_provider_session(
            crate::scoped_contracts::TargetRef {
                host_id: crate::remote::reference_chat::files::reference_host_id(),
                owner_id: String::new(),
                epoch: session.target.daemon_epoch,
                backend_session_id: session.target.session_id.clone(),
            },
            provider.id.clone(),
        );
        let mut identity = history::ReferenceHistoryIdentity::new(target, agent)
            .with_agent_session_id(provider.id.clone());
        if let Some(path) = provider.transcript_path {
            identity = identity.with_provider_transcript_path(path);
        }
        let home = ferryx_foundation::runtime_paths::home_dir()?;
        let title = history::reference_history_first_prompt(&home, &identity);
        titles.insert_at(key, title.clone(), now);
        title
    }

    /// Durable store of paired-host sessions, keyed by `descriptor.backendSessionId`.
    ///
    /// That key is the same id this service and the gateway route by, because a remote session is
    /// registered in the terminal hub under it. Callers that need a session's host read the store
    /// rather than holding the live runtime, which is owned by the daemon.
    pub fn remote_sessions_store_path(&self) -> &std::path::Path {
        &self.remote_sessions_path
    }

    pub fn max_machine_sessions(&self) -> usize {
        if let Ok(val) = std::env::var("FERRYX_MAX_MACHINE_SESSIONS") {
            if let Ok(parsed) = val.parse::<usize>() {
                return parsed;
            }
        }
        if cfg!(feature = "test-support") {
            64
        } else {
            256
        }
    }

    #[cfg(feature = "test-support")]
    pub fn journal_spawn_probe_handles(
        &self,
    ) -> (Arc<tokio::sync::Mutex<()>>, Arc<TerminalService>) {
        (self.spawn_lock.clone(), self.terminal_service.clone())
    }

    pub fn attach_machine_output(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Option<
        Result<
            crate::terminal::output_hub::machine_output::MachineAttachment,
            crate::terminal::output_hub::machine_output::MachineOutputError,
        >,
    > {
        self.terminal_service
            .output_hub()
            .subscribe_machine(session_id, after_sequence)
    }

    pub async fn validate_machine_target(
        self: &Arc<Self>,
        target: &crate::remote::machine_protocol::RemoteTerminalTarget,
    ) -> Result<crate::remote::machine_protocol::Session, String> {
        let service = Arc::clone(self);
        let target = target.clone();
        ferryx_foundation::task::spawn_blocking(move || {
            service
                .validate_machine_target_blocking(&target)
                .map_err(|code| {
                    if code == "SESSION_EXPIRED"
                        && service.expiry_is_provisional(&target.session_id)
                    {
                        "MACHINE_SERVICE_UNAVAILABLE".into()
                    } else {
                        code
                    }
                })
        })
        .await
        .map_err(|error| format!("Machine target validation task failed: {error}"))?
    }

    /// Combines target validation, SSH target validation, output-hub attachment, and
    /// post-subscribe re-validation into one blocking admission step so terminal WebSocket
    /// upgrades pay one blocking hop instead of two while preserving exact error precedence.
    pub async fn admit_machine_terminal(
        self: &Arc<Self>,
        target: &crate::remote::machine_protocol::RemoteTerminalTarget,
        after_sequence: Option<u64>,
        render_grid: bool,
    ) -> Result<
        (
            crate::remote::machine_protocol::Session,
            crate::terminal::output_hub::machine_output::MachineAttachment,
        ),
        String,
    > {
        let service = Arc::clone(self);
        let target = target.clone();
        ferryx_foundation::task::spawn_blocking(move || {
            let session = service.validate_machine_target_blocking(&target)?;
            let ssh_workspace = service
                .session_metadata
                .read()
                .get(&target.session_id)
                .map(|meta| meta.workspace_id.clone())
                .filter(|ws| crate::ssh::projects::is_remote(ws));
            if let Some(workspace_id) = ssh_workspace {
                crate::ssh::projects::resolve(&service.ssh_store_path, &workspace_id)
                    .map_err(|error| error.to_string())?;
            }
            let attachment = service
                .attach_machine_output(&target.session_id, after_sequence)
                .ok_or_else(|| "SESSION_NOT_FOUND".to_string())?
                .map_err(|_| "CAPACITY_EXCEEDED".to_string())?;
            let attachment = if render_grid {
                attachment.without_history()
            } else {
                attachment.at_session_size()
            };
            service.validate_machine_target_blocking(&target)?;
            Ok((session, attachment))
        })
        .await
        .map_err(|error| format!("Machine terminal admission task failed: {error}"))?
    }

    fn validate_machine_target_blocking(
        &self,
        target: &crate::remote::machine_protocol::RemoteTerminalTarget,
    ) -> Result<crate::remote::machine_protocol::Session, String> {
        // Metadata publication is not loss of authority. Wait off-runtime with
        // a bounded lock deadline; socket revocation/fencing remains cancellable.
        let deadline = Instant::now() + Duration::from_secs(10);
        let metadata = self
            .session_metadata
            .try_read_until(deadline)
            .ok_or("MACHINE_SERVICE_UNAVAILABLE")?;
        if self.replaced_session(&target.session_id).is_some() {
            return Err("SESSION_NOT_FOUND".into());
        }
        let meta = metadata.get(&target.session_id).ok_or("SESSION_EXPIRED")?;
        let Some(session) = meta.machine_session.as_ref() else {
            drop(metadata);
            // A desktop-opened PTY keeps its session id across rolling handovers (ids are fresh
            // UUIDs and a live id is never re-issued), so a target an earlier generation of this
            // daemon issued still names this live process. Only a future epoch is stale.
            if target.daemon_epoch.0 == 0 || target.daemon_epoch.0 > self.epoch {
                return Err("STALE_EPOCH".into());
            }
            let catalog = &self.workspace_service.catalog;
            if catalog
                .try_lock_until(deadline)
                .ok_or("MACHINE_SERVICE_UNAVAILABLE")?
                .is_err()
            {
                return Err("MACHINE_SERVICE_UNAVAILABLE".into());
            }
            // The projection reads one catalog row, so only that row is copied out under the
            // lock; this check runs per output batch and per input frame, and used to clone the
            // whole catalog each time.
            let session = self.project_desktop_gui_session_with(
                &target.session_id,
                target.daemon_epoch,
                |workspace_id| {
                    let guard = catalog
                        .try_lock_until(deadline)
                        .ok_or("MACHINE_SERVICE_UNAVAILABLE")?;
                    match &*guard {
                        Ok(catalog) => Ok(catalog.workspaces.get(workspace_id).cloned()),
                        Err(_) => Err("MACHINE_SERVICE_UNAVAILABLE".into()),
                    }
                },
            )?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            // The projector reports `running` only while an SSH transport is `Connected`, so a
            // redialing session looks dead to it. Treating that as SESSION_EXPIRED refused every
            // phone attach that landed inside a reconnect window, even though this daemon still
            // owned the target and was actively re-establishing it. Ask the transport first.
            if !session.running
                && !self.machine_target_recovering(&target.session_id)
                && !super::super::terminal::paired_runtime::Runtime::owns(&target.session_id)
            {
                return Err("SESSION_EXPIRED".into());
            }
            return Ok(session);
        };
        if session.target != *target {
            return Err("STALE_EPOCH".into());
        }
        if meta.workspace_id != session.workspace_id
            || meta.worktree.as_ref().map(|w| (&w.ws_id, &w.slug))
                != session.worktree.as_ref().map(|w| (&w.ws_id, &w.slug))
            || !self
                .workspace_service
                .catalog
                .try_lock_until(deadline)
                .ok_or("MACHINE_SERVICE_UNAVAILABLE")?
                .as_ref()
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?
                .workspaces
                .contains_key(&meta.workspace_id)
        {
            return Err("SESSION_OWNERSHIP_CHANGED".into());
        }
        let mut session = session.clone();
        session.continuity = self.pane_continuity_of(&target.session_id);
        match self
            .machine_process(&target.session_id)
            .ok_or("SESSION_EXPIRED")?
        {
            // Geometry comes from the durable record the keeper spawn wrote, which is the only
            // source the keeper's own status does not carry.
            MachineProcess::Keeper => {
                if let Some((cols, rows)) =
                    self.terminal_service.keeper_geometry(&target.session_id)
                {
                    (session.cols, session.rows) = (cols, rows);
                }
            }
            MachineProcess::Pty(pty) => {
                if !matches!(
                    pty.state(),
                    PtySessionState::Starting | PtySessionState::Running
                ) {
                    return Err("SESSION_EXPIRED".into());
                }
                (session.cols, session.rows) = pty.get_size();
            }
        }
        Ok(session)
    }

    /// A projection that is not `running` is only expired when no transport still owns the
    /// target. SSH keeps its entry across a redial, so admission must read that state rather than
    /// the projection's connected-only flag.
    fn machine_target_recovering(&self, session_id: &str) -> bool {
        ssh_transport_is_live(
            self.terminal_service
                .remote()
                .details(session_id)
                .map(|details| details.state),
        )
    }

    /// Test-only convenience for the non-takeover admission path; production admission always
    /// states its `takeover` intent through [`Self::acquire_machine_controller_with`].
    #[cfg(feature = "test-support")]
    pub fn acquire_machine_controller(
        controllers: &mut HashMap<String, MachineController>,
        id: &str,
        device: &str,
    ) -> Result<MachineSocketLease, String> {
        Self::acquire_machine_controller_with(controllers, id, device, false)
    }

    /// True when `device` would be refused because a *different* device is holding `id`.
    /// One predicate for both the refusal and the holder lookup, so the name reported to the
    /// user can never disagree with the decision that refused them.
    /// The device id currently holding `id`, when `device` would be refused. Display only:
    /// it is resolved to a name for the refusal message, never used as an authorization proof.
    pub fn machine_controller_holder(
        controllers: &HashMap<String, MachineController>,
        id: &str,
        device: &str,
        takeover: bool,
    ) -> Option<String> {
        machine_controller_holder(controllers, id, device, takeover)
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
        acquire_machine_controller_with(controllers, id, device, takeover)
    }

    pub fn project_desktop_gui_session(
        &self,
        session_id: &str,
        epoch: crate::scoped_contracts::Epoch,
        catalog: &crate::remote::workspace_catalog::Catalog,
    ) -> Result<crate::remote::machine_protocol::Session, String> {
        self.project_desktop_gui_session_with(session_id, epoch, |workspace_id| {
            Ok(catalog.workspaces.get(workspace_id).cloned())
        })
    }

    /// [`Self::project_desktop_gui_session`] given only `catalog_row`, which returns the catalog
    /// row of a workspace id.
    fn project_desktop_gui_session_with<F>(
        &self,
        session_id: &str,
        epoch: crate::scoped_contracts::Epoch,
        catalog_row: F,
    ) -> Result<crate::remote::machine_protocol::Session, String>
    where
        F: FnOnce(&str) -> Result<Option<crate::remote::workspace_catalog::CatalogRow>, String>,
    {
        // Metadata publication is not loss of authority. The lock is only TRIED, never waited
        // on: this runs on the daemon's own runtime, and a contended read reports the typed
        // MACHINE_SERVICE_UNAVAILABLE the caller already treats as a partial inventory.
        let metadata = self
            .session_metadata
            .try_read()
            .ok_or("MACHINE_SERVICE_UNAVAILABLE")?;
        let meta = metadata.get(session_id).ok_or("SESSION_NOT_FOUND")?.clone();
        drop(metadata);

        // This daemon's own durable identity, read the way the IPC and gateway paths read
        // it. A session id or an arbitrary journal record is not an identity: a machine
        // answer has to name the machine that serves it.
        let dir = self
            .machine_identity_dir
            .as_deref()
            .ok_or("MACHINE_SERVICE_UNAVAILABLE")?;
        let machine_id = crate::remote::auth::load_or_generate_machine_identity(dir)
            .map(|identity| identity.machine_id)
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
        let target = crate::remote::machine_protocol::RemoteTerminalTarget {
            machine_id,
            daemon_epoch: epoch,
            session_id: session_id.to_owned(),
        };
        let worktree = meta.worktree.as_ref().map(wire_worktree);
        // The provider an agent reported for this PTY, when one did: the same retained state
        // session details and the inbox read. The agent name is the live sighting only, so a
        // shell left behind after the agent exited is not served as that agent.
        let agent_type = self.session_agent_type(session_id);
        let provider_session = self
            .agent_states
            .current(session_id)
            .and_then(|state| state.provider_session);
        let (start, end) = self
            .terminal_service
            .output_hub()
            .session_sequence_range(session_id)
            .unwrap_or_default();
        let start_sequence = crate::scoped_contracts::Epoch(start.unwrap_or(0));
        let end_sequence = crate::scoped_contracts::Epoch(end.unwrap_or(0));

        // Retained paired output and recovery outcomes remain readable after exit or
        // loss of control. Projection is not input authority; input has its own fence.
        if super::super::terminal::paired_runtime::Runtime::owns(session_id) {
            let outcome = self
                .terminal_service
                .paired()
                .recovery_outcome(session_id)
                .ok_or("SESSION_NOT_FOUND")?;
            let (cols, rows) = self.projection_geometry(
                session_id,
                (meta.spawn_fingerprint.cols, meta.spawn_fingerprint.rows),
            );
            return Ok(crate::remote::machine_protocol::Session {
                title: None,
                agent_type,
                target,
                workspace_id: meta.workspace_id.clone(),
                worktree,
                cwd: meta.cwd.to_string_lossy().into_owned(),
                cols,
                rows,
                running: outcome.state == "proxy_attached",
                provider_session,
                start_sequence,
                end_sequence,
                pid: self
                    .terminal_service
                    .paired()
                    .live_state(session_id)
                    .and_then(|live| live.remote_pid),
                thread_title: None,
                tab_name: None,
                foreground: None,
                launch_provider_session: None,
                continuity: None,
            });
        }

        if crate::ssh::projects::is_remote(&meta.workspace_id)
            || meta.workspace_id.starts_with("ssh:")
            || meta.workspace_id.contains("::")
        {
            // A remote/ssh session's cwd lives on the remote host, so the local root jail
            // cannot apply. Serve it from the remote runtime instead of refusing it: the
            // desktop shows these sessions, so the inventory has to describe them.
            let details = self
                .terminal_service
                .remote()
                .details(session_id)
                .ok_or("SESSION_NOT_FOUND")?;
            return Ok(crate::remote::machine_protocol::Session {
                title: None,
                agent_type,
                target,
                workspace_id: meta.workspace_id.clone(),
                worktree,
                cwd: details.descriptor.config.project_path.clone(),
                cols: details.descriptor.cols,
                rows: details.descriptor.rows,
                running: ssh_transport_is_live(Some(details.state)),
                provider_session,
                start_sequence,
                end_sequence,
                pid: details.pid,
                thread_title: None,
                tab_name: None,
                foreground: None,
                launch_provider_session: None,
                continuity: self.pane_continuity_of(session_id),
            });
        }

        let Some(catalog_row) = catalog_row(&meta.workspace_id)? else {
            return Err("SESSION_NOT_FOUND".into());
        };
        if !matches!(
            catalog_row.availability,
            crate::remote::machine_protocol::Availability::Ready
        ) {
            return Err("SESSION_NOT_FOUND".into());
        }
        let root_dir = if let Some(identity) = meta.worktree.as_ref() {
            if identity.ws_id != meta.workspace_id {
                return Err("SESSION_OWNERSHIP_CHANGED".into());
            }
            match self
                .workspace_service
                .registry
                .resolve_terminal_target(&meta.workspace_id, Some(identity))
            {
                Ok((_manager, path)) => path,
                Err(_) => {
                    // The registry only holds workspaces this process registered; fall back to
                    // the same jail checks the worktree manager applies on its own.
                    let manager = self
                        .workspace_service
                        .worktree_manager(&meta.workspace_id, false)?;
                    let resolved = manager
                        .find_worktree_by_slug(&identity.ws_id, &identity.slug)
                        .map_err(|_| "WORKTREE_NOT_FOUND")?
                        .ok_or("WORKTREE_NOT_FOUND")?;
                    manager
                        .canonical_allowed_path(&resolved.path)
                        .map_err(|_| "INVALID_PATH")?
                }
            }
        } else if let Ok((_manager, path)) = self
            .workspace_service
            .registry
            .resolve_terminal_target(&meta.workspace_id, None)
        {
            path
        } else {
            catalog_row.repo_root
        };

        let canonical_cwd = std::fs::canonicalize(&meta.cwd).map_err(|_| "INVALID_PATH")?;
        let canonical_root = std::fs::canonicalize(&root_dir).map_err(|_| "INVALID_PATH")?;
        let cwd = if canonical_cwd.starts_with(&canonical_root) {
            let relative_cwd = canonical_cwd
                .strip_prefix(&canonical_root)
                .map(|path| path.to_string_lossy().replace('\\', "/"))
                .map_err(|_| "INVALID_PATH")?;
            if relative_cwd.is_empty() {
                ".".to_string()
            } else {
                relative_cwd
            }
        } else if meta.worktree.is_none()
            && self
                .workspace_service
                .worktree_manager(&meta.workspace_id, false)
                .ok()
                .and_then(|mgr| mgr.resolve_registered_worktree_ancestor(&canonical_cwd))
                .is_some()
        {
            canonical_cwd.to_string_lossy().into_owned()
        } else {
            return Err("SESSION_OWNERSHIP_CHANGED".into());
        };

        // The keeper's own status is the proof a keeper pane is running, and the durable record
        // the spawn wrote carries the geometry.
        let pty = match self.machine_process(session_id).ok_or("SESSION_EXPIRED")? {
            MachineProcess::Pty(pty) => pty,
            MachineProcess::Keeper => {
                let (cols, rows) = self
                    .terminal_service
                    .keeper_geometry(session_id)
                    .unwrap_or((meta.spawn_fingerprint.cols, meta.spawn_fingerprint.rows));
                return Ok(crate::remote::machine_protocol::Session {
                    title: None,
                    agent_type,
                    target,
                    workspace_id: meta.workspace_id.clone(),
                    worktree,
                    cwd,
                    cols,
                    rows,
                    running: true,
                    provider_session,
                    start_sequence,
                    end_sequence,
                    pid: None,
                    thread_title: None,
                    tab_name: None,
                    foreground: None,
                    launch_provider_session: None,
                    continuity: self.pane_continuity_of(session_id),
                });
            }
        };
        let (cols, rows) = pty.get_size();
        let running = matches!(
            pty.state(),
            PtySessionState::Starting | PtySessionState::Running
        );
        Ok(crate::remote::machine_protocol::Session {
            title: None,
            agent_type,
            target,
            workspace_id: meta.workspace_id.clone(),
            worktree,
            cwd,
            cols,
            rows,
            running,
            provider_session,
            start_sequence,
            end_sequence,
            pid: pty.pid().map(crate::ssh::bridge::RemotePid),
            thread_title: None,
            tab_name: None,
            foreground: None,
            launch_provider_session: None,
            continuity: self.pane_continuity_of(session_id),
        })
    }

    /// A session the desktop GUI opened has no machine-journal record, yet the inventory lists it
    /// and the terminal socket admits it (`validate_machine_target`). Describe it the same way, so
    /// a paired desktop can attach to the sessions this host's inventory advertises.
    fn desktop_gui_detail(
        &self,
        id: &str,
        epoch: crate::scoped_contracts::Epoch,
    ) -> Result<crate::remote::machine_protocol::SessionDetail, String> {
        use crate::remote::machine_protocol::SessionDetail;
        let catalog = self
            .workspace_service
            .catalog()
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
        match self.project_desktop_gui_session(id, epoch, &catalog) {
            Ok(session) if session.running => Ok(SessionDetail::Running { session }),
            Ok(session) => Ok(SessionDetail::Expired {
                target: session.target,
            }),
            Err(code) if code == "MACHINE_SERVICE_UNAVAILABLE" => Err(code),
            Err(_) => Err("SESSION_NOT_FOUND".into()),
        }
    }

    pub fn machine_only(&self, id: &str) -> bool {
        self.workspace_service.journal.owns_session(id)
    }

    pub fn machine_pty(&self, id: &str) -> Option<Arc<crate::terminal::PtySession>> {
        self.terminal_service.get_session(id)
    }

    /// Whether this daemon runs a local session's process, and through what.
    ///
    /// The one liveness question detail, attach/read admission and close all ask, so a peer can
    /// read and attach exactly the sessions it can close. A session an earlier build spawned on the
    /// keeper has no `PtySession` here, so `get_session` alone reports every recovered keeper pane
    /// as gone. The keeper is asked first because `close_machine_session`
    /// routes to it first. Liveness is a process fact, never an epoch comparison: a target keeps
    /// the epoch it was issued under, so a session adopted across a rolling handover is served by
    /// a daemon whose epoch differs from it.
    pub(crate) fn machine_process(&self, id: &str) -> Option<MachineProcess> {
        if self.terminal_service.keeper_serves(id) {
            return Some(MachineProcess::Keeper);
        }
        self.terminal_service
            .get_session(id)
            .map(MachineProcess::Pty)
    }

    /// True when this daemon can drive the session even though no local `PtySession`
    /// backs it: an SSH-backed remote session, a paired daemon session, or a session whose master
    /// this daemon's keeper holds.
    ///
    /// The keeper arm is not an optimization. A session an earlier build spawned on the keeper has
    /// no `PtySession` here, so a test built only on `get_session` refuses every recovered keeper
    /// pane on the machine/phone wire.
    pub fn owns_machine_session(&self, id: &str) -> bool {
        self.terminal_service.remote().contains(id)
            || self.terminal_service.paired().contains(id)
            || self.terminal_service.keeper_serves(id)
    }

    /// Bind the socket to the backend transport at admission, never to whichever
    /// SSH or paired connection happens to be current when a later keystroke arrives.
    pub fn machine_input_generation(&self, id: &str) -> u64 {
        if super::super::terminal::paired_runtime::Runtime::owns(id) {
            return self
                .terminal_service
                .paired()
                .recovery_outcome(id)
                .and_then(|outcome| outcome.generation)
                .unwrap_or(0);
        }
        self.terminal_service
            .remote()
            .settled_details(id)
            .map(|details| details.generation)
            .unwrap_or(0)
    }

    pub async fn write_machine_input(
        &self,
        id: &str,
        generation: u64,
        data: &[u8],
    ) -> Result<(), String> {
        // Zero is the paired runtime's desktop "current controller" shorthand, not
        // an admitted machine transport. Never let an unattached socket use it to
        // follow a later reconnect. Nonzero generations are fenced by the proxy.
        self.validate_machine_input_generation(id, generation)?;
        self.validate_session_ssh_target(id)
            .await
            .map_err(|error| error.to_string())?;
        self.terminal_service
            .write_input_operation(id, generation, data.to_vec())
            .map_err(|error| error.to_string())?
            .await
            .map_err(|error| error.to_string())
    }

    pub(crate) fn validate_machine_input_generation(
        &self,
        id: &str,
        generation: u64,
    ) -> Result<(), String> {
        if super::super::terminal::paired_runtime::Runtime::owns(id) {
            let ready = self
                .terminal_service
                .paired()
                .recovery_outcome(id)
                .is_some_and(|outcome| {
                    outcome.state == "proxy_attached" && outcome.generation == Some(generation)
                });
            if self.machine_input_generation(id) != generation {
                return Err("STALE_GENERATION".into());
            }
            if !ready {
                return Err("SESSION_INPUT_UNAVAILABLE".into());
            }
            if generation == 0 {
                return Err("STALE_GENERATION".into());
            }
        }
        if self.machine_input_generation(id) != generation {
            return Err("STALE_GENERATION".into());
        }
        Ok(())
    }

    pub(crate) fn subscribe_machine_input_recovery(
        &self,
        id: &str,
    ) -> Option<tokio::sync::watch::Receiver<crate::terminal::paired_runtime::PairedRecoveryOutcome>>
    {
        self.terminal_service
            .paired()
            .subscribe_recovery_outcome(id)
    }

    pub async fn resize_machine_input(
        &self,
        id: &str,
        generation: u64,
        cols: u16,
        rows: u16,
    ) -> Result<(), String> {
        self.validate_machine_input_generation(id, generation)?;
        self.terminal_service
            .resize_operation(id, generation, cols, rows)
            .map_err(|error| error.to_string())?
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn interrupt_machine_input(&self, id: &str, generation: u64) -> Result<(), String> {
        self.validate_machine_input_generation(id, generation)?;
        if super::super::terminal::paired_runtime::Runtime::owns(id) {
            return self
                .terminal_service
                .paired()
                .interrupt(id, generation)
                .map_err(|error| error.to_string())?
                .await
                .map_err(|error| error.to_string());
        }
        if self.terminal_service.remote().contains(id) {
            // The remote PTY owns ISIG; never try to signal a nonexistent local PTY.
            return self.write_machine_input(id, generation, b"\x03").await;
        }
        self.terminal_service
            .signal(id, crate::terminal::TerminalSignal::Interrupt)
            .map_err(|error| error.to_string())
    }

    /// Exit observation for the machine wire, resolved per session owner.
    /// `None` means process state is unknown or the session is absent. SSH
    /// disconnection and expiry do not independently prove remote process exit.
    pub fn machine_exit_status(&self, id: &str) -> Option<crate::terminal::PtySessionState> {
        if let Some(pty) = self.machine_pty(id) {
            let state = pty.state();
            // The next start brings back what ends with this daemon.
            let ends_with_daemon =
                matches!(state, PtySessionState::Exited { .. }) && self.pane_records.is_stopping();
            return (!ends_with_daemon).then_some(state);
        }
        if let Some(outcome) = self.terminal_service.paired().recovery_outcome(id) {
            // Only these two states prove a process fact; `blocked` and
            // `owner_unavailable` leave it possibly alive behind lost authority.
            return match outcome.state.as_str() {
                "affirmative_exit" => Some(crate::terminal::PtySessionState::Exited {
                    code: outcome.exit_code,
                }),
                "proxy_attached" => Some(crate::terminal::PtySessionState::Running),
                _ => None,
            };
        }
        let details = self.terminal_service.remote().settled_details(id)?;
        match details.state {
            crate::terminal::remote::RemoteConnectionState::Connected
            | crate::terminal::remote::RemoteConnectionState::Reconnecting => {
                Some(crate::terminal::PtySessionState::Running)
            }
            crate::terminal::remote::RemoteConnectionState::Disconnected
            | crate::terminal::remote::RemoteConnectionState::Expired => None,
        }
    }

    pub async fn wait_machine_lifecycle(&self, id: &str) -> Result<(), String> {
        let receiver = self.machine_lifecycles.lock().get(id).cloned();
        if let Some(mut receiver) = receiver {
            tokio::time::timeout(Duration::from_secs(10), receiver.wait_for(|done| *done))
                .await
                .map_err(|_| "OPERATION_OUTCOME_UNKNOWN")?
                .map_err(|_| "OPERATION_OUTCOME_UNKNOWN")?;
        }
        Ok(())
    }

    pub async fn spawn_machine(
        &self,
        request: crate::remote::machine_protocol::CreateSessionRequest,
        device: String,
        digest: String,
        target: crate::remote::machine_protocol::RemoteTerminalTarget,
        deadline: Instant,
        check: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> Result<String, String> {
        self.spawn_machine_reporting(request, device, digest, target, deadline, check)
            .await
            .map_err(|failure| failure.code)
    }

    /// [`Self::spawn_machine`] with the refusal details the gateway puts on the wire.
    async fn spawn_machine_reporting(
        &self,
        request: crate::remote::machine_protocol::CreateSessionRequest,
        device: String,
        digest: String,
        target: crate::remote::machine_protocol::RemoteTerminalTarget,
        deadline: Instant,
        check: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> Result<String, MachineSpawnFailure> {
        use crate::remote::machine_protocol::Startup;
        let startup = match &request.startup {
            Startup::Shell => None,
            Startup::AgentResume {
                agent_type,
                provider_session,
            } => {
                // The publish side's list, minus agents whose store records no cwd: argv support
                // alone cannot prove transcript ownership, so every spawn is cwd-proven below.
                if !crate::terminal::resume_cwd::machine_spawn_admits_agent(agent_type)
                    || provider_session.transcript_path.is_some()
                {
                    return Err("AGENT_RESUME_UNSUPPORTED".into());
                }
                Some(TerminalStartup::AgentResume {
                    agent_type: agent_type.clone(),
                    provider_session: provider_session.clone(),
                    profile: None,
                })
            }
            Startup::AgentContinue {
                agent_type,
                provider_session,
                mode,
            } => {
                if provider_session.transcript_path.is_some()
                    || crate::terminal::continue_startup::continue_supported(
                        &[crate::daemon::protocol::TERMINAL_CONTINUE_CAPABILITY],
                        agent_type,
                        *mode,
                        crate::terminal::continue_startup::ContinueSurface::Machine,
                    )
                    .is_err()
                {
                    return Err(
                        crate::terminal::continue_startup::AGENT_CONTINUE_UNSUPPORTED.into(),
                    );
                }
                Some(TerminalStartup::AgentContinue {
                    agent_type: agent_type.clone(),
                    provider_session: provider_session.clone(),
                    mode: *mode,
                })
            }
            Startup::AgentLaunch {
                agent_type,
                model,
                effort,
                permission_mode,
            } => {
                let plan = crate::terminal::launch_startup::resolve_agent_launch_plan(
                    agent_type,
                    model.as_deref(),
                    effort.as_deref(),
                    permission_mode.as_deref(),
                )
                .map_err(str::to_string)?;
                Some(TerminalStartup::AgentLaunch {
                    command: plan.command,
                    args: plan.args,
                    account_id: None,
                    profile: None,
                })
            }
        };
        let worktree = request.worktree.as_ref().map(|w| WorktreeIdentity {
            ws_id: w.ws_id.clone(),
            slug: w.slug.clone(),
        });
        let cache_key = serde_json::to_string(&("machine", &device, &request.request_id))
            .expect("request identity");
        let context = Arc::new(MachineSpawn {
            request: request.clone(),
            device: device.clone(),
            digest,
            target,
            deadline,
            check,
        });
        let result = MACHINE_SPAWN
            .scope(
                context,
                self.handle_spawn(
                    &cache_key,
                    &request.workspace_id,
                    crate::daemon::session_service::SpawnOptions {
                        worktree,
                        cwd: None,
                        cols: request.cols,
                        rows: request.rows,
                        shell: request.shell.clone(),
                    },
                    startup,
                ),
            )
            .await;
        if result.is_err() {
            let workspaces = self.workspace_service.clone();
            let request_id = request.request_id.clone();
            let ambiguous = ferryx_foundation::blocking::run_blocking(move || {
                if workspaces
                    .journal
                    .reconcile(&device, &request_id)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                    .is_some_and(|r| {
                        matches!(
                            r.operation,
                            crate::remote::machine_protocol::Operation::Pending { .. }
                        )
                    })
                {
                    workspaces
                        .journal
                        .mark_unknown(&device, &request_id)
                        .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                    return Ok(true);
                }
                Ok(false)
            })
            .await
            .map_err(|_| "OPERATION_OUTCOME_UNKNOWN")?;
            if ambiguous {
                return Err("OPERATION_OUTCOME_UNKNOWN".into());
            }
        }
        result.map_err(|e| {
            let code: String = match e {
                SpawnError::AgentSurvived {
                    existing_session_id,
                    pid,
                    command,
                    ..
                } => {
                    return MachineSpawnFailure {
                        code: "AGENT_SESSION_CONFLICT".into(),
                        existing_session_id: Some(existing_session_id),
                        survivor: Some((pid, command)),
                    };
                }
                SpawnError::AgentSessionConflict {
                    existing_session_id,
                    ..
                } => {
                    return MachineSpawnFailure {
                        code: "AGENT_SESSION_CONFLICT".into(),
                        existing_session_id: Some(existing_session_id),
                        survivor: None,
                    };
                }
                SpawnError::ContinueUnsupported => {
                    crate::terminal::continue_startup::AGENT_CONTINUE_UNSUPPORTED.into()
                }
                SpawnError::ContinueConflict { .. } => {
                    crate::terminal::continue_startup::AGENT_CONTINUE_CONFLICT.into()
                }
                SpawnError::InvalidAgentResume(_) => "AGENT_RESUME_INVALID".into(),
                SpawnError::Structured(error) => error.code.to_string(),
                SpawnError::Other(code) => match code.as_str() {
                    "UNAUTHORIZED"
                    | "TIMEOUT"
                    | "PROJECT_NOT_FOUND"
                    | "WORKTREE_NOT_FOUND"
                    | "SESSION_NOT_FOUND"
                    | "SESSION_EXPIRED"
                    | "PARENT_SESSION_MISMATCH"
                    | "CAPACITY_EXCEEDED"
                    | "MACHINE_SERVICE_UNAVAILABLE"
                    | "OPERATION_OUTCOME_UNKNOWN"
                    | "REQUEST_CONFLICT"
                    | "AGENT_RESUME_UNSUPPORTED"
                    | "AGENT_LAUNCH_UNSUPPORTED"
                    | "AGENT_NOT_INSTALLED"
                    | "AGENT_TRANSCRIPT_UNVERIFIED"
                    | "AGENT_CWD_MISMATCH"
                    | "DAEMON_RETIRING" => code,
                    _ => "INVALID_PATH".into(),
                },
            };
            code.into()
        })
    }

    /// Detail for a session owned by the machine journal only (never falls back to
    /// `desktop_gui_detail`). Agent-state ingress uses this to tell machine-owned panes from local
    /// desktop GUI panes so local panes still walk their own PTY to prove `mhc` ownership.
    pub fn machine_journal_detail(
        &self,
        id: &str,
    ) -> Result<crate::remote::machine_protocol::SessionDetail, String> {
        let Some(record) = self.workspace_service.journal.session(id)? else {
            return Err("SESSION_NOT_FOUND".into());
        };
        self.resolve_machine_journal_detail(id, record)
    }

    pub fn machine_detail(
        &self,
        id: &str,
        epoch: crate::scoped_contracts::Epoch,
    ) -> Result<crate::remote::machine_protocol::SessionDetail, String> {
        let Some(record) = self.workspace_service.journal.session(id)? else {
            return self.desktop_gui_detail(id, epoch);
        };
        self.resolve_machine_journal_detail(id, record)
    }

    fn resolve_machine_journal_detail(
        &self,
        id: &str,
        mut record: crate::remote::machine_operation_journal::MachineSession,
    ) -> Result<crate::remote::machine_protocol::SessionDetail, String> {
        use crate::remote::machine_protocol::SessionDetail;
        let process = self.machine_process(id);
        if let Some(exit) = record.exit.take() {
            let handed_over_alive = matches!(&process, Some(MachineProcess::Pty(pty))
                if pty.is_adopted() && pty.state() == PtySessionState::Running);
            if !handed_over_alive {
                record.session.running = false;
                return Ok(SessionDetail::Exited {
                    session: record.session,
                    exit,
                });
            }
            // Daemons before 2026.1223.4 recorded the end of a session they were only handing over.
            record.session.running = true;
            self.workspace_service
                .journal
                .save_session(record.clone())?;
        }
        match process {
            None => {
                return Ok(SessionDetail::Expired {
                    target: record.session.target,
                });
            }
            Some(MachineProcess::Keeper) => {
                if let Some(size) = self.terminal_service.keeper_geometry(id) {
                    (record.session.cols, record.session.rows) = size;
                }
            }
            Some(MachineProcess::Pty(pty)) => {
                if let PtySessionState::Exited { code } = pty.state() {
                    record.session.running = false;
                    return Ok(SessionDetail::Exited {
                        session: record.session,
                        exit: crate::remote::machine_protocol::ExitMetadata { code, signal: None },
                    });
                }
                if matches!(pty.state(), PtySessionState::Failed { .. }) {
                    return Ok(SessionDetail::Expired {
                        target: record.session.target,
                    });
                }
                (record.session.cols, record.session.rows) = pty.get_size();
            }
        }
        let (start, end) = self
            .terminal_service
            .output_hub()
            .session_sequence_range(id)
            .unwrap_or_default();
        record.session.start_sequence = crate::scoped_contracts::Epoch(start.unwrap_or(0));
        record.session.end_sequence = crate::scoped_contracts::Epoch(end.unwrap_or(0));
        record.session.continuity = self.pane_continuity_of(id);
        Ok(SessionDetail::Running {
            session: record.session,
        })
    }

    pub async fn close_machine(&self, close: MachineClose<'_>) -> Result<(), String> {
        #[cfg(any(test, feature = "test-support"))]
        {
            let hook = self.machine_close_hook.lock().clone();
            if let Some(hook) = hook {
                let (reply, answer) = tokio::sync::oneshot::channel();
                if hook.send((close.request.to_owned(), reply)).is_ok() {
                    answer.await.unwrap_or(Ok(()))?;
                }
            }
        }
        let this = self.owned();
        let (device, request) = (close.device.to_owned(), close.request.to_owned());
        let (digest, id) = (close.digest.to_owned(), close.id.to_owned());
        let (expected_epoch, check) = (close.expected_epoch, close.check);
        let remove_panes = close.remove_panes;
        ferryx_foundation::task::spawn(async move {
            // A replaced id closes the pane that stands for it now.
            let current = if remove_panes {
                this.close_pane_id(&id).await
            } else {
                id.clone()
            };
            this.close_machine_pane(MachineClose {
                device: &device,
                request: &request,
                digest: &digest,
                id: &current,
                expected_epoch,
                remove_panes,
                check,
            })
            .await?;
            if remove_panes {
                // A Retry can replace the pane while the close waits for a survivor to end.
                let closed = this.close_pane_id(&id).await;
                this.remove_panes_of(vec![id, current, closed]).await;
            }
            Ok(())
        })
        .await
        .map_err(|_| "OPERATION_OUTCOME_UNKNOWN")?
    }

    /// Whether `session_id` runs no process here but has an unended record or a layout leaf.
    fn has_only_a_trace(&self, session_id: &str) -> bool {
        let current = self.pane_records.closable_id(session_id);
        if self.machine_process(&current).is_some() {
            return false;
        }
        if let Some(record) = self.pane_records.get(&current) {
            return !matches!(record.state, PaneState::Closed | PaneState::Exited);
        }
        let ids = HashSet::from([session_id.to_owned()]);
        self.pane_continuity.layouts().layouts.iter().any(|layout| {
            layout
                .tabs
                .iter()
                .filter_map(|tab| tab.pane_tree.as_ref())
                .any(|tree| layout_holds_session(tree, &ids))
        })
    }

    /// Whether the pane behind `session_id` is an unended session this daemon restored.
    fn is_restored_session(&self, session_id: &str) -> bool {
        let current = self.pane_records.closable_id(session_id);
        self.pane_records.get(&current).is_some_and(|record| {
            record.recovered_from.is_some()
                && !matches!(record.state, PaneState::Closed | PaneState::Exited)
        })
    }

    /// Records the close of a pane that has no process, then ends one that a restore started
    /// meanwhile. No gap: a restore registers its PTY before it reads whether the pane was
    /// closed, so it either sees the record written here or is found here.
    pub async fn close_absent_pane(&self, id: &str, remove_panes: bool) -> Result<(), String> {
        self.pane_records
            .close_absent(id)
            .await
            .map_err(|error| format!("PANE_CLOSE_NOT_SAVED: {error}"))?;
        #[cfg(feature = "test-support")]
        {
            let probe = self.workspace_service.transaction_probe.read().clone();
            if let Some(probe) = probe {
                probe("paneClosedAbsent");
            }
        }
        let current = self.pane_records.closable_id(id);
        if self.terminal_service.get_session(&current).is_none() {
            return Ok(());
        }
        match self.close_with(&current, remove_panes).await {
            Ok(()) | Err(crate::terminal::PtyError::SessionNotFound(_)) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn close_unjournaled(
        &self,
        device: &str,
        request: &str,
        digest: &str,
        id: &str,
        check: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> Result<(), String> {
        use crate::remote::{machine_operation_journal::Begin, machine_protocol::OperationOutcome};
        let services = self.workspace_service.clone();
        let (device, request) = (device.to_owned(), request.to_owned());
        let digest = digest.to_owned();
        let resource = serde_json::json!({ "sessionId": id }).to_string();
        let (begin_device, begin_request) = (device.clone(), request.clone());
        let begin = ferryx_foundation::blocking::run_blocking(move || {
            check().map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            services
                .journal
                .begin(
                    &begin_device,
                    &begin_request,
                    "closeSession",
                    &digest,
                    &resource,
                )
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
        if let Begin::Existing(_) = begin {
            return Ok(());
        }
        match self.close_with(id, true).await {
            Ok(()) => {}
            // No process: the close still has to be recorded.
            Err(crate::terminal::PtyError::SessionNotFound(_)) => self
                .close_absent_pane(id, true)
                .await
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?,
            Err(_) => return Err("OPERATION_OUTCOME_UNKNOWN".into()),
        }
        let services = self.workspace_service.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            services
                .journal
                .complete(&device, &request, 204, OperationOutcome::NoContent)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|_| "OPERATION_OUTCOME_UNKNOWN".to_string())?;
        Ok(())
    }

    /// Closes a machine pane. A surviving agent is ended only once nothing refuses the close,
    /// and without holding the spawn or controller lock while it exits; its record keeps every
    /// resume refused meanwhile. The close is then checked again.
    async fn close_machine_pane(&self, close: MachineClose<'_>) -> Result<(), String> {
        // One close of a pane at a time, so that a repeated request id finds the first one
        // finished. The spawn and controller locks are not held over its slow part.
        let _closing = self.lock_ssh_pane(&format!("close:{}", close.id)).await;
        let mut survivor_ended = false;
        loop {
            // Processes are inspected without the locks too.
            let survivors = self.survivors_to_end(close.id, survivor_ended).await;
            let attempt = MachineClose {
                check: close.check.clone(),
                ..close
            };
            let Some(survivors) = self.try_close_machine_pane(attempt, survivors).await? else {
                return Ok(());
            };
            super::pane_continuity::end_processes(survivors).await?;
            survivor_ended = true;
        }
    }

    /// One close attempt. `Some` names the processes to end before the close can be made.
    async fn try_close_machine_pane(
        &self,
        close: MachineClose<'_>,
        survivors: Result<Option<Vec<PaneProcess>>, String>,
    ) -> Result<Option<Vec<PaneProcess>>, String> {
        use crate::remote::{machine_operation_journal::Begin, machine_protocol::*};
        let MachineClose {
            device,
            request,
            digest,
            id,
            expected_epoch,
            remove_panes,
            check,
        } = close;
        let _retirement = self.retain_machine_request("machine close")?;
        let spawn = self.spawn_lock.lock().await;
        let controllers = self.machine_controllers.lock().await;
        check()?;
        let journal_record = self.workspace_service.journal.session(id)?;
        // A replaced id was issued under an older epoch than the record that stands for it now.
        let replaced = journal_record
            .as_ref()
            .is_some_and(|_| self.pane_records.was_replacement(id));
        let plausible = expected_epoch.0 != 0 && expected_epoch.0 <= self.epoch;
        let mut record = match journal_record {
            Some(record) => record,
            // A pane that is only a record or a layout leaf has nothing but this close to stop it
            // coming back at the next start, so even a bare close ends it.
            None if plausible && self.has_only_a_trace(id) => {
                if let Some(survivors) = survivors? {
                    return Ok(Some(survivors));
                }
                drop((controllers, spawn));
                self.close_unjournaled(device, request, digest, id, check)
                    .await?;
                let current = self.pane_records.closable_id(id);
                self.remove_panes_of(vec![id.to_owned(), current]).await;
                return Ok(None);
            }
            // A restored session has no machine journal record; a bare close still ends it,
            // and leaves the layouts alone.
            None if plausible && self.is_restored_session(id) => {
                let current = self.pane_records.closable_id(id);
                if controllers
                    .get(&current)
                    .is_some_and(|c| c.reserved() && c.device != device)
                    && !remove_panes
                {
                    return Err("CONTROL_CONFLICT".into());
                }
                if let Some(survivors) = survivors? {
                    return Ok(Some(survivors));
                }
                drop((controllers, spawn));
                self.close_unjournaled(device, request, digest, id, check)
                    .await?;
                return Ok(None);
            }
            // Opened on this desktop: no machine journal record names it.
            None if remove_panes && plausible => {
                if let Some(survivors) = survivors? {
                    return Ok(Some(survivors));
                }
                drop((controllers, spawn));
                self.close_unjournaled(device, request, digest, id, check)
                    .await?;
                return Ok(None);
            }
            None if remove_panes => return Err("STALE_EPOCH".into()),
            None => return Err("SESSION_NOT_FOUND".into()),
        };
        // The target keeps the epoch it was issued under across rolling handovers; that is the only
        // epoch that names it.
        if record.session.target.daemon_epoch != expected_epoch
            && !(remove_panes && replaced && plausible)
        {
            return Err("STALE_EPOCH".into());
        }
        let controller = controllers
            .get(id)
            .filter(|c| c.reserved())
            .map(|c| &c.device)
            .unwrap_or(&record.creator_device);
        if !remove_panes && controller != device {
            return Err("CONTROL_CONFLICT".into());
        }
        // Expiry is the same process fact detail and attach admission read, so a session adopted
        // across a handover or held by the keeper is still this daemon's to end.
        let process = self.machine_process(id);
        // A recorded pane can be closed without a process: it may still be restored otherwise.
        let open_pane = self
            .pane_records
            .get(id)
            .is_some_and(|pane| !matches!(pane.state, PaneState::Closed | PaneState::Exited));
        if !remove_panes && record.exit.is_none() && process.is_none() && !open_pane {
            return Err("SESSION_EXPIRED".into());
        }
        if let Some(survivors) = survivors? {
            return Ok(Some(survivors));
        }
        let current = self.pane_records.closable_id(id);
        let (mut controllers, mut spawn, mut process) = (controllers, spawn, process);
        if current != id {
            drop((controllers, spawn));
            self.handle_close(&current)
                .await
                .map_err(|error| error.to_string())?;
            spawn = self.spawn_lock.lock().await;
            controllers = self.machine_controllers.lock().await;
            check()?;
            record = self
                .workspace_service
                .journal
                .session(id)?
                .unwrap_or(record);
            process = self.machine_process(id);
        }
        // Held until the close of this daemon's own PTY is recorded.
        let _locks = (controllers, spawn);
        let has_process = process.is_some();
        let pty = match process {
            Some(MachineProcess::Pty(pty)) => Some(pty),
            Some(MachineProcess::Keeper) | None => None,
        };
        let services = self.workspace_service.clone();
        let device_owned = device.to_owned();
        let request_owned = request.to_owned();
        let digest = digest.to_owned();
        let resource = serde_json::to_string(&record.session.target).expect("target");
        let check_begin = check.clone();
        let ticket = self
            .pane_records
            .begin(id, PaneState::Closing)
            .await
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
        let outcome = async {
            let begin = ferryx_foundation::blocking::run_blocking(move || {
                check_begin().map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                services
                    .journal
                    .begin(
                        &device_owned,
                        &request_owned,
                        "closeSession",
                        &digest,
                        &resource,
                    )
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
            if let Begin::Existing(_) = begin {
                return Ok(());
            }
            if record.exit.is_none() && !has_process {
                record.session.running = false;
                record.exit = Some(ExitMetadata {
                    code: None,
                    signal: None,
                });
            }
            if record.exit.is_none() {
                check()?;
                self.terminal_service
                    .close_machine_session(id, check.clone())
                    .await
                    .map_err(|_| "OPERATION_OUTCOME_UNKNOWN")?;
                let ended = match &pty {
                    Some(pty) => pty.is_reaped(),
                    // The keeper drops its runtime entry only once the child is proven gone.
                    None => !self.terminal_service.keeper_serves(id),
                };
                if !ended {
                    return Err("OPERATION_OUTCOME_UNKNOWN".to_string());
                }
                record.session.running = false;
                record.exit = Some(ExitMetadata {
                    code: pty.and_then(|p| match p.state() {
                        PtySessionState::Exited { code } => code,
                        _ => None,
                    }),
                    signal: None,
                });
            }
            self.release_session_ownership(id);
            let services = self.workspace_service.clone();
            let device = device.to_owned();
            let request = request.to_owned();
            self.wait_machine_lifecycle(id).await?;
            ferryx_foundation::blocking::run_blocking(move || {
                services
                    .journal
                    .save_session(record)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                services
                    .journal
                    .complete(&device, &request, 204, OperationOutcome::NoContent)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                Ok(())
            })
            .await
            .map_err(|_| "OPERATION_OUTCOME_UNKNOWN")?;
            Ok::<(), String>(())
        }
        .await;
        // A failed close whose process has ended must still end `exited`, not `closed`.
        let alive = outcome.is_err() || self.session_is_live(id);
        self.pane_records.settle(ticket, alive).await;
        outcome.map(|()| None)
    }

    pub(crate) fn retain_machine_request(
        &self,
        what: impl Into<std::borrow::Cow<'static, str>>,
    ) -> Result<Option<super::handover::RetirementGuard>, String> {
        self.handover_manager
            .upgrade()
            .map(|manager| manager.retain_request_for(what, self.terminal_service.clone()))
            .transpose()
    }

    pub fn router(&self) -> &super::proxy::SessionRouter {
        &self.session_router
    }

    pub(crate) fn project_session_metadata(
        &self,
        details: &mut crate::remote::backend::RemoteSessionDetails,
    ) {
        if let Some(meta) = self.session_metadata.read().get(&details.session_id) {
            details.workspace_id = Some(meta.workspace_id.clone());
            details.worktree_label = meta.worktree.as_ref().map(|worktree| worktree.slug.clone());
            details.worktree_path = Some(meta.cwd.clone());
        }
    }

    pub(super) async fn write_session_input(
        &self,
        id: &str,
        data: Vec<u8>,
    ) -> Result<(), ferryx_foundation::ipc_error::IpcError> {
        self.validate_session_ssh_target(id).await?;
        let generation = self
            .terminal_service
            .remote()
            .details(id)
            .map(|d| d.generation)
            .unwrap_or(0);
        self.terminal_service
            .write_input_operation(id, generation, data)
            .map_err(ferryx_foundation::ipc_error::IpcError::from)?
            .await
            .map_err(ferryx_foundation::ipc_error::IpcError::from)
    }

    /// One chunk of an identified, cancellable paste. Same target validation and generation
    /// lookup as `write_session_input`.
    pub(super) async fn write_session_paste_chunk(
        &self,
        id: &str,
        paste_id: &str,
        data: Vec<u8>,
        final_chunk: bool,
    ) -> Result<(), ferryx_foundation::ipc_error::IpcError> {
        self.validate_session_ssh_target(id).await?;
        let generation = self
            .terminal_service
            .remote()
            .details(id)
            .map(|d| d.generation)
            .unwrap_or(0);
        self.terminal_service
            .write_paste_chunk(id, generation, paste_id, data, final_chunk)
            .await
            .map_err(ferryx_foundation::ipc_error::IpcError::from)
    }

    pub async fn resize_session(&self, id: &str, cols: u16, rows: u16) -> Result<(), String> {
        self.validate_session_ssh_target(id)
            .await
            .map_err(|e| e.to_string())?;
        let generation = self
            .terminal_service
            .remote()
            .details(id)
            .map(|d| d.generation)
            .unwrap_or(0);
        self.terminal_service
            .resize_operation(id, generation, cols, rows)
            .map_err(|e| e.to_string())?
            .await
            .map_err(|e| e.to_string())
    }

    pub(crate) fn remote_sessions_stamper(
        &self,
    ) -> crate::daemon::pane_continuity::generation::RemoteSessionsStamper {
        crate::daemon::pane_continuity::generation::RemoteSessionsStamper {
            store: Arc::clone(&self.pane_continuity),
            handover: self.handover_manager.clone(),
            epoch: self.epoch,
            remote_sessions: self.remote_sessions_path.clone(),
        }
    }

    pub async fn persist_remote_sessions_at(&self, path: PathBuf) -> Result<(), String> {
        Self::checkpoint_remote_sessions(
            path,
            Arc::clone(&self.remote_persistence_lock),
            Arc::clone(self.terminal_service.remote()),
            Arc::clone(&self.session_metadata),
        )
        .await?;
        self.remote_sessions_stamper().stamp().await;
        Ok(())
    }

    /// Single ownership-agnostic checkpoint used by explicit saves and watcher
    /// checkpoints alike. The durable snapshot is ADDITIVE: prior records are
    /// preserved (a draining predecessor or a successor daemon may own sessions
    /// this runtime has never seen), locally owned records win on id conflict.
    /// Record removal happens only through `remove_persisted_remote_record`, the
    /// targeted teardown path with positive evidence that a session ended.
    async fn checkpoint_remote_sessions(
        path: PathBuf,
        lock: Arc<tokio::sync::Mutex<()>>,
        runtime: Arc<crate::terminal::remote::RemoteRuntime>,
        metadata: Arc<RwLock<SessionMetaTable>>,
    ) -> Result<(), String> {
        let _guard = lock.lock().await;
        // Read failures must never become destructive writes: an unreadable or
        // mis-shaped durable snapshot aborts the checkpoint so the prior bytes
        // survive for diagnosis and the next attempt.
        //
        // The flock sidecar spans the whole read-modify-write: during a drain
        // chain two live daemons share one durable file, and the in-process tokio
        // mutex cannot serialize across processes.
        let sidecar = path.with_extension("lock");
        let read_path = path.clone();
        let (durable_records, _file_lock) = ferryx_foundation::blocking::run_blocking(move || {
            let file_lock = RemoteSnapshotFileLock::acquire(&sidecar).map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(format!(
                    "Failed to lock durable remote snapshot: {error}"
                ))
            })?;
            let records = {
                let Some(mut persisted) = load_session_from_path(&read_path)? else {
                    return Ok((Vec::new(), file_lock));
                };
                let value = persisted.extra.remove("remoteSessions").ok_or_else(|| {
                    ferryx_foundation::ipc_error::IpcError::internal(
                        "durable remote snapshot is missing the remoteSessions key",
                    )
                })?;
                serde_json::from_value::<Vec<DurableRemoteSession>>(value).map_err(|error| {
                    ferryx_foundation::ipc_error::IpcError::internal(format!(
                        "durable remote snapshot failed to decode: {error}"
                    ))
                })?
            };
            Ok::<_, ferryx_foundation::ipc_error::IpcError>((records, file_lock))
        })
        .await
        .map_err(|error| error.to_string())?;
        let records: Vec<_> = runtime
            .list()
            .iter()
            .filter_map(|id| {
                runtime.details(id).map(|d| DurableRemoteSession {
                    descriptor: d.descriptor,
                    metadata: metadata.read().get(id).cloned(),
                    terminal: d.state == crate::terminal::remote::RemoteConnectionState::Expired,
                })
            })
            .collect();
        let mut merged: std::collections::BTreeMap<String, DurableRemoteSession> =
            std::collections::BTreeMap::new();
        for record in durable_records {
            merged.insert(record.descriptor.backend_session_id.clone(), record);
        }
        for mut record in records {
            // Terminal evidence is absorbing, including across daemon checkpoints.
            record.terminal |= merged
                .get(&record.descriptor.backend_session_id)
                .is_some_and(|prior| prior.terminal);
            merged.insert(record.descriptor.backend_session_id.clone(), record);
        }
        let records: Vec<DurableRemoteSession> = merged.into_values().collect();
        ferryx_foundation::blocking::run_blocking(move || {
            // Hold the cross-process lock (acquired above, moved in here) across
            // the write so no other daemon interleaves a snapshot replacement.
            let _held = _file_lock;
            let mut session = crate::session::PersistedWorkspaceSession {
                version: 3,
                ..Default::default()
            };
            session.extra.insert(
                "remoteSessions".into(),
                serde_json::to_value(records)
                    .map_err(|e| ferryx_foundation::ipc_error::IpcError::internal(e.to_string()))?,
            );
            save_session_to_path(&path, &session)
        })
        .await
        .map_err(|e| e.to_string())
    }

    /// Commit terminal evidence before removing a controller or publishing exit.
    /// A later deletion failure leaves this record as a restart-safe obligation.
    async fn mark_remote_terminal(
        path: PathBuf,
        lock: Arc<tokio::sync::Mutex<()>>,
        descriptor: crate::terminal::remote::RemoteSessionDescriptor,
    ) -> Result<(), String> {
        let _guard = lock.lock().await;
        ferryx_foundation::blocking::run_blocking(move || {
            let _file_lock = RemoteSnapshotFileLock::acquire(&path.with_extension("lock"))
                .map_err(|error| {
                    ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
                })?;
            let mut persisted = load_session_from_path(&path)?.unwrap_or_default();
            let value = persisted
                .extra
                .remove("remoteSessions")
                .unwrap_or_else(|| serde_json::json!([]));
            let mut records: Vec<DurableRemoteSession> =
                serde_json::from_value(value).map_err(|error| {
                    ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
                })?;
            if let Some(record) = records.iter_mut().find(|record| {
                record.descriptor.backend_session_id == descriptor.backend_session_id
            }) {
                record.terminal = true;
            } else {
                records.push(DurableRemoteSession {
                    descriptor,
                    metadata: None,
                    terminal: true,
                });
            }
            persisted.extra.insert(
                "remoteSessions".into(),
                serde_json::to_value(records).map_err(|error| {
                    ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
                })?,
            );
            save_session_to_path(&path, &persisted)
        })
        .await
        .map_err(|error| error.to_string())
    }

    /// Targeted durable-record removal used by the session teardown path.
    /// Removal carries positive evidence that this exact session ended, so it
    /// deletes exactly one record and never rewrites predecessor/successor
    /// entries it knows nothing about.
    pub async fn remove_persisted_remote_record(
        path: PathBuf,
        lock: Arc<tokio::sync::Mutex<()>>,
        session_id: String,
    ) -> Result<(), String> {
        Self::remove_persisted_remote_records_batch(path, lock, vec![session_id]).await
    }

    /// Batched durable-record removal used during startup recovery.
    /// Acquires the persistence lock and file lock once, parses the snapshot once,
    /// prunes all requested session IDs in a single pass, and performs at most one
    /// atomic write + `sync_all` regardless of how many terminal records are pruned.
    pub async fn remove_persisted_remote_records_batch(
        path: PathBuf,
        lock: Arc<tokio::sync::Mutex<()>>,
        session_ids: Vec<String>,
    ) -> Result<(), String> {
        if session_ids.is_empty() {
            return Ok(());
        }
        let _guard = lock.lock().await;
        let sidecar = path.with_extension("lock");
        ferryx_foundation::blocking::run_blocking(move || {
            let _file_lock = RemoteSnapshotFileLock::acquire(&sidecar).map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(format!(
                    "Failed to lock durable remote snapshot: {error}"
                ))
            })?;
            let Some(mut persisted) = load_session_from_path(&path)? else {
                return Ok(());
            };
            let Some(value) = persisted.extra.remove("remoteSessions") else {
                return Ok(());
            };
            let mut records: Vec<DurableRemoteSession> =
                serde_json::from_value(value).map_err(|error| {
                    ferryx_foundation::ipc_error::IpcError::internal(format!(
                        "durable remote snapshot failed to decode: {error}"
                    ))
                })?;
            let ids_to_remove: std::collections::HashSet<&str> =
                session_ids.iter().map(String::as_str).collect();
            let before = records.len();
            records.retain(|record| {
                !ids_to_remove.contains(record.descriptor.backend_session_id.as_str())
            });
            if records.len() == before {
                return Ok(());
            }
            let mut session = crate::session::PersistedWorkspaceSession {
                version: 3,
                ..Default::default()
            };
            session.extra.insert(
                "remoteSessions".into(),
                serde_json::to_value(records)
                    .map_err(|e| ferryx_foundation::ipc_error::IpcError::internal(e.to_string()))?,
            );
            save_session_to_path(&path, &session)
        })
        .await
        .map_err(|error| error.to_string())
    }

    pub async fn restore_remote_sessions_at(&self, path: PathBuf) -> Result<(), String> {
        let _recovery = self.session_router.recovery_lock.lock().await;
        self.ensure_agent_sink();
        self.migrate_legacy_remote_persistence(&path).await?;
        if let Some(dir) = path.parent().map(Path::to_path_buf) {
            // Off the restore path: a large backlog of markers must not delay session recovery.
            ferryx_foundation::task::spawn(ferryx_foundation::blocking::run_blocking(move || {
                let removed =
                    sweep_stale_remote_requests(&dir, REMOTE_REQUEST_TTL, SystemTime::now());
                if removed > 0 {
                    tracing::info!(removed, "swept stale remote spawn request markers");
                }
                Ok(())
            }));
        }
        let paired_path = path.with_file_name("paired_descriptors.json");
        self.terminal_service.paired().set_store_path(paired_path);
        let read_path = path.clone();
        let records: Vec<DurableRemoteSession> =
            ferryx_foundation::blocking::run_blocking(move || {
                let value = load_session_from_path(&read_path)?
                    .and_then(|mut s| s.extra.remove("remoteSessions"))
                    .unwrap_or_else(|| serde_json::json!([]));
                serde_json::from_value(value)
                    .map_err(|e| ferryx_foundation::ipc_error::IpcError::internal(e.to_string()))
            })
            .await
            .map_err(|e| e.to_string())?;
        let mut terminal_ids_to_remove: Vec<String> = Vec::new();
        for mut record in records {
            if self
                .terminal_service
                .remote()
                .contains(&record.descriptor.backend_session_id)
            {
                continue;
            }
            if record.terminal {
                // The pane keeps this id after a daemon restart and asks about it before it can
                // resume. Publish the retained exit evidence before the record is deleted, so the
                // answer is "expired" rather than "never heard of it".
                let id = record.descriptor.backend_session_id.clone();
                self.terminal_service.remote().record_settled(
                    &id,
                    crate::terminal::remote::RemoteSessionDetails {
                        descriptor: record.descriptor.clone(),
                        state: crate::terminal::remote::RemoteConnectionState::Expired,
                        generation: 0,
                        attempts: 0,
                        failure: Some(crate::terminal::remote::RemoteFailure::new(
                            crate::terminal::remote::RemoteFailureKind::Expired,
                            "Remote target exited before this daemon started",
                        )),
                        replay_gap: None,
                        pid: None,
                    },
                );
                // Defer disk deletion to a single batched rewrite after the loop so N
                // terminal records incur 1 flock + 1 JSON rewrite + 1 sync_all instead of N.
                terminal_ids_to_remove.push(record.descriptor.backend_session_id);
                continue;
            }
            // A new daemon has no hub backlog. Replay retained remote output from zero;
            // Attach emits a reset boundary instead of treating old local sequences as cursors.
            record.descriptor.remote_cursor = crate::ssh::bridge::RemoteCursor(0);
            let id = record.descriptor.backend_session_id.clone();
            if self
                .session_router
                .find_legacy_peer_for_session(&id)
                .is_some()
            {
                continue;
            }
            self.session_router.register_workspace(
                &id,
                &record.descriptor.config.project_id,
                Some(self.ssh_store_path.clone()),
            );
            let baseline = DurableRemoteSession {
                descriptor: record.descriptor.clone(),
                metadata: record.metadata.clone(),
                terminal: false,
            };
            if let Some(meta) = record.metadata {
                self.session_metadata.write().insert(id.clone(), meta);
            }
            let (restore_cols, restore_rows) = (record.descriptor.cols, record.descriptor.rows);
            if let Err(error) = self
                .terminal_service
                .remote()
                .restore_background(record.descriptor)
            {
                tracing::warn!(%id, %error, "Skipping failed remote session restore");
                self.session_router.remove_workspace(&id);
                self.session_metadata.write().remove(&id);
                continue;
            }
            // Recorded only after a successful restore: a failed one leaves no session behind,
            // and a geometry entry for it would leak and give a stale baseline if the id is
            // ever reused.
            if restore_cols > 0 && restore_rows > 0 {
                self.record_desktop_geometry(&id, restore_cols, restore_rows);
            }
            self.watch_remote_session_with_baseline(&id, Some(baseline))?;
            self.watch_agent_session(&id);
        }
        if !terminal_ids_to_remove.is_empty() {
            // Cleanup may fail again; retained terminal evidence must never restore.
            if let Err(error) = Self::remove_persisted_remote_records_batch(
                path.clone(),
                Arc::clone(&self.remote_persistence_lock),
                terminal_ids_to_remove,
            )
            .await
            {
                tracing::warn!(%error, "Retaining terminal remote cleanup obligation");
            }
        }
        // Covers the legacy migration and the terminal record removals above.
        self.remote_sessions_stamper().stamp().await;
        Ok(())
    }

    /// One-time relocation of remote persistence out of the reboot-volatile runtime dir.
    ///
    /// `get_runtime_dir()` lives under `/tmp`, which the OS wipes on reboot: the daemon then
    /// restored zero remote descriptors even though the host-side helper daemons (and their
    /// PTYs) were still alive. The durable location is derived from the machine identity dir.
    /// Copy rather than move, so a predecessor daemon still reading the legacy file keeps it.
    async fn migrate_legacy_remote_persistence(&self, path: &Path) -> Result<(), String> {
        // Test builds run against isolated fixtures: never pull the developer's live
        // /tmp runtime state into them. The migration test points FERRYX_RUNTIME_DIR at
        // its own fake runtime directory, which is exactly this opt-in.
        #[cfg(feature = "test-support")]
        if std::env::var_os("FERRYX_RUNTIME_DIR").is_none() {
            return Ok(());
        }
        let _guard = self.remote_persistence_lock.lock().await;
        let legacy_dir = crate::daemon::get_runtime_dir();
        let targets = [
            (legacy_dir.join("remote_sessions.json"), path.to_path_buf()),
            (
                legacy_dir.join("paired_descriptors.json"),
                path.with_file_name("paired_descriptors.json"),
            ),
        ];
        let sidecar = path.with_extension("lock");
        ferryx_foundation::blocking::run_blocking(move || {
            // The flock sidecar serializes against successor checkpoints that
            // publish valid snapshots concurrently (handover boot overlap).
            let sidecar_lock = RemoteSnapshotFileLock::acquire(&sidecar).map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(format!(
                    "Failed to lock durable remote persistence for migration: {error}"
                ))
            })?;
            for (legacy, durable) in targets {
                if legacy == durable || !legacy.is_file() {
                    continue;
                }
                // A durable snapshot that parses is authoritative. An unparseable
                // leftover from an interrupted previous migration must not suppress
                // re-migration: after a reboot the volatile source may be all that
                // is left, and a partial file would parse as zero records.
                let durable_parses = std::fs::read(&durable)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                    .is_some();
                if durable_parses {
                    continue;
                }
                if let Some(parent) = durable.parent() {
                    fs::create_dir_all(parent).map_err(|error| {
                        ferryx_foundation::ipc_error::IpcError::internal(format!(
                            "Failed to create durable remote persistence directory {}: {error}",
                            parent.display()
                        ))
                    })?;
                }
                // Stage, fsync, then atomically publish, so an interrupted copy can
                // never leave a half-written durable snapshot behind.
                let staging =
                    durable.with_extension(format!("json.migrating-{}", std::process::id()));
                let publish = || -> std::io::Result<()> {
                    fs::copy(&legacy, &staging)?;
                    let staged = fs::File::open(&staging)?;
                    staged.sync_all()?;
                    drop(staged);
                    fs::rename(&staging, &durable)?;
                    // Complete the durable-publication sequence: the rename must be
                    // durable itself before the sidecar lock is released.
                    //
                    // The parent-directory fsync is unix-only: Windows does not permit
                    // opening a directory as a file, so `File::open(parent)` fails there
                    // and would turn an already-published rename into an error. On
                    // non-unix the rename is already ordered by the filesystem and the
                    // staged bytes were fsynced above.
                    #[cfg(unix)]
                    if let Some(parent) = durable.parent() {
                        fs::File::open(parent)?.sync_all()?;
                    }
                    Ok(())
                };
                publish().map_err(|error| {
                    let _ = fs::remove_file(&staging);
                    ferryx_foundation::ipc_error::IpcError::internal(format!(
                        "Failed to migrate {} to {}: {error}",
                        legacy.display(),
                        durable.display()
                    ))
                })?;
            }
            drop(sidecar_lock);
            Ok(())
        })
        .await
        .map_err(|error| error.to_string())
    }

    pub fn watch_remote_session_with_baseline(
        &self,
        id: &str,
        initial_checkpointed: Option<DurableRemoteSession>,
    ) -> Result<(), String> {
        let mut rx = self
            .terminal_service
            .remote()
            .subscribe(id)
            .map_err(|e| e.to_string())?;
        let tx = self.remote_event_tx.clone();
        let runtime = Arc::downgrade(self.terminal_service.remote());
        let metadata = self.session_metadata.clone();
        let path = self.remote_sessions_path.clone();
        let lock = self.remote_persistence_lock.clone();
        let cleanup_session_id = id.to_string();
        let terminals = Arc::downgrade(&self.terminal_service);
        let handover = self.handover_manager.clone();
        let stamper = self.remote_sessions_stamper();
        let claims = self.provider_session_claims.clone();
        let spawn_cache = self.spawn_idempotency_cache.clone();
        let epoch = self.epoch.to_string();
        #[cfg(feature = "test-support")]
        let barrier = SETTLEMENT_TEST_BARRIER.try_with(Arc::clone).ok();
        let mut record_removable = false;
        let mut released_locally = false;
        let mut last_checkpointed: Option<DurableRemoteSession> =
            initial_checkpointed.map(|durable| durable.checkpoint_key());
        let mut last_sent_status: Option<crate::terminal::remote_status_key::RemoteStatusKey> =
            None;
        ferryx_foundation::task::spawn(async move {
            loop {
                let details = rx.borrow_and_update().clone();
                // A naturally expired session keeps the subscription sender alive, so the
                // loop would never reach the teardown below without this explicit check.
                let (expired, vanished) = match runtime.upgrade() {
                    Some(runtime) => (
                        details.state == crate::terminal::remote::RemoteConnectionState::Expired,
                        runtime.details(cleanup_session_id.as_str()).is_none(),
                    ),
                    // The runtime itself is gone (daemon teardown): keep durable
                    // records so a restart can restore them.
                    None => (false, false),
                };
                if expired || vanished {
                    if expired {
                        let Some(runtime) = runtime.upgrade() else {
                            break;
                        };
                        let Ok(_settlement) = runtime.settlement_gate(&cleanup_session_id).await
                        else {
                            break;
                        };
                        #[cfg(feature = "test-support")]
                        if let Some(barrier) = &barrier {
                            barrier.checkpoint("before_terminal").await;
                        }
                        if !runtime.details(&cleanup_session_id).is_some_and(|current| {
                            current.state == crate::terminal::remote::RemoteConnectionState::Expired
                        }) {
                            // The observed Expired snapshot is not settlement authority.
                            // A late control response or close may have changed ownership.
                            // Keep claims and durable state until the current owner ends.
                            if runtime.contains(&cleanup_session_id) {
                                drop(_settlement);
                                if rx.changed().await.is_err() {
                                    released_locally =
                                        runtime.take_released_local(cleanup_session_id.as_str());
                                    record_removable =
                                        !released_locally && !runtime.contains(&cleanup_session_id);
                                    break;
                                }
                                continue;
                            }
                            released_locally =
                                runtime.take_released_local(cleanup_session_id.as_str());
                            record_removable = !released_locally;
                            break;
                        }
                        loop {
                            match Self::mark_remote_terminal(
                                path.clone(),
                                Arc::clone(&lock),
                                details.descriptor.clone(),
                            )
                            .await
                            {
                                Ok(()) => break,
                                Err(error) => {
                                    tracing::error!(%error, "Remote terminal evidence commit failed; retaining owner");
                                    #[cfg(feature = "test-support")]
                                    if let Some(barrier) = &barrier {
                                        barrier.checkpoint("terminal_failed").await;
                                        continue;
                                    }
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                }
                            }
                        }
                        stamper.stamp().await;
                        #[cfg(feature = "test-support")]
                        if let Some(barrier) = &barrier {
                            barrier.checkpoint("terminal_committed").await;
                        }
                        // Deliver terminal status before dropping the runtime sender. Do not clear
                        // agent_states or startup metadata: the ended pane can still resume its agent.
                        let _ = tx.send(DaemonRemoteEvent {
                            event: "terminal_remote_status".into(),
                            payload: serde_json::json!({"sessionId":cleanup_session_id,"state":details.state,"generation":details.generation,"failure":details.failure,"descriptor":details.descriptor}),
                        });
                        claims
                            .lock()
                            .retain(|_, owner| owner != &cleanup_session_id);
                        spawn_cache
                            .lock()
                            .retain(|_, entry| entry.session_id != cleanup_session_id);
                        let _ = tx.send(DaemonRemoteEvent {
                            event: "terminal_lifecycle".into(),
                            payload: serde_json::json!({"sessionId":cleanup_session_id,"state":"exited","exitCode":null,"reason":details.failure.as_ref().map(|failure| failure.message.as_str()).unwrap_or("Remote session ended"),"incarnation":details.descriptor.client_request_id,"daemonEpoch":epoch}),
                        });
                        #[cfg(feature = "test-support")]
                        if let Some(barrier) = &barrier {
                            barrier.checkpoint("exit_published").await;
                        }
                        loop {
                            match Self::remove_persisted_remote_record(
                                path.clone(),
                                Arc::clone(&lock),
                                cleanup_session_id.clone(),
                            )
                            .await
                            {
                                Ok(()) => break,
                                Err(error) => {
                                    tracing::error!(%error, "Remote terminal cleanup pending; retaining owner");
                                    #[cfg(feature = "test-support")]
                                    if let Some(barrier) = &barrier {
                                        barrier.checkpoint("cleanup_failed").await;
                                        continue;
                                    }
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                }
                            }
                        }
                        stamper.stamp().await;
                        runtime.settle_ended(&cleanup_session_id);
                        if let (Some(manager), Some(terminals)) =
                            (handover.upgrade(), terminals.upgrade())
                        {
                            manager.check_retirement_if_empty(&terminals);
                        }
                        break;
                    }
                    released_locally = runtime
                        .upgrade()
                        .is_some_and(|rt| rt.take_released_local(cleanup_session_id.as_str()));
                    record_removable = !released_locally;
                    break;
                }
                // Checkpoints share the same additive merge implementation as
                // explicit saves; a local-only snapshot here would erase durable
                // descriptors owned by other daemon generations. Skip rewriting
                // disk when durable persisted fields did not change from the last
                // successful checkpoint (e.g. transient reconnect/state flaps).
                let Some(runtime_arc) = runtime.upgrade() else {
                    break;
                };
                let durable_key = DurableRemoteSession {
                    descriptor: details.descriptor.clone(),
                    metadata: metadata.read().get(&cleanup_session_id).cloned(),
                    terminal: false,
                }
                .checkpoint_key();
                if last_checkpointed.as_ref() != Some(&durable_key) {
                    match Self::checkpoint_remote_sessions(
                        path.clone(),
                        Arc::clone(&lock),
                        runtime_arc,
                        Arc::clone(&metadata),
                    )
                    .await
                    {
                        Ok(()) => {
                            last_checkpointed = Some(durable_key);
                            stamper.stamp().await;
                        }
                        Err(error) => {
                            tracing::error!(%error, "Remote session checkpoint persistence failed");
                        }
                    }
                }
                // `rx` wakes on every output read; the event carries no cursor, so it is sent only
                // when its own fields changed.
                let status_key = crate::terminal::remote_status_key::RemoteStatusKey::from_parts(
                    &details.state,
                    details.generation,
                    &details.failure,
                    &details.replay_gap,
                    &serde_json::Value::Null,
                );
                if last_sent_status.as_ref() == Some(&status_key) {
                    crate::daemon::perf_counters::increment(
                        crate::daemon::perf_counters::Counter::RemoteEventStatusSuppressed,
                    );
                } else {
                    let _ = tx.send(DaemonRemoteEvent { event: "terminal_remote_status".into(), payload: serde_json::json!({"sessionId":details.descriptor.backend_session_id,"state":details.state,"generation":details.generation,"failure":details.failure,"replayGap":details.replay_gap}) });
                    last_sent_status = Some(status_key);
                }
                if details.state == crate::terminal::remote::RemoteConnectionState::Disconnected {
                    if let (Some(manager), Some(terminals)) =
                        (handover.upgrade(), terminals.upgrade())
                    {
                        manager.check_retirement_if_empty(&terminals);
                    }
                    #[cfg(feature = "test-support")]
                    if let Some(barrier) = &barrier {
                        barrier.checkpoint("disconnected_checked").await;
                    }
                }
                if rx.changed().await.is_err() {
                    // The entry's sender dropped: either the session was cooperatively
                    // released during handover drain (keep durable record, check retirement),
                    // closed out of a live runtime (remove its record), or the whole runtime
                    // is being torn down (keep records for restart).
                    if let Some(runtime) = runtime.upgrade() {
                        released_locally = runtime.take_released_local(cleanup_session_id.as_str());
                        record_removable = !released_locally
                            && runtime.details(cleanup_session_id.as_str()).is_none();
                    }
                    break;
                }
            }
            // The remote session ended (or its runtime was dropped): a forwarding child must
            // never outlive its session, whether or not a close/hibernate path ran.
            if record_removable {
                if let Err(error) =
                    Self::remove_persisted_remote_record(path, lock, cleanup_session_id.clone())
                        .await
                {
                    tracing::error!(%error, "Remote session record removal failed");
                }
                stamper.stamp().await;
                if let (Some(manager), Some(terminals)) = (handover.upgrade(), terminals.upgrade())
                {
                    manager.check_retirement_if_empty(&terminals);
                }
            } else if released_locally {
                if let (Some(manager), Some(terminals)) = (handover.upgrade(), terminals.upgrade())
                {
                    manager.check_retirement_if_empty(&terminals);
                }
            }
        });
        Ok(())
    }

    fn remote_spawn_relative_path(repo_root: &str, root: &str) -> String {
        let norm_repo = repo_root.replace('\\', "/");
        let norm_root = root.replace('\\', "/");

        let repo_parts: Vec<&str> = norm_repo.split('/').filter(|s| !s.is_empty()).collect();
        let root_parts: Vec<&str> = norm_root.split('/').filter(|s| !s.is_empty()).collect();

        if root_parts.len() < repo_parts.len() {
            return String::new();
        }

        let is_windows = (norm_repo.len() >= 2 && norm_repo.as_bytes()[1] == b':')
            || norm_repo.starts_with("//")
            || (norm_root.len() >= 2 && norm_root.as_bytes()[1] == b':')
            || norm_root.starts_with("//");

        for (repo_part, root_part) in repo_parts.iter().zip(root_parts.iter()) {
            if is_windows {
                if repo_part.to_lowercase() != root_part.to_lowercase() {
                    return String::new();
                }
            } else if repo_part != root_part {
                return String::new();
            }
        }

        root_parts[repo_parts.len()..].join("/")
    }

    pub(super) async fn spawn_remote(
        &self,
        // Held for the whole remote spawn so the handover gate covers a remote
        // registered-session lifecycle exactly as it covers a local one.
        _spawn_owner: Option<&super::handover::SpawnOwnerGuard>,
        target: RemoteSpawnTarget,
        request: &str,
        options: SpawnOptions,
        fingerprint: SpawnRequestFingerprint,
    ) -> Result<String, SpawnError> {
        let RemoteSpawnTarget { project, host } = target;
        let SpawnOptions {
            worktree,
            cwd,
            cols,
            rows,
            ..
        } = options;
        let provider_claim = fingerprint.provider_claim.clone();
        self.refuse_unsafe_continue(fingerprint.startup.as_ref())?;
        if let Some(claim) = &provider_claim {
            if let Some(existing_session_id) =
                self.provider_session_claims.lock().get(claim).cloned()
            {
                if matches!(
                    fingerprint.startup,
                    Some(TerminalStartup::AgentContinue { .. })
                ) {
                    if self.session_is_live(&existing_session_id) {
                        return Err(SpawnError::ContinueConflict {
                            existing_session_id,
                        });
                    }
                } else {
                    return Err(SpawnError::AgentSessionConflict {
                        agent_type: claim.agent_type.clone(),
                        provider_key: claim.provider_key,
                        provider_id: claim.provider_id.clone(),
                        existing_session_id,
                    });
                }
            }
        }
        // The target daemon resolves the resume itself; checking it here keeps the typed refusal
        // the desktop already handles.
        match &fingerprint.startup {
            Some(TerminalStartup::AgentResume {
                agent_type,
                provider_session,
                ..
            }) => {
                crate::terminal::shell::resolve_agent_resume_plan(agent_type, provider_session)
                    .map_err(|error| SpawnError::InvalidAgentResume(error.to_string()))?;
            }
            Some(TerminalStartup::AgentContinue {
                agent_type,
                provider_session,
                mode,
            }) => {
                crate::terminal::shell::resolve_agent_continue_plan(
                    agent_type,
                    provider_session,
                    *mode,
                )
                .map_err(|error| match error {
                    crate::terminal::shell::AgentResumeError::ContinueUnsupported(_) => {
                        SpawnError::ContinueUnsupported
                    }
                    other => SpawnError::InvalidAgentResume(other.to_string()),
                })?;
            }
            _ => {}
        }
        let environment = crate::ssh::runtime::detect_for(&host, project.platform)
            .await
            .map_err(SpawnError::Structured)?;
        self.forget_failed_ssh_logins(&host.id);
        if project
            .platform
            .unwrap_or(crate::ssh::runtime::RemotePlatform::Posix)
            != environment.platform
        {
            return Err(SpawnError::Other(
                "Remote platform changed; register the project again".into(),
            ));
        }
        let root = crate::ssh::worktree::resolve_remote_spawn_root(
            environment.platform,
            &project.repo_root,
            worktree.as_ref(),
            cwd.as_deref(),
        )
        .map_err(SpawnError::Structured)?;
        // A new SSH pane lives in the target's own daemon; only panes restored from a persisted
        // helper descriptor still run through the remote helper.
        let paired_hosts = self
            .paired_hosts
            .lock()
            .clone()
            .ok_or_else(|| SpawnError::Other("MACHINE_SERVICE_UNAVAILABLE".into()))?;
        let view = crate::ssh::daemon_route::route(&paired_hosts, &host)
            .await
            .map_err(SpawnError::Structured)?;
        let relative = Self::remote_spawn_relative_path(&project.repo_root, &root);
        let startup =
            crate::terminal::paired_startup::paired_remote_startup(fingerprint.startup.as_ref())
                .map_err(SpawnError::Structured)?;
        let is_agent_launch = matches!(
            startup,
            crate::remote::machine_protocol::Startup::AgentLaunch { .. }
        );
        // The machine's shell setting means what the target platform says it means; an agent
        // startup names its own program, so only a shell pane carries it.
        let shell = matches!(startup, crate::remote::machine_protocol::Startup::Shell)
            .then(|| host.shell_program(Some(environment.platform)))
            .flatten();
        let session = crate::ssh::daemon_route::create_session(
            &paired_hosts,
            &view,
            crate::ssh::daemon_route::DaemonSessionRequest {
                client_request_id: request.into(),
                repo_path: project.repo_root.clone(),
                cwd_relative: (!relative.is_empty()).then_some(relative),
                cols,
                rows,
                startup,
                shell,
            },
        )
        .await
        .map_err(|error| {
            SpawnError::Structured(
                crate::terminal::paired_startup::map_remote_agent_launch_error(
                    error,
                    is_agent_launch,
                ),
            )
        })?;
        self.ensure_agent_sink();
        let id = match self.terminal_service.paired().get_or_rearm(
            crate::terminal::paired_daemon::Descriptor {
                host_id: view.host_id.clone(),
                generation: view.generation,
                target: session.target.clone(),
                after_sequence: None,
            },
            self.terminal_service.output_hub().clone(),
            paired_hosts.clone(),
            Some((cols, rows)),
        ) {
            Ok((id, _)) => id,
            Err(error) => {
                if let Err(close) = crate::ssh::daemon_route::close_session(
                    &paired_hosts,
                    &view.host_id,
                    view.generation,
                    &session.target,
                    false,
                )
                .await
                {
                    tracing::warn!(host_id = %view.host_id, code = %close.code, "Failed to close an untaken SSH daemon session");
                }
                return Err(SpawnError::Structured(
                    ferryx_paired_host_runtime::client_error_map::map_client_error(
                        &error,
                        Some(&view.host_id),
                        Some(view.generation),
                    ),
                ));
            }
        };
        // The spawn size is the desktop baseline until a desktop resize replaces it. Without
        // it a phone resize has nothing to restore to when the desktop never resized, and
        // teardown silently leaves the pane at the phone's geometry.
        self.record_desktop_geometry(&id, cols, rows);
        self.session_metadata.write().insert(
            id.clone(),
            StoredSessionMeta {
                created_at_unix_ms: Some(unix_ms_now()),
                launch_profile: None,
                pane_name: None,
                lineage: None,
                continuity_not_saved: false,
                spawned_agent: None,
                client_request_id: request.into(),
                machine_session: None,
                workspace_id: project.workspace_id.clone(),
                worktree,
                cwd: PathBuf::from(root),
                provider_claim: provider_claim.clone(),
                spawn_fingerprint: fingerprint,
            },
        );
        if let Some(claim) = provider_claim {
            self.provider_session_claims
                .lock()
                .insert(claim, id.clone());
        }
        self.session_router.register_workspace(
            &id,
            &project.workspace_id,
            Some(self.ssh_store_path.clone()),
        );
        // The in-memory record above is lost on a restart while the target PTY lives on, so the
        // pane's project is also kept on disk; without it Remove Project could not find the pane.
        let panes = self.paired_ssh_panes_path();
        let (pane, workspace) = (id.clone(), project.workspace_id.clone());
        if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
            super::paired_ssh_panes::insert(&panes, &pane, &workspace)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        {
            if let Err(close) = self.handle_close(&id).await {
                tracing::warn!(session_id = %id, %close, "Failed to close an SSH pane whose ownership could not be recorded");
            }
            return Err(SpawnError::Structured(error));
        }
        Ok(id)
    }

    pub(super) fn paired_ssh_panes_path(&self) -> PathBuf {
        self.remote_sessions_path
            .with_file_name("paired_ssh_panes.json")
    }

    /// Pane id -> `ssh:` workspace id of the panes opened here on a session another desktop
    /// created. Removing the project detaches them; only a close the user asks for ends them.
    pub(super) fn adopted_ssh_panes_path(&self) -> PathBuf {
        self.remote_sessions_path
            .with_file_name("paired_ssh_adopted_panes.json")
    }

    /// Drops the durable project record of a paired pane once nothing runs behind it. Only paired
    /// ids can have one. Best effort: the pane is closed either way, so an unreadable record file
    /// (which refuses every write) must not fail the close of this or any other paired pane.
    pub(super) async fn forget_paired_ssh_pane(&self, session_id: &str) {
        if !crate::terminal::paired_runtime::Runtime::owns(session_id) {
            return;
        }
        let (panes, pane) = (self.paired_ssh_panes_path(), session_id.to_owned());
        let aliases = self.paired_ssh_aliases_path();
        let adopted = self.adopted_ssh_panes_path();
        match ferryx_foundation::blocking::run_blocking(move || {
            let drop_records = || -> Result<Vec<String>, String> {
                super::paired_ssh_panes::remove(&panes, &pane)?;
                let former = super::paired_ssh_panes::remove_aliases_of(&aliases, &pane)?;
                for old in &former {
                    super::paired_ssh_panes::remove(&panes, old)?;
                    super::paired_ssh_panes::remove(&adopted, old)?;
                }
                super::paired_ssh_panes::remove(&adopted, &pane)?;
                Ok(former)
            };
            drop_records().map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        {
            // A move interrupted after its commit leaves the former descriptor behind.
            Ok(former) => {
                for old in former {
                    self.terminal_service.paired().remove_descriptor(&old);
                }
            }
            Err(error) => {
                tracing::warn!(%session_id, error = %error.message, "Could not drop the SSH pane record of a closed pane");
            }
        }
    }

    /// Former pane id -> current pane id, for SSH panes the target daemon restored.
    pub(super) fn paired_ssh_aliases_path(&self) -> PathBuf {
        self.remote_sessions_path
            .with_file_name("paired_ssh_aliases.json")
    }

    /// Serializes a pane's move to a restored session against a close under the same id.
    ///
    /// Lock order: `spawn_lock`, then a pane lock, then a host's close gate. Never wait for
    /// `spawn_lock` while holding a pane lock: reading an SSH layout can rebind a pane, which
    /// takes both, so layouts are not read under either.
    async fn lock_ssh_pane(&self, session_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = Arc::clone(
            self.ssh_pane_moves
                .lock()
                .entry(session_id.to_owned())
                .or_default(),
        );
        lock.lock_owned().await
    }

    /// Drops the proxy an unfinished move created, leaving the old pane for the next probe to move.
    pub(super) async fn abandon_ssh_proxy(&self, session_id: &str) {
        let paired = self.terminal_service.paired();
        if let Err(detach) = paired.detach(session_id).await {
            tracing::warn!(%session_id, %detach, "Could not stop the proxy of an unrecorded SSH pane");
        }
        paired.remove_descriptor(session_id);
    }

    /// The id that now stands for `session_id`. For closing only: input and attach addressed to a
    /// replaced id are never redirected.
    pub(super) async fn current_pane_id(&self, session_id: &str) -> String {
        let current = self.pane_records.current_id(session_id);
        if !crate::terminal::paired_runtime::Runtime::owns(&current) {
            return current;
        }
        self.paired_ssh_alias(&current).await.unwrap_or(current)
    }

    /// [`Self::current_pane_id`] for a close, which never follows a pane to a session it does
    /// not own.
    pub(super) async fn close_pane_id(&self, session_id: &str) -> String {
        let own = self.pane_records.closable_id(session_id);
        if !crate::terminal::paired_runtime::Runtime::owns(&own) {
            return own;
        }
        self.paired_ssh_alias(&own).await.unwrap_or(own)
    }

    /// The pane that replaced `session_id`, while its proxy descriptor is still held.
    async fn paired_ssh_alias(&self, session_id: &str) -> Option<String> {
        let (aliases, pane) = (self.paired_ssh_aliases_path(), session_id.to_owned());
        ferryx_foundation::blocking::run_blocking(move || {
            super::paired_ssh_panes::load(&aliases)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .ok()?
        .remove(&pane)
        .filter(|current| self.terminal_service.paired().descriptor(current).is_some())
    }

    fn replaced_ssh_status(
        &self,
        current: &str,
        continuity: Option<crate::daemon::protocol::PaneContinuity>,
    ) -> Option<crate::terminal::paired_runtime::PairedSessionStatus> {
        let descriptor = self.terminal_service.paired().descriptor(current)?;
        Some(crate::terminal::paired_runtime::PairedSessionStatus {
            state: crate::terminal::remote::RemoteConnectionState::Reconnecting,
            generation: 0,
            failure: None,
            ended_on_target: None,
            continuity: None,
            replacement: Some(
                ferryx_daemon_client::terminal::paired_runtime::PairedReplacement {
                    session_id: current.to_owned(),
                    daemon_epoch: descriptor.target.daemon_epoch.0.to_string(),
                    incarnation: crate::remote::machine_protocol::proxy_incarnation(current),
                    continuity,
                },
            ),
        })
    }

    /// The status of an SSH pane whose target session is gone or already replaced. The target
    /// daemon restores its own panes, so this follows its answer: the pane moves to the restored
    /// session, waits while the target restores or cannot be asked, or is reported as ended
    /// without a client resume. `None` keeps the proxy's own status, which is all a pane of a
    /// target that does not restore panes ever gets. A pane another device controls hears nothing
    /// from its target, so it is looked up too, and keeps its refusal while it still runs there.
    pub(super) async fn restored_ssh_pane_status(
        &self,
        session_id: &str,
        outcome: Option<&crate::terminal::paired_runtime::PairedRecoveryOutcome>,
    ) -> Option<crate::terminal::paired_runtime::PairedSessionStatus> {
        use crate::ssh::daemon_route::{self, LostSession};
        use crate::terminal::paired_runtime::PairedSessionStatus;
        use crate::terminal::remote::{RemoteConnectionState, RemoteFailure, RemoteFailureKind};
        use ferryx_daemon_client::terminal::paired_runtime::is_remote_session_gone_code;
        if let Some(current) = self.paired_ssh_alias(session_id).await {
            return self.replaced_ssh_status(&current, None);
        }
        let refusal = outcome?.blocked_reason.as_deref()?;
        let held = refusal == "CONTROL_CONFLICT";
        if !held && !is_remote_session_gone_code(refusal) {
            return None;
        }
        let descriptor = self.paired_ssh_descriptor(session_id).await?;
        let service = self.paired_hosts.lock().clone()?;
        let waiting = PairedSessionStatus {
            state: RemoteConnectionState::Reconnecting,
            generation: 0,
            failure: None,
            replacement: None,
            ended_on_target: None,
            continuity: None,
        };
        let (host_id, generation) = (&descriptor.host_id, descriptor.generation);
        let list = || daemon_route::list_target_sessions(&service, host_id, generation);
        // A held pane is asked about again and again while nothing happens to it, so all of a
        // host's share one list.
        let listed = if held {
            self.held_ssh_lists.get(host_id, generation, list).await
        } else {
            list().await
        };
        let found = match &listed {
            Some(sessions) => {
                daemon_route::locate_lost_session(
                    &service,
                    host_id,
                    generation,
                    &descriptor.target,
                    sessions,
                )
                .await
            }
            None => LostSession::Pending,
        };
        match found {
            LostSession::Replaced(session) => {
                match self.rebind_paired_ssh_pane(session_id, &session).await {
                    Ok(current) => self.replaced_ssh_status(&current, session.continuity.clone()),
                    Err(error) => {
                        tracing::warn!(%session_id, error = %error.message, "Could not move an SSH pane to the session its target restored");
                        (!held).then_some(waiting)
                    }
                }
            }
            LostSession::Pending => (!held).then_some(waiting),
            LostSession::Gone {
                target_restores: true,
                ended,
                continuity,
            } => Some(PairedSessionStatus {
                ended_on_target: ended,
                continuity,
                state: RemoteConnectionState::Expired,
                // Not an `expired` failure: that would make the client resume the pane.
                failure: Some(RemoteFailure::new(RemoteFailureKind::Disconnected, refusal)),
                ..waiting
            }),
            LostSession::Gone {
                target_restores: false,
                ..
            } => None,
        }
    }

    /// Moves an SSH pane from its lost target session to `session`: a proxy and its durable
    /// descriptor for the new target, then every record of the pane, then the old proxy goes.
    /// Nothing on disk names the new id before its descriptor is there, and the alias write is the
    /// commit: before it the old pane is intact, after it the old id resolves to the new one.
    /// Returns the new pane id; a second caller gets the same one.
    pub async fn rebind_paired_ssh_pane(
        &self,
        old: &str,
        session: &crate::remote::machine_protocol::Session,
    ) -> Result<String, ferryx_foundation::ipc_error::IpcError> {
        use ferryx_foundation::ipc_error::IpcError;
        let _spawn_guard = Arc::clone(&self.spawn_lock).lock_owned().await;
        let _moving = self.lock_ssh_pane(old).await;
        if let Some(current) = self.paired_ssh_alias(old).await {
            return Ok(current);
        }
        let descriptor = self
            .paired_ssh_descriptor(old)
            .await
            .ok_or_else(|| IpcError::internal("SSH pane is closed"))?;
        let service = self
            .paired_hosts
            .lock()
            .clone()
            .ok_or_else(|| IpcError::internal("MACHINE_SERVICE_UNAVAILABLE"))?;
        let (cols, rows) = self
            .desktop_geometries
            .lock()
            .get(old)
            .map_or((session.cols, session.rows), |size| (size.cols, size.rows));
        self.ensure_agent_sink();
        let paired = self.terminal_service.paired();
        let (current, _) = paired
            .get_or_rearm(
                crate::terminal::paired_daemon::Descriptor {
                    host_id: descriptor.host_id,
                    generation: descriptor.generation,
                    target: session.target.clone(),
                    after_sequence: None,
                },
                self.terminal_service.output_hub().clone(),
                service,
                Some((cols, rows)),
            )
            .map_err(|error| IpcError::internal(error.code))?;
        if let Err(error) = paired.persist_descriptors().await {
            self.abandon_ssh_proxy(&current).await;
            return Err(IpcError::internal(error));
        }
        let workspace = self
            .session_metadata
            .read()
            .get(old)
            .map(|meta| meta.workspace_id.clone());
        let (panes, aliases) = (self.paired_ssh_panes_path(), self.paired_ssh_aliases_path());
        let adopted = self.adopted_ssh_panes_path();
        let (from, to, known) = (old.to_owned(), current.clone(), workspace.clone());
        let recorded = ferryx_foundation::blocking::run_blocking(move || {
            let record = || -> Result<Option<String>, String> {
                let workspace = match known {
                    Some(workspace) => Some(workspace),
                    None => super::paired_ssh_panes::load(&panes)?.remove(&from),
                };
                if let Some(mark) = super::paired_ssh_panes::load(&adopted)?.get(&from) {
                    super::paired_ssh_panes::insert(&adopted, &to, mark)?;
                } else if super::paired_ssh_panes::load(&panes)?.contains_key(&from) {
                    // What replaces a pane of this desktop is its own too, even when a layout
                    // read opened the replacement first and took it for another desktop's.
                    super::paired_ssh_panes::remove(&adopted, &to)?;
                }
                if let Some(workspace) = &workspace {
                    super::paired_ssh_panes::insert(&panes, &to, workspace)?;
                }
                if let Err(error) = super::paired_ssh_panes::replace(&aliases, &from, &to) {
                    super::paired_ssh_panes::remove(&panes, &to)?;
                    return Err(error);
                }
                // Past the commit: a record left under the old id goes when the pane closes.
                if let Err(error) = super::paired_ssh_panes::remove(&panes, &from)
                    .and_then(|()| super::paired_ssh_panes::remove(&adopted, &from))
                {
                    tracing::warn!(session_id = %from, %error, "Kept the record of a replaced SSH pane");
                }
                Ok(workspace)
            };
            record().map_err(IpcError::internal)
        })
        .await;
        let workspace = match recorded {
            Ok(workspace) => workspace,
            Err(error) => {
                self.abandon_ssh_proxy(&current).await;
                return Err(error);
            }
        };
        {
            let mut metadata = self.session_metadata.write();
            if let Some(meta) = metadata.remove(old) {
                if let Some(claim) = meta.provider_claim.clone() {
                    self.provider_session_claims
                        .lock()
                        .insert(claim, current.clone());
                }
                metadata.insert(current.clone(), meta);
            }
        }
        if let Some(workspace) = workspace {
            self.session_router.register_workspace(
                &current,
                &workspace,
                Some(self.ssh_store_path.clone()),
            );
        }
        self.record_desktop_geometry(&current, cols, rows);
        self.release_session_ownership(old);
        if let Err(error) = self.terminal_service.close_session(old).await {
            tracing::warn!(session_id = %old, %error, "Could not stop the proxy of a replaced SSH pane");
        }
        paired.remove_descriptor(old);
        if let Err(error) = paired.flush_descriptors().await {
            tracing::error!(%error, "Could not save the descriptor of a restored SSH pane");
        }
        self.session_removed(old);
        self.agent_states.remove(old);
        Ok(current)
    }

    /// Retires the capability minted for `principal` when the pane it was minted for never
    /// started. Idempotent, and keyed by principal, so a retry of a revocation that already
    /// landed does nothing.
    async fn revoke_minted_session_capability(&self, principal: &str) {
        if !self.vault.revoke_session_capability(principal, "").await {
            tracing::warn!(
                principal,
                "A capability minted for a pane that never started could not be revoked"
            );
        }
    }

    /// Revokes a workspace binding and terminates every live session the
    /// daemon owns for it, so remote clients cannot keep using already-spawned
    /// PTYs of a workspace the user removed. Idempotent: unregistering an
    /// unknown workspace (e.g. after a daemon restart) succeeds as a no-op.
    pub async fn handle_unregister_workspace(&self, workspace_id: &str) -> Result<(), String> {
        // One already being finished ends first: it would drop the record made here.
        let recorded = self
            .pane_continuity
            .layouts()
            .removals
            .contains(workspace_id);
        let _finishing = if recorded {
            Some(self.recovery.finishing_removals.lock().await)
        } else {
            None
        };
        let _spawn_guard = Arc::clone(&self.spawn_lock).lock_owned().await;
        // SSH owns a separate inventory, but still needs the session cleanup
        // below. Never send remote identities through the local catalog gate.
        if !crate::ssh::projects::is_remote(workspace_id) {
            let _listing = self.recovery.project_list.lock().await;
            // Stays when the catalog write fails: that write may still have reached the disk.
            self.record_removal(workspace_id).await?;
            let workspaces = Arc::clone(&self.workspace_service);
            let workspace = workspace_id.to_string();
            ferryx_foundation::blocking::run_blocking(move || {
                workspaces
                    .unregister(&workspace)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await
            .map_err(|error| error.to_string())?;
        }
        // Only once the catalog has dropped the project: a removal that fails or is cut off before
        // that leaves the project with its layout. One cut off or failing here keeps its record
        // and is finished from it.
        self.refuse_layouts_of(workspace_id).await;
        self.forget_workspace_panes(workspace_id).await?;
        self.clear_removals([workspace_id.to_owned()].into()).await
    }

    /// Forgets the layouts of a workspace and closes its panes; see
    /// [`Self::close_workspace_sessions`] for what the caller has to hold.
    /// A failed layout write is reported after the sessions are closed, so it strands none of them.
    async fn forget_workspace_panes(&self, workspace_id: &str) -> Result<(), String> {
        let forgotten = self.forget_layout(workspace_id).await;
        self.close_workspace_sessions(workspace_id).await?;
        forgotten
    }

    /// Terminates every live session the daemon owns for a workspace and
    /// forgets its layout, but keeps its catalog row: removing a project from
    /// the account sidebar takes it off every machine's sidebar without
    /// unregistering it from any daemon. Idempotent.
    pub async fn handle_close_workspace_sessions(&self, workspace_id: &str) -> Result<(), String> {
        let _spawn_guard = Arc::clone(&self.spawn_lock).lock_owned().await;
        self.forget_workspace_panes(workspace_id).await
    }

    async fn workspace_panes(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<ferryx_remote_gateway::machine_backend::WorkspacePane>, String> {
        let mut cwds: std::collections::BTreeMap<String, Option<PathBuf>> = self
            .session_metadata
            .read()
            .iter()
            .filter(|(_, meta)| meta.workspace_id == workspace_id)
            .map(|(id, meta)| (id.clone(), Some(meta.cwd.clone())))
            .collect();
        for id in self.pane_records.open_ids_of(workspace_id) {
            if let Some(record) = self.pane_records.get(&id) {
                cwds.entry(id).or_insert(Some(PathBuf::from(record.cwd)));
            }
        }
        // The supervisor's panes are not the project's: no worktree delete counts or ends them.
        cwds.retain(|id, _| self.shown_to_people(id));
        if crate::ssh::projects::is_remote(workspace_id) {
            // After a restart only the durable record still ties an SSH pane to its project.
            let panes = self.paired_ssh_panes_path();
            let durable = ferryx_foundation::blocking::run_blocking(move || {
                super::paired_ssh_panes::load(&panes)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await
            .map_err(|error| error.message)?;
            for (id, project) in durable {
                if project == workspace_id {
                    cwds.entry(id).or_insert(None);
                }
            }
        }
        let mut panes: Vec<_> = cwds
            .into_iter()
            .map(
                |(id, cwd)| ferryx_remote_gateway::machine_backend::WorkspacePane {
                    owner_session_id: self
                        .terminal_service
                        .paired()
                        .descriptor(&id)
                        .map(|descriptor| descriptor.target.session_id),
                    held_elsewhere: self
                        .terminal_service
                        .paired()
                        .recovery_outcome(&id)
                        .is_some_and(|outcome| outcome.held_elsewhere()),
                    id,
                    cwd: cwd.filter(|cwd| !cwd.as_os_str().is_empty()),
                    worktree: None,
                    layout_key: None,
                },
            )
            .collect();
        if panes.iter().any(|pane| pane.cwd.is_none()) {
            self.locate_ssh_panes(workspace_id, &mut panes).await;
        }
        Ok(panes)
    }

    /// Ends a pane of this daemon for a user and removes it from every layout.
    async fn end_pane(&self, id: &str) -> Result<(), String> {
        let current = self.close_pane_id(id).await;
        let closed = match self.close_with(&current, true).await {
            // No process: the close still has to be recorded.
            Err(crate::terminal::PtyError::SessionNotFound(_)) => {
                self.close_absent_pane(&current, true).await
            }
            closed => closed.map_err(|error| error.to_string()),
        };
        // A paired session's leaves go once its owner has answered.
        if closed.is_ok() && !crate::terminal::paired_runtime::Runtime::owns(&current) {
            self.remove_panes_of(vec![id.to_owned(), current]).await;
        } else if closed.is_ok() {
            let waiting = self.close_intents().await;
            if waiting.iter().any(|intent| intent.names(&current)) {
                return Err(ferryx_remote_gateway::machine_backend::CLOSE_UNCONFIRMED.into());
            }
        }
        closed
    }

    /// The session half of a workspace removal. The caller holds `spawn_lock`, or a removal record
    /// keeps the workspace out of the catalog, so no spawn can add a session of it meanwhile.
    async fn close_workspace_sessions(&self, workspace_id: &str) -> Result<(), String> {
        let mut owned_sessions: Vec<String> = {
            let metadata = self.session_metadata.read();
            metadata
                .iter()
                // Hidden supervisor, worker, job and helper panes belong to the supervisor's hub,
                // not to the project sidebar: removing the project leaves them running.
                .filter(|(session_id, meta)| {
                    meta.workspace_id == workspace_id
                        && shown_to_people(&metadata, session_id)
                        && !self.pane_records.get(session_id).is_some_and(|record| {
                            super::pane_continuity::records::is_background(&record)
                        })
                })
                .map(|(session_id, _)| session_id.clone())
                .collect()
        };
        // Every session gets its close even when an earlier one fails; the first failure is
        // reported once all were tried, so one unreachable target cannot strand the rest.
        let mut first_error = None;
        if crate::ssh::projects::is_remote(workspace_id) {
            // After a restart only the durable record still ties an SSH pane to its project.
            let panes = self.paired_ssh_panes_path();
            match ferryx_foundation::blocking::run_blocking(move || {
                super::paired_ssh_panes::load(&panes)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await
            {
                Ok(durable) => {
                    for (session_id, project) in durable {
                        if project == workspace_id && !owned_sessions.contains(&session_id) {
                            owned_sessions.push(session_id);
                        }
                    }
                }
                Err(error) => first_error = Some(error.message),
            }
        }
        // A pane with no process is still a pane that could be restored; leave hidden hub panes
        // (such as Background worker records) alone.
        for session_id in self.pane_records.open_ids_of(workspace_id) {
            if self.shown_to_people(&session_id) && !owned_sessions.contains(&session_id) {
                owned_sessions.push(session_id);
            }
        }
        if owned_sessions.is_empty() {
            return first_error.map_or(Ok(()), Err);
        }

        const WORKSPACE_CLOSE_CONCURRENCY: usize = 8;

        enum CloseTarget {
            Local {
                original_id: String,
                current_id: String,
            },
            LegacyPeer {
                session_id: String,
                peer: Arc<crate::daemon::proxy::LegacyPeer>,
            },
            Absent {
                session_id: String,
            },
        }

        impl CloseTarget {
            fn record_id(&self) -> &str {
                match self {
                    Self::Local { current_id, .. } => current_id,
                    Self::LegacyPeer { session_id, .. } | Self::Absent { session_id } => session_id,
                }
            }
        }

        let mut indexed_errors: Vec<(usize, String)> = Vec::new();
        let mut targets: Vec<(usize, CloseTarget)> = Vec::with_capacity(owned_sessions.len());

        for (idx, session_id) in owned_sessions.into_iter().enumerate() {
            if self.session_router.is_local_session(&session_id) {
                if let Some(closed) = self.close_pending_pane(&session_id).await {
                    if let Err(code) = closed {
                        indexed_errors.push((idx, format!("REMOTE_CLOSE_FAILED: {code}")));
                    }
                    self.release_session_ownership(&session_id);
                    continue;
                }
                let current_id = self.close_pane_id(&session_id).await;
                if let Err(error) = self.end_survivor(&current_id).await {
                    indexed_errors.push((idx, error));
                    self.release_session_ownership(&session_id);
                    continue;
                }
                targets.push((
                    idx,
                    CloseTarget::Local {
                        original_id: session_id,
                        current_id,
                    },
                ));
            } else if let Some(peer) = self
                .session_router
                .find_legacy_peer_for_session(&session_id)
            {
                targets.push((idx, CloseTarget::LegacyPeer { session_id, peer }));
            } else {
                // Its process can have outlived the daemon that ran it.
                match self.end_survivor(&session_id).await {
                    Ok(()) => targets.push((idx, CloseTarget::Absent { session_id })),
                    Err(error) => {
                        indexed_errors.push((idx, error));
                        self.release_session_ownership(&session_id);
                    }
                }
            }
        }

        if !targets.is_empty() {
            use futures_util::stream::{self, StreamExt};

            let this = self.owned();
            let batch_errors = ferryx_foundation::task::spawn(async move {
                let record_ids: Vec<String> = targets
                    .iter()
                    .map(|(_, target)| target.record_id().to_string())
                    .collect();
                let begun = this.pane_records.begin_closing_many(&record_ids).await;
                let mut errors: Vec<(usize, String)> = Vec::new();
                let mut ready = Vec::with_capacity(targets.len());
                for ((idx, target), (_, ticket_res)) in targets.into_iter().zip(begun.into_iter()) {
                    match ticket_res {
                        Ok(ticket) => ready.push((idx, target, ticket)),
                        Err(err) => match &target {
                            CloseTarget::Local { original_id, .. } => {
                                errors.push((idx, format!("PANE_CLOSE_NOT_SAVED: {err}")));
                                this.release_session_ownership(original_id);
                            }
                            CloseTarget::LegacyPeer { session_id, .. }
                            | CloseTarget::Absent { session_id } => {
                                errors.push((idx, err));
                                this.release_session_ownership(session_id);
                            }
                        },
                    }
                }

                struct CompletedClose {
                    idx: usize,
                    ticket: crate::daemon::pane_continuity::records::PaneTicket,
                    alive: bool,
                    is_local: bool,
                    remote_closed: bool,
                    original_id: String,
                    current_id: String,
                    error: Option<String>,
                }

                let completed: Vec<CompletedClose> = stream::iter(ready)
                    .map(|(idx, target, ticket)| {
                        let this = this.owned();
                        async move {
                            match target {
                                CloseTarget::Local {
                                    original_id,
                                    current_id,
                                } => {
                                    let _moving = if crate::terminal::paired_runtime::Runtime::owns(
                                        &current_id,
                                    ) {
                                        Some(this.lock_ssh_pane(&current_id).await)
                                    } else {
                                        None
                                    };
                                    let remote =
                                        this.terminal_service.remote().contains(&current_id);
                                    let descriptor = this.paired_ssh_descriptor(&current_id).await;
                                    let paired_ssh = descriptor.is_some();
                                    let closed =
                                        this.terminal_service.close_session(&current_id).await;
                                    let target_closed = match descriptor {
                                        Some(descriptor) => {
                                            this.close_paired_ssh_target(
                                                &current_id,
                                                descriptor,
                                                false,
                                                true,
                                            )
                                            .await
                                        }
                                        None => {
                                            this.forget_paired_ssh_pane(&current_id).await;
                                            Ok(())
                                        }
                                    };
                                    let alive = closed.is_err() && !remote && !paired_ssh;
                                    let error = if alive {
                                        closed.err().map(|e| e.to_string())
                                    } else {
                                        closed.and(target_closed).err().map(|e| e.to_string())
                                    };
                                    CompletedClose {
                                        idx,
                                        ticket,
                                        alive,
                                        is_local: true,
                                        remote_closed: remote && !alive,
                                        original_id,
                                        current_id,
                                        error,
                                    }
                                }
                                CloseTarget::LegacyPeer { session_id, peer } => {
                                    let closed = peer.close(&session_id).await;
                                    let alive = closed.is_err();
                                    let error = closed.err().map(|message| {
                                        format!(
                                            "failed to close peer session '{session_id}': {message}"
                                        )
                                    });
                                    CompletedClose {
                                        idx,
                                        ticket,
                                        alive,
                                        is_local: false,
                                        remote_closed: false,
                                        original_id: session_id.clone(),
                                        current_id: session_id,
                                        error,
                                    }
                                }
                                CloseTarget::Absent { session_id } => CompletedClose {
                                    idx,
                                    ticket,
                                    alive: false,
                                    is_local: false,
                                    remote_closed: false,
                                    original_id: session_id.clone(),
                                    current_id: session_id,
                                    error: None,
                                },
                            }
                        }
                    })
                    .buffer_unordered(WORKSPACE_CLOSE_CONCURRENCY)
                    .collect()
                    .await;

                let mut tickets_to_settle = Vec::with_capacity(completed.len());
                let mut post_cleanup = Vec::with_capacity(completed.len());
                let mut any_remote_closed = false;
                for item in completed {
                    tickets_to_settle.push((item.ticket, item.alive));
                    if item.remote_closed {
                        any_remote_closed = true;
                    }
                    post_cleanup.push((
                        item.idx,
                        item.is_local,
                        item.alive,
                        item.original_id,
                        item.current_id,
                        item.error,
                    ));
                }

                this.pane_records
                    .settle_closing_many(tickets_to_settle)
                    .await;

                post_cleanup.sort_by_key(|(idx, ..)| *idx);
                for (idx, is_local, alive, original_id, current_id, error) in post_cleanup {
                    if is_local && !alive {
                        this.release_session_ownership(&current_id);
                        this.session_removed(&current_id);
                        this.agent_states.remove(&current_id);
                    }
                    this.release_session_ownership(&original_id);
                    if let Some(err) = error {
                        errors.push((idx, err));
                    }
                }
                if any_remote_closed {
                    if let Err(err) = this
                        .persist_remote_sessions_at(this.remote_sessions_path.clone())
                        .await
                    {
                        errors.push((usize::MAX, err));
                    }
                }
                errors
            })
            .await
            .map_err(|error| error.to_string())?;
            indexed_errors.extend(batch_errors);
        }

        if first_error.is_none() {
            indexed_errors.sort_by_key(|(idx, _)| *idx);
            first_error = indexed_errors.into_iter().next().map(|(_, err)| err);
        }
        first_error.map_or(Ok(()), Err)
    }

    pub async fn handle_spawn_requested(
        &self,
        client_request_id: &str,
        workspace_id: &str,
        options: SpawnOptions,
        startup: Option<TerminalStartup>,
        requested_session_id: Option<String>,
    ) -> Result<String, SpawnError> {
        if let Some(id) = &requested_session_id {
            if uuid::Uuid::parse_str(id)
                .ok()
                .is_none_or(|parsed| parsed.to_string() != *id)
            {
                return Err(SpawnError::Structured(
                    ferryx_foundation::ipc_error::IpcError::new(
                        ferryx_foundation::ipc_error::IpcErrorCode::InvalidArgument,
                        "sessionId must be a canonical lowercase UUID",
                    ),
                ));
            }
        }
        REQUESTED_SESSION_ID
            .scope(
                requested_session_id,
                self.handle_spawn(client_request_id, workspace_id, options, startup),
            )
            .await
    }

    pub async fn handle_spawn(
        &self,
        client_request_id: &str,
        workspace_id: &str,
        options: SpawnOptions,
        startup: Option<TerminalStartup>,
    ) -> Result<String, SpawnError> {
        let pane = launch_account_pane(workspace_id, startup.as_ref()).await?;
        self.handle_spawn_with_pane_env(
            client_request_id,
            workspace_id,
            options.with_pane_env(pane),
            startup,
        )
        .await
    }

    pub(crate) async fn handle_spawn_with_pane_env(
        &self,
        client_request_id: &str,
        workspace_id: &str,
        options: (SpawnOptions, PaneSpawnOptions),
        startup: Option<TerminalStartup>,
    ) -> Result<String, SpawnError> {
        let (options, mut pane_options) = options;
        if pane_options.on_worktree_spawn.is_none() && pane_options.on_worktree_exit.is_none() {
            let (on_spawn, on_exit) =
                pane_custody_callbacks(self.pane_custody_ledger(), pane_custody_owner());
            pane_options.on_worktree_spawn = Some(on_spawn);
            pane_options.on_worktree_exit = Some(on_exit);
        }
        if pane_options.account_id.is_some() && pane_options.resolved_account_home.is_none() {
            return Err(SpawnError::Other("ACCOUNT_HOME_UNRESOLVED".into()));
        }
        let SpawnOptions {
            worktree,
            cwd,
            cols,
            rows,
            shell,
        } = options;
        let machine = MACHINE_SPAWN.try_with(Arc::clone).ok();
        if let Some(machine) = &machine {
            (machine.check)()?;
        }
        if self
            .handover_manager
            .upgrade()
            .is_none_or(|manager| manager.is_draining())
        {
            return Err(SpawnError::Other(SPAWN_REFUSED_DRAINING.into()));
        }

        if client_request_id.trim().is_empty() {
            return Err(SpawnError::Other("clientRequestId cannot be empty".into()));
        }
        self.refuse_unsafe_continue(startup.as_ref())?;

        // The SSH target's own daemon cannot hold a profile or a vault-off bar, so neither is
        // sent there: a profiled or vault-off spawn on an SSH project is refused, and an SSH
        // conversation never has a stored profile for a resume to look up.
        if crate::ssh::projects::is_remote(workspace_id) {
            let refusal =
                if crate::daemon::launch_profiles::requested_profile(startup.as_ref()).is_some() {
                    Some("a launch profile cannot be used on an SSH project")
                } else if VAULT_BARRED_CALLER.try_with(|()| ()).is_ok() {
                    Some("a pane whose vault is off cannot open a pane on an SSH project")
                } else {
                    None
                };
            if let Some(refusal) = refusal {
                return Err(SpawnError::Structured(
                    crate::daemon::launch_profiles::refused(refusal.into()),
                ));
            }
        }

        let remote = match (
            crate::ssh::projects::is_remote(workspace_id),
            startup.as_ref(),
        ) {
            (
                true,
                Some(
                    TerminalStartup::RemoteSsh { .. }
                    | TerminalStartup::AgentResume { .. }
                    | TerminalStartup::AgentContinue { .. }
                    | TerminalStartup::AgentLaunch { .. },
                ),
            ) => {
                if shell.is_some() {
                    return Err(SpawnError::Other(
                        "Per-spawn shell overrides are unsupported for SSH sessions; set the shell on the SSH machine instead".into(),
                    ));
                }
                if matches!(startup.as_ref(), Some(TerminalStartup::RemoteSsh { host_store_path }) if host_store_path != &self.ssh_store_path)
                {
                    return Err(SpawnError::Other(
                        "SSH inventory path is not daemon-configured".into(),
                    ));
                }
                let path = self.ssh_store_path.clone();
                let id = workspace_id.to_string();
                Some(
                    ferryx_foundation::blocking::run_blocking(move || {
                        crate::ssh::projects::resolve(&path, &id)
                    })
                    .await
                    .map_err(|e| SpawnError::Other(e.to_string()))?,
                )
            }
            (true, _) | (false, Some(TerminalStartup::RemoteSsh { .. })) => {
                return Err(SpawnError::Other(
                    "SSH workspace requires stored SSH routing; local fallback is forbidden".into(),
                ));
            }
            (false, _) => None,
        };
        #[cfg(feature = "test-support")]
        if machine.is_some() {
            let probe = self.workspace_service.transaction_probe.read().clone();
            if let Some(probe) = probe {
                probe("sessionBeforeSpawnGate");
            }
        }
        // Before any gate, so other spawns go on meanwhile. A local split starts no agent.
        let exited_agents = self
            .await_closing_agents(
                startup.as_ref(),
                workspace_id,
                worktree.as_ref(),
                machine
                    .as_ref()
                    .map(|machine| tokio::time::Instant::from_std(machine.deadline)),
            )
            .await;
        let local_split = LOCAL_SPLIT_SPAWN.try_with(|_| ()).is_ok();
        // A local spawn is admitted per workspace before it touches the global lock or a claim,
        // in the same order a local split takes (split_admission -> spawn_lock -> claim). A claim
        // waiter gives the gates back, because a recovery spawn holds its claim before it is
        // admitted. Untimed, like the global lock it replaces; the spawn's own budgets start once
        // it is admitted. A local split already holds this gate for its whole create.
        let mut admission = if machine.is_none() && remote.is_none() && !local_split {
            Some(self.split_admission.gate(workspace_id).lock_owned().await)
        } else {
            None
        };
        let _spawn_guard = if local_split {
            None
        } else if let Some(machine) = &machine {
            Some(
                tokio::time::timeout_at(
                    tokio::time::Instant::from_std(machine.deadline),
                    Arc::clone(&self.spawn_lock).lock_owned(),
                )
                .await
                .map_err(|_| SpawnError::Other("TIMEOUT".into()))?,
            )
        } else {
            Some(Arc::clone(&self.spawn_lock).lock_owned().await)
        };

        let (mut _spawn_guard, previous) = if let Some(machine) = &machine {
            (machine.check)()?;
            let context = machine.clone();
            let workspaces = self.workspace_service.clone();
            ferryx_foundation::blocking::run_blocking(move || {
                // The worker owns the spawn gate until the journal wait really drains.
                let record = workspaces
                    .journal
                    .reconcile(&context.device, &context.request.request_id);
                Ok((_spawn_guard, record))
            })
            .await
            .map_err(|_| SpawnError::Other("MACHINE_SERVICE_UNAVAILABLE".into()))?
        } else {
            (_spawn_guard, Ok(None))
        };
        let now = Instant::now();
        if let Some(machine) = &machine {
            (machine.check)()?;
            if let Some(record) = previous? {
                if record.digest != machine.digest || record.kind != "createSession" {
                    return Err("REQUEST_CONFLICT".to_string().into());
                }
                return match record.operation {
                    crate::remote::machine_protocol::Operation::Completed { outcome, .. } => {
                        match *outcome {
                            crate::remote::machine_protocol::OperationOutcome::Session {
                                session,
                            } => Ok(session.target.session_id),
                            _ => Err("OPERATION_OUTCOME_UNKNOWN".to_string().into()),
                        }
                    }
                    _ => Err("OPERATION_OUTCOME_UNKNOWN".to_string().into()),
                };
            }
        }
        let requested_session_id = match REQUESTED_SESSION_ID.try_with(Clone::clone).ok().flatten()
        {
            Some(id) => Some(id),
            // A role pane's conversation resumes in the session of the pane it replaces.
            None => self.role_panes().resume_session_id(startup.as_ref()).await,
        };
        let provider_claim = ProviderSessionClaimKey::from_startup(startup.as_ref());
        let spawn_fingerprint = SpawnRequestFingerprint {
            workspace_id: workspace_id.to_string(),
            worktree: worktree.clone(),
            cwd: cwd.clone(),
            cols,
            rows,
            shell: shell.clone(),
            provider_claim: provider_claim.clone(),
            startup: crate::daemon::launch_profiles::redacted_startup(startup.clone()),
            requested_session_id: requested_session_id.clone(),
        };
        if self
            .spawn_prune_pending
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            self.prune_dead_spawn_ownership(now);
        }
        // Replay or claim, atomically under the claim table: a spawn whose request id, requested
        // session id or agent conversation is already in flight waits for that spawn to publish
        // its session (or fail) and replays again, so one request never yields two sessions.
        let claim_keys = SpawnClaimKeys::new(
            client_request_id,
            requested_session_id.clone(),
            startup.as_ref(),
        );
        // Splits and machine spawns wait within their own deadline. Every other spawn waits as
        // long as the claim holder runs, which its own budgets bound, exactly as it used to wait
        // on the global lock.
        let claim_deadline = LOCAL_SPLIT_SPAWN
            .try_with(|deadline| *deadline)
            .ok()
            .or_else(|| {
                machine
                    .as_ref()
                    .map(|machine| tokio::time::Instant::from_std(machine.deadline))
            });
        let request_claim = loop {
            if let Ok(Some(claim)) = RESTORE_CLAIM.try_with(|held| held.lock().take()) {
                break claim;
            }
            let mut released = {
                let mut inflight = self.spawn_claims.inflight.lock();
                // Checked first: a spawn in flight may have cached its id before its pane
                // record is on disk.
                if inflight.iter().any(|(_, held)| held.collides(&claim_keys)) {
                    self.spawn_claims.released.subscribe()
                } else {
                    if let Some(session_id) =
                        self.replay_spawn_request(client_request_id, &spawn_fingerprint, now)?
                    {
                        return Ok(session_id);
                    }
                    if let Some(id) = &requested_session_id {
                        if self.session_metadata.read().contains_key(id) {
                            self.release_if_dead(id);
                        }
                        // Router and metadata are in-memory, so neither can see a keeper pane
                        // recovered from the durable table on this boot -- precisely the panes
                        // that outlive a daemon generation. `keeper_holds` reads that table,
                        // which is why it is checked in addition to the routing predicates: two
                        // panes under one id would share one broker principal, so revoking either
                        // one would strip the other's capability.
                        if self.session_router.is_local_session(id)
                            || self.session_metadata.read().contains_key(id)
                            || self.owns_machine_session(id)
                            || self.terminal_service.keeper_holds(id)
                        {
                            return Err(SpawnError::Structured(
                                ferryx_foundation::ipc_error::IpcError::new(
                                    ferryx_foundation::ipc_error::IpcErrorCode::SessionIdConflict,
                                    "Requested session ID is already owned",
                                ),
                            ));
                        }
                    }
                    if let Some(claim) = &provider_claim {
                        let owner = self.provider_session_claims.lock().get(claim).cloned();
                        if let Some(owner) = owner.filter(|owner| !self.session_is_live(owner)) {
                            self.provider_session_claims
                                .lock()
                                .retain(|key, session_id| key != claim || *session_id != owner);
                        }
                    }
                    let id = self
                        .spawn_claims
                        .next_id
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    inflight.push((id, claim_keys.clone()));
                    break SpawnClaim {
                        claims: Arc::clone(&self.spawn_claims),
                        id,
                    };
                }
            };
            // A waiter keeps neither gate: the holder may be a recovery spawn that needs both.
            let readmit = admission.take().is_some();
            let relock = _spawn_guard.take().is_some();
            // The sender lives as long as `self`, so `changed` only ends on a release.
            match claim_deadline {
                Some(deadline) => {
                    let _ = tokio::time::timeout_at(deadline, released.changed())
                        .await
                        .map_err(|_| SpawnError::Other("TIMEOUT".into()))?;
                }
                None => {
                    let _ = released.changed().await;
                }
            }
            if readmit {
                admission = Some(self.split_admission.gate(workspace_id).lock_owned().await);
            }
            if relock {
                let lock = Arc::clone(&self.spawn_lock).lock_owned();
                _spawn_guard = Some(match &machine {
                    Some(machine) => tokio::time::timeout_at(
                        tokio::time::Instant::from_std(machine.deadline),
                        lock,
                    )
                    .await
                    .map_err(|_| SpawnError::Other("TIMEOUT".into()))?,
                    None => lock.await,
                });
            }
            if let Some(machine) = &machine {
                (machine.check)()?;
            }
        };
        // Machine and SSH spawns keep the global lock for their whole life (journal order,
        // machine capacity); every other spawn is admitted per workspace from here on.
        let _spawn_guard = if machine.is_some() || remote.is_some() {
            _spawn_guard
        } else {
            drop(_spawn_guard);
            None
        };

        // Claim the in-flight spawn slot for the whole registered-session lifecycle so a
        // handover cannot commit over a spawn that is still creating its session.
        //
        // Ordering is load-bearing: the claim sits *below* the idempotency-cache replay
        // and the machine `previous`-record replay above, and below the live-session
        // metadata replay just above. A retry of an already-created spawn is not a new
        // session, so it must still return the session it already created even while a
        // handover is prepared; taking the claim any earlier turns that retry into a
        // HANDOVER_BUSY failure and breaks the idempotency contract. Only a request that
        // is actually about to create a session takes the claim.
        //
        // A manager that is merely prepared (not draining) refuses the claim, which is
        // exactly the HANDOVER_BUSY gate `prepare_handover`, `commit_handover_v4` and
        // `commit_handover_v5` read. An absent manager (fixtures with no handover owner)
        // keeps the previous permissive behavior instead of refusing every spawn.
        let spawn_owner = self
            .handover_manager
            .upgrade()
            .map(|manager| manager.retain_spawn_owner())
            .transpose()
            .map_err(|message| {
                // A retiring daemon (control-v1 RetireWhenIdle / Shutdown) refuses with the typed
                // DAEMON_RETIRING code, carried in the response's code field rather than its text.
                if message.starts_with(crate::daemon::control::CODE_DAEMON_RETIRING) {
                    SpawnError::Structured(ferryx_foundation::ipc_error::IpcError::new(
                        ferryx_foundation::ipc_error::IpcErrorCode::DaemonRetiring,
                        "Daemon is retiring and does not accept new sessions",
                    ))
                } else {
                    SpawnError::Other(SPAWN_REFUSED_HANDOVER.into())
                }
            })?;

        // An agent that outlived its daemon holds no claim, only its pane record.
        self.refuse_beside_survivor(
            startup.as_ref(),
            workspace_id,
            worktree.as_ref(),
            &exited_agents,
        )
        .await?;

        if let Some((project, host)) = remote {
            return self
                .spawn_remote(
                    spawn_owner.as_ref(),
                    RemoteSpawnTarget { project, host },
                    client_request_id,
                    SpawnOptions {
                        worktree,
                        cwd,
                        cols,
                        rows,
                        shell: None,
                    },
                    spawn_fingerprint,
                )
                .await;
        }
        if let Some(machine) = &machine {
            (machine.check)()?;
        }
        let resume_startup = startup.clone();
        // A restore is proven like a machine resume, in the spawn worker.
        let proven_in_worker = machine.is_some() || RESTORE_SPAWN.try_with(|_| ()).is_ok();
        let resume_cwd = ferryx_foundation::blocking::run_blocking(move || {
            if proven_in_worker {
                return Ok(None);
            }
            crate::terminal::resume_cwd::resolve_agent_resume_cwd(resume_startup.as_ref()).map_err(
                |error| {
                    ferryx_foundation::ipc_error::IpcError::new(
                        ferryx_foundation::ipc_error::IpcErrorCode::AgentResumeInvalid,
                        error.to_string(),
                    )
                },
            )
        })
        .await
        .map_err(|error| SpawnError::InvalidAgentResume(error.to_string()))?;
        // The PTY is spawned with the login-shell PATH, which the daemon resolves at boot; wait
        // for it here rather than on a blocking worker that holds the workspace gate.
        ferryx_scope::agent_discovery::await_search_paths(SEARCH_PATHS_WAIT).await;
        let launch_profiles = self.launch_profile_store();
        let workspace_service = Arc::clone(&self.workspace_service);
        let terminal_service = Arc::clone(&self.terminal_service);
        let vault = Arc::clone(&self.vault);
        let claims = Arc::clone(&self.provider_session_claims);
        let workspace_id_owned = workspace_id.to_string();
        let spawn_worktree = worktree.clone();
        let spawn_startup = startup.clone();
        let spawn_claim = provider_claim.clone();
        let session_router = Arc::clone(&self.session_router);
        let spawn_idempotency_cache = Arc::clone(&self.spawn_idempotency_cache);
        let session_metadata = Arc::clone(&self.session_metadata);
        let provider_session_claims = Arc::clone(&self.provider_session_claims);
        let agent_states = Arc::clone(&self.agent_states);
        let agent_watch = self.agent_watch.lock().clone();
        let cleanup_watch = agent_watch.clone();
        let desktop_geometries = Arc::clone(&self.desktop_geometries);
        let size_drivers = Arc::clone(&self.size_drivers);
        let handover_manager = self.handover_manager.clone();
        let machine_lifecycles = self.machine_lifecycles.clone();
        let client_request_id = client_request_id.to_string();
        let max_machine_sessions = self.max_machine_sessions();
        let split_deadline = LOCAL_SPLIT_SPAWN
            .try_with(|deadline| (*deadline).into_std())
            .ok();
        #[cfg(feature = "test-support")]
        let test_shell_command = self.test_shell_command.lock().clone();
        #[cfg(feature = "test-support")]
        let local_spawn_hook = self.local_spawn_hook.lock().clone();
        let spawn_prune_pending = Arc::clone(&self.spawn_prune_pending);
        let restore = RESTORE_SPAWN.try_with(Clone::clone).ok();
        if let Some(restore) = &restore {
            if self.pane_records.restore_cancelled(&restore.recovered_from) {
                return Err(SpawnError::Other("PANE_RESTORE_CANCELLED".into()));
            }
        }
        let pane_records = Arc::clone(&self.pane_records);
        let publish_pane_change = self.pane_change_publisher();
        let announce_pane = self.local_pane_announcer();
        let agent_pane_context = AGENT_PANE_CONTEXT.try_with(Clone::clone).ok();
        let opener = agent_pane_context
            .as_ref()
            .map(|ctx| ctx.opener)
            .or_else(|| machine.as_ref().and_then(|machine| machine.request.opener));
        let account_id = pane_options.account_id.clone();
        let unsaved_restore = Arc::new(AtomicBool::new(false));
        let unsaved_restore_flag = Arc::clone(&unsaved_restore);
        let uncommitted = Arc::new(parking_lot::Mutex::new(None::<String>));
        let uncommitted_session = Arc::clone(&uncommitted);
        // Mint before entering the blocking spawn worker: the broker's owner dispatch is async.
        // Degraded or unavailable brokers yield no env, never a stale capability.
        let workspace_id_for_capability = spawn_worktree.as_ref().map(|id| id.ws_id.clone());
        // The principal's workspace segment must be the one every later revocation recomputes from
        // the recorded session metadata, which is the request's workspace. Deriving it from the
        // managed worktree instead made an unmanaged pane (no worktree) mint under `ferryx::<id>`
        // while its close revoked `ferryx:<ws>:<id>`, so the capability and its leases were never
        // retired. Kept separate from `workspace_id_for_capability`, which is also the pane's
        // `FERRYX_WORKSPACE_ID` and must keep its current meaning.
        let principal_workspace_id = workspace_id_owned.clone();
        let spawned_session_id =
            requested_session_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let spawn_session_id = spawned_session_id.clone();
        // Before anything is minted or spawned: a profile the agent cannot honour refuses here.
        let inherits_vault_off = VAULT_BARRED_CALLER.try_with(|()| ()).is_ok();
        let prepared_profile = self
            .prepare_launch_profile(spawn_startup.as_ref(), inherits_vault_off)
            .await?;
        let role_spawn = self
            .role_panes()
            .admit(
                spawn_startup.as_ref(),
                prepared_profile
                    .as_ref()
                    .map(|prepared| prepared.profile.role),
            )
            .await
            .map_err(SpawnError::Structured)?;
        let vault_allowed = !inherits_vault_off
            && prepared_profile
                .as_ref()
                .is_none_or(crate::daemon::launch_profiles::PreparedLaunch::vault_allowed);
        // Held until the pane is recorded as barred, so its process is never taken for another.
        let barred_spawn = (!vault_allowed).then(|| vault.begin_barred_spawn());
        let vault_env = if vault_allowed && vault.is_ready() {
            let effective_session_id = machine
                .as_ref()
                .map(|m| m.target.session_id.clone())
                .unwrap_or_else(|| spawned_session_id.clone());
            let principal = crate::vault::session_principal(
                Some(principal_workspace_id.as_str()),
                &effective_session_id,
            );
            vault
                .mint_session_capability(&principal)
                .await
                .map(|token| crate::terminal::pty::VaultSessionEnv {
                    socket: crate::vault::session_socket(),
                    token,
                    principal,
                })
        } else {
            None
        };
        // The principal the token was bound to, kept outside the spawn worker so a failed spawn
        // revokes exactly what was minted. Recomputing it from the requested id is wrong twice
        // over: a machine spawn mints for the peer-chosen target id, and a local spawn has no
        // session metadata yet, so the workspace segment would be missing.
        let minted_principal = vault_env.as_ref().map(|env| env.principal.clone());
        let spawn_result = ferryx_foundation::blocking::run_blocking(move || {
            let barred_spawn = barred_spawn;
            // Cancellation cannot release admission before PTY ownership is published.
            let _spawn_guard = _spawn_guard;
            let _admission = admission;
            let _request_claim = request_claim;
            let workspace_gate = workspace_service.worktree_gate(&workspace_id_owned);
            // A local spawn has no caller-supplied deadline, so without a bound here it waits on
            // the workspace gate forever when another operation holds it (measured: a spawn into
            // a worktree that did not exist hung past 90 s with no reply at all). Machine and
            // local-split spawns keep their own tighter budgets.
            let deadline = split_deadline
                .or_else(|| machine.as_ref().map(|m| m.deadline))
                .unwrap_or_else(|| Instant::now() + LOCAL_SPAWN_GATE_BUDGET);
            let _workspace_gate = workspace_gate
                .try_read_until(deadline)
                .ok_or_else(|| ferryx_foundation::ipc_error::IpcError::internal("TIMEOUT"))?;
            let mut catalog_gate = if split_deadline.is_some() {
                None
            } else {
                Some(
                    workspace_service
                        .mutation_gate
                        .try_lock_until(deadline)
                        .ok_or_else(|| ferryx_foundation::ipc_error::IpcError::internal("TIMEOUT"))?,
                )
            };
            let result = (|| -> Result<_, SpawnError> {
                if let Some(machine) = &machine {
                    (machine.check)()?;
                }
                // Machine roots stay out of the shared mirror registry.
                let (mgr, mut default_cwd) = if machine.is_some() {
                    let manager = workspace_service.worktree_manager(&workspace_id_owned, false)?;
                    let private_registry = crate::worktree::WorkspaceRegistry::new();
                    private_registry.publish(workspace_id_owned.clone(), manager);
                    private_registry
                        .resolve_terminal_target(&workspace_id_owned, spawn_worktree.as_ref())
                } else {
                    match workspace_service
                        .registry
                        .resolve_terminal_target(&workspace_id_owned, spawn_worktree.as_ref())
                    {
                        Ok(resolved) => Ok(resolved),
                        Err(crate::worktree::WorktreeError::WorkspaceNotFound { .. }) => {
                            // Headless daemons (and parent-inherited machine workspaces) register
                            // roots in the machine catalog rather than the GUI registry.
                            match workspace_service.worktree_manager(&workspace_id_owned, false) {
                                Ok(manager) => {
                                    let private_registry = crate::worktree::WorkspaceRegistry::new();
                                    private_registry.publish(workspace_id_owned.clone(), manager);
                                    private_registry.resolve_terminal_target(
                                        &workspace_id_owned,
                                        spawn_worktree.as_ref(),
                                    )
                                }
                                Err(err) if err == "PROJECT_NOT_FOUND" => {
                                    Err(crate::worktree::WorktreeError::WorkspaceNotFound {
                                        workspace_id: workspace_id_owned.clone(),
                                    })
                                }
                                Err(_) => Err(crate::worktree::WorktreeError::InvalidRepoRoot {
                                    path: PathBuf::from(&workspace_id_owned),
                                }),
                            }
                        }
                        Err(err) => Err(err),
                    }
                }
                .map_err(|e| {
                    if machine.is_some()
                        && matches!(
                            e,
                            crate::worktree::WorktreeError::WorktreeIdentityNotFound { .. }
                        )
                    {
                        SpawnError::Other("WORKTREE_NOT_FOUND".into())
                    } else {
                        SpawnError::Other(e.to_string())
                    }
                })?;
                let mut external_worktree_verified = false;
                if let Some(machine) = &machine {
                    if let Some(ref wt_path) = machine.request.worktree_path {
                        default_cwd = mgr
                            .resolve_registered_worktree_path(Path::new(wt_path))
                            .map_err(|_| SpawnError::Other("WORKTREE_NOT_FOUND".into()))?;
                        let canonical_repo_root = fs::canonicalize(mgr.repo_root())
                            .unwrap_or_else(|_| mgr.repo_root().to_path_buf());
                        external_worktree_verified = !default_cwd.starts_with(&canonical_repo_root);
                    }
                }
                // Both local and machine spawns only need the catalog stable while resolving their
                // workspace target: `workspace_gate.read()` excludes `unregisterProject` and
                // worktree removal on this workspace until the PTY is published, and SQLite WAL
                // serializes journal commits independently without holding global `mutation_gate`.
                drop(catalog_gate.take());

                let cwd = if let Some(machine) = &machine {
                    if let Some(parent) = &machine.request.inherit_from_session_id {
                        let record = workspace_service
                            .journal
                            .session(parent)?
                            .ok_or("SESSION_NOT_FOUND".to_string())?;
                        if record.session.target.daemon_epoch != machine.target.daemon_epoch
                            || record.session.target.machine_id != machine.target.machine_id
                            || record.session.workspace_id != workspace_id_owned
                            || record.session.worktree != machine.request.worktree
                        {
                            return Err("PARENT_SESSION_MISMATCH".to_string().into());
                        }
                        let parent = terminal_service
                            .get_session(parent)
                            .ok_or("SESSION_EXPIRED".to_string())?;
                        if !matches!(parent.state(), PtySessionState::Running) {
                            return Err("SESSION_EXPIRED".to_string().into());
                        }
                        let pid = parent.pid().ok_or("SESSION_EXPIRED".to_string())?;
                        Some(
                            ferryx_foundation::util::process_cwd(pid)
                                .ok_or("CWD_UNAVAILABLE".to_string())?
                                .to_str()
                                .ok_or("INVALID_PATH".to_string())?
                                .to_owned(),
                        )
                    } else {
                        machine.request.cwd_relative.as_ref().map(|relative| {
                            let rel_norm = relative.replace('\\', "/");
                            if let Some(ref w) = spawn_worktree {
                                // A path naming this worktree in any managed layout (current,
                                // legacy or the old `wt-<slug>`) is relative to its root.
                                let managed = (rel_norm.starts_with('.')
                                    && rel_norm.split('/').next().is_some_and(
                                        crate::worktree::naming::is_worktree_dir,
                                    ))
                                .then(|| {
                                    crate::worktree::naming::managed_worktree_subdir(
                                        &rel_norm, &w.slug,
                                    )
                                })
                                .flatten();
                                if let Some(sub) = managed {
                                    match sub {
                                        Some(sub) => {
                                            default_cwd.join(sub).to_string_lossy().into_owned()
                                        }
                                        None => default_cwd.to_string_lossy().into_owned(),
                                    }
                                } else if default_cwd
                                    .to_string_lossy()
                                    .replace('\\', "/")
                                    .ends_with(&rel_norm)
                                {
                                    default_cwd.to_string_lossy().into_owned()
                                } else {
                                    default_cwd.join(relative).to_string_lossy().into_owned()
                                }
                            } else if default_cwd
                                .to_string_lossy()
                                .replace('\\', "/")
                                .ends_with(&rel_norm)
                            {
                                default_cwd.to_string_lossy().into_owned()
                            } else {
                                default_cwd.join(relative).to_string_lossy().into_owned()
                            }
                        })
                    }
                } else {
                    cwd
                };
                if machine.is_some() {
                    if let Some(TerminalStartup::AgentLaunch { command, .. }) = &spawn_startup {
                        if !crate::terminal::launch_startup::is_launch_command_installed_in(
                            command,
                            &crate::terminal::shell::legacy_search_paths(),
                        ) {
                            return Err(SpawnError::Other(
                                crate::terminal::launch_startup::AGENT_NOT_INSTALLED.to_string(),
                            ));
                        }
                    }
                }
                let resume_cwd = if machine.is_some() || restore.is_some() {
                    if let Some((agent_type, provider_session, continue_mode)) = match &spawn_startup {
                        Some(TerminalStartup::AgentResume {
                            agent_type,
                            provider_session,
                            ..
                        }) => Some((agent_type, provider_session, None)),
                        Some(TerminalStartup::AgentContinue {
                            agent_type,
                            provider_session,
                            mode,
                        }) => Some((agent_type, provider_session, Some(*mode))),
                        _ => None,
                    } {
                        let plan = if let Some(mode) = continue_mode {
                            crate::terminal::shell::resolve_agent_continue_plan(
                                agent_type,
                                provider_session,
                                mode,
                            )
                            .map_err(|error| match error {
                                crate::terminal::shell::AgentResumeError::ContinueUnsupported(_) => {
                                    SpawnError::ContinueUnsupported
                                }
                                other => SpawnError::InvalidAgentResume(other.to_string()),
                            })?
                        } else {
                            crate::terminal::shell::resolve_agent_resume_plan(
                                agent_type,
                                provider_session,
                            )
                            .map_err(|e| SpawnError::InvalidAgentResume(e.to_string()))?
                        };
                        if ferryx_scope::agent_discovery::resolve_binary(
                            &plan.program,
                            ferryx_scope::agent_discovery::search_paths(),
                        )
                        .is_none()
                        {
                            return Err(if continue_mode.is_some() {
                                SpawnError::ContinueUnsupported
                            } else if restore.is_some() {
                                SpawnError::Other(
                                    crate::terminal::launch_startup::AGENT_NOT_INSTALLED.to_string(),
                                )
                            } else {
                                SpawnError::Other("AGENT_RESUME_UNSUPPORTED".to_string())
                            });
                        }
                        // Already on a blocking worker: the store lookup reads the user's files.
                        let requested = cwd
                            .as_ref()
                            .map(PathBuf::from)
                            .unwrap_or_else(|| default_cwd.clone());
                        Some(
                            crate::terminal::resume_cwd::verify_machine_resume_cwd(
                                agent_type,
                                provider_session,
                                &requested,
                                &default_cwd,
                                pane_options
                                    .resolved_account_home
                                    .as_ref()
                                    .map(|home| home.variable()),
                            )
                            .map_err(|code| SpawnError::Other(code.to_string()))?,
                        )
                    } else {
                        None
                    }
                } else {
                    resume_cwd
                };
                // A cwd recovered from the agent's session store is the project the session ran
                // in, not a path this request chose; it is judged on ownership, not containment.
                let from_session_store = machine.is_none() && resume_cwd.is_some();
                let cwd = resume_cwd
                    .map(|path| path.to_string_lossy().into_owned())
                    .or(cwd);
                let resolved_cwd = if let Some(ref custom_cwd_str) = cwd {
                    let custom_path = PathBuf::from(custom_cwd_str);
                    if !custom_path.exists() {
                        return Err(SpawnError::Other(format!(
                            "CWD does not exist: {custom_cwd_str}"
                        )));
                    }
                    if !custom_path.is_dir() {
                        return Err(SpawnError::Other(format!(
                            "CWD is not a directory: {custom_cwd_str}"
                        )));
                    }
                    let canonical = fs::canonicalize(&custom_path).map_err(|e| {
                        SpawnError::Other(format!("Cannot canonicalize CWD {custom_cwd_str}: {e}"))
                    })?;
                    // A restored shell returns to the directory the daemon saw it in, which
                    // the user may have reached outside the workspace.
                    if restore.is_some() && spawn_startup.is_none() {
                        canonical
                    } else {
                        resolve_spawn_cwd(
                            custom_cwd_str,
                            &canonical,
                            &default_cwd,
                            &mgr,
                            from_session_store,
                            external_worktree_verified,
                        )
                        .map_err(SpawnError::Other)?
                    }
                } else {
                    default_cwd.clone()
                };

                if let Some(TerminalStartup::AgentContinue {
                    agent_type,
                    provider_session,
                    mode,
                }) = &spawn_startup
                {
                    let agent = agent_type.trim().to_ascii_lowercase();
                    let id = provider_session.id.trim();
                    let live = |session_id: &str| {
                        terminal_service.get_session(session_id).is_some_and(|session| {
                            matches!(
                                session.state(),
                                PtySessionState::Starting | PtySessionState::Running
                            )
                        }) || terminal_service.remote().details(session_id).is_some()
                    };
                    let mut sources = Vec::new();
                    for (key, session_id) in claims.lock().iter() {
                        if key.agent_type == agent && key.provider_id == id {
                            let working = agent_states
                                .current(session_id)
                                .is_some_and(|state| crate::daemon::agent_state::is_working(&state.state));
                            sources.push(crate::terminal::continue_startup::ContinueSource {
                                session_id: session_id.clone(),
                                running: live(session_id),
                                working,
                            });
                        }
                    }
                    for state in agent_states.continue_sources() {
                        let same_id = state
                            .provider_session
                            .as_ref()
                            .is_some_and(|provider| provider.id.trim() == id);
                        let same_agent = state
                            .agent
                            .as_deref()
                            .is_none_or(|name| name.trim().eq_ignore_ascii_case(&agent));
                        if same_id
                            && same_agent
                            && sources.iter().all(|source| source.session_id != state.session_id)
                        {
                            sources.push(crate::terminal::continue_startup::ContinueSource {
                                session_id: state.session_id.clone(),
                                running: live(&state.session_id),
                                working: crate::daemon::agent_state::is_working(&state.state),
                            });
                        }
                    }
                    if let Err(existing_session_id) =
                        crate::terminal::continue_startup::admit_continue(*mode, &sources)
                    {
                        return Err(SpawnError::ContinueConflict { existing_session_id });
                    }
                }
                let mut cmd = match crate::terminal::shell::resolve_startup_command_with_args(
                    shell.as_deref(),
                    spawn_startup.as_ref(),
                    prepared_profile
                        .as_ref()
                        .map_or(&[], |prepared| prepared.args.as_slice()),
                ) {
                    Ok(cmd) => cmd,
                    Err(crate::terminal::shell::AgentResumeError::ContinueUnsupported(_)) => {
                        return Err(SpawnError::ContinueUnsupported);
                    }
                    Err(crate::terminal::shell::AgentResumeError::InvalidSetupCommand(reason)) => {
                        return Err(SpawnError::Structured(ferryx_foundation::ipc_error::IpcError::new(
                            ferryx_foundation::ipc_error::IpcErrorCode::WorktreeSetupCommandInvalid,
                            reason,
                        )));
                    }
                    Err(err) => return Err(SpawnError::InvalidAgentResume(err.to_string())),
                };
                #[cfg(feature = "test-support")]
                if spawn_startup.is_none() {
                    if let Some(test_cmd) = test_shell_command {
                        cmd = test_cmd;
                    }
                }
                if let Some(claim) = spawn_claim.as_ref() {
                    let claimed = claims.lock().get(claim).cloned();
                    // An omo the daemon did not spawn as a resume (started in a shell, or carried
                    // over by handover) holds its conversation without a claim; find it so the
                    // pane adopts that session instead of starting a second agent on it.
                    let existing = claimed.or_else(|| {
                        if claim.agent_type != "omo" {
                            return None;
                        }
                        let live: Vec<(String, u32)> = terminal_service
                            .list_sessions()
                            .into_iter()
                            .filter(|id| session_router.is_local_session(id))
                            .filter_map(|id| {
                                let pid = terminal_service.get_session(&id)?.pid()?;
                                Some((id, pid))
                            })
                            .collect();
                        ferryx_scope::agent_discovery::omo_conversation_owner(&claim.provider_id, &live)
                    });
                    if let Some(existing_session_id) = existing {
                        if matches!(spawn_startup, Some(TerminalStartup::AgentContinue { .. })) {
                            if terminal_service.get_session(&existing_session_id).is_some_and(|session| {
                                matches!(session.state(), PtySessionState::Starting | PtySessionState::Running)
                            }) || terminal_service.remote().details(&existing_session_id).is_some()
                            {
                                return Err(SpawnError::ContinueConflict { existing_session_id });
                            }
                        } else {
                            return Err(SpawnError::AgentSessionConflict {
                                agent_type: claim.agent_type.clone(),
                                provider_key: claim.provider_key,
                                provider_id: claim.provider_id.clone(),
                                existing_session_id,
                            });
                        }
                    }
                }
                cmd.env("PROMPT_EOL_MARK", "");
                // Where a vault-off pane cannot have a cgroup, its reaper records itself here.
                #[cfg(target_os = "linux")]
                let reaper_record = if vault_allowed {
                    None
                } else {
                    Some(launch_profiles.new_reaper_record().map_err(SpawnError::Other)?)
                };
                #[cfg(not(target_os = "linux"))]
                let reaper_record: Option<std::path::PathBuf> = None;
                if let Some(prepared) = &prepared_profile {
                    let hub_env = &prepared.profile.hub_env;
                    if hub_env.private_agent.is_some() || hub_env.isolated {
                        crate::terminal::pty::keep_only_neutral_owner_env(&mut cmd);
                    }
                    crate::terminal::pty::apply_profile_env(
                        &mut cmd,
                        vault_allowed,
                        &prepared.env,
                        reaper_record.as_deref(),
                    )
                    .map_err(vault_off_unmarkable)?;
                } else if !vault_allowed {
                    crate::terminal::pty::apply_profile_env(
                        &mut cmd,
                        false,
                        &Default::default(),
                        reaper_record.as_deref(),
                    )
                    .map_err(vault_off_unmarkable)?;
                }
                cmd.cwd(normalize_process_cwd(&resolved_cwd));

                let raw_id = if let Some(machine) = &machine {
                    (machine.check)()?;
                    // The machine target id is the pane's identity, not a hint: the broker
                    // principal is derived from it, so two panes under one id would share a
                    // principal and revoking either one would strip the other's capability.
                    // Router and metadata cannot answer this, because a keeper session recovered
                    // from the durable table on this boot is in neither. Checked here, inside the
                    // spawn worker, because it reads that table from disk. Below the journal
                    // replay above on purpose: a retry of a createSession that already completed
                    // must still return its session.
                    if terminal_service.keeper_holds(&machine.target.session_id) {
                        return Err("REQUEST_CONFLICT".to_string().into());
                    }
                    if workspace_service
                        .journal
                        .count_owned_sessions(&terminal_service.list_sessions())
                        >= max_machine_sessions
                    {
                        return Err("CAPACITY_EXCEEDED".to_string().into());
                    }
                    match workspace_service.journal.begin(
                        &machine.device,
                        &machine.request.request_id,
                        "createSession",
                        &machine.digest,
                        &serde_json::to_string(&machine.target).expect("target"),
                    )? {
                        crate::remote::machine_operation_journal::Begin::New => {}
                        crate::remote::machine_operation_journal::Begin::Existing(_) => {
                            return Err("OPERATION_OUTCOME_UNKNOWN".to_string().into())
                        }
                    }
                    machine.target.session_id.clone()
                } else {
                    spawn_session_id
                };
                #[cfg(feature = "test-support")]
                if machine.is_some() {
                    let probe = workspace_service.transaction_probe.read().clone();
                    if let Some(probe) = probe {
                        probe("sessionIntent");
                    }
                }
                // The process cwd is already on `cmd`; the session's worktree identity (root jail,
                // FERRYX_WORKTREE_PATH, managed workspace id) belongs to the root, not the cwd.
                // `spawn_worktree` already carries the managed workspace id and `default_cwd` is
                // the canonical worktree path, so the PTY layer must not re-resolve either
                // through git (that costs two subprocesses per spawn).
                #[cfg(feature = "test-support")]
                if machine.is_none() {
                    if let Some(hook) = &local_spawn_hook {
                        hook(&client_request_id).map_err(SpawnError::Other)?;
                    }
                }
                let (session_id, mut lifecycle_rx) = terminal_service
                    .spawn_in_worktree_resolved_with_restore_history(
                        raw_id,
                        cmd,
                        cols,
                        rows,
                        default_cwd.clone(),
                        workspace_id_for_capability,
                        vault_env,
                        crate::terminal::spawn_env::PaneEnvInputs {
                            resolved_account_home: pane_options.resolved_account_home.or_else(|| {
                                prepared_profile.as_ref().and_then(|prepared| prepared.account_home())
                            }),
                            path_prefix: prepared_profile
                                .as_ref()
                                .and_then(crate::daemon::launch_profiles::PreparedLaunch::path_prefix),
                            guard_snapshot_path: pane_options.guard_snapshot_path,
                            git_shim_dir: pane_options.git_shim_dir,
                            real_git_path: pane_options.real_git_path,
                            git_hooks_dir: pane_options.git_hooks_dir,
                            attribution_bin: pane_options.attribution_bin,
                            ..Default::default()
                        },
                        restore.as_ref().and_then(|restore| {
                            restore
                                .preloaded_scrollback
                                .as_ref()
                                .map(|snap| (snap.bytes.as_slice(), snap.saved_at_unix_ms))
                        }),
                        restore.as_ref().and_then(|restore| restore.notice.as_deref()),
                    )
                    .map_err(|e| SpawnError::Other(e.to_string()))?;
                let pid = terminal_service
                    .get_session(&session_id)
                    .and_then(|session| session.pid());
                let barred = match pid.filter(|_| !vault_allowed) {
                    Some(pid) => launch_profiles
                        .bar(&session_id, pid)
                        .map_err(crate::daemon::launch_profiles::refused),
                    None => Ok(()),
                };
                drop(barred_spawn);
                let launch_profile = barred
                    .and_then(|()| {
                        role_spawn
                            .as_ref()
                            .map_or(Ok(()), crate::daemon::role_panes::RoleSpawn::check_lease)
                    })
                    .and_then(|()| {
                        prepared_profile
                            .map(|prepared| prepared.commit(pid))
                            .transpose()
                    })
                    .and_then(|stored| match role_spawn {
                        Some(spawn) => spawn.commit(&session_id, pid).map(|()| stored),
                        None => Ok(stored),
                    });
                let launch_profile = match launch_profile {
                    Ok(stored) => stored,
                    Err(error) => {
                        // A pane nothing could clean up after must not keep running.
                        let ended = tokio::runtime::Handle::current()
                            .block_on(terminal_service.close_session(&session_id));
                        if let Err(close) = ended {
                            tracing::warn!(%close, %session_id, "Failed to end a refused pane");
                        }
                        return Err(SpawnError::Structured(error));
                    }
                };
                // A pane opened in a managed checkout (by identity, or by a cwd inside one) holds it.
                let custody_path = spawn_worktree
                    .as_ref()
                    .map(|_| default_cwd.clone())
                    .or_else(|| {
                        crate::worktree::custody::pane_checkout(&resolved_cwd).map(|(_, root, _)| root)
                    });
                if let (Some(callback), Some(path)) = (&pane_options.on_worktree_spawn, &custody_path) {
                    callback(&session_id, path);
                }
                let on_worktree_exit = pane_options.on_worktree_exit;
                #[cfg(feature = "test-support")]
                if machine.is_some() || restore.is_some() {
                    let probe = workspace_service.transaction_probe.read().clone();
                    if let Some(probe) = probe {
                        probe("sessionSpawned");
                    }
                }
                let (start_sequence, end_sequence) = terminal_service
                    .output_hub()
                    .session_sequence_range(&session_id)
                    .unwrap_or_default();
                let launched_agent = machine
                    .as_ref()
                    .and_then(|machine| launched_agent_for_startup(&machine.request.startup));
                let durable = machine.as_ref().map(|machine| {
                    crate::remote::machine_operation_journal::MachineSession {
                        creator_device: machine.device.clone(),
                        session: crate::remote::machine_protocol::Session {
                            target: machine.target.clone(),
                            workspace_id: workspace_id_owned.clone(),
                            worktree: machine.request.worktree.clone(),
                            cwd: resolved_cwd.to_string_lossy().into_owned(),
                            cols,
                            rows,
                            running: true,
                            title: None,
                            agent_type: match &machine.request.startup {
                                crate::remote::machine_protocol::Startup::Shell => None,
                                crate::remote::machine_protocol::Startup::AgentResume {
                                    agent_type,
                                    ..
                                }
                                | crate::remote::machine_protocol::Startup::AgentContinue {
                                    agent_type,
                                    ..
                                } => Some(agent_type.clone()),
                                crate::remote::machine_protocol::Startup::AgentLaunch { .. } => {
                                    launched_agent.clone()
                                }
                            },
                            provider_session: published_create_provider_session_for_startup(
                                &machine.request.startup,
                            ),
                            start_sequence: crate::scoped_contracts::Epoch(
                                start_sequence.unwrap_or(0),
                            ),
                            end_sequence: crate::scoped_contracts::Epoch(end_sequence.unwrap_or(0)),
                            pid: None,
                            thread_title: None,
                            tab_name: None,
                            foreground: None,
                            launch_provider_session: None,
                            continuity: None,
                        },
                        exit: None,
                        agent_stamps: None,
                    }
                });
                // Store idempotency entry and session metadata before releasing the request lock.
                let ssh_store = match startup.as_ref() {
                    Some(TerminalStartup::RemoteSsh { host_store_path }) => {
                        Some(host_store_path.clone())
                    }
                    _ => None,
                };
                // Held in memory before anything can see the pane, so an exit or a close that
                // beats the write applies to it. Written once the spawn gates are released.
                let pane_pty = terminal_service.get_session(&session_id);
                pane_records.stage_spawned(
                    SpawnedPane {
                        session_id: &session_id,
                        workspace_id: &workspace_id_owned,
                        worktree: worktree.clone(),
                        cwd: resolved_cwd.to_string_lossy().into_owned(),
                        size: pane_pty.as_ref().map_or((cols, rows), |pty| pty.get_size()),
                        client_request_id: &client_request_id,
                        account_id,
                        shell: shell.as_deref(),
                        startup: spawn_startup.as_ref(),
                        pid: pane_pty.as_ref().and_then(|pty| pty.pid()),
                        restore: restore.as_ref(),
                    }
                    .into_record(),
                    opener,
                );
                session_router.register_workspace(&session_id, &workspace_id_owned, ssh_store);
                spawn_idempotency_cache.lock().insert(
                    client_request_id.to_string(),
                    SpawnCacheEntry {
                        session_id: session_id.clone(),
                        created_at: now,
                        fingerprint: spawn_fingerprint.clone(),
                    },
                );
                let profile_record = launch_profile.as_ref().map(|stored| stored.record.clone());
                let role_pane = launch_profile.as_ref().is_some_and(|stored| {
                    crate::daemon::role_panes::is_role(stored.profile.role)
                });
                let pane_lineage = agent_pane_context
                    .as_ref()
                    .and_then(|ctx| ctx.lineage.clone());
                let pane_name = agent_pane_context
                    .as_ref()
                    .filter(|ctx| ctx.lineage.is_none())
                    .and_then(|ctx| ctx.name.clone());
                let spawned_agent = launched_agent
                    .or_else(|| agent_pane_context.as_ref().map(|ctx| ctx.agent.clone()));
                let shown_to_people_now = {
                    let mut metadata = session_metadata.write();
                    metadata.insert(
                        session_id.clone(),
                        StoredSessionMeta {
                            created_at_unix_ms: Some(unix_ms_now()),
                            launch_profile,
                            pane_name,
                            lineage: pane_lineage,
                            continuity_not_saved: false,
                            spawned_agent,
                            client_request_id: client_request_id.to_string(),
                            machine_session: durable.as_ref().map(|r| r.session.clone()),
                            workspace_id: workspace_id_owned.clone(),
                            worktree,
                            cwd: resolved_cwd,
                            provider_claim: provider_claim.clone(),
                            spawn_fingerprint,
                        },
                    );
                    shown_to_people(&metadata, &session_id)
                        && !pane_records
                            .get(&session_id)
                            .is_some_and(|record| super::pane_continuity::records::is_background(&record))
                };
                if let Some(record) = profile_record {
                    // A resume names its conversation already; a fresh agent reports it later,
                    // possibly before the record above existed.
                    let named = match &provider_claim {
                        Some(claim) => {
                            launch_profiles.bind(&record, &claim.agent_type, &claim.provider_id)
                        }
                        None => Ok(()),
                    };
                    let reported = agent_states.retained_state(&session_id).and_then(|state| {
                        Some((state.agent?, state.provider_session?.id))
                    });
                    let reported = match reported {
                        Some((agent, id)) => launch_profiles.bind(&record, &agent, &id).and_then(
                            |()| {
                                if role_pane {
                                    launch_profiles.role_panes().bind(&session_id, &agent, &id)
                                } else {
                                    Ok(())
                                }
                            },
                        ),
                        None => Ok(()),
                    };
                    if let Err(error) = named.and(reported) {
                        tracing::warn!(%error, "Failed to keep a launch profile");
                    }
                }
                if let Some(claim) = provider_claim {
                    provider_session_claims
                        .lock()
                        .insert(claim, session_id.clone());
                }

                let exit_records = Arc::clone(&pane_records);
                let cleanup_session_id = session_id.clone();
                let cleanup_router = Arc::clone(&session_router);
                let cleanup_cache = Arc::clone(&spawn_idempotency_cache);
                let cleanup_metadata = Arc::clone(&session_metadata);
                let cleanup_claims = Arc::clone(&provider_session_claims);
                let cleanup_desktop_geometries = Arc::clone(&desktop_geometries);
                let cleanup_size_drivers = Arc::clone(&size_drivers);
                let cleanup_agent_states = Arc::clone(&agent_states);
                let cleanup_watch = cleanup_watch.clone();
                let cleanup_prune = Arc::clone(&spawn_prune_pending);
                let handover_manager = handover_manager.clone();
                let terminal_service = Arc::clone(&terminal_service);
                let exited_pty = terminal_service.get_session(&session_id);
                // The spawn's own exit slot: a shell that ends at once may already have left the
                // session registry, and the slot still receives its code.
                let exit_slot = terminal_service.output_hub().exit_status(&session_id);
                let (spawn_cols, spawn_rows) = exited_pty
                    .as_ref()
                    .map(|pty| pty.get_size())
                    .unwrap_or((cols, rows));
                desktop_geometries.lock().insert(
                    session_id.clone(),
                    DesktopGeometry {
                        cols: spawn_cols,
                        rows: spawn_rows,
                        remote_spawn: machine.is_some(),
                    },
                );
                let lifecycle_workspaces = workspace_service.clone();
                let durable_exit = durable.clone();
                let metadata_target = durable.as_ref().map(|record| record.session.target.clone());
                let (lifecycle_done, lifecycle) = tokio::sync::watch::channel(false);
                machine_lifecycles
                    .lock()
                    .insert(session_id.clone(), lifecycle);
                // Persist before starting exit publication, so a fast exit cannot be overwritten
                // by the initial running record. Even on failure, install lifecycle cleanup.
                let persisted = match (&machine, durable) {
                    (Some(machine), Some(record)) => {
                        let result = workspace_service.journal.commit_spawn(
                            &machine.device,
                            &machine.request.request_id,
                            record.clone(),
                        );
                        if result.is_ok() && shown_to_people_now {
                            workspace_service.machine_events.publish(
                                "sessionStarted",
                                Some(&record.session.workspace_id),
                                Some(&record.session.target.session_id),
                                serde_json::json!(record.session),
                            );
                        }
                        result
                    }
                    _ => {
                        // A desktop GUI session has no machine journal record, but the machine
                        // inventory still has to learn it started. Hidden supervisor/worker panes
                        // never appear in the machine inventory, so they emit no `sessionStarted`.
                        if shown_to_people_now {
                            if let Ok(catalog) = workspace_service.catalog() {
                                if catalog.workspaces.contains_key(&workspace_id_owned)
                                    && !crate::ssh::projects::is_remote(&workspace_id_owned)
                                    && !workspace_id_owned.starts_with("ssh:")
                                    && !workspace_id_owned.contains("::")
                                {
                                    workspace_service.machine_events.publish(
                                        "sessionStarted",
                                        Some(&workspace_id_owned),
                                        Some(&session_id),
                                        serde_json::json!({
                                            "sessionId": session_id,
                                            "workspaceId": workspace_id_owned,
                                        }),
                                    );
                                }
                            }
                        }
                        Ok(())
                    }
                };
                #[cfg(feature = "test-support")]
                if machine.is_some() && persisted.is_ok() {
                    let probe = workspace_service.transaction_probe.read().clone();
                    if let Some(probe) = probe {
                        probe("sessionCommitted");
                    }
                }
                let metadata_task = if persisted.is_ok() {
                    metadata_target
                        .map(|target| {
                            session_metadata_events::MetadataOwner {
                                workspaces: workspace_service.clone(),
                                terminals: terminal_service.clone(),
                                metadata: session_metadata.clone(),
                            }
                            .subscribe(target)
                        })
                        .transpose()
                } else {
                    Ok(None)
                };
                ferryx_foundation::task::spawn(async move {
                    let _ = lifecycle_rx.changed().await;
                    // A session handed to a successor daemon is still running there: its worktree
                    // stays held, and neither the journal nor a client may learn of an exit.
                    let handed_over = exited_pty
                        .as_ref()
                        .is_some_and(|pty| pty.is_relinquished());
                    let on_worktree_exit = on_worktree_exit.filter(|_| !handed_over);
                    if let (Some(callback), Some(path)) = (on_worktree_exit, custody_path) {
                        let id = cleanup_session_id.clone();
                        if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
                            callback(&id, &path);
                            Ok(())
                        }).await {
                            tracing::warn!(%error, "Worktree exit custody callback failed");
                        }
                    }
                    match metadata_task {
                        Ok(Some(task)) => {
                            if let Err(error) = task.await {
                                tracing::warn!(%error, "Machine metadata task failed");
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::warn!(%error, "Machine metadata subscription failed")
                        }
                    }
                    let exit_code = exit_slot
                        .and_then(|slot| {
                            let code = *slot.read();
                            code
                        })
                        .or_else(|| {
                            exited_pty.as_ref().and_then(|p| match p.state() {
                                PtySessionState::Exited { code } => code,
                                _ => None,
                            })
                        });
                    // Beside the exit events, so that no client waits for this disk write. The
                    // lifecycle is not done before it is.
                    let exit_recorded = {
                        let session_id = cleanup_session_id.clone();
                        // Before the journal says so, which asks whether the exit is final.
                        exit_records.note_end(&session_id, handed_over);
                        ferryx_foundation::task::spawn(async move {
                            exit_records
                                .process_ended(&session_id, exit_code, handed_over)
                                .await;
                        })
                    };
                    let had_durable_exit = durable_exit.is_some();
                    let gui_exit_workspaces = Arc::clone(&lifecycle_workspaces);
                    if let Some(mut record) = durable_exit.filter(|_| !handed_over) {
                        record.session.running = false;
                        record.exit = Some(crate::remote::machine_protocol::ExitMetadata {
                            code: exit_code,
                            signal: None,
                        });
                        if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
                            lifecycle_workspaces
                                .journal
                                .save_session(record.clone())
                                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                            let record = lifecycle_workspaces
                                .journal
                                .session(&record.session.target.session_id)
                                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                                .ok_or_else(|| {
                                    ferryx_foundation::ipc_error::IpcError::internal("SESSION_NOT_FOUND")
                                })?;
                            lifecycle_workspaces.machine_events.publish(
                                "sessionExited",
                                Some(&record.session.workspace_id),
                                Some(&record.session.target.session_id),
                                serde_json::json!({"session":record.session,"exit":record.exit}),
                            );
                            Ok(())
                        })
                        .await
                        {
                            tracing::error!(%error, "Machine exit persistence failed");
                        }
                    }
                    cleanup_router.remove_workspace(&cleanup_session_id);
                    if let Some(hub) = &cleanup_watch {
                        hub.unwatch(&cleanup_session_id);
                    }
                    let ended_state = cleanup_agent_states.retained_state(&cleanup_session_id);
                    cleanup_agent_states.remove(&cleanup_session_id);
                    cleanup_cache
                        .lock()
                        .retain(|_, entry| entry.session_id != cleanup_session_id);
                    let removed_meta = cleanup_metadata.write().remove(&cleanup_session_id);
                    if let Some(meta) = removed_meta {
                        if !had_durable_exit && !handed_over {
                            // A desktop GUI session has no machine journal record, but the machine
                            // inventory still has to learn it exited.
                            let exit_workspaces = Arc::clone(&gui_exit_workspaces);
                            let workspace_id = meta.workspace_id.clone();
                            let event_session_id = cleanup_session_id.clone();
                            if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
                                let catalog = exit_workspaces
                                    .catalog()
                                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                                if catalog.workspaces.contains_key(&workspace_id)
                                    && !crate::ssh::projects::is_remote(&workspace_id)
                                    && !workspace_id.starts_with("ssh:")
                                    && !workspace_id.contains("::")
                                {
                                    exit_workspaces.machine_events.publish(
                                        "sessionExited",
                                        Some(&workspace_id),
                                        Some(&event_session_id),
                                        serde_json::json!({
                                            "sessionId": event_session_id,
                                            "workspaceId": workspace_id,
                                        }),
                                    );
                                }
                                Ok(())
                            })
                            .await
                            {
                                tracing::error!(%error, session_id = %cleanup_session_id, "Desktop session exit event publication failed");
                            }
                        }
                        // A successor daemon still runs a handed-over pane and its files.
                        if let Some(stored) = meta.launch_profile.filter(|_| !handed_over) {
                            let ended_session = cleanup_session_id.clone();
                            let exit = crate::daemon::role_panes::PaneExit::from_status(
                                exited_pty.as_ref().and_then(|pty| match pty.state() {
                                    PtySessionState::Exited { code } => code,
                                    _ => None,
                                }),
                                exited_pty
                                    .as_ref()
                                    .and_then(|pty| pty.exit_signal())
                                    .as_deref(),
                            );
                            let ended = ferryx_foundation::task::spawn_blocking(move || {
                                launch_profiles.end_pane(
                                    &ended_session,
                                    &stored,
                                    ended_state.as_ref(),
                                    Some(exit),
                                )
                            });
                            if let Err(error) = ended.await {
                                tracing::warn!(%error, "Launch profile cleanup failed");
                            }
                        }
                        if let Some(claim) = meta.provider_claim {
                            cleanup_claims
                                .lock()
                                .retain(|key, owner| key != &claim || owner != &cleanup_session_id);
                        }
                    }
                    cleanup_desktop_geometries
                        .lock()
                        .remove(&cleanup_session_id);
                    cleanup_size_drivers.lock().remove(&cleanup_session_id);
                    if let Err(error) = exit_recorded.await {
                        tracing::error!(%error, session_id = %cleanup_session_id, "Recording the pane exit failed");
                    }
                    cleanup_prune.store(true, std::sync::atomic::Ordering::Release);
                    if let Some(manager) = handover_manager.upgrade() {
                        manager.check_retirement_if_empty(&terminal_service);
                    }
                    lifecycle_done.send_replace(true);
                    machine_lifecycles.lock().remove(&cleanup_session_id);
                });

                if persisted.is_ok() {
                    if let Some(hub) = &agent_watch {
                        hub.watch(&session_id);
                    }
                }
                if let Err(error) = persisted {
                    // The caller never learns this session's id, so it is handed back for
                    // teardown instead of being left running with nobody able to reach it.
                    *uncommitted_session.lock() = Some(session_id);
                    return Err(error.into());
                }
                Ok(session_id)
            })();
            let mut result = result;
            // The record write holds no spawn, admission or workspace gate.
            drop(_workspace_gate);
            drop(catalog_gate);
            drop(_admission);
            drop(_spawn_guard);
            match &result {
                Err(_) => {
                    if let Some(session_id) = uncommitted_session.lock().as_deref() {
                        pane_records.discard(session_id);
                    }
                }
                Ok(session_id) => {
                    let session_id = session_id.clone();
                    let saved = pane_records.flush_blocking();
                    match (&restore, saved) {
                        (Some(restore), Ok(()))
                            if pane_records.restore_cancelled(&restore.recovered_from) =>
                        {
                            *uncommitted_session.lock() = Some(session_id);
                            result = Err(SpawnError::Other("PANE_RESTORE_CANCELLED".into()));
                        }
                        (Some(_), Err(error)) => {
                            pane_records.discard(&session_id);
                            unsaved_restore_flag.store(true, Ordering::Release);
                            *uncommitted_session.lock() = Some(session_id);
                            result = Err(SpawnError::Other(format!(
                                "PANE_RECORD_NOT_SAVED: {error}"
                            )));
                        }
                        (None, Err(error)) => {
                            tracing::warn!(
                                %error,
                                %session_id,
                                "This pane will not be restored after a crash until it is saved"
                            );
                            // Each statement releases the table before clients are told to read it.
                            let marked = session_metadata.write().get_mut(&session_id).map(|meta| {
                                meta.continuity_not_saved = true;
                                meta.workspace_id.clone()
                            });
                            if let Some(workspace_id) = marked {
                                publish_pane_change(&workspace_id, &session_id);
                            }
                            let metadata = Arc::clone(&session_metadata);
                            let publish = publish_pane_change.clone();
                            let saved_id = session_id.clone();
                            pane_records.retry_until_saved(session_id, move || {
                                let cleared = metadata.write().get_mut(&saved_id).map(|meta| {
                                    meta.continuity_not_saved = false;
                                    meta.workspace_id.clone()
                                });
                                if let Some(workspace_id) = cleared {
                                    publish(&workspace_id, &saved_id);
                                }
                            });
                        }
                        // Paired desktops hear `sessionStarted`. A restore announces itself.
                        (None, Ok(())) if pane_records.awaits_tab(&session_id) => {
                            announce_pane(&session_id);
                        }
                        (_, Ok(())) => {}
                    }
                }
            }
            Ok(result)
        })
        .await
        .map_err(|error| SpawnError::Other(error.to_string()))?;
        if spawn_result.is_err() {
            if let Some(principal) = minted_principal {
                self.revoke_minted_session_capability(&principal).await;
            }
        }
        let uncommitted_to_close = uncommitted.lock().take();
        if let Some(session_id) = uncommitted_to_close {
            // A restore that could not be saved must not record a close: the lost pane stays
            // restorable.
            if unsaved_restore.load(Ordering::Acquire) {
                if let Err(error) = self.terminal_service.close_session(&session_id).await {
                    tracing::warn!(%session_id, %error, "Failed to close an unrecorded restore");
                }
                self.release_session_ownership(&session_id);
            } else if let Err(error) = self.handle_close(&session_id).await {
                tracing::warn!(%session_id, %error, "Failed to close a spawned session whose journal commit failed");
            }
        }
        spawn_result
    }

    pub(crate) async fn validate_session_ssh_target(
        &self,
        session_id: &str,
    ) -> Result<(), ferryx_foundation::ipc_error::IpcError> {
        let meta = self.session_metadata.read().get(session_id).cloned();
        if let Some(meta) = meta {
            if crate::ssh::projects::is_remote(&meta.workspace_id) {
                let path = self.ssh_store_path.clone();
                ferryx_foundation::blocking::run_blocking(move || {
                    crate::ssh::projects::resolve(&path, &meta.workspace_id)
                })
                .await?;
            }
        }
        Ok(())
    }

    pub(super) fn owned(&self) -> Arc<Self> {
        self.this.upgrade().expect("a borrowed service is alive")
    }

    pub async fn handle_close(&self, session_id: &str) -> Result<(), crate::terminal::PtyError> {
        self.close_with(session_id, false).await
    }

    /// A user close: also ends a pane on an SSH target's daemon with `removePanes`. The layouts
    /// of this daemon are the caller's to update, with [`Self::remove_panes_of`].
    pub async fn close_with(
        &self,
        session_id: &str,
        remove_panes: bool,
    ) -> Result<(), crate::terminal::PtyError> {
        self.close_for(
            session_id,
            crate::terminal::session::ClosePurpose::Pane,
            remove_panes,
        )
        .await
    }

    /// [`Self::close_with`] for `purpose`: a stop of the pane's work also ends its process tree.
    pub async fn close_for(
        &self,
        session_id: &str,
        purpose: crate::terminal::session::ClosePurpose,
        remove_panes: bool,
    ) -> Result<(), crate::terminal::PtyError> {
        let this = self.owned();
        let session_id = session_id.to_string();
        ferryx_foundation::task::spawn(async move {
            this.close_pane(&session_id, purpose, remove_panes, false)
                .await
        })
        .await
        .map_err(|error| crate::terminal::PtyError::Other(error.to_string()))?
    }

    async fn close_pane(
        &self,
        session_id: &str,
        purpose: crate::terminal::session::ClosePurpose,
        remove_panes: bool,
        removing_project: bool,
    ) -> Result<(), crate::terminal::PtyError> {
        // A pending SSH leaf has neither a pane record nor a paired proxy here.
        if let Some(closed) = self.close_pending_pane(session_id).await {
            return closed.map_err(|code| {
                crate::terminal::PtyError::Other(format!("REMOTE_CLOSE_FAILED: {code}"))
            });
        }
        let _moving = if crate::terminal::paired_runtime::Runtime::owns(session_id) {
            Some(self.lock_ssh_pane(session_id).await)
        } else {
            None
        };
        let current = self.close_pane_id(session_id).await;
        let session_id = current.as_str();
        self.end_survivor(session_id)
            .await
            .map_err(crate::terminal::PtyError::Other)?;
        if remove_panes && crate::terminal::paired_runtime::Runtime::owns(session_id) {
            return self.close_with_intent(session_id).await.map_err(|code| {
                crate::terminal::PtyError::Other(format!("REMOTE_CLOSE_FAILED: {code}"))
            });
        }
        let ticket = self
            .pane_records
            .begin(session_id, PaneState::Closing)
            .await
            .map_err(|error| {
                crate::terminal::PtyError::Other(format!("PANE_CLOSE_NOT_SAVED: {error}"))
            })?;
        let remote = self.terminal_service.remote().contains(session_id);
        // A pane on an SSH target's own daemon is a paired proxy. Closing it must end the PTY
        // on the target too, whatever asked for the close (pane close, Remove Project, split
        // cancel): the proxy detach alone leaves that PTY running with no pane. A pure detach
        // (GUI disconnect, reattach, drag) goes through `PairedTerminalDetach`, never here.
        let descriptor = self.paired_ssh_descriptor(session_id).await;
        let paired_ssh = descriptor.is_some();
        self.forget_role_pane_before_close(session_id).await;
        let closed = self
            .terminal_service
            .close_session_for(session_id, purpose)
            .await;
        let target_closed = match descriptor {
            Some(descriptor) => {
                self.close_paired_ssh_target(session_id, descriptor, remove_panes, removing_project)
                    .await
            }
            // No descriptor: nothing on a target to stop, so a durable record has nothing to keep.
            None => {
                self.forget_paired_ssh_pane(session_id).await;
                Ok(())
            }
        };
        // A failed local close leaves the session running, so it keeps its ownership for a
        // retry. A remote close forgets the session even when its target could not be stopped
        // (host unreachable or target already gone), so its ownership must be released too.
        // A paired SSH pane is forgotten the same way.
        if closed.is_err() && !remote && !paired_ssh {
            self.pane_records.settle(ticket, true).await;
            return closed;
        }
        self.pane_records.settle(ticket, false).await;
        self.release_session_ownership(session_id);
        self.session_removed(session_id);
        self.agent_states.remove(session_id);
        self.delete_scrollback_for_closed_session(session_id).await;
        if remote {
            self.persist_remote_sessions_at(self.remote_sessions_path.clone())
                .await
                .map_err(crate::terminal::PtyError::Other)?;
        }
        closed.and(target_closed)
    }

    /// The stored descriptor of `session_id` when it is a paired pane on an SSH target's daemon.
    /// The pane's own record names an `ssh:` project; after a restart that record is gone, so
    /// the durable pane record, then the inventory row reached over an SSH forward
    /// (`ssh_host_id`), decide instead.
    async fn paired_ssh_descriptor(
        &self,
        session_id: &str,
    ) -> Option<crate::terminal::paired_daemon::Descriptor> {
        if !crate::terminal::paired_runtime::Runtime::owns(session_id) {
            return None;
        }
        let descriptor = self.terminal_service.paired().descriptor(session_id)?;
        let ssh_project = self
            .session_metadata
            .read()
            .get(session_id)
            .map(|meta| crate::ssh::projects::is_remote(&meta.workspace_id));
        if let Some(ssh_project) = ssh_project {
            return ssh_project.then_some(descriptor);
        }
        let panes = self.paired_ssh_panes_path();
        let recorded = ferryx_foundation::blocking::run_blocking(move || {
            super::paired_ssh_panes::load(&panes)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .is_ok_and(|panes| panes.contains_key(session_id));
        if recorded {
            return Some(descriptor);
        }
        let service = self.paired_hosts.lock().clone()?;
        let hosts = service.list().await.ok()?;
        hosts
            .iter()
            .any(|host| host.host_id == descriptor.host_id && host.ssh_host_id.is_some())
            .then_some(descriptor)
    }

    /// Fails on an unreadable mark file, so that nothing is ended on a guess.
    async fn is_adopted_ssh_pane(
        &self,
        session_id: &str,
    ) -> Result<bool, crate::terminal::PtyError> {
        let (adopted, pane) = (self.adopted_ssh_panes_path(), session_id.to_owned());
        ferryx_foundation::blocking::run_blocking(move || {
            super::paired_ssh_panes::load(&adopted)
                .map(|panes| panes.contains_key(&pane))
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| crate::terminal::PtyError::Other(error.message))
    }

    /// Ends the target PTY behind a paired SSH pane, then drops the pane's stored descriptor and
    /// its durable project record. Both stay while the target has not confirmed the stop, so a
    /// later Remove Project or pane close (after a restart too) retries it instead of orphaning
    /// a running PTY.
    async fn close_paired_ssh_target(
        &self,
        session_id: &str,
        descriptor: crate::terminal::paired_daemon::Descriptor,
        remove_panes: bool,
        removing_project: bool,
    ) -> Result<(), crate::terminal::PtyError> {
        if removing_project && self.is_adopted_ssh_pane(session_id).await? {
            // Not this desktop's process: no close is sent, whoever holds control of it.
            self.terminal_service.paired().remove_descriptor(session_id);
            self.forget_paired_ssh_pane(session_id).await;
            return Ok(());
        }
        let service = self.paired_hosts.lock().clone().ok_or_else(|| {
            crate::terminal::PtyError::Other("MACHINE_SERVICE_UNAVAILABLE".into())
        })?;
        let closed = crate::ssh::daemon_route::close_session(
            &service,
            &descriptor.host_id,
            descriptor.generation,
            &descriptor.target,
            remove_panes,
        )
        .await;
        if let Err(error) = closed {
            // The target's own session is refused, not lost: it stays reachable over there.
            if !(removing_project && error.code == "SESSION_STILL_RUNNING") {
                return Err(crate::terminal::PtyError::Other(format!(
                    "REMOTE_CLOSE_FAILED: {} (host {}, session {})",
                    error.code, descriptor.host_id, descriptor.target.session_id
                )));
            }
        }
        self.terminal_service.paired().remove_descriptor(session_id);
        self.forget_paired_ssh_pane(session_id).await;
        Ok(())
    }

    pub async fn handle_hibernate(
        &self,
        session_id: &str,
    ) -> Result<(), crate::terminal::PtyError> {
        let this = self.owned();
        let session_id = session_id.to_string();
        ferryx_foundation::task::spawn(async move { this.hibernate_pane(&session_id).await })
            .await
            .map_err(|error| crate::terminal::PtyError::Other(error.to_string()))?
    }

    async fn hibernate_pane(&self, session_id: &str) -> Result<(), crate::terminal::PtyError> {
        let ticket = self
            .pane_records
            .begin(session_id, PaneState::Hibernated)
            .await
            .map_err(|error| {
                crate::terminal::PtyError::Other(format!("PANE_HIBERNATE_NOT_SAVED: {error}"))
            })?;
        if let Err(error) = self.terminal_service.hibernate_session(session_id).await {
            // The record decides between its old state and an exit seen meanwhile.
            self.pane_records.settle(ticket, true).await;
            return Err(error);
        }
        self.release_session_ownership(session_id);
        self.unwatch_agent_session(session_id);
        self.agent_states.remove(session_id);
        Ok(())
    }

    pub(super) async fn handle_suspend(
        &self,
        session_id: &str,
    ) -> Result<(), crate::terminal::PtyError> {
        self.terminal_service.suspend_session(session_id).await
    }

    pub(super) async fn handle_resume(
        &self,
        session_id: &str,
    ) -> Result<(), crate::terminal::PtyError> {
        self.terminal_service.resume_session(session_id).await
    }

    /// Whether this daemon holds `session_id` at all, live or ended: a PTY, a keeper session or
    /// a remote connection.
    pub fn session_is_held(&self, session_id: &str) -> bool {
        self.terminal_service.remote().details(session_id).is_some()
            || self.terminal_service.get_session(session_id).is_some()
            || self.terminal_service.keeper_serves(session_id)
    }

    pub fn session_is_live(&self, session_id: &str) -> bool {
        if let Some(details) = self.terminal_service.remote().details(session_id) {
            return details.state != crate::terminal::remote::RemoteConnectionState::Expired
                || details.failure.as_ref().is_some_and(|failure| {
                    failure.kind == crate::terminal::remote::RemoteFailureKind::Transport
                });
        }
        if self
            .terminal_service
            .get_session(session_id)
            .is_some_and(|session| {
                matches!(
                    session.state(),
                    PtySessionState::Starting | PtySessionState::Running
                )
            })
        {
            return true;
        }
        // A recovered keeper session has no `PtySession` here, so the lookup above is false for a
        // session this daemon is serving. Without this arm the spawn ownership prune reads that
        // false as "dead" and releases the session's metadata,
        // spawn-cache entry and provider claim while the keeper is still running the child.
        self.terminal_service.keeper_serves(session_id)
    }

    pub fn release_session_ownership(&self, session_id: &str) {
        self.session_router.remove_workspace(session_id);
        self.desktop_geometries.lock().remove(session_id);
        self.size_drivers.lock().remove(session_id);
        self.spawn_idempotency_cache
            .lock()
            .retain(|_, entry| entry.session_id != session_id);
        let removed = self.session_metadata.write().remove(session_id);
        if let Some(meta) = removed {
            let handed_over = self
                .terminal_service
                .get_session(session_id)
                .is_some_and(|pty| pty.is_relinquished());
            if let Some(stored) = meta.launch_profile.filter(|_| !handed_over) {
                let store = self.launch_profile_store();
                let ended_state = self.agent_states.retained_state(session_id);
                let ended_session = session_id.to_owned();
                ferryx_foundation::task::spawn_blocking(move || {
                    store.end_pane(&ended_session, &stored, ended_state.as_ref(), None)
                });
            }
            if let Some(claim) = meta.provider_claim {
                self.provider_session_claims
                    .lock()
                    .retain(|key, owner| key != &claim || owner != session_id);
            }
        }
    }

    /// A resumed agent that exits hands its PTY back to a shell; the conversation is no longer
    /// running there, so the pane must stop claiming it or a later resume would adopt the shell.
    pub(super) fn release_provider_claim(&self, session_id: &str) {
        let mut metadata = self.session_metadata.write();
        let Some(claim) = metadata
            .get_mut(session_id)
            .and_then(|meta| meta.provider_claim.take())
        else {
            return;
        };
        self.provider_session_claims
            .lock()
            .retain(|key, owner| key != &claim || owner != session_id);
    }

    /// Releases a session's ownership when it is no longer live and no paired recovery holds it;
    /// the same rule `prune_dead_spawn_ownership` applies to every session.
    fn release_if_dead(&self, session_id: &str) {
        if !self.session_is_live(session_id)
            && self
                .terminal_service
                .paired()
                .recovery_outcome(session_id)
                .is_none()
        {
            self.release_session_ownership(session_id);
        }
    }

    /// The live session an earlier spawn with this request id created, if any. Dead entries this
    /// lookup reads are released on the way.
    fn replay_spawn_request(
        &self,
        client_request_id: &str,
        fingerprint: &SpawnRequestFingerprint,
        now: Instant,
    ) -> Result<Option<String>, SpawnError> {
        let reused = || {
            SpawnError::Other(format!(
                "clientRequestId '{client_request_id}' {SPAWN_REQUEST_REUSED}"
            ))
        };
        let stale = {
            let mut cache = self.spawn_idempotency_cache.lock();
            let hit = cache.get(client_request_id).map(|entry| {
                (
                    entry.session_id.clone(),
                    entry.fingerprint == *fingerprint,
                    now.duration_since(entry.created_at) <= SPAWN_REQUEST_TTL,
                )
            });
            match hit {
                Some((session_id, same_request, fresh))
                    if fresh && self.session_is_live(&session_id) =>
                {
                    if !same_request {
                        return Err(reused());
                    }
                    if let Some(entry) = cache.get_mut(client_request_id) {
                        entry.created_at = now;
                    }
                    return Ok(Some(session_id));
                }
                Some(_) => cache
                    .remove(client_request_id)
                    .map(|entry| entry.session_id),
                None => None,
            }
        };
        if let Some(session_id) = stale {
            self.release_if_dead(&session_id);
        }
        let candidates: Vec<(String, SpawnRequestFingerprint)> = {
            let metadata = self.session_metadata.read();
            metadata
                .sessions_for_request(client_request_id)
                .iter()
                .filter_map(|id| {
                    metadata
                        .get(id)
                        .map(|meta| (id.clone(), meta.spawn_fingerprint.clone()))
                })
                .collect()
        };
        for (session_id, existing) in candidates {
            if !self.session_is_live(&session_id) {
                self.release_if_dead(&session_id);
                continue;
            }
            if existing != *fingerprint {
                return Err(reused());
            }
            self.spawn_idempotency_cache.lock().insert(
                client_request_id.to_string(),
                SpawnCacheEntry {
                    session_id: session_id.clone(),
                    created_at: now,
                    fingerprint: existing,
                },
            );
            return Ok(Some(session_id));
        }
        Ok(None)
    }

    pub(super) fn prune_dead_spawn_ownership(&self, now: Instant) {
        let dead_sessions: Vec<String> = self
            .session_metadata
            .read()
            .keys()
            .filter(|session_id| {
                !self.session_is_live(session_id)
                    && self
                        .terminal_service
                        .paired()
                        .recovery_outcome(session_id)
                        .is_none()
            })
            .cloned()
            .collect();
        for session_id in dead_sessions {
            self.release_session_ownership(&session_id);
        }
        self.spawn_idempotency_cache.lock().retain(|_, entry| {
            now.duration_since(entry.created_at) <= SPAWN_REQUEST_TTL
                && self.session_is_live(&entry.session_id)
        });
        self.provider_session_claims
            .lock()
            .retain(|_, session_id| self.session_is_live(session_id));
    }

    #[cfg(feature = "test-support")]
    pub fn retain_paired_metadata_for_test(&self, source: &str, id: &str) {
        let mut metadata = self.session_metadata.write();
        let mut meta = metadata
            .get(source)
            .expect("source session metadata")
            .clone();
        meta.machine_session = None;
        meta.provider_claim = None;
        metadata.insert(id.into(), meta);
        drop(metadata);
        self.prune_dead_spawn_ownership(Instant::now());
    }

    /// Records `id` as a pane of the SSH project `workspace_id`, the records `spawn_remote`
    /// writes (in memory and on disk) for a pane it opened on the target's daemon.
    #[cfg(feature = "test-support")]
    pub fn record_ssh_paired_pane_for_test(&self, id: &str, workspace_id: &str) {
        super::paired_ssh_panes::insert(&self.paired_ssh_panes_path(), id, workspace_id)
            .expect("record the SSH pane on disk");
        let fingerprint = SpawnRequestFingerprint {
            workspace_id: workspace_id.into(),
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
            provider_claim: None,
            startup: None,
            requested_session_id: None,
        };
        self.session_metadata.write().insert(
            id.into(),
            StoredSessionMeta {
                created_at_unix_ms: None,
                launch_profile: None,
                pane_name: None,
                lineage: None,
                continuity_not_saved: false,
                spawned_agent: None,
                client_request_id: uuid::Uuid::new_v4().to_string(),
                machine_session: None,
                workspace_id: workspace_id.into(),
                worktree: None,
                cwd: PathBuf::from("/"),
                provider_claim: None,
                spawn_fingerprint: fingerprint,
            },
        );
    }

    /// Replaces the SSH pane record file with bytes that do not parse, and returns its path.
    #[cfg(feature = "test-support")]
    pub fn corrupt_ssh_pane_records_for_test(&self) -> PathBuf {
        let path = self.paired_ssh_panes_path();
        std::fs::write(&path, b"{not json").expect("corrupt the SSH pane records");
        path
    }

    #[cfg(feature = "test-support")]
    pub async fn close_for_test(&self, session_id: &str) -> Result<(), crate::terminal::PtyError> {
        self.handle_close(session_id).await
    }

    /// Every close a paired desktop sends here waits for the test's answer.
    #[cfg(feature = "test-support")]
    pub fn hold_machine_closes_for_test(&self) -> tokio::sync::mpsc::UnboundedReceiver<HeldClose> {
        let (hook, held) = tokio::sync::mpsc::unbounded_channel();
        *self.machine_close_hook.lock() = Some(hook);
        held
    }

    /// Leaves `request` as an owner that began it and crashed before recording its outcome does.
    #[cfg(feature = "test-support")]
    pub fn leave_outcome_unknown_for_test(&self, device: &str, request: &str) {
        let journal = &self.workspace_service.journal;
        journal
            .begin(device, request, "closeSession", "lost", "lost")
            .expect("journal begin");
        journal
            .mark_unknown(device, request)
            .expect("journal unknown");
    }

    /// What a daemon restart leaves of a pane: its durable records, but no in-memory one.
    #[cfg(feature = "test-support")]
    pub fn forget_in_memory_ownership_for_test(&self, id: &str) {
        self.release_session_ownership(id);
    }

    #[cfg(feature = "test-support")]
    pub fn mark_ssh_pane_adopted_for_test(&self, id: &str, workspace_id: &str) {
        super::paired_ssh_panes::insert(&self.adopted_ssh_panes_path(), id, workspace_id)
            .expect("mark the SSH pane");
    }

    #[cfg(feature = "test-support")]
    pub fn adopted_ssh_panes_for_test(&self) -> std::collections::BTreeMap<String, String> {
        super::paired_ssh_panes::load(&self.adopted_ssh_panes_path()).expect("adopted SSH panes")
    }

    #[cfg(feature = "test-support")]
    pub fn durable_ssh_panes_for_test(&self) -> std::collections::BTreeMap<String, String> {
        super::paired_ssh_panes::load(&self.paired_ssh_panes_path()).expect("durable SSH panes")
    }

    /// The row this daemon's session list and describe give a pane without a process.
    #[cfg(feature = "test-support")]
    pub fn processless_details_for_test(
        &self,
        id: &str,
    ) -> Option<crate::daemon::protocol::DaemonResponse> {
        self.processless_ids()
            .iter()
            .any(|listed| listed == id)
            .then(|| self.describe_processless(id, 0))?
    }

    /// The host announced that its sessions changed, as its watcher reports it.
    #[cfg(feature = "test-support")]
    pub fn announce_ssh_host_change_for_test(&self, host_id: &str) {
        self.held_ssh_lists.forget(host_id);
    }

    /// The status request of an SSH pane whose attach was refused with `refusal`.
    #[cfg(feature = "test-support")]
    pub async fn restored_ssh_pane_status_for_test(
        &self,
        session_id: &str,
        refusal: &str,
    ) -> Option<crate::terminal::paired_runtime::PairedSessionStatus> {
        let outcome = crate::terminal::paired_runtime::PairedRecoveryOutcome {
            backend_session_id: session_id.to_owned(),
            daemon_epoch: self.epoch.to_string(),
            incarnation: String::new(),
            generation: None,
            state: "blocked".into(),
            blocked_reason: Some(refusal.to_owned()),
            holder: None,
            takeover: false,
            taken_generation: None,
            exit_code: None,
        };
        self.restored_ssh_pane_status(session_id, Some(&outcome))
            .await
    }

    #[cfg(feature = "test-support")]
    pub fn ssh_store_path_for_test(&self) -> PathBuf {
        self.ssh_store_path.clone()
    }

    #[cfg(feature = "test-support")]
    pub fn durable_ssh_aliases_for_test(&self) -> std::collections::BTreeMap<String, String> {
        super::paired_ssh_panes::load(&self.paired_ssh_aliases_path()).expect("durable SSH aliases")
    }

    #[cfg(feature = "test-support")]
    pub fn prune_paired_metadata_for_test(&self) {
        self.prune_dead_spawn_ownership(Instant::now());
    }

    #[cfg(all(feature = "test-support", unix))]
    pub fn expire_spawn_request_for_test(&self, client_request_id: &str) {
        if let Some(entry) = self
            .spawn_idempotency_cache
            .lock()
            .get_mut(client_request_id)
        {
            entry.created_at = Instant::now() - SPAWN_REQUEST_TTL - Duration::from_secs(1);
        }
    }

    #[cfg(all(feature = "test-support", unix))]
    pub fn spawn_cache_len_for_test(&self) -> usize {
        self.spawn_idempotency_cache.lock().len()
    }

    #[cfg(feature = "test-support")]
    pub fn provider_claim_len_for_test(&self) -> usize {
        self.provider_session_claims.lock().len()
    }

    #[cfg(all(feature = "test-support", unix))]
    pub fn reserve_provider_claim_for_test(
        &self,
        client_request_id: &str,
        session_id: &str,
        startup: &TerminalStartup,
    ) -> Result<String, SpawnError> {
        let claim = ProviderSessionClaimKey::from_startup(Some(startup))
            .expect("agent resume startup has a provider claim");
        let mut claims = self.provider_session_claims.lock();
        if let Some(existing_session_id) = claims.get(&claim) {
            return Err(SpawnError::AgentSessionConflict {
                agent_type: claim.agent_type,
                provider_key: claim.provider_key,
                provider_id: claim.provider_id,
                existing_session_id: existing_session_id.clone(),
            });
        }
        claims.insert(claim.clone(), session_id.to_string());
        self.session_metadata.write().insert(
            session_id.to_string(),
            StoredSessionMeta {
                created_at_unix_ms: None,
                launch_profile: None,
                pane_name: None,
                lineage: None,
                continuity_not_saved: false,
                spawned_agent: None,
                client_request_id: client_request_id.to_string(),
                machine_session: None,
                workspace_id: "test".to_string(),
                worktree: None,
                cwd: PathBuf::from("/test"),
                provider_claim: Some(claim),
                spawn_fingerprint: SpawnRequestFingerprint {
                    workspace_id: "test".to_string(),
                    worktree: None,
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    shell: None,
                    provider_claim: ProviderSessionClaimKey::from_startup(Some(startup)),
                    startup: Some(startup.clone()),
                    requested_session_id: None,
                },
            },
        );
        Ok(session_id.to_string())
    }

    /// The daemon's authoritative view of what agent and conversation this session holds, for
    /// `DescribeSession`. Once the foreground agent has exited back to a plain shell
    /// (`session_agent_released`), returns `(None, None, Some(true))` so callers do not keep
    /// treating a shell pane as the exited agent.
    pub fn describe_session_agent(
        &self,
        session_id: &str,
        meta: Option<&StoredSessionMeta>,
    ) -> (
        Option<String>,
        Option<crate::daemon::protocol::AgentProviderSession>,
        Option<bool>,
    ) {
        if self.session_agent_released(session_id) {
            return (None, None, Some(true));
        }
        let live_agent = self.session_agent_type(session_id);
        let machine_agent = meta.and_then(|m| {
            m.machine_session
                .as_ref()
                .and_then(|s| s.agent_type.clone())
        });
        let agent_type = live_agent
            .clone()
            .or_else(|| machine_agent.clone())
            .or_else(|| meta.and_then(|m| m.spawned_agent.clone()));
        // Never pair a newer foreground agent with a different agent family's persisted machine
        // conversation before the new agent's own conversation has been learned.
        let machine_matches_agent = match (&agent_type, &machine_agent) {
            (Some(active), Some(stored)) => {
                crate::terminal::foreground::same_agent_family(active, stored)
            }
            (None, _) => true,
            (Some(_), None) => live_agent.is_none(),
        };
        let provider_session = self.session_shown_provider_session(session_id).or_else(|| {
            machine_matches_agent
                .then(|| {
                    meta.and_then(|m| {
                        m.machine_session
                            .as_ref()
                            .and_then(|s| s.provider_session.clone())
                    })
                })
                .flatten()
        });
        let agent_released = (agent_type.is_some() || provider_session.is_some()).then_some(false);
        (agent_type, provider_session, agent_released)
    }

    pub fn handle_describe_session(&self, session_id: &str) -> DaemonResponse {
        if let Some(details) = self.terminal_service.remote().details(session_id) {
            let d = details.descriptor;
            let meta = self.session_metadata.read().get(session_id).cloned();
            let (agent_type, provider_session, agent_released) =
                self.describe_session_agent(session_id, meta.as_ref());
            let (start_sequence, end_sequence) = self
                .terminal_service
                .output_hub()
                .session_sequence_range(session_id)
                .unwrap_or((None, None));
            return DaemonResponse::DescribeSessionOk {
                daemon_epoch: None,
                session: DaemonSessionDetails {
                    session_id: session_id.into(),
                    workspace_id: Some(d.config.project_id),
                    worktree: meta.as_ref().and_then(|m| m.worktree.clone()),
                    cwd: Some(
                        meta.map(|m| m.cwd.to_string_lossy().into_owned())
                            .filter(|cwd| {
                                crate::terminal::paired_startup::is_plausible_session_cwd_text(cwd)
                            })
                            .unwrap_or(d.config.project_path),
                    ),
                    cols: d.cols,
                    rows: d.rows,
                    running: details.state
                        == crate::terminal::remote::RemoteConnectionState::Connected,
                    start_sequence,
                    end_sequence,
                    last_output_age_ms: None,
                    suspended: false,
                    // Remote-owned session: its reader/kernel state is not observable from this
                    // daemon, so these stay unobserved rather than guessed false.
                    reader_paused: None,
                    kernel_stopped: None,
                    registry_suspended: None,
                    suspension_source: None,
                    // The remote session's own creation identity: minted by the runtime at spawn,
                    // persisted with the descriptor, and never shared with a replacement session.
                    // Reporting `None` here left the attach fence unable to prove identity, so
                    // remote attach was rejected as unprovable (`Attach binding incarnation cannot
                    // be proven`, ipc/terminal.rs).
                    incarnation: Some(d.client_request_id.clone()),
                    recovery_authority: None,
                    is_paired_proxy: Some(false),
                    generation: Some(details.generation.to_string()),
                    stream_attachments: None,
                    target_epoch: None,
                    continuity: self.pane_continuity_of(session_id),
                    agent_type,
                    provider_session,
                    agent_released,
                },
            };
        }
        if super::super::terminal::paired_runtime::Runtime::owns(session_id) {
            if let Some(descriptor) = self.terminal_service.paired().descriptor(session_id) {
                let meta = self.session_metadata.read().get(session_id).cloned();
                let (agent_type, provider_session, agent_released) =
                    self.describe_session_agent(session_id, meta.as_ref());
                let (start_sequence, end_sequence) = self
                    .terminal_service
                    .output_hub()
                    .session_sequence_range(session_id)
                    .unwrap_or((None, None));
                let status = self.terminal_service.paired().recovery_status(session_id);
                let (outcome, generation, exit_code, reason) =
                    status.unwrap_or_else(|| ("owner_unavailable".into(), None, None, None));
                let running = outcome == "proxy_attached";
                // The live proxy's session identity. Reporting `None` here left the
                // attach fence unable to prove identity, so every paired attach was rejected as
                // unprovable (`Attach binding incarnation cannot be proven`, ipc/terminal.rs).
                let incarnation = self
                    .terminal_service
                    .paired()
                    .session_incarnation(session_id);
                let recovery_authority = Some(super::protocol::RecoveryAuthorityEvidence {
                    status: outcome,
                    exit_code,
                    exit_reason: reason,
                    incarnation: incarnation.clone(),
                    daemon_epoch: None,
                    is_paired_proxy: Some(true),
                });
                return DaemonResponse::DescribeSessionOk {
                    daemon_epoch: None,
                    session: DaemonSessionDetails {
                        session_id: session_id.into(),
                        workspace_id: None,
                        worktree: None,
                        cwd: None,
                        cols: 80,
                        rows: 24,
                        running,
                        start_sequence,
                        end_sequence,
                        last_output_age_ms: None,
                        suspended: false,
                        // Remote-owned session: not observable from this daemon (see the paired arm).
                        reader_paused: None,
                        kernel_stopped: None,
                        registry_suspended: None,
                        suspension_source: None,
                        incarnation,
                        recovery_authority,
                        is_paired_proxy: Some(true),
                        generation: generation.map(|g| g.0.to_string()),
                        stream_attachments: None,
                        target_epoch: Some(descriptor.target.daemon_epoch.0.to_string()),
                        continuity: None,
                        agent_type,
                        provider_session,
                        agent_released,
                    },
                };
            }
        }
        let Some(pty_session) = self.terminal_service.get_session(session_id) else {
            // A recovered keeper session has no `PtySession` in this daemon's map, so the fallback
            // is the only place it can be described. Keeping it below the direct lookup means a
            // session
            // this daemon really holds is never described from the keeper's coarser record.
            #[cfg(unix)]
            if let Some(keeper) = self.terminal_service.keeper() {
                if let Some(status) = keeper
                    .statuses()
                    .into_iter()
                    .find(|s| s.session_id == session_id)
                {
                    return keeper_describe_ok(self, session_id, &status);
                }
            }
            return DaemonResponse::Error {
                message: format!("Session '{session_id}' not found"),
                code: Some("SESSION_NOT_FOUND".to_string()),
                details: Some(serde_json::json!({
                    "source": "daemon_describe",
                    "kind": "session_not_found",
                    "sessionId": session_id,
                    "recoveryOutcome": "retryable",
                    "reason": "scoped_missing",
                })),
            };
        };

        let (cols, rows) = pty_session.get_size();
        let pty_state = pty_session.state();
        let running = matches!(
            pty_state,
            PtySessionState::Starting | PtySessionState::Running
        );
        let exit_code = match pty_state {
            PtySessionState::Exited { code } => code,
            _ => None,
        };
        let is_affirmative_exit = matches!(
            pty_state,
            PtySessionState::Exited { .. } | PtySessionState::Failed { .. }
        );
        let status = if running {
            "running"
        } else if is_affirmative_exit {
            "affirmative_exit"
        } else {
            "unconfirmed"
        };
        let pty_incarnation = pty_session.incarnation().map(str::to_owned);
        let recovery_authority = Some(super::protocol::RecoveryAuthorityEvidence {
            status: status.to_string(),
            exit_code,
            exit_reason: None,
            incarnation: pty_incarnation.clone(),
            daemon_epoch: None,
            is_paired_proxy: Some(false),
        });
        let (start_sequence, end_sequence) = self
            .terminal_service
            .output_hub()
            .session_sequence_range(session_id)
            .unwrap_or((None, None));

        let meta = self.session_metadata.read().get(session_id).cloned();
        let (agent_type, provider_session, agent_released) =
            self.describe_session_agent(session_id, meta.as_ref());
        let worktree_cwd = pty_session
            .worktree_path()
            .map(|p| p.to_string_lossy().to_string());
        let (workspace_id, worktree, cwd) = match meta {
            Some(m) => (
                Some(m.workspace_id),
                m.worktree,
                serveable_local_cwd(&m.cwd, worktree_cwd),
            ),
            None => (None, None, worktree_cwd),
        };

        DaemonResponse::DescribeSessionOk {
            daemon_epoch: None,
            session: DaemonSessionDetails {
                session_id: session_id.to_string(),
                workspace_id,
                worktree,
                cwd,
                cols,
                rows,
                running,
                start_sequence,
                end_sequence,
                last_output_age_ms: pty_session.last_output_age_ms(),
                // Unix answers from the kernel; Windows has no queryable NtSuspendProcess
                // state, so it falls back to the daemon's own lifecycle record.
                suspended: pty_session.process_stopped()
                    || (cfg!(windows)
                        && self.terminal_service.process_state(session_id)
                            == Some(
                                crate::daemon::session_lifecycle::SessionProcessState::Suspended,
                            )),
                // Observed from the live PTY session. The presentation-recovery verdict needs
                // real reader/kernel facts, and this arm has the session in hand.
                reader_paused: Some(pty_session.is_reader_paused()),
                kernel_stopped: Some(pty_session.process_stopped()),
                // The suspension ownership subsystem's own answer for this session,
                // computed from the session's real identity: whether the stop the
                // kernel reports is one this daemon actuated. Reporting `None` here
                // made every stop unattributable, so a genuinely external stop could
                // not be told apart from a Ferryx-owned one and `externally-stopped`
                // could never be attested from any lane.
                registry_suspended: Some(
                    self.terminal_service.process_state(session_id)
                        == Some(crate::daemon::session_lifecycle::SessionProcessState::Suspended),
                ),
                suspension_source: Some(
                    match pty_session.suspension_target().ok().and_then(|target| {
                        crate::terminal::suspension::classify_stop_source(&target).ok()
                    }) {
                        Some(crate::terminal::suspension::SuspensionSource::FerryxOwned) => {
                            "ferryx-owned"
                        }
                        Some(crate::terminal::suspension::SuspensionSource::External) => {
                            "external-kernel"
                        }
                        _ => "unknown",
                    }
                    .to_string(),
                ),
                incarnation: pty_incarnation,
                recovery_authority,
                is_paired_proxy: Some(false),
                generation: None,
                stream_attachments: None,
                target_epoch: None,
                continuity: self.pane_continuity_of(session_id),
                agent_type,
                provider_session,
                agent_released,
            },
        }
    }
}

/// Describes a session the keeper holds rather than one whose PTY master this daemon holds.
///
/// A session an earlier build spawned on the keeper has no `PtySession`, so
/// `TerminalService::get_session` -- which reads only that map -- cannot see it. Without this
/// fallback `handle_describe_session` answered such a session `Session '<id>' not found` with no
/// code, which a client cannot tell from a session that never existed.
///
/// The identity (pid and epoch) comes from the keeper's own status record for the session, because
/// the keeper holds the master; geometry and cwd come from the metadata the spawn already recorded
/// under this id, so both are reported exactly as for a direct session rather than guessed from the
/// daemon's view.
#[cfg(unix)]
fn keeper_describe_ok(
    service: &DaemonSessionService,
    session_id: &str,
    status: &crate::daemon::keeper_session::KeeperSessionStatus,
) -> DaemonResponse {
    let meta = service.session_metadata.read().get(session_id).cloned();
    let (agent_type, provider_session, agent_released) =
        service.describe_session_agent(session_id, meta.as_ref());
    let (workspace_id, worktree, cwd, cols, rows) = match meta {
        Some(meta) => {
            let fingerprint = meta.spawn_fingerprint;
            let cwd = serveable_local_cwd(&meta.cwd, fingerprint.cwd);
            (
                Some(meta.workspace_id),
                meta.worktree,
                cwd,
                fingerprint.cols,
                fingerprint.rows,
            )
        }
        // A keeper session always has metadata: the spawn that created it wrote one under the same
        // id. This arm only keeps the function total for a session whose record was pruned.
        None => (None, None, None, 80, 24),
    };
    let (start_sequence, end_sequence) = service
        .terminal_service
        .output_hub()
        .session_sequence_range(session_id)
        .unwrap_or((None, None));
    let incarnation = format!("keeper:{}", status.pid);
    let recovery_authority = Some(super::protocol::RecoveryAuthorityEvidence {
        status: "running".to_string(),
        exit_code: None,
        exit_reason: None,
        incarnation: Some(incarnation.clone()),
        daemon_epoch: None,
        is_paired_proxy: Some(false),
    });
    DaemonResponse::DescribeSessionOk {
        daemon_epoch: None,
        session: DaemonSessionDetails {
            session_id: session_id.to_string(),
            workspace_id,
            worktree,
            cwd,
            cols,
            rows,
            running: true,
            start_sequence,
            end_sequence,
            last_output_age_ms: None,
            suspended: false,
            // The keeper holds the master, so this daemon cannot observe the reader or the kernel
            // stop state. Reported as unobserved rather than guessed false.
            reader_paused: None,
            kernel_stopped: None,
            registry_suspended: None,
            suspension_source: None,
            incarnation: Some(incarnation),
            recovery_authority,
            is_paired_proxy: Some(false),
            generation: Some(status.epoch.to_string()),
            stream_attachments: None,
            target_epoch: None,
            continuity: service.pane_continuity_of(session_id),
            agent_type,
            provider_session,
            agent_released,
        },
    }
}

/// How long a remote spawn's request marker (`remote-request-<sha256>.json`) is kept. The marker
/// only refuses a retry of the same client request id while that spawn's outcome is uncertain;
/// nothing else reads it, and it is never removed on success, so without a sweep they accumulate
/// (one file plus one `.json.lock` per remote spawn, ever).
pub const REMOTE_REQUEST_TTL: std::time::Duration =
    std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Removes request markers in `dir` (and their lock files) whose last write is older than `ttl`,
/// plus lock files older than `ttl` whose marker is already gone. A marker whose lock someone
/// holds right now is skipped. Blocking: call through `ferryx_foundation::blocking::run_blocking`. Returns how many
/// files were removed.
pub fn sweep_stale_remote_requests(dir: &Path, ttl: std::time::Duration, now: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.starts_with("remote-request-") {
            continue;
        }
        // `DirEntry::metadata` does not follow symlinks; only regular files are swept.
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let old_enough = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= ttl);
        if !meta.is_file() || !old_enough {
            continue;
        }
        let path = entry.path();
        let (marker, lock_path) = if let Some(stem) = name.strip_suffix(".json.lock") {
            let marker = dir.join(format!("{stem}.json"));
            if std::fs::symlink_metadata(&marker).is_ok() {
                // The marker decides for both files.
                continue;
            }
            (None, path)
        } else if name.ends_with(".json") {
            let lock_path = path.with_extension("json.lock");
            (Some(path), lock_path)
        } else {
            continue;
        };
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .ok();
        if let Some(lock) = &lock {
            if lock.try_lock().is_err() {
                continue;
            }
        }
        if let Some(marker) = &marker {
            if std::fs::remove_file(marker).is_err() {
                continue;
            }
            removed += 1;
        }
        // Unlock before unlinking: Windows cannot delete a file that is still open.
        let held = lock.is_some();
        drop(lock);
        if held && std::fs::remove_file(&lock_path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// How long a negative (`None`) thread-title lookup is cached before re-probing the store.
pub const AGENT_THREAD_TITLE_MISS_TTL: Duration = Duration::from_secs(15);

/// Maximum number of `(agent, provider_session_id)` entries retained in [`AgentThreadTitleCache`].
pub const AGENT_THREAD_TITLE_CACHE_CAPACITY: usize = 2048;

#[derive(Clone, Debug)]
enum CachedThreadTitle {
    Found(String),
    Missing { cached_at: Instant },
}

struct AgentThreadTitleCacheEntry {
    value: CachedThreadTitle,
    last_used: u64,
}

#[derive(Default)]
struct AgentThreadTitleCacheInner {
    entries: HashMap<(String, String), AgentThreadTitleCacheEntry>,
    clock: u64,
}

/// Bounded LRU cache for resolved conversation thread titles, including short-TTL negative misses.
#[derive(Default)]
pub struct AgentThreadTitleCache {
    inner: Mutex<AgentThreadTitleCacheInner>,
}

impl AgentThreadTitleCache {
    /// Returns `Some(Some(title))` on a cached positive hit, `Some(None)` on an unexpired negative
    /// miss, or `None` when the caller should probe the store.
    pub fn get_at(&self, key: &(String, String), now: Instant) -> Option<Option<String>> {
        let mut inner = self.inner.lock();
        inner.clock = inner.clock.wrapping_add(1);
        let tick = inner.clock;
        let entry = inner.entries.get_mut(key)?;
        match &entry.value {
            CachedThreadTitle::Found(title) => {
                entry.last_used = tick;
                Some(Some(title.clone()))
            }
            CachedThreadTitle::Missing { cached_at } => {
                if now.saturating_duration_since(*cached_at) < AGENT_THREAD_TITLE_MISS_TTL {
                    entry.last_used = tick;
                    Some(None)
                } else {
                    inner.entries.remove(key);
                    None
                }
            }
        }
    }

    pub fn insert_at(&self, key: (String, String), title: Option<String>, now: Instant) {
        let mut inner = self.inner.lock();
        inner.clock = inner.clock.wrapping_add(1);
        let tick = inner.clock;
        if !inner.entries.contains_key(&key)
            && inner.entries.len() >= AGENT_THREAD_TITLE_CACHE_CAPACITY
        {
            if let Some(lru_key) = inner
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            {
                inner.entries.remove(&lru_key);
            }
        }
        let value = match title {
            Some(found) => CachedThreadTitle::Found(found),
            None => CachedThreadTitle::Missing { cached_at: now },
        };
        inner.entries.insert(
            key,
            AgentThreadTitleCacheEntry {
                value,
                last_used: tick,
            },
        );
    }

    #[cfg(feature = "test-support")]
    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    #[cfg(feature = "test-support")]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
