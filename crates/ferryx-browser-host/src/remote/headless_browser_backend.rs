//! The daemon's own browser: Chromium tabs painted off screen, for remote clients and local
//! automation on a machine with or without the desktop app attached.
//!
//! # Real profiles, locking, and safe handover
//! - Headless tabs accept a `profileId` (defaulting to `"default"`) and open
//!   `cef_profile_dir(root, profileDirs[profileId])`, the exact directory the desktop's Chromium
//!   engine uses, so logins made on this machine are shared between desktop and daemon.
//! - One owner per profile per machine: `<profile dir>/ferryx-owner.lock` names `desktop` or
//!   `daemon` and the engine PID, and stale locks are reclaimed only after the recorded PIDs are
//!   proven dead (`crate::browser::profile_lock`).
//! - Compatibility with older lock-unaware apps: the daemon opens real profile directories only
//!   when no desktop app has ever used this data directory (`appSeen == None` with no legacy
//!   desktop data) or the bundled/registered app knows the lock (`appSeen == Aware`), and no
//!   attached desktop app is unannounced. Otherwise it stays on `remote-headless` and reports
//!   `loginState: "separate"`. An attached app that has not announced lock support counts as
//!   `old` whatever the bundled version is.
//! - System-webview tabs have no Chromium profile: opening them headless uses the Chromium
//!   profile and reports `loginState: "separate"`.
//! - The legacy `<data>/browser-profiles/remote-headless` directory is listed as profile
//!   `"Headless"` only if it exists with data, and no profile directory is ever deleted or renamed.
//! - Safe handover to desktop (`request_profile_handover`): idle profiles (no driver lease, no
//!   agent lease, no active viewer, and no unsaved form input) are closed by the daemon, their
//!   engine process exits cleanly, and `<profile dir>/ferryx-owner.lock` is released so desktop
//!   reopens tabs from the registry. Busy profiles stay with the daemon (`InUse`) until the last
//!   blocker clears, emitting `browserProfileHandoverReady` so desktop takes over automatically.
//! - When the desktop quits, the daemon does not start any engines on its own; engines launch
//!   lazily on the first request for a profile.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Instant;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::browser_backend::{
    BoxFuture, BrowserCapabilities, BrowserCommandContext, BrowserCommandResult,
    BrowserRemoteState, BrowserSubscribeIdentity, DesktopScope, FrameStreamReceiver,
    InProcessBrowserServiceBackend, RemoteBrowserBackend, RemoteBrowserError,
    RemoteBrowserSessionSummary,
};
use crate::browser::engine_install::{self, InstallError};
use crate::browser::manager::{BrowserManager, EngineLoadEvent};
use crate::browser::model::{BrowserEngine, BrowserProfileId, CreateBrowserRequest, LogicalRect};
pub use crate::browser::profile_lock::{
    decide_real_profile_access, detect_legacy_desktop_browser_data, inspect_profile_lock,
    is_safe_profile_dir_segment, legacy_headless_profile, legacy_headless_profile_has_data,
    resolve_profile_storage_dir, LegacyHeadlessProfile, ProfileLockError, ProfileOwnerKind,
    ProfileOwnerLock, ProfileOwnerLockRecord, RealProfileDecision, RealProfilePolicyInput,
};
use crate::browser::remote_driver::RemoteDriverBroker;
use crate::browser::remote_service::BrowserRemoteService;
use crate::browser::security::{validate_url_with_context, BrowserError, BrowserSecurityContext};
use crate::browser::snapshot_source::{
    BrowserSnapshot, BrowserSnapshotSource, SnapshotFormat, SnapshotOptions, MAX_CAPTURE_EDGE,
};
use ferryx_browser::remote::browser_protocol::BrowserSubscribeOptions;
pub use ferryx_daemon_client::daemon::protocol::{
    AppSeenState, BrowserProfileHandoverReadyEvent, HandoverBlockReason, HandoverBlocker,
    InstanceOwner, InstanceState, LoginState, ProfileHandoverResult, TabInstance,
    DAEMON_EVENT_BROWSER_PROFILE_HANDOVER_READY as BROWSER_PROFILE_HANDOVER_READY_EVENT,
};
pub use ferryx_daemon_client::remote::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY;
use ferryx_foundation::ipc_error::IpcError;
use ferryx_power::activity_lease::{ActivityLease, SocketLease};

/// The legacy headless profile id and the name of its data directory (`browser-profiles/remote-headless`).
pub const HEADLESS_PROFILE_ID: &str = crate::browser::profile_lock::LEGACY_HEADLESS_PROFILE_ID;

/// Display name when the legacy `remote-headless` directory exists with data.
pub const HEADLESS_PROFILE_DISPLAY_NAME: &str =
    crate::browser::profile_lock::LEGACY_HEADLESS_PROFILE_NAME;

/// Built-in default profile id used when a headless open omits `profileId`.
pub const DEFAULT_PROFILE_ID: &str = crate::browser::profile_lock::DEFAULT_BROWSER_PROFILE_ID;

/// Every headless tab's browser id starts with this; desktop tab ids never do.
pub const HEADLESS_BROWSER_ID_PREFIX: &str = "headless-";

/// Emitted on the events socket while an engine install downloads:
/// `{receivedBytes, totalBytes}`.
pub const ENGINE_INSTALL_PROGRESS_EVENT: &str = "browserEngineInstallProgress";

/// Emitted on the events socket when an engine install ends: `{ok: true}`, or
/// `{ok: false, code, message, details}` with the typed `engine_install::InstallError`.
pub const ENGINE_INSTALL_FINISHED_EVENT: &str = "browserEngineInstallFinished";

/// The viewport a headless tab opens with when the caller names none.
pub const DEFAULT_VIEWPORT: (u32, u32) = (1280, 800);

/// The smallest viewport side a headless tab accepts.
const MIN_VIEWPORT_SIDE: u32 = 200;

/// Read-only isolated-world probe checking whether a tab has unsaved user form edits
/// (never extracts or logs any field values).
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
const UNSAVED_FORM_INPUT_PROBE_SCRIPT: &str = r#"(() => {
  try {
    const inputs = document.querySelectorAll('input, textarea, select');
    for (const el of inputs) {
      if (el.disabled) continue;
      const tag = el.tagName;
      if (tag === 'TEXTAREA') {
        if (el.value !== el.defaultValue && el.value.trim().length > 0) return true;
      } else if (tag === 'INPUT') {
        const t = (el.type || 'text').toLowerCase();
        if (t === 'hidden' || t === 'submit' || t === 'button' || t === 'reset' || t === 'image') continue;
        if (t === 'checkbox' || t === 'radio') {
          if (el.checked !== el.defaultChecked) return true;
        } else if (el.value !== el.defaultValue && el.value.length > 0) {
          return true;
        }
      } else if (tag === 'SELECT') {
        for (const opt of el.options) {
          if (opt.selected !== opt.defaultSelected) return true;
        }
      }
    }
    const editables = document.querySelectorAll('[contenteditable=""], [contenteditable="true"], [contenteditable="plaintext-only"]');
    for (const el of editables) {
      if (el.isContentEditable && (el.innerText || '').trim().length > 0 && document.activeElement === el) {
        return true;
      }
    }
    return false;
  } catch (_) {
    return false;
  }
})()"#;

/// The commands a headless tab serves.
const HEADLESS_COMMANDS: [&str; 14] = [
    "navigate",
    "back",
    "forward",
    "reload",
    "click",
    "fill",
    "keypress",
    "scroll",
    "insertText",
    "getState",
    "snapshot",
    "eval",
    "wait",
    "highlight",
];

pub fn is_headless_browser_id(browser_id: &str) -> bool {
    browser_id.starts_with(HEADLESS_BROWSER_ID_PREFIX)
}

/// The sharing scope of a daemon's headless tabs while no desktop app has published one.
pub fn headless_scope() -> DesktopScope {
    DesktopScope {
        workspace_id: HEADLESS_PROFILE_ID.to_string(),
        worktree_slug: String::new(),
    }
}

/// The legacy Chromium user data of headless tabs (`<data>/browser-profiles/remote-headless`).
pub fn headless_profile_dir(data_root: &Path) -> PathBuf {
    crate::browser::data_paths::named_profile_dir(data_root, HEADLESS_PROFILE_ID)
}

/// Whether a headless tab can open, given whether an engine is published for this platform and
/// the version of the engine installed (`None`: none is). An engine that cannot paint off
/// screen is refused with a typed error: a headless tab never falls back to a window.
pub fn engine_readiness(
    published: bool,
    installed: Option<&str>,
) -> Result<(), RemoteBrowserError> {
    let unsupported = |installed: Option<&str>| RemoteBrowserError::EngineOffscreenUnsupported {
        installed: installed.map(str::to_string),
        required: engine_install::FIRST_OFFSCREEN_VERSION.to_string(),
    };
    match installed {
        Some(version) if engine_install::version_supports_offscreen(version) => Ok(()),
        Some(version) => Err(unsupported(Some(version))),
        None if !published => Err(RemoteBrowserError::EngineNotInstalled { installable: false }),
        // Installing the published engine is only offered when it could serve the tab.
        None if engine_install::version_supports_offscreen(engine_install::ENGINE_VERSION) => {
            Err(RemoteBrowserError::EngineNotInstalled { installable: true })
        }
        None => Err(unsupported(None)),
    }
}

/// Parameters for opening a headless tab in a specific browser profile.
#[derive(Debug, Clone, Default)]
pub struct OpenHeadlessTabRequest {
    pub url: String,
    pub viewport: Option<(u32, u32)>,
    /// Logical profile id (`"default"`, `"work"`, `"remote-headless"`, etc.). Defaults to `"default"`.
    pub profile_id: Option<String>,
    /// Optional shared registry tab id associated with this headless instance.
    pub tab_id: Option<String>,
    /// Originating engine of the tab being opened headlessly. System-webview tabs have no
    /// Chromium profile, so opening them headlessly uses the Chromium profile and reports
    /// `LoginState::Separate`.
    pub origin_engine: Option<BrowserEngine>,
    /// True when opened by an agent (local CLI/MCP or `/api/v1/browser/agent`) without an
    /// existing shared `tab_id`: records a device-local `is_agent_tab: true` instance in
    /// `registry.sqlite` so it appears in the machine's `"Agents"` group until the owner keeps it.
    pub is_agent_tab: bool,
}

/// Metadata returned when opening a headless tab in a profile.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenedHeadlessTab {
    pub state: crate::browser::model::BrowserState,
    /// Logical profile id requested (e.g. `"default"`, `"work"`).
    pub profile_id: String,
    /// Effective engine profile key (`profile_id`, or `"remote-headless"` when falling back due
    /// to `appSeen == Old` or an attached unannounced desktop app).
    pub effective_profile_id: String,
    /// Resolved on-disk Chromium profile directory, if `data_root` is configured.
    pub profile_dir: Option<PathBuf>,
    /// Whether logins/cookies are shared with the desktop Chromium engine or separate.
    pub login_state: LoginState,
}

/// Public profile summary served by the daemon (never includes filesystem paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessProfileSummary {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<ProfileOwnerKind>,
    pub login_state: LoginState,
    pub active_tab_count: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_legacy_headless: bool,
}

/// A headless tab's latest page: 32-bit BGRA, `width * 4` bytes per row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadlessFrame {
    pub width: u32,
    pub height: u32,
    /// Monotonic paint sequence from off-screen rendering (0 when unversioned).
    pub sequence: u64,
    pub bgra: Arc<Vec<u8>>,
}

/// What the engine reports of one tab (`tab` is the tab's engine id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadlessTabEvent {
    Address {
        tab: String,
        url: String,
    },
    Title {
        tab: String,
        title: String,
    },
    Loading {
        tab: String,
        loading: bool,
        can_go_back: bool,
        can_go_forward: bool,
        url: Option<String>,
    },
    Closed {
        tab: String,
    },
}

impl HeadlessTabEvent {
    fn tab(&self) -> &str {
        match self {
            Self::Address { tab, .. }
            | Self::Title { tab, .. }
            | Self::Loading { tab, .. }
            | Self::Closed { tab } => tab,
        }
    }
}

pub type TabEvents = Arc<dyn Fn(HeadlessTabEvent) + Send + Sync>;

/// Event callback emitting desktop-directed daemon events (such as `browserProfileHandoverReady`).
pub type HandoverEventSink = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

