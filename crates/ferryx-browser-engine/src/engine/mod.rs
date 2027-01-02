//! The engine: one CEF browser process serving every tab of one Ferryx browser profile.
//!
//! Ferryx drives it over stdin and stdout with the line protocol in
//! `ferryx-browser-engine-protocol`. Each tab is a Chrome-style browser rendered without
//! Chromium's native toolbar (`ChromeToolbarType::NONE`) in a frameless window the platform
//! module keeps over the tab's pane, while Ferryx draws the unified top bar. Windows the browser
//! opens on its own (a new tab, a sign-in popup) are reported to Ferryx, which makes a tab for
//! them and adopts them.
//! A hidden `chrome://extensions` browser, never a tab, manages extensions (`extensions.rs`).

use cef::*;
use ferryx_browser_engine_protocol::{ClosedReason, Command, Event, KeyChord, Rect as PaneRect};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, Write};

mod adblock;
mod challenges;
mod extensions;
mod import_cookies;
mod permissions;
mod platform;
mod system;
mod vault;

#[cfg(target_os = "linux")]
mod linux_sandbox;
mod osr;

#[cfg(target_os = "windows")]
mod file_drop;

#[cfg(target_os = "macos")]
pub mod mac_app;

#[cfg(target_os = "macos")]
pub type Library = library_loader::LibraryLoader;
#[cfg(not(target_os = "macos"))]
pub struct Library;

pub fn load_cef() -> Library {
    #[cfg(target_os = "macos")]
    let library = {
        let loader = library_loader::LibraryLoader::new(&std::env::current_exe().unwrap(), false);
        assert!(loader.load());
        loader
    };
    #[cfg(not(target_os = "macos"))]
    let library = Library;
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    #[cfg(target_os = "macos")]
    mac_app::setup_application();
    library
}

/// Runs a CEF subprocess, or the browser process until Ferryx closes stdin.
pub fn run(main_args: &MainArgs, cmd_line: &CommandLine, sandbox_info: *mut u8) {
    let is_browser_process = cmd_line.has_switch(Some(&CefString::from("type"))) != 1;
    let code = execute_process(Some(main_args), None, sandbox_info);
    if !is_browser_process {
        assert!(code >= 0, "cannot execute non-browser process");
        return;
    }
    assert_eq!(code, -1, "cannot execute browser process");

    let mut app = EngineApp::new();
    // Without a cache path the default profile keeps cookies in memory only, so logins would not
    // survive a restart; with none set at all (a private profile) everything stays in memory.
    let cache_dir = std::env::var("FERRYX_CEF_CACHE").ok();
    if let Some(dir) = cache_dir.as_deref() {
        // Chrome's own session (the windows open when it last stopped) is not Ferryx's tab
        // list; left in place, a crash or kill brings those windows back as extra tabs.
        let sessions = std::path::Path::new(dir).join("Default").join("Sessions");
        if let Err(error) = std::fs::remove_dir_all(&sessions)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "ferryx-engine: could not clear {}: {error}",
                sessions.display()
            );
        }
    }
    let cache = cache_dir
        .map(|dir| CefString::from(dir.as_str()))
        .unwrap_or_default();
    // Linux installs live in the user's data dir, where the setuid sandbox cannot exist: the
    // namespace sandbox is used, and only a kernel without user namespaces runs unsandboxed.
    #[cfg(target_os = "linux")]
    let sandboxed = cfg!(feature = "sandbox") && linux_sandbox::sandbox_usable();
    #[cfg(not(target_os = "linux"))]
    let sandboxed = cfg!(feature = "sandbox");
    // Off screen (`--ferryx-osr`): a native Wayland Ferryx window, or a headless engine with no
    // Ferryx window at all (any OS), paints its tabs into shared memory.
    let windowless = osr::configure(cmd_line);
    #[cfg(target_os = "macos")]
    let (main_bundle_path, framework_dir_path) = {
        let has_main = cmd_line.has_switch(Some(&CefString::from("main-bundle-path"))) == 1;
        let has_framework = cmd_line.has_switch(Some(&CefString::from("framework-dir-path"))) == 1;
        let resolved = std::env::current_exe()
            .ok()
            .and_then(|exe| macos_bundle_paths(&exe));
        let main = if !has_main {
            resolved
                .as_ref()
                .and_then(|(bundle, _)| bundle.to_str())
                .map(CefString::from)
                .unwrap_or_default()
        } else {
            CefString::default()
        };
        let framework = if !has_framework {
            resolved
                .as_ref()
                .and_then(|(_, fw)| fw.to_str())
                .map(CefString::from)
                .unwrap_or_default()
        } else {
            CefString::default()
        };
        (main, framework)
    };
    #[cfg(not(target_os = "macos"))]
    let (main_bundle_path, framework_dir_path) = (CefString::default(), CefString::default());
    let settings = Settings {
        framework_dir_path,
        main_bundle_path,
        windowless_rendering_enabled: windowless as _,
        no_sandbox: (!sandboxed) as _,
        persist_session_cookies: 1,
        root_cache_path: cache.clone(),
        cache_path: cache,
        ..Default::default()
    };
    assert_eq!(
        initialize(
            Some(main_args),
            Some(&settings),
            Some(&mut app),
            sandbox_info
        ),
        1
    );
    #[cfg(target_os = "macos")]
    let _delegate = mac_app::setup_delegate();
    run_message_loop();
    shutdown();
}

/// Which pane a browser window belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Key {
    Tab(String),
    /// Opened by the browser itself and not yet adopted by Ferryx.
    Popup(u32),
    /// DevTools: an ordinary window of its own.
    Free,
    /// The hidden extensions page (`extensions.rs`): never a tab, never shown to Ferryx.
    Manager,
}

/// What draws a pane's page.
#[derive(Clone)]
enum Surface {
    /// A Chrome-style Views browser in a window of its own (X11, Windows, macOS).
    View(BrowserView),
    /// A windowless browser painting off screen (`osr.rs`: native Wayland, or headless).
    Offscreen(Browser),
}

impl Surface {
    fn browser(&self) -> Option<Browser> {
        match self {
            Self::View(view) => view.browser(),
            Self::Offscreen(browser) => Some(browser.clone()),
        }
    }

    fn view(&self) -> Option<&BrowserView> {
        match self {
            Self::View(view) => Some(view),
            Self::Offscreen(_) => None,
        }
    }

    fn is(&self, browser: &mut Browser) -> bool {
        match self {
            Self::View(view) => same(view, browser),
            Self::Offscreen(own) => own.is_same(Some(browser)) != 0,
        }
    }
}

struct Pane {
    surface: Surface,
    window: Option<Window>,
    rect: PaneRect,
    visible: bool,
    url: String,
    title: String,
    loading: Option<(bool, bool, bool)>,
    /// Keeps the tab's DevTools message observer registered (dropping it unregisters).
    devtools: Option<Registration>,
    /// How the page asked for a popup to open (`popup_disposition`); None for tabs.
    disposition: Option<String>,
    /// The Ferryx tab whose page opened this popup; None for tabs and Chrome-UI windows.
    opener: Option<String>,
    /// Optional ephemeral sub-profile partition token (`subprofile:<parent>:<slug>`), backed by
    /// an isolated in-memory [`RequestContext`] cookie jar.
    sub_profile: Option<String>,
}

impl Pane {
    fn new(view: BrowserView, rect: PaneRect, visible: bool) -> Self {
        Self::with_surface(Surface::View(view), rect, visible)
    }

    fn with_surface(surface: Surface, rect: PaneRect, visible: bool) -> Self {
        Self {
            surface,
            window: None,
            rect,
            visible,
            url: String::new(),
            title: String::new(),
            loading: None,
            devtools: None,
            disposition: None,
            opener: None,
            sub_profile: None,
        }
    }
}

/// O(1) index from CEF's immutable `browser.identifier()` to its [`Key`], avoiding O(T) linear
/// scans with CEF C FFI `is_same()` crossings on hot callbacks.
#[derive(Default)]
struct BrowserKeyIndex {
    by_id: HashMap<i32, Key>,
}

impl BrowserKeyIndex {
    fn get(&self, id: i32) -> Option<Key> {
        (id > 0).then(|| self.by_id.get(&id).cloned()).flatten()
    }

    fn insert(&mut self, id: i32, key: Key) {
        if id > 0 {
            self.by_id.insert(id, key);
        }
    }

    fn remove_id(&mut self, id: i32) -> Option<Key> {
        (id > 0).then(|| self.by_id.remove(&id)).flatten()
    }

    fn remove_key(&mut self, target: &Key) {
        self.by_id.retain(|_, value| value != target);
    }

    fn clear(&mut self) {
        self.by_id.clear();
    }
}

thread_local! {
    static TABS: RefCell<HashMap<String, Pane>> = RefCell::new(HashMap::new());
    static POPUPS: RefCell<HashMap<u32, Pane>> = RefCell::new(HashMap::new());
    /// O(1) `browser.identifier() -> Key` cache kept in sync across insert/adopt/close/quit.
    static BROWSER_KEYS: RefCell<BrowserKeyIndex> = RefCell::new(BrowserKeyIndex::default());
    /// DevTools windows: ordinary windows Ferryx does not track.
    static DEVTOOLS: RefCell<Vec<BrowserView>> = const { RefCell::new(Vec::new()) };
    /// Browsers Chrome's UI created that have no address yet: moved once they have one.
    static STRAYS: RefCell<Vec<Browser>> = const { RefCell::new(Vec::new()) };
    static NEXT_POPUP: Cell<u32> = const { Cell::new(1) };
    static LIVE_BROWSERS: Cell<usize> = const { Cell::new(0) };
    static QUITTING: Cell<bool> = const { Cell::new(false) };
    /// DevTools calls in flight: message id to the Ferryx tab that asked.
    static DEVTOOLS_CALLS: RefCell<HashMap<u32, String>> = RefCell::new(HashMap::new());
    /// Tabs whose `focus` command waits for their window to become active (see `focus_tab`).
    static PENDING_FOCUS: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
    /// Tabs whose `focus` command arrived while their window was hidden (a Ferryx modal or
    /// drag masks it): focusing then would activate and order the window in front of that
    /// modal, so the focus waits for the next `show`.
    static FOCUS_ON_SHOW: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
    /// The `accelerators` command's chords: a tab window hands them to Ferryx, not the page.
    static ACCELERATORS: RefCell<HashSet<KeyChord>> = RefCell::new(HashSet::new());
    /// Popups `on_before_popup` let through, in order, with how the page asked for them and
    /// the tab that asked; the next popup view created takes the front one.
    static PENDING_POPUPS: RefCell<VecDeque<PendingPopup>> = const { RefCell::new(VecDeque::new()) };
    /// The last `appearance` command: the page background new browsers are created with.
    static BACKGROUND: Cell<Option<u32>> = const { Cell::new(None) };
    /// The last `appearance` color scheme variant, applied to newly created sub-profile contexts.
    static COLOR_VARIANT: Cell<Option<ColorVariant>> = const { Cell::new(None) };
    /// Isolated in-memory `RequestContext`s keyed by sub-profile partition token.
    static SUB_PROFILE_CONTEXTS: RefCell<HashMap<String, RequestContext>> =
        RefCell::new(HashMap::new());
}

/// Registers a browser identifier's mapping (used by `osr.rs` and adblock tab tracking).
fn register_browser_key(id: i32, key: Key) {
    if let Key::Tab(tab) = key {
        adblock::register_tab(id, &tab);
    }
}

/// Returns (or creates) an isolated in-memory [`RequestContext`] for `partition` so tabs in the
/// same ephemeral sub-profile share an in-memory cookie jar isolated from the parent profile.
fn sub_profile_request_context(partition: &str) -> Option<RequestContext> {
    if partition.is_empty() {
        return None;
    }
    if let Some(existing) = SUB_PROFILE_CONTEXTS.with_borrow(|contexts| contexts.get(partition).cloned())
    {
        return Some(existing);
    }
    let settings = RequestContextSettings {
        cache_path: CefString::default(),
        persist_session_cookies: 0,
        ..Default::default()
    };
    let context = request_context_create_context(Some(&settings), None)?;
    if let Some(variant) = COLOR_VARIANT.get() {
        context.set_chrome_color_scheme(variant, 0);
    }
    SUB_PROFILE_CONTEXTS
        .with_borrow_mut(|contexts| contexts.insert(partition.to_string(), context.clone()));
    Some(context)
}

