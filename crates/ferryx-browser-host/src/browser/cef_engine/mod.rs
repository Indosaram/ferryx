//! Chromium (CEF) engine for browser panes on Windows, macOS and Linux (X11/XWayland).
//!
//! Used once the engine is installed (Settings > Browser, see `engine_install`), or when
//! `FERRYX_CEF_ENGINE_DIR` names a local engine build. One engine process serves every tab of
//! one browser profile, so cookies, logins and extensions are shared by those tabs. Ferryx
//! drives it with the line protocol in `ferryx-browser-engine-protocol`: commands on the
//! engine's stdin, events on its stdout. Each tab is a Chrome-style window the engine keeps
//! over the tab's pane: a child window of the Ferryx window on Windows, a borderless window
//! ordered directly above it on macOS, a child X window of the Ferryx toplevel on Linux.
//! A headless engine ([`HEADLESS_PARENT`], any OS) has no window: its tabs paint off screen
//! and [`headless_osr`] keeps their latest frames.
//! Closing stdin ends the engine.

use crate::browser::bridge::keys::{self, Chord, KeyId, KeyPlatform};
use crate::browser::{BrowserAppearance, BrowserError, LogicalRect};
pub use ferryx_browser_engine_protocol::{ClosedReason, Event, PrintPdfOptions};
use ferryx_browser_engine_protocol::{
    Command as EngineCommand, ExtensionCall, KeyChord, Rect, MODIFIER_ALT, MODIFIER_COMMAND,
    MODIFIER_CONTROL, MODIFIER_SHIFT,
};
use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as platform;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
pub mod challenges;
pub mod headless_osr;
pub mod system;

#[cfg(target_os = "linux")]
pub use linux::{OFFSCREEN_PARENT, WAYLAND_FALLBACK_MESSAGE, WAYLAND_REASON};
pub use platform::ENGINE_EXE;
#[cfg(target_os = "windows")]
pub use windows::grant_sandbox_read;

/// Desktop Wayland subsurface hooks registered by `ferryx`'s `wayland_osr` on Linux so this
/// crate stays free of GTK, Wayland, and Tauri dependencies.
#[cfg(target_os = "linux")]
pub trait OsrSurfaceHooks: Send + Sync {
    fn set_buffer(
        &self,
        tab: &str,
        generation: u32,
        layout: ferryx_browser_engine_protocol::osr::BufferLayout,
        path: &str,
    );
    fn present(
        &self,
        tab: &str,
        generation: u32,
        slot: u32,
        damage: &[ferryx_browser_engine_protocol::Rect],
    ) -> bool;
    fn set_visible(&self, browser_id: &str, visible: bool);
    fn forget(&self, browser_id: &str);
}

#[cfg(target_os = "linux")]
static OSR_SURFACE_HOOKS: std::sync::OnceLock<&'static dyn OsrSurfaceHooks> =
    std::sync::OnceLock::new();

/// Registers the desktop Wayland OSR surface hooks once at startup/attach on Linux.
#[cfg(target_os = "linux")]
pub fn register_osr_surface_hooks(hooks: &'static dyn OsrSurfaceHooks) {
    let _ = OSR_SURFACE_HOOKS.set(hooks);
}

/// The engine "parent" of a headless engine, on any OS: no Ferryx window, every tab paints off
/// screen into shared memory and [`headless_osr`] reads the frames.
pub const HEADLESS_PARENT: isize = -1;

/// The engine switch that makes every tab windowless (off screen).
const OSR_SWITCH: &str = "--ferryx-osr";

/// What a headless engine ([`HEADLESS_PARENT`]) adds to its command line: windowless tabs
/// painted in software. Nothing it paints is shown, and a headless host has no GPU (a daemon may
/// not reach one either), so no GPU process is started.
const HEADLESS_SWITCHES: [&str; 3] = [OSR_SWITCH, "--disable-gpu", "--disable-gpu-compositing"];

/// Starts a headless engine: [`HEADLESS_SWITCHES`], and on Linux no display in its environment.
/// The engine picks Chromium's X11 platform whenever `DISPLAY` is set and its headless platform
/// otherwise (`engine/osr.rs`, `ozone_platform`); a daemon's `DISPLAY` is inherited and may
/// name a server that is gone (or never existed), and Chromium's X11 platform exits at startup
/// without one. A headless engine shows nothing, so it never needs an X server.
fn configure_headless(command: &mut Command) {
    command.args(HEADLESS_SWITCHES);
    #[cfg(target_os = "linux")]
    command.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
}

/// A pane rectangle in the units the engine places windows in: pixels relative to the Ferryx
/// window on Windows, screen points from the top-left on macOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl From<PhysicalRect> for Rect {
    fn from(rect: PhysicalRect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }
}

/// Receives an engine's events with the profile it serves. Runs on the engine's reader thread.
pub type EventSink = Arc<dyn Fn(&str, Event) + Send + Sync>;

struct EngineProcessInner {
    pid: u32,
    #[cfg(unix)]
    reaped: Mutex<bool>,
    #[cfg(windows)]
    dup_handle: Mutex<Option<std::os::windows::io::OwnedHandle>>,
    exit_status: Mutex<Option<Option<std::process::ExitStatus>>>,
    exited: Condvar,
}

/// Handle to a running or quitting CEF engine process, backed by one blocking waiter thread
/// that reaps the child with 0% idle CPU and wakes waiters immediately on exit.
#[derive(Clone)]
struct EngineProcess {
    inner: Arc<EngineProcessInner>,
}

#[cfg(windows)]
fn duplicate_process_handle(child: &Child) -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use windows_sys::Win32::Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut dup: HANDLE = std::ptr::null_mut();
    // SAFETY: `child.as_raw_handle()` is a live process handle owned by `child`;
    // both process handles are the current-process pseudo-handle.
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            child.as_raw_handle() as HANDLE,
            GetCurrentProcess(),
            &mut dup,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `DuplicateHandle` succeeded and returned a freshly owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(dup as RawHandle) })
}

impl EngineProcess {
    fn prepare(child: &Child) -> std::io::Result<Self> {
        #[cfg(windows)]
        let dup_handle = duplicate_process_handle(child)?;
        Ok(Self {
            inner: Arc::new(EngineProcessInner {
                pid: child.id(),
                #[cfg(unix)]
                reaped: Mutex::new(false),
                #[cfg(windows)]
                dup_handle: Mutex::new(Some(dup_handle)),
                exit_status: Mutex::new(None),
                exited: Condvar::new(),
            }),
        })
    }

    fn spawn_waiter(
        &self,
        child: Child,
        thread_name: String,
        watch: Option<(String, std::sync::mpsc::Receiver<()>)>,
    ) -> std::io::Result<()> {
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || wait_and_reap(child, inner, watch))
            .map(|_| ())
    }

    #[cfg(any(test, feature = "test-support"))]
    fn spawn_detached(mut child: Child) -> std::io::Result<Self> {
        let process = match Self::prepare(&child) {
            Ok(process) => process,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        process.spawn_waiter(child, "cef-engine-exit-test".into(), None)?;
        Ok(process)
    }

    fn pid(&self) -> u32 {
        self.inner.pid
    }

    fn has_exited(&self) -> bool {
        self.inner.exit_status.lock().is_some()
    }

    fn wait(&self) -> Option<std::process::ExitStatus> {
        let mut status = self.inner.exit_status.lock();
        while status.is_none() {
            self.inner.exited.wait(&mut status);
        }
        (*status).flatten()
    }

    fn wait_timeout(&self, timeout: Duration) -> bool {
        let mut status = self.inner.exit_status.lock();
        if status.is_some() {
            return true;
        }
        if timeout.is_zero() {
            return false;
        }
        let deadline = std::time::Instant::now() + timeout;
        while status.is_none() {
            if self
                .inner
                .exited
                .wait_until(&mut status, deadline)
                .timed_out()
            {
                return status.is_some();
            }
        }
        true
    }

    fn kill(&self) {
        #[cfg(unix)]
        {
            let reaped = self.inner.reaped.lock();
            if !*reaped {
                // SAFETY: `reaped` is false and the waiter only sets it to true and reaps
                // the child after acquiring this lock, so `pid` cannot have been recycled.
                unsafe {
                    libc::kill(self.inner.pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::HANDLE;
            use windows_sys::Win32::System::Threading::TerminateProcess;

            let handle = self.inner.dup_handle.lock();
            if let Some(handle) = handle.as_ref() {
                // SAFETY: `handle` is an owned duplicated process handle kept alive under the lock.
                unsafe {
                    let _ = TerminateProcess(handle.as_raw_handle() as HANDLE, 1);
                }
            }
        }
    }
}

/// Blocks on OS process exit with zero polling, reaps the child safely without PID-reuse
/// races, notifies any exit waiters, and tears down orphaned tabs if the engine died while
/// still registered in [`ENGINES`].
fn wait_and_reap(
    mut child: Child,
    inner: Arc<EngineProcessInner>,
    watch: Option<(String, std::sync::mpsc::Receiver<()>)>,
) {
    let status = {
        #[cfg(unix)]
        {
            loop {
                // SAFETY: zero-initialized `siginfo_t` is valid as an out-param to `waitid`.
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                // Peek exit without reaping (`WNOWAIT`) so the PID stays reserved until we
                // synchronize with any concurrent `kill()` under `inner.reaped`.
                let rc = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        inner.pid as libc::id_t,
                        &mut info,
                        libc::WEXITED | libc::WNOWAIT,
                    )
                };
                if rc == 0 {
                    break;
                }
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            {
                let mut reaped = inner.reaped.lock();
                *reaped = true;
            }
            child.wait().ok()
        }
        #[cfg(windows)]
        {
            let status = child.wait().ok();
            let handle = inner.dup_handle.lock().take();
            drop(handle);
            status
        }
        #[cfg(not(any(unix, windows)))]
        {
            child.wait().ok()
        }
    };
    {
        let mut exit_status = inner.exit_status.lock();
        *exit_status = Some(status);
        inner.exited.notify_all();
    }
    if let Some((profile, reader_finished)) = watch {
        finish_engine_watch(&profile, inner.pid, &reader_finished);
    }
}

struct Engine {
    process: EngineProcess,
    input: EngineInput,
    /// The Ferryx window the engine's windows sit in (Windows) or above (macOS).
    parent: isize,
    sink: EventSink,
    /// How to start this engine again after a crash; `None` never restarts it.
    relaunch: Option<Relaunch>,
}

/// An engine's command input: lines go through a queue to one writer thread that owns the
/// engine's stdin, so a send never blocks its caller. An engine reads stdin only once its
/// Chromium context is up (`on_context_initialized`), and a write to a full pipe blocks: written
/// straight from `send`, under the [`ENGINES`] lock, one engine that stopped reading held up
/// every other engine's commands, every tab create and the window close. Dropping it closes
/// stdin once the queued lines are written, which tells the engine to quit.
struct EngineInput {
    lines: std::sync::mpsc::Sender<String>,
}

impl EngineInput {
    fn spawn(stdin: impl Write + Send + 'static, profile: &str, pid: u32) -> std::io::Result<Self> {
        let (lines, queued) = std::sync::mpsc::channel();
        let profile = profile.to_string();
        std::thread::Builder::new()
            .name(format!("cef-engine-input-{profile}"))
            .spawn(move || write_commands(stdin, queued, &profile, pid))?;
        Ok(Self { lines })
    }

    /// Queues one command line; `false` once the writer stopped, because the engine stopped
    /// taking commands.
    fn send(&self, line: String) -> bool {
        self.lines.send(line).is_ok()
    }
}

/// Writes the queued command lines in order until the queue closes, then closes stdin.
fn write_commands(
    mut stdin: impl Write,
    queued: std::sync::mpsc::Receiver<String>,
    profile: &str,
    pid: u32,
) {
    for line in queued {
        if let Err(error) = writeln!(stdin, "{line}").and_then(|()| stdin.flush()) {
            // The engine's helper processes can hold its stdout open after it died, so the
            // reader may never see the end of it: a refused command is the engine's end too.
            tracing::warn!(%profile, %error, "CEF engine stopped taking commands");
            engine_gone(profile, pid);
            return;
        }
    }
}

/// An owned [`EngineLaunch`]: what a crashed engine is restarted with.
#[derive(Clone)]
struct Relaunch {
    engine_dir: PathBuf,
    cache_dir: Option<PathBuf>,
    parent: isize,
}

impl Relaunch {
    fn launch(&self) -> EngineLaunch<'_> {
        EngineLaunch {
            engine_dir: &self.engine_dir,
            cache_dir: self.cache_dir.as_deref(),
            parent: self.parent,
        }
    }
}

struct Tab {
    profile: String,
    /// The tab's native window once the engine reported it (Windows).
    handle: Option<isize>,
    /// The page's last address, rectangle and visibility: what a restarted engine reopens.
    url: String,
    rect: PhysicalRect,
    visible: bool,
    /// The JavaScript dialog the page shows, as `(type, message)`, between the engine's
    /// `DialogOpened` and `DialogClosed`: a DevTools call that times out names it.
    dialog: Option<(String, String)>,
    /// The engine reported this open's window (`Created`), or it adopted an existing one. The
    /// engine writes its events in order, so a page close of this window always comes after its
    /// `Created`: a `Closed` before it is from an earlier window of the same id.
    created: bool,
    /// The Ferryx session this open belongs to (`BrowserState::session_sequence`), so a close
    /// the engine reports is stamped with the closed window's session, not a newer one.
    session_sequence: Option<u64>,
    /// Tells this open's entry apart from a later one under the same id.
    open_id: u64,
    /// The caller's open this entry serves, kept across a crash reopen, so the caller giving it
    /// up ([`abandon_open`]) finds it and no later open under the same id.
    request: Option<OpenRequest>,
    /// The device scale last sent to an off-screen tab, in thousandths.
    scale_permille: Option<u32>,
    /// Optional ephemeral sub-profile partition token (`subprofile:<parent>:<slug>`).
    sub_profile: Option<String>,
}

static NEXT_OPEN_ID: AtomicU64 = AtomicU64::new(1);

/// One caller's open of a tab, shared by the caller and the [`open`] it runs. A caller that stops
/// waiting gives it up with [`abandon_open`]. Its flag is read and set only under the [`TABS`]
/// lock, so the abandon and the open's registration are one step: the open either finds it
/// abandoned and registers nothing, or registered first and the abandon finds its entry.
#[derive(Clone, Default)]
pub struct OpenRequest(Arc<AtomicBool>);

impl OpenRequest {
    fn is(&self, other: &OpenRequest) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Tab {
    fn new(profile: impl Into<String>) -> Self {
        Self {
            profile: profile.into(),
            handle: None,
            url: String::new(),
            rect: PhysicalRect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            visible: false,
            dialog: None,
            created: false,
            session_sequence: None,
            open_id: NEXT_OPEN_ID.fetch_add(1, Ordering::Relaxed),
            request: None,
            scale_permille: None,
            sub_profile: None,
        }
    }
}

/// A tab of an engine that ended, as [`engine_gone`] found it: what a restart reopens.
struct Orphan {
    tab: String,
    url: String,
    rect: PhysicalRect,
    visible: bool,
    /// The open the tab's entry was then, so a restart skips a tab Ferryx closed or opened again.
    open_id: u64,
    sub_profile: Option<String>,
}

static ENGINES: LazyLock<Mutex<HashMap<String, Engine>>> = LazyLock::new(Default::default);
/// Held from the "is it running" check to the engine's registration: two tabs of one profile
/// opening at once (a restored tab and an inbound link on a cold launch) would otherwise start
/// two engines on one profile dir, and the second fails CEF initialization.
static LAUNCHING: Mutex<()> = Mutex::new(());
static TABS: LazyLock<Mutex<HashMap<String, Tab>>> = LazyLock::new(Default::default);
/// Wakes [`wait_for_tabs`] when a tab registers.
static TAB_OPENED: LazyLock<tokio::sync::Notify> = LazyLock::new(Default::default);
/// An engine told to quit (its last tab closed) whose process may still run: Chromium refuses
/// a profile dir another live engine holds, so the next engine of that profile waits on the
/// single [`EngineProcess`] waiter until it exits.
static EXITING: LazyLock<Mutex<HashMap<String, EngineProcess>>> = LazyLock::new(Default::default);
/// How long a quitting engine gets before the next engine of its profile ends it.
pub const PREVIOUS_ENGINE_EXIT_TIMEOUT: Duration = Duration::from_secs(10);

/// How the profile's previous engine was out of the way of a new one.
#[derive(Debug, PartialEq, Eq)]
enum PreviousEngine {
    None,
    Exited,
    Killed,
}

/// Makes sure the profile's previous engine is gone: waits up to `timeout` for it to quit, then
/// kills it. Blocking; runs under [`LAUNCHING`].
fn end_previous_engine(profile: &str, timeout: Duration) -> PreviousEngine {
    let Some(previous) = EXITING.lock().remove(profile) else {
        return PreviousEngine::None;
    };
    if previous.wait_timeout(timeout) {
        return PreviousEngine::Exited;
    }
    tracing::warn!(%profile, "the previous Chromium engine did not quit in time; ending it");
    previous.kill();
    let _ = previous.wait();
    PreviousEngine::Killed
}

/// A DevTools call waiting for its answer: the profile whose engine runs it, and the waiter.
struct PendingDevtools {
    profile: String,
    reply: tokio::sync::oneshot::Sender<(bool, String)>,
}

static DEVTOOLS_CALLS: LazyLock<Mutex<HashMap<u32, PendingDevtools>>> =
    LazyLock::new(Default::default);
static NEXT_DEVTOOLS_ID: AtomicU32 = AtomicU32::new(1);
/// Extension calls waiting for their answer, like [`DEVTOOLS_CALLS`] (ids of their own).
static EXTENSION_CALLS: LazyLock<Mutex<HashMap<u32, PendingDevtools>>> =
    LazyLock::new(Default::default);
static NEXT_EXTENSION_ID: AtomicU32 = AtomicU32::new(1);

/// What each profile's running engine announced in its `features` line
/// (`ferryx_browser_engine_protocol::ENGINE_FEATURES`). An engine that predates the line
/// announces nothing, so a session call or an event-driven tool is refused for it instead of
/// being sent to an engine that would drop it.
static ENGINE_FEATURES: LazyLock<Mutex<HashMap<String, HashSet<String>>>> =
    LazyLock::new(Default::default);
/// Notified when an engine announces `Event::Features` or exits, so cold-started
/// sub-profile opens wait for feature announcement without polling.
static ENGINE_FEATURES_NOTIFY: Condvar = Condvar::new();
const SUB_PROFILE_FEATURE_WAIT: Duration = Duration::from_secs(5);

fn wait_for_profile_feature(profile: &str, feature: &str, wait_budget: Duration) -> bool {
    let deadline = Instant::now() + wait_budget;
    let mut features = ENGINE_FEATURES.lock();
    loop {
        if let Some(announced) = features.get(profile) {
            return announced.contains(feature);
        }
        // Check `TABS` then `ENGINES` while holding `ENGINE_FEATURES` (strict lock order:
        // `ENGINE_FEATURES` -> `TABS` -> `ENGINES`) so neither `Event::Created` nor engine
        // shutdown can race between this check and `wait_until`.
        let legacy_already_created = TABS
            .lock()
            .values()
            .any(|tab| tab.profile == profile && tab.created);
        if legacy_already_created {
            return false;
        }
        if !ENGINES.lock().contains_key(profile) {
            return false;
        }
        if ENGINE_FEATURES_NOTIFY
            .wait_until(&mut features, deadline)
            .timed_out()
        {
            return features
                .get(profile)
                .is_some_and(|announced| announced.contains(feature));
        }
    }
}

/// Whether the engine serving `browser_id` announced `feature`.
pub fn tab_engine_supports(browser_id: &str, feature: &str) -> bool {
    let Some(profile) = TABS.lock().get(browser_id).map(|tab| tab.profile.clone()) else {
        return false;
    };
    ENGINE_FEATURES
        .lock()
        .get(&profile)
        .is_some_and(|features| features.contains(feature))
}

/// Whether the running Chromium engine for `browser_id` still draws Chromium's own top toolbar.
///
/// Engines built with [`ferryx_browser_engine_protocol::FEATURE_NO_CHROME_TOOLBAR`] render with
/// `ChromeToolbarType::NONE` so Ferryx draws a single unified top bar across both engines.
/// Returns `false` for off-screen tabs and modern engines, and `true` when:
/// - the tab's engine announced a feature set without `no-chrome-toolbar`, OR
/// - the tab's window was already created (`tab.created`) by a pre-`Event::Features` legacy engine.
pub fn tab_draws_chrome(browser_id: &str) -> bool {
    if is_offscreen(browser_id) {
        return false;
    }
    let Some((profile, created)) = TABS
        .lock()
        .get(browser_id)
        .map(|tab| (tab.profile.clone(), tab.created))
    else {
        return false;
    };
    let features = ENGINE_FEATURES.lock();
    match features.get(&profile) {
        Some(announced) => {
            !announced.contains(ferryx_browser_engine_protocol::FEATURE_NO_CHROME_TOOLBAR)
        }
        None => created,
    }
}

/// Whether any currently running non-offscreen Chromium engine draws Chromium's own top toolbar
/// (a legacy engine binary that has not announced `no-chrome-toolbar`).
pub fn any_engine_draws_chrome() -> bool {
    let windowed_profiles: HashSet<String> = ENGINES
        .lock()
        .iter()
        .filter(|(_, engine)| !is_offscreen_parent(engine.parent))
        .map(|(profile, _)| profile.clone())
        .collect();
    if windowed_profiles.is_empty() {
        return false;
    }
    let created_profiles: HashSet<String> = TABS
        .lock()
        .values()
        .filter(|tab| tab.created)
        .map(|tab| tab.profile.clone())
        .collect();
    let features = ENGINE_FEATURES.lock();
    windowed_profiles
        .iter()
        .any(|profile| match features.get(profile) {
            Some(announced) => {
                !announced.contains(ferryx_browser_engine_protocol::FEATURE_NO_CHROME_TOOLBAR)
            }
            None => created_profiles.contains(profile),
        })
}

/// Ids at and above this belong to the engine's own vault DevTools calls on the same browser
/// (`engine/vault.rs`), so Ferryx's calls stay below it and never collide with them.
const ENGINE_OWN_DEVTOOLS_IDS: u32 = 1_000_000;

/// Next DevTools message id: positive and below [`ENGINE_OWN_DEVTOOLS_IDS`] (so inside `i32`,
/// as CEF's message ids are).
fn next_devtools_id() -> u32 {
    loop {
        let id = NEXT_DEVTOOLS_ID.fetch_add(1, Ordering::Relaxed) % ENGINE_OWN_DEVTOOLS_IDS;
        if id != 0 {
            return id;
        }
    }
}

/// The engine directory: a local build named by `FERRYX_CEF_ENGINE_DIR`, else the installed
/// engine under the app data dir. `None` keeps tabs on the system webview.
pub fn engine_dir(data_dir: &Path) -> Option<PathBuf> {
    let dir = match std::env::var_os("FERRYX_CEF_ENGINE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => crate::browser::engine_install::install_dir(data_dir),
    };
    dir.join(ENGINE_EXE).is_file().then_some(dir)
}

pub fn is_cef_tab(browser_id: &str) -> bool {
    TABS.lock().contains_key(browser_id)
}

/// Records the dialog a tab's page opened or closed (engine `DialogOpened`/`DialogClosed`). A
/// load that starts takes the old document and its dialog away, even when the engine sent no
/// `DialogClosed` for it.
fn note_dialog(event: &Event) {
    match event {
        Event::DialogOpened { tab, kind, message } => {
            if let Some(entry) = TABS.lock().get_mut(tab) {
                entry.dialog = Some((kind.clone(), message.clone()));
            }
        }
        Event::DialogClosed { tab }
        | Event::Loading {
            tab, loading: true, ..
        } => {
            if let Some(entry) = TABS.lock().get_mut(tab) {
                entry.dialog = None;
            }
        }
        _ => {}
    }
}

/// The failure of a DevTools call that got no answer in time: a dialog the page still shows
/// blocks its script, so that is named instead of a bare timeout.
fn timed_out(browser_id: &str, method: &str) -> BrowserError {
    match TABS
        .lock()
        .get(browser_id)
        .and_then(|tab| tab.dialog.clone())
    {
        Some((kind, message)) => BrowserError::DialogBlocking { kind, message },
        None => {
            BrowserError::AutomationFailed(format!("{method} timed out in the Chromium engine"))
        }
    }
}

/// Tabs between the start of [`open`] and its end: already on the Chromium engine, not yet in
/// [`TABS`] (the engine may still be launching). Neither served nor gone. Each holds the last
/// navigation made while the open ran (see [`queue_navigation`]).
static OPENING: LazyLock<Mutex<HashMap<String, Option<String>>>> = LazyLock::new(Default::default);

pub fn is_opening(browser_id: &str) -> bool {
    OPENING.lock().contains_key(browser_id)
}

/// Records `url` as the page a tab whose open is running goes to once the engine holds it (the
/// open loads the URL it started with). `false` when no open of the tab runs.
pub fn queue_navigation(browser_id: &str, url: &str) -> bool {
    match OPENING.lock().get_mut(browser_id) {
        Some(queued) => {
            *queued = Some(url.to_string());
            true
        }
        None => false,
    }
}

/// Marks `browser_id` as opening until dropped. Taken before the session is switched to the
/// engine, so no moment exists where the tab looks gone while its open is still running.
pub struct OpeningTab(String);

impl OpeningTab {
    /// Ends the opening state and returns the navigation queued while it lasted. Both happen
    /// under one lock, so a later navigation finds the tab served instead of queueing unseen.
    pub fn finish(self) -> Option<String> {
        OPENING.lock().remove(&self.0).flatten()
    }
}

impl Drop for OpeningTab {
    fn drop(&mut self) {
        OPENING.lock().remove(&self.0);
    }
}

/// Marks `browser_id` as opening until the guard drops; `None` when an open of it already runs.
pub fn begin_opening(browser_id: &str) -> Option<OpeningTab> {
    let mut opening = OPENING.lock();
    if opening.contains_key(browser_id) {
        return None;
    }
    opening.insert(browser_id.to_string(), None);
    Some(OpeningTab(browser_id.to_string()))
}

/// The ids of all open engine tabs.
pub fn tab_ids() -> Vec<String> {
    TABS.lock().keys().cloned().collect()
}

/// Returns once at least one engine tab is open; parks while there is none.
pub async fn wait_for_tabs() {
    wait_until_any(&TABS, &TAB_OPENED).await;
}

/// Parks until `tabs` holds an entry, woken by [`insert_and_wake`]. A permit stored by an
/// insert nobody was waiting for only costs one re-check: an empty set parks again.
pub async fn wait_until_any<T>(tabs: &Mutex<HashMap<String, T>>, opened: &tokio::sync::Notify) {
    while tabs.lock().is_empty() {
        opened.notified().await;
    }
}

/// Inserts `tab` and wakes [`wait_until_any`] on the same set.
pub fn insert_and_wake<T>(
    tabs: &Mutex<HashMap<String, T>>,
    opened: &tokio::sync::Notify,
    id: &str,
    tab: T,
) {
    tabs.lock().insert(id.to_string(), tab);
    // A stored permit: a waiter that checked just before this insert still wakes.
    opened.notify_one();
}

fn insert_tab(browser_id: &str, tab: Tab) {
    insert_and_wake(&TABS, &TAB_OPENED, browser_id, tab);
}

pub fn to_physical(bounds: &LogicalRect, scale: f64) -> PhysicalRect {
    PhysicalRect {
        x: (bounds.x * scale).round() as i32,
        y: (bounds.y * scale).round() as i32,
        width: (bounds.width * scale).round().max(0.0) as i32,
        height: (bounds.height * scale).round().max(0.0) as i32,
    }
}

fn send(profile: &str, command: &EngineCommand) -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(sent) = fake::send(profile, command) {
        return sent;
    }
    ENGINES
        .lock()
        .get(profile)
        .is_some_and(|engine| engine.input.send(command.to_line()))
}

/// How long a dead engine's process gets to report its own exit status before Ferryx kills it.
const GONE_EXIT_WAIT: Duration = Duration::from_millis(200);
/// Crash restarts allowed per profile inside [`RESTART_WINDOW`]; past that the tabs stay down.
const MAX_RESTARTS: usize = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(60);

/// Crash restart times per profile, oldest first, inside [`RESTART_WINDOW`].
static RESTARTS: LazyLock<Mutex<HashMap<String, VecDeque<Instant>>>> =
    LazyLock::new(Default::default);
/// Profiles whose crashed engine is being restarted with its tabs.
static RESTARTING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Whether the crashed engine of `profile` is being restarted with its tabs: true while the
/// sink handles that engine's `Event::Crashed` when the tabs will come back, false once
/// restarts gave up (the `will_retry` of `browser_engine_crashed`).
pub fn will_restart(profile: &str) -> bool {
    RESTARTING.lock().contains(profile)
}

/// Whether an engine that ended with `status` crashed. Ferryx's own quits never get here (the
/// engine leaves [`ENGINES`] first), so only a clean exit 0 is an ordinary end; a killed or
/// unreapable engine crashed.
fn is_crash(status: Option<std::process::ExitStatus>) -> bool {
    !status.is_some_and(|status| status.success())
}

/// The delay before crash restart number `attempt` (0-based) inside the window, or `None` once
/// [`MAX_RESTARTS`] restarts happened there: the first is immediate, then 1 s, 2 s.
fn restart_delay(recent: &mut VecDeque<Instant>, now: Instant) -> Option<Duration> {
    while recent
        .front()
        .is_some_and(|at| now.duration_since(*at) >= RESTART_WINDOW)
    {
        recent.pop_front();
    }
    if recent.len() >= MAX_RESTARTS {
        return None;
    }
    let attempt = recent.len() as u32;
    recent.push_back(now);
    Some(if attempt == 0 {
        Duration::ZERO
    } else {
        Duration::from_secs(1 << (attempt - 1))
    })
}

/// Forgets a dead engine (only the one with `pid`, not a successor). An engine that exited
/// cleanly reports its tabs closed; a crashed one reports `Event::Crashed` and, within the
/// restart budget, is started again with the same tabs at their last addresses.
fn engine_gone(profile: &str, pid: u32) {
    let engine = {
        let mut engines = ENGINES.lock();
        match engines.get(profile) {
            Some(engine) if engine.process.pid() == pid => engines.remove(profile),
            _ => None,
        }
    };
    let Some(engine) = engine else {
        return;
    };
    // Ferryx did not ask this engine to quit: an engine still running here stopped working.
    let exited = engine.process.wait_timeout(GONE_EXIT_WAIT);
    drop(engine.input);
    if !exited {
        engine.process.kill();
    }
    let status = engine.process.wait();
    let crashed = !exited || is_crash(status);
    // Dropping the waiters tells every DevTools call in flight that the engine is gone.
    DEVTOOLS_CALLS
        .lock()
        .retain(|_, pending| pending.profile != profile);
    EXTENSION_CALLS
        .lock()
        .retain(|_, pending| pending.profile != profile);
    // A restarted engine announces its features again.
    ENGINE_FEATURES.lock().remove(profile);
    ENGINE_FEATURES_NOTIFY.notify_all();
    let restart = engine.relaunch.filter(|_| crashed).and_then(|relaunch| {
        let delay = restart_delay(
            RESTARTS.lock().entry(profile.to_string()).or_default(),
            Instant::now(),
        )?;
        RESTARTING.lock().insert(profile.to_string());
        Some((delay, relaunch))
    });
    let orphaned: Vec<Orphan> = {
        let mut tabs = TABS.lock();
        let ids: Vec<String> = tabs
            .iter()
            .filter(|(_, tab)| tab.profile == profile)
            .map(|(id, _)| id.clone())
            .collect();
        // Tabs coming back keep their entry (and so their engine-tab identity), and so do tabs an
        // ordinary end reports closed, until that report was handled. A final crash forgets them.
        let forget = crashed && restart.is_none();
        ids.into_iter()
            .filter_map(|id| {
                let (url, rect, visible, open_id, sub_profile) = if forget {
                    drop_surface(&id);
                    TAB_ADBLOCK_STATS.lock().remove(&id);
                    tabs.remove(&id).map(|tab| {
                        (tab.url, tab.rect, tab.visible, tab.open_id, tab.sub_profile)
                    })
                } else {
                    tabs.get(&id).map(|tab| {
                        (
                            tab.url.clone(),
                            tab.rect,
                            tab.visible,
                            tab.open_id,
                            tab.sub_profile.clone(),
                        )
                    })
                }?;
                Some(Orphan {
                    tab: id,
                    url,
                    rect,
                    visible,
                    open_id,
                    sub_profile,
                })
            })
            .collect()
    };
    if !crashed {
        for orphan in orphaned {
            // The entry stays while the sink runs, so the close is stamped with the closed
            // window's session (`tab_session_sequence`); only that same entry is removed after.
            (engine.sink)(
                profile,
                Event::Closed {
                    tab: orphan.tab.clone(),
                    reason: ClosedReason::EngineExited,
                },
            );
            remove_entry(&orphan.tab, orphan.open_id);
        }
        return;
    }
    tracing::warn!(%profile, pid, ?status, restarting = restart.is_some(), "the Chromium engine crashed");
    let crashed_tabs = orphaned
        .iter()
        .map(|orphan| ferryx_browser_engine_protocol::CrashedTab {
            tab: orphan.tab.clone(),
            url: orphan.url.clone(),
        })
        .collect();
    (engine.sink)(profile, Event::Crashed { tabs: crashed_tabs });
    let Some((delay, relaunch)) = restart else {
        return;
    };
    let profile = profile.to_string();
    let sink = engine.sink;
    let thread_profile = profile.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("cef-engine-restart-{profile}"))
        .spawn(move || restart_engine(&thread_profile, &relaunch, sink, delay, orphaned));
    if let Err(error) = spawned {
        tracing::warn!(%profile, %error, "could not restart the Chromium engine");
        RESTARTING.lock().remove(&profile);
    }
}