/// Optional injectable predicate for active agent tab leases (defaults to
/// `crate::browser::agent::runtime::has_active_tab_lease`).
pub type AgentLeaseChecker = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Narrow seam into `BrowserRegistryService` (which lives in `ferryx-remote-gateway`) so
/// `HeadlessBrowserBackend` can read `appSeen`, `profileDirs`, and projected profiles and update
/// device-local `instances` without creating a crate dependency cycle.
pub trait HeadlessRegistryAdapter: Send + Sync {
    fn is_open(&self) -> bool;
    fn remove_instance<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, ()>;
    fn app_seen(&self) -> BoxFuture<'_, Option<AppSeenState>>;
    fn profile_dirs(&self) -> BoxFuture<'_, BTreeMap<String, String>>;
    fn set_profile_dir<'a>(&'a self, profile_id: &'a str, dir_id: &'a str) -> BoxFuture<'a, ()>;
    fn upsert_instance(&self, instance: TabInstance) -> BoxFuture<'_, ()>;
    fn projected_profiles(&self) -> BoxFuture<'_, Vec<(String, String)>>;
}

/// The engine headless tabs run in. Blocking calls are made off the async workers.
pub trait HeadlessEngine: Send + Sync {
    /// Whether a tab can open now; the typed refusal otherwise. Blocking (reads the disk).
    fn readiness(&self) -> Result<(), RemoteBrowserError>;
    /// Opens tab `tab` at `url` with a `viewport` of CSS pixels. Blocking (starts the engine).
    /// `events` receives every tab's events; the first open's is kept for the engine's life.
    fn open(
        &self,
        tab: &str,
        url: &str,
        viewport: (u32, u32),
        events: TabEvents,
    ) -> Result<(), RemoteBrowserError>;
    /// Opens tab `tab` inside Chromium profile `profile_id` backed by `profile_dir`, returning
    /// the engine process PID if known. Blocking.
    fn open_in_profile(
        &self,
        profile_id: &str,
        profile_dir: &Path,
        tab: &str,
        url: &str,
        viewport: (u32, u32),
        events: TabEvents,
    ) -> Result<Option<u32>, RemoteBrowserError> {
        let _ = (profile_id, profile_dir);
        self.open(tab, url, viewport, events)?;
        Ok(None)
    }
    fn close(&self, tab: &str);
    /// Closes every tab of `profile_id` and waits until that profile's engine process has exited
    /// cleanly (flushing cookies and releasing Chromium's profile lock). Blocking.
    fn stop_profile(&self, profile_id: &str) {
        let _ = profile_id;
    }
    /// Returns the OS PID of the engine process serving `profile_id`, if running.
    fn engine_pid(&self, profile_id: &str) -> Option<u32> {
        let _ = profile_id;
        None
    }
    fn navigate(&self, tab: &str, url: &str) -> Result<(), RemoteBrowserError>;
    fn history(&self, tab: &str, forward: bool) -> Result<(), RemoteBrowserError>;
    fn reload(&self, tab: &str) -> Result<(), RemoteBrowserError>;
    /// The tab's latest page, once one was painted.
    fn frame(&self, tab: &str) -> Option<HeadlessFrame>;
    /// The tab's latest painted frame sequence, without touching pixel data.
    fn frame_sequence(&self, tab: &str) -> Option<u64> {
        self.frame(tab).map(|frame| frame.sequence)
    }
    /// Runs a page script and answers its value as JSON text (`undefined` for none).
    fn evaluate<'a>(
        &'a self,
        tab: &'a str,
        script: &'a str,
    ) -> BoxFuture<'a, Result<String, RemoteBrowserError>>;
    /// Runs a login fill script in the isolated world the page cannot read. Blocking.
    fn fill(&self, tab: &str, script: String) -> Result<(), RemoteBrowserError>;
    /// Runs an isolated-world page script and answers its value as JSON text (`undefined` for
    /// none). Defaults to [`Self::evaluate`] for fake/test engines; real engines override with
    /// CDP `Page.createIsolatedWorld` (`cef_backend::eval_isolated`).
    fn evaluate_isolated<'a>(
        &'a self,
        tab: &'a str,
        script: &'a str,
    ) -> BoxFuture<'a, Result<String, RemoteBrowserError>> {
        self.evaluate(tab, script)
    }
    /// Checks whether `tab` currently contains unsaved user form edits that would be lost if
    /// the daemon closed the tab for desktop handover.
    fn has_unsaved_form_input<'a>(
        &'a self,
        tab: &'a str,
    ) -> BoxFuture<'a, Result<bool, RemoteBrowserError>> {
        let _ = tab;
        Box::pin(async { Ok(false) })
    }
    /// Downloads, verifies and installs the published engine; `on_progress` hears
    /// (received, total) archive bytes.
    fn install(
        &self,
        on_progress: Box<dyn FnMut(u64, u64) + Send>,
    ) -> BoxFuture<'_, Result<(), InstallError>>;
}

/// One open headless tab. A remote device's tab holds the gateway's awake lease while it lives.
struct HeadlessTab {
    browser_id: String,
    profile_id: String,
    engine_profile_key: String,
    registry_tab_id: Option<String>,
    login_state: LoginState,
    _awake: Option<SocketLease>,
}

/// Per-profile headless engine ownership state.
struct ProfileEngineState {
    profile_id: String,
    engine_profile_key: String,
    profile_dir: PathBuf,
    lock: Option<Arc<Mutex<ProfileOwnerLock>>>,
    engine_pid: Option<u32>,
    handover_pending: bool,
}

/// Where the engine install stands, for a client that missed its events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineInstallStatus {
    /// An install runs now.
    pub installing: bool,
    /// The outcome of the last install this daemon ran, if one ended.
    pub last: Option<Result<(), InstallError>>,
}

/// RAII guard tracking one attached desktop app stream on the daemon. Dropping it decrements
/// the attached count without launching any headless engines.
pub struct AttachedDesktopGuard {
    shared: Weak<Shared>,
    lock_aware: bool,
}

