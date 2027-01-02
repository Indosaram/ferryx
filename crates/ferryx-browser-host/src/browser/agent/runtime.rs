//! Tauri-free process-wide automation authority runtime: the single `AuthorityState`
//! registry, persistence, task-local act fences (`ACT_FENCE` / `ADMITTED_CONTROLLER`),
//! embedded-frame grant checks (`frame_origin_granted`), and the post-approval reshow grace
//! (`APPROVAL_RESHOW_GRACE`).
//!
//! Shared directly between `ferryx-browser-host`'s CEF/CDP backends and `ferryx`'s desktop
//! `agent::service` so both inspect and mutate the exact same process-wide registry.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use std::collections::HashMap;

use super::authority::{
    AuthorityState, ControllerSummary, PersistedRegistry, SpentCapability, TabFacts,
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
use crate::browser::{BrowserError, BrowserSessionSummary};
use crate::browser_cli::{BrowserCliRequest, BrowserCliResponse, ControllerAuth};

/// One resolved end of a drag: an observed element (with the fingerprint its observe recorded,
/// a frame-qualified ref included) or a viewport point in CSS pixels.
#[derive(Debug, Clone, PartialEq)]
pub enum DragEnd {
    Element { reference: String, expect: String },
    Point { x: f64, y: f64 },
}

/// A device emulation for `browser.viewport.set`.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewportOverride {
    pub width: u32,
    pub height: u32,
    /// `None` keeps the display's pixel ratio.
    pub device_scale_factor: Option<f64>,
    pub mobile: bool,
    pub touch: bool,
    pub user_agent: Option<String>,
}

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
pub struct PersistedFile {
    #[serde(default)]
    pub settings: AgentSettings,
    #[serde(default)]
    pub registry: PersistedRegistry,
}

pub struct Service {
    pub state: AuthorityState,
    pub settings: AgentSettings,
    pub loaded: bool,
    /// Sequence number of the last registry snapshot taken; assigned under this lock so the
    /// writer can drop a snapshot older than one already on disk.
    pub next_persist_seq: u64,
}

pub static SERVICE: LazyLock<parking_lot::Mutex<Service>> = LazyLock::new(|| {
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

/// Wakes requesters waiting on an approval outcome.
pub static RESOLVED: LazyLock<Arc<Notify>> = LazyLock::new(|| Arc::new(Notify::new()));

/// `<data>/browser/agent-authority.json`; `FERRYX_DATA_DIR` keeps tests and QA isolated.
#[cfg(not(any(test, feature = "test-support")))]
fn store_path() -> Option<PathBuf> {
    ferryx_foundation::worktree_naming::data_dir_with_env(|key| std::env::var_os(key))
        .map(|dir| dir.join("browser").join("agent-authority.json"))
}

/// Unit tests never read or write the user's registry.
#[cfg(any(test, feature = "test-support"))]
fn store_path() -> Option<PathBuf> {
    None
}

/// The registry's starting settings. Unit tests of other IPC paths send token-only requests
/// and share this process-wide registry, so they start with pairing off; the admission rule
/// itself is tested through `token_only_admission`.
fn initial_settings() -> AgentSettings {
    if cfg!(any(test, feature = "test-support")) {
        AgentSettings {
            require_pairing: false,
        }
    } else {
        AgentSettings::default()
    }
}

pub async fn ensure_loaded() -> Result<(), IpcError> {
    ensure_loaded_at(store_path()).await
}

/// Reads the registry file. A file that does not parse is kept aside as
/// `<name>.corrupt-<unix millis>` (never silently overwritten) and the registry starts empty.
pub fn load_registry_file(path: &Path) -> Result<PersistedFile, IpcError> {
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
/// holding `<data>/browser/agent-authority.lock` so desktop and daemon never clobber each other.
pub async fn persist() -> Result<(), IpcError> {
    persist_at(store_path()).await
}

/// Writes snapshot `seq` unless a newer one is already on disk. `written` is held across the
/// write and the rename, so concurrent writers land in sequence order and a stale snapshot
/// (taken before a revocation) never replaces a newer one.
pub fn write_registry_file(
    path: &Path,
    seq: u64,
    written: &parking_lot::Mutex<u64>,
    file: &PersistedFile,
) -> Result<(), IpcError> {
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

/// Runs `f` on the registry under its lock.
pub fn with_state<T>(f: impl FnOnce(&mut AuthorityState) -> T) -> T {
    f(&mut SERVICE.lock().state)
}

/// The controller session and tab lease an act was admitted under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActFence {
    pub controller: ControllerId,
    pub session_epoch: SessionEpoch,
    pub lease_epoch: u64,
}

tokio::task_local! {
    /// Set while an admitted controller request runs, so every input it dispatches is
    /// rechecked against the authority it was admitted under.
    pub static ACT_FENCE: ActFence;
}

tokio::task_local! {
    /// The paired local controller an admitted request runs for.
    pub static ADMITTED_CONTROLLER: ControllerId;
}

tokio::task_local! {
    /// True while executing a request forwarded from a remote machine over `/api/v1/browser/agent`
    /// or `DaemonAgentForward`. Remote requests never fall back to the shared `"local"` secret
    /// store namespace.
    pub static REMOTE_FORWARDED_REQUEST: bool;
}

/// True when running inside a remote-forwarded browser agent execution scope.
pub fn is_remote_forwarded() -> bool {
    REMOTE_FORWARDED_REQUEST.try_with(|v| *v).unwrap_or(false)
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

tokio::task_local! {
    /// Maps an engine-internal tab id back to the registry `browser_id` holding its tab lease.
    pub static ENGINE_TAB_LEASE_ALIAS: (String, String);
}

/// Rechecks, just before an act's side effect, that the controller it was admitted for is
/// still paired in the same session and still holds the same tab lease. Desktop and
/// token-only callers run without a fence and pass.
pub fn recheck_act(browser_id: &str) -> Result<(), BrowserError> {
    let Ok(fence) = ACT_FENCE.try_with(|fence| *fence) else {
        return Ok(());
    };
    let effective = ENGINE_TAB_LEASE_ALIAS
        .try_with(|(engine_id, lease_id)| {
            if engine_id == browser_id {
                lease_id.clone()
            } else {
                browser_id.to_owned()
            }
        })
        .unwrap_or_else(|_| browser_id.to_owned());
    let service = SERVICE.lock();
    check_fence(&service.state, &fence, &effective, Instant::now()).map_err(BrowserError::Authority)
}

pub fn check_fence(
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

pub fn act_fence(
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

/// How long after the desktop user answers an approval an act still waits for a tab to come
/// back on screen. The approval card hides the engine tabs while it is up (a native view would
/// paint over it), and the requester hears the answer before the closing card has shown them
/// again, so the act right after Approve found its visible tab hidden (F3 r2, todo 69).
pub const APPROVAL_RESHOW_GRACE: Duration = Duration::from_secs(2);

/// When the desktop user last answered an approval.
static LAST_ANSWERED: LazyLock<parking_lot::Mutex<Option<Instant>>> =
    LazyLock::new(|| parking_lot::Mutex::new(None));

pub fn note_approval_answered(at: Instant) {
    *LAST_ANSWERED.lock() = Some(at);
}

/// What is left of [`APPROVAL_RESHOW_GRACE`] at `now`, if an approval was answered that recently.
pub fn approval_reshow_left(now: Instant) -> Option<Duration> {
    let answered = (*LAST_ANSWERED.lock())?;
    APPROVAL_RESHOW_GRACE
        .checked_sub(now.saturating_duration_since(answered))
        .filter(|left| !left.is_zero())
}

/// F6 fail-closed guard for broker-originated fills: block when any controller holds eval on the
/// origin, because eval can read filled values back from page world. Terminal-agent fills have no
/// browser-agent controller identity, so the check is origin-wide and fail-closed on parse errors.
pub fn origin_has_eval_grant(origin: &str) -> bool {
    let service = SERVICE.lock();
    service.state.any_eval_grant_on_origin(origin)
}

/// Emitted to the app chrome whenever the pending approval list changes.
pub const BROWSER_AGENT_APPROVALS_EVENT: &str = "browser_agent_approvals_changed";

/// Process-wide vault credential fill grant registry shared by desktop and headless hosts.
pub static CREDENTIAL_GRANTS: LazyLock<ferryx_browser::browser::vault::grants::CredentialGrants> =
    LazyLock::new(Default::default);

/// The browser data directory for production runs. Unit tests return `None` unless
/// `FERRYX_DATA_DIR` is explicitly set, so tests never touch the developer's registry.
pub fn production_data_dir() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    {
        std::env::var_os("FERRYX_DATA_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        ferryx_foundation::worktree_naming::data_dir_with_env(|key| std::env::var_os(key))
    }
}

/// Canonical path to `<data>/browser/agent-authority.json`.
#[must_use]
pub fn authority_store_path(data_dir: &Path) -> PathBuf {
    data_dir.join("browser").join("agent-authority.json")
}

pub fn authority_lock_path(store_path: &Path) -> PathBuf {
    store_path.with_file_name(match store_path.file_name().and_then(|n| n.to_str()) {
        Some(name) => format!("{name}.lock"),
        None => "agent-authority.json.lock".to_string(),
    })
}

#[derive(Debug)]
pub struct AuthorityFileLock {
    store_path: PathBuf,
    _file: std::fs::File,
}

impl AuthorityFileLock {
    pub fn store_path(&self) -> &Path {
        &self.store_path
    }

    pub fn try_acquire(store_path: &Path) -> Result<Option<Self>, IpcError> {
        let lock_path = authority_lock_path(store_path);
        let io = |e: std::io::Error| IpcError::new(IpcErrorCode::IoError, e.to_string());
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&lock_path)
                .map_err(io)?
        };
        #[cfg(not(unix))]
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(io)?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.raw_os_error() == Some(libc::EWOULDBLOCK)
                    || err.raw_os_error() == Some(libc::EAGAIN)
                {
                    return Ok(None);
                }
                return Err(io(err));
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
            use windows_sys::Win32::Storage::FileSystem::{
                LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
            };
            let mut overlapped: windows_sys::Win32::System::IO::OVERLAPPED =
                unsafe { std::mem::zeroed() };
            let ok = unsafe {
                LockFileEx(
                    file.as_raw_handle() as HANDLE,
                    LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    0,
                    1,
                    0,
                    &mut overlapped,
                )
            };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
                    return Ok(None);
                }
                return Err(io(err));
            }
        }
        Ok(Some(Self {
            store_path: store_path.to_path_buf(),
            _file: file,
        }))
    }
}

/// Single-writer OS advisory file lock guarding `<data>/browser/agent-authority.json`.
static AUTHORITY_LOCK: LazyLock<parking_lot::Mutex<Option<AuthorityFileLock>>> =
    LazyLock::new(|| parking_lot::Mutex::new(None));
/// Default bounded wait when reacquiring the authority file lock during desktop/daemon handover.
pub const AUTHORITY_HANDOVER_TIMEOUT: Duration = Duration::from_secs(3);

fn spawn_host_task(future: impl std::future::Future<Output = ()> + Send + 'static) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(ferryx_foundation::task::boxed(future));
    }
}