/// Drops a sub-profile's in-memory [`RequestContext`] once no open tab or popup references it.
fn release_unused_sub_profile(partition: &str) {
    let still_used = TABS.with_borrow(|tabs| {
        tabs.values()
            .any(|pane| pane.sub_profile.as_deref() == Some(partition))
    }) || POPUPS.with_borrow(|popups| {
        popups
            .values()
            .any(|pane| pane.sub_profile.as_deref() == Some(partition))
    }) || PENDING_POPUPS.with_borrow(|pending| {
        pending
            .iter()
            .any(|(_, _, _, sp)| sp.as_deref() == Some(partition))
    });
    if !still_used {
        SUB_PROFILE_CONTEXTS.with_borrow_mut(|contexts| contexts.remove(partition));
    }
}

/// A popup `on_before_popup` let through: its id, disposition token, opener tab, and inherited
/// sub-profile partition token (so closing the opener never evicts the popup's context).
type PendingPopup = (i32, Option<&'static str>, Option<String>, Option<String>);

/// The cursor handle `DisplayHandler::on_cursor_change` gets; the bindings name it on Windows
/// and Linux only.
#[cfg(target_os = "macos")]
type CursorHandle = *mut u8;

/// What happens to a popup a page asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupDecision {
    /// Opened, and reported to Ferryx with how the page asked for it.
    Allow(Option<&'static str>),
    /// No user gesture: a page cannot open windows on its own.
    Cancel,
}

/// A popup opens only from a user gesture; a gestured one is never cancelled, since sign-in
/// popups need their `window.opener`.
fn popup_decision(disposition: WindowOpenDisposition, user_gesture: bool) -> PopupDecision {
    if user_gesture {
        PopupDecision::Allow(popup_disposition(disposition))
    } else {
        PopupDecision::Cancel
    }
}

/// The protocol token of a window disposition (`Event::Popup.disposition`).
fn popup_disposition(disposition: WindowOpenDisposition) -> Option<&'static str> {
    Some(match disposition {
        WindowOpenDisposition::NEW_FOREGROUND_TAB => "new_foreground_tab",
        WindowOpenDisposition::NEW_BACKGROUND_TAB => "new_background_tab",
        WindowOpenDisposition::NEW_POPUP => "new_popup",
        WindowOpenDisposition::NEW_WINDOW => "new_window",
        WindowOpenDisposition::CURRENT_TAB => "current_tab",
        WindowOpenDisposition::SINGLETON_TAB => "singleton_tab",
        WindowOpenDisposition::OFF_THE_RECORD => "off_the_record",
        _ => return None,
    })
}

/// An opaque ARGB color from a CSS `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(..)` or `rgba(..)`
/// value; alpha is dropped, since a see-through page background shows nothing useful.
fn parse_css_color(value: &str) -> Option<u32> {
    let value = value.trim();
    let rgb = if let Some(hex) = value.strip_prefix('#') {
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        match hex.len() {
            3 => {
                let digit = |i: usize| u32::from_str_radix(&hex[i..=i], 16).ok().map(|d| d * 17);
                (digit(0)? << 16) | (digit(1)? << 8) | digit(2)?
            }
            6 | 8 => u32::from_str_radix(&hex[..6], 16).ok()?,
            _ => return None,
        }
    } else {
        let inner = value
            .strip_prefix("rgba(")
            .or_else(|| value.strip_prefix("rgb("))?
            .strip_suffix(')')?;
        let channels: Vec<u32> = inner
            .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
            .filter(|part| !part.is_empty())
            .take(3)
            .map(|part| {
                part.parse::<f32>()
                    .ok()
                    .filter(|v| (0.0..=255.0).contains(v))
                    .map(|v| v.round() as u32)
            })
            .collect::<Option<_>>()?;
        let [r, g, b] = channels[..] else { return None };
        (r << 16) | (g << 8) | b
    };
    Some(0xFF00_0000 | rgb)
}

/// Browser settings for a new engine browser: the page background of the last `appearance`.
fn browser_settings() -> BrowserSettings {
    BrowserSettings {
        background_color: BACKGROUND.get().unwrap_or_default(),
        ..Default::default()
    }
}

/// Follows Ferryx's theme: Chrome's color mode (which pages see as `prefers-color-scheme`) for
/// the shared request context, and the page background of every open and future browser.
fn appearance(dark: bool, system: bool, background: Option<&str>) {
    let color = background.and_then(|value| {
        let color = parse_css_color(value);
        if color.is_none() {
            eprintln!("ferryx-engine: appearance: {value:?} is not a color this engine reads; the background stays");
        }
        color
    });
    let variant = if system {
        ColorVariant::SYSTEM
    } else if dark {
        ColorVariant::DARK
    } else {
        ColorVariant::LIGHT
    };
    COLOR_VARIANT.set(Some(variant));
    match request_context_get_global_context() {
        Some(context) => {
            // 0 (transparent) keeps Chrome's default color in that mode.
            context.set_chrome_color_scheme(variant, 0);
        }
        None => eprintln!("ferryx-engine: appearance: no request context to set the color mode on"),
    }
    SUB_PROFILE_CONTEXTS.with_borrow(|contexts| {
        for context in contexts.values() {
            context.set_chrome_color_scheme(variant, 0);
        }
    });
    let Some(color) = color else { return };
    BACKGROUND.set(Some(color));
    let views: Vec<BrowserView> = TABS
        .with_borrow(|tabs| {
            tabs.values()
                .filter_map(|pane| pane.surface.view().cloned())
                .collect::<Vec<_>>()
        })
        .into_iter()
        .chain(POPUPS.with_borrow(|popups| {
            popups
                .values()
                .filter_map(|pane| pane.surface.view().cloned())
                .collect::<Vec<_>>()
        }))
        .collect();
    for view in views {
        View::from(&view).set_background_color(color);
    }
}

/// Opens the tab's DevTools (or brings its open DevTools forward); the window arrives through
/// `on_popup_browser_view_created` as a DevTools view.
fn show_devtools(tab: &str) {
    match browser_of(tab).and_then(|browser| browser.host()) {
        Some(host) => host.show_dev_tools(None, None, None, None),
        None => eprintln!("ferryx-engine: showdevtools {tab}: the tab has no browser"),
    }
}

fn emit(event: Event) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", event.to_line());
    let _ = out.flush();
}

fn same(view: &BrowserView, browser: &mut Browser) -> bool {
    if view
        .browser()
        .is_some_and(|candidate| candidate.is_same(Some(browser)) != 0)
    {
        return true;
    }
    // In on_after_created a view's browser() can still be unset; matching on the view itself
    // keeps an engine window from being taken for a stray and rehomed again (an endless loop).
    browser_view_get_for_browser(Some(browser))
        .is_some_and(|other| View::from(view).is_same(Some(&mut View::from(&other))) != 0)
}

fn register_browser_key(id: i32, key: Key) {
    BROWSER_KEYS.with_borrow_mut(|keys| keys.insert(id, key));
}

fn unregister_browser_key(id: i32) {
    BROWSER_KEYS.with_borrow_mut(|keys| {
        keys.remove_id(id);
    });
}

fn unregister_key(target: &Key) {
    BROWSER_KEYS.with_borrow_mut(|keys| keys.remove_key(target));
}

fn clear_browser_keys() {
    BROWSER_KEYS.with_borrow_mut(BrowserKeyIndex::clear);
}

fn key_of_scan(browser: &mut Browser) -> Option<Key> {
    let tab = TABS.with_borrow(|tabs| {
        tabs.iter()
            .find(|(_, pane)| pane.surface.is(browser))
            .map(|(tab, _)| tab.clone())
    });
    if let Some(tab) = tab {
        return Some(Key::Tab(tab));
    }
    if extensions::is_manager(browser) {
        return Some(Key::Manager);
    }
    POPUPS
        .with_borrow(|popups| {
            popups
                .iter()
                .find(|(_, pane)| pane.surface.is(browser))
                .map(|(id, _)| Key::Popup(*id))
        })
        .or_else(|| {
            DEVTOOLS.with_borrow(|views| {
                views
                    .iter()
                    .any(|view| same(view, browser))
                    .then_some(Key::Free)
            })
        })
}

fn key_of(browser: &mut Browser) -> Option<Key> {
    let id = browser.identifier();
    if let Some(key) = BROWSER_KEYS.with_borrow(|keys| keys.get(id)) {
        return Some(key);
    }
    let key = key_of_scan(browser);
    if let Some(ref resolved) = key {
        register_browser_key(id, resolved.clone());
    }
    key
}

/// Reports a window to Ferryx as one the browser opened on its own; Ferryx gives it a tab.
/// `disposition` is how the page asked for it, `opener` the tab that asked, and `sub_profile`
/// the opener's isolated cookie partition token when opened from a sub-profile tab.
fn hold_popup(
    view: BrowserView,
    url: &str,
    disposition: Option<&str>,
    opener: Option<String>,
    sub_profile: Option<String>,
) {
    let id = NEXT_POPUP.get();
    NEXT_POPUP.set(id + 1);
    let mut pane = Pane::new(view.clone(), PaneRect::default(), false);
    pane.url = url.to_string();
    pane.disposition = disposition.map(str::to_string);
    pane.opener = opener;
    pane.sub_profile = sub_profile;
    POPUPS.with_borrow_mut(|popups| popups.insert(id, pane));
    let mut window_delegate = EngineWindowDelegate::new(RefCell::new(Some(view)), Key::Popup(id));
    window_create_top_level(Some(&mut window_delegate));
}

/// Returns true when `url` is Chromium's own profile-picker or account/profile management UI.
/// Ferryx manages browser profiles at the app level, so Chromium's built-in profile chrome
/// must never be opened, navigated to, or adopted as a tab.
pub(crate) fn is_blocked_chrome_profile_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("chrome://settings/") {
        let subpath = rest.trim_start_matches('/');
        return subpath.starts_with("manageprofile")
            || subpath.starts_with("people")
            || subpath.starts_with("sync")
            || subpath.starts_with("googleservices")
            || subpath.starts_with("account")
            || subpath.starts_with("signout");
    }
    lower.starts_with("chrome://profile-picker")
        || lower.starts_with("chrome://profile-customization")
        || lower.starts_with("chrome://profile-internals")
        || lower.starts_with("chrome://chrome-signin")
        || lower.starts_with("chrome://sign-in")
        || lower.starts_with("chrome://signin-dice-web-intercept")
        || lower.starts_with("chrome://signin-email-confirmation")
        || lower.starts_with("chrome://signin-reauth")
        || lower.starts_with("chrome://signin-error")
        || lower.starts_with("chrome://signout-confirmation")
        || lower.starts_with("chrome://sync-confirmation")
        || lower.starts_with("chrome://history-sync-optin")
        || lower.starts_with("chrome://batch-upload")
        || lower.starts_with("chrome://managed-user-profile-notice")
        || lower.starts_with("chrome://enterprise-profile-welcome")
        || lower.starts_with("chrome://intro")
        || lower.starts_with("chrome://welcome")
        || lower.starts_with("chrome://whats-new")
}

/// Chrome's own UI (a new tab after an extension install, "Open link in new tab", the menu)
/// creates browsers in Chrome windows of their own, outside every pane. The page moves into a
/// browser of the engine's, which Ferryx adopts as a tab, and the Chrome window closes.
fn rehome(browser: &mut Browser, url: &str) {
    if let Some(host) = browser.host() {
        host.close_browser(1);
    }
    if is_blocked_chrome_profile_url(url) {
        return;
    }
    let mut client = EngineClient::new();
    let mut delegate = EngineBrowserViewDelegate::new(RuntimeStyle::CHROME);
    if let Some(view) = browser_view_create(
        Some(&mut client),
        Some(&CefString::from(url)),
        Some(&browser_settings()),
        None,
        None,
        Some(&mut delegate),
    ) {
        hold_popup(view, url, None, None, None);
    }
}