impl Drop for AttachedDesktopGuard {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            shared.attached_desktop_count.fetch_sub(1, Ordering::AcqRel);
            if !self.lock_aware {
                shared
                    .unannounced_desktop_count
                    .fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

struct Shared {
    engine: Arc<dyn HeadlessEngine>,
    manager: Arc<BrowserManager>,
    remote_service: Arc<BrowserRemoteService>,
    data_root: Option<PathBuf>,
    registry: Mutex<Option<Arc<dyn HeadlessRegistryAdapter>>>,
    event_sink: Mutex<Option<HandoverEventSink>>,
    agent_lease_checker: Mutex<Option<AgentLeaseChecker>>,
    /// Per-profile async operation mutexes serializing open, close, and handover per profile.
    profile_op_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Active daemon-owned profiles keyed by `engine_profile_key`.
    profiles: Mutex<HashMap<String, ProfileEngineState>>,
    /// Engine tab id (the session's webview label) -> tab.
    tabs: Mutex<HashMap<String, HeadlessTab>>,
    /// Test/runtime overrides for `profileDirs` and `appSeen` when no SQLite registry is attached.
    profile_dir_overrides: Mutex<BTreeMap<String, String>>,
    app_seen_override: Mutex<Option<AppSeenState>>,
    bundled_app_lock_aware: AtomicBool,
    attached_desktop_count: AtomicUsize,
    unannounced_desktop_count: AtomicUsize,
    unannounced_override: AtomicBool,
    /// Earliest scheduled handover lease-expiry wakeup timestamp (dedups timer tasks).
    handover_wakeup: Mutex<Option<Instant>>,
    installing: AtomicBool,
    last_install: Mutex<Option<Result<(), InstallError>>>,
}

impl Shared {
    /// Runs one synchronous engine call on a blocking thread: the engine's calls cross into
    /// the browser process and must not stall an async worker.
    async fn on_engine<T: Send + 'static>(
        &self,
        call: impl FnOnce(&dyn HeadlessEngine) -> Result<T, RemoteBrowserError> + Send + 'static,
    ) -> Result<T, RemoteBrowserError> {
        let engine = Arc::clone(&self.engine);
        ferryx_foundation::blocking::run_blocking(move || Ok(call(engine.as_ref())))
            .await
            .unwrap_or_else(|error| Err(RemoteBrowserError::ExecutionFailed(error.message)))
    }

    fn profile_op_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.profile_op_locks.lock();
        Arc::clone(
            locks
                .entry(key.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn emit_event(&self, event: &str, payload: serde_json::Value) {
        let sink = self.event_sink.lock().clone();
        if let Some(sink) = sink {
            sink(event, payload);
        }
    }

    fn has_unannounced_attached_app(&self) -> bool {
        self.unannounced_override.load(Ordering::Acquire)
            || self.unannounced_desktop_count.load(Ordering::Acquire) > 0
    }

    fn has_agent_lease(&self, browser_id: &str) -> bool {
        if let Some(checker) = self.agent_lease_checker.lock().clone() {
            if checker(browser_id) {
                return true;
            }
        }
        crate::browser::agent::runtime::has_active_tab_lease(browser_id)
    }

    fn events(self: &Arc<Self>) -> TabEvents {
        let shared: Weak<Self> = Arc::downgrade(self);
        Arc::new(move |event: HeadlessTabEvent| {
            if let Some(shared) = shared.upgrade() {
                shared.on_event(event);
            }
        })
    }

    fn on_event(self: &Arc<Self>, event: HeadlessTabEvent) {
        let tab = event.tab().to_string();
        let Some((browser_id, engine_profile_key, registry_tab_id)) =
            self.tabs.lock().get(&tab).map(|open| {
                (
                    open.browser_id.clone(),
                    open.engine_profile_key.clone(),
                    open.registry_tab_id.clone(),
                )
            })
        else {
            return;
        };
        let manager = &self.manager;
        // A navigation queued while the tab opened can report the replaced page late.
        let superseded =
            |load: EngineLoadEvent<'_>| manager.drops_superseded_engine_event(&browser_id, load);
        let updated = match event {
            HeadlessTabEvent::Address { url, .. } => {
                if superseded(EngineLoadEvent::Address(&url)) {
                    return;
                }
                manager
                    .update_navigation_state(&browser_id, Some(url), None, None, None, None, None)
                    .map(drop)
            }
            HeadlessTabEvent::Title { title, .. } => manager
                .update_navigation_state(&browser_id, None, Some(title), None, None, None, None)
                .map(drop),
            HeadlessTabEvent::Loading {
                loading: true,
                can_go_back,
                can_go_forward,
                ..
            } => {
                if superseded(EngineLoadEvent::Started) {
                    return;
                }
                // A main-frame load is a new document: refs observed on the last one go stale.
                manager
                    .begin_engine_load(&browser_id, can_go_back, can_go_forward)
                    .map(drop)
            }
            HeadlessTabEvent::Loading {
                loading: false,
                can_go_back,
                can_go_forward,
                url,
                ..
            } => {
                if superseded(EngineLoadEvent::Finished(url.as_deref())) {
                    return;
                }
                manager
                    .update_navigation_state(
                        &browser_id,
                        None,
                        None,
                        Some(false),
                        Some(can_go_back),
                        Some(can_go_forward),
                        None,
                    )
                    .map(drop)
            }
            HeadlessTabEvent::Closed { .. } => {
                self.forget(&tab);
                // Reap idle profile lock or notify pending handover asynchronously.
                let shared = Arc::clone(self);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(ferryx_foundation::task::boxed(async move {
                        if let Some(tid) = registry_tab_id {
                            let registry = shared.registry.lock().clone();
                            if let Some(registry) = registry.filter(|r| r.is_open()) {
                                let _ = registry.remove_instance(&tid).await;
                            }
                        }
                        shared.cleanup_profile_if_empty(&engine_profile_key).await;
                        shared.reevaluate_pending_handovers().await;
                    }));
                } else {
                    self.cleanup_profile_if_empty_sync(&engine_profile_key);
                }
                Ok(())
            }
        };
        if let Err(error) = updated {
            tracing::debug!(%browser_id, %error, "a headless tab event found no session");
        }
    }

    /// Drops a tab's session, agent leases, engine caches, and its awake lease.
    fn forget(&self, tab: &str) -> Option<HeadlessTab> {
        let open = self.tabs.lock().remove(tab)?;
        self.manager.remove_session(&open.browser_id);
        crate::browser::agent::runtime::tab_closed(&open.browser_id);
        #[cfg(all(
            feature = "desktop",
            any(target_os = "windows", target_os = "macos", target_os = "linux")
        ))]
        crate::browser::agent::cef_backend::forget(tab);
        Some(open)
    }

    fn tab_of(&self, browser_id: &str) -> Option<(String, String, Option<String>)> {
        self.tabs
            .lock()
            .iter()
            .find(|(_, open)| open.browser_id == browser_id)
            .map(|(tab, open)| {
                (
                    tab.clone(),
                    open.engine_profile_key.clone(),
                    open.registry_tab_id.clone(),
                )
            })
    }

    async fn readiness(&self) -> Result<(), RemoteBrowserError> {
        let engine = Arc::clone(&self.engine);
        ferryx_foundation::blocking::run_blocking(move || Ok(engine.readiness()))
            .await
            .unwrap_or_else(|error| Err(RemoteBrowserError::ExecutionFailed(error.message)))
    }

    async fn effective_app_seen(&self) -> AppSeenState {
        if let Some(overridden) = *self.app_seen_override.lock() {
            return overridden;
        }
        let registry = self.registry.lock().clone();
        if let Some(registry) = registry.filter(|r| r.is_open()) {
            if let Some(state) = registry.app_seen().await {
                return state;
            }
        }
        AppSeenState::None
    }

    async fn known_profile_dirs(&self) -> BTreeMap<String, String> {
        let mut dirs = self.profile_dir_overrides.lock().clone();
        let registry = self.registry.lock().clone();
        if let Some(registry) = registry.filter(|r| r.is_open()) {
            for (profile_id, dir_id) in registry.profile_dirs().await {
                dirs.entry(profile_id).or_insert(dir_id);
            }
        }
        dirs
    }

    async fn resolve_profile_target(
        &self,
        requested_profile_id: &str,
        origin_engine: Option<BrowserEngine>,
    ) -> Result<(String, Option<PathBuf>, LoginState), RemoteBrowserError> {
        if !is_safe_profile_dir_segment(requested_profile_id)
            || requested_profile_id.eq_ignore_ascii_case("private")
        {
            return Err(RemoteBrowserError::InvalidRequest(format!(
                "invalid headless profileId: '{requested_profile_id}'"
            )));
        }

        let app_seen = self.effective_app_seen().await;
        let known_dirs = self.known_profile_dirs().await;
        let legacy_desktop_data_detected = if app_seen == AppSeenState::None {
            if let Some(root) = self.data_root.clone() {
                let known_clone = known_dirs.clone();
                ferryx_foundation::blocking::run_blocking(move || {
                    Ok(detect_legacy_desktop_browser_data(&root, &known_clone))
                })
                .await
                .unwrap_or(false)
            } else {
                false
            }
        } else {
            false
        };

        let decision = decide_real_profile_access(RealProfilePolicyInput {
            app_seen,
            unannounced_app_attached: self.has_unannounced_attached_app(),
            legacy_desktop_data_detected,
            bundled_app_lock_aware: self.bundled_app_lock_aware.load(Ordering::Acquire),
            tab_origin_engine: origin_engine,
        });

        if !decision.use_real_profile {
            let dir = self.data_root.as_deref().map(headless_profile_dir);
            return Ok((HEADLESS_PROFILE_ID.to_string(), dir, LoginState::Separate));
        }

        if requested_profile_id == HEADLESS_PROFILE_ID {
            let dir = self.data_root.as_deref().map(headless_profile_dir);
            return Ok((HEADLESS_PROFILE_ID.to_string(), dir, decision.login_state));
        }

        let dir_id = match known_dirs.get(requested_profile_id) {
            Some(mapped) => mapped.clone(),
            None => {
                let fallback = requested_profile_id.to_string();
                let registry = self.registry.lock().clone();
                if let Some(registry) = registry.filter(|r| r.is_open()) {
                    let _ = registry
                        .set_profile_dir(requested_profile_id, &fallback)
                        .await;
                }
                fallback
            }
        };

        let profile_dir = match self.data_root.clone() {
            Some(root) => {
                let dir_id_clone = dir_id.clone();
                let resolved = ferryx_foundation::blocking::run_blocking(move || {
                    resolve_profile_storage_dir(&root, &dir_id_clone).map_err(|error| {
                        IpcError::new(
                            ferryx_foundation::ipc_error::IpcErrorCode::InvalidArgument,
                            error.to_string(),
                        )
                    })
                })
                .await
                .map_err(|error| RemoteBrowserError::InvalidRequest(error.message))?;
                Some(resolved)
            }
            None => None,
        };

        Ok((
            requested_profile_id.to_string(),
            profile_dir,
            decision.login_state,
        ))
    }

    async fn cleanup_profile_if_empty(&self, engine_profile_key: &str) {
        let op_lock = self.profile_op_lock(engine_profile_key);
        let _guard = op_lock.lock().await;
        let still_has_tabs = self
            .tabs
            .lock()
            .values()
            .any(|tab| tab.engine_profile_key == engine_profile_key);
        if still_has_tabs {
            return;
        }
        let removed = self.profiles.lock().remove(engine_profile_key);
        let Some(state) = removed else {
            return;
        };
        let stop_key = state.engine_profile_key.clone();
        let _ = self
            .on_engine(move |engine| {
                engine.stop_profile(&stop_key);
                Ok(())
            })
            .await;
        if let Some(lock) = state.lock {
            let _ = ferryx_foundation::blocking::run_blocking(move || {
                drop(lock);
                Ok(())
            })
            .await;
        }
        if state.handover_pending {
            self.emit_event(
                BROWSER_PROFILE_HANDOVER_READY_EVENT,
                serde_json::json!({ "profileId": state.profile_id }),
            );
        }
    }

    fn cleanup_profile_if_empty_sync(&self, engine_profile_key: &str) {
        let still_has_tabs = self
            .tabs
            .lock()
            .values()
            .any(|tab| tab.engine_profile_key == engine_profile_key);
        if still_has_tabs {
            return;
        }
        if let Some(state) = self.profiles.lock().remove(engine_profile_key) {
            self.engine.stop_profile(&state.engine_profile_key);
            drop(state.lock);
            if state.handover_pending {
                self.emit_event(
                    BROWSER_PROFILE_HANDOVER_READY_EVENT,
                    serde_json::json!({ "profileId": state.profile_id }),
                );
            }
        }
    }

    /// Inspects every tab belonging to `engine_profile_key` for all four handover blockers:
    /// driver lease, agent lease, active screencast viewer, and unsaved form input.
    async fn inspect_profile_blockers(
        &self,
        engine_profile_key: &str,
    ) -> (Vec<HandoverBlocker>, Option<Instant>) {
        let tabs: Vec<(String, String, Option<String>)> = self
            .tabs
            .lock()
            .iter()
            .filter(|(_, open)| open.engine_profile_key == engine_profile_key)
            .map(|(tab_label, open)| {
                (
                    tab_label.clone(),
                    open.browser_id.clone(),
                    open.registry_tab_id.clone(),
                )
            })
            .collect();

        let mut blockers = Vec::new();
        let mut earliest_expiry: Option<Instant> = None;
        let browser_ids: Vec<String> = tabs.iter().map(|(_, bid, _)| bid.clone()).collect();

        for (tab_label, browser_id, tab_id) in tabs {
            let mut reasons = Vec::new();

            if let Some(driver_lease) = self
                .remote_service
                .driver_broker()
                .current_lease(&browser_id)
            {
                reasons.push(HandoverBlockReason::DriverLease);
                earliest_expiry = Some(match earliest_expiry {
                    Some(prev) => prev.min(driver_lease.expires_at),
                    None => driver_lease.expires_at,
                });
            }

            if self.has_agent_lease(&browser_id) {
                reasons.push(HandoverBlockReason::AgentLease);
            }

            if self.remote_service.subscriber_count(&browser_id) > 0 {
                reasons.push(HandoverBlockReason::ActiveViewer);
            }

            if self
                .engine
                .has_unsaved_form_input(&tab_label)
                .await
                .unwrap_or(false)
            {
                reasons.push(HandoverBlockReason::UnsavedFormInput);
            }

            if !reasons.is_empty() {
                blockers.push(HandoverBlocker {
                    browser_id,
                    tab_id,
                    reasons,
                });
            }
        }

        if let Some(agent_expiry) =
            crate::browser::agent::runtime::next_tab_lease_expiry_for(&browser_ids)
        {
            earliest_expiry = Some(match earliest_expiry {
                Some(prev) => prev.min(agent_expiry),
                None => agent_expiry,
            });
        }

        (blockers, earliest_expiry)
    }

    fn schedule_handover_wakeup(self: &Arc<Self>, at: Instant) {
        let should_spawn = {
            let mut slot = self.handover_wakeup.lock();
            match *slot {
                Some(existing) if existing <= at => false,
                _ => {
                    *slot = Some(at);
                    true
                }
            }
        };
        if !should_spawn {
            return;
        }
        let shared = Arc::clone(self);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(ferryx_foundation::task::boxed(async move {
                tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
                {
                    let mut slot = shared.handover_wakeup.lock();
                    if *slot == Some(at) {
                        *slot = None;
                    }
                }
                shared.reevaluate_pending_handovers().await;
            }));
        }
    }

    async fn reevaluate_pending_handovers(self: &Arc<Self>) {
        let pending_keys: Vec<String> = self
            .profiles
            .lock()
            .iter()
            .filter(|(_, state)| state.handover_pending)
            .map(|(key, _)| key.clone())
            .collect();

        for key in pending_keys {
            let op_lock = self.profile_op_lock(&key);
            let _guard = op_lock.lock().await;
            let profile_id = match self.profiles.lock().get(&key) {
                Some(state) if state.handover_pending => state.profile_id.clone(),
                _ => continue,
            };
            let (blockers, earliest_expiry) = self.inspect_profile_blockers(&key).await;
            if blockers.is_empty() {
                if let Some(state) = self.profiles.lock().get_mut(&key) {
                    state.handover_pending = false;
                }
                self.emit_event(
                    BROWSER_PROFILE_HANDOVER_READY_EVENT,
                    serde_json::json!({ "profileId": profile_id }),
                );
            } else if let Some(at) = earliest_expiry {
                self.schedule_handover_wakeup(at);
            }
        }
    }
}

/// The daemon's headless browser.
pub struct HeadlessBrowserBackend {
    shared: Arc<Shared>,
    service: Arc<InProcessBrowserServiceBackend>,
}

impl HeadlessBrowserBackend {
    pub fn new(engine: Arc<dyn HeadlessEngine>) -> Arc<Self> {
        Self::construct(engine, None)
    }

    /// Creates a headless browser backed by `engine` and storing real profile directories /
    /// `<profile dir>/ferryx-owner.lock` files under `data_root`.
    pub fn with_data_root(engine: Arc<dyn HeadlessEngine>, data_root: PathBuf) -> Arc<Self> {
        Self::construct(engine, Some(data_root))
    }

