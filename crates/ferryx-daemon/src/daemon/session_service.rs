use super::workspace_service::DaemonWorkspaceService;
use crate::remote::machine_protocol::{drop_retired_shared_panes, SharedLayout, SharedTab};
#[path = "predecessor_retire.rs"]
pub(crate) mod predecessor_retire;
#[path = "retained_recovery.rs"]
mod retained_recovery;
use crate::daemon::agent_state::AgentStateHub;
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
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

pub use ferryx_foundation::util::normalize_process_cwd;

#[path = "machine_owner.rs"]
mod machine_owner;
#[path = "session_metadata_events.rs"]
mod session_metadata_events;
#[path = "session_metadata_forward.rs"]
mod session_metadata_forward;
#[path = "session_metadata_provider.rs"]
mod session_metadata_provider;
pub use ferryx_daemon_client::daemon::session_service::{
    PaneSpawnOptions, SpawnOptions, WithPaneEnv, WorktreeCustodyCallback,
};
pub(crate) use session_metadata_provider::AgentReportObservation;

const SPAWN_REQUEST_TTL: Duration = Duration::from_secs(30);

/// Upper bound on how long a local spawn may wait for the per-workspace worktree gate before it
/// reports TIMEOUT instead of blocking indefinitely.
const LOCAL_SPAWN_GATE_BUDGET: Duration = Duration::from_secs(10);

pub use ferryx_remote_gateway::machine_backend::{
    acquire_machine_controller_with, is_terminal_report, machine_controller_holder,
    validate_layout_tabs, validate_layout_workspace_id, AgentPaneRequest, AgentSpawnRecord,
    MachineClose, MachineController, MachineSocketLease, SpawnPaneFailure,
    LAYOUT_LONG_POLL_TIMEOUT, MAX_LAYOUT_BUCKETS, MAX_SHARED_LAYOUT_TABS, MAX_SHARED_PANE_DEPTH,
    MAX_SHARED_PANE_LEAVES,
};

/// One document's identity: the workspace, scoped to a worktree when the publisher named one.
/// `None` is the workspace-level document legacy `layoutSyncV1` clients publish and read.
pub(super) type LayoutKey = (String, Option<String>);

// The counter lives outside the map so forgetting/evicting buckets cannot rewind recency.
static LAYOUT_ACCESS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn layout_key(workspace_id: &str, worktree_key: Option<&str>) -> LayoutKey {
    (workspace_id.to_owned(), worktree_key.map(str::to_owned))
}

pub(super) struct LayoutBucket {
    layout: SharedLayout,
    last_access: u64,
}