fn with_pane<T>(key: &Key, f: impl FnOnce(&mut Pane) -> T) -> Option<T> {
    match key {
        Key::Tab(tab) => TABS.with_borrow_mut(|tabs| tabs.get_mut(tab).map(f)),
        Key::Popup(id) => POPUPS.with_borrow_mut(|popups| popups.get_mut(id).map(f)),
        Key::Free | Key::Manager => None,
    }
}

fn place(pane: &Pane) {
    if let Some(window) = pane.window.as_ref() {
        platform::place(window, pane.rect, pane.visible);
    }
}

fn browser_of(tab: &str) -> Option<Browser> {
    TABS.with_borrow(|tabs| tabs.get(tab).and_then(|pane| pane.surface.browser()))
}

fn open(tab: String, rect: PaneRect, visible: bool, url: &str, sub_profile: Option<String>) {
    if TABS.with_borrow(|tabs| tabs.contains_key(&tab)) {
        return;
    }
    if is_blocked_chrome_profile_url(url) {
        emit(Event::Closed {
            tab,
            reason: ClosedReason::CreateFailed,
        });
        return;
    }
    if osr::enabled() {
        osr::open(tab, rect, visible, url, sub_profile);
        return;
    }
    let mut request_context = sub_profile
        .as_deref()
        .and_then(sub_profile_request_context);
    let mut client = EngineClient::new();
    let mut delegate = EngineBrowserViewDelegate::new(RuntimeStyle::CHROME);
    let Some(view) = browser_view_create(
        Some(&mut client),
        Some(&CefString::from(url)),
        Some(&browser_settings()),
        None,
        request_context.as_mut(),
        Some(&mut delegate),
    ) else {
        if let Some(sp) = sub_profile.as_deref() {
            release_unused_sub_profile(sp);
        }
        emit(Event::Closed {
            tab,
            reason: ClosedReason::CreateFailed,
        });
        return;
    };
    let mut pane = Pane::new(view.clone(), rect, visible);
    pane.sub_profile = sub_profile;
    TABS.with_borrow_mut(|tabs| tabs.insert(tab.clone(), pane));
    let mut window_delegate = EngineWindowDelegate::new(RefCell::new(Some(view)), Key::Tab(tab));
    window_create_top_level(Some(&mut window_delegate));
}

fn adopt(tab: String, popup: u32) {
    let Some(mut pane) = POPUPS.with_borrow_mut(|popups| popups.remove(&popup)) else {
        emit(Event::Closed {
            tab,
            reason: ClosedReason::CreateFailed,
        });
        return;
    };
    if pane.sub_profile.is_none()
        && let Some(opener_tab) = pane.opener.as_deref()
    {
        pane.sub_profile = TABS.with_borrow(|tabs| {
            tabs.get(opener_tab)
                .and_then(|opener| opener.sub_profile.clone())
        });
    }
    let (url, title, loading) = (pane.url.clone(), pane.title.clone(), pane.loading);
    let loading_url = (!url.is_empty()).then(|| url.clone());
    let browser_id = pane.surface.browser().map(|b| b.identifier());
    if let Some(id) = browser_id {
        register_browser_key(id, Key::Tab(tab.clone()));
    } else {
        unregister_key(&Key::Popup(popup));
    }
    TABS.with_borrow_mut(|tabs| tabs.insert(tab.clone(), pane));
    if let Some(id) = browser_id {
        adblock::register_tab(id, &tab);
        adblock::update_tab_url(id, &url, false);
    }
    osr::adopt_pane(&tab);
    // What the page reported before Ferryx had a tab for it.
    if !url.is_empty() {
        emit(Event::Address {
            tab: tab.clone(),
            url,
        });
    }
    if !title.is_empty() {
        emit(Event::Title {
            tab: tab.clone(),
            title,
        });
    }
    if let Some((loading, can_go_back, can_go_forward)) = loading {
        emit(Event::Loading {
            tab,
            loading,
            can_go_back,
            can_go_forward,
            url: loading_url,
        });
    }
}

fn close(tab: &str) {
    // Ferryx closed the tab: requests it held are denied (dropped) and their prompts go.
    permissions::forget_tab(tab);
    challenges::forget_tab(tab);
    adblock::forget_tab(tab);
    osr::forget_tab(tab);
    PENDING_FOCUS.with_borrow_mut(|pending| pending.remove(tab));
    FOCUS_ON_SHOW.with_borrow_mut(|pending| pending.remove(tab));
    if let Some(pane) = TABS.with_borrow_mut(|tabs| tabs.remove(tab)) {
        if let Some(sp) = pane.sub_profile.as_deref() {
            release_unused_sub_profile(sp);
        }
        if let Some(browser) = pane.surface.browser() {
            let id = browser.identifier();
            unregister_browser_key(id);
            adblock::forget_browser(id);
            if let Some(host) = browser.host() {
                host.close_browser(1);
            }
        } else {
            unregister_key(&Key::Tab(tab.to_owned()));
        }
    }
}

/// A CDP method name: `Domain.method`, ASCII letters only around one or more dots.
fn is_cdp_method(method: &str) -> bool {
    !method.is_empty()
        && method.contains('.')
        && method
            .split('.')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn devtools_failure(tab: String, id: u32, message: &str) {
    let escaped: String = message
        .chars()
        .filter(|c| !matches!(c, '"' | '\\') && !c.is_control())
        .collect();
    emit(Event::Devtools {
        tab,
        id,
        ok: false,
        result: format!("{{\"message\":\"{escaped}\"}}"),
    });
}

/// Runs one CDP call on the tab's browser through CEF's in-process DevTools message API; the
/// answer arrives in [`EngineDevtoolsObserver`]. No DevTools port is opened. `session` routes
/// the call to a flattened child session (an out-of-process iframe the tab auto-attached).
fn devtools(tab: String, id: u32, session: Option<&str>, method: &str, params: &str) {
    let session_ok = session.is_none_or(ferryx_browser_engine_protocol::is_cdp_session_id);
    if !session_ok
        || !is_cdp_method(method)
        || !params.trim_start().starts_with('{')
        || i32::try_from(id).is_err()
    {
        devtools_failure(tab, id, "malformed devtools call");
        return;
    }
    let Some(host) = browser_of(&tab).and_then(|browser| browser.host()) else {
        devtools_failure(tab, id, "the tab has no browser");
        return;
    };
    with_pane(&Key::Tab(tab.clone()), |pane| {
        if pane.devtools.is_none() {
            let mut observer = EngineDevtoolsObserver::new();
            pane.devtools = host.add_dev_tools_message_observer(Some(&mut observer));
        }
    });
    DEVTOOLS_CALLS.with_borrow_mut(|calls| calls.insert(id, tab.clone()));
    let message = match session {
        Some(session) => {
            format!(
                "{{\"id\":{id},\"sessionId\":\"{session}\",\"method\":\"{method}\",\"params\":{params}}}"
            )
        }
        None => format!("{{\"id\":{id},\"method\":\"{method}\",\"params\":{params}}}"),
    };
    if host.send_dev_tools_message(Some(message.as_bytes())) == 0 {
        DEVTOOLS_CALLS.with_borrow_mut(|calls| calls.remove(&id));
        devtools_failure(tab, id, "the browser refused the devtools call");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ForwardedDevtoolsEvent {
    session: Option<String>,
    method: String,
    params: String,
}

const MAX_CDP_JSON_DEPTH: usize = 128;

fn skip_json_ws(bytes: &[u8], pos: &mut usize) {
    while let Some(&b) = bytes.get(*pos) {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            *pos += 1;
        } else {
            break;
        }
    }
}

/// Scans a JSON string token starting at `bytes[*pos] == b'"'`, returning whether it contained
/// any backslash escape sequence.
fn skip_json_string(bytes: &[u8], pos: &mut usize) -> Option<bool> {
    if bytes.get(*pos) != Some(&b'"') {
        return None;
    }
    *pos += 1;
    let mut has_escape = false;
    while *pos < bytes.len() {
        match bytes[*pos] {
            b'"' => {
                *pos += 1;
                return Some(has_escape);
            }
            b'\\' => {
                has_escape = true;
                *pos += 1;
                if *pos >= bytes.len() {
                    return None;
                }
                *pos += 1;
            }
            0x00..=0x1F => return None,
            _ => *pos += 1,
        }
    }
    None
}

fn decode_json_string<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<std::borrow::Cow<'a, str>> {
    let start = *pos;
    let has_escape = skip_json_string(bytes, pos)?;
    let raw = &bytes[start..*pos];
    if !has_escape {
        std::str::from_utf8(&raw[1..raw.len() - 1])
            .ok()
            .map(std::borrow::Cow::Borrowed)
    } else {
        serde_json::from_slice::<String>(raw)
            .ok()
            .map(std::borrow::Cow::Owned)
    }
}

fn skip_json_number(bytes: &[u8], pos: &mut usize) -> Option<()> {
    if bytes.get(*pos) == Some(&b'-') {
        *pos += 1;
    }
    match bytes.get(*pos) {
        Some(&b'0') => *pos += 1,
        Some(b'1'..=b'9') => {
            *pos += 1;
            while matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
                *pos += 1;
            }
        }
        _ => return None,
    }
    if bytes.get(*pos) == Some(&b'.') {
        *pos += 1;
        if !matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
            return None;
        }
        while matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
            *pos += 1;
        }
    }
    if matches!(bytes.get(*pos), Some(b'e' | b'E')) {
        *pos += 1;
        if matches!(bytes.get(*pos), Some(b'+' | b'-')) {
            *pos += 1;
        }
        if !matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
            return None;
        }
        while matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
            *pos += 1;
        }
    }
    Some(())
}

fn skip_json_value(bytes: &[u8], pos: &mut usize, depth: usize) -> Option<()> {
    if depth > MAX_CDP_JSON_DEPTH {
        return None;
    }
    skip_json_ws(bytes, pos);
    match bytes.get(*pos)? {
        b'"' => {
            skip_json_string(bytes, pos)?;
            Some(())
        }
        b'{' => {
            *pos += 1;
            skip_json_ws(bytes, pos);
            if bytes.get(*pos) == Some(&b'}') {
                *pos += 1;
                return Some(());
            }
            loop {
                skip_json_string(bytes, pos)?;
                skip_json_ws(bytes, pos);
                if bytes.get(*pos) != Some(&b':') {
                    return None;
                }
                *pos += 1;
                skip_json_value(bytes, pos, depth + 1)?;
                skip_json_ws(bytes, pos);
                match bytes.get(*pos) {
                    Some(&b',') => {
                        *pos += 1;
                        skip_json_ws(bytes, pos);
                    }
                    Some(&b'}') => {
                        *pos += 1;
                        return Some(());
                    }
                    _ => return None,
                }
            }
        }
        b'[' => {
            *pos += 1;
            skip_json_ws(bytes, pos);
            if bytes.get(*pos) == Some(&b']') {
                *pos += 1;
                return Some(());
            }
            loop {
                skip_json_value(bytes, pos, depth + 1)?;
                skip_json_ws(bytes, pos);
                match bytes.get(*pos) {
                    Some(&b',') => {
                        *pos += 1;
                        skip_json_ws(bytes, pos);
                    }
                    Some(&b']') => {
                        *pos += 1;
                        return Some(());
                    }
                    _ => return None,
                }
            }
        }
        b't' if bytes[*pos..].starts_with(b"true") => {
            *pos += 4;
            Some(())
        }
        b'f' if bytes[*pos..].starts_with(b"false") => {
            *pos += 5;
            Some(())
        }
        b'n' if bytes[*pos..].starts_with(b"null") => {
            *pos += 4;
            Some(())
        }
        b'-' | b'0'..=b'9' => skip_json_number(bytes, pos),
        _ => None,
    }
}