    fn construct(engine: Arc<dyn HeadlessEngine>, data_root: Option<PathBuf>) -> Arc<Self> {
        let manager = Arc::new(BrowserManager::new());
        let remote_service = Arc::new(BrowserRemoteService::with_snapshot_source(
            (*manager).clone(),
            Arc::new(RemoteDriverBroker::new()),
            Arc::new(HeadlessFrameSource::new(Arc::clone(&engine))),
        ));
        let service = Arc::new(InProcessBrowserServiceBackend::new(
            Arc::clone(&remote_service),
            Arc::clone(&manager),
        ));
        let shared = Arc::new(Shared {
            engine,
            manager,
            remote_service,
            data_root,
            registry: Mutex::new(None),
            event_sink: Mutex::new(None),
            agent_lease_checker: Mutex::new(None),
            profile_op_locks: Mutex::new(HashMap::new()),
            profiles: Mutex::new(HashMap::new()),
            tabs: Mutex::new(HashMap::new()),
            profile_dir_overrides: Mutex::new(BTreeMap::new()),
            app_seen_override: Mutex::new(None),
            bundled_app_lock_aware: AtomicBool::new(false),
            attached_desktop_count: AtomicUsize::new(0),
            unannounced_desktop_count: AtomicUsize::new(0),
            unannounced_override: AtomicBool::new(false),
            handover_wakeup: Mutex::new(None),
            installing: AtomicBool::new(false),
            last_install: Mutex::new(None),
        });
        #[cfg(all(
            feature = "desktop",
            any(target_os = "windows", target_os = "macos", target_os = "linux")
        ))]
        service.set_executor(Arc::new(HeadlessCommandExecutor {
            shared: Arc::clone(&shared),
        }));
        Arc::new(Self { shared, service })
    }

    /// The headless browser of a daemon whose app data lives under `data_root`.
    #[cfg(all(
        feature = "desktop",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    ))]
    pub fn with_cef(data_root: PathBuf) -> Arc<Self> {
        Self::with_data_root(
            Arc::new(cef::CefHeadlessEngine {
                data_root: data_root.clone(),
            }),
            data_root,
        )
    }

    /// Attaches the daemon's browser registry so headless profile opens consult `profileDirs`
    /// and `appSeen` and update device-local `instances`.
    pub fn set_registry(&self, registry: Arc<dyn HeadlessRegistryAdapter>) {
        *self.shared.registry.lock() = Some(registry);
    }

    /// Installs the event sink used to emit `browserProfileHandoverReady` to the desktop.
    pub fn set_event_sink(&self, sink: HandoverEventSink) {
        *self.shared.event_sink.lock() = Some(sink);
    }

    /// Configures whether the desktop app bundled with this daemon obeys `ferryx-owner.lock`.
    pub fn set_bundled_app_lock_aware(&self, aware: bool) {
        self.shared
            .bundled_app_lock_aware
            .store(aware, Ordering::Release);
    }

    /// Overrides `appSeen` for testing or when no SQLite registry is attached.
    pub fn set_app_seen_override(&self, state: Option<AppSeenState>) {
        *self.shared.app_seen_override.lock() = state;
    }

    /// Maps `profile_id` -> `dir_id` in memory (used by tests or when no SQLite registry is attached).
    pub fn set_profile_dir_override(
        &self,
        profile_id: impl Into<String>,
        dir_id: impl Into<String>,
    ) {
        self.shared
            .profile_dir_overrides
            .lock()
            .insert(profile_id.into(), dir_id.into());
    }

    /// Installs an extra agent-lease predicate (used in isolated unit tests).
    pub fn set_agent_lease_checker(&self, checker: Option<AgentLeaseChecker>) {
        *self.shared.agent_lease_checker.lock() = checker;
    }

    /// Overrides whether an attached desktop app without lock support is currently connected.
    pub fn set_unannounced_app_attached(&self, attached: bool) {
        self.shared
            .unannounced_override
            .store(attached, Ordering::Release);
    }

    /// Tracks one attached desktop event stream. Dropping the guard records desktop detach
    /// without starting any headless engines.
    pub fn track_attached_desktop(&self, lock_aware: bool) -> AttachedDesktopGuard {
        self.shared
            .attached_desktop_count
            .fetch_add(1, Ordering::AcqRel);
        if !lock_aware {
            self.shared
                .unannounced_desktop_count
                .fetch_add(1, Ordering::AcqRel);
        }
        AttachedDesktopGuard {
            shared: Arc::downgrade(&self.shared),
            lock_aware,
        }
    }

    /// The tabs, viewers, frames and commands of this backend, served as any browser backend.
    /// Re-evaluates pending profile handovers automatically when a headless viewer unsubscribes
    /// or a remote driver lease is released.
    pub fn service(&self) -> Arc<dyn RemoteBrowserBackend> {
        Arc::new(HeadlessServiceProxy {
            inner: Arc::clone(&self.service),
            shared: Arc::clone(&self.shared),
        }) as Arc<dyn RemoteBrowserBackend>
    }

    /// The underlying remote service (viewers + per-tab driver broker) for headless tabs.
    pub fn remote_service(&self) -> &Arc<BrowserRemoteService> {
        &self.shared.remote_service
    }

    /// The headless tab session manager shared with [`DaemonBrowserAgentHost`].
    pub fn manager(&self) -> &Arc<BrowserManager> {
        &self.shared.manager
    }

    #[cfg(all(
        feature = "desktop",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    ))]
    pub(crate) fn engine(&self) -> &Arc<dyn HeadlessEngine> {
        &self.shared.engine
    }

    pub async fn readiness(&self) -> Result<(), RemoteBrowserError> {
        self.shared.readiness().await
    }

    /// Returns the engine profile keys currently owned by this daemon.
    pub fn owned_profile_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.shared.profiles.lock().keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Returns the recorded engine PID for an active daemon-owned profile, if known.
    pub fn profile_engine_pid(&self, profile_id: &str) -> Option<u32> {
        self.shared
            .profiles
            .lock()
            .get(profile_id)
            .and_then(|state| state.engine_pid)
    }

    /// Returns the active on-disk profile directory held by the daemon for `profile_id`, if any.
    pub fn active_profile_dir(&self, profile_id: &str) -> Option<PathBuf> {
        self.shared
            .profiles
            .lock()
            .get(profile_id)
            .filter(|state| !state.profile_dir.as_os_str().is_empty())
            .map(|state| state.profile_dir.clone())
    }

    /// Returns `(profile_id, login_state)` for an open headless tab, if owned by this backend.
    pub fn tab_profile_info(&self, browser_id: &str) -> Option<(String, LoginState)> {
        self.shared
            .tabs
            .lock()
            .values()
            .find(|open| open.browser_id == browser_id)
            .map(|open| (open.profile_id.clone(), open.login_state))
    }

    /// Opens a headless tab at `url` (a remote caller's: `file:` and other schemes are refused)
    /// in the default profile. When `awake` is given, the tab takes a lease of it once it has
    /// opened, and holds it while it lives; a refused or failed open never takes one.
    pub async fn open_tab(
        &self,
        url: &str,
        viewport: (u32, u32),
        awake: Option<&ActivityLease>,
    ) -> Result<RemoteBrowserSessionSummary, RemoteBrowserError> {
        let opened = self
            .open_tab_in_profile(
                OpenHeadlessTabRequest {
                    url: url.to_string(),
                    viewport: Some(viewport),
                    profile_id: None,
                    tab_id: None,
                    origin_engine: None,
                    is_agent_tab: false,
                },
                awake,
                BrowserSecurityContext::Remote,
            )
            .await?;
        Ok(RemoteBrowserSessionSummary {
            browser_id: opened.state.browser_id,
            title: None,
            url: Some(opened.state.url),
            visible: true,
        })
    }

    /// Opens a headless tab at `url` validated under `context` (`Local` for the local browser
    /// agent service, `Remote` for gateway clients) and returns the full [`BrowserState`].
    pub async fn open_tab_with_context(
        &self,
        url: &str,
        viewport: (u32, u32),
        awake: Option<&ActivityLease>,
        context: BrowserSecurityContext,
    ) -> Result<crate::browser::model::BrowserState, RemoteBrowserError> {
        let opened = self
            .open_tab_in_profile(
                OpenHeadlessTabRequest {
                    url: url.to_string(),
                    viewport: Some(viewport),
                    profile_id: None,
                    tab_id: None,
                    origin_engine: None,
                    is_agent_tab: false,
                },
                awake,
                context,
            )
            .await?;
        Ok(opened.state)
    }

    /// Opens a headless tab in the requested `profileId` (defaulting to `"default"`), resolving
    /// `cef_profile_dir(root, profileDirs[profileId])`, enforcing `<profile dir>/ferryx-owner.lock`
    /// and `appSeen` safety, and returning the effective profile + `loginState`.
    pub async fn open_tab_in_profile(
        &self,
        request: OpenHeadlessTabRequest,
        awake: Option<&ActivityLease>,
        context: BrowserSecurityContext,
    ) -> Result<OpenedHeadlessTab, RemoteBrowserError> {
        let url = validate_url_with_context(&request.url, context).map_err(manager_error)?;
        let requested_profile_id = request
            .profile_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .unwrap_or(DEFAULT_PROFILE_ID)
            .to_string();
        self.shared.readiness().await?;

        let (engine_profile_key, profile_dir, login_state) = self
            .shared
            .resolve_profile_target(&requested_profile_id, request.origin_engine)
            .await?;

        let op_lock = self.shared.profile_op_lock(&engine_profile_key);
        let _profile_guard = op_lock.lock().await;

        // Ensure the daemon holds `<profile dir>/ferryx-owner.lock` for this profile before
        // opening any engine tab.
        let mut acquired_fresh_profile = false;
        let has_profile_entry = self
            .shared
            .profiles
            .lock()
            .contains_key(&engine_profile_key);
        if !has_profile_entry {
            let lock = if let Some(dir) = profile_dir.clone() {
                let lock_profile = requested_profile_id.clone();
                let acquired = ferryx_foundation::blocking::run_blocking(move || {
                    Ok(ProfileOwnerLock::try_acquire(
                        &dir,
                        ProfileOwnerKind::Daemon,
                        None,
                    ))
                })
                .await
                .unwrap_or_else(|error| Err(ProfileLockError::Io(error.message)));
                match acquired {
                    Ok(lock) => Some(Arc::new(Mutex::new(lock))),
                    Err(ProfileLockError::Held { holder }) => {
                        let owner = holder
                            .map(|h| h.owner.as_str().to_string())
                            .unwrap_or_else(|| "other".to_string());
                        return Err(RemoteBrowserError::ProfileInUse {
                            profile_id: lock_profile,
                            owner,
                        });
                    }
                    Err(ProfileLockError::InvalidProfileId(id)) => {
                        return Err(RemoteBrowserError::InvalidRequest(format!(
                            "invalid profile id: {id}"
                        )));
                    }
                    Err(error) => {
                        return Err(RemoteBrowserError::ExecutionFailed(error.to_string()));
                    }
                }
            } else {
                None
            };
            self.shared.profiles.lock().insert(
                engine_profile_key.clone(),
                ProfileEngineState {
                    profile_id: requested_profile_id.clone(),
                    engine_profile_key: engine_profile_key.clone(),
                    profile_dir: profile_dir.clone().unwrap_or_default(),
                    lock,
                    engine_pid: None,
                    handover_pending: false,
                },
            );
            acquired_fresh_profile = true;
        }

        let scope = headless_scope();
        let (width, height) = clamp_viewport(request.viewport.unwrap_or(DEFAULT_VIEWPORT));
        let parsed_profile = BrowserProfileId::from_id(&requested_profile_id);
        let state = match self.shared.manager.register_session(CreateBrowserRequest {
            browser_id: Some(format!(
                "{HEADLESS_BROWSER_ID_PREFIX}{}",
                uuid::Uuid::new_v4()
            )),
            workspace_id: Some(scope.workspace_id.clone()),
            worktree_path: (!scope.worktree_slug.is_empty()).then(|| scope.worktree_slug.clone()),
            url: url.clone(),
            profile: parsed_profile,
            zoom_factor: None,
            bounds: Some(LogicalRect {
                x: 0.0,
                y: 0.0,
                width: f64::from(width),
                height: f64::from(height),
            }),
            visible: Some(true),
        }) {
            Ok(state) => state,
            Err(error) => {
                if acquired_fresh_profile {
                    let removed = self.shared.profiles.lock().remove(&engine_profile_key);
                    if let Some(removed) = removed {
                        if let Some(lock) = removed.lock {
                            let _ = ferryx_foundation::blocking::run_blocking(move || {
                                drop(lock);
                                Ok(())
                            })
                            .await;
                        }
                    }
                }
                return Err(manager_error(error));
            }
        };
        let state = self
            .shared
            .manager
            .set_engine(&state.browser_id, BrowserEngine::Chromium)
            .unwrap_or(state);
        let tab = state.webview_label.clone();

        // Agent-opened tabs without a shared `tab_id` register a device-local `is_agent_tab: true`
        // instance keyed by their `browser_id` so they appear in the machine's "Agents" group and
        // clean up automatically when closed.
        let is_agent_instance = request.is_agent_tab && request.tab_id.is_none();
        let registry_tab_id = request
            .tab_id
            .clone()
            .or_else(|| is_agent_instance.then(|| state.browser_id.clone()));

        // Registered before the engine opens it, so events from its first load are routed.
        self.shared.tabs.lock().insert(
            tab.clone(),
            HeadlessTab {
                browser_id: state.browser_id.clone(),
                profile_id: requested_profile_id.clone(),
                engine_profile_key: engine_profile_key.clone(),
                registry_tab_id: registry_tab_id.clone(),
                login_state,
                _awake: None,
            },
        );

        let engine = Arc::clone(&self.shared.engine);
        let events = self.shared.events();
        let (open_key, open_dir, open_tab, open_url) = (
            engine_profile_key.clone(),
            profile_dir.clone().unwrap_or_default(),
            tab.clone(),
            url.clone(),
        );
        let opened = ferryx_foundation::blocking::run_blocking(move || {
            Ok(engine.open_in_profile(
                &open_key,
                &open_dir,
                &open_tab,
                &open_url,
                (width, height),
                events,
            ))
        })
        .await
        .unwrap_or_else(|error| Err(RemoteBrowserError::ExecutionFailed(error.message)));

        let engine_pid = match opened {
            Ok(pid) => pid,
            Err(error) => {
                // The engine may have created its side of the tab before failing: close it too.
                let closing = tab.clone();
                let _ = self
                    .shared
                    .on_engine(move |engine| {
                        engine.close(&closing);
                        Ok(())
                    })
                    .await;
                self.shared.forget(&tab);
                let still_has_tabs = self
                    .shared
                    .tabs
                    .lock()
                    .values()
                    .any(|t| t.engine_profile_key == engine_profile_key);
                if !still_has_tabs {
                    let removed = self.shared.profiles.lock().remove(&engine_profile_key);
                    if let Some(removed) = removed {
                        let stop_key = removed.engine_profile_key.clone();
                        let _ = self
                            .shared
                            .on_engine(move |engine| {
                                engine.stop_profile(&stop_key);
                                Ok(())
                            })
                            .await;
                        if let Some(lock) = removed.lock {
                            let _ = ferryx_foundation::blocking::run_blocking(move || {
                                drop(lock);
                                Ok(())
                            })
                            .await;
                        }
                    }
                }
                return Err(error);
            }
        };

        // Record the live engine PID inside `<profile dir>/ferryx-owner.lock`.
        let effective_pid =
            engine_pid.or_else(|| self.shared.engine.engine_pid(&engine_profile_key));
        if let Some(pid) = effective_pid {
            let lock_arc = {
                let mut profiles = self.shared.profiles.lock();
                profiles.get_mut(&engine_profile_key).and_then(|entry| {
                    entry.engine_pid = Some(pid);
                    entry.lock.clone()
                })
            };
            if let Some(lock_arc) = lock_arc {
                let _ = ferryx_foundation::blocking::run_blocking(move || {
                    let _ = lock_arc.lock().update_engine_pid(Some(pid));
                    Ok(())
                })
                .await;
            }
        }

        // A tab the engine already closed again holds nothing.
        if let Some(open) = self.shared.tabs.lock().get_mut(&tab) {
            open._awake = awake.map(ActivityLease::attach);
        }

        // Track device-local live instance in `registry.sqlite` for shared tabs and agent-opened
        // tabs (`is_agent_tab: true`). Private profiles are never persisted.
        if let Some(tid) = registry_tab_id {
            if !BrowserProfileId::from_id(&requested_profile_id)
                .is_some_and(|profile| profile.is_private())
            {
                let registry = self.shared.registry.lock().clone();
                if let Some(registry) = registry.filter(|r| r.is_open()) {
                    let _ = registry
                        .upsert_instance(TabInstance {
                            tab_id: tid,
                            browser_id: state.browser_id.clone(),
                            owner: InstanceOwner::Headless,
                            state: InstanceState::Live,
                            is_agent_tab: is_agent_instance,
                            profile_id: Some(requested_profile_id.clone()),
                            url: Some(state.url.clone()),
                            title: state.title.clone(),
                            updated_at: 0,
                        })
                        .await;
                }
            }
        }

        Ok(OpenedHeadlessTab {
            state,
            profile_id: requested_profile_id,
            effective_profile_id: engine_profile_key,
            profile_dir,
            login_state,
        })
    }

    /// Requests safe handover of `profile_id` from the daemon to the desktop app.
    ///
    /// - If no tab in `profile_id` has an active driver lease, agent lease, active viewer, or
    ///   unsaved form input: closes all headless tabs in that profile, waits for the profile's
    ///   engine process to exit cleanly (flushing cookies), releases `<profile dir>/ferryx-owner.lock`,
    ///   and returns [`ProfileHandoverResult::HandedOver`].
    /// - If any tab is in use: keeps the profile alive, marks handover pending, schedules a
    ///   timed wakeup if blocked on expiring leases, and returns [`ProfileHandoverResult::InUse`].
    ///   When the last blocker ends, emits [`BROWSER_PROFILE_HANDOVER_READY_EVENT`].
    pub async fn request_profile_handover(
        &self,
        profile_id: &str,
    ) -> Result<ProfileHandoverResult, RemoteBrowserError> {
        let profile_id = profile_id.trim();
        if !is_safe_profile_dir_segment(profile_id) || profile_id.eq_ignore_ascii_case("private") {
            return Err(RemoteBrowserError::InvalidRequest(format!(
                "invalid profileId for handover: '{profile_id}'"
            )));
        }

        let op_lock = self.shared.profile_op_lock(profile_id);
        let _guard = op_lock.lock().await;

        let owns_profile = self.shared.profiles.lock().contains_key(profile_id);
        if !owns_profile {
            return Ok(ProfileHandoverResult::HandedOver {
                profile_id: profile_id.to_string(),
                closed_browser_ids: Vec::new(),
                closed_tab_ids: Vec::new(),
            });
        }

        let (blocking_tabs, earliest_expiry) =
            self.shared.inspect_profile_blockers(profile_id).await;
        if !blocking_tabs.is_empty() {
            if let Some(entry) = self.shared.profiles.lock().get_mut(profile_id) {
                entry.handover_pending = true;
            }
            if let Some(at) = earliest_expiry {
                self.shared.schedule_handover_wakeup(at);
            }
            return Ok(ProfileHandoverResult::InUse {
                profile_id: profile_id.to_string(),
                blocking_tabs,
            });
        }

        // Profile is completely idle: close every tab, stop engine cleanly, release lock.
        let closing_tabs: Vec<(String, String, Option<String>)> = self
            .shared
            .tabs
            .lock()
            .iter()
            .filter(|(_, open)| open.engine_profile_key == profile_id)
            .map(|(tab_label, open)| {
                (
                    tab_label.clone(),
                    open.browser_id.clone(),
                    open.registry_tab_id.clone(),
                )
            })
            .collect();

        let mut closed_browser_ids = Vec::with_capacity(closing_tabs.len());
        let mut closed_tab_ids = Vec::new();
        for (tab_label, browser_id, registry_tab_id) in closing_tabs {
            closed_browser_ids.push(browser_id);
            if let Some(tid) = registry_tab_id {
                closed_tab_ids.push(tid.clone());
                let registry = self.shared.registry.lock().clone();
                if let Some(registry) = registry.filter(|r| r.is_open()) {
                    let _ = registry.remove_instance(&tid).await;
                }
            }
            let close_label = tab_label.clone();
            let _ = self
                .shared
                .on_engine(move |engine| {
                    engine.close(&close_label);
                    Ok(())
                })
                .await;
            self.shared.forget(&tab_label);
        }

        let stop_key = profile_id.to_string();
        let _ = self
            .shared
            .on_engine(move |engine| {
                engine.stop_profile(&stop_key);
                Ok(())
            })
            .await;

        let removed = self.shared.profiles.lock().remove(profile_id);
        if let Some(removed) = removed {
            if let Some(lock) = removed.lock {
                let _ = ferryx_foundation::blocking::run_blocking(move || {
                    drop(lock);
                    Ok(())
                })
                .await;
            }
        }

        Ok(ProfileHandoverResult::HandedOver {
            profile_id: profile_id.to_string(),
            closed_browser_ids,
            closed_tab_ids,
        })
    }

    /// Re-evaluates all profiles with a pending desktop handover and emits
    /// [`BROWSER_PROFILE_HANDOVER_READY_EVENT`] for any profile whose last blocker cleared.
    pub async fn reevaluate_pending_handovers(&self) {
        self.shared.reevaluate_pending_handovers().await;
    }

    /// Non-blocking trigger for lease/viewer observers to re-evaluate pending handovers.
    pub fn notify_activity_changed(&self) {
        let shared = Arc::clone(&self.shared);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(ferryx_foundation::task::boxed(async move {
                shared.reevaluate_pending_handovers().await;
            }));
        }
    }

    /// Lists available profiles on this machine, including the legacy `"Headless"` profile
    /// (`"remote-headless"`) **only** if `<data>/browser-profiles/remote-headless` exists with
    /// data. Never exposes filesystem paths.
    pub async fn list_profiles(&self) -> Vec<HeadlessProfileSummary> {
        let mut ordered: Vec<(String, String, bool)> =
            vec![(DEFAULT_PROFILE_ID.to_string(), "Default".to_string(), false)];
        let mut seen: HashSet<String> = HashSet::from([DEFAULT_PROFILE_ID.to_string()]);

        let registry = self.shared.registry.lock().clone();
        if let Some(registry) = registry.filter(|r| r.is_open()) {
            for (profile_id, name) in registry.projected_profiles().await {
                if !profile_id.eq_ignore_ascii_case("private") && seen.insert(profile_id.clone()) {
                    ordered.push((profile_id, name, false));
                }
            }
        }

        if let Some(root) = self.shared.data_root.clone() {
            let legacy = ferryx_foundation::blocking::run_blocking(move || {
                Ok(legacy_headless_profile(&root))
            })
            .await
            .ok()
            .flatten();
            if let Some(legacy) = legacy {
                if seen.insert(legacy.id.clone()) {
                    ordered.push((legacy.id, legacy.name, true));
                }
            }
        }

        let known_dirs = self.shared.known_profile_dirs().await;
        let app_seen = self.shared.effective_app_seen().await;
        let legacy_desktop_data = if app_seen == AppSeenState::None {
            if let Some(root) = self.shared.data_root.clone() {
                let kd = known_dirs.clone();
                ferryx_foundation::blocking::run_blocking(move || {
                    Ok(detect_legacy_desktop_browser_data(&root, &kd))
                })
                .await
                .unwrap_or(false)
            } else {
                false
            }
        } else {
            false
        };
        let decision = decide_real_profile_access(RealProfilePolicyInput {
            app_seen,
            unannounced_app_attached: self.shared.has_unannounced_attached_app(),
            legacy_desktop_data_detected: legacy_desktop_data,
            bundled_app_lock_aware: self.shared.bundled_app_lock_aware.load(Ordering::Acquire),
            tab_origin_engine: None,
        });

        let mut tab_counts: HashMap<String, usize> = HashMap::new();
        for tab in self.shared.tabs.lock().values() {
            *tab_counts.entry(tab.profile_id.clone()).or_insert(0) += 1;
        }
        let daemon_owned: HashSet<String> = self.shared.profiles.lock().keys().cloned().collect();

        let mut summaries = Vec::with_capacity(ordered.len());
        for (id, name, is_legacy_headless) in ordered {
            let active_tab_count = tab_counts.get(&id).copied().unwrap_or(0);
            let owner = if daemon_owned.contains(&id) {
                Some(ProfileOwnerKind::Daemon)
            } else if let Some(root) = self.shared.data_root.clone() {
                let dir_id = known_dirs.get(&id).cloned().unwrap_or_else(|| id.clone());
                ferryx_foundation::blocking::run_blocking(move || {
                    let owner = resolve_profile_storage_dir(&root, &dir_id)
                        .ok()
                        .and_then(|dir| inspect_profile_lock(&dir).ok().flatten())
                        .map(|rec| rec.owner);
                    Ok(owner)
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };

            summaries.push(HeadlessProfileSummary {
                id,
                name,
                owner,
                login_state: decision.login_state,
                active_tab_count,
                is_legacy_headless,
            });
        }

        summaries
    }

    /// Cleanly closes every headless tab, stops every daemon-owned engine process, and releases
    /// every `<profile dir>/ferryx-owner.lock` on daemon shutdown.
    pub async fn shutdown_all_profiles(&self) {
        let keys: Vec<String> = self.shared.profiles.lock().keys().cloned().collect();
        for key in keys {
            let op_lock = self.shared.profile_op_lock(&key);
            let _guard = op_lock.lock().await;
            let tabs: Vec<String> = self
                .shared
                .tabs
                .lock()
                .iter()
                .filter(|(_, open)| open.engine_profile_key == key)
                .map(|(tab_label, _)| tab_label.clone())
                .collect();
            for tab_label in tabs {
                let close_label = tab_label.clone();
                let _ = self
                    .shared
                    .on_engine(move |engine| {
                        engine.close(&close_label);
                        Ok(())
                    })
                    .await;
                self.shared.forget(&tab_label);
            }
            let stop_key = key.clone();
            let _ = self
                .shared
                .on_engine(move |engine| {
                    engine.stop_profile(&stop_key);
                    Ok(())
                })
                .await;
            let removed = self.shared.profiles.lock().remove(&key);
            if let Some(removed) = removed {
                if let Some(lock) = removed.lock {
                    let _ = ferryx_foundation::blocking::run_blocking(move || {
                        drop(lock);
                        Ok(())
                    })
                    .await;
                }
            }
        }
    }

    #[cfg(all(
        feature = "desktop",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    ))]
    pub(crate) async fn navigate_tab(
        &self,
        browser_id: &str,
        url: &str,
        context: BrowserSecurityContext,
    ) -> Result<crate::browser::model::BrowserState, RemoteBrowserError> {
        let state = self
            .shared
            .manager
            .get_state(browser_id)
            .map_err(manager_error)?;
        let normalized = self
            .shared
            .manager
            .update_url_with_context(browser_id, url, context)
            .map_err(manager_error)?;
        let tab = state.webview_label;
        self.shared
            .on_engine(move |engine| engine.navigate(&tab, &normalized))
            .await?;
        self.shared
            .manager
            .get_state(browser_id)
            .map_err(manager_error)
    }

    #[cfg(all(
        feature = "desktop",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    ))]
    pub(crate) async fn history_tab(
        &self,
        browser_id: &str,
        forward: bool,
    ) -> Result<(), RemoteBrowserError> {
        let state = self
            .shared
            .manager
            .get_state(browser_id)
            .map_err(manager_error)?;
        self.shared
            .manager
            .begin_history_navigation(browser_id, forward)
            .map_err(manager_error)?;
        let tab = state.webview_label;
        self.shared
            .on_engine(move |engine| engine.history(&tab, forward))
            .await
    }

    #[cfg(all(
        feature = "desktop",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    ))]
    pub(crate) async fn reload_tab(&self, browser_id: &str) -> Result<(), RemoteBrowserError> {
        let state = self
            .shared
            .manager
            .get_state(browser_id)
            .map_err(manager_error)?;
        self.shared
            .manager
            .begin_reload(browser_id)
            .map_err(manager_error)?;
        let tab = state.webview_label;
        self.shared
            .on_engine(move |engine| engine.reload(&tab))
            .await
    }

    /// The live address of a headless tab.
    pub fn page_url(&self, browser_id: &str) -> Option<String> {
        self.shared.tab_of(browser_id)?;
        let state = self.shared.manager.get_state(browser_id).ok()?;
        Some(state.url)
    }

    /// Enters an approved login into a headless tab.
    pub async fn fill_login(
        &self,
        browser_id: &str,
        script: zeroize::Zeroizing<String>,
    ) -> Result<(), RemoteBrowserError> {
        let (tab, _, _) = self
            .shared
            .tab_of(browser_id)
            .ok_or_else(|| RemoteBrowserError::NotFound(browser_id.to_string()))?;
        self.shared
            .on_engine(move |engine| engine.fill(&tab, script.to_string()))
            .await
    }

    /// Closes a headless tab this backend owns and lets go of its awake lease. Any other id,
    /// a desktop tab's included, is [`RemoteBrowserError::NotFound`]. If that was the last tab
    /// in its profile, stops the profile's engine and releases `<profile dir>/ferryx-owner.lock`.
    pub async fn close_tab(&self, browser_id: &str) -> Result<(), RemoteBrowserError> {
        let (tab, engine_profile_key, registry_tab_id) = is_headless_browser_id(browser_id)
            .then(|| self.shared.tab_of(browser_id))
            .flatten()
            .ok_or_else(|| RemoteBrowserError::NotFound(browser_id.to_string()))?;
        let op_lock = self.shared.profile_op_lock(&engine_profile_key);
        let _guard = op_lock.lock().await;
        let closing = tab.clone();
        // A close the blocking pool could not run still forgets the tab: the id is gone either way.
        let _ = self
            .shared
            .on_engine(move |engine| {
                engine.close(&closing);
                Ok(())
            })
            .await;
        self.shared.forget(&tab);
        if let Some(tid) = registry_tab_id {
            let registry = self.shared.registry.lock().clone();
            if let Some(registry) = registry.filter(|r| r.is_open()) {
                let _ = registry.remove_instance(&tid).await;
            }
        }
        let still_has_tabs = self
            .shared
            .tabs
            .lock()
            .values()
            .any(|open| open.engine_profile_key == engine_profile_key);
        if !still_has_tabs {
            let stop_key = engine_profile_key.clone();
            let _ = self
                .shared
                .on_engine(move |engine| {
                    engine.stop_profile(&stop_key);
                    Ok(())
                })
                .await;
            let removed = self.shared.profiles.lock().remove(&engine_profile_key);
            if let Some(removed) = removed {
                if let Some(lock) = removed.lock {
                    let _ = ferryx_foundation::blocking::run_blocking(move || {
                        drop(lock);
                        Ok(())
                    })
                    .await;
                }
                if removed.handover_pending {
                    self.shared.emit_event(
                        BROWSER_PROFILE_HANDOVER_READY_EVENT,
                        serde_json::json!({ "profileId": removed.profile_id }),
                    );
                }
            }
        } else {
            drop(_guard);
            self.shared.reevaluate_pending_handovers().await;
        }
        Ok(())
    }

    pub async fn capabilities(&self) -> BrowserCapabilities {
        let usable = matches!(
            self.readiness().await,
            Ok(()) | Err(RemoteBrowserError::EngineNotInstalled { installable: true })
        );
        BrowserCapabilities {
            browser_available: usable,
            supported_formats: vec!["jpeg".into(), "png".into()],
            supported_commands: HEADLESS_COMMANDS
                .iter()
                .map(|command| command.to_string())
                .collect(),
            max_edge: MAX_CAPTURE_EDGE,
            max_fps: 8,
        }
    }

    /// Whether an install runs, and how the last one ended.
    pub fn install_status(&self) -> EngineInstallStatus {
        EngineInstallStatus {
            installing: self.shared.installing.load(Ordering::Acquire),
            last: self.shared.last_install.lock().clone(),
        }
    }

    /// Starts installing the published engine in the background. `on_progress` hears the
    /// download, `on_finished` its outcome, which [`Self::install_status`] keeps. A second
    /// install while one runs is refused with [`InstallError::Busy`].
    pub fn start_install(
        &self,
        on_progress: Box<dyn FnMut(u64, u64) + Send>,
        on_finished: Box<dyn FnOnce(Result<(), InstallError>) + Send>,
    ) -> Result<(), InstallError> {
        if self
            .shared
            .installing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(InstallError::Busy);
        }
        *self.shared.last_install.lock() = None;
        let shared = Arc::clone(&self.shared);
        ferryx_foundation::task::spawn(async move {
            let result = shared.engine.install(on_progress).await;
            // The outcome is kept before the flag drops, so a status read never sees neither.
            *shared.last_install.lock() = Some(result.clone());
            shared.installing.store(false, Ordering::Release);
            on_finished(result);
        });
        Ok(())
    }
}

