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

use super::authority::{AuthorityState, PersistedRegistry};
use super::catalog::{GrantScope, ToolId};
use super::policy::{Authorization, Obligation};
use super::protocol::{
    AuthorityError, ControllerDirectory, ControllerId, ControllerStanding, Principal, SessionEpoch,
};
use crate::browser::BrowserError;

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
    if SERVICE.lock().loaded {
        return Ok(());
    }
    let file = ferryx_foundation::blocking::run_blocking(|| {
        let Some(path) = store_path() else {
            return Ok(PersistedFile::default());
        };
        load_registry_file(&path)
    })
    .await?;
    let mut service = SERVICE.lock();
    if !service.loaded {
        service.state = AuthorityState::from_persisted(file.registry);
        if store_path().is_some() {
            service.settings = file.settings;
        }
        service.loaded = true;
    }
    Ok(())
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

/// Writes the registry (digests only, never secrets) with an atomic replace, owner-only.
pub async fn persist() -> Result<(), IpcError> {
    let (seq, file) = {
        let mut service = SERVICE.lock();
        service.next_persist_seq += 1;
        let file = PersistedFile {
            settings: service.settings.clone(),
            registry: service.state.to_persisted(),
        };
        (service.next_persist_seq, file)
    };
    ferryx_foundation::blocking::run_blocking(move || {
        let Some(path) = store_path() else {
            return Ok(());
        };
        write_registry_file(&path, seq, &PERSIST_WRITTEN, &file)
    })
    .await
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
    let service = SERVICE.lock();
    check_fence(&service.state, &fence, browser_id, Instant::now()).map_err(BrowserError::Authority)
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
        };
        state
            .enforce(&principal, &authorization, Some(tab), now)
            .expect("act admitted");
        let fence = act_fence(state, &principal, &authorization, Some(browser_id))
            .expect("an act is fenced");
        (id, fence)
    })
}