/// Extracts a top-level string field `target_key` from a JSON object without building a DOM tree.
fn extract_top_level_string_field<'a>(
    bytes: &'a [u8],
    target_key: &str,
) -> Option<std::borrow::Cow<'a, str>> {
    let mut pos = 0;
    skip_json_ws(bytes, &mut pos);
    if bytes.get(pos) != Some(&b'{') {
        return None;
    }
    pos += 1;
    skip_json_ws(bytes, &mut pos);
    if bytes.get(pos) == Some(&b'}') {
        return None;
    }
    loop {
        let key = decode_json_string(bytes, &mut pos)?;
        skip_json_ws(bytes, &mut pos);
        if bytes.get(pos) != Some(&b':') {
            return None;
        }
        pos += 1;
        skip_json_ws(bytes, &mut pos);
        if key.as_ref() == target_key {
            return if bytes.get(pos) == Some(&b'"') {
                decode_json_string(bytes, &mut pos)
            } else {
                None
            };
        }
        skip_json_value(bytes, &mut pos, 0)?;
        skip_json_ws(bytes, &mut pos);
        match bytes.get(pos) {
            Some(&b',') => {
                pos += 1;
                skip_json_ws(bytes, &mut pos);
            }
            Some(&b'}') => return None,
            _ => return None,
        }
    }
}

/// Zero-DOM envelope parser for raw CDP messages: returns immediately on method results (`"id"`)
/// or unforwarded `"method"` names without allocating a `serde_json::Value` tree, and slices
/// `"params"` verbatim without re-serializing.
fn parse_forwarded_devtools_event(message: &[u8]) -> Option<ForwardedDevtoolsEvent> {
    let mut pos = 0;
    skip_json_ws(message, &mut pos);
    if message.get(pos) != Some(&b'{') {
        return None;
    }
    pos += 1;
    skip_json_ws(message, &mut pos);
    if message.get(pos) == Some(&b'}') {
        return None;
    }

    let mut method: Option<String> = None;
    let mut session_id: Option<String> = None;
    let mut params_range: Option<std::ops::Range<usize>> = None;

    loop {
        let key = decode_json_string(message, &mut pos)?;
        skip_json_ws(message, &mut pos);
        if message.get(pos) != Some(&b':') {
            return None;
        }
        pos += 1;
        skip_json_ws(message, &mut pos);

        match key.as_ref() {
            "id" => return None,
            "method" => {
                if message.get(pos) == Some(&b'"') {
                    let value = decode_json_string(message, &mut pos)?;
                    if !ferryx_browser_engine_protocol::is_forwarded_cdp_event(&value) {
                        return None;
                    }
                    method = Some(value.into_owned());
                } else {
                    skip_json_value(message, &mut pos, 0)?;
                    method = None;
                }
            }
            "sessionId" => {
                if message.get(pos) == Some(&b'"') {
                    let value = decode_json_string(message, &mut pos)?;
                    session_id = Some(value.into_owned());
                } else {
                    skip_json_value(message, &mut pos, 0)?;
                    session_id = None;
                }
            }
            "params" => {
                let start = pos;
                skip_json_value(message, &mut pos, 0)?;
                params_range = Some(start..pos);
            }
            _ => skip_json_value(message, &mut pos, 0)?,
        }

        skip_json_ws(message, &mut pos);
        match message.get(pos) {
            Some(&b',') => {
                pos += 1;
                skip_json_ws(message, &mut pos);
            }
            Some(&b'}') => {
                pos += 1;
                break;
            }
            _ => return None,
        }
    }

    skip_json_ws(message, &mut pos);
    if pos != message.len() {
        return None;
    }

    let method = method?;
    // A binding call is forwarded for the media probe's / element picker's bindings only: the
    // vault's carries a submitted password and must never leave the engine.
    if method == "Runtime.bindingCalled" {
        let params_bytes = params_range.as_ref().map(|r| &message[r.clone()])?;
        let binding_name = extract_top_level_string_field(params_bytes, "name")?;
        if !ferryx_browser_engine_protocol::is_forwarded_binding(&binding_name) {
            return None;
        }
    }

    let session =
        session_id.filter(|session| ferryx_browser_engine_protocol::is_cdp_session_id(session));
    let params = match params_range {
        Some(range) => std::str::from_utf8(&message[range]).ok()?.to_string(),
        None => "{}".to_string(),
    };

    Some(ForwardedDevtoolsEvent {
        session,
        method,
        params,
    })
}

/// Emits a forwarded CDP event for the tab `browser` belongs to. Method results (`id`) and
/// events outside `FORWARDED_CDP_EVENTS` are left alone.
fn forward_devtools_event(browser: &mut Browser, message: &[u8]) {
    let Some(forwarded) = parse_forwarded_devtools_event(message) else {
        return;
    };
    let Some(Key::Tab(tab)) = key_of(browser) else {
        return;
    };
    emit(Event::DevtoolsEvent {
        tab,
        session: forwarded.session,
        method: forwarded.method,
        params: forwarded.params,
    });
}

fn execute(command: Command) {
    match command {
        Command::Open {
            tab,
            rect,
            visible,
            url,
            sub_profile,
        } => open(tab, rect, visible, &url, sub_profile),
        Command::Adopt { tab, popup } => adopt(tab, popup),
        Command::Bounds { tab, rect } => {
            with_pane(&Key::Tab(tab.clone()), |pane| {
                pane.rect = rect;
                place(pane);
            });
            osr::set_bounds(&tab, rect);
        }
        Command::Show { tab } => {
            with_pane(&Key::Tab(tab.clone()), |pane| {
                pane.visible = true;
                place(pane);
            });
            osr::set_visible(&tab, true);
            if let Some(address) = FOCUS_ON_SHOW.with_borrow_mut(|pending| pending.remove(&tab)) {
                execute(Command::Focus { tab, address });
            }
        }
        Command::Hide { tab } => {
            with_pane(&Key::Tab(tab.clone()), |pane| {
                pane.visible = false;
                place(pane);
            });
            osr::set_visible(&tab, false);
        }
        Command::Raise => TABS.with_borrow(|tabs| {
            for pane in tabs.values().filter(|pane| pane.visible) {
                if let Some(window) = pane.window.as_ref() {
                    platform::raise(window);
                }
            }
        }),
        Command::Close { tab } => close(&tab),
        Command::Navigate { tab, url } => {
            if is_blocked_chrome_profile_url(&url) {
                return;
            }
            if let Some(frame) = browser_of(&tab).and_then(|browser| browser.main_frame()) {
                frame.load_url(Some(&CefString::from(url.as_str())));
            }
        }
        Command::Back { tab } => {
            if let Some(browser) = browser_of(&tab) {
                browser.go_back();
            }
        }
        Command::Forward { tab } => {
            if let Some(browser) = browser_of(&tab) {
                browser.go_forward();
            }
        }
        Command::Reload { tab, ignore_cache } => {
            if let Some(browser) = browser_of(&tab) {
                if ignore_cache {
                    browser.reload_ignore_cache();
                } else {
                    browser.reload();
                }
            }
        }
        Command::Permission { request, allow } => permissions::answer(request, allow),
        Command::Find {
            tab,
            query,
            forward,
            match_case,
            find_next,
        } => system::find(&tab, &query, forward, match_case, find_next),
        Command::StopFind {
            tab,
            clear_selection,
        } => system::stop_find(&tab, clear_selection),
        Command::Zoom { tab, percent } => system::zoom(&tab, percent),
        Command::Print { tab } => system::print(&tab),
        Command::PrintPdf { tab, path } => system::print_pdf(&tab, &path, None),
        Command::PrintPdfWithOptions { tab, path, options } => {
            system::print_pdf(&tab, &path, Some(&options))
        }
        Command::DownloadPath { download, path } => system::download_path(download, &path),
        Command::DownloadControl { download, action } => system::download_control(download, action),
        Command::FileChosen { request, paths } => system::file_chosen(request, &paths),
        Command::NotificationPermission { tab, state } => {
            system::notification_permission(&tab, state)
        }
        Command::Devtools {
            tab,
            id,
            method,
            params,
        } => devtools(tab, id, None, &method, &params),
        Command::SessionDevtools {
            tab,
            id,
            session,
            method,
            params,
        } => devtools(tab, id, Some(&session), &method, &params),
        Command::ImportCookies { path } => {
            import_cookies::apply(std::path::Path::new(&path));
        }
        Command::Fill { tab, script } => {
            if let Some(browser) = browser_of(&tab) {
                vault::fill(&browser, &script);
            }
        }
        Command::Focus { tab, address } => {
            // An off-screen tab has no address bar of Chrome's (Ferryx draws its own) and no
            // window: the page takes the focus.
            if TABS.with_borrow(|tabs| tabs.get(&tab).is_some_and(osr::is_offscreen)) {
                osr::focus(&tab, true);
                return;
            }
            let window =
                TABS.with_borrow(|tabs| tabs.get(&tab).and_then(|pane| pane.window.clone()));
            let Some(window) = window else {
                eprintln!("ferryx-engine: focus {tab}: the tab has no window yet");
                return;
            };
            let visible = TABS.with_borrow(|tabs| tabs.get(&tab).is_some_and(|pane| pane.visible));
            if !visible {
                eprintln!("ferryx-engine: focus {tab}: the window is hidden; focusing on show");
                FOCUS_ON_SHOW.with_borrow_mut(|pending| pending.insert(tab, address));
                return;
            }
            // When the engine renders without Chromium's own toolbar (`ChromeToolbarType::NONE`),
            // Ferryx owns the unified address bar. Focusing the page falls through below; an
            // address-bar click hack is only used if a native Chrome toolbar actually exists.
            #[cfg(target_os = "linux")]
            if address && let Some((x, y)) = omnibox_point(&tab) {
                let clicked = platform::click_and_select_all(&window, x, y);
                eprintln!(
                    "ferryx-engine: focus {tab} address: clicked the location bar at ({x}, {y}): {clicked}"
                );
                if clicked {
                    return;
                }
            }
            #[cfg(target_os = "windows")]
            if address && let Some((x, y)) = omnibox_point(&tab) {
                platform::focus(&window);
                let clicked = platform::post_click(&window, x, y);
                eprintln!(
                    "ferryx-engine: focus {tab} address: posted a click on the location bar at ({x}, {y}): {clicked}"
                );
                if clicked {
                    return;
                }
            }
            // Moving X focus into the window activates its widget only once Chromium handles the
            // FocusIn, and activation restores the widget's last focused view: a view focused
            // before that (Chrome's address bar) loses focus again. An inactive window gets its
            // view focused from `on_window_activation_changed` instead.
            let active = window.is_active() != 0;
            let native_focus = platform::native_focus(&window);
            eprintln!(
                "ferryx-engine: focus {tab} address={address}: window active {active}, native focus {native_focus:?}"
            );
            match focus_step(active, native_focus) {
                FocusStep::Now => focus_tab(&tab, address),
                FocusStep::AfterActivation => {
                    PENDING_FOCUS.with_borrow_mut(|pending| pending.insert(tab.clone(), address));
                    platform::focus(&window);
                }
                FocusStep::AfterNativeFocus => {
                    // Windows: the window is active but another window (Ferryx's webview) has
                    // the keyboard focus. Win32 focus first; the focus change restores the
                    // widget's stored focused view, so the view is focused from a task after it.
                    platform::focus(&window);
                    let mut task = FocusTab::new(tab.clone(), address);
                    post_task(ThreadId::UI, Some(&mut task));
                }
            }
        }
        Command::Extensions { id, call } => extensions::call(id, call),
        Command::Appearance {
            dark,
            system,
            background,
        } => appearance(dark, system, background.as_deref()),
        Command::ShowDevTools { tab } => show_devtools(&tab),
        Command::AnswerChallenge { request, answer } => challenges::answer(request, answer),
        Command::OsrScale {
            tab,
            scale_permille,
        } => osr::set_scale(&tab, scale_permille),
        Command::OsrRelease {
            tab,
            generation,
            slot,
        } => osr::release(&tab, generation, slot),
        Command::OsrMouse {
            tab,
            action,
            x,
            y,
            button,
            clicks,
            modifiers,
        } => osr::mouse(&tab, action, x, y, button, clicks, modifiers),
        Command::OsrWheel {
            tab,
            x,
            y,
            delta_x,
            delta_y,
            modifiers,
        } => osr::wheel(&tab, x, y, delta_x, delta_y, modifiers),
        Command::OsrKey {
            tab,
            action,
            key_code,
            native_code,
            character,
            modifiers,
        } => osr::key(&tab, action, key_code, native_code, character, modifiers),
        Command::OsrIme { tab, action } => osr::ime(&tab, action),
        Command::OsrFocus { tab, focused } => osr::focus(&tab, focused),
        Command::Accelerators { chords } => {
            ACCELERATORS.set(chords.into_iter().collect());
        }
        Command::OsrContextMenuSelect {
            tab,
            request_id,
            command_id,
        } => osr::select_context_menu(&tab, request_id, command_id),
        Command::AdblockConfig {
            enabled,
            blocked_domains,
            allowed_hosts,
            exception_domains,
        } => adblock::configure(enabled, blocked_domains, allowed_hosts, exception_domains),
    }
}