fn clamp_viewport((width, height): (u32, u32)) -> (u32, u32) {
    (
        width.clamp(MIN_VIEWPORT_SIDE, MAX_CAPTURE_EDGE),
        height.clamp(MIN_VIEWPORT_SIDE, MAX_CAPTURE_EDGE),
    )
}

/// A refusal of the manager or the URL policy, as the remote surface reports it.
fn manager_error(error: BrowserError) -> RemoteBrowserError {
    match error {
        BrowserError::SchemeDenied(_) => RemoteBrowserError::SchemeDenied(error.to_string()),
        BrowserError::InvalidUrl(_) => RemoteBrowserError::InvalidRequest(error.to_string()),
        BrowserError::NotFound(id) => RemoteBrowserError::NotFound(id),
        BrowserError::DialogBlocking { kind, message } => {
            RemoteBrowserError::DialogBlocking { kind, message }
        }
        other => RemoteBrowserError::ExecutionFailed(other.to_string()),
    }
}

const MAX_CACHED_HEADLESS_TABS: usize = 64;

#[derive(Clone)]
struct CachedEncodedFrame {
    sequence: u64,
    options: SnapshotOptions,
    snapshot: BrowserSnapshot,
}

/// Frames of headless tabs, encoded as each viewer negotiated. The capture loop names a tab by
/// its webview label, which is the tab's engine id.
struct HeadlessFrameSource {
    engine: Arc<dyn HeadlessEngine>,
    cache: Mutex<HashMap<String, CachedEncodedFrame>>,
    encode_count: Arc<AtomicUsize>,
}