/// Starts a crashed engine again after `delay` and reopens its tabs under their own ids. A
/// failed restart drops the tabs and reports the crash again, this time as final.
fn restart_engine(
    profile: &str,
    relaunch: &Relaunch,
    sink: EventSink,
    delay: Duration,
    tabs: Vec<Orphan>,
) {
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
    let mut failed = Vec::new();
    for orphan in tabs {
        let reopened = reopen(profile, &orphan, || {
            ensure_running(&relaunch.launch(), profile, Arc::clone(&sink))
        });
        if let Err(error) = reopened {
            tracing::warn!(%profile, tab = %orphan.tab, %error, "could not reopen a tab after the Chromium engine crashed");
            failed.push(ferryx_browser_engine_protocol::CrashedTab {
                tab: orphan.tab,
                url: orphan.url,
            });
        }
    }
    RESTARTING.lock().remove(profile);
    if !failed.is_empty() {
        sink(profile, Event::Crashed { tabs: failed });
    }
}

fn send_to_tab(browser_id: &str, command: EngineCommand) -> Result<(), BrowserError> {
    let profile = TABS
        .lock()
        .get(browser_id)
        .map(|tab| tab.profile.clone())
        .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
    if send(&profile, &command) {
        Ok(())
    } else {
        Err(BrowserError::NavigationFailed(
            "the Chromium engine is not running".into(),
        ))
    }
}

/// What starting a profile's engine needs.
pub struct EngineLaunch<'a> {
    pub engine_dir: &'a Path,
    /// The profile's Chromium user data; `None` keeps it in memory (private tabs).
    pub cache_dir: Option<&'a Path>,
    /// The Ferryx window: an HWND on Windows, a window number on macOS.
    pub parent: isize,
}

/// Whether the profile's engine process is running.
pub fn is_running(profile: &str) -> bool {
    ENGINES.lock().contains_key(profile)
}

/// Returns the OS PID of the currently running engine process for `profile`, if any.
pub fn engine_pid(profile: &str) -> Option<u32> {
    ENGINES
        .lock()
        .get(profile)
        .map(|engine| engine.process.pid())
}

/// Waits for a previously stopped engine of `profile` (already moved to `EXITING`) to exit
/// cleanly, killing it after `timeout`. Blocking: run through `run_blocking`.
pub fn wait_profile_engine_exited(profile: &str, timeout: Duration) {
    let _launching = LAUNCHING.lock();
    let _ = end_previous_engine(profile, timeout);
}

/// Closes every tab belonging to `profile`, tells its engine to quit, and waits (up to
/// `timeout`, killing the process on timeout) until the engine has exited and flushed its
/// profile cookies/storage to disk. Blocking: run through `run_blocking`.
pub fn stop_profile_engine(profile: &str, timeout: Duration) {
    let tab_ids: Vec<String> = {
        let mut tabs = TABS.lock();
        let ids: Vec<String> = tabs
            .iter()
            .filter(|(_, tab)| tab.profile == profile)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            tabs.remove(id);
        }
        ids
    };
    for id in &tab_ids {
        drop_surface(id);
        send(profile, &EngineCommand::Close { tab: id.clone() });
    }
    end_if_idle(profile);
    wait_profile_engine_exited(profile, timeout);
}

/// Command-line switches that guarantee desktop and headless daemon engines use the exact same
/// Chromium cookie-encryption key source for a shared profile directory on this OS.
pub const fn cookie_encryption_switches() -> &'static [&'static str] {
    #[cfg(target_os = "linux")]
    {
        &["--password-store=basic"]
    }
    #[cfg(target_os = "macos")]
    {
        &["--use-mock-keychain"]
    }
    #[cfg(target_os = "windows")]
    {
        // Windows Chromium uses the current user's DPAPI key, identical across desktop and
        // user-session daemon processes.
        &[]
    }
}

/// A debug build appends these whitespace-separated Chromium switches to the engine command
/// line (QA: `--remote-debugging-port` for a CDP virtual authenticator,
/// `--use-fake-device-for-media-stream`); release builds ignore it.
pub const DEBUG_ENGINE_ARGS_ENV: &str = "FERRYX_ENGINE_EXTRA_ARGS";

/// The Chromium switch that opens a DevTools port, up to its value.
const DEBUG_PORT_SWITCH: &str = "--remote-debugging-port=";

/// The engine that holds the fixed DevTools port of a [`DEBUG_ENGINE_ARGS_ENV`] value, kept
/// until it exits. Engines run one per profile, and a port takes one listener: a second engine
/// given the same fixed port failed its IPv4 bind and listened on `[::1]` only (task-24 QA
/// log), so which engine a DevTools client on that port reached depended on the address it
/// resolved (task 24: a named profile's engine inherited `--remote-debugging-port=9334` from the
/// default profile's engine).
static FIXED_DEBUG_PORT_HOLDER: Mutex<Option<EngineProcess>> = Mutex::new(None);

/// Splits a debug [`DEBUG_ENGINE_ARGS_ENV`] string into shell-like tokens while honoring single
/// and double quotes (so switches carrying spaces such as
/// `--host-resolver-rules="MAP *.example.test 127.0.0.1"` stay intact as one Chromium argument).
fn split_debug_arg_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// The Chromium switches in a [`DEBUG_ENGINE_ARGS_ENV`] value: its whitespace-separated
/// (or shell-quoted) tokens that start with `--`; anything else is dropped. A fixed DevTools port
/// is passed on only when `fixed_port_free` (no running engine holds it); otherwise the engine
/// gets port 0, a free port Chromium picks and writes to `DevToolsActivePort` in the engine's
/// profile dir. The flag is whether the switches name the fixed port.
fn debug_engine_args(value: Option<&str>, fixed_port_free: bool) -> (Vec<String>, bool) {
    let mut takes_fixed_port = false;
    let args = split_debug_arg_tokens(value.unwrap_or_default())
        .into_iter()
        .filter(|token| token.starts_with("--"))
        .map(|token| match token.strip_prefix(DEBUG_PORT_SWITCH) {
            Some(port) if port != "0" && !fixed_port_free => format!("{DEBUG_PORT_SWITCH}0"),
            Some(port) => {
                takes_fixed_port |= port != "0";
                token
            }
            None => token,
        })
        .collect();
    (args, takes_fixed_port)
}

/// Starts the profile's engine when it is not running, without opening a tab.
/// Blocking: run it through `run_blocking`.
pub fn ensure_running(
    launch: &EngineLaunch<'_>,
    profile: &str,
    sink: EventSink,
) -> Result<(), BrowserError> {
    reap_dead_engine(profile);
    start_once(
        || is_running(profile),
        || end_previous_engine(profile, PREVIOUS_ENGINE_EXIT_TIMEOUT),
        || {
            let failed =
                |error: std::io::Error| BrowserError::CreateFailed(format!("CEF engine: {error}"));
            if let Some(cache_dir) = launch.cache_dir {
                if !cache_dir.is_dir() {
                    let mut builder = std::fs::DirBuilder::new();
                    builder.recursive(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::DirBuilderExt;
                        builder.mode(0o700);
                    }
                    builder.create(cache_dir).map_err(failed)?;
                }
            }
            // Runs under `LAUNCHING`, so no other engine takes the fixed port in between.
            let mut takes_fixed_port = false;
            let mut debug_args = Vec::new();
            if cfg!(debug_assertions) {
                let fixed_port_free = FIXED_DEBUG_PORT_HOLDER
                    .lock()
                    .as_ref()
                    .is_none_or(EngineProcess::has_exited);
                let (args, fixed) = debug_engine_args(
                    std::env::var(DEBUG_ENGINE_ARGS_ENV).ok().as_deref(),
                    fixed_port_free,
                );
                debug_args = args;
                takes_fixed_port = fixed;
            }
            let command = engine_command(launch, debug_args);
            let relaunch = Relaunch {
                engine_dir: launch.engine_dir.to_path_buf(),
                cache_dir: launch.cache_dir.map(Path::to_path_buf),
                parent: launch.parent,
            };
            start(command, profile, launch.parent, sink, Some(relaunch)).map_err(failed)?;
            if takes_fixed_port {
                *FIXED_DEBUG_PORT_HOLDER.lock() = ENGINES
                    .lock()
                    .get(profile)
                    .map(|engine| engine.process.clone());
            }
            // A new engine follows the app theme before its first page paints.
            let appearance = APPEARANCE.lock().clone();
            if let Some(appearance) = appearance {
                send(profile, &appearance_command(&appearance));
            }
            // Replay cached adblock configuration so a cold-started or restarted engine blocks
            // ads from the very first navigation.
            let adblock = ADBLOCK_CONFIGS.lock().get(profile).cloned();
            if let Some(adblock) = adblock {
                send(
                    profile,
                    &EngineCommand::AdblockConfig {
                        enabled: adblock.enabled,
                        blocked_domains: adblock.blocked_domains,
                        allowed_hosts: adblock.allowed_hosts,
                        exception_domains: adblock.exception_domains,
                    },
                );
            }
            Ok(())
        },
    )
}

/// The engine process `launch` starts: its directory, profile cache, parent (or headless) switches
/// and [`launch_switches`] with `debug_args`. This is the whole command line Chromium sees.
fn engine_command(launch: &EngineLaunch<'_>, debug_args: Vec<String>) -> Command {
    let mut command = Command::new(launch.engine_dir.join(ENGINE_EXE));
    command.current_dir(launch.engine_dir);
    if let Some(cache_dir) = launch.cache_dir {
        command.env("FERRYX_CEF_CACHE", cache_dir);
    }
    if launch.parent == HEADLESS_PARENT {
        configure_headless(&mut command);
    } else {
        platform::configure(&mut command, launch.parent);
    }
    platform::configure_launch(&mut command, launch.engine_dir);
    command.args(launch_switches(debug_args));
    command
}

/// Forgets the profile's engine when it died since its last command, so it is replaced, not
/// written to.
fn reap_dead_engine(profile: &str) {
    let dead = ENGINES
        .lock()
        .get(profile)
        .and_then(|engine| engine.process.has_exited().then(|| engine.process.pid()));
    if let Some(pid) = dead {
        engine_gone(profile, pid);
    }
}

/// Runs `start` unless `running`, with no other engine launch in between (see [`LAUNCHING`]),
/// after `end_previous` has the profile's quitting engine (if any) out of the way.
fn start_once<P>(
    running: impl Fn() -> bool,
    end_previous: impl FnOnce() -> P,
    start: impl FnOnce() -> Result<(), BrowserError>,
) -> Result<(), BrowserError> {
    let _launching = LAUNCHING.lock();
    if running() {
        return Ok(());
    }
    end_previous();
    start()
}

/// Opens a tab in its profile's engine, starting the engine first when it is not running.
/// Blocking: run it through `run_blocking`. `session_sequence` is the session the window opens
/// for; the engine's `Closed` for this window carries it to the UI. `request` is the caller's
/// handle on this open: once it is abandoned, the open leaves no tab ([`abandon_open`]).
#[allow(clippy::too_many_arguments)]
pub fn open(
    launch: &EngineLaunch<'_>,
    profile: &str,
    sink: EventSink,
    browser_id: &str,
    rect: PhysicalRect,
    url: &str,
    visible: bool,
    session_sequence: Option<u64>,
    request: &OpenRequest,
) -> Result<(), BrowserError> {
    open_with_sub_profile(
        launch,
        profile,
        sink,
        browser_id,
        rect,
        url,
        visible,
        session_sequence,
        request,
        None,
    )
}