/// How a `focus` command reaches its tab's view.
#[derive(Debug, PartialEq, Eq)]
enum FocusStep {
    /// The window is active and holds the keyboard focus: focus the view right away.
    Now,
    /// The window is inactive: give it OS focus, then focus the view once it is activated.
    AfterActivation,
    /// The window is active but another window holds the keyboard focus (a Windows child
    /// window stays active while Ferryx's own webview has the focus): give it the focus, then
    /// focus the view.
    AfterNativeFocus,
}

/// `native_focus` is whether the window holds the OS keyboard focus, where that is separate
/// from activation (Windows); `None` where activation carries the focus.
fn focus_step(active: bool, native_focus: Option<bool>) -> FocusStep {
    match (active, native_focus) {
        (false, _) => FocusStep::AfterActivation,
        (true, Some(false)) => FocusStep::AfterNativeFocus,
        (true, _) => FocusStep::Now,
    }
}

/// Focuses Chrome's address bar (`address`, when a native toolbar exists) or the page of a tab
/// whose window is active. With `ChromeToolbarType::NONE`, Ferryx draws the address bar itself,
/// so focusing always lands on the page host without sending stray Ctrl+L chords to the page.
fn focus_tab(tab: &str, address: bool) {
    let Some(host) = browser_of(tab).and_then(|browser| browser.host()) else {
        return;
    };
    let (window, has_chrome_toolbar) = TABS.with_borrow(|tabs| {
        let pane = tabs.get(tab);
        let window = pane.and_then(|p| p.window.clone());
        let has_toolbar = pane
            .and_then(|p| p.surface.view())
            .and_then(|view| view.chrome_toolbar())
            .is_some_and(|toolbar| toolbar.is_visible() != 0 && toolbar.bounds().height > 0);
        (window, has_toolbar)
    });
    let focused_view = || {
        window
            .as_ref()
            .and_then(|window| window.focused_view())
            .map(|view| CefString::from(&view.type_string()).to_string())
    };
    if !address || !has_chrome_toolbar {
        host.set_focus(1);
        eprintln!(
            "ferryx-engine: focus {tab}: focused view now {:?}",
            focused_view()
        );
        return;
    }
    let can = host.can_execute_chrome_command(sys::IDC_FOCUS_LOCATION);
    host.execute_chrome_command(sys::IDC_FOCUS_LOCATION, WindowOpenDisposition::CURRENT_TAB);
    let after_command = focused_view();
    eprintln!(
        "ferryx-engine: focus {tab} address: IDC_FOCUS_LOCATION enabled {can}, focused view now {after_command:?}"
    );
    // The page's BrowserView still focused means the command did not reach the omnibox: press
    // Chrome's own Ctrl+L in the (active) window instead.
    if after_command.as_deref() == Some("BrowserView")
        && let Some(window) = window.as_ref()
    {
        // VKEY_L = 0x4C; EVENTFLAG_CONTROL_DOWN = 1 << 2.
        window.send_key_press(0x4C, 1 << 2);
        eprintln!(
            "ferryx-engine: focus {tab} address: sent Ctrl+L, focused view now {:?}",
            focused_view()
        );
    }
}

/// Where Chrome's location bar is in the tab's window, in pixels: the middle of the toolbar
/// row, past the back, forward and reload buttons (three 36 DIP buttons from an 8 DIP inset)
/// and the site-info chip at the field's start.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn omnibox_point(tab: &str) -> Option<(i32, i32)> {
    let (toolbar, scale) = TABS.with_borrow(|tabs| {
        let pane = tabs.get(tab)?;
        let scale = pane
            .window
            .as_ref()
            .and_then(|window| window.display())
            .map_or(1.0, |display| display.device_scale_factor());
        Some((pane.surface.view()?.chrome_toolbar()?, scale))
    })?;
    let bounds = toolbar.bounds();
    if toolbar.is_visible() == 0 || bounds.height <= 0 {
        return None;
    }
    let x = bounds.x + omnibox_offset(bounds.width)?;
    let y = bounds.y + bounds.height / 2;
    Some((
        (x as f32 * scale).round() as i32,
        (y as f32 * scale).round() as i32,
    ))
}

/// How far into a toolbar of `width` DIP the location field is clicked: 140 DIP past the
/// back, forward and reload buttons (three 36 DIP buttons from an 8 DIP inset), but never past
/// the toolbar's middle, where extension icons start. None when that point would not land
/// clearly inside the field (a narrow pane): a click there would hit a button or the site-info
/// chip, so the caller falls back to the focus command instead.
#[cfg(any(target_os = "linux", target_os = "windows", test))]
fn omnibox_offset(width: i32) -> Option<i32> {
    const BUTTONS_END: i32 = 8 + 3 * 36;
    const INTO_FIELD: i32 = 140;
    // Past the site-info chip at the field's start, with room to spare.
    const MIN_INTO_FIELD: i32 = 60;
    let x = (BUTTONS_END + INTO_FIELD).min(width / 2);
    (x >= BUTTONS_END + MIN_INTO_FIELD).then_some(x)
}

/// Resolves `(main_bundle_path, framework_dir_path)` for a macOS `.app` bundle from its main
/// executable (`<bundle>.app/Contents/MacOS/<exe>`). Walking outward from the executable avoids
/// Chromium's `base::apple::GetAppBundlePath`, which scans from the root and stops at an ancestor
/// directory ending in `.app` (such as `.../com.ferryx.app/browser-engine/...`).
#[cfg(any(target_os = "macos", test))]
fn macos_bundle_paths(exe: &std::path::Path) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name().and_then(|name| name.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|name| name.to_str()) != Some("Contents") {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    if bundle_dir.extension().and_then(|ext| ext.to_str()) != Some("app") {
        return None;
    }
    let framework_dir = contents_dir
        .join("Frameworks")
        .join("Chromium Embedded Framework.framework");
    Some((bundle_dir.to_path_buf(), framework_dir))
}

#[cfg(test)]
mod tests {
    use super::{
        BrowserKeyIndex, FocusStep, ForwardedDevtoolsEvent, Key, PopupDecision, browser_switches,
        focus_step, is_blocked_chrome_profile_url, macos_bundle_paths, omnibox_offset,
        parse_css_color, parse_forwarded_devtools_event, popup_decision,
    };
    use cef::WindowOpenDisposition;
    use std::path::{Path, PathBuf};