impl HeadlessFrameSource {
    fn new(engine: Arc<dyn HeadlessEngine>) -> Self {
        Self {
            engine,
            cache: Mutex::new(HashMap::new()),
            encode_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(test)]
    fn encode_count(&self) -> usize {
        self.encode_count.load(Ordering::SeqCst)
    }
}

impl BrowserSnapshotSource for HeadlessFrameSource {
    fn capture_snapshot<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>,
    > {
        Box::pin(async move {
            match self.engine.frame_sequence(webview_label) {
                Some(seq) if seq > 0 => {
                    if let Some(cached) = self.cache.lock().get(webview_label) {
                        if cached.sequence == seq && cached.options == options {
                            return Ok(cached.snapshot.clone());
                        }
                    }
                }
                None => {
                    self.cache.lock().remove(webview_label);
                }
                Some(_) => {}
            }

            let frame = self.engine.frame(webview_label).ok_or_else(|| {
                IpcError::internal(format!(
                    "headless tab {webview_label} has painted no frame yet"
                ))
            })?;
            let sequence = frame.sequence;
            if sequence > 0 {
                if let Some(cached) = self.cache.lock().get(webview_label) {
                    if cached.sequence == sequence && cached.options == options {
                        return Ok(cached.snapshot.clone());
                    }
                }
            }

            let encode_count = Arc::clone(&self.encode_count);
            let snapshot = ferryx_foundation::blocking::run_blocking(move || {
                encode_count.fetch_add(1, Ordering::SeqCst);
                encode_frame(&frame, options)
            })
            .await?;

            if sequence > 0 {
                let mut cache = self.cache.lock();
                if cache.len() >= MAX_CACHED_HEADLESS_TABS && !cache.contains_key(webview_label) {
                    cache.clear();
                }
                cache.insert(
                    webview_label.to_string(),
                    CachedEncodedFrame {
                        sequence,
                        options,
                        snapshot: snapshot.clone(),
                    },
                );
            }

            Ok(snapshot)
        })
    }
}

/// Encodes a BGRA page as PNG or JPEG, scaled down to fit the requested bounds.
pub fn encode_frame(
    frame: &HeadlessFrame,
    options: SnapshotOptions,
) -> Result<BrowserSnapshot, IpcError> {
    use image::ImageEncoder as _;
    let (width, height) = (frame.width, frame.height);
    let pixel_count = (width as usize).checked_mul(height as usize);
    let expected_bgra_len = pixel_count.and_then(|pixels| pixels.checked_mul(4));
    if width == 0 || height == 0 || expected_bgra_len != Some(frame.bgra.len()) {
        return Err(IpcError::internal(
            "a headless frame does not match its size",
        ));
    }
    let rgb_len = pixel_count
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| IpcError::internal("a headless frame does not match its size"))?;
    let mut rgb = vec![0u8; rgb_len];
    for (src, dst) in frame
        .bgra
        .as_slice()
        .chunks_exact(4)
        .zip(rgb.chunks_exact_mut(3))
    {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
    }
    let mut image = image::RgbImage::from_raw(width, height, rgb)
        .ok_or_else(|| IpcError::internal("a headless frame does not match its size"))?;
    let (max_width, max_height) = (
        options.max_width.unwrap_or(width),
        options.max_height.unwrap_or(height),
    );
    if width > max_width || height > max_height {
        let scale = (f64::from(max_width) / f64::from(width))
            .min(f64::from(max_height) / f64::from(height));
        let scaled = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
        image = image::imageops::resize(
            &image,
            scaled(width),
            scaled(height),
            image::imageops::FilterType::Triangle,
        );
    }
    let (width, height) = image.dimensions();
    let mut bytes = Vec::new();
    let encoded = match options.format {
        SnapshotFormat::Png => image::codecs::png::PngEncoder::new_with_quality(
            &mut bytes,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::Sub,
        )
        .write_image(
            image.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgb8,
        ),
        SnapshotFormat::Jpeg { quality } => {
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality.clamp(1, 100))
                .write_image(
                    image.as_raw(),
                    width,
                    height,
                    image::ExtendedColorType::Rgb8,
                )
        }
    };
    encoded.map_err(|error| IpcError::internal(format!("frame encoding failed: {error}")))?;
    Ok(BrowserSnapshot::new(bytes, options.format, width, height))
}

/// Runs the commands of headless tabs through the unified browser agent automation path
/// (`browser::agent::daemon_host::execute_headless_remote_command`), backed by `observe.js`,
/// `cef_backend`, and `cdp_automation`.
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
struct HeadlessCommandExecutor {
    shared: Arc<Shared>,
}

#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
impl super::browser_backend::BrowserCommandExecutor for HeadlessCommandExecutor {
    fn execute<'a>(
        &'a self,
        ctx: BrowserCommandContext,
    ) -> BoxFuture<'a, Result<BrowserCommandResult, RemoteBrowserError>> {
        Box::pin(async move {
            crate::browser::agent::daemon_host::execute_headless_remote_command(
                &self.shared.manager,
                &self.shared.engine,
                ctx,
            )
            .await
        })
    }
}

