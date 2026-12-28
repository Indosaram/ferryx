//! The daemon's own browser: Chromium tabs painted off screen, for remote clients of a machine
//! with no desktop app attached.
//!
//! The daemon starts `ferryx_engine` as a subprocess with no parent window
//! (`cef_engine::HEADLESS_PARENT`: the engine's switches and sandbox settings are the desktop's)
//! under its own profile, `<data>/browser-profiles/remote-headless`. No desktop profile uses
//! that directory, so a desktop app that starts later never meets its profile lock, and the
//! headless tabs keep running beside the desktop's own.
//!
//! Each tab is a session of this backend's own `BrowserManager`, served through the same
//! [`InProcessBrowserServiceBackend`] the desktop serves its tabs with: viewers, frame capture,
//! the `RemoteDriverBroker` lease and the command fences are unchanged. Frames are the tab's
//! off-screen copy (`cef_engine::headless_osr`, whose buffer layout checks apply), encoded per
//! viewer; commands become engine commands or the page scripts the desktop runs.
//!
//! [`DaemonBrowserBackend`] is what the daemon's gateway serves: the desktop app's browser while
//! one is attached, and the headless tabs, told apart by their id prefix.
//!
//! Headless tabs live outside the desktop's sharing scope. Every one is registered under the
//! fixed [`headless_scope`], and the daemon lists, commands and closes them under that scope
//! whatever workspace the desktop publishes. A desktop app that attaches later therefore neither
//! hides nor closes them: they keep running on their own profile until a remote client (or the
//! engine) closes them, and with them their engine tab and awake lease.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use parking_lot::Mutex;

use super::browser_backend::{
    BoxFuture, BrowserCapabilities, BrowserCommandContext, BrowserCommandResult,
    BrowserRemoteState, BrowserSubscribeIdentity, DesktopScope, FrameStreamReceiver,
    InProcessBrowserServiceBackend, RemoteBrowserBackend, RemoteBrowserError,
    RemoteBrowserSessionSummary,
};
use crate::browser::engine_install::{self, InstallError};
use crate::browser::manager::{BrowserManager, EngineLoadEvent};
use crate::browser::model::{CreateBrowserRequest, LogicalRect};
use crate::browser::remote_driver::RemoteDriverBroker;
use crate::browser::remote_service::BrowserRemoteService;
use crate::browser::security::{validate_url_with_context, BrowserError, BrowserSecurityContext};
use crate::browser::snapshot_source::{
    BrowserSnapshot, BrowserSnapshotSource, SnapshotFormat, SnapshotOptions, MAX_CAPTURE_EDGE,
};
use ferryx_browser::remote::browser_protocol::BrowserSubscribeOptions;
pub use ferryx_daemon_client::remote::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY;
use ferryx_foundation::ipc_error::IpcError;
use ferryx_power::activity_lease::{ActivityLease, SocketLease};

/// The engine profile of headless tabs, and the name of its data directory.
pub const HEADLESS_PROFILE_ID: &str = "remote-headless";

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

/// The commands a headless tab serves.
const HEADLESS_COMMANDS: [&str; 11] = [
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

/// The Chromium user data of headless tabs: a named profile no desktop tab uses.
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

/// A headless tab's latest page: 32-bit BGRA, `width * 4` bytes per row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadlessFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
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
    fn close(&self, tab: &str);
    fn navigate(&self, tab: &str, url: &str) -> Result<(), RemoteBrowserError>;
    fn history(&self, tab: &str, forward: bool) -> Result<(), RemoteBrowserError>;
    fn reload(&self, tab: &str) -> Result<(), RemoteBrowserError>;
    /// The tab's latest page, once one was painted.
    fn frame(&self, tab: &str) -> Option<HeadlessFrame>;
    /// Runs a page script and answers its value as JSON text (`undefined` for none).
    fn evaluate<'a>(
        &'a self,
        tab: &'a str,
        script: &'a str,
    ) -> BoxFuture<'a, Result<String, RemoteBrowserError>>;
    /// Runs a login fill script in the isolated world the page cannot read. Blocking.
    fn fill(&self, tab: &str, script: String) -> Result<(), RemoteBrowserError>;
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
    _awake: Option<SocketLease>,
}

