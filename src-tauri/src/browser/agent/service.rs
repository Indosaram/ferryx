//! The running app's automation authority: one registry for every ingress, persisted under
//! the data dir, plus the desktop (app chrome) commands that resolve approvals, revoke and
//! reclaim.
//!
//! Admission: a CLI request that carries `controllerAuth` is authenticated against the
//! registry and always goes through `authorize` + [`AuthorityState::enforce`]. A request with
//! the transport token only is refused with `BROWSER_CONTROLLER_PAIRING_REQUIRED` while
//! `requirePairing` is on (the default; the app's approval card is where a pairing is
//! allowed). Turning it off in Settings > Browser > Agent access restores token-only access.
//! Exceptions under the token alone: `open-file` (editor policy) and `remoteAttach`, the remote
//! gateway's own connection, which authorizes each framed command for its paired device
//! (moving it to a separate gateway token is plan T3).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
#[cfg(feature = "desktop")]
use tauri::{AppHandle, Emitter};
use tokio::sync::Notify;

use super::authority::{
    AuthorityState, ControllerSummary, PendingApproval, PersistedRegistry, SpentCapability,
    TabFacts, TabLeaseSummary,
};
use super::catalog::{GrantScope, Platform, ToolId};
use super::host::BrowserAgentHost;
use super::limits::AutomationLimit;
use super::policy::{
    authorize, classify_cli, Authorization, Caller, Classification, Obligation, PolicyContext,
    Target,
};
use super::protocol::{
    ApprovalId, ApprovalResolution, AuthorityError, ControllerDirectory, ControllerId,
    ControllerStanding, Principal, SessionEpoch, PAIRING_APPROVAL_TTL,
};
use crate::browser::download::DownloadRecord;
#[cfg(feature = "desktop")]
use crate::browser::BrowserManager;
use crate::browser::{BrowserError, BrowserSessionSummary};
use crate::ipc::browser_cli::{BrowserCliRequest, BrowserCliResponse, ControllerAuth};
use crate::ipc::error::{IpcError, IpcErrorCode};

/// Emitted to the app chrome whenever the pending approval list changes.
pub const BROWSER_AGENT_APPROVALS_EVENT: &str = "browser_agent_approvals_changed";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSettings {
    /// Refuse transport-token-only browser requests (no paired controller credential).
    #[serde(default = "require_pairing_default")]
    pub require_pairing: bool,
}

const fn require_pairing_default() -> bool {
    true
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            require_pairing: require_pairing_default(),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedFile {
    #[serde(default)]
    settings: AgentSettings,
    #[serde(default)]
    registry: PersistedRegistry,
}

struct Service {
    state: AuthorityState,
    settings: AgentSettings,
    loaded: bool,
    /// Sequence number of the last registry snapshot taken; assigned under this lock so the
    /// writer can drop a snapshot older than one already on disk.
    next_persist_seq: u64,
}

static SERVICE: LazyLock<parking_lot::Mutex<Service>> = LazyLock::new(|| {
    parking_lot::Mutex::new(Service {
        state: AuthorityState::default(),
        settings: initial_settings(),
        loaded: false,
        next_persist_seq: 0,
    })
});
/// Sequence number of the registry snapshot last written to disk; held across write+rename.
static PERSIST_WRITTEN: LazyLock<parking_lot::Mutex<u64>> =
    LazyLock::new(|| parking_lot::Mutex::new(0));
/// Single-writer OS advisory file lock guarding `<data>/browser/agent-authority.json`.
static AUTHORITY_LOCK: LazyLock<parking_lot::Mutex<Option<AuthorityFileLock>>> =
    LazyLock::new(|| parking_lot::Mutex::new(None));
/// Wakes requesters waiting on an approval outcome.
static RESOLVED: LazyLock<Arc<Notify>> = LazyLock::new(|| Arc::new(Notify::new()));

/// Default bounded wait when reacquiring the authority file lock during desktop/daemon handover.
pub const AUTHORITY_HANDOVER_TIMEOUT: Duration = Duration::from_secs(3);

/// `<data>/browser/agent-authority.json` for a given data directory.
pub fn authority_store_path(data_dir: &Path) -> PathBuf {
    data_dir.join("browser").join("agent-authority.json")
}

/// `<data>/browser/agent-authority.lock` sitting beside `agent-authority.json`.
pub fn authority_lock_path(store_path: &Path) -> PathBuf {
    store_path.with_file_name("agent-authority.lock")
}

/// Cross-platform exclusive advisory file lock (`flock` on Unix, `LockFileEx` on Windows)
/// enforcing a single writer for `<data>/browser/agent-authority.json`.
///
/// Holding a value of this type is the proof required by [`write_registry_file`]. Dropping it
/// releases the OS lock immediately so the peer process (desktop or daemon) can take over.
#[derive(Debug)]
pub struct AuthorityFileLock {
    path: PathBuf,
    _lock: crate::daemon::server::DaemonLockFile,
}

impl AuthorityFileLock {
    /// Tries to acquire the exclusive lock for `store_path` without blocking.
    /// Returns `Ok(None)` when another process currently holds authority.
    pub fn try_acquire(store_path: &Path) -> Result<Option<Self>, IpcError> {
        let lock_path = authority_lock_path(store_path);
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let file = crate::daemon::server::open_secure_lock_file(&lock_path)
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error))?;
        match crate::daemon::server::DaemonLockFile::try_lock(file) {
            Ok(lock) => Ok(Some(Self {
                path: store_path.to_path_buf(),
                _lock: lock,
            })),
            Err(_) => Ok(None),
        }
    }

    pub fn store_path(&self) -> &Path {
        &self.path
    }
}

/// Standalone single-writer handle for `<data>/browser/agent-authority.json`.
///
/// Acquires `<data>/browser/agent-authority.lock` before loading or writing, flushes and drops
/// the lock on handover, and reloads fresh state from disk when reacquired.
pub struct AuthorityOwner {
    store_path: PathBuf,
    lock: Option<AuthorityFileLock>,
    state: AuthorityState,
    settings: AgentSettings,
    next_persist_seq: u64,
    written: parking_lot::Mutex<u64>,
}

impl AuthorityOwner {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            store_path: authority_store_path(data_dir),
            lock: None,
            state: AuthorityState::default(),
            settings: AgentSettings::default(),
            next_persist_seq: 0,
            written: parking_lot::Mutex::new(0),
        }
    }

    pub fn store_path(&self) -> &Path {
        &self.store_path
    }

    pub fn lock_path(&self) -> PathBuf {
        authority_lock_path(&self.store_path)
    }

    pub fn holds_lock(&self) -> bool {
        self.lock.is_some()
    }

    /// Acquires the single-writer lock without blocking and loads `agent-authority.json` fresh
    /// from disk. Returns `Ok(false)` when another owner currently holds the lock.
    pub fn try_acquire_and_load(&mut self) -> Result<bool, IpcError> {
        if self.lock.is_none() {
            let Some(lock) = AuthorityFileLock::try_acquire(&self.store_path)? else {
                return Ok(false);
            };
            self.lock = Some(lock);
        }
        let file = load_registry_file(&self.store_path)?;
        self.state = AuthorityState::from_persisted(file.registry);
        self.settings = file.settings;
        Ok(true)
    }

    pub fn state(&self) -> &AuthorityState {
        &self.state
    }

    pub fn state_mut(&mut self) -> Result<&mut AuthorityState, IpcError> {
        if !self.holds_lock() {
            return Err(IpcError::new(
                IpcErrorCode::WriterAlreadyActive,
                "cannot mutate browser agent authority without holding the authority file lock",
            ));
        }
        Ok(&mut self.state)
    }

    pub fn settings(&self) -> &AgentSettings {
        &self.settings
    }

    pub fn set_settings(&mut self, settings: AgentSettings) -> Result<(), IpcError> {
        if !self.holds_lock() {
            return Err(IpcError::new(
                IpcErrorCode::WriterAlreadyActive,
                "cannot update browser agent settings without holding the authority file lock",
            ));
        }
        self.settings = settings;
        Ok(())
    }

    /// Persists the current registry snapshot atomically while holding the exclusive lock.
    pub fn flush(&mut self) -> Result<(), IpcError> {
        let Some(lock) = self.lock.as_ref() else {
            return Err(IpcError::new(
                IpcErrorCode::WriterAlreadyActive,
                "cannot persist browser agent authority without holding the authority file lock",
            ));
        };
        self.next_persist_seq += 1;
        let file = PersistedFile {
            settings: self.settings.clone(),
            registry: self.state.to_persisted(),
        };
        write_registry_file(lock, self.next_persist_seq, &self.written, &file)
    }

    /// Flushes any dirty state and drops the exclusive file lock so the peer process can take
    /// over writing `<data>/browser/agent-authority.json`.
    pub fn release_for_handover(&mut self) -> Result<(), IpcError> {
        if self.lock.is_some() {
            self.flush()?;
            self.lock = None;
        }
        Ok(())
    }
}

/// The browser data directory for production runs. Unit tests return `None` unless
/// `FERRYX_DATA_DIR` is explicitly set, so tests never touch the developer's registry.
pub fn production_data_dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        std::env::var_os("FERRYX_DATA_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(test))]
    {
        crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
    }
}

/// `<data>/browser/agent-authority.json`; `FERRYX_DATA_DIR` keeps tests and QA isolated.
#[cfg(not(test))]
fn store_path() -> Option<PathBuf> {
    production_data_dir().map(|dir| authority_store_path(&dir))
}

/// Unit tests never read or write the user's registry unless passed explicitly via a host.
#[cfg(test)]
fn store_path() -> Option<PathBuf> {
    None
}

/// The registry's starting settings. Unit tests of other IPC paths send token-only requests
/// and share this process-wide registry, so they start with pairing off; the admission rule
/// itself is tested through [`token_only_admission`].
fn initial_settings() -> AgentSettings {
    if cfg!(test) {
        AgentSettings {
            require_pairing: false,
        }
    } else {
        AgentSettings::default()
    }
}

fn spawn_host_task(future: impl std::future::Future<Output = ()> + Send + 'static) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(ferryx_foundation::task::boxed(future));
    } else {
        #[cfg(feature = "desktop")]
        tauri::async_runtime::spawn(ferryx_foundation::task::boxed(future));
    }
}

fn cleanup_tab_upload_staging(browser_id: &str) {
    #[cfg(feature = "desktop")]
    super::page::cleanup_upload_staging(browser_id);
    #[cfg(not(feature = "desktop"))]
    let _ = browser_id;
}

/// Acquires the single-writer lock for `data_dir` and reloads `<data>/browser/agent-authority.json`
/// fresh from disk into the process-wide authority registry. Returns `Ok(false)` if another
/// process currently holds the lock.
pub async fn acquire_authority(data_dir: Option<&Path>) -> Result<bool, IpcError> {
    let Some(path) = data_dir.map(authority_store_path) else {
        SERVICE.lock().loaded = true;
        return Ok(true);
    };
    let loaded = crate::ipc::run_blocking(move || {
        let mut guard = AUTHORITY_LOCK.lock();
        let holds_target = guard.as_ref().is_some_and(|lock| lock.store_path() == path);
        if !holds_target {
            *guard = None;
            let Some(lock) = AuthorityFileLock::try_acquire(&path)? else {
                return Ok(None);
            };
            *guard = Some(lock);
        }
        let file = load_registry_file(&path)?;
        Ok(Some(file))
    })
    .await?;
    let Some(file) = loaded else {
        return Ok(false);
    };
    let mut service = SERVICE.lock();
    service.state = AuthorityState::from_persisted(file.registry);
    service.settings = file.settings;
    service.loaded = true;
    Ok(true)
}

/// Acquires the single-writer lock with bounded retry (for desktop attach / detach handover),
/// then reloads `<data>/browser/agent-authority.json` fresh from disk.
pub async fn reacquire_authority(
    data_dir: Option<&Path>,
    timeout: Duration,
) -> Result<bool, IpcError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if acquire_authority(data_dir).await? {
            return Ok(true);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(25).min(remaining)).await;
    }
}

/// Flushes the in-memory registry to disk (if this process holds the single-writer lock), drops
/// the file lock so the attaching desktop app or departing peer can take over, and marks the
/// in-memory cache unloaded so a later re-acquire reloads fresh from disk.
pub async fn release_authority_for_handover() -> Result<(), IpcError> {
    let (seq, file) = {
        let mut service = SERVICE.lock();
        service.next_persist_seq += 1;
        let file = PersistedFile {
            settings: service.settings.clone(),
            registry: service.state.to_persisted(),
        };
        (service.next_persist_seq, file)
    };
    let result = crate::ipc::run_blocking(move || {
        let mut guard = AUTHORITY_LOCK.lock();
        if let Some(lock) = guard.as_ref() {
            write_registry_file(lock, seq, &PERSIST_WRITTEN, &file)?;
        }
        *guard = None;
        Ok(())
    })
    .await;
    SERVICE.lock().loaded = false;
    result
}

/// Synchronous flush-and-release used on process exit paths (such as Tauri `RunEvent::Exit`)
/// where no async executor may remain. No-op when this process does not hold the lock.
pub fn release_authority_sync() {
    let mut guard = AUTHORITY_LOCK.lock();
    let Some(lock) = guard.as_ref() else {
        return;
    };
    let (seq, file) = {
        let mut service = SERVICE.lock();
        service.next_persist_seq += 1;
        let file = PersistedFile {
            settings: service.settings.clone(),
            registry: service.state.to_persisted(),
        };
        service.loaded = false;
        (service.next_persist_seq, file)
    };
    if let Err(error) = write_registry_file(lock, seq, &PERSIST_WRITTEN, &file) {
        tracing::warn!(%error, "could not flush browser agent authority on exit");
    }
    *guard = None;
}