/// Opens a tab in its profile's engine with an optional ephemeral `sub_profile` partition token
/// (`subprofile:<parent>:<slug>`) so CEF creates an isolated in-memory cookie jar for that tab.
#[allow(clippy::too_many_arguments)]
pub fn open_with_sub_profile(
    launch: &EngineLaunch<'_>,
    profile: &str,
    sink: EventSink,
    browser_id: &str,
    rect: PhysicalRect,
    url: &str,
    visible: bool,
    session_sequence: Option<u64>,
    request: &OpenRequest,
    sub_profile: Option<String>,
) -> Result<(), BrowserError> {
    // A dead engine is forgotten before this open's entry exists, so its end does not report
    // this open closed.
    reap_dead_engine(profile);
    open_with_partition(
        request,
        profile,
        browser_id,
        rect,
        url,
        visible,
        session_sequence,
        sub_profile,
        || ensure_running(launch, profile, sink),
    )
}

/// [`open`] with `start` getting the engine running. The tab's entry goes in before the start
/// (which can wait seconds for a quitting engine), so a page close of an earlier window of the
/// id that arrives meanwhile finds this unconfirmed open and is dropped ([`closing_tab`]). An
/// open whose `request` was abandoned before it registered opens nothing (`Ok`): its caller no
/// longer waits for it.
#[allow(clippy::too_many_arguments)]
fn open_with(
    request: &OpenRequest,
    profile: &str,
    browser_id: &str,
    rect: PhysicalRect,
    url: &str,
    visible: bool,
    session_sequence: Option<u64>,
    start: impl FnOnce() -> Result<(), BrowserError>,
) -> Result<(), BrowserError> {
    open_with_partition(
        request,
        profile,
        browser_id,
        rect,
        url,
        visible,
        session_sequence,
        None,
        start,
    )
}

#[allow(clippy::too_many_arguments)]
fn open_with_partition(
    request: &OpenRequest,
    profile: &str,
    browser_id: &str,
    rect: PhysicalRect,
    url: &str,
    visible: bool,
    session_sequence: Option<u64>,
    sub_profile: Option<String>,
    start: impl FnOnce() -> Result<(), BrowserError>,
) -> Result<(), BrowserError> {
    let tab = Tab {
        url: url.to_string(),
        rect,
        visible,
        session_sequence,
        request: Some(request.clone()),
        sub_profile,
        ..Tab::new(profile)
    };
    let open_id = tab.open_id;
    {
        let mut tabs = TABS.lock();
        if request.0.load(Ordering::Relaxed) {
            return Ok(());
        }
        tabs.insert(browser_id.to_string(), tab);
    }
    // As in `insert_and_wake`: a stored permit, so a waiter that just checked still wakes.
    TAB_OPENED.notify_one();
    open_entry(profile, browser_id, open_id, start)
}

/// Starts the engine and sends it the open of `browser_id`'s entry `open_id`. An entry Ferryx
/// closed or opened again while the engine started is not opened (`Ok`); a failed start or
/// send removes the entry.
fn open_entry(
    profile: &str,
    browser_id: &str,
    open_id: u64,
    start: impl FnOnce() -> Result<(), BrowserError>,
) -> Result<(), BrowserError> {
    let opened = start().and_then(|()| {
        let needs_sub_profile = TABS
            .lock()
            .get(browser_id)
            .filter(|tab| tab.open_id == open_id)
            .and_then(|tab| tab.sub_profile.as_deref())
            .is_some();
        if needs_sub_profile
            && !wait_for_profile_feature(
                profile,
                ferryx_browser_engine_protocol::FEATURE_SUB_PROFILES,
                SUB_PROFILE_FEATURE_WAIT,
            )
        {
            return Err(BrowserError::UnsupportedProfile(
                "the running Chromium engine does not support isolated sub-profiles (engine update required)"
                    .into(),
            ));
        }
        // The entry check and the send are one step under the `TABS` lock (a send only queues
        // the line, see `EngineInput`): a close or abandon that removes the entry either runs
        // first, and no open is sent, or after, and its close reaches the engine after the open.
        let tabs = TABS.lock();
        let Some(tab) = tabs.get(browser_id).filter(|tab| tab.open_id == open_id) else {
            drop(tabs);
            end_if_idle(profile);
            return Ok(());
        };
        let parent = ENGINES.lock().get(profile).map(|engine| engine.parent);
        let commands = open_commands(browser_id, tab, hidden_open_shows_once(parent));
        if commands.iter().all(|command| send(profile, command)) {
            Ok(())
        } else {
            Err(BrowserError::CreateFailed(
                "the Chromium engine is not running".into(),
            ))
        }
    });
    if opened.is_err() {
        remove_entry(browser_id, open_id);
        end_if_idle(profile);
    }
    opened
}

/// The lines that open `browser_id`'s entry `tab` in its engine. A windowed tab opened hidden
/// (a lease restoring a suspended tab, a crash reopen of a hidden one) is shown once outside the
/// Ferryx window, hidden again, and only then moved over its pane. Chromium hides a page when its
/// window goes from shown to hidden; a Chrome-style window that was never shown leaves its page
/// visible, painting at its default size and taking input off screen (Windows QA r6 CHECK 45:
/// `visibilityState` "visible" at 800x554 while Ferryx listed the tab hidden). After the round
/// trip the page is hidden like a tab Ferryx hid after showing it, so it reads `document.hidden`
/// and the hidden-tab input gate (`cef_backend::trusted_input_gate`) applies to it.
fn open_commands(browser_id: &str, tab: &Tab, show_once: bool) -> Vec<EngineCommand> {
    let open = |rect: PhysicalRect| EngineCommand::Open {
        tab: browser_id.to_string(),
        rect: rect.into(),
        visible: tab.visible,
        url: tab.url.clone(),
        sub_profile: tab.sub_profile.clone(),
    };
    if tab.visible || !show_once {
        return vec![open(tab.rect)];
    }
    let tab_id = || browser_id.to_string();
    vec![
        open(outside_parent(tab.rect)),
        EngineCommand::Show { tab: tab_id() },
        EngineCommand::Hide { tab: tab_id() },
        EngineCommand::Bounds {
            tab: tab_id(),
            rect: tab.rect.into(),
        },
    ]
}

/// Whether a tab opened hidden needs [`open_commands`]' show-and-hide round trip. An off-screen
/// engine marks the page hidden itself when it opens a tab hidden (`was_hidden`). On macOS the
/// tab's window is a window of its own that was never ordered in, whose page Chromium reports
/// hidden from the window's occlusion state; showing it there would also activate the engine app
/// and take the keyboard from Ferryx.
fn hidden_open_shows_once(parent: Option<isize>) -> bool {
    !cfg!(target_os = "macos") && !parent.is_some_and(is_offscreen_parent)
}

/// `rect` moved clear of the Ferryx window above and to the left of it, at the same size: a
/// tab's window shown there paints nothing on screen (a child window is clipped to its parent).
fn outside_parent(rect: PhysicalRect) -> PhysicalRect {
    const MARGIN: i32 = 64;
    PhysicalRect {
        x: -rect.width.max(1) - MARGIN,
        y: -rect.height.max(1) - MARGIN,
        ..rect
    }
}

/// Opens a crashed engine's tab again under its id, unless Ferryx closed it (or opened it
/// again) since the crash. The check and the new entry are one step under the [`TABS`] lock,
/// so a close at any point before the engine is sent the open is never undone.
fn reopen(
    profile: &str,
    orphan: &Orphan,
    start: impl FnOnce() -> Result<(), BrowserError>,
) -> Result<(), BrowserError> {
    let open_id = {
        let mut tabs = TABS.lock();
        let Some(entry) = tabs
            .get_mut(&orphan.tab)
            .filter(|entry| entry.open_id == orphan.open_id)
        else {
            return Ok(());
        };
        let url = if orphan.url.is_empty() {
            "about:blank"
        } else {
            orphan.url.as_str()
        };
        *entry = Tab {
            url: url.to_string(),
            rect: orphan.rect,
            visible: orphan.visible,
            session_sequence: entry.session_sequence,
            request: entry.request.clone(),
            sub_profile: orphan.sub_profile.clone(),
            ..Tab::new(profile)
        };
        entry.open_id
    };
    open_entry(profile, &orphan.tab, open_id, start)
}

/// Ends the profile's engine when it serves no tab any more.
fn end_if_idle(profile: &str) {
    // Lock order `ENGINE_FEATURES` -> `TABS` -> `ENGINES` matches `wait_for_profile_feature` so
    // an open registering a tab cannot lose this engine, a restarted engine cannot lose its
    // features, and there is no deadlock or lost wakeup.
    let mut features = ENGINE_FEATURES.lock();
    let tabs = TABS.lock();
    if tabs.values().any(|other| other.profile == profile) {
        return;
    }
    let engine = ENGINES.lock().remove(profile);
    drop(tabs);
    if engine.is_some() {
        features.remove(profile);
        ENGINE_FEATURES_NOTIFY.notify_all();
    }
    drop(features);
    // Dropping the input tells the engine to quit; its single waiter thread reaps it.
    if let Some(Engine { process, input, .. }) = engine {
        drop(input);
        EXITING.lock().insert(profile.to_string(), process);
    }
}

/// Removes `browser_id`'s entry when it is still the open `open_id`, not a later one.
fn remove_entry(browser_id: &str, open_id: u64) {
    let mut tabs = TABS.lock();
    if tabs
        .get(browser_id)
        .is_some_and(|tab| tab.open_id == open_id)
    {
        tabs.remove(browser_id);
        TAB_ADBLOCK_STATS.lock().remove(browser_id);
        drop_surface(browser_id);
    }
    #[cfg(test)]
    tests::ENTRY_REMOVED.notify_all();
}

/// Starts an engine process, its stdout reader thread, and its single blocking exit waiter.
/// `relaunch` is how to start it again after a crash; `None` never restarts it.
fn start(
    mut command: Command,
    profile: &str,
    parent: isize,
    sink: EventSink,
    relaunch: Option<Relaunch>,
) -> std::io::Result<()> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(std::io::Error::other("engine pipes unavailable"));
    };
    let process = match EngineProcess::prepare(&child) {
        Ok(process) => process,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    let pid = process.pid();
    let input = match EngineInput::spawn(stdin, profile, pid) {
        Ok(input) => input,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    ENGINES.lock().insert(
        profile.to_string(),
        Engine {
            process: process.clone(),
            input,
            parent,
            sink: Arc::clone(&sink),
            relaunch,
        },
    );
    // The reader drops `reader_done` when it returns, which tells the exit waiter the engine's
    // last events were delivered.
    let (reader_done, reader_finished) = std::sync::mpsc::channel::<()>();
    let reader_profile = profile.to_string();
    let headless = parent == HEADLESS_PARENT;
    if let Err(error) = std::thread::Builder::new()
        .name(format!("cef-engine-{reader_profile}"))
        .spawn(move || {
            let _reader_done = reader_done;
            read_events(stdout, &reader_profile, pid, headless, &sink);
        })
    {
        let mut engines = ENGINES.lock();
        if engines
            .get(profile)
            .is_some_and(|engine| engine.process.pid() == pid)
        {
            engines.remove(profile);
        }
        drop(engines);
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let watched_profile = profile.to_string();
    if let Err(error) = process.spawn_waiter(
        child,
        format!("cef-engine-exit-{watched_profile}"),
        Some((watched_profile, reader_finished)),
    ) {
        let mut engines = ENGINES.lock();
        if engines
            .get(profile)
            .is_some_and(|engine| engine.process.pid() == pid)
        {
            engines.remove(profile);
        }
        drop(engines);
        process.kill();
        return Err(error);
    }
    Ok(())
}

/// How long the exit waiter lets the reader deliver an exited engine's last events before it
/// closes the tabs itself (the reader never finishes while a helper process holds stdout).
const EXIT_DRAIN: Duration = Duration::from_secs(2);

/// Whether [`ENGINES`] still holds the engine of `profile` started as `pid`. A successor engine
/// of the same profile (another pid) is not this waiter's business.
fn is_owned_engine(profile: &str, pid: u32) -> bool {
    ENGINES
        .lock()
        .get(profile)
        .is_some_and(|engine| engine.process.pid() == pid)
}

/// Closes tabs when the engine main process exits while still registered in [`ENGINES`]. The
/// reader thread only sees the end of stdout, and a Chromium helper process (GPU, zygote,
/// renderer) that outlives a killed engine keeps that pipe open (linux CI run 41801115761:
/// four engine tabs stayed listed after SIGKILL), so process exit itself has to close the tabs.
fn finish_engine_watch(profile: &str, pid: u32, reader_finished: &std::sync::mpsc::Receiver<()>) {
    if !is_owned_engine(profile, pid) {
        return;
    }
    // Normally the reader reaches the end of stdout right away and reports the
    // tabs closed after the engine's last events; then engine_gone below is a no-op.
    let _ = reader_finished.recv_timeout(EXIT_DRAIN);
    if !is_owned_engine(profile, pid) {
        return;
    }
    tracing::warn!(%profile, pid, "CEF engine process exited");
    engine_gone(profile, pid);
}

/// Reads the engine's events until its stdout ends. `headless`: the engine has no Ferryx window
/// ([`HEADLESS_PARENT`]), so its off-screen frames go to [`headless_osr`] on every OS.
fn read_events(
    stdout: std::process::ChildStdout,
    profile: &str,
    pid: u32,
    headless: bool,
    sink: &EventSink,
) {
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let Some(event) = Event::parse(&line) else {
            continue;
        };
        match &event {
            Event::Created { tab, handle } => {
                if let Some(entry) = TABS.lock().get_mut(tab) {
                    entry.handle = Some(*handle as isize);
                    entry.created = true;
                }
                // Synchronize with `wait_for_profile_feature`, which checks `TABS` while holding
                // `ENGINE_FEATURES`, so a legacy engine's `Created` never suffers a lost wakeup.
                let _features = ENGINE_FEATURES.lock();
                ENGINE_FEATURES_NOTIFY.notify_all();
            }
            Event::Address { tab, url } => {
                if let Some(entry) = TABS.lock().get_mut(tab) {
                    entry.url = url.clone();
                }
            }
            Event::Closed { tab, reason } => {
                // The entry stays while the sink runs, so the sink reads the closed window's
                // session (`tab_session_sequence`); only that same entry is removed after.
                let Some(open_id) = closing_tab(tab, *reason) else {
                    continue;
                };
                let tab = tab.clone();
                sink(profile, event);
                if let Some(open_id) = open_id {
                    remove_entry(&tab, open_id);
                }
                continue;
            }
            // Ferryx reports crashes itself (`engine_gone`); a line from the engine only drops
            // the tabs it names.
            Event::Crashed { tabs } => {
                let mut known = TABS.lock();
                for crashed in tabs {
                    known.remove(&crashed.tab);
                }
            }
            Event::Devtools { id, ok, result, .. } => {
                // An answer goes to the call that asked for it, not to the tab's event sink.
                answer_devtools(*id, *ok, result.clone());
                continue;
            }
            Event::Features { names } => {
                ENGINE_FEATURES
                    .lock()
                    .insert(profile.to_string(), names.iter().cloned().collect());
                ENGINE_FEATURES_NOTIFY.notify_all();
                // Forward to the event sink so desktop UI can re-check engine capabilities (such
                // as `no-chrome-toolbar`) once a cold-started or restarted engine announces them.
                sink(profile, event);
                continue;
            }
            // The media probe's binding call goes to the tab's event sink, which offers the
            // system engine; every other forwarded event serves the agent backend.
            Event::DevtoolsEvent { method, .. } if method == "Runtime.bindingCalled" => {}
            Event::DevtoolsEvent {
                tab,
                session,
                method,
                params,
            } => {
                deliver_devtools_event(tab, session.as_deref(), method, params);
                continue;
            }
            Event::Extensions { id, ok, result } => {
                if let Some(pending) = EXTENSION_CALLS.lock().remove(id) {
                    let _ = pending.reply.send((*ok, result.clone()));
                }
                continue;
            }
            Event::DialogOpened { .. } | Event::DialogClosed { .. } => {
                note_dialog(&event);
                continue;
            }
            // Frames of an off-screen tab go to its surface, never through the sink.
            Event::OsrBuffer {
                tab,
                generation,
                width,
                height,
                stride,
                slots,
                path,
            } if headless => {
                if let Err(error) = headless_osr::set_buffer(
                    tab,
                    *generation,
                    *width,
                    *height,
                    *stride,
                    *slots,
                    path,
                ) {
                    tracing::warn!(%tab, %error, "could not open a headless tab's frame buffer");
                }
                continue;
            }
            Event::OsrBuffer {
                tab,
                generation,
                width,
                height,
                stride,
                slots,
                path,
            } => {
                #[cfg(target_os = "linux")]
                match ferryx_browser_engine_protocol::osr::BufferLayout::checked(
                    *width, *height, *stride, *slots,
                ) {
                    Some(layout) => {
                        if let Some(hooks) = OSR_SURFACE_HOOKS.get() {
                            hooks.set_buffer(tab, *generation, layout, path);
                        }
                    }
                    None => {
                        tracing::warn!(%tab, "an off-screen tab announced an unusable frame buffer")
                    }
                }
                #[cfg(not(target_os = "linux"))]
                let _ = (tab, generation, width, height, stride, slots, path);
                continue;
            }
            // A headless tab's frame is copied out and its slot handed straight back; the sink
            // then hears of it, so whoever started the engine takes the new frame.
            Event::OsrFrame {
                tab,
                generation,
                slot,
                damage,
            } if headless => {
                headless_osr::present(tab, *generation, *slot, damage);
                release_offscreen_slot(tab, *generation, *slot);
            }
            Event::OsrFrame {
                tab,
                generation,
                slot,
                damage,
            } => {
                #[cfg(target_os = "linux")]
                let shown = OSR_SURFACE_HOOKS
                    .get()
                    .is_some_and(|hooks| hooks.present(tab, *generation, *slot, damage));
                #[cfg(not(target_os = "linux"))]
                let shown = {
                    let _ = damage;
                    false
                };
                // Not shown (hidden, no surface yet): the slot goes straight back.
                if !shown {
                    release_offscreen_slot(tab, *generation, *slot);
                }
                continue;
            }
            Event::OsrContextMenu {
                tab, request_id, ..
            } if headless => {
                let _ = offscreen_input(EngineCommand::OsrContextMenuSelect {
                    tab: tab.clone(),
                    request_id: *request_id,
                    command_id: None,
                });
                continue;
            }
            // A new load clears the old document's dialog; the event still reaches the sink.
            // Adblock stats reset automatically in `note_adblock_blocked` when a new navigation's
            // engine counter restarts from 1, avoiding races with early blocked sub-resources.
            Event::Loading {
                loading: true, ..
            } => {
                note_dialog(&event);
            }
            Event::AdblockBlocked { tab, count, domain } => {
                note_adblock_blocked(tab, *count, domain);
            }
            _ => {}
        }
        sink(profile, event);
    }
    // The engine is gone (it crashed, or Ferryx closed its stdin): its tabs went with it.
    engine_gone(profile, pid);
}

/// Whether an engine `Closed` goes on to the sink, with the open it closes (`None` for a tab
/// Ferryx already forgot, which goes on as before). A page close that arrives while the id's
/// current open has no window yet is from an earlier window of a reopened id: it must not end
/// the tab now under that id, so its entry stays and the event goes no further.
fn closing_tab(tab: &str, reason: ClosedReason) -> Option<Option<u64>> {
    let tabs = TABS.lock();
    match tabs.get(tab) {
        None => Some(None),
        Some(entry) if reason == ClosedReason::Page && !entry.created => None,
        Some(entry) => Some(Some(entry.open_id)),
    }
}

/// The session the tab's engine window was opened for; see [`Tab::session_sequence`].
pub fn tab_session_sequence(browser_id: &str) -> Option<u64> {
    TABS.lock()
        .get(browser_id)
        .and_then(|tab| tab.session_sequence)
}

/// The ephemeral sub-profile partition token the tab's engine window was opened with, if any.
pub fn tab_sub_profile(browser_id: &str) -> Option<String> {
    TABS.lock()
        .get(browser_id)
        .and_then(|tab| tab.sub_profile.clone())
}

/// Switches every engine is started with: audio and video with sound wait for a user
/// gesture, as in Chrome's default for sites the user has not engaged with.
const ENGINE_SWITCHES: &[&str] = &["--autoplay-policy=user-gesture-required"];

/// The Chromium switches that name a feature list.
const FEATURE_LIST_SWITCHES: [&str; 2] = ["--disable-features=", "--enable-features="];

/// What an engine is started with after its parent: [`ENGINE_SWITCHES`], the platform's
/// switches, Ferryx's accelerator chords and `debug_args` ([`DEBUG_ENGINE_ARGS_ENV`]).
fn launch_switches(debug_args: Vec<String>) -> Vec<String> {
    let mut switches: Vec<String> = ENGINE_SWITCHES
        .iter()
        .chain(platform::PLATFORM_SWITCHES)
        .map(|switch| (*switch).to_owned())
        .collect();
    switches.push(format!(
        "--{}={}",
        ferryx_browser_engine_protocol::ACCELERATORS_SWITCH,
        accelerator_chords()
            .iter()
            .map(KeyChord::token)
            .collect::<Vec<_>>()
            .join(",")
    ));
    switches.extend(debug_args);
    merge_feature_lists(switches)
}

/// Folds every `--disable-features=` (and `--enable-features=`) into the first one. Chromium
/// keeps only the last value of a repeated switch, so a debug build's own feature list would
/// otherwise drop the platform's (macOS: the engine's OS notifications would come back).
fn merge_feature_lists(switches: Vec<String>) -> Vec<String> {
    let mut merged: Vec<String> = Vec::with_capacity(switches.len());
    for switch in switches {
        let list = FEATURE_LIST_SWITCHES
            .iter()
            .find(|prefix| switch.starts_with(**prefix));
        let earlier = list.and_then(|prefix| {
            merged
                .iter_mut()
                .find(|kept| kept.starts_with(*prefix))
                .map(|kept| (kept, &switch[prefix.len()..]))
        });
        match earlier {
            Some((kept, features)) => {
                if !features.is_empty() {
                    if !kept.ends_with('=') {
                        kept.push(',');
                    }
                    kept.push_str(features);
                }
            }
            None => merged.push(switch),
        }
    }
    merged
}

/// Cached native adblock configuration pushed to each profile's engine process.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EngineAdblockConfig {
    enabled: bool,
    blocked_domains: Vec<String>,
    allowed_hosts: Vec<String>,
    exception_domains: Vec<String>,
}