/// The real engine: `ferryx_engine` started headless per profile directory.
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub mod cef {
    use super::*;
    use crate::browser::cef_engine::{self, Event};

    pub(super) struct CefHeadlessEngine {
        pub(super) data_root: PathBuf,
    }

    impl HeadlessEngine for CefHeadlessEngine {
        fn readiness(&self) -> Result<(), RemoteBrowserError> {
            let installed = cef_engine::engine_dir(&self.data_root)
                .map(|dir| engine_install::dir_version(&dir));
            engine_readiness(
                engine_install::platform_key().is_some(),
                installed.as_deref(),
            )
        }

        fn open(
            &self,
            tab: &str,
            url: &str,
            viewport: (u32, u32),
            events: TabEvents,
        ) -> Result<(), RemoteBrowserError> {
            let cache_dir = headless_profile_dir(&self.data_root);
            self.open_in_profile(HEADLESS_PROFILE_ID, &cache_dir, tab, url, viewport, events)
                .map(drop)
        }

        fn open_in_profile(
            &self,
            profile_id: &str,
            profile_dir: &Path,
            tab: &str,
            url: &str,
            (width, height): (u32, u32),
            events: TabEvents,
        ) -> Result<Option<u32>, RemoteBrowserError> {
            self.readiness()?;
            let engine_dir = cef_engine::engine_dir(&self.data_root)
                .ok_or(RemoteBrowserError::EngineNotInstalled { installable: true })?;
            let cache_dir = if profile_dir.as_os_str().is_empty() {
                headless_profile_dir(&self.data_root)
            } else {
                profile_dir.to_path_buf()
            };
            let launch = cef_engine::EngineLaunch {
                engine_dir: &engine_dir,
                cache_dir: Some(&cache_dir),
                parent: cef_engine::HEADLESS_PARENT,
            };
            let sink: cef_engine::EventSink =
                Arc::new(move |profile: &str, event: Event| forward(profile, event, &events));
            let rect = cef_engine::PhysicalRect {
                x: 0,
                y: 0,
                width: i32::try_from(width).unwrap_or(i32::MAX),
                height: i32::try_from(height).unwrap_or(i32::MAX),
            };
            cef_engine::open(
                &launch,
                profile_id,
                sink,
                tab,
                rect,
                url,
                true,
                None,
                &cef_engine::OpenRequest::default(),
            )
            .map_err(manager_error)?;
            Ok(cef_engine::engine_pid(profile_id))
        }

        fn close(&self, tab: &str) {
            let _ = cef_engine::close(tab);
        }

        fn stop_profile(&self, profile_id: &str) {
            cef_engine::stop_profile_engine(profile_id, cef_engine::PREVIOUS_ENGINE_EXIT_TIMEOUT);
        }

        fn engine_pid(&self, profile_id: &str) -> Option<u32> {
            cef_engine::engine_pid(profile_id)
        }

        fn navigate(&self, tab: &str, url: &str) -> Result<(), RemoteBrowserError> {
            cef_engine::navigate(tab, url).map_err(manager_error)
        }

        fn history(&self, tab: &str, forward: bool) -> Result<(), RemoteBrowserError> {
            cef_engine::history(tab, forward).map_err(manager_error)
        }

        fn reload(&self, tab: &str) -> Result<(), RemoteBrowserError> {
            cef_engine::reload(tab, false).map_err(manager_error)
        }

        fn frame(&self, tab: &str) -> Option<HeadlessFrame> {
            offscreen_frame(tab)
        }

        fn frame_sequence(&self, tab: &str) -> Option<u64> {
            cef_engine::headless_osr::frame_sequence(tab)
        }

        fn evaluate<'a>(
            &'a self,
            tab: &'a str,
            script: &'a str,
        ) -> BoxFuture<'a, Result<String, RemoteBrowserError>> {
            Box::pin(async move {
                crate::browser::agent::cef_backend::eval(tab, script)
                    .await
                    .map_err(manager_error)
            })
        }

        fn fill(&self, tab: &str, script: String) -> Result<(), RemoteBrowserError> {
            cef_engine::fill(tab, script).map_err(manager_error)
        }

        fn evaluate_isolated<'a>(
            &'a self,
            tab: &'a str,
            script: &'a str,
        ) -> BoxFuture<'a, Result<String, RemoteBrowserError>> {
            Box::pin(async move {
                crate::browser::agent::cef_backend::eval_isolated(tab, script)
                    .await
                    .map_err(manager_error)
            })
        }

        fn has_unsaved_form_input<'a>(
            &'a self,
            tab: &'a str,
        ) -> BoxFuture<'a, Result<bool, RemoteBrowserError>> {
            Box::pin(async move {
                match self
                    .evaluate_isolated(tab, UNSAVED_FORM_INPUT_PROBE_SCRIPT)
                    .await
                {
                    Ok(answer) => Ok(answer.trim() == "true"),
                    Err(_) => Ok(false),
                }
            })
        }

        fn install(
            &self,
            mut on_progress: Box<dyn FnMut(u64, u64) + Send>,
        ) -> BoxFuture<'_, Result<(), InstallError>> {
            Box::pin(async move {
                let dir = engine_install::install_published(
                    &self.data_root,
                    cef_engine::ENGINE_EXE,
                    &mut *on_progress,
                )
                .await?;
                #[cfg(target_os = "windows")]
                ferryx_foundation::blocking::run_blocking(move || {
                    cef_engine::grant_sandbox_read(&dir)
                        .map_err(|error| IpcError::internal(error.to_string()))
                })
                .await
                .map_err(|error| InstallError::Io {
                    detail: error.message,
                })?;
                #[cfg(not(target_os = "windows"))]
                let _ = dir;
                Ok(())
            })
        }
    }

    /// The latest page of `tab`, as the engine's off-screen frames left it.
    pub fn offscreen_frame(tab: &str) -> Option<HeadlessFrame> {
        cef_engine::headless_osr::frame(tab).map(|frame| HeadlessFrame {
            width: frame.width,
            height: frame.height,
            sequence: frame.sequence,
            bgra: frame.bgra,
        })
    }

    /// Hands the engine's tab events on, and answers what a headless tab has nobody to ask:
    /// permission prompts are denied, certificate and login challenges cancelled, and windows
    /// the page opens on its own closed.
    fn forward(profile: &str, event: Event, events: &TabEvents) {
        let tab_event = match event {
            Event::Address { tab, url } => HeadlessTabEvent::Address { tab, url },
            Event::Title { tab, title } => HeadlessTabEvent::Title { tab, title },
            Event::Loading {
                tab,
                loading,
                can_go_back,
                can_go_forward,
                url,
            } => HeadlessTabEvent::Loading {
                tab,
                loading,
                can_go_back,
                can_go_forward,
                url,
            },
            Event::Closed { tab, .. } => HeadlessTabEvent::Closed { tab },
            // A restarting engine reloads its tabs; one that stays down closes them.
            Event::Crashed { tabs } => {
                if !cef_engine::will_restart(profile) {
                    for crashed in tabs {
                        events(HeadlessTabEvent::Closed { tab: crashed.tab });
                    }
                }
                return;
            }
            Event::PermissionRequest { request, .. } => {
                let _ = cef_engine::answer_permission(profile, request, false);
                return;
            }
            Event::Challenge { request, .. } => {
                let _ = cef_engine::answer_challenge(
                    profile,
                    request,
                    &crate::browser::model::BrowserChallengeAnswer::Cancel,
                );
                return;
            }
            Event::Popup { popup, .. } => {
                cef_engine::discard_popup(profile, popup);
                return;
            }
            _ => return,
        };
        events(tab_event);
    }
}

/// Thin wrapper around `InProcessBrowserServiceBackend` so direct callers of
/// `HeadlessBrowserBackend::service()` also wake pending profile handovers when a viewer
/// unsubscribes or a driver lease is released.
struct HeadlessServiceProxy {
    inner: Arc<InProcessBrowserServiceBackend>,
    shared: Arc<Shared>,
}

impl RemoteBrowserBackend for HeadlessServiceProxy {
    fn list_sessions<'a>(
        &'a self,
        scope: &'a DesktopScope,
    ) -> BoxFuture<'a, Result<Vec<RemoteBrowserSessionSummary>, RemoteBrowserError>> {
        self.inner.list_sessions(scope)
    }

    fn identify_session<'a>(
        &'a self,
        scope: &'a DesktopScope,
    ) -> BoxFuture<'a, Result<Option<RemoteBrowserSessionSummary>, RemoteBrowserError>> {
        self.inner.identify_session(scope)
    }

    fn get_state<'a>(
        &'a self,
        browser_id: &'a str,
        scope: &'a DesktopScope,
    ) -> BoxFuture<'a, Result<BrowserRemoteState, RemoteBrowserError>> {
        self.inner.get_state(browser_id, scope)
    }

    fn execute_command(
        &self,
        ctx: BrowserCommandContext,
    ) -> BoxFuture<'_, Result<BrowserCommandResult, RemoteBrowserError>> {
        let is_release = ctx.command == "driverRelease";
        Box::pin(async move {
            let result = self.inner.execute_command(ctx).await;
            if is_release && result.is_ok() {
                self.shared.reevaluate_pending_handovers().await;
            }
            result
        })
    }

    fn subscribe_frames<'a>(
        &'a self,
        browser_id: &'a str,
    ) -> BoxFuture<'a, Result<tokio::sync::broadcast::Receiver<Vec<u8>>, RemoteBrowserError>> {
        self.inner.subscribe_frames(browser_id)
    }

    fn subscribe_shared_frames<'a>(
        &'a self,
        browser_id: &'a str,
    ) -> BoxFuture<'a, Result<FrameStreamReceiver, RemoteBrowserError>> {
        self.inner.subscribe_shared_frames(browser_id)
    }

    fn subscribe_viewer<'a>(
        &'a self,
        browser_id: &'a str,
        device_id: &'a str,
        viewer_instance_id: &'a str,
        options: Option<BrowserSubscribeOptions>,
    ) -> BoxFuture<
        'a,
        Result<
            (
                String,
                u32,
                BrowserSubscribeOptions,
                BrowserSubscribeIdentity,
            ),
            RemoteBrowserError,
        >,
    > {
        self.inner
            .subscribe_viewer(browser_id, device_id, viewer_instance_id, options)
    }

    fn claim_driver<'a>(
        &'a self,
        browser_id: &'a str,
        device_id: &'a str,
        connection_id: &'a str,
        subscription_id: &'a str,
        lease_epoch: u64,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        self.inner.claim_driver(
            browser_id,
            device_id,
            connection_id,
            subscription_id,
            lease_epoch,
        )
    }

    fn release_driver<'a>(
        &'a self,
        subscription_id: &'a str,
        lease_epoch: u64,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move {
            let res = self
                .inner
                .release_driver(subscription_id, lease_epoch)
                .await;
            self.shared.reevaluate_pending_handovers().await;
            res
        })
    }

    fn heartbeat_driver<'a>(
        &'a self,
        device_id: &'a str,
        connection_id: &'a str,
        subscription_id: &'a str,
        lease_epoch: u64,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        self.inner
            .heartbeat_driver(device_id, connection_id, subscription_id, lease_epoch)
    }

    fn unsubscribe_viewer<'a>(
        &'a self,
        browser_id: &'a str,
        subscription_id: &'a str,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move {
            let res = self
                .inner
                .unsubscribe_viewer(browser_id, subscription_id)
                .await;
            self.shared.reevaluate_pending_handovers().await;
            res
        })
    }

    fn capabilities(&self) -> BoxFuture<'_, BrowserCapabilities> {
        self.inner.capabilities()
    }
}

/// The browser a daemon serves: the desktop app's (`gui`, reached over its local socket) while
/// one is attached, and the headless tabs, which are routed by id whether or not it is.
pub struct DaemonBrowserBackend {
    gui: Arc<dyn RemoteBrowserBackend>,
    headless: Arc<HeadlessBrowserBackend>,
    /// Subscriptions of headless tabs, so a lease call naming only its subscription is routed. A
    /// claim may name the socket's own subscription id rather than the one `subscribe_viewer` gave.
    headless_subscriptions: Mutex<HashSet<String>>,
}

impl DaemonBrowserBackend {
    pub fn new(gui: Arc<dyn RemoteBrowserBackend>, headless: Arc<HeadlessBrowserBackend>) -> Self {
        Self {
            gui,
            headless,
            headless_subscriptions: Mutex::new(Default::default()),
        }
    }

    async fn gui_attached(&self) -> bool {
        self.gui.capabilities().await.browser_available
    }

    fn route(&self, browser_id: &str) -> Arc<dyn RemoteBrowserBackend> {
        if is_headless_browser_id(browser_id) {
            self.headless.service()
        } else {
            Arc::clone(&self.gui)
        }
    }

    /// The scope a call on `browser_id` runs in: a headless tab's own, never the desktop's.
    fn scope_for<'a>(
        browser_id: &str,
        desktop: &'a DesktopScope,
    ) -> std::borrow::Cow<'a, DesktopScope> {
        if is_headless_browser_id(browser_id) {
            std::borrow::Cow::Owned(headless_scope())
        } else {
            std::borrow::Cow::Borrowed(desktop)
        }
    }

    fn route_subscription(&self, subscription_id: &str) -> (Arc<dyn RemoteBrowserBackend>, bool) {
        if self.headless_subscriptions.lock().contains(subscription_id) {
            (self.headless.service(), true)
        } else {
            (Arc::clone(&self.gui), false)
        }
    }
}