pub(super) async fn ensure_loaded() -> Result<(), IpcError> {
    ensure_loaded_at(store_path()).await
}

pub(super) async fn ensure_loaded_for_host(host: &dyn BrowserAgentHost) -> Result<(), IpcError> {
    ensure_loaded_at(host.data_dir().map(|dir| authority_store_path(&dir))).await
}

async fn ensure_loaded_at(path: Option<PathBuf>) -> Result<(), IpcError> {
    if SERVICE.lock().loaded {
        return Ok(());
    }
    let Some(path) = path else {
        SERVICE.lock().loaded = true;
        return Ok(());
    };
    let loaded = crate::ipc::run_blocking(move || {
        let mut guard = AUTHORITY_LOCK.lock();
        let holds_target = guard.as_ref().is_some_and(|lock| lock.store_path() == path);
        if !holds_target {
            // Try to claim single-writer ownership; if a peer currently owns the file, we still
            // read the latest committed snapshot without taking ownership (mutations will refuse
            // until the peer hands over the lock).
            if let Ok(Some(lock)) = AuthorityFileLock::try_acquire(&path) {
                *guard = Some(lock);
            }
        }
        load_registry_file(&path)
    })
    .await?;
    let mut service = SERVICE.lock();
    if !service.loaded {
        service.state = AuthorityState::from_persisted(loaded.registry);
        service.settings = loaded.settings;
        service.loaded = true;
    }
    Ok(())
}

/// Reads the registry file. A file that does not parse is kept aside as
/// `<name>.corrupt-<unix millis>` (never silently overwritten) and the registry starts empty.
fn load_registry_file(path: &Path) -> Result<PersistedFile, IpcError> {
    let io = |error: std::io::Error| IpcError::new(IpcErrorCode::IoError, error.to_string());
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PersistedFile::default())
        }
        Err(error) => return Err(io(error)),
    };
    match serde_json::from_slice(&bytes) {
        Ok(file) => Ok(file),
        Err(error) => {
            let millis = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis());
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let aside = path.with_file_name(format!("{name}.corrupt-{millis}"));
            // If it cannot be moved aside, refuse to start rather than overwrite it later.
            std::fs::rename(path, &aside).map_err(io)?;
            tracing::warn!(
                %error,
                path = %path.display(),
                kept = %aside.display(),
                "unreadable browser agent registry moved aside; starting empty"
            );
            Ok(PersistedFile::default())
        }
    }
}

/// Writes the registry (digests only, never secrets) with an atomic replace, owner-only,
/// under the single-writer file lock.
#[cfg(feature = "desktop")]
pub(super) async fn persist() -> Result<(), IpcError> {
    persist_at(store_path()).await
}

pub(super) async fn persist_for_host(host: &dyn BrowserAgentHost) -> Result<(), IpcError> {
    persist_at(host.data_dir().map(|dir| authority_store_path(&dir))).await
}

async fn persist_at(path: Option<PathBuf>) -> Result<(), IpcError> {
    let (seq, file) = {
        let mut service = SERVICE.lock();
        service.next_persist_seq += 1;
        let file = PersistedFile {
            settings: service.settings.clone(),
            registry: service.state.to_persisted(),
        };
        (service.next_persist_seq, file)
    };
    let Some(path) = path else {
        return Ok(());
    };
    crate::ipc::run_blocking(move || {
        let mut guard = AUTHORITY_LOCK.lock();
        let holds_target = guard.as_ref().is_some_and(|lock| lock.store_path() == path);
        if !holds_target {
            *guard = None;
            let Some(lock) = AuthorityFileLock::try_acquire(&path)? else {
                return Err(IpcError::new(
                    IpcErrorCode::WriterAlreadyActive,
                    "browser agent authority lock is held by another Ferryx process",
                ));
            };
            *guard = Some(lock);
        }
        let lock = guard.as_ref().expect("authority lock held");
        write_registry_file(lock, seq, &PERSIST_WRITTEN, &file)
    })
    .await
}

/// Writes snapshot `seq` unless a newer one is already on disk. `written` is held across the
/// write and the rename, so concurrent writers land in sequence order and a stale snapshot
/// (taken before a revocation) never replaces a newer one. Requiring `&AuthorityFileLock`
/// enforces the single-writer file lock across processes.
fn write_registry_file(
    lock: &AuthorityFileLock,
    seq: u64,
    written: &parking_lot::Mutex<u64>,
    file: &PersistedFile,
) -> Result<(), IpcError> {
    let path = lock.store_path();
    let mut last = written.lock();
    if seq <= *last {
        return Ok(());
    }
    let io = |error: std::io::Error| IpcError::new(IpcErrorCode::IoError, error.to_string());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    let bytes =
        serde_json::to_vec_pretty(file).map_err(|error| IpcError::internal(error.to_string()))?;
    let temp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
    write_private(&temp, &bytes).map_err(io)?;
    std::fs::rename(&temp, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        io(error)
    })?;
    *last = seq;
    Ok(())
}

#[cfg(unix)]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Windows: the data dir sits under the user's profile, whose ACL already limits it to the
/// current user.
#[cfg(not(unix))]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(feature = "desktop")]
pub(super) fn notify_desktop_approvals<R: tauri::Runtime>(
    app: &AppHandle<R>,
    pending: &[PendingApproval],
) {
    if let Some(actor) =
        tauri::Manager::try_state::<crate::notification::DesktopNotificationActor>(app)
    {
        use super::protocol::ApprovalKind;
        use crate::notification::actor::BrowserApprovalAlert;
        use crate::notification::{sanitize_text, truncate_text, MAX_BODY_LEN, MAX_TITLE_LEN};

        let alerts: Vec<BrowserApprovalAlert> = pending
            .iter()
            .map(|approval| {
                let (title, raw_body) = match &approval.kind {
                    ApprovalKind::PairController { label, .. } => (
                        "Browser agent pairing request".to_string(),
                        format!("{label} requests browser access"),
                    ),
                    ApprovalKind::OriginGrant { origin, .. } => (
                        "Browser access requested".to_string(),
                        format!("Allow browser agent on {origin}"),
                    ),
                    ApprovalKind::FileCapability { tool, path, .. } => (
                        "Browser file access requested".to_string(),
                        format!("{tool:?}: {path}"),
                    ),
                    ApprovalKind::NativeCapability { tool, .. } => (
                        "Browser capability requested".to_string(),
                        format!("Allow {tool:?}"),
                    ),
                };
                BrowserApprovalAlert {
                    id: approval.id.to_string(),
                    title: truncate_text(&sanitize_text(&title), MAX_TITLE_LEN),
                    body: truncate_text(&sanitize_text(&raw_body), MAX_BODY_LEN),
                }
            })
            .collect();
        actor.sync_browser_approvals(&alerts);
    }
    let _ = app.emit(BROWSER_AGENT_APPROVALS_EVENT, pending);
}

#[cfg(feature = "desktop")]
pub(super) fn notify_approvals_app<R: tauri::Runtime>(app: &AppHandle<R>) {
    let pending = SERVICE.lock().state.pending_approvals(Instant::now());
    notify_desktop_approvals(app, &pending);
    RESOLVED.notify_waiters();
}

pub(super) fn notify_approvals(host: &dyn BrowserAgentHost) {
    let pending = SERVICE.lock().state.pending_approvals(Instant::now());
    host.on_approvals_changed(&pending);
    RESOLVED.notify_waiters();
}

/// What the app chrome was last told about the tabs controllers act on, and the lease expiry a
/// wake-up is already scheduled for.
#[derive(Debug, Default)]
struct LeaseWatch {
    announced: Vec<(String, ControllerId)>,
    wake: Option<Instant>,
}

impl LeaseWatch {
    /// Takes the leased tabs as they are now. Answers whether they differ from the last
    /// announcement, and the expiry to wake at when no wake-up at or before it is scheduled.
    fn observe(
        &mut self,
        leased: Vec<(String, ControllerId)>,
        next_expiry: Option<Instant>,
    ) -> (bool, Option<Instant>) {
        let changed = leased != self.announced;
        self.announced = leased;
        let wake = next_expiry.filter(|next| self.wake.is_none_or(|current| *next < current));
        if wake.is_some() {
            self.wake = wake;
        }
        (changed, wake)
    }

    fn woke(&mut self, at: Instant) {
        if self.wake == Some(at) {
            self.wake = None;
        }
    }
}

static LEASE_WATCH: LazyLock<parking_lot::Mutex<LeaseWatch>> =
    LazyLock::new(|| parking_lot::Mutex::new(LeaseWatch::default()));

/// Optional listener notified whenever agent tab leases change (acquire, release, departure,
/// tab close, or TTL expiry). Used by `HeadlessBrowserBackend` to re-evaluate deferred desktop
/// profile handovers without polling.
static LEASE_CHANGE_OBSERVER: parking_lot::Mutex<Option<Arc<dyn Fn() + Send + Sync>>> =
    parking_lot::Mutex::new(None);

/// Installs (or clears) the callback invoked whenever agent tab leases change.
pub fn set_lease_change_observer(observer: Option<Arc<dyn Fn() + Send + Sync>>) {
    *LEASE_CHANGE_OBSERVER.lock() = observer;
}

fn notify_lease_change_observer() {
    let observer = LEASE_CHANGE_OBSERVER.lock().clone();
    if let Some(observer) = observer {
        observer();
    }
}

/// Returns whether `browser_id` currently holds an unexpired agent tab lease
/// (`agent/authority.rs:28`).
pub fn has_active_tab_lease(browser_id: &str) -> bool {
    let now = Instant::now();
    SERVICE
        .lock()
        .state
        .active_leases(now)
        .into_iter()
        .any(|lease| lease.browser_id == browser_id)
}

/// Returns the earliest expiry instant among unexpired agent tab leases for `browser_ids`.
pub fn next_tab_lease_expiry_for(browser_ids: &[String]) -> Option<Instant> {
    let now = Instant::now();
    SERVICE
        .lock()
        .state
        .active_leases(now)
        .into_iter()
        .filter(|lease| browser_ids.iter().any(|id| id == &lease.browser_id))
        .map(|lease| now + std::time::Duration::from_millis(lease.expires_in_ms))
        .min()
}

/// Tells the host when the tabs controllers act on change: after a request that may take,
/// renew or release a lease, and when a lease lapses on its own. A tab is shown as controlled
/// only while a lease is live, so a controller that went away stops showing within
/// [`super::authority::TAB_LEASE_TTL`] (F3 r2, todo 68).
pub fn announce_lease_changes(host: Arc<dyn BrowserAgentHost>) {
    let now = Instant::now();
    let (leased, next) = {
        let service = SERVICE.lock();
        let leased = service
            .state
            .active_leases(now)
            .into_iter()
            .map(|lease| (lease.browser_id, lease.controller_id))
            .collect();
        (leased, service.state.next_lease_expiry(now))
    };
    let (changed, wake) = LEASE_WATCH.lock().observe(leased, next);
    if changed {
        notify_approvals(host.as_ref());
        notify_lease_change_observer();
    }
    if let Some(at) = wake {
        spawn_host_task(async move {
            tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
            LEASE_WATCH.lock().woke(at);
            announce_lease_changes(host);
        });
    }
}

/// Open presence connections per controller: `ferryx browser mcp`, `pipe` and `repl` hold one for
/// as long as they run, so the app learns when a controller's process is gone.
static PRESENT: LazyLock<parking_lot::Mutex<HashMap<ControllerId, usize>>> =
    LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// Marks each controller that holds a presence connection now as live. Takes the presence lock
/// on its own; nothing holds it while taking the service lock, so it may nest inside that one.
fn with_presence(mut controllers: Vec<ControllerSummary>) -> Vec<ControllerSummary> {
    let present = PRESENT.lock();
    for controller in &mut controllers {
        controller.live = present.contains_key(&controller.id);
    }
    controllers
}

/// Registers one live process of the authenticated controller.
pub async fn attend(
    host: &dyn BrowserAgentHost,
    auth: &ControllerAuth,
) -> Result<ControllerId, IpcError> {
    ensure_loaded_for_host(host).await?;
    let Principal::LocalController { id, .. } =
        SERVICE.lock().state.authenticate(&auth.id, &auth.secret)?
    else {
        return Err(AuthorityError::PairingRequired.into());
    };
    *PRESENT.lock().entry(id).or_insert(0) += 1;
    Ok(id)
}

/// One process of `controller` ended. When it was the last, its unanswered approval requests
/// close and the tabs it was acting on are released; its pairing and grants stay.
pub fn depart(host: Arc<dyn BrowserAgentHost>, controller: ControllerId) {
    let last = {
        let mut present = PRESENT.lock();
        match present.get_mut(&controller) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            _ => {
                present.remove(&controller);
                true
            }
        }
    };
    if !last {
        return;
    }
    let changed = SERVICE
        .lock()
        .state
        .controller_departed(controller, Instant::now());
    if changed {
        notify_approvals(host.as_ref());
    }
    announce_lease_changes(host);
}