static UPLOAD_CLEANUP_HOOK: parking_lot::Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>> =
    parking_lot::Mutex::new(None);

pub fn set_upload_cleanup_hook(hook: Arc<dyn Fn(&str) + Send + Sync>) {
    *UPLOAD_CLEANUP_HOOK.lock() = Some(hook);
}

fn cleanup_tab_upload_staging(browser_id: &str) {
    cleanup_headless_upload_staging(browser_id);
    if let Some(hook) = UPLOAD_CLEANUP_HOOK.lock().clone() {
        hook(browser_id);
    }
}

const HEADLESS_MAX_UPLOAD_BYTES: u64 = 32 * 1024 * 1024;
const HEADLESS_MAX_STAGED_PER_TAB: usize = 16;
const HEADLESS_MAX_STAGED_BYTES_PER_TAB: u64 = 128 * 1024 * 1024;

static HEADLESS_STAGED_UPLOADS: LazyLock<parking_lot::Mutex<HashMap<String, Vec<(PathBuf, u64)>>>> =
    LazyLock::new(Default::default);

pub fn cleanup_headless_upload_staging(browser_id: &str) {
    let paths = HEADLESS_STAGED_UPLOADS
        .lock()
        .remove(browser_id)
        .unwrap_or_default();
    for (path, _) in paths {
        let _ = std::fs::remove_file(&path);
    }
}