impl RemoteBrowserBackend for DaemonBrowserBackend {
    fn list_sessions<'a>(
        &'a self,
        scope: &'a DesktopScope,
    ) -> BoxFuture<'a, Result<Vec<RemoteBrowserSessionSummary>, RemoteBrowserError>> {
        Box::pin(async move {
            let mut sessions = Vec::new();
            if self.gui_attached().await {
                match self.gui.list_sessions(scope).await {
                    Ok(desktop) => sessions = desktop,
                    // The desktop app went away since the probe: its tabs are gone with it.
                    Err(RemoteBrowserError::Unavailable(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            // Headless tabs are listed whatever scope the desktop publishes (module docs).
            sessions.extend(
                self.headless
                    .service()
                    .list_sessions(&headless_scope())
                    .await?,
            );
            Ok(sessions)
        })
    }

    fn identify_session<'a>(
        &'a self,
        scope: &'a DesktopScope,
    ) -> BoxFuture<'a, Result<Option<RemoteBrowserSessionSummary>, RemoteBrowserError>> {
        Box::pin(async move {
            if self.gui_attached().await {
                match self.gui.identify_session(scope).await {
                    Ok(Some(session)) => return Ok(Some(session)),
                    Ok(None) | Err(RemoteBrowserError::Unavailable(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            self.headless
                .service()
                .identify_session(&headless_scope())
                .await
        })
    }

    fn get_state<'a>(
        &'a self,
        browser_id: &'a str,
        scope: &'a DesktopScope,
    ) -> BoxFuture<'a, Result<BrowserRemoteState, RemoteBrowserError>> {
        Box::pin(async move {
            let scope = Self::scope_for(browser_id, scope);
            self.route(browser_id).get_state(browser_id, &scope).await
        })
    }

    fn execute_command(
        &self,
        ctx: BrowserCommandContext,
    ) -> BoxFuture<'_, Result<BrowserCommandResult, RemoteBrowserError>> {
        let is_headless_release =
            is_headless_browser_id(&ctx.browser_id) && ctx.command == "driverRelease";
        let backend = self.route(&ctx.browser_id);
        Box::pin(async move {
            let result = backend.execute_command(ctx).await;
            if is_headless_release && result.is_ok() {
                self.headless.reevaluate_pending_handovers().await;
            }
            result
        })
    }

    fn request_help<'a>(
        &'a self,
        browser_id: &'a str,
        reason: &'a str,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move {
            self.route(browser_id)
                .request_help(browser_id, reason)
                .await
        })
    }

    fn done_handoff<'a>(
        &'a self,
        browser_id: &'a str,
        cancel: bool,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move {
            self.route(browser_id)
                .done_handoff(browser_id, cancel)
                .await
        })
    }

    fn subscribe_frames<'a>(
        &'a self,
        browser_id: &'a str,
    ) -> BoxFuture<'a, Result<tokio::sync::broadcast::Receiver<Vec<u8>>, RemoteBrowserError>> {
        Box::pin(async move { self.route(browser_id).subscribe_frames(browser_id).await })
    }

    fn subscribe_shared_frames<'a>(
        &'a self,
        browser_id: &'a str,
    ) -> BoxFuture<'a, Result<FrameStreamReceiver, RemoteBrowserError>> {
        Box::pin(async move {
            self.route(browser_id)
                .subscribe_shared_frames(browser_id)
                .await
        })
    }

    fn subscribe_viewer<'a>(
        &'a self,
        browser_id: &'a str,
        device_id: &'a str,
        viewer_instance_id: &'a str,
        options: Option<BrowserSubscribeOptions>,
    ) -> BoxFuture<
        'a,
        Result<
            (
                String,
                u32,
                BrowserSubscribeOptions,
                BrowserSubscribeIdentity,
            ),
            RemoteBrowserError,
        >,
    > {
        Box::pin(async move {
            let subscribed = self
                .route(browser_id)
                .subscribe_viewer(browser_id, device_id, viewer_instance_id, options)
                .await?;
            if is_headless_browser_id(browser_id) {
                self.headless_subscriptions
                    .lock()
                    .insert(subscribed.0.clone());
            }
            Ok(subscribed)
        })
    }

    fn claim_driver<'a>(
        &'a self,
        browser_id: &'a str,
        device_id: &'a str,
        connection_id: &'a str,
        subscription_id: &'a str,
        lease_epoch: u64,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move {
            if is_headless_browser_id(browser_id) {
                self.headless_subscriptions
                    .lock()
                    .insert(subscription_id.to_string());
            }
            self.route(browser_id)
                .claim_driver(
                    browser_id,
                    device_id,
                    connection_id,
                    subscription_id,
                    lease_epoch,
                )
                .await
        })
    }

    fn release_driver<'a>(
        &'a self,
        subscription_id: &'a str,
        lease_epoch: u64,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move {
            let (backend, was_headless) = self.route_subscription(subscription_id);
            self.headless_subscriptions.lock().remove(subscription_id);
            let res = backend.release_driver(subscription_id, lease_epoch).await;
            if was_headless {
                self.headless.reevaluate_pending_handovers().await;
            }
            res
        })
    }

    fn heartbeat_driver<'a>(
        &'a self,
        device_id: &'a str,
        connection_id: &'a str,
        subscription_id: &'a str,
        lease_epoch: u64,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move {
            let (backend, _) = self.route_subscription(subscription_id);
            backend
                .heartbeat_driver(device_id, connection_id, subscription_id, lease_epoch)
                .await
        })
    }

    fn unsubscribe_viewer<'a>(
        &'a self,
        browser_id: &'a str,
        subscription_id: &'a str,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move {
            self.headless_subscriptions.lock().remove(subscription_id);
            let res = self
                .route(browser_id)
                .unsubscribe_viewer(browser_id, subscription_id)
                .await;
            if is_headless_browser_id(browser_id) {
                self.headless.reevaluate_pending_handovers().await;
            }
            res
        })
    }

    fn capabilities(&self) -> BoxFuture<'_, BrowserCapabilities> {
        Box::pin(async move {
            let desktop = self.gui.capabilities().await;
            if desktop.browser_available {
                desktop
            } else {
                self.headless.capabilities().await
            }
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod fake_engine {
    use super::*;

    pub type FrameSource = Box<dyn Fn(&str) -> Option<HeadlessFrame> + Send + Sync>;
    pub type OpenedTabRecord = (String, String, (u32, u32));

    /// An engine that opens no process: tabs, frames, page answers and installs are scripted.
    pub struct FakeEngine {
        pub readiness: Mutex<Result<(), RemoteBrowserError>>,
        pub opened: Mutex<Vec<OpenedTabRecord>>,
        pub opened_profiles: Mutex<Vec<(String, PathBuf, String, String)>>,
        pub closed: Mutex<Vec<String>>,
        pub stopped_profiles: Mutex<Vec<String>>,
        pub profile_pids: Mutex<HashMap<String, u32>>,
        pub unsaved_form_tabs: Mutex<HashSet<String>>,
        pub fills: Mutex<Vec<String>>,
        pub events: Mutex<Option<TabEvents>>,
        pub frame: Mutex<Option<HeadlessFrame>>,
        /// When set, a tab's frame is read from here instead of `frame`.
        pub frame_source: Mutex<Option<FrameSource>>,
        pub eval_answer: Mutex<String>,
        /// Optional dynamic script responder used to inspect and answer unified scripts in tests.
        pub eval_responder: Mutex<Option<Box<dyn Fn(&str) -> String + Send + Sync>>>,
        /// Scripts evaluated on this engine (both page and isolated world), in order.
        pub eval_scripts: Mutex<Vec<(bool, String)>>,
        /// Held installs wait for this to be sent before they finish.
        pub install_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        /// When set, every open records the tab and then fails with this.
        pub open_failure: Mutex<Option<RemoteBrowserError>>,
    }

    impl FakeEngine {
        pub fn ready() -> Arc<Self> {
            Self::with_readiness(Ok(()))
        }

        pub fn with_readiness(readiness: Result<(), RemoteBrowserError>) -> Arc<Self> {
            Arc::new(Self {
                readiness: Mutex::new(readiness),
                opened: Mutex::new(Vec::new()),
                opened_profiles: Mutex::new(Vec::new()),
                closed: Mutex::new(Vec::new()),
                stopped_profiles: Mutex::new(Vec::new()),
                profile_pids: Mutex::new(HashMap::new()),
                unsaved_form_tabs: Mutex::new(HashSet::new()),
                fills: Mutex::new(Vec::new()),
                events: Mutex::new(None),
                frame: Mutex::new(None),
                frame_source: Mutex::new(None),
                eval_answer: Mutex::new("undefined".into()),
                eval_responder: Mutex::new(None),
                eval_scripts: Mutex::new(Vec::new()),
                install_gate: Mutex::new(None),
                open_failure: Mutex::new(None),
            })
        }

        pub fn emit(&self, event: HeadlessTabEvent) {
            let events = self.events.lock().clone().expect("a tab was opened");
            events(event);
        }

        pub fn last_tab(&self) -> String {
            self.opened
                .lock()
                .last()
                .expect("a tab was opened")
                .0
                .clone()
        }
    }

    impl HeadlessEngine for FakeEngine {
        fn readiness(&self) -> Result<(), RemoteBrowserError> {
            self.readiness.lock().clone()
        }

        fn open(
            &self,
            tab: &str,
            url: &str,
            viewport: (u32, u32),
            events: TabEvents,
        ) -> Result<(), RemoteBrowserError> {
            self.opened
                .lock()
                .push((tab.to_string(), url.to_string(), viewport));
            if let Some(failure) = self.open_failure.lock().clone() {
                return Err(failure);
            }
            self.events.lock().get_or_insert(events);
            Ok(())
        }

        fn open_in_profile(
            &self,
            profile_id: &str,
            profile_dir: &Path,
            tab: &str,
            url: &str,
            viewport: (u32, u32),
            events: TabEvents,
        ) -> Result<Option<u32>, RemoteBrowserError> {
            self.opened_profiles.lock().push((
                profile_id.to_string(),
                profile_dir.to_path_buf(),
                tab.to_string(),
                url.to_string(),
            ));
            self.open(tab, url, viewport, events)?;
            Ok(self.profile_pids.lock().get(profile_id).copied())
        }

        fn close(&self, tab: &str) {
            self.closed.lock().push(tab.to_string());
        }

        fn stop_profile(&self, profile_id: &str) {
            self.stopped_profiles.lock().push(profile_id.to_string());
        }

        fn engine_pid(&self, profile_id: &str) -> Option<u32> {
            self.profile_pids.lock().get(profile_id).copied()
        }

        fn has_unsaved_form_input<'a>(
            &'a self,
            tab: &'a str,
        ) -> BoxFuture<'a, Result<bool, RemoteBrowserError>> {
            let dirty = self.unsaved_form_tabs.lock().contains(tab);
            Box::pin(async move { Ok(dirty) })
        }

        fn navigate(&self, _tab: &str, _url: &str) -> Result<(), RemoteBrowserError> {
            Ok(())
        }

        fn history(&self, _tab: &str, _forward: bool) -> Result<(), RemoteBrowserError> {
            Ok(())
        }

        fn reload(&self, _tab: &str) -> Result<(), RemoteBrowserError> {
            Ok(())
        }

        fn frame(&self, tab: &str) -> Option<HeadlessFrame> {
            match self.frame_source.lock().as_ref() {
                Some(source) => source(tab),
                None => self.frame.lock().clone(),
            }
        }

        fn evaluate<'a>(
            &'a self,
            _tab: &'a str,
            script: &'a str,
        ) -> BoxFuture<'a, Result<String, RemoteBrowserError>> {
            self.eval_scripts.lock().push((false, script.to_string()));
            let answer = self
                .eval_responder
                .lock()
                .as_ref()
                .map(|f| f(script))
                .unwrap_or_else(|| self.eval_answer.lock().clone());
            Box::pin(async move { Ok(answer) })
        }

        fn evaluate_isolated<'a>(
            &'a self,
            _tab: &'a str,
            script: &'a str,
        ) -> BoxFuture<'a, Result<String, RemoteBrowserError>> {
            self.eval_scripts.lock().push((true, script.to_string()));
            let answer = self
                .eval_responder
                .lock()
                .as_ref()
                .map(|f| f(script))
                .unwrap_or_else(|| self.eval_answer.lock().clone());
            Box::pin(async move { Ok(answer) })
        }

        fn fill(&self, _tab: &str, script: String) -> Result<(), RemoteBrowserError> {
            self.fills.lock().push(script);
            Ok(())
        }

        fn install(
            &self,
            mut on_progress: Box<dyn FnMut(u64, u64) + Send>,
        ) -> BoxFuture<'_, Result<(), InstallError>> {
            let gate = self.install_gate.lock().take();
            Box::pin(async move {
                on_progress(50, 100);
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                on_progress(100, 100);
                *self.readiness.lock() = Ok(());
                Ok(())
            })
        }
    }
}

#[cfg(all(feature = "test-support", not(test)))]
pub mod tests {
    pub use super::fake_engine::{FakeEngine, FrameSource};
}

#[cfg(test)]
#[path = "headless_browser_backend_tests.rs"]
pub mod tests;