/// The requester waiting on `approval` disconnected: nobody will read the answer, so the
/// request ends and its card closes.
pub fn withdraw_approval(host: &dyn BrowserAgentHost, approval: &str) {
    let Some(approval) = ApprovalId::parse(approval) else {
        return;
    };
    let withdrawn = SERVICE
        .lock()
        .state
        .withdraw_approval(approval, Instant::now());
    if withdrawn {
        notify_approvals(host);
    }
}

/// Runs `f` on the registry under its lock (the desktop attach path in `attach.rs`).
#[cfg(feature = "desktop")]
pub(super) fn with_state<T>(f: impl FnOnce(&mut AuthorityState) -> T) -> T {
    f(&mut SERVICE.lock().state)
}

/// What a CLI request may do after admission.
pub enum Admission {
    Allowed(Admitted),
    Refused(IpcError),
}

/// An admitted CLI request and what its dispatch must still honor.
#[derive(Debug, Default)]
pub struct Admitted {
    /// The controller whose listings are filtered to what it may see.
    pub listing: Option<ControllerId>,
    /// Authority the act's side effects are rechecked against (see [`recheck_act`]).
    pub fence: Option<ActFence>,
    /// A `tab close --index` resolved once at admission; see [`with_resolved_tab`].
    pub resolved_tab: Option<String>,
    /// The paired local controller the request was admitted for. Its dispatch runs inside
    /// [`ADMITTED_CONTROLLER`], so a request that reaches into an embedded frame checks that
    /// frame's own origin grant ([`frame_origin_granted`]).
    pub controller: Option<ControllerId>,
    /// The one-shot capability admission used up; [`settle_spent_capability`] gives it back when
    /// the tab refused the call before it did anything.
    pub spent: Option<SpentCapability>,
}

/// The controller session and tab lease an act was admitted under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActFence {
    controller: ControllerId,
    session_epoch: SessionEpoch,
    lease_epoch: u64,
}

tokio::task_local! {
    /// Set while an admitted controller request runs, so every input it dispatches is
    /// rechecked against the authority it was admitted under.
    pub static ACT_FENCE: ActFence;
}

tokio::task_local! {
    /// The paired local controller an admitted request runs for (see [`Admitted::controller`]).
    pub static ADMITTED_CONTROLLER: ControllerId;
}

tokio::task_local! {
    /// Maps a headless tab's engine tab id (`webview_label`) back to the `browser_id` under which
    /// its agent lease was acquired, so `cef_backend`/`cdp_automation` rechecks validate that exact
    /// tab's live lease (while still refusing any other tab).
    pub static ENGINE_TAB_LEASE_ALIAS: (String, String);
}

/// Whether the running request may reach a frame whose document is `url` with `scope`.
///
/// The tab's origin grant was checked at admission through the policy; an embedded frame of
/// another origin needs its own grant on that origin, looked up here in the same registry. A
/// desktop or token-only caller has no controller and was admitted with full authority, so it
/// passes. An `about:blank` frame inherits its embedder and is admitted like a blank tab (any
/// scope but eval).
pub fn frame_origin_granted(url: &str, scope: GrantScope) -> bool {
    let controller = ADMITTED_CONTROLLER
        .try_with(|id| *id)
        .ok()
        .or_else(|| ACT_FENCE.try_with(|fence| fence.controller).ok());
    let Some(controller) = controller else {
        return true;
    };
    if url.trim().eq_ignore_ascii_case("about:blank") && scope != GrantScope::Eval {
        return true;
    }
    SERVICE.lock().state.has_grant(&controller, url, scope)
}

/// Rechecks, just before an act's side effect, that the controller it was admitted for is
/// still paired in the same session and still holds the same tab lease. Desktop and
/// token-only callers run without a fence and pass.
pub fn recheck_act(browser_id: &str) -> Result<(), BrowserError> {
    let Ok(fence) = ACT_FENCE.try_with(|fence| *fence) else {
        return Ok(());
    };
    let mapped = ENGINE_TAB_LEASE_ALIAS
        .try_with(|(engine_tab, lease_id)| {
            if engine_tab == browser_id {
                Some(lease_id.clone())
            } else {
                None
            }
        })
        .ok()
        .flatten();
    let checked = mapped.as_deref().unwrap_or(browser_id);
    let service = SERVICE.lock();
    check_fence(&service.state, &fence, checked, Instant::now()).map_err(BrowserError::Authority)
}

/// Re-checks the admitted controller's `read` grant against a tab's live URL (prevents a
/// post-admission navigation from carrying a granted origin's read grant onto another origin).
pub fn recheck_read_grant(url: &str) -> Result<(), IpcError> {
    if let Ok(controller) = ADMITTED_CONTROLLER.try_with(|id| *id) {
        let service = SERVICE.lock();
        if !service.state.has_grant(&controller, url, GrantScope::Read) {
            return Err(IpcError::from(AuthorityError::Forbidden {
                tool: Some(ToolId::Read),
                reason: "no grant for this tab's origin and scope; request one and have the desktop user approve it",
            }));
        }
    }
    Ok(())
}

fn check_fence(
    state: &AuthorityState,
    fence: &ActFence,
    browser_id: &str,
    now: Instant,
) -> Result<(), AuthorityError> {
    match state.standing(&fence.controller) {
        ControllerStanding::Active { session_epoch } if session_epoch == fence.session_epoch => {}
        ControllerStanding::Active {
            session_epoch: current,
        } => {
            return Err(AuthorityError::StaleSession {
                presented: fence.session_epoch,
                current,
            })
        }
        ControllerStanding::Revoked => {
            return Err(AuthorityError::Revoked {
                controller: fence.controller,
            })
        }
        ControllerStanding::Unpaired => return Err(AuthorityError::PairingRequired),
    }
    if state.lease_holder(browser_id, now) != Some((fence.controller, fence.lease_epoch)) {
        return Err(AuthorityError::Forbidden {
            tool: Some(ToolId::Act),
            reason: "the tab lease changed during this act",
        });
    }
    Ok(())
}

fn act_fence(
    state: &AuthorityState,
    principal: &Principal,
    authorization: &Authorization,
    browser_id: Option<&str>,
) -> Option<ActFence> {
    let Principal::LocalController { id, session_epoch } = principal else {
        return None;
    };
    if !authorization.obligations.contains(&Obligation::TabLease) {
        return None;
    }
    let lease_epoch = state.lease_epoch(browser_id?)?;
    Some(ActFence {
        controller: *id,
        session_epoch: *session_epoch,
        lease_epoch,
    })
}

fn tab_url(host: &dyn BrowserAgentHost, target: &Target) -> Option<(String, String)> {
    match target {
        Target::Browser(browser_id) => host
            .tab_url(browser_id)
            .map(|url| (browser_id.clone(), url)),
        Target::TabIndex(index) => host
            .list_tabs()
            .into_iter()
            .nth(index.saturating_sub(1))
            .map(|session| (session.browser_id, session.url)),
        Target::Global | Target::Unspecified | Target::Download(_) => None,
    }
}

/// The tab a `tab close --index <n>` names right now; `None` for any other request or an
/// index out of range (the dispatcher reports that).
fn resolve_tab_close(host: &dyn BrowserAgentHost, request: &BrowserCliRequest) -> Option<String> {
    let BrowserCliRequest::TabClose {
        browser_id: None,
        index: Some(index),
    } = request
    else {
        return None;
    };
    let position = index.checked_sub(1)?;
    host.list_tabs()
        .into_iter()
        .nth(position)
        .map(|session| session.browser_id)
}

/// Rewrites `tab close --index` to the tab admission resolved and authorized, so the
/// dispatcher closes that tab and not whatever holds the index by then.
pub fn with_resolved_tab(
    request: BrowserCliRequest,
    resolved: Option<String>,
) -> BrowserCliRequest {
    match (request, resolved) {
        (
            BrowserCliRequest::TabClose {
                browser_id: None,
                index: Some(_),
            },
            Some(id),
        ) => BrowserCliRequest::TabClose {
            browser_id: Some(id),
            index: None,
        },
        (request, _) => request,
    }
}

/// Admits one local CLI request (the transport token was already checked).
pub async fn admit_cli(
    host: &dyn BrowserAgentHost,
    auth: Option<&ControllerAuth>,
    request: &BrowserCliRequest,
) -> Admission {
    if let Err(error) = ensure_loaded_for_host(host).await {
        return Admission::Refused(error);
    }
    let mut classification = match classify_cli(request) {
        Ok(classification) => classification,
        Err(error) => return Admission::Refused(error.into()),
    };
    let resolved_tab = resolve_tab_close(host, request);
    if let Some(browser_id) = &resolved_tab {
        classification.target = Target::Browser(browser_id.clone());
    }
    let mut service = SERVICE.lock();
    let caller = match auth {
        Some(auth) => match service.state.authenticate(&auth.id, &auth.secret) {
            Ok(principal) => Caller::Principal(principal),
            Err(error) => return Admission::Refused(error.into()),
        },
        None => match token_only_admission(&service.settings, request) {
            Some(admission) => return admission,
            None => Caller::TransportOnly,
        },
    };
    match decide(&mut service.state, &caller, &classification, host) {
        Ok(admitted) => Admission::Allowed(Admitted {
            resolved_tab,
            ..admitted
        }),
        Err(error) => Admission::Refused(error.into()),
    }
}

/// High-risk browser operations that ALWAYS require explicit interactive user approval on every
/// call path (cookie read/write, storage read/write, state export/import, uploads, vault).
pub const fn tool_requires_remote_approval(tool: ToolId) -> bool {
    matches!(
        tool,
        ToolId::CookiesRead
            | ToolId::CookiesWrite
            | ToolId::StorageRead
            | ToolId::StorageWrite
            | ToolId::StateExport
            | ToolId::StateImport
            | ToolId::Upload
            | ToolId::VaultList
            | ToolId::VaultRequestUse
            | ToolId::VaultFill
            | ToolId::VaultTotp
    )
}

/// Whether `request` (classified as `tool`) requires explicit per-call user approval.
pub fn request_requires_remote_approval(request: &BrowserCliRequest, tool: ToolId) -> bool {
    tool_requires_remote_approval(tool) || matches!(request, BrowserCliRequest::DropFiles { .. })
}

/// Secret-free controller identity and granted scopes verified on the calling machine before
/// forwarding a request over `/api/v1/browser/agent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalForwardedController {
    pub controller_id: String,
    pub label: String,
    pub granted_scopes: Vec<String>,
}

fn grant_scope_name(scope: GrantScope) -> &'static str {
    match scope {
        GrantScope::Read => "read",
        GrantScope::Interact => "interact",
        GrantScope::Eval => "eval",
    }
}

/// Verifies the calling controller on the calling machine and returns its secret-free identity
/// and granted scopes for forwarding to a paired host.
///
/// When `auth` is provided, it is authenticated against this machine's authority registry
/// (rejecting revoked/unpaired credentials before anything crosses the network). When `auth` is
/// omitted and `require_pairing` is enabled, returns `BROWSER_CONTROLLER_PAIRING_REQUIRED`.
pub async fn inspect_local_controller_for_forward(
    auth: Option<&ControllerAuth>,
    data_dir: Option<&Path>,
) -> Result<LocalForwardedController, IpcError> {
    let store = data_dir
        .map(authority_store_path)
        .or_else(store_path);
    ensure_loaded_at(store).await?;
    let service = SERVICE.lock();
    match auth {
        Some(auth) => {
            let Principal::LocalController { id, .. } =
                service.state.authenticate(&auth.id, &auth.secret)?
            else {
                return Err(AuthorityError::PairingRequired.into());
            };
            let (label, scopes) = service
                .state
                .controller_label_and_scopes(&id)
                .ok_or(AuthorityError::Revoked { controller: id })?;
            Ok(LocalForwardedController {
                controller_id: id.to_string(),
                label,
                granted_scopes: scopes
                    .into_iter()
                    .map(|scope| grant_scope_name(scope).to_string())
                    .collect(),
            })
        }
        None if !service.settings.require_pairing => Ok(LocalForwardedController {
            controller_id: "local".to_string(),
            label: "ferryx-cli".to_string(),
            granted_scopes: vec!["read".into(), "interact".into(), "eval".into()],
        }),
        None => Err(AuthorityError::PairingRequired.into()),
    }
}

/// Requests and awaits a one-shot interactive approval card on a target host that has an
/// attached desktop app (`!host.is_headless()`).
pub async fn request_and_await_remote_approval(
    host: Arc<dyn BrowserAgentHost>,
    forwarded_controller_id: Option<&str>,
    tool: ToolId,
    path: Option<&str>,
) -> Result<ApprovalResolution, IpcError> {
    ensure_loaded_for_host(host.as_ref()).await?;
    let controller = forwarded_controller_id
        .and_then(|raw| ControllerId::parse(raw).ok())
        .unwrap_or_else(ControllerId::generate);
    let approval = SERVICE
        .lock()
        .state
        .request_remote_high_risk_approval(controller, tool, path, Instant::now())?;
    notify_approvals(host.as_ref());
    notify_when_expired(Arc::clone(&host));
    await_resolution_loaded(&approval.to_string()).await
}