/// Per-tab native adblock statistics tracked from [`Event::AdblockBlocked`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabAdblockStats {
    pub blocked_count: u64,
    pub last_domain: Option<String>,
    pub blocked_domains: HashMap<String, u64>,
}

const MAX_TRACKED_ADBLOCK_DOMAINS: usize = 64;

static ADBLOCK_CONFIGS: LazyLock<Mutex<HashMap<String, EngineAdblockConfig>>> =
    LazyLock::new(Default::default);
static TAB_ADBLOCK_STATS: LazyLock<Mutex<HashMap<String, TabAdblockStats>>> =
    LazyLock::new(Default::default);

fn note_adblock_blocked(tab: &str, count: u64, domain: &str) {
    let mut stats = TAB_ADBLOCK_STATS.lock();
    let entry = stats.entry(tab.to_string()).or_default();
    if count == 0 {
        entry.blocked_count = 0;
        entry.blocked_domains.clear();
        entry.last_domain = None;
        return;
    }
    if count <= entry.blocked_count {
        entry.blocked_domains.clear();
        entry.last_domain = None;
    }
    entry.blocked_count = count;
    if !domain.is_empty() {
        entry.last_domain = Some(domain.to_string());
        if let Some(existing) = entry.blocked_domains.get_mut(domain) {
            *existing = existing.saturating_add(1);
        } else if entry.blocked_domains.len() < MAX_TRACKED_ADBLOCK_DOMAINS {
            entry.blocked_domains.insert(domain.to_string(), 1);
        }
    }
}

/// Sum of blocked counts across all currently tracked tabs.
pub fn total_adblock_blocked_count() -> u64 {
    TAB_ADBLOCK_STATS
        .lock()
        .values()
        .map(|stats| stats.blocked_count)
        .fold(0u64, u64::saturating_add)
}

/// Caches and pushes native adblock configuration to the profile's running CEF engine (and
/// automatically replays it if the profile's engine starts or restarts later). Returns `true` if
/// delivered to a currently running engine.
pub fn send_adblock_config(
    profile: &str,
    enabled: bool,
    blocked_domains: Vec<String>,
    allowed_hosts: Vec<String>,
) -> bool {
    send_adblock_config_with_exceptions(
        profile,
        enabled,
        blocked_domains,
        allowed_hosts,
        Vec::new(),
    )
}

/// Caches and pushes native adblock configuration including explicit domain exceptions to the
/// profile's running CEF engine.
pub fn send_adblock_config_with_exceptions(
    profile: &str,
    enabled: bool,
    blocked_domains: Vec<String>,
    allowed_hosts: Vec<String>,
    exception_domains: Vec<String>,
) -> bool {
    ADBLOCK_CONFIGS.lock().insert(
        profile.to_string(),
        EngineAdblockConfig {
            enabled,
            blocked_domains: blocked_domains.clone(),
            allowed_hosts: allowed_hosts.clone(),
            exception_domains: exception_domains.clone(),
        },
    );
    send(
        profile,
        &EngineCommand::AdblockConfig {
            enabled,
            blocked_domains,
            allowed_hosts,
            exception_domains,
        },
    )
}

/// Returns the latest native adblock stats reported by the engine for `browser_id`.
pub fn tab_adblock_stats(browser_id: &str) -> TabAdblockStats {
    TAB_ADBLOCK_STATS
        .lock()
        .get(browser_id)
        .cloned()
        .unwrap_or_default()
}

/// Returns the blocked sub-resource count reported by the engine for `browser_id`.
pub fn tab_adblock_count(browser_id: &str) -> u64 {
    TAB_ADBLOCK_STATS
        .lock()
        .get(browser_id)
        .map_or(0, |stats| stats.blocked_count)
}

/// Clears cached adblock counters for `browser_id`.
pub fn reset_tab_adblock_stats(browser_id: &str) {
    TAB_ADBLOCK_STATS.lock().remove(browser_id);
}

/// Saves a CEF tab to PDF at `path` with explicit [`PrintPdfOptions`]. Falls back to legacy
/// [`EngineCommand::PrintPdf`] when the running engine has not announced
/// [`ferryx_browser_engine_protocol::FEATURE_PRINT_PDF_OPTIONS`].
pub fn print_pdf_with_options(
    browser_id: &str,
    path: &str,
    options: PrintPdfOptions,
) -> Result<(), BrowserError> {
    let command = if tab_engine_supports(
        browser_id,
        ferryx_browser_engine_protocol::FEATURE_PRINT_PDF_OPTIONS,
    ) {
        EngineCommand::PrintPdfWithOptions {
            tab: browser_id.to_string(),
            path: path.to_string(),
            options,
        }
    } else {
        EngineCommand::PrintPdf {
            tab: browser_id.to_string(),
            path: path.to_string(),
        }
    };
    send_to_tab(browser_id, command)
}

/// The app theme every engine follows: the last [`set_engine_appearance`] for all profiles.
static APPEARANCE: Mutex<Option<BrowserAppearance>> = Mutex::new(None);

/// The colour an engine tab shows behind a page that sets no background of its own.
pub fn page_background() -> [u8; 3] {
    APPEARANCE
        .lock()
        .as_ref()
        .and_then(|appearance| appearance.background.as_deref())
        .and_then(crate::browser_input::parse_hex_rgb)
        .unwrap_or([255; 3])
}

fn appearance_command(appearance: &BrowserAppearance) -> EngineCommand {
    EngineCommand::Appearance {
        dark: appearance.dark,
        system: appearance.system,
        background: appearance.background.clone(),
    }
}

/// Applies the app theme to the engine of `profile`, or with `None` to every running engine and
/// every engine started later. Returns the profiles whose engine took it; an engine that is
/// not running is skipped, never an error.
pub fn set_engine_appearance(profile: Option<&str>, appearance: &BrowserAppearance) -> Vec<String> {
    let profiles: Vec<String> = match profile {
        Some(profile) => vec![profile.to_string()],
        None => {
            *APPEARANCE.lock() = Some(appearance.clone());
            ENGINES.lock().keys().cloned().collect()
        }
    };
    let command = appearance_command(appearance);
    profiles
        .into_iter()
        .filter(|profile| send(profile, &command))
        .collect()
}

/// Opens Chromium's DevTools for the tab, in a window of their own.
pub fn show_devtools(browser_id: &str) -> Result<(), BrowserError> {
    send_to_tab(
        browser_id,
        EngineCommand::ShowDevTools {
            tab: browser_id.to_string(),
        },
    )
}

/// Hands a forwarded CDP event to the agent backend (child sessions, network log). A
/// malformed params object is dropped.
fn deliver_devtools_event(tab: &str, session: Option<&str>, method: &str, params: &str) {
    let Ok(params) = serde_json::from_str::<serde_json::Value>(params) else {
        return;
    };
    crate::browser::agent::cef_backend::on_devtools_event(tab, session, method, &params);
}

/// Hands an engine's DevTools answer to the call waiting for it (none after a timeout).
fn answer_devtools(id: u32, ok: bool, result: String) {
    if let Some(pending) = DEVTOOLS_CALLS.lock().remove(&id) {
        let _ = pending.reply.send((ok, result));
    }
}

/// Makes a window the engine opened on its own the window of the Ferryx tab `browser_id`.
pub fn adopt(profile: &str, browser_id: &str, popup: u32, session_sequence: Option<u64>) -> bool {
    adopt_with_sub_profile(profile, browser_id, popup, session_sequence, None)
}

/// Makes a window the engine opened on its own the window of the Ferryx tab `browser_id`,
/// preserving its inherited ephemeral `sub_profile` partition token across crash restarts.
pub fn adopt_with_sub_profile(
    profile: &str,
    browser_id: &str,
    popup: u32,
    session_sequence: Option<u64>,
    sub_profile: Option<String>,
) -> bool {
    // The engine already made the window, so no `Created` follows for it.
    insert_tab(
        browser_id,
        Tab {
            created: true,
            session_sequence,
            sub_profile,
            ..Tab::new(profile)
        },
    );
    let sent = send(
        profile,
        &EngineCommand::Adopt {
            tab: browser_id.to_string(),
            popup,
        },
    );
    if !sent {
        TABS.lock().remove(browser_id);
    }
    sent
}

/// Closes a window the engine opened on its own without giving it a Ferryx tab: it is adopted
/// under a throwaway id and closed at once. The close is sent even when the adopt could not be,
/// so a refused adopt never leaves the held window behind. The id is never a known tab, so a
/// restarting engine does not reopen it.
pub fn discard_popup(profile: &str, popup: u32) {
    let tab = format!("popup-discarded-{profile}-{popup}");
    if !send(
        profile,
        &EngineCommand::Adopt {
            tab: tab.clone(),
            popup,
        },
    ) {
        tracing::debug!(%profile, popup, "could not adopt a discarded engine window; closing it anyway");
    }
    send(profile, &EngineCommand::Close { tab });
}

pub fn set_bounds(browser_id: &str, rect: PhysicalRect) -> bool {
    if let Some(tab) = TABS.lock().get_mut(browser_id) {
        tab.rect = rect;
    }
    let sent = send_to_tab(
        browser_id,
        EngineCommand::Bounds {
            tab: browser_id.to_string(),
            rect: rect.into(),
        },
    );
    // The app's own windows must stop painting over the window's new area.
    repaint(browser_id);
    sent.is_ok()
}

pub fn set_visible(browser_id: &str, visible: bool) -> bool {
    if let Some(tab) = TABS.lock().get_mut(browser_id) {
        tab.visible = visible;
    }
    VISIBILITY_CHANGED.notify_waiters();
    // An off-screen tab's surface goes before the engine hears of it (a drag must not see the
    // page over another pane for a moment), and comes back before the engine repaints it.
    #[cfg(target_os = "linux")]
    if let Some(hooks) = OSR_SURFACE_HOOKS.get() {
        hooks.set_visible(browser_id, visible);
    }
    let tab = browser_id.to_string();
    let command = if visible {
        EngineCommand::Show { tab }
    } else {
        EngineCommand::Hide { tab }
    };
    send_to_tab(browser_id, command).is_ok()
}

/// Whether `browser_id` is an engine tab Ferryx has hidden (another tab or pane is shown over
/// its place). Chromium produces no frames for a hidden tab, windowed or off screen, so a
/// capture of it never answers.
pub fn is_hidden(browser_id: &str) -> bool {
    TABS.lock().get(browser_id).is_some_and(|tab| !tab.visible)
}

/// Woken whenever Ferryx shows or hides an engine tab.
static VISIBILITY_CHANGED: std::sync::LazyLock<tokio::sync::Notify> =
    std::sync::LazyLock::new(tokio::sync::Notify::new);

/// The signal an engine tab's visibility change wakes, so a shared waiter (the screenshot
/// layer above the engines) can wait on a CEF tab being shown without a fixed sleep.
pub fn visibility_changed() -> &'static tokio::sync::Notify {
    &VISIBILITY_CHANGED
}

/// Waits until `browser_id` is no longer hidden, for at most `timeout`. True when it is shown
/// (or is not an engine tab Ferryx hid).
pub async fn wait_shown(browser_id: &str, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        // Subscribe before reading, so a show between the read and the wait is not lost.
        let changed = VISIBILITY_CHANGED.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if !is_hidden(browser_id) {
            return true;
        }
        if tokio::time::timeout_at(deadline, changed).await.is_err() {
            return !is_hidden(browser_id);
        }
    }
}

/// Removes an off-screen tab's surface or headless frame copy, if it has one.
fn drop_surface(browser_id: &str) {
    #[cfg(target_os = "linux")]
    if let Some(hooks) = OSR_SURFACE_HOOKS.get() {
        hooks.forget(browser_id);
    }
    headless_osr::forget(browser_id);
}

/// Whether `browser_id` is a tab of an engine painting off screen: a headless engine (any OS)
/// or a native Wayland session.
pub fn is_offscreen(browser_id: &str) -> bool {
    let Some(profile) = TABS.lock().get(browser_id).map(|tab| tab.profile.clone()) else {
        return false;
    };
    ENGINES
        .lock()
        .get(&profile)
        .is_some_and(|engine| is_offscreen_parent(engine.parent))
}

fn is_offscreen_parent(parent: isize) -> bool {
    #[cfg(target_os = "linux")]
    if parent == OFFSCREEN_PARENT {
        return true;
    }
    parent == HEADLESS_PARENT
}

/// Hands slot `slot` of an off-screen tab's buffer `generation` back to its engine.
pub fn release_offscreen_slot(browser_id: &str, generation: u32, slot: u32) {
    let _ = send_to_tab(
        browser_id,
        EngineCommand::OsrRelease {
            tab: browser_id.to_string(),
            generation,
            slot,
        },
    );
}

/// Tells an off-screen tab the device scale of its pane, when that changed.
pub fn set_offscreen_scale(browser_id: &str, scale: f64) {
    if !scale.is_finite() || scale <= 0.0 {
        return;
    }
    let permille = ((scale * 1000.0).round() as u32).clamp(100, 8000);
    {
        let mut tabs = TABS.lock();
        let Some(tab) = tabs.get_mut(browser_id) else {
            return;
        };
        if tab.scale_permille == Some(permille) {
            return;
        }
        tab.scale_permille = Some(permille);
    }
    let _ = send_to_tab(
        browser_id,
        EngineCommand::OsrScale {
            tab: browser_id.to_string(),
            scale_permille: permille,
        },
    );
}

/// Sends pointer, wheel, key, input-method or focus input to an off-screen tab. Anything else
/// is refused, so the input path cannot drive the engine's other commands.
pub fn offscreen_input(command: EngineCommand) -> Result<(), BrowserError> {
    let tab = match &command {
        EngineCommand::OsrMouse { tab, .. }
        | EngineCommand::OsrWheel { tab, .. }
        | EngineCommand::OsrKey { tab, .. }
        | EngineCommand::OsrIme { tab, .. }
        | EngineCommand::OsrFocus { tab, .. }
        | EngineCommand::OsrContextMenuSelect { tab, .. } => tab.clone(),
        _ => {
            return Err(BrowserError::Internal(
                "not an off-screen input command".into(),
            ))
        }
    };
    if !is_offscreen(&tab) {
        return Err(BrowserError::NotFound(tab));
    }
    send_to_tab(&tab, command)
}

/// Closes the tab's window in its engine, and ends the engine when that was its last tab.
/// Returns false when the tab is not an engine tab.
pub fn close(browser_id: &str) -> bool {
    let Some(tab) = TABS.lock().remove(browser_id) else {
        return false;
    };
    close_window(browser_id, &tab.profile);
    true
}

/// Gives up `request`, an open of `browser_id` its caller no longer waits for. Whenever that
/// open gets through, it leaves no tab: one not registered yet never registers, and a registered
/// one loses its entry (so it sends no open) and its engine window is closed. A later open under
/// the same id is left alone.
pub fn abandon_open(browser_id: &str, request: &OpenRequest) {
    let profile = {
        let mut tabs = TABS.lock();
        request.0.store(true, Ordering::Relaxed);
        let ours = tabs
            .get(browser_id)
            .and_then(|tab| tab.request.as_ref())
            .is_some_and(|tab_request| tab_request.is(request));
        if !ours {
            return;
        }
        tabs.remove(browser_id).map(|tab| tab.profile)
    };
    if let Some(profile) = profile {
        close_window(browser_id, &profile);
    }
}

/// Closes the engine window of `browser_id`, whose entry was just removed, and ends its engine
/// when that was its last tab.
fn close_window(browser_id: &str, profile: &str) {
    TAB_ADBLOCK_STATS.lock().remove(browser_id);
    drop_surface(browser_id);
    send(
        profile,
        &EngineCommand::Close {
            tab: browser_id.to_string(),
        },
    );
    end_if_idle(profile);
}

pub fn navigate(browser_id: &str, url: &str) -> Result<(), BrowserError> {
    send_to_tab(
        browser_id,
        EngineCommand::Navigate {
            tab: browser_id.to_string(),
            url: url.to_string(),
        },
    )
}

pub fn history(browser_id: &str, forward: bool) -> Result<(), BrowserError> {
    let tab = browser_id.to_string();
    send_to_tab(
        browser_id,
        if forward {
            EngineCommand::Forward { tab }
        } else {
            EngineCommand::Back { tab }
        },
    )
}

pub fn reload(browser_id: &str, ignore_cache: bool) -> Result<(), BrowserError> {
    send_to_tab(
        browser_id,
        EngineCommand::Reload {
            tab: browser_id.to_string(),
            ignore_cache,
        },
    )
}

/// Gives the tab keyboard focus: Chrome's address bar when `address`, else the page.
pub fn focus(browser_id: &str, address: bool) -> Result<(), BrowserError> {
    let result = send_to_tab(
        browser_id,
        EngineCommand::Focus {
            tab: browser_id.to_string(),
            address,
        },
    );
    tracing::info!(%browser_id, address, sent = result.is_ok(), "CEF engine focus command");
    result
}

/// Answers the profile engine's held permission request (see `site_permissions`). Returns
/// false when that engine is not running; its requests went with it.
pub fn answer_permission(profile: &str, request: u64, allow: bool) -> bool {
    send(profile, &EngineCommand::Permission { request, allow })
}

/// Answers the profile engine's held challenge `request` (see `challenges`). Returns false
/// when that engine is not running; its challenges went with it. A proxy login is answered
/// like any other login.
pub fn answer_challenge(
    profile: &str,
    request: u64,
    answer: &crate::browser::model::BrowserChallengeAnswer,
) -> bool {
    use crate::browser::model::BrowserChallengeAnswer;
    use ferryx_browser_engine_protocol::ChallengeAnswer;
    let answer = match answer {
        BrowserChallengeAnswer::Proceed => ChallengeAnswer::Proceed,
        BrowserChallengeAnswer::Cancel => ChallengeAnswer::Cancel,
        BrowserChallengeAnswer::Credentials { username, password } => {
            ChallengeAnswer::Credentials {
                user: username.clone(),
                password: password.clone(),
            }
        }
    };
    send(profile, &EngineCommand::AnswerChallenge { request, answer })
}

/// Runs one Chrome DevTools Protocol call on the tab's browser through the engine's
/// in-process DevTools message API (the engine opens no DevTools port). Returns the CDP
/// result object, or the CDP error as `AutomationFailed`.
pub async fn devtools(
    browser_id: &str,
    method: &str,
    params: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, BrowserError> {
    devtools_in(browser_id, None, method, params, timeout).await
}

/// [`devtools`] in a flattened child session of the tab (`session`), or the tab's own session
/// for `None`. A child session needs an engine that announced
/// `ferryx_browser_engine_protocol::FEATURE_CDP_SESSIONS`; an older engine is refused with
/// the typed `engine_update_required` limit, never sent a line it would drop.
pub async fn devtools_in(
    browser_id: &str,
    session: Option<&str>,
    method: &str,
    params: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, BrowserError> {
    let profile = TABS
        .lock()
        .get(browser_id)
        .map(|tab| tab.profile.clone())
        .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
    if session.is_some()
        && !tab_engine_supports(
            browser_id,
            ferryx_browser_engine_protocol::FEATURE_CDP_SESSIONS,
        )
    {
        return Err(BrowserError::AutomationUnsupported(
            crate::browser::agent::limits::AutomationLimit::EngineUpdateRequired,
        ));
    }
    let id = next_devtools_id();
    let (reply, answer) = tokio::sync::oneshot::channel();
    DEVTOOLS_CALLS.lock().insert(
        id,
        PendingDevtools {
            profile: profile.clone(),
            reply,
        },
    );
    let command = match session {
        Some(session) => EngineCommand::SessionDevtools {
            tab: browser_id.to_string(),
            id,
            session: session.to_string(),
            method: method.to_string(),
            params: params.to_string(),
        },
        None => EngineCommand::Devtools {
            tab: browser_id.to_string(),
            id,
            method: method.to_string(),
            params: params.to_string(),
        },
    };
    if !send(&profile, &command) {
        DEVTOOLS_CALLS.lock().remove(&id);
        return Err(BrowserError::AutomationFailed(
            "the Chromium engine is not running".into(),
        ));
    }
    let outcome = tokio::time::timeout(timeout, answer).await;
    DEVTOOLS_CALLS.lock().remove(&id);
    let (ok, raw) = outcome
        .map_err(|_| timed_out(browser_id, method))?
        .map_err(|_| BrowserError::AutomationFailed("the Chromium engine stopped".into()))?;
    devtools_answer(method, ok, &raw)
}

/// Drops local files on the tab's page at viewport point (x, y) (CSS pixels) through CDP
/// Input.dispatchDragEvent (dragEnter, dragOver, drop), the way an OS drop would; Chromium grants
/// the page access to the files. Returns each call's outcome, in order.
pub async fn drop_files(
    browser_id: &str,
    paths: &[String],
    x: f64,
    y: f64,
) -> Vec<(String, Result<serde_json::Value, String>)> {
    let mut calls = Vec::new();
    for kind in ["dragEnter", "dragOver", "drop"] {
        let params = serde_json::json!({
            "type": kind,
            "x": x,
            "y": y,
            "data": {"items": [], "files": paths, "dragOperationsMask": 1},
        });
        let result = devtools(
            browser_id,
            "Input.dispatchDragEvent",
            params,
            Duration::from_secs(5),
        )
        .await
        .map_err(|error| error.to_string());
        let failed = result.is_err();
        calls.push((kind.to_string(), result));
        if failed {
            break;
        }
    }
    calls
}

/// Turns an engine DevTools answer into the CDP result or a typed failure.
fn devtools_answer(method: &str, ok: bool, raw: &str) -> Result<serde_json::Value, BrowserError> {
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|error| {
        BrowserError::AutomationFailed(format!("{method} returned malformed JSON: {error}"))
    })?;
    if ok {
        return Ok(value);
    }
    let message = value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("the DevTools call failed");
    Err(BrowserError::AutomationFailed(format!(
        "{method}: {message}"
    )))
}

/// What an extension call failing with `message` returns: `"cancelled"` (the user cancelled
/// Chrome's remove dialog) is its own message.
pub const EXTENSION_CALL_CANCELLED: &str = "cancelled";

/// Runs one extension call in the profile's running engine (its hidden `chrome://extensions`
/// page) and returns the call's JSON value; for [`ExtensionCall::List`] the extension array.
pub async fn extensions(
    profile: &str,
    call: ExtensionCall,
    timeout: Duration,
) -> Result<serde_json::Value, BrowserError> {
    let id = loop {
        let id = NEXT_EXTENSION_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            break id;
        }
    };
    let (reply, answer) = tokio::sync::oneshot::channel();
    EXTENSION_CALLS.lock().insert(
        id,
        PendingDevtools {
            profile: profile.to_string(),
            reply,
        },
    );
    if !send(profile, &EngineCommand::Extensions { id, call }) {
        EXTENSION_CALLS.lock().remove(&id);
        return Err(BrowserError::AutomationFailed(
            "the Chromium engine is not running".into(),
        ));
    }
    let outcome = tokio::time::timeout(timeout, answer).await;
    EXTENSION_CALLS.lock().remove(&id);
    let (ok, raw) = outcome
        .map_err(|_| {
            BrowserError::AutomationFailed(
                "the extension change timed out in the Chromium engine".into(),
            )
        })?
        .map_err(|_| BrowserError::AutomationFailed("the Chromium engine stopped".into()))?;
    extensions_answer(ok, &raw)
}