#[derive(Debug)]
pub struct StagedUpload {
    pub staged_path: PathBuf,
    pub file_name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

pub fn stage_upload_blocking(
    browser_id: &str,
    raw_path: &str,
) -> Result<StagedUpload, BrowserError> {
    use sha2::{Digest as _, Sha256};
    use std::io::{Read as _, Write as _};

    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(BrowserError::AutomationFailed(
            "upload path cannot be empty".into(),
        ));
    }
    let canonical = std::fs::canonicalize(trimmed).map_err(|error| {
        BrowserError::AutomationFailed(format!("cannot open upload file `{trimmed}`: {error}"))
    })?;
    let meta = std::fs::metadata(&canonical).map_err(|error| {
        BrowserError::AutomationFailed(format!("cannot stat upload file `{trimmed}`: {error}"))
    })?;
    if !meta.is_file() {
        return Err(BrowserError::AutomationFailed(format!(
            "upload target `{trimmed}` is not a regular file"
        )));
    }
    let mut file = std::fs::File::open(&canonical).map_err(|error| {
        BrowserError::AutomationFailed(format!("cannot open upload file `{trimmed}`: {error}"))
    })?;
    let meta = file.metadata().map_err(|error| {
        BrowserError::AutomationFailed(format!("cannot stat upload file `{trimmed}`: {error}"))
    })?;
    if !meta.is_file() {
        return Err(BrowserError::AutomationFailed(format!(
            "upload target `{trimmed}` is not a regular file"
        )));
    }
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(HEADLESS_MAX_UPLOAD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            BrowserError::AutomationFailed(format!("cannot read upload file `{trimmed}`: {error}"))
        })?;
    if bytes.len() as u64 > HEADLESS_MAX_UPLOAD_BYTES {
        return Err(BrowserError::AutomationFailed(
            "upload file exceeds 32 MiB limit".into(),
        ));
    }
    let sha256: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let file_name = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("upload.bin")
        .to_string();
    let mime = match canonical
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("txt") => "text/plain",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("html" | "htm") => "text/html",
        Some("csv") => "text/csv",
        _ => "application/octet-stream",
    }
    .to_string();

    let stage_dir =
        std::env::temp_dir().join(format!("ferryx-upload-stage-{}", std::process::id()));
    std::fs::create_dir_all(&stage_dir).map_err(|error| {
        BrowserError::AutomationFailed(format!("cannot create upload staging dir: {error}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&stage_dir, std::fs::Permissions::from_mode(0o700));
    }
    let safe_name: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let staged_path = stage_dir.join(format!("{}-{safe_name}", uuid::Uuid::new_v4()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut out = opts.open(&staged_path).map_err(|error| {
            BrowserError::AutomationFailed(format!("cannot create upload staging file: {error}"))
        })?;
        out.write_all(&bytes).map_err(|error| {
            let _ = std::fs::remove_file(&staged_path);
            BrowserError::AutomationFailed(format!("cannot write upload staging file: {error}"))
        })?;
    }
    {
        let mut map = HEADLESS_STAGED_UPLOADS.lock();
        let staged = map.entry(browser_id.to_string()).or_default();
        staged.push((staged_path.clone(), bytes.len() as u64));
        while staged.len() > HEADLESS_MAX_STAGED_PER_TAB
            || (staged.len() > 1
                && staged.iter().map(|(_, len)| len).sum::<u64>()
                    > HEADLESS_MAX_STAGED_BYTES_PER_TAB)
        {
            let (evicted, _) = staged.remove(0);
            let _ = std::fs::remove_file(evicted);
        }
    }
    Ok(StagedUpload {
        staged_path,
        file_name,
        mime,
        bytes,
        sha256,
    })
}

pub fn resolve_screenshot_path(path_str: &str) -> Result<PathBuf, IpcError> {
    let trimmed = path_str.trim();
    if trimmed.is_empty() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "screenshot output path cannot be empty",
        ));
    }
    let home = if cfg!(windows) {
        std::env::var_os("USERPROFILE")
            .filter(|h| !h.is_empty())
            .or_else(|| std::env::var_os("HOME").filter(|h| !h.is_empty()))
            .map(PathBuf::from)
    } else {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
    };
    let is_sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let rest_opt = if trimmed == "~" {
        Some("")
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        Some(rest)
    } else if cfg!(windows) {
        trimmed.strip_prefix("~\\")
    } else {
        None
    };
    let path = match rest_opt {
        Some(rest) => {
            if rest.trim_matches(is_sep).is_empty() {
                return Err(IpcError::new(
                    IpcErrorCode::InvalidArgument,
                    "screenshot output path must name a file, not the home directory",
                ));
            }
            let home = home.ok_or_else(|| {
                IpcError::new(IpcErrorCode::InvalidPath, "failed to expand home directory")
            })?;
            home.join(rest)
        }
        None => PathBuf::from(trimmed),
    };
    if path.is_relative() {
        Ok(std::env::current_dir()
            .map_err(|e| IpcError::new(IpcErrorCode::IoError, e.to_string()))?
            .join(path))
    } else {
        Ok(path)
    }
}