/// Admission of a request that carries only the transport token: `Some` decides it outright,
/// `None` sends it through the policy as [`Caller::TransportOnly`] (which refuses browser tools
/// with `BROWSER_CONTROLLER_PAIRING_REQUIRED`).
fn token_only_admission(
    settings: &AgentSettings,
    request: &BrowserCliRequest,
) -> Option<Admission> {
    // Turning off general pairing must never turn off credential authority.
    if matches!(request, BrowserCliRequest::Vault { .. }) {
        return None;
    }
    if !settings.require_pairing || matches!(request, BrowserCliRequest::RemoteAttach { .. }) {
        return Some(Admission::Allowed(Admitted::default()));
    }
    None
}

fn decide(
    state: &mut AuthorityState,
    caller: &Caller,
    classification: &Classification,
    host: &dyn BrowserAgentHost,
) -> Result<Admitted, AuthorityError> {
    let authorization = {
        let ctx = PolicyContext {
            controllers: &*state,
            platform: Platform::current(),
        };
        authorize(caller, classification, &ctx)?
    };
    let Caller::Principal(principal) = caller else {
        return Ok(Admitted::default());
    };
    let tab = tab_url(host, &classification.target);
    let facts = tab
        .as_ref()
        .map(|(browser_id, url)| TabFacts { browser_id, url });
    let spent = state.enforce(principal, &authorization, facts, Instant::now())?;
    let Principal::LocalController { id, .. } = principal else {
        return Ok(Admitted::default());
    };
    if let (ToolId::DownloadCancel, Target::Download(download)) =
        (authorization.tool, &classification.target)
    {
        let record = crate::browser::download::get_download(download);
        may_cancel_download(state, id, record.as_ref(), |browser_id| {
            host.tab_url(browser_id)
        })?;
    }
    Ok(Admitted {
        listing: authorization
            .obligations
            .contains(&Obligation::FilterToGranted)
            .then_some(*id),
        fence: act_fence(
            state,
            principal,
            &authorization,
            tab.as_ref().map(|(browser_id, _)| browser_id.as_str()),
        ),
        resolved_tab: None,
        controller: Some(*id),
        spent,
    })
}

/// Settles the one-shot capability an admitted request used up, once its dispatch answered.
/// The approval covers one call that does what was approved: a call refused with a typed
/// automation limit that committed nothing (the tab was hidden because the approval card itself
/// covered it, a frame went away) gets the capability back for the caller's retry.
pub fn settle_spent_capability(spent: Option<SpentCapability>, response: &BrowserCliResponse) {
    if let Some(spent) = spent {
        settle_spent(&mut SERVICE.lock().state, spent, response);
    }
}

fn settle_spent(state: &mut AuthorityState, spent: SpentCapability, response: &BrowserCliResponse) {
    let BrowserCliResponse::Error { code, details, .. } = response else {
        return;
    };
    let refused_before_effect = IpcErrorCode::from_code_str(code) == IpcErrorCode::Unsupported
        && AutomationLimit::from_details(details.as_ref())
            .is_some_and(AutomationLimit::committed_nothing);
    if refused_before_effect {
        state.refund_capability(spent);
    }
}

#[cfg(feature = "desktop")]
static CREDENTIAL_HANDLES: LazyLock<crate::browser::vault::grants::CredentialGrants> =
    LazyLock::new(Default::default);
static CREDENTIAL_GRANTS: LazyLock<crate::browser::vault::grants::CredentialGrants> =
    LazyLock::new(Default::default);

#[cfg(feature = "desktop")]
fn credential_binding(browser_id: &str, handle: &str, generation: u64) -> Result<String, IpcError> {
    ACT_FENCE
        .try_with(|fence| {
            format!(
                "{}:{}:{browser_id}:{generation}:{handle}",
                fence.controller, fence.session_epoch
            )
        })
        .map_err(|_| IpcError::from(AuthorityError::CredentialBlocked))
}

/// Runs only inside the admitted controller's task-local lease fence.
#[cfg(feature = "desktop")]
pub async fn execute_vault<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    action: crate::ipc::browser_cli::BrowserVaultCliAction,
) -> Result<crate::ipc::browser_cli::VaultCliReply, IpcError> {
    use crate::browser::agent::protocol::VaultAction;
    use crate::browser::vault::{
        credential_origin_matches, fill_for_page, origin_of_page, VaultError,
    };
    use crate::ipc::browser_cli::{
        BrowserVaultCliAction as A, VaultCliReply as Reply, VaultCredentialHandle,
    };
    use tauri::Manager;
    let refused = || {
        IpcError::new(IpcErrorCode::Custom("BROWSER_CREDENTIAL_BLOCKED".into()), "credential capability is expired, consumed, or does not match this origin; use `ferryx browser vault`")
    };
    if ACT_FENCE.try_with(|_| ()).is_err() {
        return Err(refused());
    }
    recheck_act(browser_id)?;
    let state = manager.get_state(browser_id)?;
    if state.profile_id.is_private() {
        return match action {
            A::ListForPage => Ok(Reply::ListForPage {
                handles: Vec::new(),
            }),
            _ => Err(refused()),
        };
    }
    let origin = origin_of_page(&state.url).map_err(|_| refused())?;
    // F6: eval reaches page-world values, so a controller allowed to run eval on this origin
    // could read back anything a fill just wrote. Vault and eval are mutually exclusive on the
    // same origin; the controller has to give up the eval grant first.
    {
        let service = SERVICE.lock();
        let fence = ACT_FENCE
            .try_with(|fence| (fence.controller, fence.session_epoch))
            .map_err(|_| refused())?;
        if service.state.eval_blocks_vault(&fence.0, &state.url) {
            return Err(IpcError::new(
                IpcErrorCode::Custom("BROWSER_CREDENTIAL_BLOCKED".into()),
                "this controller holds an eval grant on this origin, so a credential could be read back after filling; revoke the eval grant to use the vault",
            ));
        }
    }
    match action {
        A::ListForPage => {
            let url = state.url;
            let items =
                crate::ipc::browser_vault::with_store(app, move |store, _| Ok(store.matches(&url)))
                    .await?;
            recheck_act(browser_id)?;
            if origin_of_page(&manager.get_state(browser_id)?.url)
                .ok()
                .as_ref()
                != Some(&origin)
            {
                return Err(refused());
            }
            let binding = credential_binding(browser_id, "", state.generation)?;
            let handles = items
                .into_iter()
                .map(|item| VaultCredentialHandle {
                    handle: CREDENTIAL_HANDLES.issue(
                        &binding,
                        &item.id,
                        origin.clone(),
                        VaultAction::RequestUse,
                    ),
                    origin: item.origin,
                    username: item.username,
                })
                .collect();
            Ok(Reply::ListForPage { handles })
        }
        A::RequestUse { handle } => {
            let item_id = CREDENTIAL_HANDLES
                .take(
                    &handle,
                    &credential_binding(browser_id, "", state.generation)?,
                    VaultAction::RequestUse,
                    &origin,
                )
                .ok_or_else(refused)?;
            let requested_item = item_id.clone();
            let requested_origin = origin.as_str().to_owned();
            let principal = ACT_FENCE
                .try_with(|fence| fence.controller.to_string())
                .map_err(|_| refused())?;
            let lease_id = crate::ipc::browser_vault::with_store(app, move |store, _| {
                store.request_fill_lease(&requested_item, &requested_origin, &principal)
            })
            .await?;
            recheck_act(browser_id)?;
            if origin_of_page(&manager.get_state(browser_id)?.url)
                .ok()
                .as_ref()
                != Some(&origin)
            {
                return Err(refused());
            }
            let generation = manager.get_state(browser_id)?.generation;
            let grant = CREDENTIAL_GRANTS.issue_leased(
                &credential_binding(browser_id, &handle, generation)?,
                &item_id,
                origin,
                VaultAction::Fill,
                lease_id,
            );
            Ok(Reply::RequestUse {
                grant,
                expires_in_secs: 60,
            })
        }
        A::Fill { handle, grant } => {
            let generation = manager.get_state(browser_id)?.generation;
            let (item_id, lease_id) = CREDENTIAL_GRANTS
                .take_leased(
                    &grant,
                    &credential_binding(browser_id, &handle, generation)?,
                    VaultAction::Fill,
                    &origin,
                )
                .ok_or_else(refused)?;
            // Captured after the one-shot grant is consumed and before the store read: from
            // here until the write, a revocation, reclaim, or navigation must abort the fill.
            let captured = CREDENTIAL_GRANTS.generation();
            let url = state.url.clone();
            let expected_origin = origin.as_str().to_owned();
            let script = crate::ipc::browser_vault::with_store(app, move |store, _| {
                let credential = store.leased_credential(&item_id, &lease_id, &expected_origin)?;
                if !credential_origin_matches(credential.origin.as_str(), &url) {
                    return Err(VaultError::InvalidArgument(
                        "credential origin changed".into(),
                    ));
                }
                fill_for_page(&credential, &url)
            })
            .await?;
            recheck_act(browser_id)?;
            let current = manager.get_state(browser_id)?;
            if origin_of_page(&current.url).ok().as_ref() != Some(&origin) {
                return Err(refused());
            }
            // Last check before the secret leaves this process: the grant was consumed, so
            // only the generation can tell us that authority changed while we were reading.
            if !CREDENTIAL_GRANTS.still_current(captured) {
                return Err(refused());
            }
            match current.engine {
                crate::browser::BrowserEngine::Chromium => {
                    crate::ipc::browser_vault::fill_chromium(browser_id, script.to_string())?
                }
                crate::browser::BrowserEngine::System => {
                    if current.trusted_bridge != crate::browser::TrustedBridgeKind::Isolated {
                        return Err(IpcError::new(IpcErrorCode::UnsupportedCapability, "this tab has no isolated script world, so a password cannot be filled safely"));
                    }
                    let webview = app.get_webview(&current.webview_label).ok_or_else(|| {
                        BrowserError::WebviewNotFound(current.webview_label.clone())
                    })?;
                    let outcome =
                        crate::browser::bridge::eval_in_world(webview, script.to_string()).await?;
                    return Ok(Reply::Fill {
                        status: crate::ipc::browser_cli::VaultFillStatus::from_script_token(
                            &outcome,
                        ),
                    });
                }
            }
            // The Chromium engine dispatches the script to the tab but does not return its
            // result to this caller, so success here means "dispatched", never "filled".
            Ok(Reply::Fill {
                status: crate::ipc::browser_cli::VaultFillStatus::Dispatched,
            })
        }
        A::Totp { .. } => Err(IpcError::new(
            IpcErrorCode::UnsupportedCapability,
            "this vault stores no one-time-code secret",
        )),
    }
}

/// Whether a controller may see a download: it must belong to an open tab the controller
/// may list at that tab's current URL. Downloads no tab owns are never shown.
fn download_visible(
    state: &AuthorityState,
    controller: &ControllerId,
    record: &DownloadRecord,
    tab_url: &dyn Fn(&str) -> Option<String>,
) -> bool {
    record.browser_id.as_deref().is_some_and(|browser_id| {
        tab_url(browser_id).is_some_and(|url| state.may_list(controller, browser_id, &url))
    })
}

/// A controller cancels only a download it may see; an unknown id is refused the same way.
fn may_cancel_download(
    state: &AuthorityState,
    controller: &ControllerId,
    record: Option<&DownloadRecord>,
    tab_url: impl Fn(&str) -> Option<String>,
) -> Result<(), AuthorityError> {
    if record.is_some_and(|record| download_visible(state, controller, record, &tab_url)) {
        return Ok(());
    }
    Err(AuthorityError::Forbidden {
        tool: Some(ToolId::DownloadCancel),
        reason: "no download with this id belongs to a tab this controller may see",
    })
}

fn visible_sessions(
    state: &AuthorityState,
    controller: &ControllerId,
    sessions: Vec<BrowserSessionSummary>,
) -> Vec<BrowserSessionSummary> {
    sessions
        .into_iter()
        .filter(|session| state.may_list(controller, &session.browser_id, &session.url))
        .collect()
}

fn visible_identified(
    state: &AuthorityState,
    controller: &ControllerId,
    browser: Option<BrowserSessionSummary>,
) -> Option<BrowserSessionSummary> {
    browser.filter(|session| state.may_list(controller, &session.browser_id, &session.url))
}

fn visible_downloads(
    state: &AuthorityState,
    controller: &ControllerId,
    downloads: Vec<DownloadRecord>,
    tab_url: impl Fn(&str) -> Option<String>,
) -> Vec<DownloadRecord> {
    downloads
        .into_iter()
        .filter(|record| download_visible(state, controller, record, &tab_url))
        .collect()
}

/// Limits listings (tabs, the identified tab, downloads) to what the controller may see.
pub fn filter_response(
    listing: Option<ControllerId>,
    host: &dyn BrowserAgentHost,
    response: BrowserCliResponse,
) -> BrowserCliResponse {
    let Some(controller) = listing else {
        return response;
    };
    let service = SERVICE.lock();
    let state = &service.state;
    match response {
        BrowserCliResponse::List { sessions } => BrowserCliResponse::List {
            sessions: visible_sessions(state, &controller, sessions),
        },
        BrowserCliResponse::Identified { browser } => BrowserCliResponse::Identified {
            browser: visible_identified(state, &controller, browser),
        },
        BrowserCliResponse::Downloads { downloads } => BrowserCliResponse::Downloads {
            downloads: visible_downloads(state, &controller, downloads, |browser_id| {
                host.tab_url(browser_id)
            }),
        },
        other => other,
    }
}