    #[test]
    fn browser_key_index_tracks_insert_adopt_remove_and_ignores_non_positive_ids() {
        let mut index = BrowserKeyIndex::default();

        // Non-positive browser identifiers (half-initialized or sentinel) are never cached.
        index.insert(0, Key::Tab("bad-zero".into()));
        index.insert(-7, Key::Tab("bad-neg".into()));
        assert_eq!(index.get(0), None);
        assert_eq!(index.get(-7), None);

        // Popup inserted, then adopted into a tab overwrites the same browser identifier.
        index.insert(42, Key::Popup(9));
        assert_eq!(index.get(42), Some(Key::Popup(9)));
        index.insert(42, Key::Tab("tab-adopted".into()));
        assert_eq!(index.get(42), Some(Key::Tab("tab-adopted".into())));

        // Removing by key evicts even when browser id was not passed.
        index.insert(77, Key::Popup(11));
        index.remove_key(&Key::Popup(11));
        assert_eq!(index.get(77), None);

        // Removing by id and clearing leave no stale entries.
        assert_eq!(index.remove_id(42), Some(Key::Tab("tab-adopted".into())));
        assert_eq!(index.get(42), None);
        index.insert(101, Key::Manager);
        index.insert(102, Key::Free);
        index.clear();
        assert_eq!(index.get(101), None);
        assert_eq!(index.get(102), None);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_browser_key_index_500_tabs_10k_callbacks() {
        let tabs = 500i32;
        let callbacks = 10_000usize;
        let mut index = BrowserKeyIndex::default();
        for id in 1..=tabs {
            index.insert(id, Key::Tab(format!("tab-{id:04}")));
        }

        let t0 = std::time::Instant::now();
        let mut hits = 0usize;
        for step in 0..callbacks {
            let id = ((step as i32) % tabs) + 1;
            if index.get(id).is_some() {
                hits += 1;
            }
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(hits, callbacks);
        println!(
            "10WH_BENCH browser_engine_key_index tabs={tabs} callbacks={callbacks} elapsed_ms={elapsed_ms:.3}"
        );
    }

    #[test]
    fn forwarded_devtools_event_skips_results_and_unforwarded_events() {
        let screenshot = format!(
            r#"{{"id":42,"result":{{"data":"{}"}}}}"#,
            "A".repeat(2 * 1024 * 1024)
        );
        assert_eq!(parse_forwarded_devtools_event(screenshot.as_bytes()), None);
        assert_eq!(
            parse_forwarded_devtools_event(
                br#"{"method":"Network.dataReceived","params":{"dataLength":4096}}"#
            ),
            None
        );
        // An "id" appearing after a forwarded method still marks a method result/call.
        assert_eq!(
            parse_forwarded_devtools_event(
                br#"{"method":"Network.responseReceived","params":{},"id":9}"#
            ),
            None
        );
        assert_eq!(parse_forwarded_devtools_event(b"{}"), None);
    }

    #[test]
    fn forwarded_devtools_event_preserves_session_params_and_blocks_vault_binding() {
        let raw = br#"{"method":"Network.responseReceived","sessionId":"SESSION-1","params":{"requestId":"r1","status":200}}"#;
        assert_eq!(
            parse_forwarded_devtools_event(raw),
            Some(ForwardedDevtoolsEvent {
                session: Some("SESSION-1".to_string()),
                method: "Network.responseReceived".to_string(),
                params: r#"{"requestId":"r1","status":200}"#.to_string(),
            })
        );

        // Missing params defaults to "{}".
        let no_params = br#"{"method":"Target.detachedFromTarget"}"#;
        assert_eq!(
            parse_forwarded_devtools_event(no_params),
            Some(ForwardedDevtoolsEvent {
                session: None,
                method: "Target.detachedFromTarget".to_string(),
                params: "{}".to_string(),
            })
        );

        // Media fallback binding is forwarded; vault binding MUST stay inside the engine.
        let media_binding = format!(
            r#"{{"method":"Runtime.bindingCalled","params":{{"name":"{}","payload":"codec"}}}}"#,
            ferryx_browser_engine_protocol::MEDIA_FALLBACK_BINDING
        );
        assert!(parse_forwarded_devtools_event(media_binding.as_bytes()).is_some());

        let vault_binding = format!(
            r#"{{"method":"Runtime.bindingCalled","params":{{"name":"{}","payload":"secret"}}}}"#,
            ferryx_browser_engine_protocol::VAULT_BINDING_NAME
        );
        assert_eq!(
            parse_forwarded_devtools_event(vault_binding.as_bytes()),
            None
        );
    }

    #[test]
    fn forwarded_devtools_event_rejects_malformed_and_deeply_nested_json() {
        assert_eq!(parse_forwarded_devtools_event(b"not json"), None);
        assert_eq!(
            parse_forwarded_devtools_event(
                br#"{"method":"Network.responseReceived","params":{"a":1}} trailing"#
            ),
            None
        );
        assert_eq!(
            parse_forwarded_devtools_event(
                br#"{"method":"Network.responseReceived","params":{"a":1"#
            ),
            None
        );
        let deep = format!(
            r#"{{"method":"Network.responseReceived","params":{}{}}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        assert_eq!(parse_forwarded_devtools_event(deep.as_bytes()), None);
    }

    #[ignore = "10WH benchmark"]
    #[test]
    fn bench_10wh_forward_devtools_event_zero_dom() {
        use std::hint::black_box;
        use std::time::Instant;

        let unforwarded = format!(
            r#"{{"method":"Network.dataReceived","params":{{"requestId":"r1","chunk":"{}"}}}}"#,
            "x".repeat(1024)
        );
        let forwarded = br#"{"method":"Network.responseReceived","sessionId":"S1","params":{"requestId":"r1","status":200}}"#;
        let screenshot = format!(
            r#"{{"id":7,"result":{{"data":"{}"}}}}"#,
            "A".repeat(2 * 1024 * 1024)
        );

        let rounds = 10;
        let before_start = Instant::now();
        let mut before_forwarded = 0usize;
        for _ in 0..rounds {
            for _ in 0..480 {
                let v: serde_json::Value =
                    serde_json::from_slice(black_box(unforwarded.as_bytes())).unwrap();
                if v.get("id").is_none()
                    && v.get("method")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(ferryx_browser_engine_protocol::is_forwarded_cdp_event)
                {
                    before_forwarded += 1;
                }
            }
            for _ in 0..20 {
                let v: serde_json::Value = serde_json::from_slice(black_box(forwarded)).unwrap();
                if v.get("id").is_none()
                    && v.get("method")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(ferryx_browser_engine_protocol::is_forwarded_cdp_event)
                {
                    let _ = v.get("params").map(serde_json::Value::to_string);
                    before_forwarded += 1;
                }
            }
            for _ in 0..10 {
                let v: serde_json::Value =
                    serde_json::from_slice(black_box(screenshot.as_bytes())).unwrap();
                if v.get("id").is_none() {
                    before_forwarded += 1;
                }
            }
        }
        let before_ms = before_start.elapsed().as_secs_f64() * 1000.0;

        let after_start = Instant::now();
        let mut after_forwarded = 0usize;
        for _ in 0..rounds {
            for _ in 0..480 {
                if parse_forwarded_devtools_event(black_box(unforwarded.as_bytes())).is_some() {
                    after_forwarded += 1;
                }
            }
            for _ in 0..20 {
                if parse_forwarded_devtools_event(black_box(forwarded)).is_some() {
                    after_forwarded += 1;
                }
            }
            for _ in 0..10 {
                if parse_forwarded_devtools_event(black_box(screenshot.as_bytes())).is_some() {
                    after_forwarded += 1;
                }
            }
        }
        let after_ms = after_start.elapsed().as_secs_f64() * 1000.0;
        let speedup = before_ms / after_ms.max(0.0001);
        println!(
            "10WH_BENCH forward_devtools_event before_ms={before_ms:.3} after_ms={after_ms:.3} speedup={speedup:.1}x before_forwarded={before_forwarded} after_forwarded={after_forwarded}"
        );
        assert_eq!(before_forwarded, after_forwarded);
    }

    #[test]
    fn popup_decision_cancels_only_popups_without_a_gesture() {
        let table = [
            (
                WindowOpenDisposition::NEW_FOREGROUND_TAB,
                true,
                PopupDecision::Allow(Some("new_foreground_tab")),
            ),
            (
                WindowOpenDisposition::NEW_BACKGROUND_TAB,
                true,
                PopupDecision::Allow(Some("new_background_tab")),
            ),
            (
                WindowOpenDisposition::NEW_POPUP,
                true,
                PopupDecision::Allow(Some("new_popup")),
            ),
            (
                WindowOpenDisposition::NEW_WINDOW,
                true,
                PopupDecision::Allow(Some("new_window")),
            ),
            (
                WindowOpenDisposition::UNKNOWN,
                true,
                PopupDecision::Allow(None),
            ),
            (
                WindowOpenDisposition::NEW_FOREGROUND_TAB,
                false,
                PopupDecision::Cancel,
            ),
            (
                WindowOpenDisposition::NEW_BACKGROUND_TAB,
                false,
                PopupDecision::Cancel,
            ),
            (
                WindowOpenDisposition::NEW_POPUP,
                false,
                PopupDecision::Cancel,
            ),
            (WindowOpenDisposition::UNKNOWN, false, PopupDecision::Cancel),
        ];
        for (disposition, gesture, expected) in table {
            assert_eq!(
                popup_decision(disposition, gesture),
                expected,
                "{disposition:?} gesture={gesture}"
            );
        }
    }

    #[test]
    fn css_colors_become_opaque_argb() {
        assert_eq!(parse_css_color("#1e1e1e"), Some(0xFF1E_1E1E));
        assert_eq!(parse_css_color(" #FFF "), Some(0xFFFF_FFFF));
        assert_eq!(parse_css_color("#10203040"), Some(0xFF10_2030));
        assert_eq!(parse_css_color("rgb(30, 30, 30)"), Some(0xFF1E_1E1E));
        assert_eq!(parse_css_color("rgba(255 0 0 / 0.5)"), Some(0xFFFF_0000));
        for value in [
            "",
            "#12",
            "#zzzzzz",
            "hsl(0 0% 100%)",
            "0 0% 100%",
            "rgb(300, 0, 0)",
            "rgb(1, 2)",
        ] {
            assert_eq!(parse_css_color(value), None, "{value:?}");
        }
    }

    #[test]
    fn focus_waits_for_the_keyboard_focus_an_active_window_lacks() {
        // An active Windows child window without the keyboard focus (CI-UI and maho-win G16:
        // Mod+L left the focus on Ferryx) takes it before its view is focused.
        assert_eq!(focus_step(true, Some(false)), FocusStep::AfterNativeFocus);
        assert_eq!(focus_step(true, Some(true)), FocusStep::Now);
        assert_eq!(focus_step(true, None), FocusStep::Now);
        assert_eq!(focus_step(false, Some(false)), FocusStep::AfterActivation);
        assert_eq!(focus_step(false, None), FocusStep::AfterActivation);
    }

    #[test]
    fn omnibox_click_lands_in_the_field_or_not_at_all() {
        // A wide toolbar: 140 DIP into the field.
        assert_eq!(omnibox_offset(1200), Some(116 + 140));
        // Narrower: capped at the middle while that is still well inside the field.
        assert_eq!(omnibox_offset(400), Some(200));
        // Too narrow: the point would fall on Reload/Forward/Back or the site-info chip.
        for width in [0, 80, 120, 231, 300, 351] {
            assert_eq!(omnibox_offset(width), None, "width {width}");
        }
        assert_eq!(omnibox_offset(352), Some(176));
    }

    #[test]
    fn remote_debugging_drops_the_switch_that_keeps_the_engine_alive() {
        // With remote debugging, no-startup-window makes Chrome keep the engine running after its
        // last tab closed (CI run 41786025622: every quit hung until Ferryx killed the engine).
        assert!(!browser_switches(true).contains(&"no-startup-window"));
        assert!(browser_switches(false).contains(&"no-startup-window"));
        for remote_debugging in [false, true] {
            let switches = browser_switches(remote_debugging);
            assert!(switches.contains(&"disable-session-crashed-bubble"));
            assert!(switches.contains(&"hide-crash-restore-bubble"));
            assert!(switches.contains(&"no-first-run"));
            assert!(switches.contains(&"no-default-browser-check"));
            assert!(switches.contains(&"disable-sync"));
        }
    }

    #[test]
    fn blocks_chromium_own_profile_management_urls() {
        for blocked in [
            "chrome://profile-picker",
            "chrome://profile-picker/",
            "chrome://profile-customization",
            "chrome://profile-internals",
            "chrome://chrome-signin/?access_point=0",
            "chrome://signin-dice-web-intercept/",
            "chrome://signin-email-confirmation/",
            "chrome://signin-reauth/",
            "chrome://signin-error",
            "chrome://signout-confirmation",
            "chrome://sync-confirmation",
            "chrome://history-sync-optin",
            "chrome://batch-upload",
            "chrome://managed-user-profile-notice",
            "chrome://enterprise-profile-welcome",
            "chrome://settings/manageProfile",
            "chrome://settings/people",
            "chrome://settings//people",
            "chrome://settings/syncSetup",
            "chrome://settings/sync",
            "chrome://settings/googleServices",
            "chrome://settings/account",
            "chrome://settings/signOut",
            "chrome://sign-in",
            "chrome://intro",
            "chrome://welcome",
            "chrome://whats-new",
        ] {
            assert!(is_blocked_chrome_profile_url(blocked), "{blocked}");
        }
        assert!(!is_blocked_chrome_profile_url("chrome://extensions"));
        assert!(!is_blocked_chrome_profile_url(
            "chrome://settings/appearance"
        ));
        assert!(!is_blocked_chrome_profile_url("https://example.com/"));
    }

    #[test]
    fn macos_bundle_paths_ignore_ancestor_dot_app_directories() {
        let exe = Path::new(
            "/Users/indo/Library/Application Support/com.ferryx.app/browser-engine/156.2.0-ferryx.3_fc677214fdee/ferryx_engine.app/Contents/MacOS/ferryx_engine",
        );
        let expected_bundle = PathBuf::from(
            "/Users/indo/Library/Application Support/com.ferryx.app/browser-engine/156.2.0-ferryx.3_fc677214fdee/ferryx_engine.app",
        );
        let expected_framework = expected_bundle
            .join("Contents")
            .join("Frameworks")
            .join("Chromium Embedded Framework.framework");
        assert_eq!(
            macos_bundle_paths(exe),
            Some((expected_bundle, expected_framework))
        );
        assert_eq!(
            macos_bundle_paths(Path::new("/usr/local/bin/ferryx_engine")),
            None
        );
        let direct_bundle = PathBuf::from("/Users/indo/Library/Application Support/com.ferryx.app");
        assert_eq!(
            macos_bundle_paths(
                &direct_bundle
                    .join("Contents")
                    .join("MacOS")
                    .join("ferryx_engine")
            ),
            Some((
                direct_bundle.clone(),
                direct_bundle
                    .join("Contents")
                    .join("Frameworks")
                    .join("Chromium Embedded Framework.framework")
            ))
        );
    }
}

/// Ferryx closed stdin (it quit or dropped this engine): close every browser, then quit.
fn quit() {
    QUITTING.set(true);
    osr::cancel_all_context_menus();
    adblock::clear_all();
    SUB_PROFILE_CONTEXTS.with_borrow_mut(HashMap::clear);
    let browsers: Vec<Browser> = TABS
        .with_borrow_mut(|tabs| {
            tabs.drain()
                .filter_map(|(_, pane)| pane.surface.browser())
                .collect::<Vec<_>>()
        })
        .into_iter()
        .chain(POPUPS.with_borrow_mut(|popups| {
            popups
                .drain()
                .filter_map(|(_, pane)| pane.surface.browser())
                .collect::<Vec<_>>()
        }))
        .chain(extensions::take_view().and_then(|view| view.browser()))
        .collect();
    clear_browser_keys();
    for browser in browsers {
        if let Some(host) = browser.host() {
            host.close_browser(1);
        }
    }
    if LIVE_BROWSERS.get() == 0 {
        quit_message_loop();
    }
}

fn read_commands() {
    // Announced before any command is read, so Ferryx knows what this build runs before it sends
    // a session call or relies on forwarded events.
    emit(Event::Features {
        names: ferryx_browser_engine_protocol::ENGINE_FEATURES
            .iter()
            .map(|name| name.to_string())
            .collect(),
    });
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if let Some(command) = Command::parse(&line) {
            let mut task = RunCommand::new(RefCell::new(Some(command)));
            post_task(ThreadId::UI, Some(&mut task));
        }
    }
    let mut task = Quit::new();
    post_task(ThreadId::UI, Some(&mut task));
}

wrap_task! {
    struct FocusTab {
        tab: String,
        address: bool,
    }

    impl Task {
        fn execute(&self) {
            focus_tab(&self.tab, self.address);
        }
    }
}

wrap_task! {
    struct RunCommand {
        command: RefCell<Option<Command>>,
    }

    impl Task {
        fn execute(&self) {
            if let Some(command) = self.command.borrow_mut().take() {
                execute(command);
            }
        }
    }
}

wrap_task! {
    struct Quit;

    impl Task {
        fn execute(&self) {
            quit();
        }
    }
}

/// The Chromium switch that keys macOS cookie and password encryption to a fixed password
/// instead of the login keychain (see `on_before_command_line_processing`).
#[cfg(target_os = "macos")]
const MAC_MOCK_KEYCHAIN_SWITCH: &str = "use-mock-keychain";

/// Switches the browser process gets. `no-startup-window` is left out when remote debugging is
/// on (a debug build's FERRYX_ENGINE_EXTRA_ARGS): together they make Chrome hold a keep-alive
/// that only a DevTools `Browser.close` releases, and CEF's quit waits for every keep-alive, so
/// the engine outlived its last tab. CEF never runs Chrome's startup browser creator, so no
/// startup window opens either way.
///
/// Profiles are managed by Ferryx at the app level, so Chromium's own first-run wizard,
/// default-browser prompt, and Google Account Sync stay disabled.
fn browser_switches(remote_debugging: bool) -> &'static [&'static str] {
    if remote_debugging {
        &[
            "disable-session-crashed-bubble",
            "hide-crash-restore-bubble",
            "no-first-run",
            "no-default-browser-check",
            "disable-sync",
        ]
    } else {
        &[
            "no-startup-window",
            "disable-session-crashed-bubble",
            "hide-crash-restore-bubble",
            "no-first-run",
            "no-default-browser-check",
            "disable-sync",
        ]
    }
}

wrap_app! {
    struct EngineApp;

    impl App {
        fn on_before_command_line_processing(
            &self,
            process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            // Ferryx owns the tab list and restores it itself: Chrome reopening its last session
            // (after a crash or kill) would add stray windows on top of Ferryx's tabs.
            let browser_process = process_type.is_none_or(|kind| kind.to_string().is_empty());
            if let (true, Some(command_line)) = (browser_process, command_line) {
                let remote_debugging = ["remote-debugging-port", "remote-debugging-pipe"]
                    .iter()
                    .any(|name| command_line.has_switch(Some(&CefString::from(*name))) == 1);
                for switch in browser_switches(remote_debugging) {
                    command_line.append_switch(Some(&CefString::from(*switch)));
                }
                // macOS: Chromium keys its cookie and password encryption to a login-keychain
                // item ("Chromium Safe Storage"). The engine is a helper Ferryx re-signs with
                // every build, so macOS asks for the keychain password on every engine start,
                // and a denied or dismissed prompt leaves Chromium without encryption: it then
                // writes no cookie to disk at all, so no login survives a restart (T18: the
                // "qa" profile's Cookies table stayed empty). The mock keychain gives every
                // start the same fixed key with no keychain access, the way Chromium's
                // `basic` password store does on Linux; the profile directory's own file
                // permissions protect the data.
                #[cfg(target_os = "macos")]
                command_line.append_switch(Some(&CefString::from(MAC_MOCK_KEYCHAIN_SWITCH)));
                // Linux: the pane windows are reparented into Ferryx's X window, so Chromium
                // must use X11 (XWayland in a Wayland session), never its Wayland backend.
                #[cfg(target_os = "linux")]
                if command_line.has_switch(Some(&CefString::from("ferryx-parent-xid"))) == 1 {
                    command_line.append_switch_with_value(
                        Some(&CefString::from("ozone-platform")),
                        Some(&CefString::from("x11")),
                    );
                } else if command_line.has_switch(Some(&CefString::from(osr::SWITCH))) == 1 {
                    // Off screen nothing is shown by Chromium itself. X11 (XWayland) keeps the
                    // system clipboard, menus' screen and DevTools windows working; without an
                    // X server the headless platform still paints the tabs.
                    command_line.append_switch_with_value(
                        Some(&CefString::from("ozone-platform")),
                        Some(&CefString::from(osr::ozone_platform())),
                    );
                }
            }
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(EngineBrowserProcessHandler::new())
        }
    }
}

wrap_browser_process_handler! {
    struct EngineBrowserProcessHandler;

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            ACCELERATORS.set(initial_accelerators());
            if let Ok(dir) = std::env::var("FERRYX_CEF_CACHE") {
                import_cookies::apply_pending(std::path::Path::new(&dir));
            }
            std::thread::spawn(read_commands);
        }