/// Acquires the single-writer lock for `data_dir` and reloads `<data>/browser/agent-authority.json`
/// fresh from disk into the process-wide authority registry. Returns `Ok(false)` if another
/// process currently holds the lock.
pub async fn acquire_authority(data_dir: Option<&Path>) -> Result<bool, IpcError> {
    let Some(path) = data_dir.map(authority_store_path) else {
        SERVICE.lock().loaded = true;
        return Ok(true);
    };
    let already_loaded = SERVICE.lock().loaded;
    let loaded = ferryx_foundation::blocking::run_blocking(move || {
        let mut guard = AUTHORITY_LOCK.lock();
        let holds_target = guard.as_ref().is_some_and(|lock| lock.store_path() == path);
        if holds_target && already_loaded {
            // Already hold the single-writer lock for this exact path and have live in-memory
            // leases/approvals loaded: do not clobber active runtime state on reconnect.
            return Ok(Some(None));
        }
        if !holds_target {
            *guard = None;
            let Some(lock) = AuthorityFileLock::try_acquire(&path)? else {
                return Ok(None);
            };
            *guard = Some(lock);
        }
        let file = load_registry_file(&path)?;
        Ok(Some(Some(file)))
    })
    .await?;
    let Some(maybe_file) = loaded else {
        return Ok(false);
    };
    if let Some(file) = maybe_file {
        let mut service = SERVICE.lock();
        service.state = AuthorityState::from_persisted(file.registry);
        service.settings = file.settings;
        service.loaded = true;
    }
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
    let result = ferryx_foundation::blocking::run_blocking(move || {
        let mut guard = AUTHORITY_LOCK.lock();
        if let Some(lock) = guard.as_ref() {
            write_registry_file(lock.store_path(), seq, &PERSIST_WRITTEN, &file)?;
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
    if let Err(error) = write_registry_file(lock.store_path(), seq, &PERSIST_WRITTEN, &file) {
        tracing::warn!(%error, "could not flush browser agent authority on exit");
    }
    *guard = None;
}

pub async fn ensure_loaded_for_host(host: &dyn BrowserAgentHost) -> Result<(), IpcError> {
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
    let loaded = ferryx_foundation::blocking::run_blocking(move || {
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

pub async fn persist_for_host(host: &dyn BrowserAgentHost) -> Result<(), IpcError> {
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
    ferryx_foundation::blocking::run_blocking(move || {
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
        write_registry_file(lock.store_path(), seq, &PERSIST_WRITTEN, &file)
    })
    .await
}

/// Writes snapshot `seq` unless a newer one is already on disk. `written` is held across the

pub fn notify_approvals(host: &dyn BrowserAgentHost) {
    let pending = SERVICE.lock().state.pending_approvals(Instant::now());
    host.on_approvals_changed(&pending);
    RESOLVED.notify_waiters();
}

/// What the app chrome was last told about the tabs controllers act on, and the lease expiry a
/// wake-up is already scheduled for.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct LeaseWatch {
    announced: Vec<(String, ControllerId)>,
    wake: Option<Instant>,
}

impl LeaseWatch {
    /// Takes the leased tabs as they are now. Answers whether they differ from the last
    /// announcement, and the expiry to wake at when no wake-up at or before it is scheduled.
    pub fn observe(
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

    pub fn woke(&mut self, at: Instant) {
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
pub fn with_presence(mut controllers: Vec<ControllerSummary>) -> Vec<ControllerSummary> {
    let present = PRESENT.lock();
    for controller in &mut controllers {
        controller.live = present.contains_key(&controller.id);
    }
    controllers
}

/// Registers one live process of the authenticated controller using the default store path.
pub async fn attend_default(auth: &ControllerAuth) -> Result<ControllerId, IpcError> {
    ensure_loaded().await?;
    let Principal::LocalController { id, .. } =
        SERVICE.lock().state.authenticate(&auth.id, &auth.secret)?
    else {
        return Err(AuthorityError::PairingRequired.into());
    };
    *PRESENT.lock().entry(id).or_insert(0) += 1;
    Ok(id)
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

/// Rechecks that the admitted controller holds `scope` on `url`'s origin.
pub fn recheck_origin_grant(url: &str, scope: GrantScope, tool: ToolId) -> Result<(), IpcError> {
    let controller = ADMITTED_CONTROLLER
        .try_with(|id| *id)
        .ok()
        .or_else(|| ACT_FENCE.try_with(|fence| fence.controller).ok());
    if let Some(controller) = controller {
        if url.trim().eq_ignore_ascii_case("about:blank") && scope != GrantScope::Eval {
            return Ok(());
        }
        let service = SERVICE.lock();
        if !service.state.has_grant(&controller, url, scope) {
            return Err(IpcError::from(AuthorityError::Forbidden {
                tool: Some(tool),
                reason: "no grant for this tab's origin and scope; request one and have the desktop user approve it",
            }));
        }
    }
    Ok(())
}

pub fn recheck_read_grant(url: &str) -> Result<(), IpcError> {
    recheck_origin_grant(url, GrantScope::Read, ToolId::Read)
}

fn tab_facts_info(host: &dyn BrowserAgentHost, target: &Target) -> Option<(String, String, bool)> {
    match target {
        Target::Browser(browser_id) => host
            .resolve_tab(browser_id)
            .map(|tab| (browser_id.clone(), tab.url, tab.is_private))
            .or_else(|| host.tab_url(browser_id).map(|url| (browser_id.clone(), url, false))),
        Target::TabIndex(index) => host
            .list_tabs()
            .into_iter()
            .nth(index.saturating_sub(1))
            .map(|session| {
                (
                    session.browser_id,
                    session.url,
                    session.profile_id.is_private(),
                )
            }),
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
/// call path (cookie read/write, storage read/write, state export/import, uploads, downloads, vault).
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
            | ToolId::DownloadStart
            | ToolId::VaultList
            | ToolId::VaultRequestUse
            | ToolId::VaultFill
            | ToolId::VaultTotp
            | ToolId::VaultGeneratePassword
    )
}

/// Whether `raw_path` is lexically confined to a direct file with extension `ext` inside
/// `<root>/<subdir>/<file>.<ext>` (no `..` traversal or nested subdirectories).
fn is_confined_agent_output_path(root: Option<PathBuf>, raw_path: &str, ext: &str) -> bool {
    let Some(root) = root else {
        return false;
    };
    let path = Path::new(raw_path.trim());
    if !path.is_absolute() {
        return false;
    }
    let Ok(rest) = path.strip_prefix(&root) else {
        return false;
    };
    let mut comps = rest.components();
    matches!(
        (comps.next(), comps.next(), comps.next()),
        (
            Some(std::path::Component::Normal(_)),
            Some(std::path::Component::Normal(_)),
            None
        )
    ) && path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

/// Returns every non-empty output file path on `request` that escapes the managed agent
/// screenshot/PDF directories (using the exact same confinement check as
/// [`request_requires_remote_approval`]). Empty and confined paths are omitted.
pub fn unconfined_remote_output_paths(request: &BrowserCliRequest) -> Vec<&str> {
    let mut out = Vec::new();
    match request {
        BrowserCliRequest::Screenshot { out_path, .. } => {
            let trimmed = out_path.trim();
            if !trimmed.is_empty()
                && !is_confined_agent_output_path(
                    super::authority::agent_screenshot_root(),
                    trimmed,
                    "png",
                )
            {
                out.push(trimmed);
            }
        }
        BrowserCliRequest::Pdf { out_path, .. } => {
            if let Some(custom) = out_path
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                if !is_confined_agent_output_path(
                    super::authority::agent_pdf_root(),
                    custom,
                    "pdf",
                ) {
                    out.push(custom);
                }
            }
        }
        BrowserCliRequest::Batch { steps, .. } => {
            let shot_root = super::authority::agent_screenshot_root();
            for step in steps {
                if let crate::browser_cli::BatchStep::Screenshot {
                    out_path: Some(p), ..
                } = step
                {
                    let trimmed = p.trim();
                    if !trimmed.is_empty()
                        && !is_confined_agent_output_path(shot_root.clone(), trimmed, "png")
                    {
                        out.push(trimmed);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// Whether `request` (classified as `tool`) requires explicit per-call user approval over
/// `/api/v1/browser/agent`.
pub fn request_requires_remote_approval(request: &BrowserCliRequest, tool: ToolId) -> bool {
    if tool_requires_remote_approval(tool) || matches!(request, BrowserCliRequest::DropFiles { .. })
    {
        return true;
    }
    !unconfined_remote_output_paths(request).is_empty()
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
    let store = data_dir.map(authority_store_path).or_else(store_path);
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
    let approval = SERVICE.lock().state.request_remote_high_risk_approval(
        controller,
        tool,
        path,
        Instant::now(),
    )?;
    notify_approvals(host.as_ref());
    notify_when_expired(Arc::clone(&host));
    await_resolution_loaded(&approval.to_string()).await
}

/// Admission of a request that carries only the transport token: `Some` decides it outright,
/// `None` sends it through the policy as [`Caller::TransportOnly`] (which refuses browser tools
/// with `BROWSER_CONTROLLER_PAIRING_REQUIRED`).
#[doc(hidden)]
pub fn token_only_admission(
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
    let tab = tab_facts_info(host, &classification.target);
    let facts = tab.as_ref().map(|(browser_id, url, is_private)| TabFacts {
        browser_id,
        url,
        is_private: *is_private,
    });
    let spent = state.enforce(principal, &authorization, facts, Instant::now())?;
    let Principal::LocalController { id, .. } = principal else {
        return Ok(Admitted::default());
    };
    if let (ToolId::DownloadCancel, Target::Download(download)) =
        (authorization.tool, &classification.target)
    {
        let record = crate::browser::download::get_download(download);
        may_cancel_download(state, id, record.as_ref(), |browser_id| {
            host.resolve_tab(browser_id)
                .filter(|tab| !tab.is_private)
                .map(|tab| tab.url)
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
            tab.as_ref().map(|(browser_id, _, _)| browser_id.as_str()),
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

#[doc(hidden)]
pub fn settle_spent(
    state: &mut AuthorityState,
    spent: SpentCapability,
    response: &BrowserCliResponse,
) {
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
#[doc(hidden)]
pub fn may_cancel_download(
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
        .filter(|session| {
            state.may_list_tab(
                controller,
                TabFacts {
                    browser_id: &session.browser_id,
                    url: &session.url,
                    is_private: session.profile_id.is_private(),
                },
            )
        })
        .collect()
}

#[doc(hidden)]
pub fn visible_identified(
    state: &AuthorityState,
    controller: &ControllerId,
    browser: Option<BrowserSessionSummary>,
) -> Option<BrowserSessionSummary> {
    browser.filter(|session| {
        state.may_list_tab(
            controller,
            TabFacts {
                browser_id: &session.browser_id,
                url: &session.url,
                is_private: session.profile_id.is_private(),
            },
        )
    })
}

#[doc(hidden)]
pub fn visible_downloads(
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

/// Limits listings (tabs, the identified tab, downloads, profiles) to what the controller may see.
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
                host.resolve_tab(browser_id)
                    .filter(|tab| !tab.is_private)
                    .map(|tab| tab.url)
            }),
        },
        BrowserCliResponse::Profiles { profiles } => BrowserCliResponse::Profiles {
            profiles: profiles.into_iter().filter(|p| !p.is_private).collect(),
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

#[doc(hidden)]
pub async fn after_approval_lifetime(notify: impl FnOnce()) {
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

pub async fn await_resolution_for_host(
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

pub async fn controller_summary_for_host(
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
    let (controller_id, leased_tabs) = {
        let mut service = SERVICE.lock();
        let Principal::LocalController { id, .. } =
            service.state.authenticate(&auth.id, &auth.secret)?
        else {
            return Err(AuthorityError::PairingRequired.into());
        };
        let leased_tabs = service.state.leased_tabs(&id);
        service.state.revoke(&id, Instant::now());
        (id, leased_tabs)
    };
    super::secrets::SECRET_STORE.clear(&controller_id.to_string(), None);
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

/// Forgets a closed tab's lease, reclaim mark, upload staging, and cached snapshot baseline.
pub fn tab_closed(browser_id: &str) {
    SERVICE.lock().state.release_tab(browser_id);
    CREDENTIAL_GRANTS.bump_generation();
    cleanup_tab_upload_staging(browser_id);
    forget_tab_snapshots(browser_id);
    notify_lease_change_observer();
}

/// Stable per-controller key for RAM-only caches (`ADMITTED_CONTROLLER` UUID or `"local"`).
pub fn current_controller_key() -> String {
    ADMITTED_CONTROLLER
        .try_with(|id| id.to_string())
        .ok()
        .or_else(|| ACT_FENCE.try_with(|fence| fence.controller.to_string()).ok())
        .unwrap_or_else(|| "local".to_string())
}

/// Resolves the RAM-only secret store controller namespace.
///
/// Secrets are strictly local-machine only: remote-forwarded requests (`REMOTE_FORWARDED_REQUEST`)
/// NEVER fall back to the shared `"local"` namespace and are always refused. When pairing is
/// required and no admitted local controller is in scope, refuses rather than falling back to
/// `"local"`.
pub fn secret_controller_key() -> Result<String, IpcError> {
    if is_remote_forwarded() {
        return Err(IpcError::new(
            IpcErrorCode::Custom(super::protocol::BROWSER_FORBIDDEN.into()),
            "RAM-only secrets are strictly local-machine only and are not permitted over remote forwarding",
        ));
    }
    if let Some(id) = ADMITTED_CONTROLLER
        .try_with(|id| id.to_string())
        .ok()
        .or_else(|| ACT_FENCE.try_with(|fence| fence.controller.to_string()).ok())
    {
        return Ok(id);
    }
    if SERVICE.lock().settings.require_pairing {
        return Err(AuthorityError::PairingRequired.into());
    }
    Ok("local".to_string())
}

/// Refuses secret fill/type if the calling controller holds an `eval` grant on `url`'s origin
/// (enforcing the `eval_blocks_vault` invariant so an agent with `eval` cannot read a filled
/// secret back from page world).
pub fn check_eval_blocks_secret(url: &str) -> Result<(), IpcError> {
    let controller = ADMITTED_CONTROLLER
        .try_with(|id| *id)
        .ok()
        .or_else(|| ACT_FENCE.try_with(|fence| fence.controller).ok());
    if let Some(controller) = controller {
        let service = SERVICE.lock();
        if service.state.eval_blocks_vault(&controller, url) {
            return Err(IpcError::new(
                IpcErrorCode::Custom("BROWSER_CREDENTIAL_BLOCKED".into()),
                "this controller holds an eval grant on this origin, so a secret could be read back after filling; revoke the eval grant to use secret fill",
            ));
        }
    }
    Ok(())
}

/// Re-authorizes one sub-step inside a `browser.batch` against the live tab URL, active lease
/// fence, and controller policy — guaranteeing a batch step can never bypass origin grants,
/// eval gates, file capabilities, or lease fencing.
pub fn authorize_batch_step(
    host: &dyn BrowserAgentHost,
    browser_id: &str,
    sub_request: &BrowserCliRequest,
) -> Result<Option<SpentCapability>, IpcError> {
    authorize_batch_step_with_url(host, browser_id, sub_request, None)
}

/// Like [`authorize_batch_step`], but authorizes against `live_url_override` (queried directly
/// from the live frame via `location.href`) when available so redirects after a previous step
/// cannot use a stale manager URL.
pub fn authorize_batch_step_with_url(
    host: &dyn BrowserAgentHost,
    browser_id: &str,
    sub_request: &BrowserCliRequest,
    live_url_override: Option<&str>,
) -> Result<Option<SpentCapability>, IpcError> {
    recheck_act(browser_id)?;
    let classification = classify_cli(sub_request)?;
    let controller = ADMITTED_CONTROLLER
        .try_with(|id| *id)
        .ok()
        .or_else(|| ACT_FENCE.try_with(|fence| fence.controller).ok());
    let Some(controller_id) = controller else {
        return Ok(None);
    };
    let mut service = SERVICE.lock();
    let session_epoch = match service.state.standing(&controller_id) {
        ControllerStanding::Active { session_epoch } => session_epoch,
        ControllerStanding::Revoked => {
            return Err(AuthorityError::Revoked {
                controller: controller_id,
            }
            .into());
        }
        ControllerStanding::Unpaired => return Err(AuthorityError::PairingRequired.into()),
    };
    let principal = Principal::LocalController {
        id: controller_id,
        session_epoch,
    };
    let authorization = {
        let ctx = PolicyContext {
            controllers: &service.state,
            platform: Platform::current(),
        };
        authorize(&Caller::Principal(principal.clone()), &classification, &ctx)?
    };
    let tab = tab_facts_info(host, &classification.target);
    let facts = tab.as_ref().map(|(bid, url, is_private)| TabFacts {
        browser_id: bid,
        url: live_url_override
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .unwrap_or(url.as_str()),
        is_private: *is_private,
    });
    let spent = service
        .state
        .enforce(&principal, &authorization, facts, Instant::now())?;
    Ok(spent)
}

/// Handles `SecretSet`, `SecretList`, and `SecretClear` against the process-wide RAM-only
/// [`super::secrets::SECRET_STORE`] scoped to the current local controller.
pub fn execute_secret_management(request: BrowserCliRequest) -> Result<BrowserCliResponse, BrowserCliRequest> {
    let controller = match secret_controller_key() {
        Ok(key) => key,
        Err(error) => {
            return Ok(super::host::error_to_cli_response(error));
        }
    };
    match request {
        BrowserCliRequest::SecretSet { name, value } => {
            match super::secrets::SECRET_STORE.set(&controller, &name, value.into_zeroizing()) {
                Ok(secret) => Ok(BrowserCliResponse::SecretStored { secret }),
                Err(message) => Ok(BrowserCliResponse::Error {
                    code: super::protocol::BROWSER_CLI_REQUEST_INVALID.into(),
                    message,
                    details: None,
                }),
            }
        }
        BrowserCliRequest::SecretList => Ok(BrowserCliResponse::SecretList {
            secrets: super::secrets::SECRET_STORE.list(&controller),
        }),
        BrowserCliRequest::SecretClear { name } => Ok(BrowserCliResponse::SecretCleared {
            cleared: super::secrets::SECRET_STORE.clear(&controller, name.as_deref()),
        }),
        other => Err(other),
    }
}

/// Generates a strong password or passphrase using `ferryx_browser::browser::vault::generator`.
/// When `store_as` is `Some(name)`, stores the generated password directly in the calling
/// controller's RAM-only [`super::secrets::SECRET_STORE`] without returning the plaintext value.
#[allow(clippy::too_many_arguments)]
pub fn generate_vault_password_reply(
    length: Option<u32>,
    mode: Option<String>,
    include_lowercase: Option<bool>,
    include_uppercase: Option<bool>,
    include_digits: Option<bool>,
    include_symbols: Option<bool>,
    avoid_ambiguous: Option<bool>,
    word_count: Option<u32>,
    separator: Option<String>,
    capitalize: Option<bool>,
    include_number: Option<bool>,
    store_as: Option<String>,
) -> Result<crate::browser_cli::VaultCliReply, IpcError> {
    use ferryx_browser::browser::vault::generator::{
        generate_password, PasswordGeneratorMode, PasswordGeneratorOptions,
    };
    let defaults = PasswordGeneratorOptions::default();
    let mode = match mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("password") => PasswordGeneratorMode::Password,
        Some("passphrase") => PasswordGeneratorMode::Passphrase,
        Some(other) => {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("unknown password generator mode `{other}`: use password or passphrase"),
            ));
        }
    };
    let opts = PasswordGeneratorOptions {
        mode,
        length: length.unwrap_or(defaults.length),
        include_lowercase: include_lowercase.unwrap_or(defaults.include_lowercase),
        include_uppercase: include_uppercase.unwrap_or(defaults.include_uppercase),
        include_digits: include_digits.unwrap_or(defaults.include_digits),
        include_symbols: include_symbols.unwrap_or(defaults.include_symbols),
        avoid_ambiguous: avoid_ambiguous.unwrap_or(defaults.avoid_ambiguous),
        word_count: word_count.unwrap_or(defaults.word_count),
        separator: separator.unwrap_or(defaults.separator),
        capitalize: capitalize.unwrap_or(defaults.capitalize),
        include_number: include_number.unwrap_or(defaults.include_number),
    };
    let generated = generate_password(&opts)
        .map_err(|error| IpcError::new(IpcErrorCode::InvalidArgument, error.to_string()))?;
    let password = zeroize::Zeroizing::new(generated.password.unwrap_or_default());
    let entropy_bits = serde_json::Number::from_f64(generated.entropy_bits)
        .unwrap_or_else(|| serde_json::Number::from(0));
    if let Some(name) = store_as.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        let controller = secret_controller_key()?;
        let meta = super::secrets::SECRET_STORE
            .set(&controller, &name, password)
            .map_err(|error| IpcError::new(IpcErrorCode::InvalidArgument, error))?;
        return Ok(crate::browser_cli::VaultCliReply::GeneratePassword {
            password: None,
            secret_name: Some(meta.name),
            strength_score: generated.strength_score,
            entropy_bits,
        });
    }
    Ok(crate::browser_cli::VaultCliReply::GeneratePassword {
        password: Some(password.to_string()),
        secret_name: None,
        strength_score: generated.strength_score,
        entropy_bits,
    })
}

/// Resolves and confines a PDF output path. When `out_path` is `None`, creates a fresh file
/// inside `<data>/agent-pdfs/<controller>/<uuid>.pdf`.
///
/// Pass `controller` captured on the async task before hopping into `run_blocking`, because
/// Tokio task-locals (`ADMITTED_CONTROLLER`) do not cross onto blocking pool threads.
pub fn resolve_pdf_target_path(
    out_path: Option<&str>,
    controller: Option<&str>,
) -> Result<PathBuf, IpcError> {
    let fallback_controller;
    let effective_controller = match controller {
        Some(id) => Some(id),
        None => {
            fallback_controller = ADMITTED_CONTROLLER
                .try_with(|id| id.to_string())
                .ok()
                .or_else(|| ACT_FENCE.try_with(|fence| fence.controller.to_string()).ok());
            fallback_controller.as_deref()
        }
    };
    let raw = match out_path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(path) => path.to_string(),
        None => super::authority::new_agent_pdf_path(effective_controller)
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error))?,
    };
    let target = resolve_screenshot_path(&raw)?;
    if let Some(root) = super::authority::agent_pdf_root() {
        crate::ipc_browser_pure::confine_agent_screenshot(&root, &target)?;
    }
    Ok(target)
}

/// Writes `bytes` atomically to `target` (temp file in parent dir + rename, owner-only on unix).
pub fn write_atomic_output_file(target: &Path, bytes: &[u8]) -> Result<(), IpcError> {
    let io = |error: std::io::Error| IpcError::new(IpcErrorCode::IoError, error.to_string());
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
    }
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");
    let temp = target.with_file_name(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
    write_private(&temp, bytes).map_err(io)?;
    std::fs::rename(&temp, target).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        io(error)
    })
}

/// Scans `<data>/browser-profiles/` for managed profile directory names (never exposes paths).
pub fn scan_profile_dir_names(data_dir: &Path) -> Vec<String> {
    let dir = data_dir.join("browser-profiles");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if crate::browser::BrowserProfileId::from_id(&name).is_some() {
            names.push(name);
        }
    }
    names.sort();
    names.dedup();
    names
}

// ---------------------------------------------------------------------------------------------
// Per-(controller, browser_id) snapshot cache & compact SnapshotDiff
// ---------------------------------------------------------------------------------------------

const MAX_CACHED_SNAPSHOTS: usize = 256;

#[derive(Debug, Clone)]
struct CachedSnapshot {
    generation: u64,
    url: String,
    title: String,
    elements: Vec<crate::browser::model::BrowserAutomationElement>,
    text: Option<String>,
}

static SNAPSHOT_CACHE: LazyLock<parking_lot::Mutex<HashMap<(String, String), CachedSnapshot>>> =
    LazyLock::new(Default::default);

/// Drops all cached snapshot baselines for a closed tab.
pub fn forget_tab_snapshots(browser_id: &str) {
    SNAPSHOT_CACHE
        .lock()
        .retain(|(_, tab_id), _| tab_id != browser_id);
}

/// Records the latest snapshot baseline for `(current_controller_key(), browser_id)` without
/// building a diff (so a later `--diff` call has a fresh baseline).
pub fn record_snapshot_baseline(
    browser_id: &str,
    generation: u64,
    url: &str,
    title: &str,
    elements: &[crate::browser::model::BrowserAutomationElement],
    text: Option<&str>,
) {
    let key = (current_controller_key(), browser_id.to_string());
    let mut cache = SNAPSHOT_CACHE.lock();
    if !cache.contains_key(&key) && cache.len() >= MAX_CACHED_SNAPSHOTS {
        if let Some(evict) = cache.keys().next().cloned() {
            cache.remove(&evict);
        }
    }
    cache.insert(
        key,
        CachedSnapshot {
            generation,
            url: url.to_string(),
            title: title.to_string(),
            elements: elements.to_vec(),
            text: text.map(str::to_string),
        },
    );
}

/// Computes a compact [`super::protocol::SnapshotDiff`] against the previous snapshot for
/// `(current_controller_key(), browser_id)` and stores the new snapshot as the next baseline.
pub fn record_snapshot_and_diff(
    browser_id: &str,
    generation: u64,
    url: &str,
    title: &str,
    elements: &[crate::browser::model::BrowserAutomationElement],
    text: Option<&str>,
) -> super::protocol::SnapshotDiff {
    let key = (current_controller_key(), browser_id.to_string());
    let current = CachedSnapshot {
        generation,
        url: url.to_string(),
        title: title.to_string(),
        elements: elements.to_vec(),
        text: text.map(str::to_string),
    };
    let previous = {
        let mut cache = SNAPSHOT_CACHE.lock();
        if !cache.contains_key(&key) && cache.len() >= MAX_CACHED_SNAPSHOTS {
            if let Some(evict) = cache.keys().next().cloned() {
                cache.remove(&evict);
            }
        }
        cache.insert(key, current.clone())
    };
    compute_snapshot_diff(previous.as_ref(), &current)
}

fn compute_snapshot_diff(
    previous: Option<&CachedSnapshot>,
    current: &CachedSnapshot,
) -> super::protocol::SnapshotDiff {
    use super::protocol::{SnapshotDiff, SnapshotElementChange};

    let Some(prev) = previous else {
        let added_lines = current
            .text
            .as_deref()
            .map(|t| t.lines().map(str::to_string).collect());
        return SnapshotDiff {
            baseline_available: false,
            previous_generation: None,
            previous_url: None,
            url_changed: false,
            title_changed: false,
            added: current.elements.clone(),
            removed: Vec::new(),
            changed: Vec::new(),
            unchanged_count: 0,
            added_lines,
            removed_lines: current.text.as_ref().map(|_| Vec::new()),
        };
    };

    let prev_map: HashMap<&str, &crate::browser::model::BrowserAutomationElement> = prev
        .elements
        .iter()
        .map(|el| (el.reference.as_str(), el))
        .collect();
    let mut curr_refs: std::collections::HashSet<&str> =
        std::collections::HashSet::with_capacity(current.elements.len());
    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut unchanged_count = 0usize;

    for el in &current.elements {
        curr_refs.insert(el.reference.as_str());
        match prev_map.get(el.reference.as_str()) {
            None => added.push(el.clone()),
            Some(old) if *old == el => unchanged_count += 1,
            Some(old) => changed.push(SnapshotElementChange {
                reference: el.reference.clone(),
                before: (*old).clone(),
                after: el.clone(),
            }),
        }
    }
    let removed: Vec<_> = prev
        .elements
        .iter()
        .filter(|el| !curr_refs.contains(el.reference.as_str()))
        .cloned()
        .collect();

    let (added_lines, removed_lines) = match (&prev.text, &current.text) {
        (Some(old_text), Some(new_text)) => {
            let mut old_counts: HashMap<&str, usize> = HashMap::new();
            for line in old_text.lines() {
                *old_counts.entry(line).or_insert(0) += 1;
            }
            let mut added_l = Vec::new();
            for line in new_text.lines() {
                if let Some(count) = old_counts.get_mut(line) {
                    if *count > 0 {
                        *count -= 1;
                        continue;
                    }
                }
                added_l.push(line.to_string());
            }
            let mut new_counts: HashMap<&str, usize> = HashMap::new();
            for line in new_text.lines() {
                *new_counts.entry(line).or_insert(0) += 1;
            }
            let mut removed_l = Vec::new();
            for line in old_text.lines() {
                if let Some(count) = new_counts.get_mut(line) {
                    if *count > 0 {
                        *count -= 1;
                        continue;
                    }
                }
                removed_l.push(line.to_string());
            }
            (Some(added_l), Some(removed_l))
        }
        (None, Some(new_text)) => (
            Some(new_text.lines().map(str::to_string).collect()),
            Some(Vec::new()),
        ),
        _ => (None, None),
    };

    SnapshotDiff {
        baseline_available: true,
        previous_generation: Some(prev.generation),
        previous_url: Some(prev.url.clone()),
        url_changed: prev.url != current.url,
        title_changed: prev.title != current.title,
        added,
        removed,
        changed,
        unchanged_count,
        added_lines,
        removed_lines,
    }
}

/// Test seam: runs `f` on the process-wide registry (marked loaded, so a later admission
/// does not replace it with the empty test store).
#[cfg(all(
    any(test, feature = "test-support"),
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub fn with_state_for_test<T>(f: impl FnOnce(&mut AuthorityState) -> T) -> T {
    let mut service = SERVICE.lock();
    service.loaded = true;
    f(&mut service.state)
}

/// Test seam: pairs a fresh controller with an interact grant on `https://fixture.test`,
/// admits a click on `browser_id` for it (taking the tab lease) and returns the fence the
/// admission captured.
#[cfg(all(
    any(test, feature = "test-support"),
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub fn admitted_act_fence_for_test(browser_id: &str) -> (ControllerId, ActFence) {
    use super::authority::TabFacts;
    use super::catalog::Platform;
    use super::policy::{authorize, classify_cli, Caller, PolicyContext};
    use super::protocol::ApprovalResolution;
    use crate::browser::model::{BrowserAutomationAction, BrowserAutomationRequest};
    use crate::browser_cli::BrowserCliRequest;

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
            is_private: false,
        };
        state
            .enforce(&principal, &authorization, Some(tab), now)
            .expect("act admitted");
        let fence = act_fence(state, &principal, &authorization, Some(browser_id))
            .expect("an act is fenced");
        (id, fence)
    })
}

#[cfg(any(test, feature = "test-support"))]
pub fn with_settings_for_test<T>(f: impl FnOnce(&mut AgentSettings) -> T) -> T {
    let mut service = SERVICE.lock();
    service.loaded = true;
    f(&mut service.settings)
}

#[cfg(test)]
mod phase1_runtime_tests {
    use super::*;
    use crate::browser::model::BrowserAutomationElement;
    use crate::browser_cli::{BrowserCliRequest, BrowserCliResponse, RedactedSecret, VaultCliReply};

    fn sample_element(reference: &str, name: &str) -> BrowserAutomationElement {
        BrowserAutomationElement {
            reference: reference.into(),
            role: "button".into(),
            name: name.into(),
            tag_name: "button".into(),
            disabled: false,
            checked: None,
        }
    }

    #[test]
    fn snapshot_diff_tracks_added_removed_changed_lines_and_forgets_on_close() {
        let tab = format!("diff-tab-{}", uuid::Uuid::new_v4());
        let first = record_snapshot_and_diff(
            &tab,
            1,
            "https://example.test/a",
            "Title A",
            &[sample_element("e1", "Save"), sample_element("e2", "Cancel")],
            Some("Line 1\nLine 2"),
        );
        assert!(!first.baseline_available);
        assert_eq!(first.added.len(), 2);
        assert!(first.removed.is_empty());

        let second = record_snapshot_and_diff(
            &tab,
            2,
            "https://example.test/b",
            "Title B",
            &[sample_element("e1", "Saved"), sample_element("e3", "Next")],
            Some("Line 1\nLine 3"),
        );
        assert!(second.baseline_available);
        assert_eq!(second.previous_generation, Some(1));
        assert!(second.url_changed);
        assert!(second.title_changed);
        assert_eq!(second.added.len(), 1);
        assert_eq!(second.added[0].reference, "e3");
        assert_eq!(second.removed.len(), 1);
        assert_eq!(second.removed[0].reference, "e2");
        assert_eq!(second.changed.len(), 1);
        assert_eq!(second.changed[0].reference, "e1");
        assert_eq!(second.unchanged_count, 0);
        assert_eq!(second.added_lines, Some(vec!["Line 3".to_string()]));
        assert_eq!(second.removed_lines, Some(vec!["Line 2".to_string()]));

        forget_tab_snapshots(&tab);
        let after_forget = record_snapshot_and_diff(&tab, 3, "https://example.test/b", "Title B", &[], None);
        assert!(!after_forget.baseline_available);
    }

    #[test]
    fn generate_vault_password_store_as_hides_plaintext_and_secret_management_never_leaks() {
        let name = format!("pw_{}", uuid::Uuid::new_v4().simple());
        let reply = generate_vault_password_reply(
            Some(20),
            Some("password".into()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(name.clone()),
        )
        .expect("generate password into secret store");
        match reply {
            VaultCliReply::GeneratePassword {
                password,
                secret_name,
                strength_score,
                ..
            } => {
                assert!(password.is_none(), "store_as must never return plaintext");
                assert_eq!(secret_name.as_deref(), Some(name.as_str()));
                assert!(strength_score > 0);
            }
            other => panic!("unexpected reply: {other:?}"),
        }

        let listed = execute_secret_management(BrowserCliRequest::SecretList).expect("list");
        let BrowserCliResponse::SecretList { secrets } = listed else {
            panic!("expected SecretList");
        };
        assert!(secrets.iter().any(|s| s.name == name));

        let stored = execute_secret_management(BrowserCliRequest::SecretSet {
            name: name.clone(),
            value: RedactedSecret::new("super-secret-value-xyz".into()),
        })
        .expect("set");
        let serialized = serde_json::to_string(&stored).unwrap();
        assert!(!serialized.contains("super-secret-value-xyz"));

        let cleared = execute_secret_management(BrowserCliRequest::SecretClear {
            name: Some(name.clone()),
        })
        .expect("clear");
        assert_eq!(cleared, BrowserCliResponse::SecretCleared { cleared: 1 });
    }

    #[test]
    fn scan_profile_dir_names_lists_only_valid_profile_subdirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profiles = dir.path().join("browser-profiles");
        std::fs::create_dir_all(profiles.join("work-1")).unwrap();
        std::fs::create_dir_all(profiles.join("BAD PROFILE!")).unwrap();
        std::fs::write(profiles.join("not-a-dir"), b"x").unwrap();
        let found = scan_profile_dir_names(dir.path());
        assert_eq!(found, vec!["work-1".to_string()]);
    }

    #[test]
    fn remote_forwarded_requests_never_fall_back_to_local_secret_namespace() {
        let err = REMOTE_FORWARDED_REQUEST
            .sync_scope(true, || secret_controller_key())
            .expect_err("remote forwarded requests must be refused from secret store");
        assert_eq!(
            err.code,
            IpcErrorCode::Custom(super::super::protocol::BROWSER_FORBIDDEN.into())
        );
        let resp = REMOTE_FORWARDED_REQUEST.sync_scope(true, || {
            execute_secret_management(BrowserCliRequest::SecretList).expect("handled")
        });
        assert!(matches!(
            resp,
            BrowserCliResponse::Error { ref code, .. } if code == super::super::protocol::BROWSER_FORBIDDEN
        ));
    }

    #[test]
    fn remote_approval_required_for_custom_pdf_and_screenshot_out_paths() {
        let custom_shot = BrowserCliRequest::Screenshot {
            browser_id: "b1".into(),
            out_path: "/tmp/arbitrary-shot.png".into(),
            full_page: false,
            reference: None,
            annotated: false,
        };
        assert!(request_requires_remote_approval(
            &custom_shot,
            ToolId::Screenshot
        ));

        let empty_shot = BrowserCliRequest::Screenshot {
            browser_id: "b1".into(),
            out_path: String::new(),
            full_page: false,
            reference: None,
            annotated: false,
        };
        assert!(!request_requires_remote_approval(
            &empty_shot,
            ToolId::Screenshot
        ));

        let custom_pdf = BrowserCliRequest::Pdf {
            browser_id: "b1".into(),
            out_path: Some("/tmp/arbitrary.pdf".into()),
            format: None,
            landscape: false,
            print_background: false,
        };
        assert!(request_requires_remote_approval(&custom_pdf, ToolId::Pdf));

        let default_pdf = BrowserCliRequest::Pdf {
            browser_id: "b1".into(),
            out_path: None,
            format: None,
            landscape: false,
            print_background: false,
        };
        assert!(!request_requires_remote_approval(&default_pdf, ToolId::Pdf));

        let batch_custom_shot = BrowserCliRequest::Batch {
            browser_id: "b1".into(),
            steps: vec![crate::browser_cli::BatchStep::Screenshot {
                out_path: Some("/tmp/batch-escape.png".into()),
                full_page: false,
                reference: None,
                annotated: false,
            }],
            stop_on_error: true,
        };
        assert!(request_requires_remote_approval(
            &batch_custom_shot,
            ToolId::Batch
        ));
        assert_eq!(
            unconfined_remote_output_paths(&batch_custom_shot),
            vec!["/tmp/batch-escape.png"]
        );

        assert!(tool_requires_remote_approval(ToolId::DownloadStart));
        let download_start = BrowserCliRequest::Download {
            browser_id: Some("b1".into()),
            url: Some("https://example.test/file.bin".into()),
            path: Some("/tmp/file.bin".into()),
            id: None,
            action: "start".into(),
        };
        assert!(request_requires_remote_approval(
            &download_start,
            ToolId::DownloadStart
        ));

        // Confined screenshot paths are skipped while unconfined paths are returned.
        if let Some(shot_root) = super::super::authority::agent_screenshot_root() {
            let confined = shot_root
                .join("local")
                .join("safe.png")
                .to_string_lossy()
                .into_owned();
            let mixed_batch = BrowserCliRequest::Batch {
                browser_id: "b1".into(),
                steps: vec![
                    crate::browser_cli::BatchStep::Screenshot {
                        out_path: Some(confined),
                        full_page: false,
                        reference: None,
                        annotated: false,
                    },
                    crate::browser_cli::BatchStep::Screenshot {
                        out_path: Some("/tmp/real-custom.png".into()),
                        full_page: false,
                        reference: None,
                        annotated: false,
                    },
                ],
                stop_on_error: true,
            };
            assert_eq!(
                unconfined_remote_output_paths(&mixed_batch),
                vec!["/tmp/real-custom.png"]
            );
        }
    }

    #[tokio::test]
    async fn resolve_pdf_target_path_preserves_captured_controller_across_run_blocking() {
        let Some(pdf_root) = super::super::authority::agent_pdf_root() else {
            return;
        };
        let controller_id = ControllerId::generate();
        let expected_dir = super::super::authority::agent_pdf_dir(&pdf_root, Some(&controller_id));
        let target = ADMITTED_CONTROLLER
            .scope(controller_id, async {
                let captured = ADMITTED_CONTROLLER.try_with(|id| id.to_string()).ok();
                ferryx_foundation::blocking::run_blocking(move || {
                    resolve_pdf_target_path(None, captured.as_deref())
                })
                .await
            })
            .await
            .expect("resolve per-controller pdf target across run_blocking");
        assert_eq!(target.parent(), Some(expected_dir.as_path()));
        let _ = std::fs::remove_dir_all(&expected_dir);
    }
}