/// Turns an engine extensions answer into its JSON value or a typed failure.
fn extensions_answer(ok: bool, raw: &str) -> Result<serde_json::Value, BrowserError> {
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|error| {
        BrowserError::AutomationFailed(format!(
            "the extensions page returned malformed JSON: {error}"
        ))
    })?;
    if ok {
        return Ok(value);
    }
    let message = value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("the extension change failed");
    Err(BrowserError::AutomationFailed(message.to_string()))
}

/// Tells a running engine of `profile` to apply the cookie file Ferryx staged at `path`.
/// Returns false when that engine is not running; it applies the file when it next starts.
pub fn import_cookies(profile: &str, path: &Path) -> bool {
    send(
        profile,
        &EngineCommand::ImportCookies {
            path: path.display().to_string(),
        },
    )
}

/// Runs a password fill script in the tab's isolated vault world inside the engine.
pub fn fill(browser_id: &str, script: String) -> Result<(), BrowserError> {
    send_to_tab(
        browser_id,
        EngineCommand::Fill {
            tab: browser_id.to_string(),
            script,
        },
    )
}

/// The pane shortcuts of a Chromium tab (served by the pane's engine tools and the pane's reader
/// view, since the engine draws its own toolbar), and the command palette. Their chords are
/// claimed in the engine before the page or Chrome's own shortcuts see them, so they work while
/// the page has keyboard focus: the engine is a separate process, so no Ferryx key source sees a
/// key the page holds. Without the palette here, Mod+K on a focused page went to Chrome and only
/// a press after Ferryx took the keyboard back opened the palette.
const ACCELERATOR_ACTIONS: [&str; 5] = [
    "show-history",
    "pick-element",
    "search-suggestions",
    "reader-toggle",
    "command-palette",
];

/// The Windows virtual-key code CEF reports for `key` on every platform.
fn engine_key_code(key: KeyId) -> Option<i32> {
    Some(match key {
        KeyId::Letter(letter) => i32::from(letter.to_ascii_uppercase() as u8),
        KeyId::Digit(digit) => 0x30 + i32::from(digit),
        KeyId::Comma => 0xBC,
        KeyId::Equal => 0xBB,
        KeyId::Minus => 0xBD,
        KeyId::BracketLeft => 0xDB,
        KeyId::BracketRight => 0xDD,
        KeyId::Tab => 0x09,
        KeyId::PageUp => 0x21,
        KeyId::PageDown => 0x22,
        KeyId::Other => return None,
    })
}

fn engine_chord(chord: Chord) -> Option<KeyChord> {
    let flag = |on: bool, bit: u32| if on { bit } else { 0 };
    Some(KeyChord::new(
        engine_key_code(chord.key)?,
        flag(chord.ctrl, MODIFIER_CONTROL)
            | flag(chord.meta, MODIFIER_COMMAND)
            | flag(chord.alt, MODIFIER_ALT)
            | flag(chord.shift, MODIFIER_SHIFT),
    ))
}

/// The chords of [`ACCELERATOR_ACTIONS`] under the user's current bindings, then the
/// [`app_accelerators`].
fn accelerator_chords() -> Vec<KeyChord> {
    accelerator_chords_for(KeyPlatform::current())
}

fn accelerator_chords_for(platform: KeyPlatform) -> Vec<KeyChord> {
    ACCELERATOR_ACTIONS
        .iter()
        .flat_map(|action| keys::guest_action_chords(action, platform))
        .filter_map(engine_chord)
        .chain(app_accelerators(platform).iter().map(|(chord, _)| *chord))
        .collect()
}

/// What an engine's [`Event::Accelerator`] chord asks Ferryx to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineAccelerator {
    /// A pane action, answered as from the other native key sources.
    Pane(&'static str),
    /// The application menu's "Hide Others" ([`hide_other_applications`]).
    HideOthers,
}

/// Cmd+Opt+H, AppKit's "Hide Others".
const HIDE_OTHERS_CHORD: KeyChord = KeyChord {
    key_code: 0x48,
    modifiers: MODIFIER_COMMAND | MODIFIER_ALT,
};

/// Application menu chords an engine tab hands to Ferryx. On macOS each engine is an application
/// of its own with Chrome's application menu, so with the page focused Cmd+Opt+H ran the
/// engine's "Hide Others" and hid Ferryx (F3 todo 70). The engine claims the chord in its
/// pre-key handler, which runs before Chrome passes an unclaimed key equivalent to its menu.
fn app_accelerators(platform: KeyPlatform) -> &'static [(KeyChord, EngineAccelerator)] {
    match platform {
        KeyPlatform::Mac => &[(HIDE_OTHERS_CHORD, EngineAccelerator::HideOthers)],
        KeyPlatform::Windows | KeyPlatform::Linux => &[],
    }
}

/// Hands the running engines the accelerator chords again, after the user changed a binding.
pub fn push_accelerators() {
    let command = EngineCommand::Accelerators {
        chords: accelerator_chords(),
    };
    let profiles: Vec<String> = ENGINES.lock().keys().cloned().collect();
    for profile in profiles {
        send(&profile, &command);
    }
}

/// What an engine's [`Event::Accelerator`] chord stands for: an [`app_accelerators`] entry, else
/// the pane action the other native key sources look up, limited to [`ACCELERATOR_ACTIONS`].
pub fn accelerator_action(chord: KeyChord) -> Option<EngineAccelerator> {
    accelerator_action_for(chord, KeyPlatform::current())
}

fn accelerator_action_for(chord: KeyChord, platform: KeyPlatform) -> Option<EngineAccelerator> {
    if let Some((_, app)) = app_accelerators(platform)
        .iter()
        .find(|(app_chord, _)| *app_chord == chord)
    {
        return Some(*app);
    }
    let action = keys::chord_to_action(
        Chord {
            key: key_of_engine_code(chord.key_code)?,
            ctrl: chord.modifiers & MODIFIER_CONTROL != 0,
            meta: chord.modifiers & MODIFIER_COMMAND != 0,
            alt: chord.modifiers & MODIFIER_ALT != 0,
            shift: chord.modifiers & MODIFIER_SHIFT != 0,
        },
        platform,
    )?;
    ACCELERATOR_ACTIONS
        .contains(&action)
        .then_some(EngineAccelerator::Pane(action))
}

/// Hides every other application, as the application menu's "Hide Others" does, but keeps the
/// engines shown: each is an application of its own on macOS, so AppKit's
/// `hideOtherApplications:` would hide every page view with them. Only [`app_accelerators`] and
/// the macOS application menu ask for it.
pub fn hide_other_applications() {
    #[cfg(target_os = "macos")]
    {
        let mut keep: HashSet<u32> = ENGINES
            .lock()
            .values()
            .map(|engine| engine.process.pid())
            .collect();
        keep.insert(std::process::id());
        macos::hide_applications_except(&keep);
    }
}

/// The inverse of [`engine_key_code`].
fn key_of_engine_code(code: i32) -> Option<KeyId> {
    let code = u8::try_from(code).ok()?;
    Some(match code {
        b'A'..=b'Z' => KeyId::Letter(code.to_ascii_lowercase() as char),
        b'0'..=b'9' => KeyId::Digit(code - b'0'),
        0xBC => KeyId::Comma,
        0xBB => KeyId::Equal,
        0xBD => KeyId::Minus,
        0xDB => KeyId::BracketLeft,
        0xDD => KeyId::BracketRight,
        0x09 => KeyId::Tab,
        0x21 => KeyId::PageUp,
        0x22 => KeyId::PageDown,
        _ => return None,
    })
}

/// Puts every shown engine window back directly above its Ferryx window (macOS; a no-op in the
/// engine elsewhere, where the windows are child windows that keep their stacking).
pub fn raise_windows() {
    let profiles: Vec<String> = ENGINES
        .lock()
        .iter()
        .filter(|(_, engine)| engine.parent != HEADLESS_PARENT)
        .map(|(profile, _)| profile.clone())
        .collect();
    for profile in profiles {
        send(&profile, &EngineCommand::Raise);
    }
}