        fn default_client(&self) -> Option<Client> {
            // Used for the browsers Chrome's own UI creates; `on_after_created` moves them.
            Some(EngineClient::new())
        }
    }
}

wrap_window_delegate! {
    struct EngineWindowDelegate {
        view: RefCell<Option<BrowserView>>,
        key: Key,
    }

    impl ViewDelegate {
        fn preferred_size(&self, _view: Option<&mut View>) -> Size {
            Size { width: 800, height: 600 }
        }
    }

    impl PanelDelegate {}

    impl WindowDelegate {
        fn on_window_created(&self, window: Option<&mut Window>) {
            let view = self.view.borrow();
            let (Some(window), Some(view)) = (window, view.as_ref()) else {
                return;
            };
            // Ferryx renders the unified top bar (navigation, address/title, vault, extensions,
            // ask agent, drag handle) above the page viewport, so the CEF window carries only the
            // page view without Chromium's native toolbar or profile chrome.
            let layout = window.set_to_box_layout(Some(&BoxLayoutSettings { horizontal: 0, ..Default::default() }));
            let mut page = View::from(view);
            window.add_child_view(Some(&mut page));
            if let Some(layout) = layout {
                layout.set_flex_for_view(Some(&mut page), 1);
            }
            window.layout();

            match &self.key {
                Key::Free => window.show(),
                // Hidden: it is shown only while Chrome's remove dialog is open.
                Key::Manager => extensions::window_created(window),
                key => {
                    platform::embed(window);
                    #[cfg(target_os = "windows")]
                    file_drop::install(window);
                    let handle = platform::handle(window);
                    let stored = with_pane(key, |pane| {
                        pane.window = Some(window.clone());
                        place(pane);
                        (pane.disposition.clone(), pane.opener.clone())
                    });
                    match key {
                        Key::Tab(tab) if stored.is_some() => emit(Event::Created { tab: tab.clone(), handle }),
                        Key::Popup(popup) => emit(Event::Popup {
                            popup: *popup,
                            handle,
                            url: view
                                .browser()
                                .and_then(|browser| browser.main_frame())
                                .map(|frame| CefString::from(&frame.url()).to_string())
                                .unwrap_or_default(),
                            disposition: stored.as_ref().and_then(|(disposition, _)| disposition.clone()),
                            opener: stored.and_then(|(_, opener)| opener),
                        }),
                        _ => {}
                    }
                }
            }
        }

        fn on_window_destroyed(&self, _window: Option<&mut Window>) {
            self.view.borrow_mut().take();
        }

        fn on_window_activation_changed(&self, _window: Option<&mut Window>, active: ::std::os::raw::c_int) {
            let Key::Tab(tab) = &self.key else { return };
            if active == 0 {
                return;
            }
            if let Some(address) = PENDING_FOCUS.with_borrow_mut(|pending| pending.remove(tab)) {
                eprintln!("ferryx-engine: focus {tab} address={address}: window activated");
                // Activation restores the widget's stored focused view after this callback
                // returns, so the view is focused from a task that runs once that is done.
                let mut task = FocusTab::new(tab.clone(), address);
                post_task(ThreadId::UI, Some(&mut task));
            }
        }

        fn is_frameless(&self, _window: Option<&mut Window>) -> ::std::os::raw::c_int {
            !matches!(self.key, Key::Free | Key::Manager) as _
        }

        fn can_close(&self, _window: Option<&mut Window>) -> ::std::os::raw::c_int {
            match self.view.borrow().as_ref().and_then(|view| view.browser()).and_then(|browser| browser.host()) {
                Some(host) => host.try_close_browser(),
                None => 1,
            }
        }

        fn window_runtime_style(&self) -> RuntimeStyle {
            RuntimeStyle::CHROME
        }
    }
}

wrap_browser_view_delegate! {
    struct EngineBrowserViewDelegate {
        runtime_style: RuntimeStyle,
    }

    impl ViewDelegate {}

    impl BrowserViewDelegate {
        fn chrome_toolbar_type(&self, _browser_view: Option<&mut BrowserView>) -> ChromeToolbarType {
            ChromeToolbarType::NONE
        }

        fn delegate_for_popup_browser_view(
            &self,
            _browser_view: Option<&mut BrowserView>,
            _settings: Option<&BrowserSettings>,
            _client: Option<&mut Client>,
            is_devtools: ::std::os::raw::c_int,
        ) -> Option<BrowserViewDelegate> {
            if is_devtools != 0 {
                return None;
            }
            Some(EngineBrowserViewDelegate::new(self.runtime_style))
        }

        fn on_popup_browser_view_created(
            &self,
            _browser_view: Option<&mut BrowserView>,
            popup_browser_view: Option<&mut BrowserView>,
            is_devtools: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let Some(view) = popup_browser_view.cloned() else {
                return 0;
            };
            if is_devtools != 0 {
                DEVTOOLS.with_borrow_mut(|views| views.push(view.clone()));
                let mut window_delegate = EngineWindowDelegate::new(RefCell::new(Some(view)), Key::Free);
                window_create_top_level(Some(&mut window_delegate));
            } else {
                let (disposition, opener, sub_profile) = PENDING_POPUPS
                    .with_borrow_mut(VecDeque::pop_front)
                    .map(|(_, disposition, opener, sub_profile)| (disposition, opener, sub_profile))
                    .unwrap_or_default();
                hold_popup(view, "", disposition, opener, sub_profile);
            }
            1
        }

        fn browser_runtime_style(&self) -> RuntimeStyle {
            self.runtime_style
        }
    }
}

wrap_client! {
    struct EngineClient;

    impl Client {
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(EngineDisplayHandler::new())
        }

        fn focus_handler(&self) -> Option<FocusHandler> {
            Some(EngineFocusHandler::new())
        }

        fn keyboard_handler(&self) -> Option<KeyboardHandler> {
            Some(EngineKeyboardHandler::new())
        }

        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(EngineLifeSpanHandler::new())
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(EngineLoadHandler::new())
        }

        fn permission_handler(&self) -> Option<PermissionHandler> {
            Some(permissions::EnginePermissionHandler::new())
        }

        fn request_handler(&self) -> Option<RequestHandler> {
            Some(adblock::AdblockRequestHandler::new(
                challenges::EngineRequestHandler::new(),
            ))
        }

        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(system::EngineDownloadHandler::new())
        }

        fn find_handler(&self) -> Option<FindHandler> {
            Some(system::EngineFindHandler::new())
        }

        fn dialog_handler(&self) -> Option<DialogHandler> {
            Some(system::EngineDialogHandler::new())
        }

        fn render_handler(&self) -> Option<RenderHandler> {
            if osr::enabled() {
                return Some(osr::OsrRenderHandler::new());
            }
            None
        }

        fn context_menu_handler(&self) -> Option<ContextMenuHandler> {
            if osr::enabled() {
                return Some(osr::OsrContextMenuHandler::new());
            }
            None
        }
    }
}

/// The chords Ferryx started the engine with (`--ferryx-accelerators`); later changes arrive as
/// [`Command::Accelerators`].
fn initial_accelerators() -> HashSet<KeyChord> {
    let Some(command_line) = command_line_get_global() else {
        return HashSet::new();
    };
    let name = CefString::from(ferryx_browser_engine_protocol::ACCELERATORS_SWITCH);
    let value = CefString::from(&command_line.switch_value(Some(&name))).to_string();
    value
        .split(',')
        .filter(|token| !token.is_empty())
        .filter_map(KeyChord::parse)
        .collect()
}

/// Whether a key event of `browser` is one of Ferryx's [`Command::Accelerators`]: if so it is
/// handed to Ferryx as [`Event::Accelerator`] and never reaches the page or Chrome's own
/// shortcuts. Only key-down events of a windowed tab count; an off-screen tab's keys come from
/// Ferryx, which already handled its shortcuts before forwarding the rest.
fn take_accelerator(browser: Option<&mut Browser>, event: Option<&KeyEvent>) -> bool {
    let (Some(browser), Some(event)) = (browser, event) else {
        return false;
    };
    if event.type_ != KeyEventType::RAWKEYDOWN {
        return false;
    }
    let chord = KeyChord::new(event.windows_key_code, event.modifiers);
    if !ACCELERATORS.with_borrow(|chords| chords.contains(&chord)) {
        return false;
    }
    let Some(Key::Tab(tab)) = key_of(browser) else {
        return false;
    };
    if TABS.with_borrow(|tabs| tabs.get(&tab).is_none_or(osr::is_offscreen)) {
        return false;
    }
    emit(Event::Accelerator { tab, chord });
    true
}