impl LayoutBucket {
    fn touch(&mut self) {
        self.last_access = LAYOUT_ACCESS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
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

#[cfg(test)]
#[path = "layout_store_tests.rs"]
mod layout_store_tests;
#[cfg(test)]
#[path = "session_service_machine_tests.rs"]
mod machine_tests;

/// The managed account home a manual agent launch names (`AgentLaunch.account_id`). The
/// account must exist and belong to the provider the launch command starts; a launch without
/// an account keeps the default home. A refusal keeps the account's typed code. Account homes
/// live on this machine, so an SSH project's launch cannot name one.
async fn launch_account_pane(
    workspace_id: &str,
    startup: Option<&TerminalStartup>,
) -> Result<PaneSpawnOptions, SpawnError> {
    let Some(TerminalStartup::AgentLaunch {
        command,
        account_id: Some(account_id),
        ..
    }) = startup
    else {
        return Ok(PaneSpawnOptions::default());
    };
    if crate::ssh::projects::is_remote(workspace_id) {
        return Err(SpawnError::Structured(ferryx_foundation::ipc_error::IpcError::new(
            ferryx_foundation::ipc_error::IpcErrorCode::Unsupported,
            "ACCOUNT_REMOTE_UNSUPPORTED: an account can be picked only for agents on this computer",
        )));
    }
    let account_id = account_id.clone();
    let program = vec![command.trim().to_string()];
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
pub(crate) fn pane_custody_callbacks(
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

#[cfg(test)]
mod pane_custody_tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn the_daemon_custody_hooks_hold_a_managed_checkout_from_spawn_to_exit_and_restart_clears_a_crash(
    ) {
        let (temp, manager) = crate::worktree::test_support::setup_test_repo();
        let path = manager.worktree_path_for("ws", "hooked").unwrap();
        manager
            .create_worktree(crate::worktree::CreateWorktreeOptions::new(
                "ws", "hooked", &path,
            ))
            .unwrap();
        let ledger = temp
            .path()
            .join("state")
            .join(crate::worktree::custody::PANE_LEDGER_FILE);
        let (on_spawn, on_exit) = pane_custody_callbacks(ledger.clone(), "runtime-a".into());
        let canonical = fs::canonicalize(&path).unwrap();
        let lock = || {
            crate::worktree::git_worktree_list(manager.repo_root())
                .unwrap()
                .into_iter()
                .find(|row| row.path == canonical)
                .unwrap()
                .locked
        };

        on_spawn("pane-1", &path);
        assert_eq!(lock().as_deref(), Some("ferryx:pane-1"));
        on_exit("pane-1", &path);
        assert_eq!(lock(), None);

        // The daemon dies with a pane open: its exit hook never runs, and the next start
        // releases the holder because no live session answers for it.
        on_spawn("pane-crashed", &path);
        assert_eq!(lock().as_deref(), Some("ferryx:pane-crashed"));
        let candidates = crate::worktree::custody::pane_holders(&ledger, "runtime-a").unwrap();
        assert_eq!(candidates, BTreeSet::from(["pane-crashed".to_string()]));
        crate::worktree::custody::reconcile_pane_holders(
            &ledger,
            &candidates,
            &BTreeSet::new(),
            10,
        )
        .unwrap();
        assert_eq!(lock(), None);

        // A pane outside every managed checkout takes no custody and records nothing.
        on_spawn("pane-primary", manager.repo_root());
        on_exit("pane-primary", manager.repo_root());
        assert!(crate::worktree::custody::pane_holders(&ledger, "runtime-a")
            .unwrap()
            .is_empty());
    }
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
tokio::task_local! { static REQUESTED_SESSION_ID: Option<String>; }

#[cfg(test)]
pub(super) struct SettlementTestBarrier {
    pub(super) reached: tokio::sync::mpsc::UnboundedSender<&'static str>,
    pub(super) proceed: tokio::sync::Semaphore,
}

#[cfg(test)]
tokio::task_local! { pub(super) static SETTLEMENT_TEST_BARRIER: Arc<SettlementTestBarrier>; }

#[cfg(test)]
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
pub(super) struct StoredSessionMeta {
    #[serde(default)]
    pub(super) machine_session: Option<crate::remote::machine_protocol::Session>,
    pub(super) client_request_id: String,
    pub(super) workspace_id: String,
    pub(super) worktree: Option<WorktreeIdentity>,
    pub(super) cwd: PathBuf,
    pub(super) provider_claim: Option<ProviderSessionClaimKey>,
    pub(super) spawn_fingerprint: SpawnRequestFingerprint,
    /// Set when agent control spawned this pane as another pane's child. Older records have none.
    #[serde(default)]
    pub(super) lineage: Option<ferryx_agent_control_proto::Lineage>,
    /// The registry agent agent control spawned in this pane, so a retried request id can be
    /// checked against what it first asked for. Older records and other panes have none.
    #[serde(default)]
    pub(super) spawned_agent: Option<String>,
}

/// Session ownership records keyed by session id, with an index by `client_request_id` for the
/// spawn idempotency replay. Reads go through `Deref`; every mutation goes through the methods
/// below so the index never drifts from the records.
#[derive(Default)]
pub(super) struct SessionMetaTable {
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
    pub(super) fn insert(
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

    pub(super) fn remove(&mut self, session_id: &str) -> Option<StoredSessionMeta> {
        let removed = self.records.remove(session_id)?;
        self.unindex(&removed.client_request_id, session_id);
        Some(removed)
    }

    /// `client_request_id` is the index key and must not be changed through this reference.
    pub(super) fn get_mut(&mut self, session_id: &str) -> Option<&mut StoredSessionMeta> {
        self.records.get_mut(session_id)
    }

    pub(super) fn sessions_for_request(&self, client_request_id: &str) -> &[String] {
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
struct SpawnClaimKeys {
    request: String,
    requested_session: Option<String>,
    /// `(agent type, provider session id)` of a resume or continue.
    conversation: Option<(String, String)>,
}

impl SpawnClaimKeys {
    fn new(
        client_request_id: &str,
        requested_session: Option<String>,
        startup: Option<&TerminalStartup>,
    ) -> Self {
        let conversation = match startup {
            Some(
                TerminalStartup::AgentResume {
                    agent_type,
                    provider_session,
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
            _ => None,
        };
        Self {
            request: client_request_id.to_string(),
            requested_session,
            conversation,
        }
    }

    fn collides(&self, other: &Self) -> bool {
        self.request == other.request
            || (self.requested_session.is_some()
                && self.requested_session == other.requested_session)
            || (self.conversation.is_some() && self.conversation == other.conversation)
    }
}

/// Spawns in flight. A claim is taken together with the idempotency replay and released when its
/// spawn has published its session or failed; `released` ticks on every release.
pub(super) struct SpawnClaims {
    inflight: Mutex<Vec<(u64, SpawnClaimKeys)>>,
    next_id: std::sync::atomic::AtomicU64,
    released: tokio::sync::watch::Sender<u64>,
}

impl SpawnClaims {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            inflight: Mutex::new(Vec::new()),
            next_id: std::sync::atomic::AtomicU64::new(0),
            released: tokio::sync::watch::channel(0).0,
        })
    }

    #[cfg(all(test, unix))]
    pub(super) fn in_flight(&self) -> usize {
        self.inflight.lock().len()
    }
}

struct SpawnClaim {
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

#[cfg(any(test, feature = "test-support"))]
pub(super) type LocalSpawnHook = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Serves a stored session cwd only when it can be a real local absolute path. A probe that captured
/// command output planted values like `cwd|rtd info error: No such file or directory` on sessions,
/// and serving such a value back made panes inherit a cwd they cannot spawn a shell from, so it is
/// replaced by the worktree path.
fn serveable_local_cwd(stored: &std::path::Path, worktree_cwd: Option<String>) -> Option<String> {
    if crate::terminal::paired_startup::is_plausible_absolute_cwd(stored) {
        Some(stored.to_string_lossy().to_string())
    } else {
        worktree_cwd
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct SpawnRequestFingerprint {
    pub(super) workspace_id: String,
    pub(super) worktree: Option<WorktreeIdentity>,
    pub(super) cwd: Option<String>,
    pub(super) cols: u16,
    pub(super) rows: u16,
    pub(super) shell: Option<String>,
    pub(super) provider_claim: Option<ProviderSessionClaimKey>,
    pub(super) startup: Option<TerminalStartup>,
    /// The session id the client asked for, when the spawn carried one. It belongs in the
    /// fingerprint because two spawns differing only here are DIFFERENT requests: the id is what
    /// makes a replayed spawn idempotent instead of a second session.
    pub(super) requested_session_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct ProviderSessionClaimKey {
    agent_type: String,
    provider_key: AgentProviderSessionKey,
    provider_id: String,
    transcript_path: Option<String>,
}

impl ProviderSessionClaimKey {
    pub(super) fn from_startup(startup: Option<&TerminalStartup>) -> Option<Self> {
        let (agent_type, provider_session) = match startup? {
            TerminalStartup::AgentResume {
                agent_type,
                provider_session,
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
pub(super) fn published_create_provider_session_for_startup(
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
const SPAWN_REFUSED_DRAINING: &str = "Daemon is in draining mode and does not accept new sessions";
/// A spawn refused because a handover is prepared or committing.
const SPAWN_REFUSED_HANDOVER: &str =
    "Daemon handover is in progress and does not accept new sessions";
/// The tail of a spawn refused because its client request id already names a different spawn.
const SPAWN_REQUEST_REUSED: &str = "was reused with a different spawn request";

/// Why agent control could not open a pane: the scope code, the wire code the caller sees
/// The typed refusal for one spawn failure, classified like `spawn_machine` classifies them,
/// so a draining daemon, a handover or a reused request id is never an invalid request.
fn classify_spawn_failure(error: SpawnError) -> SpawnPaneFailure {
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
            _ => failure(
                ScopeErrorCode::InvalidRequest,
                "INVALID_REQUEST",
                error.message,
            ),
        },
        SpawnError::AgentSessionConflict { .. } | SpawnError::ContinueConflict { .. } => failure(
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
fn resolve_spawn_cwd(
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
pub(crate) enum SpawnError {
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
    #[error("{0}")]
    Structured(ferryx_foundation::ipc_error::IpcError),
    #[error("{0}")]
    Other(String),
}

impl SpawnError {
    #[cfg(all(test, unix))]
    pub(super) fn contains(&self, needle: &str) -> bool {
        self.to_string().contains(needle)
    }
}

impl From<String> for SpawnError {
    fn from(value: String) -> Self {
        Self::Other(value)
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct DurableRemoteSession {
    descriptor: crate::terminal::remote::RemoteSessionDescriptor,
    metadata: Option<StoredSessionMeta>,
    #[serde(default)]
    terminal: bool,
}

impl DurableRemoteSession {
    fn checkpoint_key(&self) -> Self {
        let mut key = self.clone();
        key.descriptor.remote_cursor = crate::ssh::bridge::RemoteCursor(0);
        key
    }
}

/// Blocking cross-process guard for durable remote snapshot read-modify-write
/// cycles. During a drain chain two live daemons share one durable file; the
/// in-process tokio mutex cannot serialize across processes.
pub(super) struct RemoteSnapshotFileLock(std::fs::File);

impl RemoteSnapshotFileLock {
    pub(super) fn acquire(path: &std::path::Path) -> std::io::Result<Self> {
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
pub(super) struct DesktopGeometry {
    cols: u16,
    rows: u16,
    /// The size a remote device spawned the session at; no desktop has sized it.
    remote_spawn: bool,
}

/// Who sets a session's PTY size when the desktop and a paired remote view it at different sizes.
/// The side that last typed drives; the other renders at the driver's size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SizeDriver {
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
pub(crate) struct SplitAdmission {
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
    pub(crate) fn gate(&self, workspace: &str) -> SplitGate {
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

    #[cfg(test)]
    fn len(&self) -> usize {
        self.gates.lock().len()
    }
}

/// One create's or spawn's handle on its workspace gate, whether it holds the lock, waits for it
/// or gave up.
pub(crate) struct SplitGate {
    gates: Arc<Mutex<HashMap<String, SplitGateEntry>>>,
    workspace: String,
    gate: Arc<tokio::sync::Mutex<()>>,
}

/// A held workspace gate that can move into a blocking spawn worker. The lock guard is declared
/// first so the gate is unlocked before its handle can evict it from the map.
pub(crate) struct OwnedSplitGuard {
    _guard: tokio::sync::OwnedMutexGuard<()>,
    _gate: SplitGate,
}

impl SplitGate {
    pub(crate) async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.gate.lock().await
    }

    /// Waits for the gate untimed, like the global spawn lock it replaces.
    pub(crate) async fn lock_owned(self) -> OwnedSplitGuard {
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
    pub(super) epoch: u64,
    pub(super) machine_identity_dir: Option<PathBuf>,
    pub(crate) workspace_service: Arc<DaemonWorkspaceService>,
    pub(super) terminal_service: Arc<TerminalService>,
    pub(super) vault: Arc<crate::vault::VaultBrokerSlot>,
    pub(super) session_router: Arc<super::proxy::SessionRouter>,
    pub(super) handover_manager: Weak<super::handover::HandoverManager>,
    pub(super) remote_event_tx: broadcast::Sender<DaemonRemoteEvent>,
    pub(super) spawn_idempotency_cache: Arc<Mutex<HashMap<String, SpawnCacheEntry>>>,
    pub(super) split_admission: SplitAdmission,
    /// Held by machine and SSH spawns for their whole life and by every other spawn only for
    /// its idempotency replay and claim (`docs/perf/spawn-lock.md`).
    pub(super) spawn_lock: Arc<tokio::sync::Mutex<()>>,
    pub(super) spawn_claims: Arc<SpawnClaims>,
    /// Set when a session exits; the next spawn then sweeps dead spawn ownership once.
    pub(super) spawn_prune_pending: Arc<std::sync::atomic::AtomicBool>,
    /// Sole authority shared by socket replacement, input, resize and HTTP close.
    pub machine_controllers: tokio::sync::Mutex<HashMap<String, MachineController>>,
    pub(super) machine_lifecycles: Arc<Mutex<HashMap<String, tokio::sync::watch::Receiver<bool>>>>,
    pub(super) remote_persistence_lock: Arc<tokio::sync::Mutex<()>>,
    pub(super) remote_sessions_path: PathBuf,
    pub(super) ssh_store_path: PathBuf,
    /// The paired-host inventory new SSH panes open their target daemon session through. Set once
    /// the daemon has installed the inventory's event sinks.
    pub(super) paired_hosts: Mutex<Option<crate::paired_host::service::PairedHostService>>,
    pub(super) session_metadata: Arc<RwLock<SessionMetaTable>>,
    pub(super) provider_session_claims: Arc<Mutex<HashMap<ProviderSessionClaimKey, String>>>,
    pub(super) desktop_geometries: Arc<Mutex<HashMap<String, DesktopGeometry>>>,
    pub(super) size_drivers: Arc<Mutex<HashMap<String, SizeDriver>>>,
    /// Layout documents per workspace and worktree. Nothing is written to disk: the desktop
    /// republishes on start, so a fresh daemon serves every bucket at revision 0 again. LRU
    /// eviction keeps at most MAX_LAYOUT_BUCKETS documents; an evicted bucket also restarts at
    /// revision 0.
    pub(super) layouts: Arc<Mutex<HashMap<LayoutKey, LayoutBucket>>>,
    /// Ticked by every accepted layout write (including eviction); layout long-polls park on this
    /// shared channel, so no per-bucket notifier survives an evicted/forgotten document.
    pub(super) layout_generation: tokio::sync::watch::Sender<u64>,
    /// Ticked whenever a child session with spawn lineage is recorded; `parent_notice` parks on
    /// it while no watched children exist instead of waking every 2s.
    pub(super) lineage_generation: tokio::sync::watch::Sender<u64>,
    pub(super) agent_states: Arc<AgentStateHub>,
    /// Installed once the gateway's observer exists. Sessions spawned before that are caught by
    /// `watch_live` at install time.
    pub(super) agent_watch: Mutex<Option<Arc<crate::daemon::agent_observer::AgentObserverHub>>>,
    /// Explicit pane removal, never an agent exit inside a still-open shell.
    pub(super) session_removed_sink: Mutex<Option<crate::agent_control::events::RemovalSink>>,
    /// Authoritative per-window desktop presence synced via `UpdateDesktopPresence`.
    pub(crate) desktop_presence: DesktopPresenceState,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) test_shell_command: parking_lot::Mutex<Option<portable_pty::CommandBuilder>>,
    /// Runs in the spawn worker of a local spawn right before the PTY fork.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) local_spawn_hook: parking_lot::Mutex<Option<LocalSpawnHook>>,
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
    ) -> futures_util::future::BoxFuture<'a, Result<String, String>> {
        Box::pin(
            self.0
                .spawn_machine(request, device, digest, target, deadline, check),
        )
    }

    fn close_machine<'a>(
        &'a self,
        close: MachineClose<'a>,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(self.0.close_machine(close))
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

    fn layout_for(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
    ) -> crate::remote::machine_protocol::SharedLayout {
        self.0.layout_for(workspace_id, worktree_key)
    }

    fn put_layout_for(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        base_revision: u64,
        tabs: Vec<crate::remote::machine_protocol::SharedTab>,
    ) -> Result<
        crate::remote::machine_protocol::SharedLayout,
        crate::remote::machine_protocol::SharedLayout,
    > {
        self.0
            .put_layout_for(workspace_id, worktree_key, base_revision, tabs)
    }

    fn wait_layout_for<'a>(
        &'a self,
        workspace_id: &'a str,
        worktree_key: Option<&'a str>,
        after_revision: u64,
        timeout: Duration,
    ) -> futures_util::future::BoxFuture<'a, crate::remote::machine_protocol::SharedLayout> {
        Box::pin(
            self.0
                .wait_layout_for(workspace_id, worktree_key, after_revision, timeout),
        )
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
            Some(peer.close_machine_http(session_id, token, body).await)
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

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_shell_command(&self, cmd: portable_pty::CommandBuilder) {
        *self.test_shell_command.lock() = Some(cmd);
    }

    /// The workspace's layout document; revision 0 with no tabs before the first publish.
    #[cfg(any(test, feature = "test-support"))]
    pub fn layout(&self, workspace_id: &str) -> SharedLayout {
        self.layout_for(workspace_id, None)
    }

    /// The document of one worktree bucket; `None` is the workspace-level document.
    pub fn layout_for(&self, workspace_id: &str, worktree_key: Option<&str>) -> SharedLayout {
        let key = layout_key(workspace_id, worktree_key);
        let mut layouts = self.layouts.lock();
        match layouts.get_mut(&key) {
            Some(bucket) => {
                bucket.touch();
                bucket.layout.clone()
            }
            None => SharedLayout::empty_for(workspace_id, worktree_key),
        }
    }

    /// Stores `tabs` as revision `base_revision + 1` of the workspace-level document. A caller
    /// whose base is stale receives the stored document instead, so it can rebase without a
    /// second read.
    #[cfg(any(test, feature = "test-support"))]
    pub fn put_layout(
        &self,
        workspace_id: &str,
        base_revision: u64,
        tabs: Vec<SharedTab>,
    ) -> Result<SharedLayout, SharedLayout> {
        self.put_layout_for(workspace_id, None, base_revision, tabs)
    }

    /// The same compare-and-set on one worktree bucket. Buckets are independent: a write to
    /// `wt:feature-a` never advances the revision `main` reads.
    pub(crate) fn put_layout_for(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        base_revision: u64,
        tabs: Vec<SharedTab>,
    ) -> Result<SharedLayout, SharedLayout> {
        let key = layout_key(workspace_id, worktree_key);
        let next = {
            let mut layouts = self.layouts.lock();
            let current = match layouts.get_mut(&key) {
                Some(bucket) => {
                    bucket.touch();
                    bucket.layout.clone()
                }
                None => SharedLayout::empty_for(workspace_id, worktree_key),
            };
            if current.revision != base_revision {
                return Err(current);
            }
            let next = SharedLayout {
                workspace_id: workspace_id.to_owned(),
                worktree_key: worktree_key.map(str::to_owned),
                revision: current.revision.saturating_add(1),
                tabs: drop_retired_shared_panes(tabs),
            };
            if !layouts.contains_key(&key) && layouts.len() >= MAX_LAYOUT_BUCKETS {
                let oldest = layouts
                    .iter()
                    .min_by_key(|(_, bucket)| bucket.last_access)
                    .map(|(key, _)| key.clone())
                    .expect("a full layout store has an eviction candidate");
                layouts.remove(&oldest);
            }
            let mut bucket = LayoutBucket {
                layout: next.clone(),
                last_access: 0,
            };
            bucket.touch();
            layouts.insert(key, bucket);
            next
        };
        self.bump_layout_generation();
        Ok(next)
    }

    /// Answers at once when the stored revision is already past `after_revision`, else parks
    /// until a write lands or `timeout` elapses and answers with whatever is stored.
    #[cfg(any(test, feature = "test-support"))]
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
    pub(crate) async fn wait_layout_for(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        after_revision: u64,
        timeout: Duration,
    ) -> SharedLayout {
        // Subscribing before the first read is what keeps a write that lands between the read
        // and the park from being missed.
        let mut generation = self.layout_generation.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let current = self.layout_for(workspace_id, worktree_key);
            // Any other revision answers at once, a lower one included: layouts live in daemon
            // memory only, so a restart or handover starts again at 0 and a poll waiting for
            // "newer than N" would otherwise park forever.
            if current.revision != after_revision {
                return current;
            }
            match tokio::time::timeout_at(deadline, generation.changed()).await {
                Ok(Ok(())) => continue,
                // The sender lives as long as the service, so a closed channel reads as a timeout.
                Ok(Err(_)) | Err(_) => return current,
            }
        }
    }

    /// Forgets every document of a workspace, all worktree buckets included, when that workspace
    /// is unregistered. Waiters parked on any of them wake and read revision 0 again.
    pub(super) fn forget_layout(&self, workspace_id: &str) {
        let mut layouts = self.layouts.lock();
        let before = layouts.len();
        layouts.retain(|key, _| key.0 != workspace_id);
        let removed = before != layouts.len();
        drop(layouts);
        if removed {
            self.bump_layout_generation();
        }
    }

    fn bump_layout_generation(&self) {
        self.layout_generation.send_modify(|generation| {
            *generation = generation.wrapping_add(1);
        });
    }

    pub fn agent_state_hub(&self) -> Arc<AgentStateHub> {
        Arc::clone(&self.agent_states)
    }

    pub(crate) fn install_agent_watch(
        &self,
        hub: Arc<crate::daemon::agent_observer::AgentObserverHub>,
    ) {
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

    fn session_removed(&self, session_id: &str) {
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

    fn split_root(&self) -> PathBuf {
        self.remote_sessions_path
            .with_file_name("local-split-operations")
    }

    fn split_key(request: &str, epoch: u64) -> String {
        use sha2::{Digest, Sha256};
        format!("{epoch}-{:x}", Sha256::digest(request.as_bytes()))
    }

    fn split_workspace_dir(&self, workspace: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        self.split_root()
            .join(format!("{:x}", Sha256::digest(workspace.as_bytes())))
    }

    pub(crate) async fn create_split(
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

    #[cfg(any(test, feature = "test-support"))]
    pub fn publish_agent_state_for_test(&self, state: crate::daemon::agent_state::AgentState) {
        self.agent_states.publish_canonical(state);
    }

    pub fn ensure_agent_sink(&self) {
        // Bind, then unsize: `Arc::clone` cannot coerce through `&Arc<_>` at the call site.
        let sink: Arc<dyn crate::terminal::remote::AgentStateSink> = self.agent_states.clone();
        self.terminal_service.remote().set_agent_sink(sink.clone());
        self.terminal_service.set_paired_agent_sink(sink);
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
    pub(crate) fn projection_geometry(
        &self,
        session_id: &str,
        fingerprint: (u16, u16),
    ) -> (u16, u16) {
        self.desktop_geometry(session_id)
            .or_else(|| self.terminal_service.output_hub().initial_size(session_id))
            .unwrap_or(fingerprint)
    }

    fn refuse_unsafe_continue(&self, startup: Option<&TerminalStartup>) -> Result<(), SpawnError> {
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
            lineage,
        } = request;
        let session_id = self
            .handle_spawn_requested(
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
                }),
                None,
            )
            .await
            .map_err(classify_spawn_failure)?;
        if let Some(meta) = self.session_metadata.write().get_mut(&session_id) {
            meta.spawned_agent.get_or_insert_with(|| agent.to_string());
            if let Some(lineage) = lineage {
                meta.lineage.get_or_insert(lineage);
                self.lineage_generation
                    .send_modify(|generation| *generation = generation.wrapping_add(1));
            }
        }
        Ok(session_id)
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

    /// Fill the labels an inventory listing reads live and never journals: the screen's OSC
    /// title where the record has none, the agent or program in the pane's foreground, and an
    /// agent conversation's first prompt, plus the conversation it was started with where the
    /// record names none. Every source that cannot answer leaves its field empty,
    /// so a client falls back exactly as it does for an older host. One process listing serves the
    /// pass.
    pub(crate) fn label_inventory_sessions(
        &self,
        sessions: &mut [crate::remote::machine_protocol::Session],
    ) {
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
    fn thread_title_provider(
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
    /// a found title is kept per provider session and the store is read once.
    fn agent_thread_title(
        &self,
        session: &crate::remote::machine_protocol::Session,
        agent: &str,
    ) -> Option<String> {
        static TITLES: std::sync::OnceLock<Mutex<HashMap<(String, String), String>>> =
            std::sync::OnceLock::new();
        let provider = self.thread_title_provider(session)?;
        let key = (agent.to_owned(), provider.id.clone());
        let titles = TITLES.get_or_init(Default::default);
        if let Some(title) = titles.lock().get(&key) {
            return Some(title.clone());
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
        let title = history::reference_history_first_prompt(&home, &identity)?;
        titles.lock().insert(key, title.clone());
        Some(title)
    }

    /// Durable store of paired-host sessions, keyed by `descriptor.backendSessionId`.
    ///
    /// That key is the same id this service and the gateway route by, because a remote session is
    /// registered in the terminal hub under it. Callers that need a session's host read the store
    /// rather than holding the live runtime, which is owned by the daemon.
    pub fn remote_sessions_store_path(&self) -> &std::path::Path {
        &self.remote_sessions_path
    }

    pub(crate) fn max_machine_sessions(&self) -> usize {
        if let Ok(val) = std::env::var("FERRYX_MAX_MACHINE_SESSIONS") {
            if let Ok(parsed) = val.parse::<usize>() {
                return parsed;
            }
        }
        if cfg!(any(test, feature = "test-support")) {
            64
        } else {
            256
        }
    }

    #[cfg(any(test, feature = "test-support"))]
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
            service.validate_machine_target_blocking(&target)
        })
        .await
        .map_err(|error| format!("Machine target validation task failed: {error}"))?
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
    #[cfg(any(test, feature = "test-support"))]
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

    pub(crate) fn project_desktop_gui_session(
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
        let worktree = meta.worktree.as_ref().map(|identity| {
            crate::remote::machine_protocol::WorktreeIdentity {
                ws_id: identity.ws_id.clone(),
                slug: identity.slug.clone(),
            }
        });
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
                foreground: None,
                launch_provider_session: None,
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
                foreground: None,
                launch_provider_session: None,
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
                    foreground: None,
                    launch_provider_session: None,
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
            foreground: None,
            launch_provider_session: None,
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

    pub(crate) fn machine_only(&self, id: &str) -> bool {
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
            return Some(pty.state());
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

    pub(crate) async fn spawn_machine(
        &self,
        request: crate::remote::machine_protocol::CreateSessionRequest,
        device: String,
        digest: String,
        target: crate::remote::machine_protocol::RemoteTerminalTarget,
        deadline: Instant,
        check: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> Result<String, String> {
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
        result.map_err(|e| match e {
            SpawnError::AgentSessionConflict { .. } => "AGENT_SESSION_CONFLICT".into(),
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
        })
    }

    /// Detail for a session owned by the machine journal only (never falls back to
    /// `desktop_gui_detail`). Agent-state ingress uses this to tell machine-owned panes from local
    /// desktop GUI panes so local panes still walk their own PTY to prove `mhc` ownership.
    pub(crate) fn machine_journal_detail(
        &self,
        id: &str,
    ) -> Result<crate::remote::machine_protocol::SessionDetail, String> {
        let Some(record) = self.workspace_service.journal.session(id)? else {
            return Err("SESSION_NOT_FOUND".into());
        };
        self.resolve_machine_journal_detail(id, record)
    }

    pub(crate) fn machine_detail(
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
        Ok(SessionDetail::Running {
            session: record.session,
        })
    }

    pub(crate) async fn close_machine(&self, close: MachineClose<'_>) -> Result<(), String> {
        use crate::remote::{machine_operation_journal::Begin, machine_protocol::*};
        let MachineClose {
            device,
            request,
            digest,
            id,
            expected_epoch,
            check,
        } = close;
        let _retirement = self.retain_machine_request()?;
        let _spawn = self.spawn_lock.lock().await;
        let controllers = self.machine_controllers.lock().await;
        check()?;
        let mut record = self
            .workspace_service
            .journal
            .session(id)?
            .ok_or("SESSION_NOT_FOUND")?;
        // The target keeps the epoch it was issued under across rolling handovers; that is the only
        // epoch that names it.
        if record.session.target.daemon_epoch != expected_epoch {
            return Err("STALE_EPOCH".into());
        }
        let controller = controllers
            .get(id)
            .filter(|c| c.reserved())
            .map(|c| &c.device)
            .unwrap_or(&record.creator_device);
        if controller != device {
            return Err("CONTROL_CONFLICT".into());
        }
        // Expiry is the same process fact detail and attach admission read, so a session adopted
        // across a handover or held by the keeper is still this daemon's to end.
        let process = self.machine_process(id);
        if record.exit.is_none() && process.is_none() {
            return Err("SESSION_EXPIRED".into());
        }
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
                return Err("OPERATION_OUTCOME_UNKNOWN".into());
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
        .map_err(|_| "OPERATION_OUTCOME_UNKNOWN".into())
    }

    pub(crate) fn retain_machine_request(
        &self,
    ) -> Result<Option<super::handover::RetirementGuard>, String> {
        self.handover_manager
            .upgrade()
            .map(|manager| manager.retain_request(self.terminal_service.clone()))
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

    pub(crate) async fn resize_session(
        &self,
        id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), String> {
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

    pub(super) async fn persist_remote_sessions_at(&self, path: PathBuf) -> Result<(), String> {
        Self::checkpoint_remote_sessions(
            path,
            Arc::clone(&self.remote_persistence_lock),
            Arc::clone(self.terminal_service.remote()),
            Arc::clone(&self.session_metadata),
        )
        .await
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
    pub(super) async fn remove_persisted_remote_record(
        path: PathBuf,
        lock: Arc<tokio::sync::Mutex<()>>,
        session_id: String,
    ) -> Result<(), String> {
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
            let before = records.len();
            records.retain(|record| record.descriptor.backend_session_id != session_id);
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

    pub(super) async fn restore_remote_sessions_at(&self, path: PathBuf) -> Result<(), String> {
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
                        failure: Some(crate::terminal::remote::RemoteFailure {
                            kind: crate::terminal::remote::RemoteFailureKind::Expired,
                            message: "Remote target exited before this daemon started".into(),
                        }),
                        replay_gap: None,
                        pid: None,
                    },
                );
                // Cleanup may fail again; retained terminal evidence must never restore.
                if let Err(error) = Self::remove_persisted_remote_record(
                    path.clone(),
                    Arc::clone(&self.remote_persistence_lock),
                    record.descriptor.backend_session_id,
                )
                .await
                {
                    tracing::warn!(%error, "Retaining terminal remote cleanup obligation");
                }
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
        #[cfg(any(test, feature = "test-support"))]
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

    pub(super) fn watch_remote_session_with_baseline(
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
        let claims = self.provider_session_claims.clone();
        let spawn_cache = self.spawn_idempotency_cache.clone();
        let epoch = self.epoch.to_string();
        #[cfg(test)]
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
                        #[cfg(test)]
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
                                    #[cfg(test)]
                                    if let Some(barrier) = &barrier {
                                        barrier.checkpoint("terminal_failed").await;
                                        continue;
                                    }
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                }
                            }
                        }
                        #[cfg(test)]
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
                        #[cfg(test)]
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
                                    #[cfg(test)]
                                    if let Some(barrier) = &barrier {
                                        barrier.checkpoint("cleanup_failed").await;
                                        continue;
                                    }
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                }
                            }
                        }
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
                        Ok(()) => last_checkpointed = Some(durable_key),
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
                    #[cfg(test)]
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
                lineage: None,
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

    fn paired_ssh_panes_path(&self) -> PathBuf {
        self.remote_sessions_path
            .with_file_name("paired_ssh_panes.json")
    }

    /// Drops the durable project record of a paired pane once nothing runs behind it. Only paired
    /// ids can have one. Best effort: the pane is closed either way, so an unreadable record file
    /// (which refuses every write) must not fail the close of this or any other paired pane.
    async fn forget_paired_ssh_pane(&self, session_id: &str) {
        if !crate::terminal::paired_runtime::Runtime::owns(session_id) {
            return;
        }
        let (panes, pane) = (self.paired_ssh_panes_path(), session_id.to_owned());
        if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
            super::paired_ssh_panes::remove(&panes, &pane)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        {
            tracing::warn!(%session_id, error = %error.message, "Could not drop the SSH pane record of a closed pane");
        }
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
        let _spawn_guard = Arc::clone(&self.spawn_lock).lock_owned().await;
        self.forget_layout(workspace_id);
        // SSH owns a separate inventory, but still needs the session cleanup
        // below. Never send remote identities through the local catalog gate.
        if !crate::ssh::projects::is_remote(workspace_id) {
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
        self.close_workspace_sessions_locked(workspace_id).await
    }

    /// Terminates every live session the daemon owns for a workspace and
    /// forgets its layout, but keeps its catalog row: removing a project from
    /// the account sidebar takes it off every machine's sidebar without
    /// unregistering it from any daemon. Idempotent.
    pub async fn handle_close_workspace_sessions(&self, workspace_id: &str) -> Result<(), String> {
        let _spawn_guard = Arc::clone(&self.spawn_lock).lock_owned().await;
        self.forget_layout(workspace_id);
        self.close_workspace_sessions_locked(workspace_id).await
    }

    /// The session half of a workspace removal; the caller holds `spawn_lock`
    /// so no spawn can add a session of the workspace meanwhile.
    async fn close_workspace_sessions_locked(&self, workspace_id: &str) -> Result<(), String> {
        let mut owned_sessions: Vec<String> = self
            .session_metadata
            .read()
            .iter()
            .filter(|(_, meta)| meta.workspace_id == workspace_id)
            .map(|(session_id, _)| session_id.clone())
            .collect();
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
        for session_id in owned_sessions {
            let closed = if self.session_router.is_local_session(&session_id) {
                self.handle_close(&session_id)
                    .await
                    .map_err(|e| e.to_string())
            } else if let Some(peer) = self
                .session_router
                .find_legacy_peer_for_session(&session_id)
            {
                peer.close(&session_id).await.map_err(|message| {
                    format!("failed to close peer session '{session_id}': {message}")
                })
            } else {
                Ok(())
            };
            if let Err(error) = closed {
                first_error.get_or_insert(error);
            }
            self.release_session_ownership(&session_id);
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(super) async fn handle_spawn_requested(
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

    pub(super) async fn handle_spawn(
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
        #[cfg(any(test, feature = "test-support"))]
        if machine.is_some() {
            let probe = self.workspace_service.transaction_probe.read().clone();
            if let Some(probe) = probe {
                probe("sessionBeforeSpawnGate");
            }
        }
        let local_split = LOCAL_SPLIT_SPAWN.try_with(|_| ()).is_ok();
        // A local spawn is admitted per workspace before it touches the global lock or a claim,
        // in the same order a local split takes (split_admission -> spawn_lock -> claim): a claim
        // holder then never waits for admission, so no claim wait can close a cycle. Untimed, like
        // the global lock it replaces; the spawn's own budgets start once it is admitted. A local
        // split already holds this gate for its whole create.
        let admission = if machine.is_none() && remote.is_none() && !local_split {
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
        let requested_session_id = REQUESTED_SESSION_ID.try_with(Clone::clone).ok().flatten();
        let provider_claim = ProviderSessionClaimKey::from_startup(startup.as_ref());
        let spawn_fingerprint = SpawnRequestFingerprint {
            workspace_id: workspace_id.to_string(),
            worktree: worktree.clone(),
            cwd: cwd.clone(),
            cols,
            rows,
            shell: shell.clone(),
            provider_claim: provider_claim.clone(),
            startup: startup.clone(),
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
            let mut released = {
                let mut inflight = self.spawn_claims.inflight.lock();
                if let Some(session_id) =
                    self.replay_spawn_request(client_request_id, &spawn_fingerprint, now)?
                {
                    return Ok(session_id);
                }
                if inflight.iter().any(|(_, held)| held.collides(&claim_keys)) {
                    self.spawn_claims.released.subscribe()
                } else {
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
            // A local spawn does not keep the global lock while it waits for another spawn.
            let relock = machine.is_none() && remote.is_none() && _spawn_guard.take().is_some();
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
            if relock {
                _spawn_guard = Some(Arc::clone(&self.spawn_lock).lock_owned().await);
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
        let machine_resume = machine.is_some();
        let resume_cwd = ferryx_foundation::blocking::run_blocking(move || {
            if machine_resume {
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
        #[cfg(any(test, feature = "test-support"))]
        let test_shell_command = self.test_shell_command.lock().clone();
        #[cfg(any(test, feature = "test-support"))]
        let local_spawn_hook = self.local_spawn_hook.lock().clone();
        let spawn_prune_pending = Arc::clone(&self.spawn_prune_pending);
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
        let vault_env = if vault.is_ready() {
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
                .try_lock_until(deadline)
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
                // A local spawn needs the catalog stable only while it resolves its target; the
                // worktree gate still excludes this workspace's own mutations until the PTY is
                // published. Machine spawns keep it for their journal order.
                if machine.is_none() {
                    drop(catalog_gate.take());
                }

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
                let resume_cwd = if machine.is_some() {
                    if let Some((agent_type, provider_session, continue_mode)) = match &spawn_startup {
                        Some(TerminalStartup::AgentResume {
                            agent_type,
                            provider_session,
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
                    resolve_spawn_cwd(
                        custom_cwd_str,
                        &canonical,
                        &default_cwd,
                        &mgr,
                        from_session_store,
                        external_worktree_verified,
                    )
                    .map_err(SpawnError::Other)?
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
                let mut cmd = match crate::terminal::shell::resolve_startup_command(
                    shell.as_deref(),
                    spawn_startup.as_ref(),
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
                #[cfg(any(test, feature = "test-support"))]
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
                    if terminal_service
                        .list_sessions()
                        .iter()
                        .filter(|id| workspace_service.journal.owns_session(id))
                        .count()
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
                #[cfg(any(test, feature = "test-support"))]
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
                #[cfg(any(test, feature = "test-support"))]
                if machine.is_none() {
                    if let Some(hook) = &local_spawn_hook {
                        hook(&client_request_id).map_err(SpawnError::Other)?;
                    }
                }
                let (session_id, mut lifecycle_rx) = terminal_service
                    .spawn_in_worktree_resolved_with_pane_env(
                        raw_id,
                        cmd,
                        cols,
                        rows,
                        default_cwd.clone(),
                        workspace_id_for_capability,
                        vault_env,
                        crate::terminal::spawn_env::PaneEnvInputs {
                            resolved_account_home: pane_options.resolved_account_home,
                            guard_snapshot_path: pane_options.guard_snapshot_path,
                            git_shim_dir: pane_options.git_shim_dir,
                            real_git_path: pane_options.real_git_path,
                            git_hooks_dir: pane_options.git_hooks_dir,
                            attribution_bin: pane_options.attribution_bin,
                            ..Default::default()
                        },
                    )
                    .map_err(|e| SpawnError::Other(e.to_string()))?;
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
                #[cfg(any(test, feature = "test-support"))]
                if machine.is_some() {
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
                            foreground: None,
                            launch_provider_session: None,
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
                session_router.register_workspace(&session_id, &workspace_id_owned, ssh_store);
                spawn_idempotency_cache.lock().insert(
                    client_request_id.to_string(),
                    SpawnCacheEntry {
                        session_id: session_id.clone(),
                        created_at: now,
                        fingerprint: spawn_fingerprint.clone(),
                    },
                );
                session_metadata.write().insert(
                    session_id.clone(),
                    StoredSessionMeta {
                        lineage: None,
                        spawned_agent: launched_agent,
                        client_request_id: client_request_id.to_string(),
                        machine_session: durable.as_ref().map(|r| r.session.clone()),
                        workspace_id: workspace_id_owned.clone(),
                        worktree,
                        cwd: resolved_cwd,
                        provider_claim: provider_claim.clone(),
                        spawn_fingerprint,
                    },
                );
                if let Some(claim) = provider_claim {
                    provider_session_claims
                        .lock()
                        .insert(claim, session_id.clone());
                }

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
                let lifecycle_done = if machine.is_some() {
                    let (done, receiver) = tokio::sync::watch::channel(false);
                    machine_lifecycles
                        .lock()
                        .insert(session_id.clone(), receiver);
                    Some(done)
                } else {
                    None
                };
                // Persist before starting exit publication, so a fast exit cannot be overwritten
                // by the initial running record. Even on failure, install lifecycle cleanup.
                let persisted = match (&machine, durable) {
                    (Some(machine), Some(record)) => {
                        let result = workspace_service.journal.commit_spawn(
                            &machine.device,
                            &machine.request.request_id,
                            record.clone(),
                        );
                        if result.is_ok() {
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
                        // inventory still has to learn it started.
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
                        Ok(())
                    }
                };
                #[cfg(any(test, feature = "test-support"))]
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
                    let had_durable_exit = durable_exit.is_some();
                    let gui_exit_workspaces = Arc::clone(&lifecycle_workspaces);
                    if let Some(mut record) = durable_exit.filter(|_| !handed_over) {
                        record.session.running = false;
                        record.exit = Some(crate::remote::machine_protocol::ExitMetadata {
                            code: exited_pty.as_ref().and_then(|p| match p.state() {
                                PtySessionState::Exited { code } => code,
                                _ => None,
                            }),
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
                    cleanup_prune.store(true, std::sync::atomic::Ordering::Release);
                    if let Some(manager) = handover_manager.upgrade() {
                        manager.check_retirement_if_empty(&terminal_service);
                    }
                    if let Some(done) = lifecycle_done {
                        done.send_replace(true);
                        machine_lifecycles.lock().remove(&cleanup_session_id);
                    }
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
            if let Err(error) = self.handle_close(&session_id).await {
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

    pub(super) async fn handle_close(
        &self,
        session_id: &str,
    ) -> Result<(), crate::terminal::PtyError> {
        let remote = self.terminal_service.remote().contains(session_id);
        // A pane on an SSH target's own daemon is a paired proxy. Closing it must end the PTY
        // on the target too, whatever asked for the close (pane close, Remove Project, split
        // cancel): the proxy detach alone leaves that PTY running with no pane. A pure detach
        // (GUI disconnect, reattach, drag) goes through `PairedTerminalDetach`, never here.
        let descriptor = self.paired_ssh_descriptor(session_id).await;
        let paired_ssh = descriptor.is_some();
        let closed = self.terminal_service.close_session(session_id).await;
        let target_closed = match descriptor {
            Some(descriptor) => self.close_paired_ssh_target(session_id, descriptor).await,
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
            return closed;
        }
        self.release_session_ownership(session_id);
        self.session_removed(session_id);
        self.agent_states.remove(session_id);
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

    /// Ends the target PTY behind a paired SSH pane, then drops the pane's stored descriptor and
    /// its durable project record. Both stay while the target has not confirmed the stop, so a
    /// later Remove Project or pane close (after a restart too) retries it instead of orphaning
    /// a running PTY.
    async fn close_paired_ssh_target(
        &self,
        session_id: &str,
        descriptor: crate::terminal::paired_daemon::Descriptor,
    ) -> Result<(), crate::terminal::PtyError> {
        let service = self.paired_hosts.lock().clone().ok_or_else(|| {
            crate::terminal::PtyError::Other("MACHINE_SERVICE_UNAVAILABLE".into())
        })?;
        crate::ssh::daemon_route::close_session(
            &service,
            &descriptor.host_id,
            descriptor.generation,
            &descriptor.target,
        )
        .await
        .map_err(|error| {
            crate::terminal::PtyError::Other(format!(
                "REMOTE_CLOSE_FAILED: {} (host {}, session {})",
                error.code, descriptor.host_id, descriptor.target.session_id
            ))
        })?;
        self.terminal_service.paired().remove_descriptor(session_id);
        self.forget_paired_ssh_pane(session_id).await;
        Ok(())
    }

    pub(super) async fn handle_hibernate(
        &self,
        session_id: &str,
    ) -> Result<(), crate::terminal::PtyError> {
        self.terminal_service.hibernate_session(session_id).await?;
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

    pub(super) fn session_is_live(&self, session_id: &str) -> bool {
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

    pub(super) fn release_session_ownership(&self, session_id: &str) {
        self.session_router.remove_workspace(session_id);
        self.desktop_geometries.lock().remove(session_id);
        self.size_drivers.lock().remove(session_id);
        self.spawn_idempotency_cache
            .lock()
            .retain(|_, entry| entry.session_id != session_id);
        if let Some(meta) = self.session_metadata.write().remove(session_id) {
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

    #[cfg(any(test, feature = "test-support"))]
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
    #[cfg(any(test, feature = "test-support"))]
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
                lineage: None,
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
    #[cfg(any(test, feature = "test-support"))]
    pub fn corrupt_ssh_pane_records_for_test(&self) -> PathBuf {
        let path = self.paired_ssh_panes_path();
        std::fs::write(&path, b"{not json").expect("corrupt the SSH pane records");
        path
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn close_for_test(&self, session_id: &str) -> Result<(), crate::terminal::PtyError> {
        self.handle_close(session_id).await
    }

    /// What a daemon restart leaves of a pane: its durable records, but no in-memory one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn forget_in_memory_ownership_for_test(&self, id: &str) {
        self.release_session_ownership(id);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn durable_ssh_panes_for_test(&self) -> std::collections::BTreeMap<String, String> {
        super::paired_ssh_panes::load(&self.paired_ssh_panes_path()).expect("durable SSH panes")
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn prune_paired_metadata_for_test(&self) {
        self.prune_dead_spawn_ownership(Instant::now());
    }

    #[cfg(all(test, unix))]
    pub(super) fn expire_spawn_request_for_test(&self, client_request_id: &str) {
        if let Some(entry) = self
            .spawn_idempotency_cache
            .lock()
            .get_mut(client_request_id)
        {
            entry.created_at = Instant::now() - SPAWN_REQUEST_TTL - Duration::from_secs(1);
        }
    }

    #[cfg(all(test, unix))]
    pub(super) fn spawn_cache_len_for_test(&self) -> usize {
        self.spawn_idempotency_cache.lock().len()
    }

    #[cfg(all(test, unix))]
    pub(super) fn provider_claim_len_for_test(&self) -> usize {
        self.provider_session_claims.lock().len()
    }

    #[cfg(all(test, unix))]
    pub(super) fn reserve_provider_claim_for_test(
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
                lineage: None,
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

    pub(super) fn handle_describe_session(&self, session_id: &str) -> DaemonResponse {
        if let Some(details) = self.terminal_service.remote().details(session_id) {
            let d = details.descriptor;
            let meta = self.session_metadata.read().get(session_id).cloned();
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
                },
            };
        }
        if super::super::terminal::paired_runtime::Runtime::owns(session_id) {
            if let Some(descriptor) = self.terminal_service.paired().descriptor(session_id) {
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
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Held, contended, timed-out and abandoned gates all leave the map empty once their creates
    /// are done; a gate another create still waits on survives the holder's release.
    #[tokio::test]
    async fn split_admission_evicts_each_gate_after_its_last_create() {
        let admission = SplitAdmission::default();
        for cycle in 0..1_000 {
            let workspace = format!("ws-{}", cycle % 3);
            let holder = admission.gate(&workspace);
            let waiter = admission.gate(&workspace);
            let held = holder.lock().await;
            assert!(
                tokio::time::timeout(Duration::ZERO, waiter.lock())
                    .await
                    .is_err(),
                "the gate admits one create at a time"
            );
            if cycle % 2 == 0 {
                drop(waiter);
                drop(held);
                drop(holder);
            } else {
                drop(held);
                drop(holder);
                assert_eq!(admission.len(), 1, "a waiting create keeps its gate");
                drop(waiter.lock().await);
                drop(waiter);
            }
            assert_eq!(admission.len(), 0);
        }
        drop(admission.gate("never-locked"));
        assert_eq!(admission.len(), 0);
    }

    /// The last two handles of a gate dropped on two threads at once, one of them under a held
    /// owned guard, still evict the entry: neither may read the other as alive once both are gone.
    #[tokio::test]
    async fn split_admission_evicts_when_last_handles_drop_concurrently() {
        let admission = SplitAdmission::default();
        for cycle in 0..2_000 {
            let owned = admission.gate("ws");
            let plain = admission.gate("ws");
            let (owned, held) = if cycle % 2 == 0 {
                (None, Some(owned.lock_owned().await))
            } else {
                (Some(owned), None)
            };
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    drop(held);
                    drop(owned);
                });
                scope.spawn(|| {
                    barrier.wait();
                    drop(plain);
                });
            });
            assert_eq!(
                admission.len(),
                0,
                "cycle {cycle} left an empty gate behind"
            );
        }
    }

    #[test]
    fn remote_snapshot_lock_creates_missing_parents_and_names_failed_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing/nested/remote.lock");
        let lock = RemoteSnapshotFileLock::acquire(&path).unwrap();
        assert!(path.is_file());
        drop(lock);
        let blocked = dir.path().join("file");
        std::fs::write(&blocked, b"not a directory").unwrap();
        let path = blocked.join("remote.lock");
        let error = match RemoteSnapshotFileLock::acquire(&path) {
            Ok(_) => panic!("a file cannot be a parent directory"),
            Err(error) => error,
        };
        assert!(error.to_string().contains(&path.display().to_string()));
    }

    #[tokio::test]
    async fn paired_metadata_retention_ends_on_real_close_and_never_retains_an_unbacked_id() {
        use crate::remote::server::machine_input_fixture::Fixture;
        use futures_util::FutureExt;
        let fixture = Fixture::new().await;
        let result = std::panic::AssertUnwindSafe(async {
            let source = fixture.create().await;
            let service = fixture.owner.session_service();
            let terminal = fixture.owner.terminal_service();
            let mut proxy = Proxy::new(
                Descriptor {
                    host_id: "https://metadata.invalid".into(),
                    generation: Epoch(1),
                    target: RemoteTerminalTarget {
                        machine_id: "metadata".into(),
                        daemon_epoch: Epoch(1),
                        session_id: uuid::Uuid::new_v4().to_string(),
                    },
                    after_sequence: None,
                },
                terminal.output_hub().clone(),
            )
            .unwrap();
            proxy.recovery_failed(&crate::paired_host::client::ClientError::local(
                "PERMISSION_DENIED",
            ));
            let id = terminal.paired().install(proxy).unwrap();
            let source_id = source["target"]["sessionId"].as_str().unwrap();
            service.retain_paired_metadata_for_test(source_id, &id);
            service.record_desktop_geometry(&id, 80, 24);
            assert!(service.session_metadata.read().contains_key(&id));
            let unbacked = "daemon-session:unbacked";
            service.retain_paired_metadata_for_test(source_id, unbacked);
            assert!(!service.session_metadata.read().contains_key(unbacked));
            service.handle_close(&id).await.unwrap();
            assert!(terminal.paired().recovery_outcome(&id).is_none());
            assert!(!service.session_metadata.read().contains_key(&id));
            assert!(service.desktop_geometry(&id).is_none());
        })
        .catch_unwind()
        .await;
        fixture.cleanup().await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn spawn_failures_are_classified_not_all_invalid() {
        use crate::scoped_contracts::ScopeErrorCode;
        let wire = |error| classify_spawn_failure(error);
        let draining = wire(SpawnError::Other(SPAWN_REFUSED_DRAINING.into()));
        assert_eq!(
            (draining.code, draining.wire),
            (ScopeErrorCode::InventoryIncomplete, "DAEMON_DRAINING")
        );
        let handover = wire(SpawnError::Other(SPAWN_REFUSED_HANDOVER.into()));
        assert_eq!(handover.wire, "HANDOVER_BUSY");
        let reused = wire(SpawnError::Other(format!(
            "clientRequestId 'r' {SPAWN_REQUEST_REUSED}"
        )));
        assert_eq!(
            (reused.code, reused.wire),
            (ScopeErrorCode::RequestConflict, "REQUEST_CONFLICT")
        );
        assert_eq!(
            wire(SpawnError::Other("REQUEST_CONFLICT".into())).wire,
            "REQUEST_CONFLICT"
        );
        let retiring = wire(SpawnError::Structured(
            ferryx_foundation::ipc_error::IpcError::new(
                ferryx_foundation::ipc_error::IpcErrorCode::DaemonRetiring,
                "retiring",
            ),
        ));
        assert_eq!(retiring.wire, "DAEMON_RETIRING");
        assert_eq!(
            wire(SpawnError::Other("TIMEOUT".into())).code,
            ScopeErrorCode::Timeout
        );
        assert_eq!(
            wire(SpawnError::Other("CWD does not exist: /x".into())).wire,
            "INVALID_REQUEST"
        );
        assert_eq!(
            wire(SpawnError::Other("the pty would not open".into())).wire,
            "SPAWN_FAILED"
        );
    }
    use crate::daemon::server::DaemonServer;
    use crate::remote::machine_protocol::RemoteTerminalTarget;
    use crate::scoped_contracts::Epoch;
    use crate::terminal::output_hub::TerminalOutputHub;
    use crate::terminal::paired_daemon::{Descriptor, Proxy};

    #[tokio::test]
    async fn local_split_reliability_conflicting_fingerprint_reuse_is_rejected_without_creating_a_session(
    ) {
        let server = DaemonServer::new();
        let service = server.session_service();
        let request_id = "conflict-fingerprint-request";
        let epoch = 7u64;

        let requests_dir = service.split_root().join("requests");
        let key = DaemonSessionService::split_key(request_id, epoch);
        let seeded = crate::daemon::split_journal::SplitJournalEntry {
            request_id: key.clone(),
            fingerprint: "fingerprint-from-a-different-parameter-set".to_string(),
            expires_at_unix_ms: 0,
            session_id: None,
            cancel_requested: false,
            tombstone: false,
            outcome: None,
        };
        crate::daemon::split_journal::SplitJournal::open(&requests_dir)
            .expect("open the requests journal")
            .upsert(&seeded)
            .expect("seed the conflicting record");

        let envelope = crate::daemon::protocol::LocalSplitEnvelope {
            origin_epoch: epoch,
            expires_at_unix_ms: 0,
            remaining_ms: 5_000,
        };
        let error = service
            .create_split(
                request_id,
                "ws-conflict-fingerprint",
                SpawnOptions {
                    worktree: None,
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    shell: None,
                },
                envelope,
                epoch,
            )
            .await
            .expect_err("a reused request identity with different parameters must be rejected");

        assert_eq!(
            error.code,
            ferryx_foundation::ipc_error::IpcErrorCode::SpawnRequestConflict
        );
        assert_eq!(
            service.split_admission.len(),
            0,
            "a finished create must release its gate"
        );
    }

    /// The paired describe branch must report the proxy actor's own incarnation, because the
    /// attach fence in `ipc/terminal.rs` proves identity by comparing exactly that value with the
    /// binding's. Reporting `None` (the previous behaviour) made remote/paired attach impossible:
    /// every attach was rejected with `Attach binding incarnation cannot be proven`.
    #[tokio::test]
    async fn paired_describe_reports_the_incarnation_the_attach_fence_proves() {
        let server = DaemonServer::new();
        let descriptor = Descriptor {
            host_id: "https://relay.example.com".into(),
            generation: Epoch(1),
            target: RemoteTerminalTarget {
                machine_id: "describe-incarnation-machine".into(),
                daemon_epoch: Epoch(10),
                session_id: "describe-incarnation-session".into(),
            },
            after_sequence: None,
        };
        let proxy = Proxy::new(descriptor, Arc::new(TerminalOutputHub::new(32)))
            .expect("proxy construction");
        let session_id = server
            .terminal_service()
            .paired()
            .install(proxy)
            .expect("install paired proxy");

        let describe =
            |session_id: &str| match server.session_service().handle_describe_session(session_id) {
                DaemonResponse::DescribeSessionOk { session, .. } => session,
                other => panic!("a paired session must describe: {other:?}"),
            };

        let first = describe(&session_id);
        let incarnation = first
            .incarnation
            .clone()
            .expect("a paired describe must report an incarnation");
        assert!(
            !incarnation.is_empty(),
            "an incarnation must be a real value"
        );
        assert_eq!(
            first.target_epoch.as_deref(),
            Some("10"),
            "a paired describe names the epoch its pane binding must carry"
        );
        assert_eq!(
            Some(incarnation.clone()),
            server
                .terminal_service()
                .paired()
                .session_incarnation(&session_id),
            "the reported incarnation must be the proxy actor's own identity"
        );

        // Stable for the session's lifetime: a second describe answers the same identity, so the
        // binding the frontend persisted from the attach response keeps proving identity.
        assert_eq!(
            describe(&session_id).incarnation,
            Some(incarnation),
            "the incarnation must not change while the actor owns the session"
        );

        // Once the actor is gone the branch reports no incarnation, so a stale binding cannot pass
        // the fence and the caller must reattach and re-bind.
        server
            .terminal_service()
            .paired()
            .force_reap_owner(&session_id);
        assert_eq!(
            describe(&session_id).incarnation,
            None,
            "a session with no live proxy actor must not report an incarnation"
        );
    }

    #[tokio::test]
    async fn regression_local_pty_create_2_subdirectory_spawn_preserves_worktree_root() {
        let server = Arc::new(crate::daemon::server::DaemonServer::new());
        let repo = tempfile::tempdir().unwrap();
        let _ = std::process::Command::new("git")
            .args(["init"])
            .current_dir(repo.path())
            .output();
        let sub = repo.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        server
            .handle_register_workspace("default", repo.path().to_str().unwrap())
            .unwrap();
        let session_id = server
            .handle_spawn(
                "req-sub-cwd",
                "default",
                crate::daemon::session_service::SpawnOptions {
                    worktree: None,
                    cwd: Some(sub.to_str().unwrap().to_string()),
                    cols: 80,
                    rows: 24,
                    shell: None,
                },
                None,
            )
            .await
            .unwrap();

        let session = server.terminal_service.get_session(&session_id).unwrap();
        let canonical_repo = std::fs::canonicalize(repo.path()).unwrap();
        assert_eq!(
            session.worktree_path(),
            Some(canonical_repo),
            "session worktree_path must be the workspace root, not the subdirectory"
        );
        let _ = server.handle_close(&session_id).await;
    }

    #[test]
    fn durable_remote_session_checkpoint_key_ignores_remote_cursor_advances() {
        let descriptor: crate::terminal::remote::RemoteSessionDescriptor = serde_json::from_value(serde_json::json!({
            "backendSessionId": "s1",
            "target": {"hostId": "h", "ownerId": "o", "epoch": "1", "backendSessionId": "t1"},
            "config": {
                "host": {"id": "h", "label": "h", "hostname": "127.0.0.1", "port": 22, "source": "manual", "authMethod": "agent"},
                "environment": {"platform": "posix", "executor": "sh", "version": "1", "home": "/tmp", "temp": "/tmp", "git": true},
                "helper": {"executable": "/bin/true", "root": "/tmp"},
                "projectId": "ssh:1",
                "projectPath": "/tmp",
                "worktree": null,
                "agentIdentity": null
            },
            "clientRequestId": "req-1",
            "remoteCursor": "10",
            "cols": 80,
            "rows": 24
        })).unwrap();
        let a = DurableRemoteSession {
            descriptor: descriptor.clone(),
            metadata: None,
            terminal: false,
        };
        let mut moved_cursor = a.clone();
        moved_cursor.descriptor.remote_cursor = crate::ssh::bridge::RemoteCursor(999_999);
        assert!(a.checkpoint_key() == moved_cursor.checkpoint_key());
        let mut resized = a.clone();
        resized.descriptor.cols = 120;
        assert!(a.checkpoint_key() != resized.checkpoint_key());
    }

    /// A server with `workspaces` registered workspaces whose panes idle in `sleep`, and whose
    /// local spawns run `hook` in the spawn worker right before the PTY fork.
    #[cfg(unix)]
    async fn spawn_admission_server(
        workspaces: usize,
        hook: LocalSpawnHook,
    ) -> (
        Arc<crate::daemon::server::DaemonServer>,
        Vec<tempfile::TempDir>,
    ) {
        let server = Arc::new(crate::daemon::server::DaemonServer::new());
        let mut repos = Vec::new();
        for index in 0..workspaces {
            let repo = tempfile::tempdir().unwrap();
            let _ = std::process::Command::new("git")
                .arg("init")
                .current_dir(repo.path())
                .output();
            server
                .handle_register_workspace(
                    &format!("admission-{index}"),
                    repo.path().to_str().unwrap(),
                )
                .unwrap();
            repos.push(repo);
        }
        let mut command = portable_pty::CommandBuilder::new("/bin/sleep");
        command.arg("60");
        server.set_test_shell_command(command);
        *server.local_spawn_hook.lock() = Some(hook);
        // The login PATH is a one-time cost the daemon pays at boot, not part of a spawn.
        ferryx_foundation::blocking::run_blocking(|| {
            Ok(ferryx_scope::agent_discovery::search_paths().len())
        })
        .await
        .unwrap();
        (server, repos)
    }

    #[cfg(unix)]
    fn shell_options() -> SpawnOptions {
        SpawnOptions {
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
        }
    }

    #[cfg(unix)]
    async fn close_all(server: &crate::daemon::server::DaemonServer, sessions: &[String]) {
        for session_id in sessions {
            server
                .handle_close(session_id)
                .await
                .map_err(|error| error.to_string())
                .unwrap();
        }
    }

    // Spawns into different workspaces fork in parallel; spawns into one workspace stay ordered.
    // Proven by state, not wall-clock time: every fork waits until all four workspaces have a
    // fork in flight, which only per-workspace admission can satisfy (the old global spawn lock
    // admits one fork at a time, so the rendezvous times out), and no workspace ever has two.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn spawns_across_workspaces_are_admitted_per_workspace() {
        #[derive(Default)]
        struct Forks {
            in_flight: [usize; 4],
            entered: std::collections::HashSet<usize>,
            overlapped_in_workspace: bool,
            rendezvous_timed_out: bool,
        }
        let forks = Arc::new((
            parking_lot::Mutex::new(Forks::default()),
            parking_lot::Condvar::new(),
        ));
        let observed = Arc::clone(&forks);
        let hook: LocalSpawnHook = Arc::new(move |request: &str| {
            let index: usize = request
                .trim_start_matches("admission-request-")
                .parse()
                .unwrap();
            let workspace = index % 4;
            let (state, entered_all) = &*observed;
            let mut forks = state.lock();
            forks.in_flight[workspace] += 1;
            forks.overlapped_in_workspace |= forks.in_flight[workspace] > 1;
            forks.entered.insert(workspace);
            entered_all.notify_all();
            let waited = entered_all.wait_while_for(
                &mut forks,
                |forks| forks.entered.len() < 4,
                Duration::from_secs(10),
            );
            forks.rendezvous_timed_out |= waited.timed_out();
            forks.in_flight[workspace] -= 1;
            Ok(())
        });
        let (server, _repos) = spawn_admission_server(4, hook).await;
        let spawns: Vec<_> = (0..20)
            .map(|index| {
                let server = Arc::clone(&server);
                tokio::spawn(async move {
                    server
                        .handle_spawn(
                            &format!("admission-request-{index}"),
                            &format!("admission-{}", index % 4),
                            shell_options(),
                            None,
                        )
                        .await
                })
            })
            .collect();
        let mut sessions = Vec::new();
        for spawn in spawns {
            sessions.push(spawn.await.unwrap().expect("spawn succeeds"));
        }
        let distinct: std::collections::HashSet<_> = sessions.iter().collect();
        assert_eq!(distinct.len(), 20, "every request gets its own session");
        assert_eq!(
            server.spawn_claims.in_flight(),
            0,
            "every claim is released"
        );
        let forks = forks.0.lock();
        assert!(
            !forks.rendezvous_timed_out,
            "forks in different workspaces never ran at the same time"
        );
        assert!(
            !forks.overlapped_in_workspace,
            "one fork in flight per workspace at most"
        );
        close_all(&server, &sessions).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_duplicate_requests_yield_exactly_one_session() {
        let forks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&forks);
        let hook: LocalSpawnHook = Arc::new(move |_: &str| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
            Ok(())
        });
        let (server, _repos) = spawn_admission_server(1, hook).await;
        let spawns: Vec<_> = (0..50)
            .map(|_| {
                let server = Arc::clone(&server);
                tokio::spawn(async move {
                    server
                        .handle_spawn("admission-duplicate", "admission-0", shell_options(), None)
                        .await
                })
            })
            .collect();
        let mut sessions = Vec::new();
        for spawn in spawns {
            sessions.push(
                spawn
                    .await
                    .unwrap()
                    .expect("a duplicate replays the first session"),
            );
        }
        sessions.dedup();
        assert_eq!(sessions.len(), 1, "50 duplicates must share one session");
        assert_eq!(
            forks.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only one PTY is forked"
        );
        assert_eq!(server.terminal_service.list_sessions().len(), 1);
        assert_eq!(
            server
                .session_metadata
                .read()
                .sessions_for_request("admission-duplicate")
                .len(),
            1
        );
        assert_eq!(server.spawn_claims.in_flight(), 0);
        close_all(&server, &sessions).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_spawn_releases_its_claim_and_a_retry_succeeds() {
        let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_once = Arc::clone(&failed);
        let hook: LocalSpawnHook = Arc::new(move |request: &str| {
            if request == "admission-retry"
                && !fail_once.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                return Err("injected spawn failure".into());
            }
            Ok(())
        });
        let (server, _repos) = spawn_admission_server(1, hook).await;
        let error = server
            .handle_spawn("admission-retry", "admission-0", shell_options(), None)
            .await
            .expect_err("the injected failure surfaces");
        assert!(
            error.to_string().contains("injected spawn failure"),
            "{error}"
        );
        assert_eq!(
            server.spawn_claims.in_flight(),
            0,
            "the failed spawn released its claim"
        );
        assert!(server
            .session_metadata
            .read()
            .sessions_for_request("admission-retry")
            .is_empty());
        let retried = server
            .handle_spawn("admission-retry", "admission-0", shell_options(), None)
            .await
            .expect("a retry after the failure succeeds");
        assert!(failed.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            server.terminal_service.list_sessions(),
            vec![retried.clone()]
        );
        close_all(&server, &[retried]).await;
    }

    /// Counts forks and makes each one take `delay`.
    #[cfg(unix)]
    fn counting_hook(delay: Duration) -> (LocalSpawnHook, Arc<std::sync::atomic::AtomicUsize>) {
        let forks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&forks);
        let hook: LocalSpawnHook = Arc::new(move |_: &str| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(delay);
            Ok(())
        });
        (hook, forks)
    }

    // A restore into one workspace queues on its admission gate for as long as the queue takes;
    // 48 forks of 250 ms are 12 s, past every per-spawn budget, and none of them may time out.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_long_restore_into_one_workspace_queues_without_timing_out() {
        let (hook, forks) = counting_hook(Duration::from_millis(250));
        let (server, _repos) = spawn_admission_server(1, hook).await;
        let spawns: Vec<_> = (0..48)
            .map(|index| {
                let server = Arc::clone(&server);
                tokio::spawn(async move {
                    server
                        .handle_spawn(
                            &format!("restore-{index}"),
                            "admission-0",
                            shell_options(),
                            None,
                        )
                        .await
                })
            })
            .collect();
        let (mut sessions, mut errors) = (Vec::new(), Vec::new());
        for spawn in spawns {
            match spawn.await.unwrap() {
                Ok(session_id) => sessions.push(session_id),
                Err(error) => errors.push(error.to_string()),
            }
        }
        close_all(&server, &sessions).await;
        assert!(
            errors.is_empty(),
            "{} of 48 spawns failed: {:?}",
            errors.len(),
            errors.first()
        );
        assert_eq!(forks.load(std::sync::atomic::Ordering::SeqCst), 48);
        assert_eq!(server.spawn_claims.in_flight(), 0);
    }

    // The same request id sent into four workspaces at once: the claim makes the three late ones
    // wait for the first to publish, so they are refused as a reused id instead of forking.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_in_flight_in_another_workspace_is_never_forked_twice() {
        let (hook, forks) = counting_hook(Duration::from_millis(200));
        let (server, _repos) = spawn_admission_server(4, hook).await;
        let spawns: Vec<_> = (0..4)
            .map(|index| {
                let server = Arc::clone(&server);
                tokio::spawn(async move {
                    server
                        .handle_spawn(
                            "cross-workspace",
                            &format!("admission-{index}"),
                            shell_options(),
                            None,
                        )
                        .await
                })
            })
            .collect();
        let (mut sessions, mut errors) = (Vec::new(), Vec::new());
        for spawn in spawns {
            match spawn.await.unwrap() {
                Ok(session_id) => sessions.push(session_id),
                Err(error) => errors.push(error.to_string()),
            }
        }
        close_all(&server, &sessions).await;
        assert_eq!(
            sessions.len(),
            1,
            "exactly one workspace gets the request: {errors:?}"
        );
        assert_eq!(errors.len(), 3);
        assert!(
            errors
                .iter()
                .all(|error| error.contains(SPAWN_REQUEST_REUSED)),
            "{errors:?}"
        );
        assert_eq!(forks.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(server.spawn_claims.in_flight(), 0);
    }

    // Different requests asking for one session id, in four workspaces at once: one owns it, the
    // others wait for its claim and are then refused, and only one PTY is forked.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_requested_session_id_in_flight_is_owned_by_one_spawn() {
        let (hook, forks) = counting_hook(Duration::from_millis(200));
        let (server, _repos) = spawn_admission_server(4, hook).await;
        let requested = uuid::Uuid::new_v4().to_string();
        let spawns: Vec<_> = (0..8)
            .map(|index| {
                let server = Arc::clone(&server);
                let requested = requested.clone();
                tokio::spawn(async move {
                    server
                        .handle_spawn_requested(
                            &format!("requested-{index}"),
                            &format!("admission-{}", index % 4),
                            shell_options(),
                            None,
                            Some(requested),
                        )
                        .await
                })
            })
            .collect();
        let (mut sessions, mut errors) = (Vec::new(), Vec::new());
        for spawn in spawns {
            match spawn.await.unwrap() {
                Ok(session_id) => sessions.push(session_id),
                Err(error) => errors.push(error),
            }
        }
        close_all(&server, &sessions).await;
        assert_eq!(sessions, vec![requested.clone()]);
        assert_eq!(errors.len(), 7);
        assert!(
            errors.iter().all(|error| matches!(
                error,
                SpawnError::Structured(error) if error.code == ferryx_foundation::ipc_error::IpcErrorCode::SessionIdConflict
            )),
            "{errors:?}"
        );
        assert_eq!(forks.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(server.spawn_claims.in_flight(), 0);
    }

    #[test]
    fn spawn_claims_collide_on_request_requested_id_and_conversation() {
        let conversation =
            |agent: &str, id: &str, mode: Option<crate::daemon::protocol::ContinueMode>| {
                let provider_session = crate::daemon::protocol::AgentProviderSession {
                    launcher: None,
                    key: AgentProviderSessionKey::SessionId,
                    id: id.into(),
                    transcript_path: None,
                };
                match mode {
                    None => TerminalStartup::AgentResume {
                        agent_type: agent.into(),
                        provider_session,
                    },
                    Some(mode) => TerminalStartup::AgentContinue {
                        agent_type: agent.into(),
                        provider_session,
                        mode,
                    },
                }
            };
        let keys = |request: &str, requested: Option<&str>, startup: Option<TerminalStartup>| {
            SpawnClaimKeys::new(request, requested.map(str::to_string), startup.as_ref())
        };
        let plain = keys("r1", None, None);
        assert!(plain.collides(&keys("r1", None, None)));
        assert!(
            !plain.collides(&keys("r2", None, None)),
            "no requested id or conversation in common"
        );
        assert!(keys("r1", Some("s"), None).collides(&keys("r2", Some("s"), None)));
        assert!(!keys("r1", Some("s"), None).collides(&keys("r2", Some("t"), None)));
        let resume = keys("r1", None, Some(conversation("Claude", " c1 ", None)));
        // A resume and a continue of one conversation reserve the same conversation.
        assert!(resume.collides(&keys(
            "r2",
            None,
            Some(conversation(
                "claude",
                "c1",
                Some(crate::daemon::protocol::ContinueMode::Fork)
            ))
        )));
        assert!(!resume.collides(&keys("r2", None, Some(conversation("claude", "c2", None)))));
        assert!(!resume.collides(&keys("r2", None, Some(conversation("codex", "c1", None)))));
    }

    #[test]
    fn session_meta_table_indexes_sessions_by_request() {
        let meta = |request: &str| StoredSessionMeta {
            lineage: None,
            spawned_agent: None,
            machine_session: None,
            client_request_id: request.into(),
            workspace_id: "ws".into(),
            worktree: None,
            cwd: PathBuf::from("/repo"),
            provider_claim: None,
            spawn_fingerprint: SpawnRequestFingerprint {
                workspace_id: "ws".into(),
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
                provider_claim: None,
                startup: None,
                requested_session_id: None,
            },
        };
        let mut table = SessionMetaTable::default();
        table.insert("a".into(), meta("r1"));
        table.insert("b".into(), meta("r1"));
        assert_eq!(
            table.sessions_for_request("r1").to_vec(),
            vec!["a".to_string(), "b".to_string()]
        );
        // Replacing a record moves it to its new request id.
        table.insert("a".into(), meta("r2"));
        assert_eq!(
            table.sessions_for_request("r1").to_vec(),
            vec!["b".to_string()]
        );
        assert_eq!(
            table.sessions_for_request("r2").to_vec(),
            vec!["a".to_string()]
        );
        table.remove("b");
        assert!(table.sessions_for_request("r1").is_empty());
        assert_eq!(table.len(), 1);
    }
}

/// How long a remote spawn's request marker (`remote-request-<sha256>.json`) is kept. The marker
/// only refuses a retry of the same client request id while that spawn's outcome is uncertain;
/// nothing else reads it, and it is never removed on success, so without a sweep they accumulate
/// (one file plus one `.json.lock` per remote spawn, ever).
const REMOTE_REQUEST_TTL: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Removes request markers in `dir` (and their lock files) whose last write is older than `ttl`,
/// plus lock files older than `ttl` whose marker is already gone. A marker whose lock someone
/// holds right now is skipped. Blocking: call through `ferryx_foundation::blocking::run_blocking`. Returns how many
/// files were removed.
fn sweep_stale_remote_requests(dir: &Path, ttl: std::time::Duration, now: SystemTime) -> usize {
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

#[cfg(test)]
mod remote_request_sweep_tests {
    use super::*;

    const DAY: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

    fn touch(path: &Path, modified: SystemTime) {
        let file = std::fs::File::create(path).unwrap();
        file.set_modified(modified).unwrap();
    }

    #[test]
    fn old_markers_and_orphan_locks_go_while_young_and_held_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let old = now - 8 * DAY;
        let young = now - DAY;
        let at = |name: &str| dir.path().join(name);
        touch(&at("remote-request-old.json"), old);
        touch(&at("remote-request-old.json.lock"), old);
        touch(&at("remote-request-young.json"), young);
        touch(&at("remote-request-young.json.lock"), young);
        touch(&at("remote-request-held.json"), old);
        touch(&at("remote-request-held.json.lock"), old);
        touch(&at("remote-request-orphan.json.lock"), old);
        touch(&at("remote-sessions.json"), old);
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(at("remote-request-held.json.lock"))
            .unwrap();
        holder.lock().unwrap();

        let removed = sweep_stale_remote_requests(dir.path(), REMOTE_REQUEST_TTL, now);

        assert_eq!(removed, 3);
        assert!(!at("remote-request-old.json").exists());
        assert!(!at("remote-request-old.json.lock").exists());
        assert!(!at("remote-request-orphan.json.lock").exists());
        assert!(at("remote-request-young.json").exists());
        assert!(at("remote-request-young.json.lock").exists());
        assert!(
            at("remote-request-held.json").exists(),
            "a held lock protects its marker"
        );
        assert!(at("remote-request-held.json.lock").exists());
        assert!(
            at("remote-sessions.json").exists(),
            "other files are never touched"
        );
        drop(holder);
    }

    /// The resume of a session that ran in another checkout must land in that checkout: the store
    /// record, not the pane's workspace, names the project. Pinned because the jail that guards a
    /// caller-typed cwd used to reject the store-derived one too.
    #[test]
    fn a_session_store_cwd_outside_the_worktree_root_is_admitted_when_this_user_owns_it() {
        let root_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root_dir.path()).unwrap();
        let outside = std::fs::canonicalize(outside_dir.path()).unwrap();
        let manager = crate::worktree::WorktreeManager::for_test_root(root.clone());
        let resolved = resolve_spawn_cwd(
            outside.to_str().unwrap(),
            &outside,
            &root,
            &manager,
            true,
            false,
        )
        .expect("a store cwd outside the worktree root is where the session ran");
        assert_eq!(resolved, outside);
    }

    /// The same path stays refused when the caller typed it: widening the store case must not
    /// widen the workspace jail.
    #[test]
    fn a_caller_supplied_cwd_outside_the_worktree_root_is_still_refused() {
        let root_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root_dir.path()).unwrap();
        let outside = std::fs::canonicalize(outside_dir.path()).unwrap();
        let manager = crate::worktree::WorktreeManager::for_test_root(root.clone());
        let error = resolve_spawn_cwd(
            outside.to_str().unwrap(),
            &outside,
            &root,
            &manager,
            false,
            false,
        )
        .expect_err("a cwd the caller typed must stay inside the pane's workspace root");
        assert!(error.starts_with("CWD "), "{error}");
        assert!(error.contains("outside workspace"), "{error}");
    }

    /// A store record that names a path this process cannot even stat is refused instead of being
    /// resumed: ownership cannot be established, so the pane must not be handed the path.
    #[test]
    fn a_session_store_cwd_that_cannot_be_read_is_refused() {
        let root_dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root_dir.path()).unwrap();
        let manager = crate::worktree::WorktreeManager::for_test_root(root.clone());
        let gone = root.join("checkout-that-is-gone");
        let error = resolve_spawn_cwd(gone.to_str().unwrap(), &gone, &root, &manager, true, false)
            .expect_err("an unreadable store cwd cannot be proven to belong to this user");
        assert!(error.starts_with("CWD "), "{error}");
        assert!(error.contains("cannot be read"), "{error}");
    }
}