/// Where the engine install stands, for a client that missed its events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineInstallStatus {
    /// An install runs now.
    pub installing: bool,
    /// The outcome of the last install this daemon ran, if one ended.
    pub last: Option<Result<(), InstallError>>,
}

struct Shared {
    engine: Arc<dyn HeadlessEngine>,
    manager: Arc<BrowserManager>,
    /// Engine tab id (the session's webview label) -> tab.
    tabs: Mutex<HashMap<String, HeadlessTab>>,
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

    fn events(self: &Arc<Self>) -> TabEvents {
        let shared: Weak<Self> = Arc::downgrade(self);
        Arc::new(move |event: HeadlessTabEvent| {
            if let Some(shared) = shared.upgrade() {
                shared.on_event(event);
            }
        })
    }

    fn on_event(&self, event: HeadlessTabEvent) {
        let tab = event.tab().to_string();
        let Some(browser_id) = self
            .tabs
            .lock()
            .get(&tab)
            .map(|open| open.browser_id.clone())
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
                Ok(())
            }
        };
        if let Err(error) = updated {
            tracing::debug!(%browser_id, %error, "a headless tab event found no session");
        }
    }

    /// Drops a tab's session and its awake lease.
    fn forget(&self, tab: &str) {
        if let Some(open) = self.tabs.lock().remove(tab) {
            self.manager.remove_session(&open.browser_id);
        }
    }

    fn tab_of(&self, browser_id: &str) -> Option<String> {
        self.tabs
            .lock()
            .iter()
            .find(|(_, open)| open.browser_id == browser_id)
            .map(|(tab, _)| tab.clone())
    }

    async fn readiness(&self) -> Result<(), RemoteBrowserError> {
        let engine = Arc::clone(&self.engine);
        ferryx_foundation::blocking::run_blocking(move || Ok(engine.readiness()))
            .await
            .unwrap_or_else(|error| Err(RemoteBrowserError::ExecutionFailed(error.message)))
    }
}

/// The daemon's headless browser.
pub struct HeadlessBrowserBackend {
    shared: Arc<Shared>,
    service: Arc<InProcessBrowserServiceBackend>,
}

impl HeadlessBrowserBackend {
    pub fn new(engine: Arc<dyn HeadlessEngine>) -> Arc<Self> {
        let manager = Arc::new(BrowserManager::new());
        let remote_service = Arc::new(BrowserRemoteService::with_snapshot_source(
            (*manager).clone(),
            Arc::new(RemoteDriverBroker::new()),
            Arc::new(HeadlessFrameSource {
                engine: Arc::clone(&engine),
            }),
        ));
        let service = Arc::new(InProcessBrowserServiceBackend::new(
            remote_service,
            Arc::clone(&manager),
        ));
        let shared = Arc::new(Shared {
            engine,
            manager,
            tabs: Mutex::new(HashMap::new()),
            installing: AtomicBool::new(false),
            last_install: Mutex::new(None),
        });
        #[cfg(feature = "desktop")]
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
        Self::new(Arc::new(cef::CefHeadlessEngine { data_root }))
    }

    /// The tabs, viewers, frames and commands of this backend, served as any browser backend.
    pub fn service(&self) -> Arc<dyn RemoteBrowserBackend> {
        Arc::clone(&self.service) as Arc<dyn RemoteBrowserBackend>
    }

    pub async fn readiness(&self) -> Result<(), RemoteBrowserError> {
        self.shared.readiness().await
    }