/// Brings the tab's window back into view after the page changed: Windows repaints the app's
/// own windows around it, macOS puts the engine's windows back above the Ferryx window.
pub fn repaint(browser_id: &str) {
    let Some((profile, handle)) = TABS
        .lock()
        .get(browser_id)
        .map(|tab| (tab.profile.clone(), tab.handle))
    else {
        return;
    };
    let parent = ENGINES.lock().get(&profile).map(|engine| engine.parent);
    if let Some(parent) = parent {
        if platform::repaint(parent, handle) {
            send(&profile, &EngineCommand::Raise);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod fake {
    //! In-process stand-in for engine processes, so the DevTools path (tab lookup, call ids,
    //! command and event lines, answers, timeouts, a dying engine) runs in unit tests on every
    //! OS without a Chromium engine.

    use super::*;

    /// Gets each command line Ferryx writes to the engine's stdin and returns the event lines
    /// the engine prints in reply; `None` means the engine exits on that command.
    pub type Handler = Arc<dyn Fn(&str) -> Option<Vec<String>> + Send + Sync>;

    static HANDLERS: LazyLock<Mutex<HashMap<String, Handler>>> = LazyLock::new(Default::default);

    /// Runs `handler` as the engine of `profile`, serving `tabs`.
    pub fn install(profile: &str, tabs: &[&str], handler: Handler) {
        HANDLERS.lock().insert(profile.to_string(), handler);
        // A stand-in is a current engine: it announces every feature (see `set_features`).
        set_features(profile, ferryx_browser_engine_protocol::ENGINE_FEATURES);
        for tab in tabs {
            insert_tab(tab, Tab::new(profile));
        }
    }

    /// What the stand-in of `profile` announced, as an engine's `features` line would set it;
    /// an empty list is an engine that predates the line.
    pub fn set_features(profile: &str, names: &[&str]) {
        ENGINE_FEATURES.lock().insert(
            profile.to_string(),
            names.iter().map(|name| name.to_string()).collect(),
        );
        ENGINE_FEATURES_NOTIFY.notify_all();
    }

    /// Registers `tab` under `profile` while no engine runs for that profile.
    pub fn orphan_tab(profile: &str, tab: &str) {
        insert_tab(tab, Tab::new(profile));
    }

    /// Registers `tab` as an engine window opened for session `session_sequence`.
    pub fn opened_tab(profile: &str, tab: &str, session_sequence: u64) {
        insert_tab(
            tab,
            Tab {
                session_sequence: Some(session_sequence),
                ..Tab::new(profile)
            },
        );
    }

    /// Delivers an engine event line Ferryx reads before the sink (a tab's dialog opening or
    /// closing, or adblock counter updates), as the engine reader does.
    pub fn event(event: &Event) {
        note_dialog(event);
        if let Event::AdblockBlocked { tab, count, domain } = event {
            note_adblock_blocked(tab, *count, domain);
        }
    }

    /// Stops the stand-in of `profile`: its tabs and the calls waiting on it go with it.
    pub fn remove(profile: &str) {
        HANDLERS.lock().remove(profile);
        exited(profile);
    }

    fn exited(profile: &str) {
        ENGINE_FEATURES.lock().remove(profile);
        ENGINE_FEATURES_NOTIFY.notify_all();
        DEVTOOLS_CALLS
            .lock()
            .retain(|_, pending| pending.profile != profile);
        TABS.lock().retain(|_, tab| tab.profile != profile);
    }

    /// A handler reply of exactly this line makes the command count as refused (not written).
    pub const REFUSE: &str = "\u{0}refuse";

    /// Registers a real stand-in subprocess as the running engine for `profile`/`tab` so
    /// desktop command tests (such as `cmd_browser_print`) can inspect the lines written to stdin.
    pub fn attach_standin_engine(
        profile: &str,
        tab: &str,
        mut child: Child,
    ) -> std::io::Result<()> {
        let stdin = child.stdin.take().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "stand-in engine stdin missing",
            )
        })?;
        let process = EngineProcess::spawn_detached(child)?;
        let input = EngineInput::spawn(stdin, profile, process.pid())?;
        let sink: EventSink = Arc::new(|_: &str, _: Event| {});
        ENGINES.lock().insert(
            profile.to_string(),
            Engine {
                process,
                input,
                parent: 0,
                sink,
                relaunch: None,
            },
        );
        TABS.lock().insert(tab.to_string(), Tab::new(profile));
        Ok(())
    }

    /// Tears down a stand-in engine attached via [`attach_standin_engine`] and returns whether
    /// it exited cleanly.
    pub fn finish_standin_engine(profile: &str, tab: &str) -> std::io::Result<bool> {
        TABS.lock().remove(tab);
        let Some(Engine { process, input, .. }) = ENGINES.lock().remove(profile) else {
            return Ok(false);
        };
        drop(input);
        Ok(process.wait().is_some_and(|status| status.success()))
    }

    /// `None` when no stand-in serves `profile` (the real engine path then runs).
    pub(super) fn send(profile: &str, command: &EngineCommand) -> Option<bool> {
        let handler = HANDLERS.lock().get(profile).cloned()?;
        let Some(lines) = handler(&command.to_line()) else {
            // The command was written, then the engine died before answering.
            HANDLERS.lock().remove(profile);
            exited(profile);
            return Some(true);
        };
        if lines.iter().any(|line| line == REFUSE) {
            return Some(false);
        }
        // Lines are read in order, as the engine reader does: an event printed before an answer
        // reaches the agent before the call that caused it returns.
        for line in lines {
            match Event::parse(&line) {
                Some(Event::Devtools { id, ok, result, .. }) => answer_devtools(id, ok, result),
                Some(Event::DevtoolsEvent {
                    tab,
                    session,
                    method,
                    params,
                }) => deliver_devtools_event(&tab, session.as_deref(), &method, &params),
                Some(Event::AdblockBlocked { tab, count, domain }) => {
                    note_adblock_blocked(&tab, count, &domain);
                }
                _ => {}
            }
        }
        Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Signalled by [`remove_entry`], under the [`TABS`] lock.
    pub(super) static ENTRY_REMOVED: Condvar = Condvar::new();

    /// Waits (bounded) until `tab` has no entry: an engine close removes it once the sink
    /// returned, so it can still be there when the sink's event arrives.
    fn wait_forgotten(tab: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut tabs = TABS.lock();
        while tabs.contains_key(tab) {
            if ENTRY_REMOVED.wait_until(&mut tabs, deadline).timed_out() {
                return !tabs.contains_key(tab);
            }
        }
        true
    }

    fn recording_engine(profile: &str) -> Arc<Mutex<Vec<String>>> {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&lines);
        fake::install(
            profile,
            &[],
            Arc::new(move |line: &str| {
                seen.lock().push(line.to_string());
                Some(Vec::new())
            }),
        );
        lines
    }

    /// R18 1b: an open's entry is in place while the engine starts, so a page close of an
    /// earlier window of the id that arrives then is dropped, and the open goes on with its own
    /// session. A failed start forgets the tab; one Ferryx closed during the start is not opened.
    #[test]
    fn an_open_holds_its_entry_while_the_engine_starts() {
        let profile = "cold-start-profile";
        let lines = recording_engine(profile);
        let rect = PhysicalRect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        open_with(
            &OpenRequest::default(),
            profile,
            "cold-tab",
            rect,
            "https://a.test/",
            true,
            Some(5),
            || {
                assert_eq!(
                    closing_tab("cold-tab", ClosedReason::Page),
                    None,
                    "a late page close is dropped"
                );
                Ok(())
            },
        )
        .expect("opened");
        assert_eq!(tab_session_sequence("cold-tab"), Some(5));

        let failed = open_with(
            &OpenRequest::default(),
            profile,
            "cold-fail",
            rect,
            "https://a.test/",
            true,
            Some(6),
            || Err(BrowserError::CreateFailed("no engine".into())),
        );
        assert!(failed.is_err());
        assert!(!is_cef_tab("cold-fail"));

        open_with(
            &OpenRequest::default(),
            profile,
            "cold-closed",
            rect,
            "https://a.test/",
            true,
            Some(7),
            || {
                assert!(close("cold-closed"));
                Ok(())
            },
        )
        .expect("a tab closed during the start opens nothing");
        assert!(!is_cef_tab("cold-closed"));
        let open = EngineCommand::Open {
            tab: "cold-tab".into(),
            rect: rect.into(),
            visible: true,
            url: "https://a.test/".into(),
            sub_profile: None,
        };
        assert_eq!(
            *lines.lock(),
            [
                open.to_line(),
                EngineCommand::Close {
                    tab: "cold-closed".into()
                }
                .to_line()
            ]
        );
        fake::remove(profile);
    }

    /// Todo 47: a windowed tab opened hidden (a lease restoring a suspended tab) is shown once
    /// outside the Ferryx window and hidden again before it moves over its pane, so the engine
    /// hides its page as it does for a tab Ferryx hid after showing it; opened with only
    /// `visible: false`, the never-shown window left the page visible and painting off screen.
    /// A tab opened visible gets its open alone, and an off-screen engine needs no round trip.
    #[test]
    fn a_tab_opened_hidden_is_hidden_in_the_engine_without_showing_on_screen() {
        let profile = "hidden-open-profile";
        let lines = recording_engine(profile);
        let rect = PhysicalRect {
            x: 10,
            y: 20,
            width: 300,
            height: 200,
        };
        for (tab, visible) in [("hidden-open", false), ("shown-open", true)] {
            open_with(
                &OpenRequest::default(),
                profile,
                tab,
                rect,
                "https://a.test/",
                visible,
                Some(1),
                || Ok(()),
            )
            .expect("opened");
        }
        assert!(is_hidden("hidden-open"));
        assert!(!is_hidden("shown-open"));

        let open = |tab: &str, rect: PhysicalRect, visible: bool| EngineCommand::Open {
            tab: tab.into(),
            rect: rect.into(),
            visible,
            url: "https://a.test/".into(),
            sub_profile: None,
        };
        let mut expected = if cfg!(target_os = "macos") {
            vec![open("hidden-open", rect, false)]
        } else {
            let outside = outside_parent(rect);
            // Shown where no part of it is inside the Ferryx window, at the pane's size.
            assert!(outside.x + outside.width <= 0 && outside.y + outside.height <= 0);
            assert_eq!((outside.width, outside.height), (rect.width, rect.height));
            vec![
                open("hidden-open", outside, false),
                EngineCommand::Show {
                    tab: "hidden-open".into(),
                },
                EngineCommand::Hide {
                    tab: "hidden-open".into(),
                },
                EngineCommand::Bounds {
                    tab: "hidden-open".into(),
                    rect: rect.into(),
                },
            ]
        };
        expected.push(open("shown-open", rect, true));
        let expected: Vec<String> = expected.iter().map(EngineCommand::to_line).collect();
        assert_eq!(*lines.lock(), expected);

        // An off-screen engine hides the page itself when it opens a tab hidden.
        assert!(!hidden_open_shows_once(Some(HEADLESS_PARENT)));
        fake::remove(profile);
    }

    /// Task 24: a tab open its caller gave up on (the `engine_open_timeout`) leaves no tab
    /// whenever the late open gets through: before it registered its entry (the case the old
    /// close-by-id missed, as no entry was there to close), while the engine starts, after the
    /// engine was sent the open, or after a crash reopened it. A later open under the id stays.
    #[test]
    fn an_abandoned_open_leaves_no_tab_whenever_it_gets_through() {
        const PROFILE: &str = "abandoned-open-profile";
        const RECT: PhysicalRect = PhysicalRect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        fn open_tab(
            request: &OpenRequest,
            tab: &str,
            start: impl FnOnce() -> Result<(), BrowserError>,
        ) -> Result<(), BrowserError> {
            open_with(
                request,
                PROFILE,
                tab,
                RECT,
                "https://a.test/",
                true,
                Some(1),
                start,
            )
        }
        let lines = recording_engine(PROFILE);

        // The timeout fired before the open registered its entry.
        let request = OpenRequest::default();
        abandon_open("late-unregistered", &request);
        open_tab(&request, "late-unregistered", || {
            panic!("an abandoned open starts no engine")
        })
        .expect("an abandoned open opens nothing");
        assert!(!is_cef_tab("late-unregistered"));

        // The timeout fired while the engine started.
        let request = OpenRequest::default();
        open_tab(&request, "late-starting", || {
            abandon_open("late-starting", &request);
            Ok(())
        })
        .expect("an abandoned open opens nothing");
        assert!(!is_cef_tab("late-starting"));

        // The timeout fired after the engine was sent the open: its window is closed.
        let request = OpenRequest::default();
        open_tab(&request, "late-sent", || Ok(())).expect("opened");
        assert!(is_cef_tab("late-sent"));
        abandon_open("late-sent", &request);
        assert!(!is_cef_tab("late-sent"));

        // A crash reopened the tab before the timeout fired: the reopen is still this open.
        let request = OpenRequest::default();
        open_tab(&request, "late-reopened", || Ok(())).expect("opened");
        let open_id = TABS
            .lock()
            .get("late-reopened")
            .map(|entry| entry.open_id)
            .expect("entry");
        let orphan = Orphan {
            tab: "late-reopened".into(),
            url: "https://a.test/".into(),
            rect: RECT,
            visible: true,
            open_id,
            sub_profile: None,
        };
        reopen(PROFILE, &orphan, || Ok(())).expect("reopened");
        abandon_open("late-reopened", &request);
        assert!(!is_cef_tab("late-reopened"));

        // The id was closed and opened again: the older open's abandon leaves the newer one.
        let older = OpenRequest::default();
        open_tab(&older, "late-reused", || Ok(())).expect("opened");
        assert!(close("late-reused"));
        open_tab(&OpenRequest::default(), "late-reused", || Ok(())).expect("opened again");
        abandon_open("late-reused", &older);
        assert!(is_cef_tab("late-reused"));
        assert!(close("late-reused"));

        let open = |tab: &str| {
            EngineCommand::Open {
                tab: tab.into(),
                rect: RECT.into(),
                visible: true,
                url: "https://a.test/".into(),
                sub_profile: None,
            }
            .to_line()
        };
        let close_line = |tab: &str| EngineCommand::Close { tab: tab.into() }.to_line();
        assert_eq!(
            *lines.lock(),
            [
                close_line("late-starting"),
                open("late-sent"),
                close_line("late-sent"),
                open("late-reopened"),
                open("late-reopened"),
                close_line("late-reopened"),
                open("late-reused"),
                close_line("late-reused"),
                open("late-reused"),
                close_line("late-reused"),
            ]
        );
        fake::remove(PROFILE);
    }

    /// Pre-existing restart race: a crashed engine's tab that Ferryx closed while the restart ran
    /// (before or during the new engine's start), or opened again under its id, is not reopened
    /// from the old snapshot.
    #[test]
    fn a_restart_does_not_reopen_a_tab_closed_meanwhile() {
        let profile = "restart-race-profile";
        let lines = recording_engine(profile);
        let rect = PhysicalRect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        let orphan = |tab: &str| {
            let open_id = TABS
                .lock()
                .get(tab)
                .map(|entry| entry.open_id)
                .expect("entry");
            Orphan {
                tab: tab.into(),
                url: "https://a.test/".into(),
                rect,
                visible: true,
                open_id,
                sub_profile: None,
            }
        };
        // Closed during the new engine's start.
        fake::opened_tab(profile, "race-during", 3);
        let during = orphan("race-during");
        reopen(profile, &during, || {
            assert!(close("race-during"));
            Ok(())
        })
        .expect("skipped");
        assert!(!is_cef_tab("race-during"));
        // Closed before the reopen got to it.
        fake::opened_tab(profile, "race-before", 4);
        let before = orphan("race-before");
        assert!(close("race-before"));
        reopen(profile, &before, || Ok(())).expect("skipped");
        assert!(!is_cef_tab("race-before"));
        // Opened again under its id: the newer open stays as it is.
        fake::opened_tab(profile, "race-reopened", 5);
        let stale = orphan("race-reopened");
        fake::opened_tab(profile, "race-reopened", 9);
        reopen(profile, &stale, || Ok(())).expect("skipped");
        assert_eq!(tab_session_sequence("race-reopened"), Some(9));
        // Still open: reopened with its session.
        fake::opened_tab(profile, "race-kept", 6);
        let kept = orphan("race-kept");
        reopen(profile, &kept, || Ok(())).expect("reopened");
        assert_eq!(tab_session_sequence("race-kept"), Some(6));
        let open = EngineCommand::Open {
            tab: "race-kept".into(),
            rect: rect.into(),
            visible: true,
            url: "https://a.test/".into(),
            sub_profile: None,
        };
        assert_eq!(
            *lines.lock(),
            [
                EngineCommand::Close {
                    tab: "race-during".into()
                }
                .to_line(),
                EngineCommand::Close {
                    tab: "race-before".into()
                }
                .to_line(),
                open.to_line(),
            ]
        );
        fake::remove(profile);
    }

    /// R18 1a: an engine that ended cleanly reports its tabs closed while their entries still
    /// stand, so each close carries the closed window's session, and the entry goes after.
    #[test]
    fn an_exited_engines_close_carries_the_closed_windows_session() {
        #[cfg(target_os = "windows")]
        let command = {
            let mut command = Command::new("cmd");
            command.args(["/C", "exit 0"]);
            command
        };
        #[cfg(not(target_os = "windows"))]
        let command = {
            let mut command = Command::new("sh");
            command.args(["-c", "exit 0"]);
            command
        };
        let (sender, receiver) = mpsc::channel();
        let sender = Mutex::new(sender);
        let sink: EventSink = Arc::new(move |_: &str, event: Event| {
            let sequence = match &event {
                Event::Closed { tab, .. } => tab_session_sequence(tab),
                _ => None,
            };
            let _ = sender.lock().send((event, sequence));
        });
        let profile = "exit-seq-profile";
        TABS.lock().insert(
            "exit-seq-tab".to_string(),
            Tab {
                session_sequence: Some(42),
                ..Tab::new(profile)
            },
        );
        start(command, profile, 0, sink, None).expect("stand-in engine starts");
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(15))
                .expect("closed event"),
            (
                Event::Closed {
                    tab: "exit-seq-tab".into(),
                    reason: ClosedReason::EngineExited
                },
                Some(42)
            )
        );
        assert!(wait_forgotten("exit-seq-tab"));
    }

    #[test]
    fn logical_bounds_scale_to_physical_pixels() {
        let bounds = LogicalRect {
            x: 10.5,
            y: 20.0,
            width: 300.25,
            height: 200.0,
        };
        assert_eq!(
            to_physical(&bounds, 1.5),
            PhysicalRect {
                x: 16,
                y: 30,
                width: 450,
                height: 300
            }
        );
    }

    #[test]
    fn pane_shortcut_chords_round_trip_through_the_engine() {
        for key in [
            KeyId::Letter('a'),
            KeyId::Letter('z'),
            KeyId::Digit(0),
            KeyId::Digit(9),
            KeyId::Comma,
            KeyId::Equal,
            KeyId::Minus,
            KeyId::BracketLeft,
            KeyId::BracketRight,
            KeyId::Tab,
            KeyId::PageUp,
            KeyId::PageDown,
        ] {
            let code = engine_key_code(key).expect("a key with a virtual-key code");
            assert_eq!(key_of_engine_code(code), Some(key));
        }
        assert_eq!(engine_key_code(KeyId::Other), None);
        let chords = accelerator_chords();
        let app_chords = app_accelerators(KeyPlatform::current());
        assert_eq!(chords.len(), ACCELERATOR_ACTIONS.len() + app_chords.len());
        for (chord, action) in chords.iter().zip(ACCELERATOR_ACTIONS) {
            assert_eq!(
                accelerator_action(*chord),
                Some(EngineAccelerator::Pane(action))
            );
        }
        for (chord, app) in chords[ACCELERATOR_ACTIONS.len()..].iter().zip(app_chords) {
            assert_eq!(accelerator_action(*chord), Some(app.1));
        }
        // Another app chord (Mod+L focuses the address bar) is never claimed from the page.
        let focus_address = engine_chord(Chord {
            key: KeyId::Letter('l'),
            ctrl: !cfg!(target_os = "macos"),
            meta: cfg!(target_os = "macos"),
            alt: false,
            shift: false,
        })
        .expect("Mod+L");
        assert_eq!(accelerator_action(focus_address), None);
        // Mod+Alt+R toggles the reader view: a page-focused engine tab hands it to Ferryx too.
        let reader = engine_chord(Chord {
            key: KeyId::Letter('r'),
            ctrl: !cfg!(target_os = "macos"),
            meta: cfg!(target_os = "macos"),
            alt: true,
            shift: false,
        })
        .expect("Mod+Alt+R");
        assert!(accelerator_chords().contains(&reader));
        assert_eq!(
            accelerator_action(reader),
            Some(EngineAccelerator::Pane("reader-toggle"))
        );
        // Mod+K opens the command palette: a page-focused engine tab hands it to Ferryx on the
        // first press instead of letting Chrome take it.
        let palette = engine_chord(Chord {
            key: KeyId::Letter('k'),
            ctrl: !cfg!(target_os = "macos"),
            meta: cfg!(target_os = "macos"),
            alt: false,
            shift: false,
        })
        .expect("Mod+K");
        assert!(accelerator_chords().contains(&palette));
        assert_eq!(
            accelerator_action(palette),
            Some(EngineAccelerator::Pane("command-palette"))
        );
    }

    // F3 todo 70: with the page focused, Cmd+Opt+H ran the macOS engine's own "Hide Others" and
    // hid Ferryx. The engine now claims it and Ferryx hides the other applications itself.
    #[test]
    fn mac_engine_hands_hide_others_to_ferryx() {
        assert_eq!(
            KeyChord::new(0x48, MODIFIER_COMMAND | MODIFIER_ALT),
            HIDE_OTHERS_CHORD
        );
        assert!(accelerator_chords_for(KeyPlatform::Mac).contains(&HIDE_OTHERS_CHORD));
        assert_eq!(
            accelerator_action_for(HIDE_OTHERS_CHORD, KeyPlatform::Mac),
            Some(EngineAccelerator::HideOthers)
        );
        // Elsewhere the engine is a child window of Ferryx with no application menu of its own,
        // so the chord stays with the page.
        for platform in [KeyPlatform::Windows, KeyPlatform::Linux] {
            assert!(!accelerator_chords_for(platform).contains(&HIDE_OTHERS_CHORD));
            assert_eq!(accelerator_action_for(HIDE_OTHERS_CHORD, platform), None);
        }
    }

    #[test]
    fn unknown_tab_is_not_a_cef_tab() {
        assert!(!is_cef_tab("no-such-tab"));
        assert!(!set_visible("no-such-tab", true));
        assert!(!close("no-such-tab"));
        assert!(matches!(
            navigate("no-such-tab", "https://a.test/"),
            Err(BrowserError::NotFound(_))
        ));
    }

    #[test]
    fn debug_engine_args_keep_only_switches() {
        let value = " --remote-debugging-port=9222  stray\t--use-fake-device-for-media-stream -x ";
        assert_eq!(
            debug_engine_args(Some(value), true),
            (
                vec![
                    "--remote-debugging-port=9222".to_string(),
                    "--use-fake-device-for-media-stream".to_string()
                ],
                true
            )
        );
        assert_eq!(debug_engine_args(None, true), (Vec::new(), false));
        assert_eq!(debug_engine_args(Some("  \t "), true), (Vec::new(), false));
    }

    #[test]
    fn only_one_engine_gets_the_fixed_debugging_port() {
        // Task 24: a named profile's engine inherited the default engine's fixed port. With the
        // port held, every other engine gets port 0 and keeps its other switches.
        let value = "--remote-debugging-port=9334 --use-fake-device-for-media-stream";
        assert_eq!(
            debug_engine_args(Some(value), false),
            (
                vec![
                    "--remote-debugging-port=0".to_string(),
                    "--use-fake-device-for-media-stream".to_string()
                ],
                false
            )
        );
        // Port 0 is no fixed port: any number of engines may ask for it.
        assert_eq!(
            debug_engine_args(Some("--remote-debugging-port=0"), true),
            (vec!["--remote-debugging-port=0".to_string()], false)
        );
    }

    /// A writer that takes nothing until it is released, like the stdin pipe of an engine that
    /// has not reached `on_context_initialized` yet. Dropping it reports the close.
    struct StalledStdin {
        release: Option<std::sync::mpsc::Receiver<()>>,
        written: Arc<Mutex<Vec<u8>>>,
        closed: std::sync::mpsc::Sender<()>,
    }

    impl Write for StalledStdin {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if let Some(release) = self.release.take() {
                let _ = release.recv();
            }
            self.written.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Drop for StalledStdin {
        fn drop(&mut self) {
            let _ = self.closed.send(());
        }
    }

    #[test]
    fn a_stalled_engine_input_blocks_no_sender_and_keeps_the_command_order() {
        // Task 24: an engine that read no stdin for minutes froze every tab create, every other
        // engine's commands and the window close, because the write blocked under `ENGINES`.
        let (release, released) = std::sync::mpsc::channel();
        let (closed, stdin_closed) = std::sync::mpsc::channel();
        let written = Arc::new(Mutex::new(Vec::new()));
        let stdin = StalledStdin {
            release: Some(released),
            written: Arc::clone(&written),
            closed,
        };
        let child = Command::new("sort")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("stand-in engine starts");
        let process = EngineProcess::spawn_detached(child).expect("watch stand-in engine");
        let profile = "stalled-input-profile";
        let input = EngineInput::spawn(stdin, profile, process.pid()).expect("input writer");
        let sink: EventSink = Arc::new(|_: &str, _: Event| {});
        ENGINES.lock().insert(
            profile.to_string(),
            Engine {
                process,
                input,
                parent: 0,
                sink,
                relaunch: None,
            },
        );

        // Far more than a pipe buffer, sent while the engine takes nothing.
        let commands: Vec<EngineCommand> = (0..2_000)
            .map(|index| EngineCommand::Navigate {
                tab: "stalled-tab".into(),
                url: format!("https://example.test/{index}"),
            })
            .collect();
        let lines: Vec<String> = commands.iter().map(EngineCommand::to_line).collect();
        let (done, sent) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let all_sent = commands.iter().all(|command| send(profile, command));
            let _ = done.send(all_sent);
        });
        assert_eq!(
            sent.recv_timeout(Duration::from_secs(30)),
            Ok(true),
            "sends to a stalled engine must neither block nor fail"
        );

        // The engine starts reading: every line arrives, in order, before stdin closes.
        release.send(()).expect("writer waits for the release");
        let Engine { process, input, .. } = ENGINES.lock().remove(profile).expect("engine");
        drop(input);
        stdin_closed
            .recv_timeout(Duration::from_secs(30))
            .expect("stdin closes once the queue is written");
        let expected: String = lines.iter().map(|line| format!("{line}\n")).collect();
        assert_eq!(String::from_utf8(written.lock().clone()).unwrap(), expected);
        process.wait();
    }

    /// A stand-in process for an engine told to quit: one that exits at once, or one that
    /// ignores the quit and keeps running.
    fn quitting_engine(exits: bool) -> Child {
        #[cfg(target_os = "windows")]
        let mut command = {
            let mut command = Command::new("cmd");
            command.args([
                "/C",
                if exits {
                    "exit 0"
                } else {
                    "ping -n 60 127.0.0.1 >NUL"
                },
            ]);
            command
        };
        #[cfg(not(target_os = "windows"))]
        let mut command = {
            let mut command = Command::new("sh");
            command.args(["-c", if exits { "exit 0" } else { "exec sleep 60" }]);
            command
        };
        command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("stand-in engine starts")
    }

    /// Only an engine that ended cleanly is an ordinary end; a non-zero exit, a signal or an
    /// unknown status is a crash.
    #[test]
    fn only_a_clean_exit_is_not_a_crash() {
        let status = |exits: bool| quitting_engine(exits).wait().expect("stand-in exits");
        assert!(!is_crash(Some(status(true))));
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert!(is_crash(Some(std::process::ExitStatus::from_raw(1 << 8))));
            assert!(is_crash(Some(std::process::ExitStatus::from_raw(
                libc::SIGKILL
            ))));
        }
        assert!(is_crash(None));
    }

    /// Three restarts a minute, the first at once and then with backoff; the budget comes back
    /// as old restarts leave the window.
    #[test]
    fn crash_restarts_are_capped_per_minute_with_backoff() {
        let start = Instant::now();
        let mut recent = VecDeque::new();
        assert_eq!(restart_delay(&mut recent, start), Some(Duration::ZERO));
        assert_eq!(
            restart_delay(&mut recent, start + Duration::from_secs(1)),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            restart_delay(&mut recent, start + Duration::from_secs(2)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            restart_delay(&mut recent, start + Duration::from_secs(3)),
            None
        );
        assert_eq!(
            restart_delay(&mut recent, start + Duration::from_secs(59)),
            None
        );
        // The first restart left the window: one more is allowed.
        assert_eq!(
            restart_delay(&mut recent, start + Duration::from_secs(60)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            restart_delay(&mut recent, start + Duration::from_secs(200)),
            Some(Duration::ZERO)
        );
    }

    /// A headless engine paints off screen in software, and on Linux it never sees a display,
    /// so it never selects Chromium's X11 platform (which exits without an X server).
    #[test]
    fn a_headless_engine_paints_in_software_without_a_display() {
        let mut command = Command::new(ENGINE_EXE);
        configure_headless(&mut command);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, HEADLESS_SWITCHES);
        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        if cfg!(target_os = "linux") {
            assert!(removed.iter().any(|key| key == "DISPLAY"), "{removed:?}");
            assert!(
                removed.iter().any(|key| key == "WAYLAND_DISPLAY"),
                "{removed:?}"
            );
        } else {
            assert!(removed.is_empty(), "{removed:?}");
        }
    }

    /// macOS: the engine never runs Chromium's system notification bridge, which asked macOS
    /// for "Ferryx Browser Engine" notification permission (F3); a debug build's own feature
    /// list does not bring it back.
    #[test]
    fn engines_start_without_their_own_os_notifications_on_macos() {
        use ferryx_browser_engine_protocol::ACCELERATORS_SWITCH;
        let switches = launch_switches(vec!["--disable-features=DebugOnly".to_string()]);
        let disabled: Vec<&str> = switches
            .iter()
            .map(String::as_str)
            .filter(|switch| switch.starts_with("--disable-features="))
            .collect();
        if cfg!(target_os = "macos") {
            assert_eq!(
                disabled,
                ["--disable-features=NativeNotifications,DebugOnly"]
            );
        } else {
            assert_eq!(disabled, ["--disable-features=DebugOnly"]);
        }
        assert!(switches.contains(&"--autoplay-policy=user-gesture-required".to_string()));
        let accelerators = format!("--{ACCELERATORS_SWITCH}=");
        assert!(
            switches
                .iter()
                .any(|switch| switch.starts_with(&accelerators)),
            "{switches:?}"
        );
    }

    /// Todo 65: the whole command line a windowed or headless engine starts with carries exactly
    /// one feature list, and on macOS it turns Chromium's notification bridge off, so no engine
    /// ever asks macOS for notification permission. Nothing enables the bridge again.
    #[test]
    fn every_engine_command_line_keeps_the_notification_bridge_off_on_macos() {
        let dir = Path::new("engine");
        for parent in [7, HEADLESS_PARENT] {
            let launch = EngineLaunch {
                engine_dir: dir,
                cache_dir: Some(Path::new("cache")),
                parent,
            };
            let command = engine_command(&launch, Vec::new());
            let args: Vec<String> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let lists = |prefix: &str| -> Vec<String> {
                args.iter()
                    .filter(|arg| arg.starts_with(prefix))
                    .cloned()
                    .collect()
            };
            let enabled = lists("--enable-features=");
            assert!(
                !enabled.iter().any(|list| list.contains("Notifications")),
                "{args:?}"
            );
            if cfg!(target_os = "macos") {
                assert_eq!(
                    lists("--disable-features="),
                    ["--disable-features=NativeNotifications"],
                    "parent {parent}: {args:?}"
                );
            } else {
                assert!(lists("--disable-features=").is_empty(), "{args:?}");
            }
            assert_eq!(command.get_program(), dir.join(ENGINE_EXE).as_os_str());
        }
    }

    /// macOS engines installed under `.../com.ferryx.app/browser-engine/...` have a `.app`
    /// ancestor directory, which tricks Chromium's `GetAppBundlePath` into picking
    /// `com.ferryx.app` unless `--main-bundle-path` and `--framework-dir-path` are explicit.
    #[test]
    fn macos_engine_command_passes_explicit_bundle_and_framework_paths() {
        let dir = Path::new(
            "/Users/example/Library/Application Support/com.ferryx.app/browser-engine/156.2.0-ferryx.3_fc677214fdee",
        );
        for parent in [7, HEADLESS_PARENT] {
            let launch = EngineLaunch {
                engine_dir: dir,
                cache_dir: None,
                parent,
            };
            let command = engine_command(&launch, Vec::new());
            let args: Vec<String> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let main_bundle = format!("--main-bundle-path={}/ferryx_engine.app", dir.display());
            let framework_dir = format!(
                "--framework-dir-path={}/ferryx_engine.app/Contents/Frameworks/Chromium Embedded Framework.framework",
                dir.display()
            );
            if cfg!(target_os = "macos") {
                assert!(
                    args.contains(&main_bundle),
                    "parent {parent}: missing {main_bundle} in {args:?}"
                );
                assert!(
                    args.contains(&framework_dir),
                    "parent {parent}: missing {framework_dir} in {args:?}"
                );
            } else {
                assert!(
                    !args.iter().any(|arg| arg.starts_with("--main-bundle-path=")
                        || arg.starts_with("--framework-dir-path=")),
                    "parent {parent}: unexpected macOS bundle flags in {args:?}"
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_relative_engine_dir_resolves_to_absolute_bundle_paths() {
        let dir = Path::new("relative-engine");
        let launch = EngineLaunch {
            engine_dir: dir,
            cache_dir: None,
            parent: HEADLESS_PARENT,
        };
        let command = engine_command(&launch, Vec::new());
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let main = args
            .iter()
            .find_map(|arg| arg.strip_prefix("--main-bundle-path="))
            .expect("main bundle switch");
        let framework = args
            .iter()
            .find_map(|arg| arg.strip_prefix("--framework-dir-path="))
            .expect("framework dir switch");
        assert!(Path::new(main).is_absolute(), "{main}");
        assert!(Path::new(framework).is_absolute(), "{framework}");
        assert!(
            main.ends_with("/relative-engine/ferryx_engine.app"),
            "{main}"
        );
        assert!(
            framework.ends_with(
                "/relative-engine/ferryx_engine.app/Contents/Frameworks/Chromium Embedded Framework.framework"
            ),
            "{framework}"
        );
    }

    #[test]
    fn repeated_feature_lists_reach_chromium_as_one_switch() {
        let switches = [
            "--disable-features=A",
            "--enable-features=X",
            "--autoplay-policy=user-gesture-required",
            "--disable-features=B,C",
            "--disable-features=",
            "--enable-features=Y",
        ];
        assert_eq!(
            merge_feature_lists(switches.map(String::from).to_vec()),
            [
                "--disable-features=A,B,C",
                "--enable-features=X,Y",
                "--autoplay-policy=user-gesture-required",
            ]
        );
        let empty_first = ["--enable-features=", "--enable-features=Z"];
        assert_eq!(
            merge_feature_lists(empty_first.map(String::from).to_vec()),
            ["--enable-features=Z"]
        );
    }

    /// Appearance and DevTools reach the tab's engine as their protocol lines; an engine that
    /// is not running is skipped.
    #[test]
    fn appearance_and_devtools_reach_the_engine() {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&lines);
        fake::install(
            "look-profile",
            &["look-tab"],
            Arc::new(move |line: &str| {
                seen.lock().push(line.to_string());
                Some(Vec::new())
            }),
        );
        let appearance = BrowserAppearance {
            dark: true,
            system: true,
            background: Some("#1e1e1e".into()),
        };
        assert_eq!(
            set_engine_appearance(Some("look-profile"), &appearance),
            ["look-profile"]
        );
        assert!(set_engine_appearance(Some("no-engine-look-profile"), &appearance).is_empty());
        show_devtools("look-tab").expect("devtools reach the engine");
        assert!(matches!(
            show_devtools("no-such-look-tab"),
            Err(BrowserError::NotFound(_))
        ));
        fake::remove("look-profile");
        let lines = lines.lock().clone();
        assert_eq!(
            lines
                .iter()
                .map(|line| EngineCommand::parse(line))
                .collect::<Vec<_>>(),
            [
                Some(EngineCommand::Appearance {
                    dark: true,
                    system: true,
                    background: Some("#1e1e1e".into())
                }),
                Some(EngineCommand::ShowDevTools {
                    tab: "look-tab".into()
                }),
            ]
        );
    }

    /// An engine that exits with code 1 crashed: the sink gets `Crashed` with the tab's last
    /// address (not `Closed`) while the restart is on, and the restarted engine is told to open
    /// the same tab at that address. The restarted stand-in echoes the `open` line it got as a
    /// title, then exits cleanly, which closes the tab.
    #[cfg(unix)]
    #[test]
    fn a_crashed_engine_restarts_and_reopens_its_tabs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(ENGINE_EXE);
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(
            &exe,
            "#!/bin/sh\nwhile read line; do case \"$line\" in open*) echo \"@ferryx title crash-tab $line\"; exit 0;; esac; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let profile = "crash-profile";
        let (sender, receiver) = mpsc::channel();
        let sender = Mutex::new(sender);
        let sink: EventSink = Arc::new(move |_: &str, event: Event| {
            let restarting = will_restart("crash-profile");
            let _ = sender.lock().send((event, restarting));
        });
        let rect = PhysicalRect {
            x: 1,
            y: 2,
            width: 300,
            height: 200,
        };
        TABS.lock().insert(
            "crash-tab".into(),
            Tab {
                url: "https://a.test/".into(),
                rect,
                visible: true,
                ..Tab::new(profile)
            },
        );
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "echo '@ferryx address crash-tab https://a.test/page'; exit 1",
        ]);
        let relaunch = Relaunch {
            engine_dir: dir.path().to_path_buf(),
            cache_dir: None,
            parent: 0,
        };
        start(command, profile, 0, sink, Some(relaunch)).expect("stand-in engine starts");

        let next = || {
            receiver
                .recv_timeout(Duration::from_secs(15))
                .expect("engine event")
        };
        assert_eq!(
            next().0,
            Event::Address {
                tab: "crash-tab".into(),
                url: "https://a.test/page".into()
            }
        );
        assert_eq!(
            next(),
            (
                Event::Crashed {
                    tabs: vec![ferryx_browser_engine_protocol::CrashedTab {
                        tab: "crash-tab".into(),
                        url: "https://a.test/page".into(),
                    }],
                },
                true,
            )
        );
        let open_line = EngineCommand::Open {
            tab: "crash-tab".into(),
            rect: rect.into(),
            visible: true,
            url: "https://a.test/page".into(),
            sub_profile: None,
        }
        .to_line();
        assert_eq!(
            next().0,
            Event::Title {
                tab: "crash-tab".into(),
                title: open_line
            }
        );
        // The restarted stand-in exits 0: an ordinary end closes the tab.
        assert_eq!(
            next().0,
            Event::Closed {
                tab: "crash-tab".into(),
                reason: ClosedReason::EngineExited
            }
        );
        assert!(wait_forgotten("crash-tab"));
    }

    /// A headless engine's frames go through `read_events` end to end: the announced buffer is
    /// opened, the frame is read into the tab's page copy before the sink hears of it, and the
    /// slot goes back to the engine as `osr-release`. The stand-in echoes that line as a title,
    /// then exits cleanly, which closes the tab.
    #[cfg(unix)]
    #[test]
    fn a_headless_engines_frame_is_read_and_its_slot_released() {
        let dir = tempfile::tempdir().unwrap();
        let buffer = dir.path().join("ferryx-osr-headless-e2e");
        // One 2x2 slot, every byte 0x7f.
        std::fs::write(&buffer, [0x7fu8; 2 * 2 * 4]).unwrap();
        let profile = "headless-profile";
        let tab = "headless-tab";
        let (sender, receiver) = mpsc::channel();
        let sender = Mutex::new(sender);
        let sink: EventSink = Arc::new(move |_: &str, event: Event| {
            let frame = matches!(event, Event::OsrFrame { .. })
                .then(|| headless_osr::frame("headless-tab"))
                .flatten();
            let _ = sender.lock().send((event, frame));
        });
        TABS.lock().insert(
            tab.into(),
            Tab {
                url: "https://a.test/".into(),
                ..Tab::new(profile)
            },
        );
        let mut command = Command::new("sh");
        command.args([
            "-c",
            r#"printf '@ferryx osr-buffer headless-tab 1 2 2 8 1 %s\n@ferryx osr-frame headless-tab 1 0 0,0,2,2\n' "$0"; while read line; do case "$line" in osr-release*) echo "@ferryx title headless-tab $line"; exit 0;; esac; done"#,
            buffer.to_str().unwrap(),
        ]);
        start(command, profile, HEADLESS_PARENT, sink, None).expect("stand-in engine starts");

        let next = || {
            receiver
                .recv_timeout(Duration::from_secs(15))
                .expect("engine event")
        };
        let (event, frame) = next();
        assert_eq!(
            event,
            Event::OsrFrame {
                tab: tab.into(),
                generation: 1,
                slot: 0,
                damage: vec![Rect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2
                }]
            }
        );
        let frame = frame.expect("the frame was read before the sink heard of it");
        assert_eq!((frame.width, frame.height, frame.sequence), (2, 2, 1));
        assert!(frame.bgra.iter().all(|byte| *byte == 0x7f));
        let release = EngineCommand::OsrRelease {
            tab: tab.into(),
            generation: 1,
            slot: 0,
        }
        .to_line();
        assert_eq!(
            next().0,
            Event::Title {
                tab: tab.into(),
                title: release
            }
        );
        assert_eq!(
            next().0,
            Event::Closed {
                tab: tab.into(),
                reason: ClosedReason::EngineExited
            }
        );
        assert!(wait_forgotten(tab));
        headless_osr::forget(tab);
    }

    /// A crashed engine with no way to restart (or past its budget) reports the crash once,
    /// as final, and forgets its tabs.
    #[test]
    fn a_crashed_engine_without_a_restart_reports_its_tabs_once() {
        #[cfg(target_os = "windows")]
        let command = {
            let mut command = Command::new("cmd");
            command.args(["/C", "exit 1"]);
            command
        };
        #[cfg(not(target_os = "windows"))]
        let command = {
            let mut command = Command::new("sh");
            command.args(["-c", "exit 1"]);
            command
        };
        let profile = "final-crash-profile";
        let (sender, receiver) = mpsc::channel();
        let sender = Mutex::new(sender);
        let sink: EventSink = Arc::new(move |_: &str, event: Event| {
            let restarting = will_restart("final-crash-profile");
            let _ = sender.lock().send((event, restarting));
        });
        TABS.lock().insert(
            "final-crash-tab".into(),
            Tab {
                url: "https://b.test/".into(),
                ..Tab::new(profile)
            },
        );
        start(command, profile, 0, sink, None).expect("stand-in engine starts");
        let (event, restarting) = receiver
            .recv_timeout(Duration::from_secs(15))
            .expect("crash event");
        assert_eq!(
            event,
            Event::Crashed {
                tabs: vec![ferryx_browser_engine_protocol::CrashedTab {
                    tab: "final-crash-tab".into(),
                    url: "https://b.test/".into(),
                }],
            }
        );
        assert!(!restarting);
        assert!(!is_cef_tab("final-crash-tab"));
    }

    /// A new engine of a profile goes after that profile's quitting engine: none, one that
    /// exited, and one that ignored the quit (killed once the wait is over).
    #[test]
    fn a_new_engine_ends_the_previous_one_of_its_profile_first() {
        assert_eq!(
            end_previous_engine("exit-none", Duration::ZERO),
            PreviousEngine::None
        );

        let done = EngineProcess::spawn_detached(quitting_engine(true)).expect("watch done");
        EXITING.lock().insert("exit-done".to_string(), done);
        assert_eq!(
            end_previous_engine("exit-done", Duration::from_secs(30)),
            PreviousEngine::Exited
        );
        assert!(!EXITING.lock().contains_key("exit-done"));

        let stuck = EngineProcess::spawn_detached(quitting_engine(false)).expect("watch stuck");
        EXITING
            .lock()
            .insert("exit-stuck".to_string(), stuck.clone());
        assert_eq!(
            end_previous_engine("exit-stuck", Duration::ZERO),
            PreviousEngine::Killed
        );
        assert!(stuck.has_exited());
        assert_eq!(
            end_previous_engine("exit-stuck", Duration::ZERO),
            PreviousEngine::None
        );
    }

    /// The previous engine is ended only when a new one is about to start, under the launch
    /// lock: a running engine is reused and its profile's quitting engine left alone.
    #[test]
    fn a_running_engine_skips_ending_the_previous_one() {
        let ended = std::sync::atomic::AtomicUsize::new(0);
        start_once(|| true, || ended.fetch_add(1, Ordering::SeqCst), || Ok(())).expect("reuse");
        assert_eq!(ended.load(Ordering::SeqCst), 0);
        start_once(|| false, || ended.fetch_add(1, Ordering::SeqCst), || Ok(())).expect("start");
        assert_eq!(ended.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn devtools_answers_map_to_results_and_typed_failures() {
        assert_eq!(
            devtools_answer("Runtime.evaluate", true, r#"{"result":{"value":1}}"#).unwrap(),
            serde_json::json!({"result": {"value": 1}})
        );
        assert_eq!(
            devtools_answer(
                "Page.navigate",
                false,
                r#"{"code":-32000,"message":"Cannot navigate"}"#
            ),
            Err(BrowserError::AutomationFailed(
                "Page.navigate: Cannot navigate".into()
            ))
        );
        assert!(matches!(
            devtools_answer("Page.enable", true, "not json"),
            Err(BrowserError::AutomationFailed(_))
        ));
        assert!(next_devtools_id() > 0 && next_devtools_id() <= i32::MAX as u32);
    }

    #[test]
    fn extensions_answers_map_to_values_and_typed_failures() {
        assert_eq!(
            extensions_answer(true, "[]").unwrap(),
            serde_json::json!([])
        );
        assert_eq!(
            extensions_answer(true, "null").unwrap(),
            serde_json::Value::Null
        );
        assert_eq!(
            extensions_answer(false, r#"{"message":"cancelled"}"#),
            Err(BrowserError::AutomationFailed(
                EXTENSION_CALL_CANCELLED.into()
            ))
        );
        assert!(matches!(
            extensions_answer(true, "not json"),
            Err(BrowserError::AutomationFailed(_))
        ));
    }

    #[tokio::test]
    async fn an_extension_call_without_a_running_engine_fails_at_once() {
        assert!(!is_running("no-such-profile"));
        let error = extensions(
            "no-such-profile",
            ExtensionCall::List,
            Duration::from_secs(1),
        )
        .await
        .expect_err("no engine");
        assert!(matches!(error, BrowserError::AutomationFailed(_)));
        assert!(!EXTENSION_CALLS
            .lock()
            .values()
            .any(|pending| pending.profile == "no-such-profile"));
    }

    /// A stand-in engine answers an extension call: the answer reaches the caller, and the
    /// first event the sink sees is the tab closing when the engine exits, not the answer.
    #[tokio::test]
    async fn an_extensions_answer_reaches_its_caller() {
        let id = NEXT_EXTENSION_ID.fetch_add(1, Ordering::Relaxed);
        let line = format!("@ferryx extensions {id} 1 [7]");
        #[cfg(target_os = "windows")]
        let command = {
            let mut command = Command::new("cmd");
            command.args(["/C", &format!("echo {line}")]);
            command
        };
        #[cfg(not(target_os = "windows"))]
        let command = {
            let mut command = Command::new("sh");
            command.args(["-c", &format!("echo '{line}'")]);
            command
        };
        let (reply, answer) = tokio::sync::oneshot::channel();
        EXTENSION_CALLS.lock().insert(
            id,
            PendingDevtools {
                profile: "ext-profile".into(),
                reply,
            },
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        let sink: EventSink = Arc::new(move |_: &str, event: Event| {
            let _ = sender.lock().send(event);
        });
        TABS.lock()
            .insert("ext-tab".into(), Tab::new("ext-profile"));
        start(command, "ext-profile", 0, sink, None).expect("stand-in engine starts");
        let (ok, raw) = tokio::time::timeout(Duration::from_secs(10), answer)
            .await
            .expect("answer in time")
            .expect("answer delivered");
        assert_eq!(extensions_answer(ok, &raw).unwrap(), serde_json::json!([7]));
        let first = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("closed event");
        assert_eq!(
            first,
            Event::Closed {
                tab: "ext-tab".into(),
                reason: ClosedReason::EngineExited
            }
        );
        assert!(!EXTENSION_CALLS.lock().contains_key(&id));
    }

    #[tokio::test]
    async fn a_devtools_call_on_an_unknown_tab_is_not_found() {
        let error = devtools(
            "no-such-tab",
            "Page.enable",
            serde_json::json!({}),
            Duration::from_secs(1),
        )
        .await
        .expect_err("unknown tab");
        assert!(matches!(error, BrowserError::NotFound(_)));
    }

    /// A stand-in engine answers a DevTools call: the answer reaches the caller and not the
    /// sink, and the engine exiting afterwards still closes its tab.
    #[tokio::test]
    async fn a_devtools_answer_reaches_its_caller() {
        let id = next_devtools_id();
        // No quotes in the line: `cmd /C echo` on Windows would print them escaped.
        let line = format!("@ferryx devtools dt-tab {id} 1 [7]");
        #[cfg(target_os = "windows")]
        let command = {
            let mut command = Command::new("cmd");
            command.args(["/C", &format!("echo {line}")]);
            command
        };
        #[cfg(not(target_os = "windows"))]
        let command = {
            let mut command = Command::new("sh");
            command.args(["-c", &format!("echo '{line}'")]);
            command
        };
        let (reply, answer) = tokio::sync::oneshot::channel();
        DEVTOOLS_CALLS.lock().insert(
            id,
            PendingDevtools {
                profile: "dt-profile".into(),
                reply,
            },
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        let sink: EventSink = Arc::new(move |_: &str, event: Event| {
            let _ = sender.lock().send(event);
        });
        TABS.lock().insert("dt-tab".into(), Tab::new("dt-profile"));
        start(command, "dt-profile", 0, sink, None).expect("stand-in engine starts");
        let (ok, raw) = tokio::time::timeout(Duration::from_secs(10), answer)
            .await
            .expect("answer in time")
            .expect("answer delivered");
        assert!(ok);
        assert_eq!(
            devtools_answer("Runtime.evaluate", ok, &raw).unwrap(),
            serde_json::json!([7])
        );
        let closed = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("closed event");
        assert_eq!(
            closed,
            Event::Closed {
                tab: "dt-tab".into(),
                reason: ClosedReason::EngineExited
            }
        );
    }

    /// A stand-in engine prints two events and exits: the events reach the sink in order, and
    /// the tab it served is reported closed and forgotten.
    #[test]
    fn events_reach_the_sink_and_an_exited_engine_closes_its_tabs() {
        #[cfg(target_os = "windows")]
        let command = {
            let mut command = Command::new("cmd");
            command.args([
                "/C",
                "echo @ferryx created stand-in-tab 7& echo @ferryx title stand-in-tab Hello",
            ]);
            command
        };
        #[cfg(not(target_os = "windows"))]
        let command = {
            let mut command = Command::new("sh");
            command.args([
                "-c",
                "echo '@ferryx created stand-in-tab 7'; echo '@ferryx title stand-in-tab Hello'",
            ]);
            command
        };
        let (sender, receiver) = mpsc::channel();
        let sender = Mutex::new(sender);
        let sink: EventSink = Arc::new(move |profile: &str, event: Event| {
            let _ = sender.lock().send((profile.to_string(), event));
        });
        let profile = "stand-in-profile";
        TABS.lock()
            .insert("stand-in-tab".to_string(), Tab::new(profile));
        start(command, profile, 0, sink, None).expect("stand-in engine starts");

        let mut events = Vec::new();
        while events.len() < 3 {
            let (from, event) = receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("engine event");
            assert_eq!(from, profile);
            events.push(event);
        }
        assert_eq!(
            events,
            vec![
                Event::Created {
                    tab: "stand-in-tab".into(),
                    handle: 7
                },
                Event::Title {
                    tab: "stand-in-tab".into(),
                    title: "Hello".into()
                },
                Event::Closed {
                    tab: "stand-in-tab".into(),
                    reason: ClosedReason::EngineExited
                },
            ]
        );
        assert!(wait_forgotten("stand-in-tab"));
        assert!(!ENGINES.lock().contains_key(profile));
    }

    /// A tab id closed and opened again before the engine reported the old window's close: that
    /// late close is dropped and keeps the new open's entry, so the new window's own close is
    /// the one that reaches the sink, stamped with that open's session.
    #[test]
    fn a_late_close_of_an_earlier_window_does_not_close_the_reopened_tab() {
        #[cfg(target_os = "windows")]
        let command = {
            let mut command = Command::new("cmd");
            command.args(["/C", "echo @ferryx closed reopen-tab& echo @ferryx created reopen-tab 3& echo @ferryx closed reopen-tab"]);
            command
        };
        #[cfg(not(target_os = "windows"))]
        let command = {
            let mut command = Command::new("sh");
            command.args([
                "-c",
                "echo '@ferryx closed reopen-tab'; echo '@ferryx created reopen-tab 3'; echo '@ferryx closed reopen-tab'",
            ]);
            command
        };
        let (sender, receiver) = mpsc::channel();
        let sender = Mutex::new(sender);
        let sink: EventSink = Arc::new(move |_: &str, event: Event| {
            let sequence = match &event {
                Event::Closed { tab, .. } => tab_session_sequence(tab),
                _ => None,
            };
            let _ = sender.lock().send((event, sequence));
        });
        let profile = "reopen-profile";
        TABS.lock().insert(
            "reopen-tab".to_string(),
            Tab {
                session_sequence: Some(42),
                ..Tab::new(profile)
            },
        );
        start(command, profile, 0, sink, None).expect("stand-in engine starts");

        let next = || {
            receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("engine event")
        };
        assert_eq!(
            next(),
            (
                Event::Created {
                    tab: "reopen-tab".into(),
                    handle: 3
                },
                None
            )
        );
        // Read inside the sink: the entry is removed only once the sink returned.
        assert_eq!(
            next(),
            (
                Event::Closed {
                    tab: "reopen-tab".into(),
                    reason: ClosedReason::Page
                },
                Some(42)
            )
        );
    }

    /// A killed engine whose helper process still holds its stdout (linux CI run 41801115761):
    /// the reader never sees the end of the pipe, so the exit watcher closes the tab once the
    /// engine main process is gone. The stand-in engine starts a background `sleep` that
    /// inherits stdout and then exits on its own.
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn an_exited_engine_closes_its_tabs_while_a_helper_holds_stdout() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "sleep 30 & echo '@ferryx created helper-tab 9'; exit 0",
        ]);
        let (sender, receiver) = mpsc::channel();
        let sender = Mutex::new(sender);
        let sink: EventSink = Arc::new(move |profile: &str, event: Event| {
            let _ = sender.lock().send((profile.to_string(), event));
        });
        let profile = "helper-holds-stdout-profile";
        TABS.lock()
            .insert("helper-tab".to_string(), Tab::new(profile));
        start(command, profile, 0, sink, None).expect("stand-in engine starts");

        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut events = Vec::new();
        while !events.contains(&Event::Closed {
            tab: "helper-tab".into(),
            reason: ClosedReason::EngineExited,
        }) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let (from, event) = receiver
                .recv_timeout(left)
                .expect("tab closed after the engine exited");
            assert_eq!(from, profile);
            events.push(event);
        }
        assert_eq!(
            events.first(),
            Some(&Event::Created {
                tab: "helper-tab".into(),
                handle: 9
            })
        );
        assert!(wait_forgotten("helper-tab"));
        assert!(!ENGINES.lock().contains_key(profile));
    }

    /// The exit watcher leaves an engine Ferryx no longer holds, or a successor with another
    /// pid, alone.
    #[test]
    fn the_exit_watcher_ignores_engines_it_does_not_own() {
        assert!(!is_owned_engine("never-started-profile", 1));
        let (_tx, rx) = mpsc::channel();
        // Returns immediately without waiting EXIT_DRAIN when not owned.
        finish_engine_watch("never-started-profile", 1, &rx);
    }

    /// Two tabs of one profile opening at once (a restored tab and a cold launch's inbound
    /// link, seen on maho-win) start one engine: the second waits for the first launch and then
    /// finds it running. A barrier lines both threads up at the call.
    #[test]
    fn concurrent_opens_of_one_profile_start_one_engine() {
        let started = std::sync::atomic::AtomicUsize::new(0);
        let running = std::sync::atomic::AtomicBool::new(false);
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    barrier.wait();
                    start_once(
                        || running.load(Ordering::SeqCst),
                        || (),
                        || {
                            started.fetch_add(1, Ordering::SeqCst);
                            // Widen the window between the check and the registration.
                            std::thread::yield_now();
                            running.store(true, Ordering::SeqCst);
                            Ok(())
                        },
                    )
                    .expect("start");
                });
            }
        });
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }
    /// Both desktop and headless daemon `ferryx_engine` launches must carry the exact same
    /// cookie-encryption key-source switches (e.g. `--password-store=basic` on Linux,
    /// `--use-mock-keychain` on macOS) and the same `FERRYX_CEF_CACHE` path so cookies written
    /// by either owner are readable by the other after profile handover.
    #[test]
    fn desktop_and_headless_engines_use_matching_cookie_encryption_key_source() {
        let dir = Path::new("engine");
        let profile_dir = Path::new("/tmp/ferryx-profile-parity");
        let desktop_parents: Vec<isize> = {
            #[cfg(target_os = "linux")]
            {
                vec![7, OFFSCREEN_PARENT]
            }
            #[cfg(not(target_os = "linux"))]
            {
                vec![7]
            }
        };

        let headless_cmd = engine_command(
            &EngineLaunch {
                engine_dir: dir,
                cache_dir: Some(profile_dir),
                parent: HEADLESS_PARENT,
            },
            Vec::new(),
        );
        let headless_args: Vec<String> = headless_cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let headless_cache = headless_cmd
            .get_envs()
            .find(|(k, _)| k.to_str() == Some("FERRYX_CEF_CACHE"))
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()));
        assert_eq!(
            headless_cache.as_deref(),
            Some(profile_dir.to_str().unwrap())
        );

        for &required in cookie_encryption_switches() {
            assert!(
                headless_args.iter().any(|arg| arg.as_str() == required),
                "headless launch missing cookie key switch {required}: {headless_args:?}"
            );
        }

        for parent in desktop_parents {
            let desktop_cmd = engine_command(
                &EngineLaunch {
                    engine_dir: dir,
                    cache_dir: Some(profile_dir),
                    parent,
                },
                Vec::new(),
            );
            let desktop_args: Vec<String> = desktop_cmd
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let desktop_cache = desktop_cmd
                .get_envs()
                .find(|(k, _)| k.to_str() == Some("FERRYX_CEF_CACHE"))
                .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()));
            assert_eq!(desktop_cache, headless_cache);
            for &required in cookie_encryption_switches() {
                assert!(
                    desktop_args.iter().any(|arg| arg.as_str() == required),
                    "desktop launch (parent={parent}) missing cookie key switch {required}: {desktop_args:?}"
                );
            }
        }
    }

    #[test]
    fn tab_draws_chrome_distinguishes_modern_legacy_and_offscreen_engines() {
        let modern_profile = "draws-chrome-modern-profile";
        let modern_tab = "draws-chrome-modern-tab";
        fake::install(modern_profile, &[modern_tab], Arc::new(|_| Some(vec![])));
        assert!(!tab_draws_chrome(modern_tab));
        fake::remove(modern_profile);

        // Legacy engine that announced features predating `no-chrome-toolbar`.
        let legacy_features_profile = "draws-chrome-legacy-features-profile";
        let legacy_features_tab = "draws-chrome-legacy-features-tab";
        fake::install(
            legacy_features_profile,
            &[legacy_features_tab],
            Arc::new(|_| Some(vec![])),
        );
        fake::set_features(
            legacy_features_profile,
            &[ferryx_browser_engine_protocol::FEATURE_CDP_SESSIONS],
        );
        assert!(tab_draws_chrome(legacy_features_tab));
        fake::remove(legacy_features_profile);

        // Legacy engine predating `Event::Features`: false before `Created`, true once created.
        let legacy_pre_profile = "draws-chrome-legacy-pre-profile";
        let legacy_pre_tab = "draws-chrome-legacy-pre-tab";
        insert_tab(legacy_pre_tab, Tab::new(legacy_pre_profile));
        ENGINE_FEATURES.lock().remove(legacy_pre_profile);
        assert!(!tab_draws_chrome(legacy_pre_tab));
        if let Some(entry) = TABS.lock().get_mut(legacy_pre_tab) {
            entry.created = true;
        }
        assert!(tab_draws_chrome(legacy_pre_tab));
        TABS.lock().remove(legacy_pre_tab);

        // Off-screen (HEADLESS_PARENT) engine never draws Chrome's native toolbar.
        let offscreen_profile = "draws-chrome-offscreen-profile";
        let offscreen_tab = "draws-chrome-offscreen-tab";
        let child = Command::new("sort")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("stand-in offscreen process starts");
        let process =
            EngineProcess::spawn_detached(child).expect("watch stand-in offscreen process");
        let input = EngineInput::spawn(std::io::sink(), offscreen_profile, process.pid())
            .expect("offscreen input writer");
        ENGINES.lock().insert(
            offscreen_profile.to_string(),
            Engine {
                process: process.clone(),
                input,
                parent: HEADLESS_PARENT,
                sink: Arc::new(|_: &str, _: Event| {}),
                relaunch: None,
            },
        );
        insert_tab(
            offscreen_tab,
            Tab {
                created: true,
                ..Tab::new(offscreen_profile)
            },
        );
        fake::set_features(
            offscreen_profile,
            &[ferryx_browser_engine_protocol::FEATURE_CDP_SESSIONS],
        );
        assert!(!tab_draws_chrome(offscreen_tab));
        TABS.lock().remove(offscreen_tab);
        ENGINE_FEATURES.lock().remove(offscreen_profile);
        let removed = ENGINES.lock().remove(offscreen_profile);
        drop(removed);
        process.wait();
    }

    /// Engine integration test on Linux: proves that a cookie written by the daemon engine
    /// (`HEADLESS_PARENT`) in profile P is readable by the desktop engine (`OFFSCREEN_PARENT`)
    /// after profile lock handover, AND a cookie written by the desktop engine is readable by
    /// the daemon engine afterwards (matching `--password-store=basic` cookie-encryption key
    /// source). Runs whenever `FERRYX_CEF_ENGINE_DIR` or an installed engine is present; skips
    /// cleanly otherwise unless `FERRYX_REQUIRE_ENGINE_TESTS=1`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_daemon_and_desktop_engines_share_readable_cookies_across_handover() {
        use crate::browser::data_paths::{cef_profile_dir, process_data_root};
        use crate::browser::profile_lock::{ProfileOwnerKind, ProfileOwnerLock};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let engine_dir = std::env::var_os("FERRYX_CEF_ENGINE_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.join(ENGINE_EXE).is_file())
            .or_else(|| process_data_root().and_then(|root| super::engine_dir(&root)));
        let Some(engine_dir) = engine_dir else {
            if std::env::var("FERRYX_REQUIRE_ENGINE_TESTS").as_deref() == Ok("1") {
                panic!("FERRYX_REQUIRE_ENGINE_TESTS=1 but no Linux ferryx_engine binary was found");
            }
            return;
        };

        // Tiny local HTTP fixture page on loopback.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback http");
        let port = listener.local_addr().unwrap().port();
        let page_url = format!("http://127.0.0.1:{port}/");
        let server_task = tokio::spawn(async move {
            let body = "<!doctype html><html><body>cookie-handover-ok</body></html>";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            while let Ok((mut stream, _)) = listener.accept().await {
                let response = response.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let root = tempfile::tempdir().expect("tempdir");
        let profile_id = format!("linux-cookie-handover-{}", uuid::Uuid::new_v4());
        let profile_dir = cef_profile_dir(root.path(), &profile_id);
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;

        async fn open_and_wait_load(
            engine_dir: PathBuf,
            profile_dir: PathBuf,
            profile_id: String,
            parent: isize,
            tab_id: String,
            url: String,
        ) {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
            let sink: EventSink = Arc::new(move |_profile: &str, event: Event| {
                let _ = tx.send(event);
            });
            let open_tab = tab_id.clone();
            let open_url = url.clone();
            tokio::task::spawn_blocking(move || {
                let launch = EngineLaunch {
                    engine_dir: &engine_dir,
                    cache_dir: Some(&profile_dir),
                    parent,
                };
                open(
                    &launch,
                    &profile_id,
                    sink,
                    &open_tab,
                    PhysicalRect {
                        x: 0,
                        y: 0,
                        width: 800,
                        height: 600,
                    },
                    &open_url,
                    true,
                    None,
                    &OpenRequest::default(),
                )
            })
            .await
            .expect("open task")
            .expect("open CEF tab");

            tokio::time::timeout(Duration::from_secs(20), async {
                let mut reached_target = false;
                while let Some(event) = rx.recv().await {
                    match event {
                        Event::Address { tab, url: addr } if tab == tab_id => {
                            if addr.starts_with(&url) {
                                reached_target = true;
                            }
                        }
                        Event::Loading {
                            tab,
                            loading: false,
                            url: loaded_url,
                            ..
                        } if tab == tab_id => {
                            if reached_target
                                || loaded_url.as_deref().is_some_and(|u| u.starts_with(&url))
                            {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("tab finished loading within timeout");
        }

        async fn read_cookies(tab: &str, url: &str) -> HashMap<String, String> {
            let value = devtools(
                tab,
                "Network.getCookies",
                serde_json::json!({ "urls": [url] }),
                Duration::from_secs(10),
            )
            .await
            .expect("Network.getCookies");
            value["cookies"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|c| {
                    Some((
                        c["name"].as_str()?.to_string(),
                        c["value"].as_str()?.to_string(),
                    ))
                })
                .collect()
        }

        // Phase 1: Daemon (HEADLESS_PARENT) acquires lock, sets `daemon_cookie`, stops cleanly.
        let mut daemon_lock =
            ProfileOwnerLock::try_acquire(&profile_dir, ProfileOwnerKind::Daemon, None)
                .expect("daemon acquires profile lock");
        let tab1 = format!("tab-daemon-1-{}", uuid::Uuid::new_v4());
        open_and_wait_load(
            engine_dir.clone(),
            profile_dir.clone(),
            profile_id.clone(),
            HEADLESS_PARENT,
            tab1.clone(),
            page_url.clone(),
        )
        .await;
        daemon_lock
            .update_engine_pid(engine_pid(&profile_id))
            .expect("update daemon engine pid");
        let set_res = devtools(
            &tab1,
            "Network.setCookie",
            serde_json::json!({
                "url": page_url,
                "name": "daemon_cookie",
                "value": "from_daemon_1",
                "path": "/",
                "expires": expires,
            }),
            Duration::from_secs(10),
        )
        .await
        .expect("daemon sets cookie");
        assert_eq!(set_res["success"], true);
        assert_eq!(
            read_cookies(&tab1, &page_url)
                .await
                .get("daemon_cookie")
                .map(String::as_str),
            Some("from_daemon_1")
        );
        let stop_profile = profile_id.clone();
        tokio::task::spawn_blocking(move || {
            stop_profile_engine(&stop_profile, PREVIOUS_ENGINE_EXIT_TIMEOUT);
        })
        .await
        .expect("stop daemon engine");
        daemon_lock.release();

        // Phase 2: Desktop (OFFSCREEN_PARENT) acquires lock, reads `daemon_cookie`, sets `desktop_cookie`.
        let mut desktop_lock =
            ProfileOwnerLock::try_acquire(&profile_dir, ProfileOwnerKind::Desktop, None)
                .expect("desktop acquires profile lock after handover");
        let tab2 = format!("tab-desktop-2-{}", uuid::Uuid::new_v4());
        open_and_wait_load(
            engine_dir.clone(),
            profile_dir.clone(),
            profile_id.clone(),
            OFFSCREEN_PARENT,
            tab2.clone(),
            page_url.clone(),
        )
        .await;
        desktop_lock
            .update_engine_pid(engine_pid(&profile_id))
            .expect("update desktop engine pid");
        let desktop_seen = read_cookies(&tab2, &page_url).await;
        assert_eq!(
            desktop_seen.get("daemon_cookie").map(String::as_str),
            Some("from_daemon_1"),
            "desktop engine must decrypt cookie written by daemon engine: {desktop_seen:?}"
        );
        let set_res = devtools(
            &tab2,
            "Network.setCookie",
            serde_json::json!({
                "url": page_url,
                "name": "desktop_cookie",
                "value": "from_desktop_2",
                "path": "/",
                "expires": expires,
            }),
            Duration::from_secs(10),
        )
        .await
        .expect("desktop sets cookie");
        assert_eq!(set_res["success"], true);
        let stop_profile = profile_id.clone();
        tokio::task::spawn_blocking(move || {
            stop_profile_engine(&stop_profile, PREVIOUS_ENGINE_EXIT_TIMEOUT);
        })
        .await
        .expect("stop desktop engine");
        desktop_lock.release();

        // Phase 3: Daemon (HEADLESS_PARENT) acquires lock again and reads BOTH cookies.
        let daemon_lock_2 =
            ProfileOwnerLock::try_acquire(&profile_dir, ProfileOwnerKind::Daemon, None)
                .expect("daemon reacquires profile lock");
        let tab3 = format!("tab-daemon-3-{}", uuid::Uuid::new_v4());
        open_and_wait_load(
            engine_dir,
            profile_dir,
            profile_id.clone(),
            HEADLESS_PARENT,
            tab3.clone(),
            page_url.clone(),
        )
        .await;
        let daemon_seen = read_cookies(&tab3, &page_url).await;
        assert_eq!(
            daemon_seen.get("daemon_cookie").map(String::as_str),
            Some("from_daemon_1"),
            "daemon must still read its own cookie: {daemon_seen:?}"
        );
        assert_eq!(
            daemon_seen.get("desktop_cookie").map(String::as_str),
            Some("from_desktop_2"),
            "daemon engine must decrypt cookie written by desktop engine: {daemon_seen:?}"
        );
        let stop_profile = profile_id.clone();
        tokio::task::spawn_blocking(move || {
            stop_profile_engine(&stop_profile, PREVIOUS_ENGINE_EXIT_TIMEOUT);
        })
        .await
        .expect("stop daemon engine 2");
        daemon_lock_2.release();
        server_task.abort();
    }

    #[test]
    fn adblock_config_sends_to_engine_and_tracks_blocked_events() {
        let profile = "adblock-test-profile";
        let lines = recording_engine(profile);
        fake::opened_tab(profile, "adblock-tab-1", 1);

        assert!(send_adblock_config(
            profile,
            true,
            vec!["doubleclick.net".into(), "taboola.com".into()],
            vec!["trusted.example.com".into()],
        ));
        assert_eq!(
            *lines.lock(),
            vec![EngineCommand::AdblockConfig {
                enabled: true,
                blocked_domains: vec!["doubleclick.net".into(), "taboola.com".into()],
                allowed_hosts: vec!["trusted.example.com".into()],
                exception_domains: Vec::new(),
            }
            .to_line()]
        );

        assert!(send_adblock_config_with_exceptions(
            profile,
            true,
            vec!["doubleclick.net".into()],
            vec!["trusted.example.com".into()],
            vec!["allowed.doubleclick.net".into()],
        ));
        assert_eq!(
            lines.lock().last().unwrap(),
            &EngineCommand::AdblockConfig {
                enabled: true,
                blocked_domains: vec!["doubleclick.net".into()],
                allowed_hosts: vec!["trusted.example.com".into()],
                exception_domains: vec!["allowed.doubleclick.net".into()],
            }
            .to_line()
        );

        assert_eq!(tab_adblock_count("adblock-tab-1"), 0);
        fake::event(&Event::AdblockBlocked {
            tab: "adblock-tab-1".into(),
            count: 3,
            domain: "doubleclick.net".into(),
        });
        assert_eq!(
            tab_adblock_stats("adblock-tab-1"),
            TabAdblockStats {
                blocked_count: 3,
                last_domain: Some("doubleclick.net".into()),
                blocked_domains: HashMap::from([("doubleclick.net".to_string(), 1)]),
            }
        );

        // Navigation restart resets engine counter to 1, clearing stale blocked_domains.
        fake::event(&Event::AdblockBlocked {
            tab: "adblock-tab-1".into(),
            count: 1,
            domain: "taboola.com".into(),
        });
        assert_eq!(
            tab_adblock_stats("adblock-tab-1"),
            TabAdblockStats {
                blocked_count: 1,
                last_domain: Some("taboola.com".into()),
                blocked_domains: HashMap::from([("taboola.com".to_string(), 1)]),
            }
        );

        // PrintPdfWithOptions routes through `printpdf-opts` when supported, and falls back to
        // legacy `printpdf` when `FEATURE_PRINT_PDF_OPTIONS` is absent.
        print_pdf_with_options(
            "adblock-tab-1",
            "/tmp/report.pdf",
            PrintPdfOptions {
                format: Some("A4".into()),
                landscape: true,
                print_background: false,
            },
        )
        .expect("print_pdf_with_options sends");
        assert!(lines
            .lock()
            .last()
            .unwrap()
            .starts_with("printpdf-opts adblock-tab-1 A4 1 0 /tmp/report.pdf"));

        fake::set_features(
            profile,
            &[ferryx_browser_engine_protocol::FEATURE_CDP_SESSIONS],
        );
        print_pdf_with_options(
            "adblock-tab-1",
            "/tmp/legacy.pdf",
            PrintPdfOptions {
                format: Some("Letter".into()),
                landscape: true,
                print_background: false,
            },
        )
        .expect("print_pdf_with_options falls back on legacy engine");
        assert_eq!(
            lines.lock().last().unwrap(),
            "printpdf adblock-tab-1 /tmp/legacy.pdf"
        );

        reset_tab_adblock_stats("adblock-tab-1");
        assert_eq!(tab_adblock_count("adblock-tab-1"), 0);
        ADBLOCK_CONFIGS.lock().remove(profile);
        fake::remove(profile);
    }

    #[test]
    fn open_with_partition_emits_sub_profile_token_and_reopen_preserves_it() {
        let profile = "subprofile-open-profile";
        let lines = recording_engine(profile);
        let rect = PhysicalRect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        open_with_partition(
            &OpenRequest::default(),
            profile,
            "sp-tab-1",
            rect,
            "https://app.example.com/",
            true,
            Some(1),
            Some("subprofile:default:qa-a".into()),
            || Ok(()),
        )
        .expect("opened with sub_profile");

        let expected = EngineCommand::Open {
            tab: "sp-tab-1".into(),
            rect: rect.into(),
            visible: true,
            url: "https://app.example.com/".into(),
            sub_profile: Some("subprofile:default:qa-a".into()),
        }
        .to_line();
        assert_eq!(*lines.lock(), vec![expected]);

        // An engine that does not announce `FEATURE_SUB_PROFILES` must fail closed rather than
        // degrading to shared profile cookies.
        fake::set_features(
            profile,
            &[ferryx_browser_engine_protocol::FEATURE_CDP_SESSIONS],
        );
        let err = open_with_partition(
            &OpenRequest::default(),
            profile,
            "sp-tab-legacy",
            rect,
            "https://app.example.com/",
            true,
            Some(2),
            Some("subprofile:default:qa-b".into()),
            || Ok(()),
        )
        .expect_err("legacy engine must fail closed for sub-profile open");
        assert!(matches!(err, BrowserError::UnsupportedProfile(_)), "{err:?}");
        assert!(!is_cef_tab("sp-tab-legacy"));
        assert_eq!(lines.lock().len(), 1);
        fake::remove(profile);
    }

    #[test]
    fn note_adblock_blocked_resets_counter_and_domains_on_zero_count() {
        let tab = "adblock-zero-reset-tab";
        note_adblock_blocked(tab, 2, "doubleclick.net");
        note_adblock_blocked(tab, 3, "taboola.com");
        assert_eq!(tab_adblock_count(tab), 3);

        // Clean / allowlisted navigation sends count=0 with empty domain.
        note_adblock_blocked(tab, 0, "");
        assert_eq!(
            tab_adblock_stats(tab),
            TabAdblockStats {
                blocked_count: 0,
                last_domain: None,
                blocked_domains: HashMap::new(),
            }
        );

        // Even if a non-empty domain arrives alongside count=0, it must not be recorded.
        note_adblock_blocked(tab, 0, "ignored.example");
        assert_eq!(
            tab_adblock_stats(tab),
            TabAdblockStats {
                blocked_count: 0,
                last_domain: None,
                blocked_domains: HashMap::new(),
            }
        );

        reset_tab_adblock_stats(tab);
    }

    #[test]
    fn adopt_with_sub_profile_tracks_and_preserves_partition_across_reopen() {
        let profile = "adopt-subprofile-profile";
        let lines = recording_engine(profile);
        let token = "subprofile:default:qa-popup:a1b2c3d4".to_string();

        assert!(adopt_with_sub_profile(
            profile,
            "popup-tab-1",
            7,
            Some(42),
            Some(token.clone()),
        ));
        assert_eq!(tab_sub_profile("popup-tab-1"), Some(token.clone()));
        assert_eq!(tab_session_sequence("popup-tab-1"), Some(42));

        // Legacy `adopt` delegates with `None`.
        assert!(adopt(profile, "popup-tab-plain", 8, Some(43)));
        assert_eq!(tab_sub_profile("popup-tab-plain"), None);

        // Crash restart `reopen` preserves the adopted popup's sub-profile partition token.
        let open_id = TABS
            .lock()
            .get("popup-tab-1")
            .map(|entry| entry.open_id)
            .expect("adopted tab entry");
        let rect = PhysicalRect {
            x: 10,
            y: 20,
            width: 800,
            height: 600,
        };
        let orphan = Orphan {
            tab: "popup-tab-1".into(),
            url: "https://oauth.example.com/login".into(),
            rect,
            visible: true,
            open_id,
            sub_profile: tab_sub_profile("popup-tab-1"),
        };
        reopen(profile, &orphan, || Ok(())).expect("reopen adopted popup");
        assert_eq!(tab_sub_profile("popup-tab-1"), Some(token.clone()));
        assert_eq!(
            lines.lock().last().unwrap(),
            &EngineCommand::Open {
                tab: "popup-tab-1".into(),
                rect: rect.into(),
                visible: true,
                url: "https://oauth.example.com/login".into(),
                sub_profile: Some(token),
            }
            .to_line()
        );

        fake::remove(profile);
    }

    #[test]
    fn end_if_idle_clears_engine_features_and_wakes_feature_waiters() {
        let profile = "idle-clear-features-profile";
        let tab = "idle-clear-features-tab";
        let child = Command::new("sort")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("stand-in process starts");
        let process = EngineProcess::spawn_detached(child).expect("watch stand-in process");
        let input = EngineInput::spawn(std::io::sink(), profile, process.pid())
            .expect("stand-in input writer");
        ENGINES.lock().insert(
            profile.to_string(),
            Engine {
                process: process.clone(),
                input,
                parent: HEADLESS_PARENT,
                sink: Arc::new(|_: &str, _: Event| {}),
                relaunch: None,
            },
        );
        insert_tab(tab, Tab::new(profile));
        ENGINE_FEATURES.lock().insert(
            profile.to_string(),
            HashSet::from([ferryx_browser_engine_protocol::FEATURE_SUB_PROFILES.to_string()]),
        );

        // While a tab is still open, `end_if_idle` keeps both the engine and its features.
        end_if_idle(profile);
        assert!(ENGINES.lock().contains_key(profile));
        assert!(ENGINE_FEATURES.lock().contains_key(profile));

        // Once the last tab closes, `end_if_idle` stops the engine and clears `ENGINE_FEATURES`.
        TABS.lock().remove(tab);
        end_if_idle(profile);
        assert!(!ENGINES.lock().contains_key(profile));
        assert!(
            !ENGINE_FEATURES.lock().contains_key(profile),
            "end_if_idle must clear stale ENGINE_FEATURES for the stopped profile"
        );
        let _ = EXITING.lock().remove(profile);
        process.wait();

        // Also verify `wait_for_profile_feature` wakes promptly (well below wait_budget) when
        // `end_if_idle` stops an engine that has not announced features yet.
        let wake_profile = "idle-wake-features-profile";
        let wake_child = Command::new("sort")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("wake stand-in process starts");
        let wake_process =
            EngineProcess::spawn_detached(wake_child).expect("watch wake stand-in process");
        let wake_input = EngineInput::spawn(std::io::sink(), wake_profile, wake_process.pid())
            .expect("wake stand-in input writer");
        ENGINES.lock().insert(
            wake_profile.to_string(),
            Engine {
                process: wake_process.clone(),
                input: wake_input,
                parent: HEADLESS_PARENT,
                sink: Arc::new(|_: &str, _: Event| {}),
                relaunch: None,
            },
        );
        ENGINE_FEATURES.lock().remove(wake_profile);

        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            wait_for_profile_feature(
                wake_profile,
                ferryx_browser_engine_protocol::FEATURE_SUB_PROFILES,
                Duration::from_secs(5),
            )
        });
        std::thread::sleep(Duration::from_millis(20));
        end_if_idle(wake_profile);
        let supported = waiter.join().expect("waiter thread joins");
        assert!(!supported);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "wait_for_profile_feature should wake promptly on idle shutdown"
        );
        let _ = EXITING.lock().remove(wake_profile);
        wake_process.wait();
    }
}