/// Starts a pairing request; the user approves or denies it in the app.
pub async fn request_pairing(
    host: Arc<dyn BrowserAgentHost>,
    controller: &str,
    label: &str,
    secret: &str,
) -> Result<ApprovalId, IpcError> {
    ensure_loaded_for_host(host.as_ref()).await?;
    let controller = ControllerId::parse(controller)?;
    let approval =
        SERVICE
            .lock()
            .state
            .request_pairing(controller, label, secret, Instant::now())?;
    notify_approvals(host.as_ref());
    notify_when_expired(host);
    Ok(approval)
}

/// Starts an origin grant or one-shot capability request for an authenticated controller.
pub async fn request_grant(
    host: Arc<dyn BrowserAgentHost>,
    auth: &ControllerAuth,
    origin: Option<&str>,
    scopes: &[GrantScope],
    tool: Option<&str>,
    path: Option<&str>,
) -> Result<ApprovalId, IpcError> {
    ensure_loaded_for_host(host.as_ref()).await?;
    let approval = {
        let mut service = SERVICE.lock();
        let Principal::LocalController { id, .. } =
            service.state.authenticate(&auth.id, &auth.secret)?
        else {
            return Err(AuthorityError::PairingRequired.into());
        };
        match (origin, tool) {
            (Some(origin), None) => {
                service
                    .state
                    .request_origin_grant(id, origin, scopes, Instant::now())?
            }
            (None, Some(tool)) => service.state.request_capability(
                id,
                tool.parse::<ToolId>()?,
                path,
                Instant::now(),
            )?,
            _ => {
                return Err(IpcError::new(
                    IpcErrorCode::InvalidArgument,
                    "a grant request names either an origin or a tool",
                ))
            }
        }
    };
    notify_approvals(host.as_ref());
    notify_when_expired(host);
    Ok(approval)
}

/// Expiry happens by time alone, so nothing announced it: a card of a request nobody answered
/// (its requester exited, or never waited) stayed on screen with Approve and Deny failing until
/// a restart. The approvals event is sent again once a new request's lifetime has passed.
fn notify_when_expired(host: Arc<dyn BrowserAgentHost>) {
    spawn_host_task(after_approval_lifetime(move || {
        notify_approvals(host.as_ref())
    }));
}

async fn after_approval_lifetime(notify: impl FnOnce()) {
    // `expire` closes a request once its lifetime has fully passed, which waking here ensures.
    tokio::time::sleep(PAIRING_APPROVAL_TTL).await;
    notify();
}

/// Waits (event driven, bounded by the approval lifetime) until the desktop user resolves the
/// request or it expires.
pub async fn await_resolution(approval: &str) -> Result<ApprovalResolution, IpcError> {
    ensure_loaded().await?;
    await_resolution_loaded(approval).await
}

pub(super) async fn await_resolution_for_host(
    host: &dyn BrowserAgentHost,
    approval: &str,
) -> Result<ApprovalResolution, IpcError> {
    ensure_loaded_for_host(host).await?;
    await_resolution_loaded(approval).await
}

async fn await_resolution_loaded(approval: &str) -> Result<ApprovalResolution, IpcError> {
    let approval = ApprovalId::parse(approval)
        .ok_or_else(|| IpcError::new(IpcErrorCode::InvalidArgument, "unknown approval id"))?;
    let deadline = tokio::time::Instant::now() + PAIRING_APPROVAL_TTL + Duration::from_secs(1);
    loop {
        // Subscribe before reading, so a resolution between the read and the wait is not lost.
        let notified = RESOLVED.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(resolution) = take_resolution(approval) {
            return Ok(resolution);
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            // The request's own expiry has passed by now: report it.
            return Ok(take_resolution(approval).unwrap_or(ApprovalResolution::Expired));
        }
    }
}

/// Reads a resolved approval's outcome and forgets the request (one lock, never nested).
fn take_resolution(approval: ApprovalId) -> Option<ApprovalResolution> {
    let mut service = SERVICE.lock();
    let resolution = service.state.resolution(approval, Instant::now())?;
    service.state.forget_approval(approval);
    Some(resolution)
}

/// The calling controller's own record (no secrets).
pub async fn controller_summary(auth: &ControllerAuth) -> Result<Vec<ControllerSummary>, IpcError> {
    ensure_loaded().await?;
    controller_summary_loaded(auth)
}

pub(super) async fn controller_summary_for_host(
    host: &dyn BrowserAgentHost,
    auth: &ControllerAuth,
) -> Result<Vec<ControllerSummary>, IpcError> {
    ensure_loaded_for_host(host).await?;
    controller_summary_loaded(auth)
}

fn controller_summary_loaded(auth: &ControllerAuth) -> Result<Vec<ControllerSummary>, IpcError> {
    let service = SERVICE.lock();
    let Principal::LocalController { id, .. } =
        service.state.authenticate(&auth.id, &auth.secret)?
    else {
        return Err(AuthorityError::PairingRequired.into());
    };
    Ok(with_presence(service.state.controllers())
        .into_iter()
        .filter(|summary| summary.id == id)
        .collect())
}

/// A controller revokes itself (`browser controllers revoke`).
///
/// Its staged uploads are swept like the desktop revoke path does: `revoke` drops the controller's
/// leases, so the tabs it held have to be collected *before* that call or the files stay on disk,
/// unreachable until the tab closes.
pub async fn revoke_self(
    host: &dyn BrowserAgentHost,
    auth: &ControllerAuth,
) -> Result<(), IpcError> {
    ensure_loaded_for_host(host).await?;
    let leased_tabs = {
        let mut service = SERVICE.lock();
        let Principal::LocalController { id, .. } =
            service.state.authenticate(&auth.id, &auth.secret)?
        else {
            return Err(AuthorityError::PairingRequired.into());
        };
        let leased_tabs = service.state.leased_tabs(&id);
        service.state.revoke(&id, Instant::now());
        leased_tabs
    };
    // After the guard drops: `cleanup_upload_staging` takes the staging lock.
    for browser_id in &leased_tabs {
        cleanup_tab_upload_staging(browser_id);
    }
    persist_for_host(host).await?;
    notify_approvals(host);
    Ok(())
}

/// A desktop browser command takes the tab back from agents (implicit reclaim).
pub fn desktop_touched(browser_id: &str) {
    let mut service = SERVICE.lock();
    if service.state.lease_epoch(browser_id).is_some() {
        service.state.reclaim(browser_id);
        // Reclaim ends the agent lease; a fill already holding a consumed grant must not
        // still be able to write after the desktop user took the tab back.
        CREDENTIAL_GRANTS.bump_generation();
        cleanup_tab_upload_staging(browser_id);
    }
}

/// An agent explicitly hands control of `browser_id` back to the user without closing the tab.
/// Reclaims the tab (ending any active agent lease and blocking further agent mutations until
/// desktop chrome resumes) and emits `"browser-agent:help-requested"` via `host`.
pub fn request_help(
    host: &dyn BrowserAgentHost,
    browser_id: &str,
    reason: Option<&str>,
) -> Result<(), IpcError> {
    // An admitted controller runs under a fence; desktop and token-only callers have none.
    let caller = ACT_FENCE.try_with(|fence| fence.controller).ok();
    {
        let mut service = SERVICE.lock();
        reclaim_for_help(&mut service.state, caller, browser_id, Instant::now())?;
        CREDENTIAL_GRANTS.bump_generation();
    }
    cleanup_tab_upload_staging(browser_id);
    notify_approvals(host);
    host.emit_event(
        "browser-agent:help-requested",
        serde_json::json!({
            "browserId": browser_id,
            "reason": reason,
        }),
    );
    Ok(())
}

/// Reclaims `browser_id` for the desktop user. A controller (`Some`) may only do so for a tab it
/// currently leases; the desktop user (`None`) reclaims unconditionally.
fn reclaim_for_help(
    state: &mut AuthorityState,
    caller: Option<ControllerId>,
    browser_id: &str,
    now: Instant,
) -> Result<(), AuthorityError> {
    if let Some(caller) = caller {
        if state
            .lease_holder(browser_id, now)
            .map(|(holder, _)| holder)
            != Some(caller)
        {
            return Err(AuthorityError::Forbidden {
                tool: Some(ToolId::RequestHelp),
                reason: "only the controller holding this tab's lease can hand it to the user",
            });
        }
    }
    state.reclaim(browser_id);
    Ok(())
}

/// Runs an admitted explicit `browser lease` claim or release on the tab's agent lease.
/// Admission only authenticates the caller (the tool carries no lease obligation), so the
/// claim here is the one state transition and its typed busy/reclaimed refusals reach the
/// caller. Release checks the admitted controller is the holder and never fabricates success
/// for a lease it did not hold.
pub fn execute_tab_lease(
    browser_id: &str,
    action: &str,
    lease_epoch: Option<u64>,
) -> Result<BrowserCliResponse, IpcError> {
    let caller = ADMITTED_CONTROLLER.try_with(|id| *id).ok();
    let now = Instant::now();
    let mut service = SERVICE.lock();
    match action {
        "acquire" => {
            let Some(controller) = caller else {
                // The desktop user and token-only callers drive tabs without a lease.
                return Err(IpcError::from(AuthorityError::Forbidden {
                    tool: Some(ToolId::TabLease),
                    reason: "only a paired controller claims a tab lease",
                }));
            };
            match service.state.standing(&controller) {
                ControllerStanding::Active { .. } => {}
                ControllerStanding::Revoked => {
                    return Err(IpcError::from(AuthorityError::Revoked { controller }));
                }
                ControllerStanding::Unpaired => {
                    return Err(IpcError::from(AuthorityError::PairingRequired));
                }
            }
            let (epoch, ttl) = service.state.claim_tab_lease(controller, browser_id, now)?;
            Ok(BrowserCliResponse::TabLeaseAcquired {
                browser_id: browser_id.to_string(),
                lease_epoch: epoch,
                expires_in_ms: ttl.as_millis() as u64,
            })
        }
        "release" => {
            service
                .state
                .release_tab_lease(caller, browser_id, lease_epoch, now)?;
            drop(service);
            notify_lease_change_observer();
            Ok(BrowserCliResponse::TabLeaseReleased {
                browser_id: browser_id.to_string(),
            })
        }
        other => Err(IpcError::from(AuthorityError::UnknownCapability {
            name: format!("lease:{other}"),
        })),
    }
}

/// Forgets a closed tab's lease and reclaim mark.
pub fn tab_closed(browser_id: &str) {
    SERVICE.lock().state.release_tab(browser_id);
    CREDENTIAL_GRANTS.bump_generation();
    cleanup_tab_upload_staging(browser_id);
    notify_lease_change_observer();
}