    /// Opens a headless tab at `url` (a remote caller's: `file:` and other schemes are refused)
    /// in the [`headless_scope`]. When `awake` is given, the tab takes a lease of it once it has
    /// opened, and holds it while it lives; a refused or failed open never takes one.
    pub async fn open_tab(
        &self,
        url: &str,
        viewport: (u32, u32),
        awake: Option<&ActivityLease>,
    ) -> Result<RemoteBrowserSessionSummary, RemoteBrowserError> {
        let url = validate_url_with_context(url, BrowserSecurityContext::Remote)
            .map_err(manager_error)?;
        self.shared.readiness().await?;
        let scope = headless_scope();
        let (width, height) = clamp_viewport(viewport);
        let state = self
            .shared
            .manager
            .register_session(CreateBrowserRequest {
                browser_id: Some(format!(
                    "{HEADLESS_BROWSER_ID_PREFIX}{}",
                    uuid::Uuid::new_v4()
                )),
                workspace_id: Some(scope.workspace_id.clone()),
                worktree_path: (!scope.worktree_slug.is_empty())
                    .then(|| scope.worktree_slug.clone()),
                url: url.clone(),
                profile: None,
                zoom_factor: None,
                bounds: Some(LogicalRect {
                    x: 0.0,
                    y: 0.0,
                    width: f64::from(width),
                    height: f64::from(height),
                }),
                visible: Some(true),
            })
            .map_err(manager_error)?;
        let tab = state.webview_label.clone();
        // Registered before the engine opens it, so the events of its first load are routed.
        self.shared.tabs.lock().insert(
            tab.clone(),
            HeadlessTab {
                browser_id: state.browser_id.clone(),
                _awake: None,
            },
        );
        let engine = Arc::clone(&self.shared.engine);
        let events = self.shared.events();
        let (open_tab, open_url) = (tab.clone(), url.clone());
        let opened = ferryx_foundation::blocking::run_blocking(move || {
            Ok(engine.open(&open_tab, &open_url, (width, height), events))
        })
        .await
        .unwrap_or_else(|error| Err(RemoteBrowserError::ExecutionFailed(error.message)));
        if let Err(error) = opened {
            // The engine may have created its side of the tab before the failure: close it too.
            let closing = tab.clone();
            let _ = self
                .shared
                .on_engine(move |engine| {
                    engine.close(&closing);
                    Ok(())
                })
                .await;
            self.shared.forget(&tab);
            return Err(error);
        }
        // A tab the engine already closed again holds nothing.
        if let Some(open) = self.shared.tabs.lock().get_mut(&tab) {
            open._awake = awake.map(ActivityLease::attach);
        }
        Ok(RemoteBrowserSessionSummary {
            browser_id: state.browser_id,
            title: None,
            url: Some(url),
            visible: true,
        })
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
        let tab = self
            .shared
            .tab_of(browser_id)
            .ok_or_else(|| RemoteBrowserError::NotFound(browser_id.to_string()))?;
        self.shared
            .on_engine(move |engine| engine.fill(&tab, script.to_string()))
            .await
    }