wrap_focus_handler! {
    struct EngineFocusHandler;

    impl FocusHandler {
        fn on_got_focus(&self, browser: Option<&mut Browser>) {
            let Some(browser) = browser else { return };
            if let Some(Key::Tab(tab)) = key_of(browser) {
                emit(Event::Focused { tab });
            }
        }
    }
}

wrap_keyboard_handler! {
    struct EngineKeyboardHandler;

    impl KeyboardHandler {
        #[cfg(target_os = "linux")]
        fn on_pre_key_event(
            &self,
            browser: Option<&mut Browser>,
            event: Option<&KeyEvent>,
            _os_event: Option<&mut sys::XEvent>,
            _is_keyboard_shortcut: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            take_accelerator(browser, event) as _
        }

        #[cfg(target_os = "windows")]
        fn on_pre_key_event(
            &self,
            browser: Option<&mut Browser>,
            event: Option<&KeyEvent>,
            _os_event: Option<&mut sys::MSG>,
            _is_keyboard_shortcut: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            take_accelerator(browser, event) as _
        }

        #[cfg(target_os = "macos")]
        fn on_pre_key_event(
            &self,
            browser: Option<&mut Browser>,
            event: Option<&KeyEvent>,
            _os_event: *mut u8,
            _is_keyboard_shortcut: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            take_accelerator(browser, event) as _
        }
    }
}

wrap_display_handler! {
    struct EngineDisplayHandler;

    impl DisplayHandler {
        fn on_address_change(&self, browser: Option<&mut Browser>, frame: Option<&mut Frame>, url: Option<&CefString>) {
            let (Some(browser), Some(frame)) = (browser, frame) else { return };
            if frame.is_main() == 0 {
                return;
            }
            let url = url.map(CefString::to_string).unwrap_or_default();
            let key = key_of(browser);
            let stray = STRAYS.with_borrow_mut(|strays| {
                let before = strays.len();
                strays.retain(|candidate| candidate.is_same(Some(browser)) == 0);
                strays.len() != before
            });
            // Only now is an engine view's browser known for certain: a browser still without a
            // pane here is one Chrome's own UI opened.
            if stray && key.is_none() {
                rehome(browser, &url);
                return;
            }
            let Some(key) = key else { return };
            with_pane(&key, |pane| pane.url = url.clone());
            if let Key::Tab(tab) = key {
                adblock::register_tab(browser.identifier(), &tab);
                adblock::update_tab_url(browser.identifier(), &url, false);
                emit(Event::Address { tab, url });
            }
        }

        fn on_title_change(&self, browser: Option<&mut Browser>, title: Option<&CefString>) {
            let Some(browser) = browser else { return };
            let title = title.map(CefString::to_string).unwrap_or_default();
            let Some(key) = key_of(browser) else { return };
            with_pane(&key, |pane| pane.title = title.clone());
            if let Key::Tab(tab) = key {
                emit(Event::Title { tab, title });
            }
        }

        fn on_cursor_change(
            &self,
            browser: Option<&mut Browser>,
            _cursor: CursorHandle,
            type_: CursorType,
            _custom_cursor_info: Option<&CursorInfo>,
        ) -> ::std::os::raw::c_int {
            browser.is_some_and(|browser| osr::cursor_changed(browser, type_)) as _
        }

        fn on_media_access_change(
            &self,
            browser: Option<&mut Browser>,
            has_video_access: ::std::os::raw::c_int,
            has_audio_access: ::std::os::raw::c_int,
        ) {
            let Some(browser) = browser else { return };
            if let Some(Key::Tab(tab)) = key_of(browser) {
                emit(Event::MediaAccess { tab, video: has_video_access != 0, audio: has_audio_access != 0 });
            }
        }

        fn on_console_message(
            &self,
            browser: Option<&mut Browser>,
            _level: LogSeverity,
            message: Option<&CefString>,
            _source: Option<&CefString>,
            _line: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            // The Notification shim's messages are protocol traffic, not page console output.
            system::on_console_message(browser, message) as _
        }
    }
}

wrap_load_handler! {
    struct EngineLoadHandler;

    impl LoadHandler {
        fn on_load_start(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _transition_type: TransitionType,
        ) {
            let (Some(browser), Some(frame)) = (browser, frame) else { return };
            if frame.is_main() != 0 {
                let url = CefString::from(&frame.url()).to_string();
                if let Some(Key::Tab(tab)) = key_of(browser) {
                    adblock::register_tab(browser.identifier(), &tab);
                    adblock::update_tab_url(browser.identifier(), &url, true);
                }
            }
            challenges::on_load_start(browser, frame);
            system::on_load_start(Some(browser), Some(frame));
        }

        fn on_loading_state_change(
            &self,
            browser: Option<&mut Browser>,
            is_loading: ::std::os::raw::c_int,
            can_go_back: ::std::os::raw::c_int,
            can_go_forward: ::std::os::raw::c_int,
        ) {
            let Some(browser) = browser else { return };
            let state = (is_loading != 0, can_go_back != 0, can_go_forward != 0);
            let Some(key) = key_of(browser) else { return };
            if key == Key::Manager {
                extensions::on_loading_state_change(browser, state.0);
                return;
            }
            with_pane(&key, |pane| pane.loading = Some(state));
            if let Key::Tab(tab) = key {
                // The main frame's URL lets Ferryx tell which page this load state belongs to.
                let url = browser
                    .main_frame()
                    .map(|frame| CefString::from(&frame.url()).to_string())
                    .filter(|url| !url.is_empty());
                emit(Event::Loading { tab, loading: state.0, can_go_back: state.1, can_go_forward: state.2, url });
            }
        }
    }
}

wrap_life_span_handler! {
    struct EngineLifeSpanHandler;

    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            popup_id: ::std::os::raw::c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
            _popup_features: Option<&PopupFeatures>,
            window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if target_url
                .map(CefString::to_string)
                .as_deref()
                .is_some_and(is_blocked_chrome_profile_url)
            {
                return 1;
            }
            match popup_decision(target_disposition, user_gesture != 0) {
                PopupDecision::Cancel => {
                    let url = target_url.map(CefString::to_string).unwrap_or_default();
                    eprintln!("ferryx-engine: blocked a popup without a user gesture: {url}");
                    1
                }
                PopupDecision::Allow(disposition) => {
                    let mut settings = settings;
                    if let (Some(settings), Some(color)) = (&mut settings, BACKGROUND.get()) {
                        settings.background_color = color;
                    }
                    // A windowless tab's popups paint off screen too.
                    if osr::enabled() {
                        osr::prepare_popup(window_info, settings);
                    }
                    // Ferryx caps popups per opener tab and propagates the opener's sub-profile
                    // partition token so closing the opener never evicts the popup's context.
                    let (opener, sub_profile) = match browser.and_then(key_of) {
                        Some(Key::Tab(tab)) => {
                            let sp = TABS.with_borrow(|tabs| {
                                tabs.get(&tab).and_then(|pane| pane.sub_profile.clone())
                            });
                            (Some(tab), sp)
                        }
                        Some(Key::Popup(id)) => {
                            let sp = POPUPS.with_borrow(|popups| {
                                popups.get(&id).and_then(|pane| pane.sub_profile.clone())
                            });
                            (None, sp)
                        }
                        _ => (None, None),
                    };
                    PENDING_POPUPS.with_borrow_mut(|pending| {
                        pending.push_back((popup_id, disposition, opener, sub_profile))
                    });
                    0
                }
            }
        }

        fn on_before_popup_aborted(&self, _browser: Option<&mut Browser>, popup_id: ::std::os::raw::c_int) {
            let aborted_sub_profiles: Vec<String> = PENDING_POPUPS.with_borrow_mut(|pending| {
                let mut removed = Vec::new();
                pending.retain(|(id, _, _, sp)| {
                    if *id == popup_id {
                        if let Some(token) = sp {
                            removed.push(token.clone());
                        }
                        false
                    } else {
                        true
                    }
                });
                removed
            });
            for sp in aborted_sub_profiles {
                release_unused_sub_profile(&sp);
            }
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            LIVE_BROWSERS.set(LIVE_BROWSERS.get() + 1);
            let Some(browser) = browser else { return };
            // The hidden extensions page is no site: no password hooks, never a stray.
            if extensions::is_manager(browser) {
                return;
            }
            vault::attach(browser);
            if let Some(key) = key_of(browser) {
                if let Key::Tab(tab) = key {
                    adblock::register_tab(browser.identifier(), &tab);
                }
                return;
            }
            // Off screen, a page's popup arrives here (no Views delegate sees it), and Chrome's
            // own UI makes no browsers that would need rehoming.
            if osr::enabled() {
                if !osr::is_creating()
                    && let Some((_, disposition, opener, sub_profile)) = PENDING_POPUPS.with_borrow_mut(VecDeque::pop_front)
                {
                    osr::hold_popup(browser, disposition, opener, sub_profile);
                }
                return;
            }
            // An engine view's own browser can arrive here before the view knows it, so the
            // decision waits for the first address (on_address_change).
            STRAYS.with_borrow_mut(|strays| strays.push(browser.clone()));
        }

        fn on_before_close(&self, browser: Option<&mut Browser>) {
            LIVE_BROWSERS.set(LIVE_BROWSERS.get().saturating_sub(1));
            if let Some(browser) = browser {
                osr::forget(browser);
                challenges::forget_browser(browser);
                adblock::forget_browser(browser.identifier());
                vault::detach(browser);
                STRAYS.with_borrow_mut(|strays| strays.retain(|candidate| candidate.is_same(Some(browser)) == 0));
                DEVTOOLS.with_borrow_mut(|views| views.retain(|view| !same(view, browser)));
                let key = key_of(browser);
                unregister_browser_key(browser.identifier());
                match key {
                    Some(Key::Tab(tab)) => {
                        let removed_sp = TABS
                            .with_borrow_mut(|tabs| tabs.remove(&tab))
                            .and_then(|pane| pane.sub_profile);
                        if let Some(sp) = removed_sp.as_deref() {
                            release_unused_sub_profile(sp);
                        }
                        permissions::forget_tab(&tab);
                        challenges::forget_tab(&tab);
                        system::forget_tab(&tab);
                        adblock::forget_tab(&tab);
                        emit(Event::Closed { tab, reason: ClosedReason::Page });
                    }
                    Some(Key::Popup(id)) => {
                        let removed_sp = POPUPS
                            .with_borrow_mut(|popups| popups.remove(&id))
                            .and_then(|pane| pane.sub_profile);
                        if let Some(sp) = removed_sp.as_deref() {
                            release_unused_sub_profile(sp);
                        }
                    }
                    Some(Key::Manager) => extensions::on_closed(),
                    _ => {}
                }
            }
            if QUITTING.get() && LIVE_BROWSERS.get() == 0 {
                quit_message_loop();
            }
        }
    }
}

wrap_dev_tools_message_observer! {
    struct EngineDevtoolsObserver;

    impl DevToolsMessageObserver {
        /// Forwards the CDP events Ferryx reads (`FORWARDED_CDP_EVENTS`) with the session they
        /// came from; CEF's parsed `on_dev_tools_event` drops the session id, so the raw message
        /// is read here. Returns 0 so CEF still parses the message for the result callback.
        fn on_dev_tools_message(
            &self,
            browser: Option<&mut Browser>,
            message: Option<&[u8]>,
        ) -> ::std::os::raw::c_int {
            if let (Some(browser), Some(message)) = (browser, message) {
                forward_devtools_event(browser, message);
            }
            0
        }

        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: ::std::os::raw::c_int,
            success: ::std::os::raw::c_int,
            result: Option<&[u8]>,
        ) {
            let Ok(id) = u32::try_from(message_id) else { return };
            // Only answers to calls Ferryx made are reported; DevTools windows use their own ids.
            let Some(tab) = DEVTOOLS_CALLS.with_borrow_mut(|calls| calls.remove(&id)) else { return };
            let result = result.map(|bytes| String::from_utf8_lossy(bytes).into_owned()).unwrap_or_else(|| "{}".into());
            emit(Event::Devtools { tab, id, ok: success != 0, result });
        }
    }
}