#[cfg(feature = "desktop")]
pub(super) fn desktop_only<R: tauri::Runtime>(webview: &tauri::Webview<R>) -> Result<(), IpcError> {
    Principal::for_app_webview(webview.label())
        .map(|_| ())
        .map_err(IpcError::from)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentOverview {
    pub settings: AgentSettings,
    pub pending: Vec<PendingApproval>,
    pub controllers: Vec<ControllerSummary>,
    /// The tabs controllers are acting on now; the app shows only these as controlled.
    pub leases: Vec<TabLeaseSummary>,
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_agent_overview<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
) -> Result<AgentOverview, IpcError> {
    desktop_only(&webview)?;
    ensure_loaded().await?;
    let mut service = SERVICE.lock();
    let now = Instant::now();
    Ok(AgentOverview {
        settings: service.settings.clone(),
        pending: service.state.pending_approvals(now),
        controllers: with_presence(service.state.controllers()),
        leases: service.state.active_leases(now),
    })
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_agent_resolve<R: tauri::Runtime>(
    app: AppHandle<R>,
    webview: tauri::Webview<R>,
    approval_id: String,
    resolution: ApprovalResolution,
) -> Result<(), IpcError> {
    desktop_only(&webview)?;
    ensure_loaded().await?;
    let approval = ApprovalId::parse(&approval_id)
        .ok_or_else(|| IpcError::new(IpcErrorCode::InvalidArgument, "unknown approval id"))?;
    let resolved = SERVICE
        .lock()
        .state
        .resolve(approval, resolution, Instant::now());
    // Every surface replaces its list from this event, so an answer to an approval that is no
    // longer open (expired, answered elsewhere, its requester gone) still closes its card.
    if resolved.is_err() {
        notify_approvals_app(&app);
    }
    resolved?;
    note_approval_answered(Instant::now());
    persist().await?;
    notify_approvals_app(&app);
    Ok(())
}

/// How long after the desktop user answers an approval an act still waits for a tab to come
/// back on screen. The approval card hides the engine tabs while it is up (a native view would
/// paint over it), and the requester hears the answer before the closing card has shown them
/// again, so the act right after Approve found its visible tab hidden (F3 r2, todo 69).
pub const APPROVAL_RESHOW_GRACE: Duration = Duration::from_secs(2);

/// When the desktop user last answered an approval.
static LAST_ANSWERED: LazyLock<parking_lot::Mutex<Option<Instant>>> =
    LazyLock::new(|| parking_lot::Mutex::new(None));

pub(crate) fn note_approval_answered(at: Instant) {
    *LAST_ANSWERED.lock() = Some(at);
}

/// What is left of [`APPROVAL_RESHOW_GRACE`] at `now`, if an approval was answered that recently.
pub fn approval_reshow_left(now: Instant) -> Option<Duration> {
    let answered = (*LAST_ANSWERED.lock())?;
    APPROVAL_RESHOW_GRACE
        .checked_sub(now.saturating_duration_since(answered))
        .filter(|left| !left.is_zero())
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_agent_revoke<R: tauri::Runtime>(
    app: AppHandle<R>,
    webview: tauri::Webview<R>,
    controller_id: String,
    origin: Option<String>,
) -> Result<bool, IpcError> {
    desktop_only(&webview)?;
    ensure_loaded().await?;
    let controller = ControllerId::parse(&controller_id)?;
    let (changed, leased_tabs) = {
        let mut service = SERVICE.lock();
        // Collected before `revoke` drops the controller's leases.
        let leased_tabs = service.state.leased_tabs(&controller);
        let changed = match origin.as_deref() {
            Some(origin) => service.state.revoke_grant(&controller, origin),
            None => service.state.revoke(&controller, Instant::now()),
        };
        (changed, leased_tabs)
    };
    if origin.is_none() {
        for browser_id in &leased_tabs {
            cleanup_tab_upload_staging(browser_id);
        }
    }
    CREDENTIAL_HANDLES.revoke_all();
    CREDENTIAL_GRANTS.revoke_all();
    persist().await?;
    notify_approvals_app(&app);
    Ok(changed)
}

/// Take control (`reclaim: true`) or hand a tab back to agents (`false`).
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_agent_reclaim<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    browser_id: String,
    reclaim: bool,
) -> Result<(), IpcError> {
    desktop_only(&webview)?;
    ensure_loaded().await?;
    {
        let mut service = SERVICE.lock();
        if reclaim {
            service.state.reclaim(&browser_id);
        } else {
            service.state.resume(&browser_id);
        }
    }
    if reclaim {
        cleanup_tab_upload_staging(&browser_id);
    }
    Ok(())
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_agent_set_settings<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    settings: AgentSettings,
) -> Result<(), IpcError> {
    desktop_only(&webview)?;
    ensure_loaded().await?;
    SERVICE.lock().settings = settings;
    persist().await
}

/// Test seam: a fresh agent controller takes the tab's lease; refused once the user reclaimed it.
#[cfg(all(test, feature = "desktop"))]
pub(crate) fn lease_tab_for_test(browser_id: &str) -> Result<Option<u64>, AuthorityError> {
    let mut service = SERVICE.lock();
    service
        .state
        .lease_for_test(ControllerId::generate(), browser_id, Instant::now())?;
    Ok(service.state.lease_epoch(browser_id))
}

/// Test seam: the epoch of the agent lease currently held on a tab, if any.
#[cfg(all(test, feature = "desktop"))]
pub(crate) fn tab_lease_epoch_for_test(browser_id: &str) -> Option<u64> {
    SERVICE.lock().state.lease_epoch(browser_id)
}

/// Test seam: runs `f` on the process-wide registry (marked loaded, so a later admission
/// does not replace it with the empty test store).
#[cfg(test)]
pub(crate) fn with_state_for_test<T>(f: impl FnOnce(&mut AuthorityState) -> T) -> T {
    let mut service = SERVICE.lock();
    service.loaded = true;
    f(&mut service.state)
}

/// Test seam: runs `f` on the process-wide settings (marked loaded).
#[cfg(test)]
pub(crate) fn with_settings_for_test<T>(f: impl FnOnce(&mut AgentSettings) -> T) -> T {
    let mut service = SERVICE.lock();
    service.loaded = true;
    f(&mut service.settings)
}

/// F6 fail-closed guard for broker-originated fills: block when any controller holds eval on the
/// origin, because eval can read filled values back from page world. Terminal-agent fills have no
/// browser-agent controller identity, so the check is origin-wide and fail-closed on parse errors.
pub fn origin_has_eval_grant(origin: &str) -> bool {
    let service = SERVICE.lock();
    service.state.any_eval_grant_on_origin(origin)
}

/// Test seam: pairs a fresh controller with an interact grant on `https://fixture.test`,
/// admits a click on `browser_id` for it (taking the tab lease) and returns the fence the
/// admission captured.
#[cfg(all(
    test,
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub(crate) fn admitted_act_fence_for_test(browser_id: &str) -> (ControllerId, ActFence) {
    use crate::browser::model::{BrowserAutomationAction, BrowserAutomationRequest};
    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    with_state_for_test(|state| {
        let now = Instant::now();
        let id = ControllerId::generate();
        let pairing = state
            .request_pairing(id, "fence-test", SECRET, now)
            .expect("pairing request");
        state
            .resolve(pairing, ApprovalResolution::ApproveOnce, now)
            .expect("pairing approved");
        let grant = state
            .request_origin_grant(id, "https://fixture.test", &[GrantScope::Interact], now)
            .expect("grant request");
        state
            .resolve(grant, ApprovalResolution::ApproveOnce, now)
            .expect("grant approved");
        let principal = state.authenticate(&id.to_string(), SECRET).expect("paired");
        let request = BrowserCliRequest::Act {
            request: BrowserAutomationRequest {
                postcondition: None,
                browser_id: browser_id.into(),
                generation: 1,
                action: BrowserAutomationAction::Click {
                    reference: "d1.1".into(),
                },
            },
        };
        let classification = classify_cli(&request).expect("act classifies");
        let authorization = {
            let ctx = PolicyContext {
                controllers: &*state,
                platform: Platform::current(),
            };
            authorize(&Caller::Principal(principal.clone()), &classification, &ctx)
                .expect("act authorized")
        };
        let tab = TabFacts {
            browser_id,
            url: "https://fixture.test/form",
        };
        state
            .enforce(&principal, &authorization, Some(tab), now)
            .expect("act admitted");
        let fence = act_fence(state, &principal, &authorization, Some(browser_id))
            .expect("an act is fenced");
        (id, fence)
    })
}

/// Executes an admitted `browser read`: re-checks the admitted controller's read grant against
/// the tab's *live* URL (a navigation after admission must not carry the granted origin's grant
/// onto another page's content), then extracts the page content in the requested format.
/// Read holds no tab lease, so the controller comes from [`ADMITTED_CONTROLLER`], which every
/// admitted controller request runs inside; a desktop or token-only caller has none and was
/// admitted with full authority, as [`frame_origin_granted`] treats it.
#[cfg(feature = "desktop")]
pub async fn execute_read<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    format: Option<crate::ipc::browser_cli::BrowserReadFormat>,
    max_chars: Option<u32>,
) -> Result<crate::ipc::browser_cli::BrowserCliResponse, IpcError> {
    recheck_act(browser_id)?;
    let state = manager.get_state(browser_id)?;
    recheck_read_grant(&state.url)?;
    crate::ipc::browser_cli::browser_read_content(app, manager, browser_id, format, max_chars).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::download::DownloadStatus;
    use crate::browser::BrowserProfileId;

    /// Todo 68: the app chrome hears when the set of leased tabs changes (not on every renewal),
    /// and one wake-up is kept for the earliest lease expiry so a lapse is announced too.
    #[test]
    fn the_lease_watch_announces_changes_and_keeps_the_earliest_wake() {
        let mut watch = LeaseWatch::default();
        let a = ControllerId::generate();
        let now = Instant::now();
        let soon = now + Duration::from_secs(5);
        let later = now + Duration::from_secs(9);

        assert_eq!(
            watch.observe(vec![("b1".into(), a)], Some(later)),
            (true, Some(later))
        );
        // A renewal changes nothing the chrome shows and needs no second wake-up.
        assert_eq!(
            watch.observe(vec![("b1".into(), a)], Some(later)),
            (false, None)
        );
        // An earlier expiry gets its own wake-up.
        assert_eq!(
            watch.observe(vec![("b1".into(), a), ("b2".into(), a)], Some(soon)),
            (true, Some(soon))
        );
        watch.woke(soon);
        // The lapse: nothing leased any more, nothing to wake for.
        assert_eq!(watch.observe(Vec::new(), None), (true, None));
    }

    #[test]
    fn vault_never_uses_token_only_pairing_bypass() {
        let request = BrowserCliRequest::Vault {
            browser_id: "b1".into(),
            action: crate::ipc::browser_cli::BrowserVaultCliAction::ListForPage,
        };
        assert!(token_only_admission(
            &AgentSettings {
                require_pairing: false
            },
            &request
        )
        .is_none());
        assert!(token_only_admission(
            &AgentSettings {
                require_pairing: true
            },
            &request
        )
        .is_none());
    }

    #[test]
    fn explicit_tab_lease_admission_needs_no_grant_and_takes_no_lease() {
        let now = Instant::now();
        let (mut state, id) = granted_state(now);
        let principal = state.authenticate(&id.to_string(), SECRET).unwrap();
        for action in ["acquire", "release"] {
            let request = BrowserCliRequest::TabLease {
                browser_id: "granted".into(),
                action: action.into(),
                lease_epoch: None,
            };
            let classification = classify_cli(&request).expect("classified");
            assert_eq!(classification.tool, ToolId::TabLease);
            assert!(matches!(
                classification.target,
                Target::Browser(ref id) if id == "granted"
            ));
            let ctx = PolicyContext {
                controllers: &state,
                platform: Platform::current(),
            };
            // The lease op needs no origin grant and no admission-time lease: admission only
            // authenticates; `execute_tab_lease` makes the one claim or release.
            let authorization =
                authorize(&Caller::Principal(principal.clone()), &classification, &ctx)
                    .expect("authorized");
            assert!(authorization.obligations.is_empty(), "{action}");
            state
                .enforce(
                    &principal,
                    &authorization,
                    Some(TabFacts {
                        browser_id: "granted",
                        url: GRANTED,
                    }),
                    now,
                )
                .expect("admitted");
            assert_eq!(
                state.lease_epoch("granted"),
                None,
                "admission takes no lease"
            );
        }
    }

    /// The explicit release of a lease nobody holds is the typed stale-lease refusal, and a
    /// foreign holder answers the typed busy refusal: neither is turned into a success.
    #[test]
    fn explicit_lease_release_and_busy_claim_are_typed_refusals() {
        use crate::browser::agent::protocol::{BROWSER_DRIVER_BUSY, BROWSER_STALE_LEASE};
        // The lease registry is keyed by tab id only, so a tab id no other test uses keeps
        // this test independent of the shared authority state.
        const TAB: &str = "explicit-lease-typed-refusals";
        // Only a paired controller claims a lease, so both are paired first.
        let paired = || {
            with_state_for_test(|state| {
                let (id, now) = (ControllerId::generate(), Instant::now());
                let pairing = state.request_pairing(id, "qa", SECRET, now).unwrap();
                state
                    .resolve(pairing, ApprovalResolution::ApproveOnce, now)
                    .unwrap();
                id
            })
        };
        let (holder, other) = (paired(), paired());
        let lease = |controller: ControllerId, action: &str, epoch: Option<u64>| {
            ADMITTED_CONTROLLER.sync_scope(controller, || execute_tab_lease(TAB, action, epoch))
        };
        let refused = |result: Result<BrowserCliResponse, IpcError>, code: &str| {
            assert_eq!(
                result.expect_err("refused").code,
                IpcErrorCode::from_code_str(code)
            );
        };
        refused(lease(holder, "release", None), BROWSER_STALE_LEASE);
        let Ok(BrowserCliResponse::TabLeaseAcquired { lease_epoch, .. }) =
            lease(holder, "acquire", None)
        else {
            panic!("the first claim is granted");
        };
        refused(lease(other, "acquire", None), BROWSER_DRIVER_BUSY);
        refused(lease(other, "release", None), BROWSER_STALE_LEASE);
        assert!(matches!(
            lease(holder, "release", Some(lease_epoch)),
            Ok(BrowserCliResponse::TabLeaseReleased { .. })
        ));
        let stale = lease(holder, "release", Some(lease_epoch));
        refused(stale, BROWSER_STALE_LEASE);
    }

    #[test]
    fn request_help_needs_the_lease_for_a_controller_but_not_for_the_desktop_user() {
        let now = Instant::now();
        let (mut state, a) = granted_state(now);
        let b = ControllerId::generate();
        state.lease_for_test(a, "tab", now).unwrap();
        // Controller B does not hold the lease: refused, and A's lease survives.
        assert!(matches!(
            reclaim_for_help(&mut state, Some(b), "tab", now),
            Err(AuthorityError::Forbidden {
                tool: Some(ToolId::RequestHelp),
                ..
            })
        ));
        assert_eq!(
            state.lease_holder("tab", now).map(|(holder, _)| holder),
            Some(a)
        );
        // A controller with no lease at all is refused too.
        assert!(reclaim_for_help(&mut state, Some(a), "untouched", now).is_err());
        // The holder hands the tab back.
        assert_eq!(reclaim_for_help(&mut state, Some(a), "tab", now), Ok(()));
        assert_eq!(state.lease_holder("tab", now), None);
        // The desktop user (no controller) reclaims unconditionally.
        state.resume("tab");
        state.lease_for_test(a, "tab", now).unwrap();
        assert_eq!(reclaim_for_help(&mut state, None, "tab", now), Ok(()));
        assert_eq!(state.lease_holder("tab", now), None);
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn a_self_revoke_sweeps_the_staging_of_every_tab_it_held() {
        // `revoke` drops the leases, so the tab list has to be read *before* it or the staged
        // files stay on disk until the tab closes. This pins that ordering against the sweep.
        let now = Instant::now();
        let (mut state, a) = granted_state(now);
        let other = ControllerId::generate();
        state.lease_for_test(a, "tab-a", now).unwrap();
        state.lease_for_test(other, "tab-other", now).unwrap();
        for tab in ["tab-a", "tab-other"] {
            let dir = std::env::temp_dir().join(format!(
                "ferryx-revoke-staging-{}-{tab}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("upload");
            std::fs::write(&path, b"x").unwrap();
            crate::browser::agent::page::register_staged_for_test(tab, path, 1);
        }
        let leased = state.leased_tabs(&a);
        state.revoke(&a, now);
        for browser_id in &leased {
            crate::browser::agent::page::cleanup_upload_staging(browser_id);
        }
        assert_eq!(
            leased,
            vec!["tab-a".to_string()],
            "only the revoked controller's tabs"
        );
        assert_eq!(
            crate::browser::agent::page::staged_count_for_test("tab-a"),
            0
        );
        assert_eq!(
            crate::browser::agent::page::staged_count_for_test("tab-other"),
            1,
            "another controller's staging is untouched"
        );
        crate::browser::agent::page::cleanup_upload_staging("tab-other");
    }

    #[test]
    fn leased_tabs_lists_only_the_controllers_own_tabs() {
        let now = Instant::now();
        let (mut state, a) = granted_state(now);
        let b = ControllerId::generate();
        state.lease_for_test(a, "t1", now).unwrap();
        state.lease_for_test(b, "t2", now).unwrap();
        assert_eq!(state.leased_tabs(&a), vec!["t1".to_string()]);
        state.revoke(&a, now);
        assert!(state.leased_tabs(&a).is_empty());
    }

    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    const GRANTED: &str = "https://granted.test/page";

    /// A registry with one paired controller holding a read grant on `GRANTED`'s origin.
    fn granted_state(now: Instant) -> (AuthorityState, ControllerId) {
        let mut state = AuthorityState::default();
        let id = ControllerId::generate();
        let pairing = state.request_pairing(id, "qa", SECRET, now).unwrap();
        state
            .resolve(pairing, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        let grant = state
            .request_origin_grant(id, GRANTED, &[GrantScope::Read], now)
            .unwrap();
        state
            .resolve(grant, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        (state, id)
    }

    /// An answer to an approval that expired (its requester exited and never waited) is the
    /// typed `BROWSER_APPROVAL_CLOSED`, so the card closes instead of showing an error and
    /// staying (todo 58), and the approvals event is sent again once the lifetime has passed.
    #[test]
    fn answering_an_expired_approval_is_the_typed_closed_refusal() {
        let now = Instant::now();
        let (mut state, id) = granted_state(now);
        let approval = state
            .request_origin_grant(id, "https://other.test", &[GrantScope::Read], now)
            .unwrap();
        let later = now + PAIRING_APPROVAL_TTL;
        assert!(
            state.pending_approvals(later).is_empty(),
            "expired, so no card"
        );
        for resolution in [ApprovalResolution::Deny, ApprovalResolution::ApproveOnce] {
            let error = state.resolve(approval, resolution, later).unwrap_err();
            assert_eq!(
                error.code(),
                super::super::protocol::BROWSER_APPROVAL_CLOSED
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_approvals_event_is_sent_again_once_a_request_has_expired() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fired = Arc::new(AtomicBool::new(false));
        let flag = fired.clone();
        let notice = tokio::spawn(after_approval_lifetime(move || {
            flag.store(true, Ordering::SeqCst)
        }));
        // Let the notice start its timer before the clock moves.
        tokio::task::yield_now().await;
        tokio::time::advance(PAIRING_APPROVAL_TTL - Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert!(
            !fired.load(Ordering::SeqCst),
            "not before the lifetime ends"
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        notice.await.unwrap();
        assert!(fired.load(Ordering::SeqCst));
    }

    /// The capability a tab refused before doing anything is given back (todo 57: the approval
    /// card hid the tab, and the screenshot right after Approve was refused `tab_hidden`); an
    /// answer that may have had an effect, or a success, keeps it spent.
    #[test]
    fn a_capability_comes_back_only_from_a_refusal_that_committed_nothing() {
        let now = Instant::now();
        let (mut state, id) = granted_state(now);
        let principal = state.authenticate(&id.to_string(), SECRET).unwrap();
        const PATH: &str = "/tmp/settle-capability.png";
        let request = BrowserCliRequest::Screenshot {
            browser_id: "granted".into(),
            out_path: PATH.into(),
        };
        let classification = classify_cli(&request).expect("screenshot classifies");
        let authorization = {
            let ctx = PolicyContext {
                controllers: &state,
                platform: Platform::MacOs,
            };
            authorize(&Caller::Principal(principal.clone()), &classification, &ctx)
                .expect("authorized")
        };
        let admit = |state: &mut AuthorityState| {
            state.enforce(
                &principal,
                &authorization,
                Some(TabFacts {
                    browser_id: "granted",
                    url: GRANTED,
                }),
                now,
            )
        };
        let approve = |state: &mut AuthorityState| {
            let approval = state
                .request_capability(id, ToolId::Screenshot, Some(PATH), now)
                .unwrap();
            state
                .resolve(approval, ApprovalResolution::ApproveOnce, now)
                .unwrap();
        };
        let refusal = |reason: &str| BrowserCliResponse::Error {
            code: "UNSUPPORTED".into(),
            message: String::new(),
            details: Some(serde_json::json!({ "reason": reason })),
        };

        approve(&mut state);
        let spent = admit(&mut state).unwrap().expect("the approval is spent");
        settle_spent(&mut state, spent, &refusal("tab_hidden"));
        let spent = admit(&mut state)
            .expect("a tab_hidden refusal gives the approval back")
            .expect("spent again");
        settle_spent(&mut state, spent, &refusal("input_unconfirmed"));
        assert!(
            admit(&mut state).is_err(),
            "an input that may have landed keeps the approval spent"
        );

        approve(&mut state);
        let spent = admit(&mut state).unwrap().expect("spent");
        settle_spent(
            &mut state,
            spent,
            &BrowserCliResponse::ScreenshotSaved { path: PATH.into() },
        );
        assert!(admit(&mut state).is_err(), "a success keeps it spent");

        approve(&mut state);
        let spent = admit(&mut state).unwrap().expect("spent");
        let forbidden = BrowserCliResponse::Error {
            code: "BROWSER_FORBIDDEN".into(),
            message: String::new(),
            details: Some(serde_json::json!({ "reason": "tab_hidden" })),
        };
        settle_spent(&mut state, spent, &forbidden);
        assert!(
            admit(&mut state).is_err(),
            "only an UNSUPPORTED automation limit is a refusal before any effect"
        );
    }

    fn summary(browser_id: &str, url: &str) -> BrowserSessionSummary {
        BrowserSessionSummary {
            browser_id: browser_id.into(),
            webview_label: format!("browser-{browser_id}"),
            workspace_id: None,
            profile_id: BrowserProfileId::Default,
            url: url.into(),
            title: None,
            visible: true,
            engine: crate::browser::model::BrowserEngine::System,
            zoom_factor: 1.0,
            suspended: false,
        }
    }

    fn download(id: &str, browser_id: Option<&str>) -> DownloadRecord {
        DownloadRecord {
            id: id.into(),
            url: "https://granted.test/f.zip".into(),
            file_path: "/tmp/f.zip".into(),
            status: DownloadStatus::InProgress,
            total_bytes: None,
            received_bytes: 0,
            error: None,
            created_at_ms: 0,
            updated_at_ms: 0,
            can_cancel: true,
            can_pause: false,
            failure: None,
            browser_id: browser_id.map(str::to_string),
        }
    }

    /// Open tabs: `granted` on the granted origin, `other` elsewhere.
    fn tab_url(browser_id: &str) -> Option<String> {
        match browser_id {
            "granted" => Some(GRANTED.into()),
            "other" => Some("https://other.test/".into()),
            _ => None,
        }
    }

    #[test]
    fn identify_shows_only_a_tab_the_controller_may_list() {
        let (state, id) = granted_state(Instant::now());
        let granted = summary("granted", GRANTED);
        assert_eq!(
            visible_identified(&state, &id, Some(granted.clone())),
            Some(granted)
        );
        assert_eq!(
            visible_identified(&state, &id, Some(summary("other", "https://other.test/"))),
            None
        );
        assert_eq!(visible_identified(&state, &id, None), None);
    }

    #[test]
    fn downloads_are_limited_to_open_tabs_the_controller_may_list() {
        let (state, id) = granted_state(Instant::now());
        let downloads = vec![
            download("d-granted", Some("granted")),
            download("d-other", Some("other")),
            download("d-closed", Some("closed")),
            download("d-unowned", None),
        ];
        let visible = visible_downloads(&state, &id, downloads, tab_url);
        assert_eq!(
            visible
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>(),
            ["d-granted"]
        );
    }

    #[test]
    fn a_controller_cancels_only_a_download_it_may_see() {
        let (state, id) = granted_state(Instant::now());
        assert!(
            may_cancel_download(&state, &id, Some(&download("d1", Some("granted"))), tab_url)
                .is_ok()
        );
        for record in [
            Some(download("d2", Some("other"))),
            Some(download("d3", None)),
            None,
        ] {
            let error = may_cancel_download(&state, &id, record.as_ref(), tab_url).unwrap_err();
            assert_eq!(
                error.code(),
                super::super::protocol::BROWSER_FORBIDDEN,
                "{record:?}"
            );
        }
    }

    #[test]
    fn a_tab_close_by_index_is_rewritten_to_the_tab_admission_resolved() {
        let by_index = BrowserCliRequest::TabClose {
            browser_id: None,
            index: Some(2),
        };
        assert_eq!(
            with_resolved_tab(by_index.clone(), Some("b2".into())),
            BrowserCliRequest::TabClose {
                browser_id: Some("b2".into()),
                index: None
            }
        );
        // Out of range at admission: the dispatcher reports it.
        assert_eq!(with_resolved_tab(by_index.clone(), None), by_index);
        let by_id = BrowserCliRequest::TabClose {
            browser_id: Some("b1".into()),
            index: None,
        };
        assert_eq!(with_resolved_tab(by_id.clone(), Some("b2".into())), by_id);
    }

    #[test]
    fn a_fence_holds_only_while_the_session_and_lease_are_unchanged() {
        use crate::browser::model::{BrowserAutomationAction, BrowserAutomationRequest};
        let now = Instant::now();
        let (mut state, id) = granted_state(now);
        let grant = state
            .request_origin_grant(id, GRANTED, &[GrantScope::Interact], now)
            .unwrap();
        state
            .resolve(grant, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        let principal = state.authenticate(&id.to_string(), SECRET).unwrap();
        let request = BrowserCliRequest::Act {
            request: BrowserAutomationRequest {
                postcondition: None,
                browser_id: "granted".into(),
                generation: 1,
                action: BrowserAutomationAction::Click {
                    reference: "d1.1".into(),
                },
            },
        };
        let classification = classify_cli(&request).unwrap();
        let authorization = {
            let ctx = PolicyContext {
                controllers: &state,
                platform: Platform::current(),
            };
            authorize(&Caller::Principal(principal.clone()), &classification, &ctx).unwrap()
        };
        state
            .enforce(
                &principal,
                &authorization,
                Some(TabFacts {
                    browser_id: "granted",
                    url: GRANTED,
                }),
                now,
            )
            .unwrap();
        let fence = act_fence(&state, &principal, &authorization, Some("granted")).unwrap();
        assert_eq!(check_fence(&state, &fence, "granted", now), Ok(()));
        // The lease is per tab.
        assert_eq!(
            check_fence(&state, &fence, "other", now)
                .unwrap_err()
                .code(),
            super::super::protocol::BROWSER_FORBIDDEN
        );
        // The user reclaimed the tab.
        state.reclaim("granted");
        assert_eq!(
            check_fence(&state, &fence, "granted", now)
                .unwrap_err()
                .code(),
            super::super::protocol::BROWSER_FORBIDDEN
        );
        // The controller was revoked.
        state.revoke(&id, now);
        assert_eq!(
            check_fence(&state, &fence, "granted", now)
                .unwrap_err()
                .code(),
            super::super::protocol::BROWSER_CONTROLLER_REVOKED
        );
        // Read-only tools take no lease and get no fence.
        let snapshot = classify_cli(&BrowserCliRequest::Snapshot {
            browser_id: "granted".into(),
        })
        .unwrap();
        let (state, id) = granted_state(now);
        let principal = state.authenticate(&id.to_string(), SECRET).unwrap();
        let ctx = PolicyContext {
            controllers: &state,
            platform: Platform::current(),
        };
        let read = authorize(&Caller::Principal(principal.clone()), &snapshot, &ctx).unwrap();
        assert_eq!(act_fence(&state, &principal, &read, Some("granted")), None);
    }

    #[test]
    fn recheck_without_a_fence_passes() {
        assert_eq!(recheck_act("recheck-unfenced-tab"), Ok(()));
    }

    #[test]
    fn a_corrupt_registry_is_moved_aside_and_the_registry_starts_empty() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("agent-authority.json");
        assert_eq!(
            load_registry_file(&path).unwrap().registry,
            PersistedRegistry::default()
        );
        std::fs::write(&path, b"{not json").unwrap();
        let file = load_registry_file(&path).unwrap();
        assert_eq!(file.registry, PersistedRegistry::default());
        assert!(file.settings.require_pairing);
        assert!(!path.exists());
        let kept: Vec<_> = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|kept| {
                kept.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("agent-authority.json.corrupt-")
            })
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read(&kept[0]).unwrap(), b"{not json");
    }

    #[test]
    fn an_older_registry_snapshot_never_replaces_a_newer_one() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("browser").join("agent-authority.json");
        let lock = AuthorityFileLock::try_acquire(&path)
            .unwrap()
            .expect("lock free");
        let written = parking_lot::Mutex::new(0);
        let newer = PersistedFile {
            settings: AgentSettings {
                require_pairing: false,
            },
            ..PersistedFile::default()
        };
        let older = PersistedFile {
            settings: AgentSettings {
                require_pairing: true,
            },
            ..PersistedFile::default()
        };
        write_registry_file(&lock, 2, &written, &newer).unwrap();
        write_registry_file(&lock, 1, &written, &older).unwrap();
        let on_disk = load_registry_file(&path).unwrap();
        assert!(
            !on_disk.settings.require_pairing,
            "snapshot 2 stays on disk"
        );
        assert_eq!(*written.lock(), 2);
        write_registry_file(&lock, 3, &written, &older).unwrap();
        assert!(load_registry_file(&path).unwrap().settings.require_pairing);
    }

    #[test]
    fn authority_file_lock_hands_over_between_daemon_and_desktop_preserving_controllers_and_grants()
    {
        let temp = tempfile::tempdir().unwrap();
        let now = Instant::now();

        // 1. Daemon starts alone and acquires single-writer authority.
        let mut daemon = AuthorityOwner::new(temp.path());
        assert!(daemon.try_acquire_and_load().unwrap());
        assert!(daemon.holds_lock());
        assert!(daemon.lock_path().exists());

        // Daemon pairs controller A with a persistent read grant.
        let controller_a = ControllerId::generate();
        let pairing_a = daemon
            .state_mut()
            .unwrap()
            .request_pairing(controller_a, "daemon-agent", SECRET, now)
            .unwrap();
        daemon
            .state_mut()
            .unwrap()
            .resolve(pairing_a, ApprovalResolution::ApprovePersistent, now)
            .unwrap();
        let grant_a = daemon
            .state_mut()
            .unwrap()
            .request_origin_grant(controller_a, GRANTED, &[GrantScope::Read], now)
            .unwrap();
        daemon
            .state_mut()
            .unwrap()
            .resolve(grant_a, ApprovalResolution::ApprovePersistent, now)
            .unwrap();
        daemon.flush().unwrap();

        // 2. While daemon holds the lock, desktop cannot steal write authority.
        let mut desktop = AuthorityOwner::new(temp.path());
        assert!(!desktop.try_acquire_and_load().unwrap());
        assert!(!desktop.holds_lock());
        assert_eq!(
            desktop.state_mut().unwrap_err().code,
            IpcErrorCode::WriterAlreadyActive
        );
        assert_eq!(
            desktop.flush().unwrap_err().code,
            IpcErrorCode::WriterAlreadyActive
        );

        // 3. Desktop attaches: daemon flushes and hands over the file lock.
        daemon.release_for_handover().unwrap();
        assert!(!daemon.holds_lock());

        assert!(desktop.try_acquire_and_load().unwrap());
        assert!(desktop.holds_lock());
        assert!(
            desktop
                .state()
                .authenticate(&controller_a.to_string(), SECRET)
                .is_ok(),
            "desktop sees daemon's paired controller"
        );
        assert!(desktop
            .state()
            .has_grant(&controller_a, GRANTED, GrantScope::Read));

        // Desktop pairs controller B with a persistent interact grant and updates settings.
        let controller_b = ControllerId::generate();
        let pairing_b = desktop
            .state_mut()
            .unwrap()
            .request_pairing(controller_b, "desktop-agent", SECRET, now)
            .unwrap();
        desktop
            .state_mut()
            .unwrap()
            .resolve(pairing_b, ApprovalResolution::ApprovePersistent, now)
            .unwrap();
        let grant_b = desktop
            .state_mut()
            .unwrap()
            .request_origin_grant(
                controller_b,
                "https://desktop.test",
                &[GrantScope::Read, GrantScope::Interact],
                now,
            )
            .unwrap();
        desktop
            .state_mut()
            .unwrap()
            .resolve(grant_b, ApprovalResolution::ApprovePersistent, now)
            .unwrap();
        desktop.flush().unwrap();

        // 4. Desktop detaches: releases lock; daemon reacquires and reloads both controllers.
        desktop.release_for_handover().unwrap();
        assert!(!desktop.holds_lock());

        assert!(daemon.try_acquire_and_load().unwrap());
        assert!(daemon.holds_lock());
        assert!(daemon
            .state()
            .authenticate(&controller_a.to_string(), SECRET)
            .is_ok());
        assert!(daemon
            .state()
            .authenticate(&controller_b.to_string(), SECRET)
            .is_ok());
        assert!(daemon
            .state()
            .has_grant(&controller_a, GRANTED, GrantScope::Read));
        assert!(daemon.state().has_grant(
            &controller_b,
            "https://desktop.test/app",
            GrantScope::Interact
        ));
    }

    #[test]
    fn pairing_is_required_by_default_and_for_files_written_before_the_setting() {
        assert!(AgentSettings::default().require_pairing);
        let old: PersistedFile = serde_json::from_str("{}").expect("empty file");
        assert!(old.settings.require_pairing);
        let old: PersistedFile = serde_json::from_str(r#"{"settings":{}}"#).expect("no field");
        assert!(old.settings.require_pairing);
        let off: PersistedFile =
            serde_json::from_str(r#"{"settings":{"requirePairing":false}}"#).expect("off");
        assert!(!off.settings.require_pairing);
    }

    #[test]
    fn token_only_requests_go_to_the_policy_while_pairing_is_required() {
        let on = AgentSettings {
            require_pairing: true,
        };
        assert!(token_only_admission(&on, &BrowserCliRequest::List).is_none());
        let attach = BrowserCliRequest::RemoteAttach {
            protocol_version: None,
        };
        assert!(matches!(
            token_only_admission(&on, &attach),
            Some(Admission::Allowed(Admitted {
                listing: None,
                fence: None,
                resolved_tab: None,
                controller: None,
                spent: None,
            }))
        ));
        let off = AgentSettings {
            require_pairing: false,
        };
        assert!(matches!(
            token_only_admission(&off, &BrowserCliRequest::List),
            Some(Admission::Allowed(Admitted {
                listing: None,
                fence: None,
                resolved_tab: None,
                controller: None,
                spent: None,
            }))
        ));
    }

    #[test]
    fn a_token_only_list_is_refused_with_pairing_required() {
        let classification = classify_cli(&BrowserCliRequest::List).expect("list classifies");
        let state = AuthorityState::default();
        let ctx = PolicyContext {
            controllers: &state,
            platform: Platform::current(),
        };
        let error = authorize(&Caller::TransportOnly, &classification, &ctx).expect_err("refused");
        assert_eq!(
            error.code(),
            super::super::protocol::BROWSER_CONTROLLER_PAIRING_REQUIRED
        );
        assert!(error
            .to_string()
            .contains("ferryx browser controllers pair"));
    }

    // T6 grant-surface contract for eval and read. A local CLI caller never reaches
    // eval/read unconditionally: `admit_cli` classifies, `authorize` attaches an
    // OriginGrant obligation scoped by the tool's catalog spec, and `enforce` refuses with
    // the typed BROWSER_FORBIDDEN error when the controller holds no grant for the tab's
    // origin. A granted caller is admitted. A read request additionally rechecks the grant
    // against the tab's *live* URL before the content is extracted, so a navigation after
    // admission cannot smuggle a granted origin's grant onto another page's content.
    mod eval_read_grant_surface {
        use super::*;
        use crate::browser::agent::authority::TabFacts;
        use crate::browser::agent::BROWSER_FORBIDDEN;

        const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
        const ORIGIN: &str = "https://example.test";
        const PAGE: &str = "https://example.test/article";
        const OTHER_PAGE: &str = "https://other.test/article";

        fn paired(state: &mut AuthorityState, now: Instant) -> Principal {
            let id = ControllerId::generate();
            let approval = state.request_pairing(id, "qa-t6", SECRET, now).unwrap();
            state
                .resolve(approval, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            state.authenticate(&id.to_string(), SECRET).unwrap()
        }

        fn grant(
            state: &mut AuthorityState,
            principal: &Principal,
            scopes: &[GrantScope],
            now: Instant,
        ) {
            let Principal::LocalController { id, .. } = principal else {
                panic!("test pairs a local controller");
            };
            let approval = state
                .request_origin_grant(*id, ORIGIN, scopes, now)
                .unwrap();
            state
                .resolve(approval, ApprovalResolution::ApproveOnce, now)
                .unwrap();
        }

        fn admit_request(
            state: &mut AuthorityState,
            principal: &Principal,
            request: &BrowserCliRequest,
            url: &str,
            now: Instant,
        ) -> Result<(), AuthorityError> {
            let classification = classify_cli(request)?;
            let authorization = {
                let ctx = PolicyContext {
                    controllers: &*state,
                    platform: Platform::current(),
                };
                authorize(&Caller::Principal(principal.clone()), &classification, &ctx)?
            };
            state
                .enforce(
                    principal,
                    &authorization,
                    Some(TabFacts {
                        browser_id: "b1",
                        url,
                    }),
                    now,
                )
                .map(|_| ())
        }

        fn eval_request() -> BrowserCliRequest {
            BrowserCliRequest::Eval {
                browser_id: "b1".into(),
                script: "document.title".into(),
            }
        }

        fn read_request() -> BrowserCliRequest {
            BrowserCliRequest::Read {
                browser_id: "b1".into(),
                format: Some(crate::ipc::browser_cli::BrowserReadFormat::Markdown),
                max_chars: Some(1_000),
            }
        }

        fn admit_request_tokenless(request: &BrowserCliRequest) -> Result<(), AuthorityError> {
            let classification = classify_cli(request)?;
            let state = AuthorityState::default();
            let ctx = PolicyContext {
                controllers: &state,
                platform: Platform::current(),
            };
            authorize(&Caller::TransportOnly, &classification, &ctx).map(|_| ())
        }

        #[test]
        fn eval_is_admitted_with_an_eval_grant_and_refused_without_one() {
            let now = Instant::now();
            let mut state = AuthorityState::default();
            let principal = paired(&mut state, now);
            // No grant: refused with the typed grant error, never a hang.
            let error = admit_request(&mut state, &principal, &eval_request(), PAGE, now)
                .expect_err("eval without a grant is refused");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
            assert!(error.to_string().contains("no grant for this tab's origin"));
            // A read or interact grant is not an eval grant: still refused.
            grant(
                &mut state,
                &principal,
                &[GrantScope::Read, GrantScope::Interact],
                now,
            );
            let error = admit_request(&mut state, &principal, &eval_request(), PAGE, now)
                .expect_err("eval needs the eval scope");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
            // Eval grant on the origin: admitted.
            grant(&mut state, &principal, &[GrantScope::Eval], now);
            admit_request(&mut state, &principal, &eval_request(), PAGE, now)
                .expect("eval with an eval grant is admitted");
        }

        #[test]
        fn read_is_admitted_with_a_read_grant_and_refused_without_one() {
            let now = Instant::now();
            let mut state = AuthorityState::default();
            let principal = paired(&mut state, now);
            // No grant: the same typed refusal eval gets.
            let error = admit_request(&mut state, &principal, &read_request(), PAGE, now)
                .expect_err("read without a grant is refused");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
            // A read grant on a different origin does not cover this tab.
            let error = admit_request(&mut state, &principal, &read_request(), OTHER_PAGE, now)
                .expect_err("read on an ungranted origin is refused");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
            grant(&mut state, &principal, &[GrantScope::Read], now);
            admit_request(&mut state, &principal, &read_request(), PAGE, now)
                .expect("read with a read grant is admitted");
            // An eval grant alone does not open read (the scopes are distinct).
            let mut state = AuthorityState::default();
            let principal = paired(&mut state, now);
            grant(&mut state, &principal, &[GrantScope::Eval], now);
            let error = admit_request(&mut state, &principal, &read_request(), PAGE, now)
                .expect_err("an eval grant does not cover read");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
            // And a caller without the transport token's pairing (token-only admission off)
            // never reaches eval or read at all.
            for request in [eval_request(), read_request()] {
                let error = admit_request_tokenless(&request).expect_err("pairing required");
                assert_eq!(
                    error.code(),
                    super::super::super::protocol::BROWSER_CONTROLLER_PAIRING_REQUIRED
                );
            }
        }

        #[test]
        fn read_rechecks_the_grant_against_the_tab_live_url() {
            let now = Instant::now();
            let mut state = AuthorityState::default();
            let principal = paired(&mut state, now);
            grant(&mut state, &principal, &[GrantScope::Read], now);
            // Admitted on the granted origin, then the tab navigated elsewhere before the
            // extraction ran: the fence-time recheck must refuse rather than return the new
            // page's content.
            admit_request(&mut state, &principal, &read_request(), PAGE, now)
                .expect("admitted on the granted origin");
            let error = admit_request(&mut state, &principal, &read_request(), OTHER_PAGE, now)
                .expect_err("a post-admission navigation to another origin is refused");
            assert_eq!(error.code(), BROWSER_FORBIDDEN);
        }
    }
}