    /// Closes a headless tab this backend owns and lets go of its awake lease. Any other id,
    /// a desktop tab's included, is [`RemoteBrowserError::NotFound`].
    pub async fn close_tab(&self, browser_id: &str) -> Result<(), RemoteBrowserError> {
        let tab = is_headless_browser_id(browser_id)
            .then(|| self.shared.tab_of(browser_id))
            .flatten()
            .ok_or_else(|| RemoteBrowserError::NotFound(browser_id.to_string()))?;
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

/// Frames of headless tabs, encoded as each viewer negotiated. The capture loop names a tab by
/// its webview label, which is the tab's engine id.
struct HeadlessFrameSource {
    engine: Arc<dyn HeadlessEngine>,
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
            let frame = self.engine.frame(webview_label).ok_or_else(|| {
                IpcError::internal(format!(
                    "headless tab {webview_label} has painted no frame yet"
                ))
            })?;
            ferryx_foundation::blocking::run_blocking(move || encode_frame(&frame, options)).await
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
    if width == 0 || height == 0 || frame.bgra.len() != width as usize * height as usize * 4 {
        return Err(IpcError::internal(
            "a headless frame does not match its size",
        ));
    }
    let rgb: Vec<u8> = frame
        .bgra
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|pixel| [pixel[2], pixel[1], pixel[0]])
        .collect();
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
        SnapshotFormat::Png => image::codecs::png::PngEncoder::new(&mut bytes).write_image(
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

/// Runs the commands of headless tabs: engine navigation, and the page scripts the desktop
/// runs for snapshots, clicks, fills and keys.
#[cfg(feature = "desktop")]
struct HeadlessCommandExecutor {
    shared: Arc<Shared>,
}

#[cfg(feature = "desktop")]
impl super::browser_backend::BrowserCommandExecutor for HeadlessCommandExecutor {
    fn execute<'a>(
        &'a self,
        ctx: BrowserCommandContext,
    ) -> BoxFuture<'a, Result<BrowserCommandResult, RemoteBrowserError>> {
        Box::pin(self.shared.execute(ctx))
    }
}

#[cfg(feature = "desktop")]
impl Shared {
    async fn execute(
        &self,
        ctx: BrowserCommandContext,
    ) -> Result<BrowserCommandResult, RemoteBrowserError> {
        use crate::browser::remote_input::{decode_action_result, decode_point_click_result};
        use crate::browser_input as page;
        let browser_id = ctx.browser_id.as_str();
        // The service backend has already checked the command's fences.
        let state = self.manager.get_state(browser_id).map_err(manager_error)?;
        let tab = state.webview_label.as_str();
        let params = || {
            ctx.params.as_ref().ok_or_else(|| {
                RemoteBrowserError::InvalidRequest(format!("{} requires params", ctx.command))
            })
        };
        let done =
            |value: Option<serde_json::Value>| -> Result<BrowserCommandResult, RemoteBrowserError> {
                Ok(BrowserCommandResult {
                    success: true,
                    value,
                })
            };
        match ctx.command.as_str() {
            "navigate" => {
                let url = params()?
                    .get("url")
                    .and_then(|url| url.as_str())
                    .ok_or_else(|| {
                        RemoteBrowserError::InvalidRequest("missing url param".into())
                    })?;
                let url = self
                    .manager
                    .update_url_with_context(browser_id, url, BrowserSecurityContext::Remote)
                    .map_err(manager_error)?;
                let target = tab.to_owned();
                self.on_engine(move |engine| engine.navigate(&target, &url))
                    .await?;
                let state = self.manager.get_state(browser_id).map_err(manager_error)?;
                done(Some(serde_json::json!({
                    "browserId": state.browser_id,
                    "url": state.url,
                    "generation": state.generation.to_string(),
                })))
            }
            "back" | "forward" => {
                let forward = ctx.command == "forward";
                self.manager
                    .begin_history_navigation(browser_id, forward)
                    .map_err(manager_error)?;
                let target = tab.to_owned();
                self.on_engine(move |engine| engine.history(&target, forward))
                    .await?;
                done(None)
            }
            "reload" => {
                self.manager
                    .begin_reload(browser_id)
                    .map_err(manager_error)?;
                let target = tab.to_owned();
                self.on_engine(move |engine| engine.reload(&target)).await?;
                done(None)
            }
            "snapshot" => {
                if ctx
                    .params
                    .as_ref()
                    .and_then(|params| params.get("mode"))
                    .and_then(|mode| mode.as_str())
                    == Some("text")
                {
                    return Err(RemoteBrowserError::InvalidRequest(
                        "a headless tab serves the reference snapshot only, not text mode".into(),
                    ));
                }
                let result = self
                    .engine
                    .evaluate(tab, page::AUTOMATION_SNAPSHOT_SCRIPT)
                    .await?;
                page::remote_snapshot_result(&self.manager, browser_id, state.generation, &result)
            }
            "click" => {
                let script = page::remote_click_script(&self.manager, browser_id, params()?)?;
                let result = self.engine.evaluate(tab, &script).await?;
                decode_point_click_result(&result)
                    .map_err(page::point_click_decode_error_to_remote)?;
                done(Some(serde_json::json!({ "clicked": true })))
            }
            "fill" => {
                let script =
                    page::build_fill_script(Some(self.manager.as_ref()), browser_id, params()?)?;
                let result = self.engine.evaluate(tab, &script).await?;
                decode_action_result(&result).map_err(page::fill_decode_error_to_remote)?;
                done(Some(serde_json::json!({ "filled": true })))
            }
            "keypress" | "scroll" | "insertText" => {
                let script =
                    crate::browser::remote_input::build_input_script(&ctx.command, params()?)
                        .map_err(|error| RemoteBrowserError::InvalidRequest(error.to_string()))?;
                self.engine.evaluate(tab, &script).await?;
                done(Some(serde_json::json!({ "dispatched": true })))
            }
            other => Err(RemoteBrowserError::InvalidRequest(format!(
                "'{other}' is not available on a headless tab"
            ))),
        }
    }
}

/// The real engine: `ferryx_engine` started headless under the `remote-headless` profile.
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
            (width, height): (u32, u32),
            events: TabEvents,
        ) -> Result<(), RemoteBrowserError> {
            self.readiness()?;
            let engine_dir = cef_engine::engine_dir(&self.data_root)
                .ok_or(RemoteBrowserError::EngineNotInstalled { installable: true })?;
            let cache_dir = headless_profile_dir(&self.data_root);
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
                HEADLESS_PROFILE_ID,
                sink,
                tab,
                rect,
                url,
                true,
                None,
                &cef_engine::OpenRequest::default(),
            )
            .map_err(manager_error)
        }

        fn close(&self, tab: &str) {
            let _ = cef_engine::close(tab);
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
            Event::Crashed { .. } => return,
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

/// The browser a daemon serves: the desktop app's (`gui`, reached over its local socket) while
/// one is attached, and the headless tabs, which are routed by id whether or not it is.
pub struct DaemonBrowserBackend {
    gui: Arc<dyn RemoteBrowserBackend>,
    headless: Arc<HeadlessBrowserBackend>,
    /// Subscriptions of headless tabs, so a lease call naming only its subscription is routed. A
    /// claim may name the socket's own subscription id rather than the one `subscribe_viewer` gave.
    headless_subscriptions: Mutex<std::collections::HashSet<String>>,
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

    fn route_subscription(&self, subscription_id: &str) -> Arc<dyn RemoteBrowserBackend> {
        if self.headless_subscriptions.lock().contains(subscription_id) {
            self.headless.service()
        } else {
            Arc::clone(&self.gui)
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
        let backend = self.route(&ctx.browser_id);
        Box::pin(async move { backend.execute_command(ctx).await })
    }

    fn request_help<'a>(
        &'a self,
        browser_id: &'a str,
        reason: &'a str,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move { self.route(browser_id).request_help(browser_id, reason).await })
    }

    fn done_handoff<'a>(
        &'a self,
        browser_id: &'a str,
        cancel: bool,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move { self.route(browser_id).done_handoff(browser_id, cancel).await })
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
            let backend = self.route_subscription(subscription_id);
            self.headless_subscriptions.lock().remove(subscription_id);
            backend.release_driver(subscription_id, lease_epoch).await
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
            self.route_subscription(subscription_id)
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
            self.route(browser_id)
                .unsubscribe_viewer(browser_id, subscription_id)
                .await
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

    /// An engine that opens no process: tabs, frames, page answers and installs are scripted.
    pub struct FakeEngine {
        pub readiness: Mutex<Result<(), RemoteBrowserError>>,
        pub opened: Mutex<Vec<(String, String, (u32, u32))>>,
        pub closed: Mutex<Vec<String>>,
        pub fills: Mutex<Vec<String>>,
        pub events: Mutex<Option<TabEvents>>,
        pub frame: Mutex<Option<HeadlessFrame>>,
        /// When set, a tab's frame is read from here instead of `frame`.
        pub frame_source: Mutex<Option<FrameSource>>,
        pub eval_answer: Mutex<String>,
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
                closed: Mutex::new(Vec::new()),
                fills: Mutex::new(Vec::new()),
                events: Mutex::new(None),
                frame: Mutex::new(None),
                frame_source: Mutex::new(None),
                eval_answer: Mutex::new("undefined".into()),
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

        fn close(&self, tab: &str) {
            self.closed.lock().push(tab.to_string());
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
            _script: &'a str,
        ) -> BoxFuture<'a, Result<String, RemoteBrowserError>> {
            let answer = self.eval_answer.lock().clone();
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
