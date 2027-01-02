//! Line protocol between Ferryx and its Chromium (CEF) engine process.
//!
//! One engine process serves every tab of one browser profile, so cookies, logins and
//! extensions are shared by those tabs. Ferryx writes [`Command`] lines to the engine's stdin
//! and reads [`Event`] lines from its stdout. Each line is space separated; the last field of a
//! line that carries a URL or a title takes the rest of the line. Event lines
//! start with [`EVENT_PREFIX`] so anything else Chromium prints to stdout is ignored.
//!
//! Tab ids are Ferryx browser ids (ASCII letters, digits, `:`, `.`, `_`, `-`).

/// Marks an engine stdout line as a protocol event.
pub const EVENT_PREFIX: &str = "@ferryx ";

/// [`Event::Features`]: the engine runs [`Command::SessionDevtools`].
pub const FEATURE_CDP_SESSIONS: &str = "cdp-sessions";
/// [`Event::Features`]: the engine forwards [`FORWARDED_CDP_EVENTS`] as [`Event::DevtoolsEvent`].
pub const FEATURE_CDP_EVENTS: &str = "cdp-events";
/// [`Event::Features`]: the engine renders page views without Chromium's own top toolbar
/// (`ChromeToolbarType::NONE`), leaving navigation, address bar, and profile UI to Ferryx.
pub const FEATURE_NO_CHROME_TOOLBAR: &str = "no-chrome-toolbar";
/// [`Event::Features`]: the engine isolates `Command::Open { sub_profile: Some(..), .. }` tabs in
/// per-partition in-memory `RequestContext` cookie jars.
pub const FEATURE_SUB_PROFILES: &str = "sub-profiles";
/// [`Event::Features`]: the engine runs [`Command::PrintPdfWithOptions`] (`printpdf-opts`).
pub const FEATURE_PRINT_PDF_OPTIONS: &str = "printpdf-opts";
/// [`Event::Features`]: the engine runs [`Command::AdblockConfig`] (`adblock-config`).
pub const FEATURE_ADBLOCK: &str = "adblock";
/// Every feature this protocol version defines, in the order an engine announces them.
pub const ENGINE_FEATURES: &[&str] = &[
    FEATURE_CDP_SESSIONS,
    FEATURE_CDP_EVENTS,
    FEATURE_NO_CHROME_TOOLBAR,
    FEATURE_SUB_PROFILES,
    FEATURE_PRINT_PDF_OPTIONS,
    FEATURE_ADBLOCK,
];

/// The CDP events the engine forwards: child-session attach and detach (frames in other
/// processes), the request lifecycle the agent's network log keeps, the drag data an agent drag
/// intercepts, and calls of the bindings [`is_forwarded_binding`] admits. Anything
/// else stays in the engine, so a busy page cannot flood the pipe with events nobody reads.
pub const FORWARDED_CDP_EVENTS: &[&str] = &[
    "Target.attachedToTarget",
    "Target.detachedFromTarget",
    "Input.dragIntercepted",
    "Network.requestWillBeSent",
    "Network.responseReceived",
    "Network.loadingFinished",
    "Network.loadingFailed",
    "Runtime.bindingCalled",
];

/// The page binding Ferryx's media probe calls when a Chromium tab cannot play a page's media
/// (a codec this engine build lacks, or a refused DRM key system). The payload is the kind.
pub const MEDIA_FALLBACK_BINDING: &str = "ferryxMediaUnsupported";

/// Whether `method` is a CDP event the engine forwards ([`FORWARDED_CDP_EVENTS`]).
pub fn is_forwarded_cdp_event(method: &str) -> bool {
    FORWARDED_CDP_EVENTS.contains(&method)
}

/// Whether a `Runtime.bindingCalled` for the binding `name` is forwarded: only
/// [`MEDIA_FALLBACK_BINDING`] and [`ELEMENT_PICK_BINDING`]. Every other binding (the vault's
/// capture binding above all, whose payload carries a submitted password) stays in the engine.
pub fn is_forwarded_binding(name: &str) -> bool {
    name == MEDIA_FALLBACK_BINDING || name == ELEMENT_PICK_BINDING
}

/// The binding Ferryx's element picker calls when the user clicks an element of a Chromium tab.
/// Ferryx adds it only to its own isolated world (`executionContextName`), so page script can
/// neither call it nor see it; the payload is the one-time token the pick was armed with.
pub const ELEMENT_PICK_BINDING: &str = "ferryxElementPicked";

/// The engine switch carrying the first [`Command::Accelerators`] set, as comma-separated
/// [`KeyChord::token`]s, so the chords work from the first window on.
pub const ACCELERATORS_SWITCH: &str = "ferryx-accelerators";

/// CEF event-flag bits a [`KeyChord`] carries (`cef_event_flags_t`).
pub const MODIFIER_SHIFT: u32 = 1 << 1;
pub const MODIFIER_CONTROL: u32 = 1 << 2;
pub const MODIFIER_ALT: u32 = 1 << 3;
/// Cmd on macOS.
pub const MODIFIER_COMMAND: u32 = 1 << 7;
/// Every modifier bit a chord compares; lock keys and mouse buttons are ignored.
pub const ACCELERATOR_MODIFIERS: u32 =
    MODIFIER_SHIFT | MODIFIER_CONTROL | MODIFIER_ALT | MODIFIER_COMMAND;

/// A key chord the engine hands to Ferryx instead of the page (see [`Command::Accelerators`]):
/// `key_code` is the Windows virtual-key code CEF reports on every platform, `modifiers` the
/// [`ACCELERATOR_MODIFIERS`] bits of the key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub key_code: i32,
    pub modifiers: u32,
}

impl KeyChord {
    pub fn new(key_code: i32, modifiers: u32) -> Self {
        Self {
            key_code,
            modifiers: modifiers & ACCELERATOR_MODIFIERS,
        }
    }

    /// `<key code>:<modifiers>`, as the protocol lines and [`ACCELERATORS_SWITCH`] write it.
    pub fn token(&self) -> String {
        format!("{}:{}", self.key_code, self.modifiers)
    }

    pub fn parse(token: &str) -> Option<Self> {
        let (key_code, modifiers) = token.split_once(':')?;
        let modifiers: u32 = modifiers.parse().ok()?;
        (modifiers & !ACCELERATOR_MODIFIERS == 0).then_some(())?;
        Some(Self::new(key_code.parse().ok()?, modifiers))
    }
}

/// A CDP session id as Chromium writes them (hex, upper case) or any other plain token: ASCII
/// letters, digits, `-` and `_`, at most 128 bytes.
pub fn is_cdp_session_id(session: &str) -> bool {
    !session.is_empty()
        && session.len() <= 128
        && session
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub mod cookies;
pub mod osr;

pub use osr::{ImeAction, KeyAction, MouseAction, MouseButton};

/// What a site asks to use. On the wire a comma-separated list of the names below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PermissionKind {
    Camera,
    Microphone,
    /// Screen, window or tab capture (getDisplayMedia).
    Screen,
    Notifications,
    Geolocation,
    /// Reading the clipboard.
    Clipboard,
    /// Anything else the engine asked about in the same request.
    Other,
}

impl PermissionKind {
    pub const ALL: [Self; 7] = [
        Self::Camera,
        Self::Microphone,
        Self::Screen,
        Self::Notifications,
        Self::Geolocation,
        Self::Clipboard,
        Self::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Camera => "camera",
            Self::Microphone => "microphone",
            Self::Screen => "screen",
            Self::Notifications => "notifications",
            Self::Geolocation => "geolocation",
            Self::Clipboard => "clipboard",
            Self::Other => "other",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == value)
    }
}

fn kinds_field(kinds: &[PermissionKind]) -> String {
    kinds
        .iter()
        .map(|kind| kind.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_kinds(field: &str) -> Option<Vec<PermissionKind>> {
    field.split(',').map(PermissionKind::parse).collect()
}

/// Chromium extension ids are 32 letters from `a` to `p`.
pub fn is_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| (b'a'..=b'p').contains(&byte))
}

/// What [`Command::Extensions`] asks the engine's extension manager to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionCall {
    /// Every installed extension, as a JSON array.
    List,
    SetEnabled {
        extension: String,
        enabled: bool,
    },
    Remove {
        extension: String,
    },
    /// Pins or unpins the extension's toolbar button.
    Pin {
        extension: String,
        pinned: bool,
    },
}

/// Exactly `count` fields, the first a valid extension id.
fn extension_fields(rest: &str, count: usize) -> Option<Vec<&str>> {
    let (parts, tail) = fields(rest, count)?;
    (tail.is_empty() && is_extension_id(parts[0])).then_some(parts)
}

impl ExtensionCall {
    fn fields(&self) -> String {
        match self {
            Self::List => "list".to_string(),
            Self::SetEnabled { extension, enabled } => {
                format!("enable {extension} {}", flag(*enabled))
            }
            Self::Remove { extension } => format!("remove {extension}"),
            Self::Pin { extension, pinned } => format!("pin {extension} {}", flag(*pinned)),
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        match verb {
            "list" if rest.is_empty() => Some(Self::List),
            "enable" => {
                let parts = extension_fields(rest, 2)?;
                Some(Self::SetEnabled {
                    extension: parts[0].to_string(),
                    enabled: parse_flag(parts[1])?,
                })
            }
            "remove" => Some(Self::Remove {
                extension: extension_fields(rest, 1)?[0].to_string(),
            }),
            "pin" => {
                let parts = extension_fields(rest, 2)?;
                Some(Self::Pin {
                    extension: parts[0].to_string(),
                    pinned: parse_flag(parts[1])?,
                })
            }
            _ => None,
        }
    }
}

/// A pane rectangle: pixels inside the Ferryx window on Windows, screen points from the
/// top-left on macOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Page layout options for PDF export ([`Command::PrintPdfWithOptions`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintPdfOptions {
    /// Named paper format (`A4`, `Letter`, `Legal`, `Tabloid`, `A3`, `A5`, `A6`), or `None`
    /// for Chromium's default paper size.
    pub format: Option<String>,
    /// Landscape page orientation (`false` = portrait).
    pub landscape: bool,
    /// Whether CSS backgrounds are printed (`true` by default).
    pub print_background: bool,
}

impl Default for PrintPdfOptions {
    fn default() -> Self {
        Self {
            format: None,
            landscape: false,
            print_background: true,
        }
    }
}

/// Marks the optional isolated sub-profile partition token of an `open` line; `=` cannot start
/// a URL scheme, so an old `open` line (URL right after `visible`) never carries it.
const OPEN_SUB_PROFILE_PREFIX: &str = "subprofile=";

/// Ferryx to engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Opens a tab's browser window at `rect`, shown or hidden, optionally isolated in an
    /// ephemeral in-memory `sub_profile` cookie/storage partition.
    Open {
        tab: String,
        rect: Rect,
        visible: bool,
        url: String,
        sub_profile: Option<String>,
    },
    /// Makes a window the engine opened on its own (see [`Event::Popup`]) the window of `tab`.
    Adopt {
        tab: String,
        popup: u32,
    },
    Bounds {
        tab: String,
        rect: Rect,
    },
    Show {
        tab: String,
    },
    Hide {
        tab: String,
    },
    /// Puts every shown pane window back directly above the Ferryx window (macOS).
    Raise,
    Close {
        tab: String,
    },
    Navigate {
        tab: String,
        url: String,
    },
    Back {
        tab: String,
    },
    Forward {
        tab: String,
    },
    Reload {
        tab: String,
        ignore_cache: bool,
    },
    /// Answers [`Event::PermissionRequest`] `request`: allow or deny everything it asked for.
    Permission {
        request: u64,
        allow: bool,
    },
    // --- downloads, print, find, zoom, file chooser, page notifications ---
    /// Searches the page; the engine answers with [`Event::FindResult`].
    Find {
        tab: String,
        query: String,
        forward: bool,
        match_case: bool,
        find_next: bool,
    },
    StopFind {
        tab: String,
        clear_selection: bool,
    },
    /// Page zoom in percent of the default size.
    Zoom {
        tab: String,
        percent: u32,
    },
    /// Opens the engine's print dialog for the tab.
    Print {
        tab: String,
    },
    /// Saves the page as a PDF file; the engine answers with [`Event::PdfDone`].
    PrintPdf {
        tab: String,
        path: String,
    },
    /// Saves the page as a PDF file with explicit page options; the engine answers with
    /// [`Event::PdfDone`].
    PrintPdfWithOptions {
        tab: String,
        path: String,
        options: PrintPdfOptions,
    },
    /// Answers [`Event::DownloadBegin`]: where to save it, or an empty path to cancel it.
    DownloadPath {
        download: u32,
        path: String,
    },
    DownloadControl {
        download: u32,
        action: DownloadAction,
    },
    /// Answers [`Event::FileDialog`]; no paths cancels the dialog.
    FileChosen {
        request: u32,
        paths: Vec<String>,
    },
    /// Tells the page's Notification shim what Ferryx decided for its origin.
    NotificationPermission {
        tab: String,
        state: PagePermission,
    },
    /// Sends one Chrome DevTools Protocol call to the tab's browser through CEF's in-process
    /// DevTools message API (no TCP port). `params` is a JSON object on one line; the answer
    /// is [`Event::Devtools`] with the same `id`.
    Devtools {
        tab: String,
        id: u32,
        method: String,
        params: String,
    },
    /// [`Command::Devtools`] sent to a flattened CDP child session of the tab (an out-of-process
    /// iframe attached through `Target.setAutoAttach {flatten: true}`). Only an engine that
    /// announced [`FEATURE_CDP_SESSIONS`] understands it; an older engine drops the line, so
    /// Ferryx never sends it there. The answer is [`Event::Devtools`] with the same `id`.
    SessionDevtools {
        tab: String,
        id: u32,
        session: String,
        method: String,
        params: String,
    },
    /// Applies (then deletes) a staged cookie file, see [`cookies`]. Not tab scoped.
    ImportCookies {
        path: String,
    },
    /// Password autofill: runs `script` in the tab's [`VAULT_WORLD_NAME`] isolated world of its
    /// top frame. The script fills only when the frame's origin is the one it expects.
    Fill {
        tab: String,
        script: String,
    },
    /// Gives the tab's window keyboard focus: Chrome's address bar when `address`, else the page.
    Focus {
        tab: String,
        address: bool,
    },
    /// Manages the profile's extensions through the engine's hidden `chrome://extensions`
    /// page; the answer is [`Event::Extensions`] with the same `id`. Not tab scoped.
    Extensions {
        id: u32,
        call: ExtensionCall,
    },
    /// Tells the engine the Ferryx theme: dark or light, and the page background to paint
    /// before a page draws (a CSS color without spaces). `system` (the app theme is "system")
    /// lets Chrome follow the OS scheme instead of pinning `dark`. Not tab scoped.
    Appearance {
        dark: bool,
        system: bool,
        background: Option<String>,
    },
    /// Opens the engine's DevTools window for the tab.
    ShowDevTools {
        tab: String,
    },
    /// Answers [`Event::Challenge`] `request`. An unknown request (already closed) is ignored.
    AnswerChallenge {
        request: u64,
        answer: ChallengeAnswer,
    },
    // --- off-screen tabs (see [`osr`]); an engine started without `--ferryx-osr` ignores them ---
    /// The device scale of the tab's pane, in thousandths (1500 = 1.5x). The pane rectangle of
    /// `open`/`bounds` stays in pixels; the page lays out in pixels divided by this.
    OsrScale {
        tab: String,
        scale_permille: u32,
    },
    /// Ferryx no longer shows slot `slot` of the tab's buffer `generation`: the engine may
    /// paint into it again.
    OsrRelease {
        tab: String,
        generation: u32,
        slot: u32,
    },
    /// Pointer input at (`x`, `y`) in page pixels (CSS pixels from the pane's top left).
    /// `clicks` counts a multi-click for `down`/`up`; `modifiers` are [`osr::modifiers`] flags.
    OsrMouse {
        tab: String,
        action: MouseAction,
        x: i32,
        y: i32,
        button: MouseButton,
        clicks: u32,
        modifiers: u32,
    },
    /// A wheel or touchpad scroll by (`delta_x`, `delta_y`) page pixels at (`x`, `y`).
    OsrWheel {
        tab: String,
        x: i32,
        y: i32,
        delta_x: i32,
        delta_y: i32,
        modifiers: u32,
    },
    /// A key: `key_code` is the Windows virtual-key code (the DOM `keyCode`), `native_code` the
    /// platform scan code or 0, `character` the UTF-16 unit it typed or 0.
    OsrKey {
        tab: String,
        action: KeyAction,
        key_code: i32,
        native_code: i32,
        character: u32,
        modifiers: u32,
    },
    /// An input-method composition step.
    OsrIme {
        tab: String,
        action: ImeAction,
    },
    /// The pane gained or lost keyboard focus.
    OsrFocus {
        tab: String,
        focused: bool,
    },
    /// The chords the engine hands to Ferryx as [`Event::Accelerator`] instead of the page while
    /// a tab window has keyboard focus (Ferryx's pane shortcuts). Replaces the previous set.
    Accelerators {
        chords: Vec<KeyChord>,
    },
    /// Answers an [`Event::OsrContextMenu`] request with the chosen CEF command id, or `None` when
    /// the menu was dismissed without selecting an item.
    OsrContextMenuSelect {
        tab: String,
        request_id: u64,
        command_id: Option<i32>,
    },
    /// Updates the engine's native ad/tracker blocker configuration for this profile.
    AdblockConfig {
        enabled: bool,
        blocked_domains: Vec<String>,
        allowed_hosts: Vec<String>,
        exception_domains: Vec<String>,
    },
}

/// What a page load needs the user to settle before it goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChallengeKind {
    /// The server's certificate is not trusted.
    Certificate,
    /// The server asks for a user name and password (HTTP Basic, Digest, NTLM).
    Credentials,
    /// A proxy asks for a user name and password.
    Proxy,
}

impl ChallengeKind {
    fn token(self) -> &'static str {
        match self {
            Self::Certificate => "cert",
            Self::Credentials => "auth",
            Self::Proxy => "proxy",
        }
    }

    fn parse(token: &str) -> Option<Self> {
        match token {
            "cert" => Some(Self::Certificate),
            "auth" => Some(Self::Credentials),
            "proxy" => Some(Self::Proxy),
            _ => None,
        }
    }
}

/// The user's answer to [`Event::Challenge`]. Its `Debug` (and so [`Command`]'s) hides the
/// password.
#[derive(Clone, PartialEq, Eq)]
pub enum ChallengeAnswer {
    /// Certificate: load the page this once anyway.
    Proceed,
    /// Either kind: stop the load.
    Cancel,
    Credentials {
        user: String,
        password: String,
    },
}

impl std::fmt::Debug for ChallengeAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Proceed => f.write_str("Proceed"),
            Self::Cancel => f.write_str("Cancel"),
            Self::Credentials { user, .. } => f
                .debug_struct("Credentials")
                .field("user", user)
                .field("password", &"<redacted>")
                .finish(),
        }
    }
}

/// Why a tab's browser is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClosedReason {
    /// The browser closed: its page called `window.close()`, a shortcut closed it.
    #[default]
    Page,
    /// The engine could not create the tab's browser, or had no popup left to adopt.
    CreateFailed,
    /// The engine process ended without a crash, taking the tab with it. Ferryx reports this
    /// itself; an engine never writes it.
    EngineExited,
}

impl ClosedReason {
    fn token(self) -> Option<&'static str> {
        match self {
            Self::Page => None,
            Self::CreateFailed => Some("create-failed"),
            Self::EngineExited => Some("engine-exited"),
        }
    }

    /// An unknown token from a newer engine still closes the tab, as a plain close.
    fn parse(token: &str) -> Self {
        match token {
            "create-failed" => Self::CreateFailed,
            "engine-exited" => Self::EngineExited,
            _ => Self::Page,
        }
    }
}

/// One tab a crashed engine had open, with the last URL Ferryx knew for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashedTab {
    pub tab: String,
    pub url: String,
}

/// Marks the optional disposition field of a `popup` line; `=` cannot start a URL scheme, so
/// an old line (URL right after the handle) never carries it.
const POPUP_DISPOSITION_PREFIX: &str = "disposition=";
/// Marks the optional opener field of a `popup` line, written before the disposition.
const POPUP_OPENER_PREFIX: &str = "opener=";

/// Engine to Ferryx.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The tab's window exists; `handle` is its native window (HWND on Windows, 0 on macOS).
    Created {
        tab: String,
        handle: u64,
    },
    /// The engine opened a window on its own (a new tab, a popup); Ferryx answers with
    /// [`Command::Adopt`] once it made a tab for it.
    /// `disposition` is how the page asked for it (`new_foreground_tab`, `new_popup`, ...), when
    /// the engine reports it. `opener` is the tab whose page opened it; None for windows
    /// Chrome's own UI opened.
    Popup {
        popup: u32,
        handle: u64,
        url: String,
        disposition: Option<String>,
        opener: Option<String>,
    },
    Address {
        tab: String,
        url: String,
    },
    Title {
        tab: String,
        title: String,
    },
    /// `url` is the main frame's URL when the state changed. It is an optional trailing field:
    /// a line from an engine that predates it (`156.2.0-ferryx.1`) parses with `None`, and an
    /// older Ferryx reads the first four fields and ignores it.
    Loading {
        tab: String,
        loading: bool,
        can_go_back: bool,
        can_go_forward: bool,
        url: Option<String>,
    },
    /// The tab's browser closed inside the engine (the page, a shortcut, a crash), or never
    /// came up. `reason` is an optional trailing field: an engine that predates it writes
    /// `closed <tab>`, which parses as [`ClosedReason::Page`], and an older Ferryx reads the tab
    /// and ignores the rest.
    Closed {
        tab: String,
        reason: ClosedReason,
    },
    /// The engine's browser process died; `tabs` are the tabs it had open.
    Crashed {
        tabs: Vec<CrashedTab>,
    },
    /// A page in `tab` asks to use `kinds`; the engine holds the request until Ferryx answers
    /// with [`Command::Permission`]. Nothing is granted without that answer.
    PermissionRequest {
        tab: String,
        request: u64,
        kinds: Vec<PermissionKind>,
        origin: String,
    },
    /// The engine dropped an unanswered request (navigation, the tab closed): the prompt goes.
    PermissionDismissed {
        tab: String,
        request: u64,
    },
    /// The page in `tab` started or stopped capturing the camera (`video`) or microphone (`audio`).
    MediaAccess {
        tab: String,
        video: bool,
        audio: bool,
    },
    // --- downloads, print, find, file chooser, page notifications ---
    FindResult {
        tab: String,
        count: u32,
        active: u32,
        final_update: bool,
    },
    PdfDone {
        tab: String,
        ok: bool,
        path: String,
    },
    /// The page started a download; Ferryx answers with [`Command::DownloadPath`]. `tab` is
    /// empty when the download came from a window Ferryx has no tab for.
    DownloadBegin {
        download: u32,
        tab: String,
        total: Option<u64>,
        url: String,
        name: String,
    },
    DownloadUpdate {
        download: u32,
        received: u64,
        total: Option<u64>,
        state: DownloadState,
        path: String,
    },
    /// The page asked for a file chooser; Ferryx answers with [`Command::FileChosen`].
    FileDialog {
        request: u32,
        tab: String,
        mode: FileDialogMode,
        accept: Vec<String>,
        default_path: String,
    },
    /// A message from the page's Notification shim (JSON), with the page URL it came from.
    PageMessage {
        tab: String,
        url: String,
        message: String,
    },
    /// The answer to [`Command::Devtools`]: `result` is the CDP result object on success, the
    /// CDP error object (or `{"message":...}` when the call could not be sent) otherwise.
    Devtools {
        tab: String,
        id: u32,
        ok: bool,
        result: String,
    },
    /// A CDP event from the tab's DevTools session (`session` `None`) or one of its flattened
    /// child sessions. Only the methods in [`FORWARDED_CDP_EVENTS`] are forwarded, and only by an
    /// engine that announced [`FEATURE_CDP_EVENTS`].
    DevtoolsEvent {
        tab: String,
        session: Option<String>,
        method: String,
        params: String,
    },
    /// What this engine build supports beyond the base protocol, printed once before any other
    /// event. An engine that predates it prints none, which reads as no features.
    Features {
        names: Vec<String>,
    },
    /// A login form was submitted in the tab's top frame: `payload` is the JSON that
    /// [`VAULT_CAPTURE_SCRIPT`] posted from its isolated world (`v`, `kind`, `origin`,
    /// `username`, `password`). Page script cannot reach that world's binding.
    FormSubmitted {
        tab: String,
        payload: String,
    },
    /// The answer to [`Command::Extensions`]: `result` is one line of JSON (the extension list
    /// for [`ExtensionCall::List`]), or `{"message":...}` when `ok` is false.
    Extensions {
        id: u32,
        ok: bool,
        result: String,
    },
    /// A load in `tab` waits for the user: an untrusted certificate or a login. The engine holds
    /// it until Ferryx answers with [`Command::AnswerChallenge`]. `host` is the server (with its
    /// port when that is not the scheme's), `realm` the login realm, `detail` the certificate
    /// error and subject.
    Challenge {
        tab: String,
        request: u64,
        kind: ChallengeKind,
        host: String,
        realm: Option<String>,
        detail: Option<String>,
    },
    /// The engine dropped an unanswered challenge (its tab closed): the prompt goes.
    ChallengeClosed {
        tab: String,
        request: u64,
    },
    /// The tab's page opened a JavaScript dialog (`kind` is `alert`, `confirm`, `prompt` or
    /// `beforeunload`), which blocks the page's script until it closes. Reported from CDP
    /// `Page.javascriptDialogOpening`; an older Ferryx drops the unknown line.
    DialogOpened {
        tab: String,
        kind: String,
        message: String,
    },
    /// The tab's JavaScript dialog closed (`Page.javascriptDialogClosed`).
    DialogClosed {
        tab: String,
    },
    // --- off-screen tabs (see [`osr`]) ---
    /// The tab paints into a new shared buffer file at `path` (under the user's runtime dir),
    /// laid out as [`osr::BufferLayout`]. Ferryx opens and unlinks it; every slot of an earlier
    /// generation is free again on both sides.
    OsrBuffer {
        tab: String,
        generation: u32,
        width: u32,
        height: u32,
        stride: u32,
        slots: u32,
        path: String,
    },
    /// Slot `slot` of buffer `generation` holds a new frame; `damage` is what changed since the
    /// frame shown before it (empty: the whole frame).
    OsrFrame {
        tab: String,
        generation: u32,
        slot: u32,
        damage: Vec<Rect>,
    },
    /// The page's pointer cursor, as a CSS cursor keyword ([`osr::is_cursor_name`]).
    OsrCursor {
        tab: String,
        cursor: String,
    },
    /// Where the page's text caret (or composition) is, in page pixels: Ferryx places its
    /// input-method window there.
    OsrCaret {
        tab: String,
        rect: Rect,
    },
    /// The user pressed one of the [`Command::Accelerators`] chords in `tab`; the page never
    /// saw it.
    Accelerator {
        tab: String,
        chord: KeyChord,
    },
    /// The page of `tab` received focus (from a click, tap, or keyboard navigation into it). An
    /// older Ferryx host ignores the unknown line; an older engine never sends it.
    Focused {
        tab: String,
    },
    /// The user asked the engine application to quit (Cmd+Q, its menu's Quit, a system quit
    /// request). The engine serves every tab of a profile and never quits on its own, so Ferryx
    /// runs its own quit, which ends its engines. Only macOS engines, which are applications of
    /// their own, send it; an older Ferryx ignores the line.
    QuitRequested,
    /// The off-screen page requested a context menu at page pixels (`x`, `y`). `payload_json` is a
    /// JSON array of menu entries matching the native popup schema; Ferryx answers with
    /// [`Command::OsrContextMenuSelect`].
    OsrContextMenu {
        tab: String,
        request_id: u64,
        x: i32,
        y: i32,
        payload_json: String,
    },
    /// The engine's native adblocker cancelled a sub-resource request in `tab`.
    AdblockBlocked {
        tab: String,
        count: u64,
        domain: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadAction {
    Cancel,
    Pause,
    Resume,
}

/// Why a download stopped without completing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadFailure {
    DiskFull,
    AccessDenied,
    Network,
    Server,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadState {
    InProgress,
    Paused,
    Complete,
    Cancelled,
    Failed(DownloadFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileDialogMode {
    Open,
    OpenMultiple,
    OpenFolder,
    Save,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PagePermission {
    Granted,
    Denied,
    Default,
}

/// Prefix of the console line the engine's Notification shim writes; the engine turns these
/// lines into [`Event::PageMessage`] and keeps them out of the console.
pub const PAGE_MESSAGE_CONSOLE_PREFIX: &str = "@ferryx-notify ";

const NOTIFICATION_POST_PLACEHOLDER: &str = "__FERRYX_NOTIFY_POST__";
const NOTIFICATION_SHIM_TEMPLATE: &str = include_str!("notification_shim.js");

/// The page `Notification` replacement both engines install. `post` is a JS expression for a
/// function taking the JSON message string; the host answers through
/// `window.__ferryxNotificationPermission(state)`.
pub fn notification_shim(post: &str) -> String {
    NOTIFICATION_SHIM_TEMPLATE.replace(NOTIFICATION_POST_PLACEHOLDER, post)
}

/// The script that hands a permission state to the page's Notification shim.
pub fn notification_permission_script(state: PagePermission) -> String {
    format!(
        "window.__ferryxNotificationPermission && window.__ferryxNotificationPermission('{}')",
        state.token()
    )
}

impl DownloadAction {
    fn token(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Pause => "pause",
            Self::Resume => "resume",
        }
    }

    fn parse(token: &str) -> Option<Self> {
        match token {
            "cancel" => Some(Self::Cancel),
            "pause" => Some(Self::Pause),
            "resume" => Some(Self::Resume),
            _ => None,
        }
    }
}

impl DownloadState {
    fn token(self) -> &'static str {
        match self {
            Self::InProgress => "progress",
            Self::Paused => "paused",
            Self::Complete => "complete",
            Self::Cancelled => "cancelled",
            Self::Failed(DownloadFailure::DiskFull) => "failed-nospace",
            Self::Failed(DownloadFailure::AccessDenied) => "failed-access",
            Self::Failed(DownloadFailure::Network) => "failed-network",
            Self::Failed(DownloadFailure::Server) => "failed-server",
            Self::Failed(DownloadFailure::Other) => "failed",
        }
    }

    fn parse(token: &str) -> Option<Self> {
        Some(match token {
            "progress" => Self::InProgress,
            "paused" => Self::Paused,
            "complete" => Self::Complete,
            "cancelled" => Self::Cancelled,
            "failed-nospace" => Self::Failed(DownloadFailure::DiskFull),
            "failed-access" => Self::Failed(DownloadFailure::AccessDenied),
            "failed-network" => Self::Failed(DownloadFailure::Network),
            "failed-server" => Self::Failed(DownloadFailure::Server),
            "failed" => Self::Failed(DownloadFailure::Other),
            _ => return None,
        })
    }
}

impl FileDialogMode {
    fn token(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::OpenMultiple => "multiple",
            Self::OpenFolder => "folder",
            Self::Save => "save",
        }
    }

    fn parse(token: &str) -> Option<Self> {
        match token {
            "open" => Some(Self::Open),
            "multiple" => Some(Self::OpenMultiple),
            "folder" => Some(Self::OpenFolder),
            "save" => Some(Self::Save),
            _ => None,
        }
    }
}

impl PagePermission {
    pub fn token(self) -> &'static str {
        match self {
            Self::Granted => "granted",
            Self::Denied => "denied",
            Self::Default => "default",
        }
    }

    fn parse(token: &str) -> Option<Self> {
        match token {
            "granted" => Some(Self::Granted),
            "denied" => Some(Self::Denied),
            "default" => Some(Self::Default),
            _ => None,
        }
    }
}

/// One space-free field: spaces in a URL are percent-encoded, an empty value becomes `-`.
fn token_field(value: &str) -> String {
    let value = one_line(value).replace(' ', "%20");
    if value.is_empty() {
        "-".to_string()
    } else {
        value
    }
}

fn parse_token_field(value: &str) -> String {
    if value == "-" {
        String::new()
    } else {
        value.to_string()
    }
}

fn total_field(total: Option<u64>) -> String {
    total.map_or_else(|| "-1".to_string(), |total| total.to_string())
}

fn parse_total(value: &str) -> Option<Option<u64>> {
    if value == "-1" {
        Some(None)
    } else {
        value.parse().ok().map(Some)
    }
}

/// Accept filters (`.png`, `image/*`) as one comma-separated field; a filter that holds a
/// comma or whitespace cannot be carried and is dropped.
fn accept_field(accept: &[String]) -> String {
    let kept: Vec<&str> = accept
        .iter()
        .map(String::as_str)
        .filter(|filter| !filter.is_empty() && !filter.contains([',', ' ', '\t', '\r', '\n']))
        .collect();
    if kept.is_empty() {
        "-".to_string()
    } else {
        kept.join(",")
    }
}

fn parse_accept(value: &str) -> Vec<String> {
    if value == "-" {
        Vec::new()
    } else {
        value.split(',').map(str::to_string).collect()
    }
}

/// Paths are separated by tabs; a path holding a tab or line break cannot be carried.
fn paths_field(paths: &[String]) -> String {
    paths
        .iter()
        .filter(|path| !path.is_empty() && !path.contains(['\t', '\r', '\n']))
        .cloned()
        .collect::<Vec<_>>()
        .join("\t")
}

fn parse_paths(value: &str) -> Vec<String> {
    value
        .split('\t')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect()
}

/// Isolated-world name the engine runs [`VAULT_CAPTURE_SCRIPT`] and fill scripts in.
pub const VAULT_WORLD_NAME: &str = "ferryx-vault";
/// CDP binding the capture script posts through in the Chromium engine; it is added for
/// [`VAULT_WORLD_NAME`] only.
pub const VAULT_BINDING_NAME: &str = "__ferryxVault";

/// Login-form capture, shared by both engines: Ferryx appends it to the system webview's
/// trusted broker, and the Chromium engine injects it into [`VAULT_WORLD_NAME`].
pub const VAULT_CAPTURE_SCRIPT: &str = include_str!("vault_capture.js");

/// Media-session observation for the Now Playing card, shared by both engines. It is ONE
/// function expression taking a `post` callback, so each engine can use it its own way.
pub const MEDIA_SESSION_SOURCE: &str = include_str!("media_session.js");

/// The push form of [`MEDIA_SESSION_SOURCE`]: a reporter bound to `post`, which the system
/// webview's guest bridge calls with one JSON string per change.
pub fn media_reporter_script(post: &str) -> String {
    format!("({MEDIA_SESSION_SOURCE})({post});")
}

/// The pull form of [`MEDIA_SESSION_SOURCE`]: one snapshot as JSON text, for the Chromium engine,
/// whose only page-world hook is the existing `Runtime.evaluate` path.
pub fn media_snapshot_script() -> String {
    format!("({MEDIA_SESSION_SOURCE})(null)")
}

/// `value` as a JSON string literal, for the CDP messages the engine writes by hand.
pub fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 || ch == '\u{2028}' || ch == '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// One space-free field that decodes back to exactly `value`: `%`, whitespace and line breaks
/// are percent-encoded, an empty value is `-` and a value that is just `-` is `%2D`.
fn exact_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '%' | ' ' | '\t' | '\r' | '\n' => out.push_str(&format!("%{:02X}", ch as u32)),
            ch => out.push(ch),
        }
    }
    match out.as_str() {
        "" => "-".to_string(),
        "-" => "%2D".to_string(),
        _ => out,
    }
}

/// Reverses [`exact_field`]; a broken escape or invalid UTF-8 refuses the field.
fn parse_exact_field(field: &str) -> Option<String> {
    if field == "-" {
        return Some(String::new());
    }
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = field
                .get(index + 1..index + 3)
                .filter(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Encodes a list of strings as a single comma-separated space-free wire field (`-` when empty).
fn csv_exact_field(items: &[String]) -> String {
    let encoded: Vec<String> = items
        .iter()
        .filter(|item| !item.is_empty())
        .map(|item| {
            let mut out = String::with_capacity(item.len());
            for ch in item.chars() {
                match ch {
                    '%' | ',' | ' ' | '\t' | '\r' | '\n' => {
                        out.push_str(&format!("%{:02X}", ch as u32));
                    }
                    ch => out.push(ch),
                }
            }
            if out == "-" {
                "%2D".to_string()
            } else {
                out
            }
        })
        .collect();
    if encoded.is_empty() {
        "-".to_string()
    } else {
        encoded.join(",")
    }
}

/// Reverses [`csv_exact_field`].
fn parse_csv_exact_field(field: &str) -> Option<Vec<String>> {
    if field == "-" {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for item in field.split(',') {
        if item.is_empty() || item == "-" {
            return None;
        }
        out.push(parse_exact_field(item)?);
    }
    Some(out)
}

fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

fn flag(value: bool) -> &'static str {
    if value {
        "1"
    } else {
        "0"
    }
}

fn parse_flag(value: &str) -> Option<bool> {
    match value {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Splits off `count` space-separated fields and returns them with the rest of the line.
fn fields(line: &str, count: usize) -> Option<(Vec<&str>, &str)> {
    let mut parts = Vec::with_capacity(count);
    let mut rest = line;
    for _ in 0..count {
        let (head, tail) = match rest.split_once(' ') {
            Some(split) => split,
            None => (rest, ""),
        };
        if head.is_empty() {
            return None;
        }
        parts.push(head);
        rest = tail;
    }
    Some((parts, rest))
}

fn parse_rect(parts: &[&str]) -> Option<Rect> {
    Some(Rect {
        x: parts.first()?.parse().ok()?,
        y: parts.get(1)?.parse().ok()?,
        width: parts.get(2)?.parse().ok()?,
        height: parts.get(3)?.parse().ok()?,
    })
}

fn rect_fields(rect: &Rect) -> String {
    format!("{} {} {} {}", rect.x, rect.y, rect.width, rect.height)
}

impl Command {
    pub fn to_line(&self) -> String {
        match self {
            Self::Open {
                tab,
                rect,
                visible,
                url,
                sub_profile,
            } => match sub_profile.as_deref().filter(|sp| !sp.is_empty()) {
                Some(sp) => format!(
                    "open {tab} {} {} {OPEN_SUB_PROFILE_PREFIX}{} {}",
                    rect_fields(rect),
                    flag(*visible),
                    exact_field(sp),
                    one_line(url)
                ),
                None => format!(
                    "open {tab} {} {} {}",
                    rect_fields(rect),
                    flag(*visible),
                    one_line(url)
                ),
            },
            Self::Adopt { tab, popup } => format!("adopt {tab} {popup}"),
            Self::Bounds { tab, rect } => format!("bounds {tab} {}", rect_fields(rect)),
            Self::Show { tab } => format!("show {tab}"),
            Self::Hide { tab } => format!("hide {tab}"),
            Self::Raise => "raise".to_string(),
            Self::Close { tab } => format!("close {tab}"),
            Self::Navigate { tab, url } => format!("navigate {tab} {}", one_line(url)),
            Self::Back { tab } => format!("back {tab}"),
            Self::Forward { tab } => format!("forward {tab}"),
            Self::Reload { tab, ignore_cache } => format!("reload {tab} {}", flag(*ignore_cache)),
            Self::Permission { request, allow } => format!("permission {request} {}", flag(*allow)),
            Self::Find {
                tab,
                query,
                forward,
                match_case,
                find_next,
            } => format!(
                "find {tab} {} {} {} {}",
                flag(*forward),
                flag(*match_case),
                flag(*find_next),
                one_line(query)
            ),
            Self::StopFind {
                tab,
                clear_selection,
            } => format!("stopfind {tab} {}", flag(*clear_selection)),
            Self::Zoom { tab, percent } => format!("zoom {tab} {percent}"),
            Self::Print { tab } => format!("print {tab}"),
            Self::PrintPdf { tab, path } => format!("printpdf {tab} {}", one_line(path)),
            Self::PrintPdfWithOptions { tab, path, options } => format!(
                "printpdf-opts {tab} {} {} {} {}",
                exact_field(options.format.as_deref().unwrap_or_default()),
                flag(options.landscape),
                flag(options.print_background),
                one_line(path)
            ),
            Self::DownloadPath { download, path } => {
                format!("dlpath {download} {}", one_line(path))
            }
            Self::DownloadControl { download, action } => {
                format!("dlctl {download} {}", action.token())
            }
            Self::FileChosen { request, paths } => {
                format!("filechosen {request} {}", paths_field(paths))
            }
            Self::NotificationPermission { tab, state } => {
                format!("notifyperm {tab} {}", state.token())
            }
            Self::Devtools {
                tab,
                id,
                method,
                params,
            } => {
                format!("devtools {tab} {id} {method} {}", one_line(params))
            }
            Self::SessionDevtools {
                tab,
                id,
                session,
                method,
                params,
            } => {
                format!(
                    "sdevtools {tab} {id} {session} {method} {}",
                    one_line(params)
                )
            }
            Self::ImportCookies { path } => format!("import-cookies {}", one_line(path)),
            Self::Fill { tab, script } => format!("fill {tab} {}", one_line(script)),
            Self::Focus { tab, address } => format!("focus {tab} {}", flag(*address)),
            Self::Extensions { id, call } => format!("extensions {id} {}", call.fields()),
            Self::Appearance {
                dark,
                system,
                background,
            } => format!(
                "appearance {} {} {}",
                flag(*dark),
                token_field(background.as_deref().unwrap_or_default()),
                flag(*system)
            ),
            Self::ShowDevTools { tab } => format!("showdevtools {tab}"),
            Self::AnswerChallenge { request, answer } => match answer {
                ChallengeAnswer::Proceed => format!("challenge {request} proceed"),
                ChallengeAnswer::Cancel => format!("challenge {request} cancel"),
                ChallengeAnswer::Credentials { user, password } => {
                    format!(
                        "challenge {request} creds {} {}",
                        exact_field(user),
                        exact_field(password)
                    )
                }
            },
            Self::OsrScale {
                tab,
                scale_permille,
            } => format!("osr-scale {tab} {scale_permille}"),
            Self::OsrRelease {
                tab,
                generation,
                slot,
            } => format!("osr-release {tab} {generation} {slot}"),
            Self::OsrMouse {
                tab,
                action,
                x,
                y,
                button,
                clicks,
                modifiers,
            } => format!(
                "osr-mouse {tab} {} {x} {y} {} {clicks} {modifiers}",
                action.token(),
                button.token()
            ),
            Self::OsrWheel {
                tab,
                x,
                y,
                delta_x,
                delta_y,
                modifiers,
            } => {
                format!("osr-wheel {tab} {x} {y} {delta_x} {delta_y} {modifiers}")
            }
            Self::OsrKey {
                tab,
                action,
                key_code,
                native_code,
                character,
                modifiers,
            } => format!(
                "osr-key {tab} {} {key_code} {native_code} {character} {modifiers}",
                action.token()
            ),
            Self::OsrIme { tab, action } => match action {
                ImeAction::Set { text, start, end } => {
                    format!("osr-ime {tab} set {start} {end} {}", exact_field(text))
                }
                ImeAction::Commit { text } => format!("osr-ime {tab} commit {}", exact_field(text)),
                ImeAction::Finish => format!("osr-ime {tab} finish"),
                ImeAction::Cancel => format!("osr-ime {tab} cancel"),
            },
            Self::OsrFocus { tab, focused } => format!("osr-focus {tab} {}", flag(*focused)),
            Self::Accelerators { chords } => {
                let mut line = "accelerators".to_string();
                for chord in chords {
                    line.push(' ');
                    line.push_str(&chord.token());
                }
                line
            }
            Self::OsrContextMenuSelect {
                tab,
                request_id,
                command_id,
            } => match command_id {
                Some(id) => format!("osr-context-menu-select {tab} {request_id} {id}"),
                None => format!("osr-context-menu-select {tab} {request_id} cancel"),
            },
            Self::AdblockConfig {
                enabled,
                blocked_domains,
                allowed_hosts,
                exception_domains,
            } => {
                if exception_domains.is_empty() {
                    format!(
                        "adblock-config {} {} {}",
                        flag(*enabled),
                        csv_exact_field(blocked_domains),
                        csv_exact_field(allowed_hosts)
                    )
                } else {
                    format!(
                        "adblock-config {} {} {} {}",
                        flag(*enabled),
                        csv_exact_field(blocked_domains),
                        csv_exact_field(allowed_hosts),
                        csv_exact_field(exception_domains)
                    )
                }
            }
        }
    }

    pub fn parse(line: &str) -> Option<Self> {
        let (verb, rest) = line
            .trim_end()
            .split_once(' ')
            .unwrap_or((line.trim_end(), ""));
        let tab_only = |rest: &str| fields(rest, 1).map(|(parts, _)| parts[0].to_string());
        match verb {
            "open" => {
                let (parts, tail) = fields(rest, 6)?;
                let (sub_profile, url) = match tail.strip_prefix(OPEN_SUB_PROFILE_PREFIX) {
                    Some(tagged) => {
                        let (token, url) = tagged.split_once(' ').unwrap_or((tagged, ""));
                        let sp = parse_exact_field(token)?;
                        if sp.is_empty() {
                            return None;
                        }
                        (Some(sp), url)
                    }
                    None => (None, tail),
                };
                Some(Self::Open {
                    tab: parts[0].to_string(),
                    rect: parse_rect(&parts[1..5])?,
                    visible: parse_flag(parts[5])?,
                    url: url.to_string(),
                    sub_profile,
                })
            }
            "adopt" => {
                let (parts, _) = fields(rest, 2)?;
                Some(Self::Adopt {
                    tab: parts[0].to_string(),
                    popup: parts[1].parse().ok()?,
                })
            }
            "bounds" => {
                let (parts, _) = fields(rest, 5)?;
                Some(Self::Bounds {
                    tab: parts[0].to_string(),
                    rect: parse_rect(&parts[1..5])?,
                })
            }
            "show" => Some(Self::Show {
                tab: tab_only(rest)?,
            }),
            "hide" => Some(Self::Hide {
                tab: tab_only(rest)?,
            }),
            "raise" => Some(Self::Raise),
            "close" => Some(Self::Close {
                tab: tab_only(rest)?,
            }),
            "navigate" => {
                let (parts, url) = fields(rest, 1)?;
                Some(Self::Navigate {
                    tab: parts[0].to_string(),
                    url: url.to_string(),
                })
            }
            "back" => Some(Self::Back {
                tab: tab_only(rest)?,
            }),
            "forward" => Some(Self::Forward {
                tab: tab_only(rest)?,
            }),
            "reload" => {
                let (parts, _) = fields(rest, 2)?;
                Some(Self::Reload {
                    tab: parts[0].to_string(),
                    ignore_cache: parse_flag(parts[1])?,
                })
            }
            "permission" => {
                let (parts, _) = fields(rest, 2)?;
                Some(Self::Permission {
                    request: parts[0].parse().ok()?,
                    allow: parse_flag(parts[1])?,
                })
            }
            "find" => {
                let (parts, query) = fields(rest, 4)?;
                Some(Self::Find {
                    tab: parts[0].to_string(),
                    forward: parse_flag(parts[1])?,
                    match_case: parse_flag(parts[2])?,
                    find_next: parse_flag(parts[3])?,
                    query: query.to_string(),
                })
            }
            "stopfind" => {
                let (parts, _) = fields(rest, 2)?;
                Some(Self::StopFind {
                    tab: parts[0].to_string(),
                    clear_selection: parse_flag(parts[1])?,
                })
            }
            "zoom" => {
                let (parts, _) = fields(rest, 2)?;
                Some(Self::Zoom {
                    tab: parts[0].to_string(),
                    percent: parts[1].parse().ok()?,
                })
            }
            "print" => Some(Self::Print {
                tab: tab_only(rest)?,
            }),
            "printpdf" => {
                let (parts, path) = fields(rest, 1)?;
                if path.is_empty() {
                    return None;
                }
                Some(Self::PrintPdf {
                    tab: parts[0].to_string(),
                    path: path.to_string(),
                })
            }
            "printpdf-opts" => {
                let (parts, path) = fields(rest, 4)?;
                if path.is_empty() {
                    return None;
                }
                let format = parse_exact_field(parts[1])?;
                Some(Self::PrintPdfWithOptions {
                    tab: parts[0].to_string(),
                    path: path.to_string(),
                    options: PrintPdfOptions {
                        format: (!format.is_empty()).then_some(format),
                        landscape: parse_flag(parts[2])?,
                        print_background: parse_flag(parts[3])?,
                    },
                })
            }
            "dlpath" => {
                let (parts, path) = fields(rest, 1)?;
                Some(Self::DownloadPath {
                    download: parts[0].parse().ok()?,
                    path: path.to_string(),
                })
            }
            "dlctl" => {
                let (parts, _) = fields(rest, 2)?;
                Some(Self::DownloadControl {
                    download: parts[0].parse().ok()?,
                    action: DownloadAction::parse(parts[1])?,
                })
            }
            "filechosen" => {
                let (parts, paths) = fields(rest, 1)?;
                Some(Self::FileChosen {
                    request: parts[0].parse().ok()?,
                    paths: parse_paths(paths),
                })
            }
            "notifyperm" => {
                let (parts, _) = fields(rest, 2)?;
                Some(Self::NotificationPermission {
                    tab: parts[0].to_string(),
                    state: PagePermission::parse(parts[1])?,
                })
            }
            "devtools" => {
                let (parts, params) = fields(rest, 3)?;
                Some(Self::Devtools {
                    tab: parts[0].to_string(),
                    id: parts[1].parse().ok()?,
                    method: parts[2].to_string(),
                    params: if params.is_empty() {
                        "{}".to_string()
                    } else {
                        params.to_string()
                    },
                })
            }
            "sdevtools" => {
                let (parts, params) = fields(rest, 4)?;
                if !is_cdp_session_id(parts[2]) {
                    return None;
                }
                Some(Self::SessionDevtools {
                    tab: parts[0].to_string(),
                    id: parts[1].parse().ok()?,
                    session: parts[2].to_string(),
                    method: parts[3].to_string(),
                    params: if params.is_empty() {
                        "{}".to_string()
                    } else {
                        params.to_string()
                    },
                })
            }
            "import-cookies" if !rest.is_empty() => Some(Self::ImportCookies {
                path: rest.to_string(),
            }),
            "fill" => {
                let (parts, script) = fields(rest, 1)?;
                Some(Self::Fill {
                    tab: parts[0].to_string(),
                    script: script.to_string(),
                })
            }
            "focus" => {
                let (parts, _) = fields(rest, 2)?;
                Some(Self::Focus {
                    tab: parts[0].to_string(),
                    address: parse_flag(parts[1])?,
                })
            }
            "extensions" => {
                let (parts, call) = fields(rest, 1)?;
                Some(Self::Extensions {
                    id: parts[0].parse().ok()?,
                    call: ExtensionCall::parse(call)?,
                })
            }
            "appearance" => {
                let (parts, tail) = fields(rest, 2)?;
                let background = parse_token_field(parts[1]);
                // The trailing `system` flag is optional so a line without it still parses.
                let system = if tail.is_empty() {
                    false
                } else {
                    parse_flag(tail)?
                };
                Some(Self::Appearance {
                    dark: parse_flag(parts[0])?,
                    system,
                    background: (!background.is_empty()).then_some(background),
                })
            }
            "showdevtools" => Some(Self::ShowDevTools {
                tab: tab_only(rest)?,
            }),
            "challenge" => {
                let (parts, tail) = fields(rest, 2)?;
                let request = parts[0].parse().ok()?;
                let answer = match (parts[1], tail) {
                    ("proceed", "") => ChallengeAnswer::Proceed,
                    ("cancel", "") => ChallengeAnswer::Cancel,
                    ("creds", tail) => {
                        let (creds, rest) = fields(tail, 2)?;
                        if !rest.is_empty() {
                            return None;
                        }
                        ChallengeAnswer::Credentials {
                            user: parse_exact_field(creds[0])?,
                            password: parse_exact_field(creds[1])?,
                        }
                    }
                    _ => return None,
                };
                Some(Self::AnswerChallenge { request, answer })
            }
            "osr-scale" => {
                let (parts, tail) = fields(rest, 2)?;
                let scale_permille: u32 = parts[1].parse().ok()?;
                (tail.is_empty() && (100..=8000).contains(&scale_permille)).then_some(())?;
                Some(Self::OsrScale {
                    tab: parts[0].to_string(),
                    scale_permille,
                })
            }
            "osr-release" => {
                let (parts, tail) = fields(rest, 3)?;
                tail.is_empty().then_some(())?;
                Some(Self::OsrRelease {
                    tab: parts[0].to_string(),
                    generation: parts[1].parse().ok()?,
                    slot: parts[2].parse().ok()?,
                })
            }
            "osr-mouse" => {
                let (parts, tail) = fields(rest, 7)?;
                tail.is_empty().then_some(())?;
                Some(Self::OsrMouse {
                    tab: parts[0].to_string(),
                    action: MouseAction::parse(parts[1])?,
                    x: parts[2].parse().ok()?,
                    y: parts[3].parse().ok()?,
                    button: MouseButton::parse(parts[4])?,
                    clicks: parts[5].parse().ok()?,
                    modifiers: parts[6].parse::<u32>().ok()? & osr::modifiers::KNOWN,
                })
            }
            "osr-wheel" => {
                let (parts, tail) = fields(rest, 6)?;
                tail.is_empty().then_some(())?;
                Some(Self::OsrWheel {
                    tab: parts[0].to_string(),
                    x: parts[1].parse().ok()?,
                    y: parts[2].parse().ok()?,
                    delta_x: parts[3].parse().ok()?,
                    delta_y: parts[4].parse().ok()?,
                    modifiers: parts[5].parse::<u32>().ok()? & osr::modifiers::KNOWN,
                })
            }
            "osr-key" => {
                let (parts, tail) = fields(rest, 6)?;
                tail.is_empty().then_some(())?;
                let character: u32 = parts[4].parse().ok()?;
                (character <= 0xFFFF).then_some(())?;
                Some(Self::OsrKey {
                    tab: parts[0].to_string(),
                    action: KeyAction::parse(parts[1])?,
                    key_code: parts[2].parse().ok()?,
                    native_code: parts[3].parse().ok()?,
                    character,
                    modifiers: parts[5].parse::<u32>().ok()? & osr::modifiers::KNOWN,
                })
            }
            "osr-ime" => {
                let (parts, tail) = fields(rest, 2)?;
                let action = match parts[1] {
                    "set" => {
                        let (set, rest) = fields(tail, 3)?;
                        rest.is_empty().then_some(())?;
                        ImeAction::Set {
                            start: set[0].parse().ok()?,
                            end: set[1].parse().ok()?,
                            text: parse_exact_field(set[2])?,
                        }
                    }
                    "commit" => {
                        let (commit, rest) = fields(tail, 1)?;
                        rest.is_empty().then_some(())?;
                        ImeAction::Commit {
                            text: parse_exact_field(commit[0])?,
                        }
                    }
                    "finish" if tail.is_empty() => ImeAction::Finish,
                    "cancel" if tail.is_empty() => ImeAction::Cancel,
                    _ => return None,
                };
                Some(Self::OsrIme {
                    tab: parts[0].to_string(),
                    action,
                })
            }
            "osr-focus" => {
                let (parts, tail) = fields(rest, 2)?;
                tail.is_empty().then_some(())?;
                Some(Self::OsrFocus {
                    tab: parts[0].to_string(),
                    focused: parse_flag(parts[1])?,
                })
            }
            "accelerators" => Some(Self::Accelerators {
                chords: rest
                    .split(' ')
                    .filter(|token| !token.is_empty())
                    .map(KeyChord::parse)
                    .collect::<Option<Vec<_>>>()?,
            }),
            "osr-context-menu-select" => {
                let (parts, tail) = fields(rest, 3)?;
                tail.is_empty().then_some(())?;
                let command_id = if parts[2] == "cancel" {
                    None
                } else {
                    Some(parts[2].parse().ok()?)
                };
                Some(Self::OsrContextMenuSelect {
                    tab: parts[0].to_string(),
                    request_id: parts[1].parse().ok()?,
                    command_id,
                })
            }
            "adblock-config" => {
                let (parts, tail) = fields(rest, 3)?;
                let exception_domains = if tail.is_empty() {
                    Vec::new()
                } else {
                    let (extra, trailing) = fields(tail, 1)?;
                    trailing.is_empty().then_some(())?;
                    parse_csv_exact_field(extra[0])?
                };
                Some(Self::AdblockConfig {
                    enabled: parse_flag(parts[0])?,
                    blocked_domains: parse_csv_exact_field(parts[1])?,
                    allowed_hosts: parse_csv_exact_field(parts[2])?,
                    exception_domains,
                })
            }
            _ => None,
        }
    }
}

impl Event {
    pub fn to_line(&self) -> String {
        let body = match self {
            Self::Created { tab, handle } => format!("created {tab} {handle}"),
            Self::Popup {
                popup,
                handle,
                url,
                disposition,
                opener,
            } => {
                let mut line = format!("popup {popup} {handle} ");
                if let Some(opener) = opener {
                    line.push_str(&format!("{POPUP_OPENER_PREFIX}{} ", token_field(opener)));
                }
                if let Some(disposition) = disposition {
                    line.push_str(&format!(
                        "{POPUP_DISPOSITION_PREFIX}{} ",
                        token_field(disposition)
                    ));
                }
                line.push_str(&one_line(url));
                line
            }
            Self::Address { tab, url } => format!("address {tab} {}", one_line(url)),
            Self::Title { tab, title } => format!("title {tab} {}", one_line(title)),
            Self::Loading {
                tab,
                loading,
                can_go_back,
                can_go_forward,
                url,
            } => {
                let mut line = format!(
                    "loading {tab} {} {} {}",
                    flag(*loading),
                    flag(*can_go_back),
                    flag(*can_go_forward)
                );
                if let Some(url) = url.as_deref().filter(|url| !url.is_empty()) {
                    line.push(' ');
                    line.push_str(&one_line(url));
                }
                line
            }
            Self::Closed { tab, reason } => match reason.token() {
                Some(token) => format!("closed {tab} {token}"),
                None => format!("closed {tab}"),
            },
            Self::Crashed { tabs } => {
                let mut line = "crashed".to_string();
                for CrashedTab { tab, url } in tabs {
                    line.push_str(&format!(" {tab} {}", token_field(url)));
                }
                line
            }
            Self::PermissionRequest {
                tab,
                request,
                kinds,
                origin,
            } => {
                format!(
                    "permission-request {tab} {request} {} {}",
                    kinds_field(kinds),
                    one_line(origin)
                )
            }
            Self::PermissionDismissed { tab, request } => {
                format!("permission-dismissed {tab} {request}")
            }
            Self::MediaAccess { tab, video, audio } => {
                format!("media-access {tab} {} {}", flag(*video), flag(*audio))
            }
            Self::FindResult {
                tab,
                count,
                active,
                final_update,
            } => {
                format!("findresult {tab} {count} {active} {}", flag(*final_update))
            }
            Self::PdfDone { tab, ok, path } => {
                format!("pdf {tab} {} {}", flag(*ok), one_line(path))
            }
            Self::DownloadBegin {
                download,
                tab,
                total,
                url,
                name,
            } => format!(
                "dlbegin {download} {} {} {} {}",
                token_field(tab),
                total_field(*total),
                token_field(url),
                one_line(name)
            ),
            Self::DownloadUpdate {
                download,
                received,
                total,
                state,
                path,
            } => format!(
                "dlupdate {download} {received} {} {} {}",
                total_field(*total),
                state.token(),
                one_line(path)
            ),
            Self::FileDialog {
                request,
                tab,
                mode,
                accept,
                default_path,
            } => format!(
                "filedialog {request} {} {} {} {}",
                token_field(tab),
                mode.token(),
                accept_field(accept),
                one_line(default_path)
            ),
            Self::PageMessage { tab, url, message } => {
                format!("pagemsg {tab} {} {}", token_field(url), one_line(message))
            }
            Self::Devtools {
                tab,
                id,
                ok,
                result,
            } => {
                format!("devtools {tab} {id} {} {}", flag(*ok), one_line(result))
            }
            Self::DevtoolsEvent {
                tab,
                session,
                method,
                params,
            } => format!(
                "devtools-event {tab} {} {method} {}",
                session.as_deref().unwrap_or("-"),
                one_line(params)
            ),
            Self::Features { names } => format!("features {}", names.join(",")),
            Self::FormSubmitted { tab, payload } => format!("form {tab} {}", one_line(payload)),
            Self::Extensions { id, ok, result } => {
                format!("extensions {id} {} {}", flag(*ok), one_line(result))
            }
            Self::Challenge {
                tab,
                request,
                kind,
                host,
                realm,
                detail,
            } => format!(
                "challenge {tab} {request} {} {} {} {}",
                kind.token(),
                exact_field(host),
                realm
                    .as_deref()
                    .map_or_else(|| "-".to_string(), exact_field),
                one_line(detail.as_deref().unwrap_or_default())
            ),
            Self::ChallengeClosed { tab, request } => format!("challenge-closed {tab} {request}"),
            Self::DialogOpened { tab, kind, message } => {
                format!("dialog {tab} {} {}", exact_field(kind), one_line(message))
            }
            Self::DialogClosed { tab } => format!("dialog-closed {tab}"),
            Self::OsrBuffer {
                tab,
                generation,
                width,
                height,
                stride,
                slots,
                path,
            } => {
                format!(
                    "osr-buffer {tab} {generation} {width} {height} {stride} {slots} {}",
                    one_line(path)
                )
            }
            Self::OsrFrame {
                tab,
                generation,
                slot,
                damage,
            } => {
                format!(
                    "osr-frame {tab} {generation} {slot} {}",
                    osr::rects_field(damage)
                )
            }
            Self::OsrCursor { tab, cursor } => format!("osr-cursor {tab} {cursor}"),
            Self::OsrCaret { tab, rect } => format!("osr-caret {tab} {}", rect_fields(rect)),
            Self::Accelerator { tab, chord } => format!("accelerator {tab} {}", chord.token()),
            Self::Focused { tab } => format!("focused {tab}"),
            Self::QuitRequested => "quit-requested".to_string(),
            Self::OsrContextMenu {
                tab,
                request_id,
                x,
                y,
                payload_json,
            } => format!(
                "osr-context-menu {tab} {request_id} {x} {y} {}",
                exact_field(payload_json)
            ),
            Self::AdblockBlocked { tab, count, domain } => {
                format!("adblock-blocked {tab} {count} {}", exact_field(domain))
            }
        };
        format!("{EVENT_PREFIX}{body}")
    }

    /// Parses an engine stdout line; `None` for lines that are not protocol events.
    pub fn parse(line: &str) -> Option<Self> {
        let body = line
            .trim_end_matches(['\r', '\n'])
            .strip_prefix(EVENT_PREFIX)?;
        let (verb, rest) = body.split_once(' ').unwrap_or((body, ""));
        match verb {
            "created" => {
                let (parts, _) = fields(rest, 2)?;
                Some(Self::Created {
                    tab: parts[0].to_string(),
                    handle: parts[1].parse().ok()?,
                })
            }
            "popup" => {
                let (parts, tail) = fields(rest, 2)?;
                let (opener, tail) = match tail.strip_prefix(POPUP_OPENER_PREFIX) {
                    Some(tagged) => {
                        let (opener, rest) = tagged.split_once(' ').unwrap_or((tagged, ""));
                        (Some(parse_token_field(opener)), rest)
                    }
                    None => (None, tail),
                };
                let (disposition, url) = match tail.strip_prefix(POPUP_DISPOSITION_PREFIX) {
                    Some(tagged) => {
                        let (disposition, url) = tagged.split_once(' ').unwrap_or((tagged, ""));
                        (Some(parse_token_field(disposition)), url)
                    }
                    None => (None, tail),
                };
                Some(Self::Popup {
                    popup: parts[0].parse().ok()?,
                    handle: parts[1].parse().ok()?,
                    url: url.to_string(),
                    disposition,
                    opener,
                })
            }
            "address" => {
                let (parts, url) = fields(rest, 1)?;
                Some(Self::Address {
                    tab: parts[0].to_string(),
                    url: url.to_string(),
                })
            }
            "title" => {
                let (parts, title) = fields(rest, 1)?;
                Some(Self::Title {
                    tab: parts[0].to_string(),
                    title: title.to_string(),
                })
            }
            "loading" => {
                let (parts, url) = fields(rest, 4)?;
                Some(Self::Loading {
                    tab: parts[0].to_string(),
                    loading: parse_flag(parts[1])?,
                    can_go_back: parse_flag(parts[2])?,
                    can_go_forward: parse_flag(parts[3])?,
                    url: (!url.is_empty()).then(|| url.to_string()),
                })
            }
            "closed" => {
                let (parts, reason) = fields(rest, 1)?;
                Some(Self::Closed {
                    tab: parts[0].to_string(),
                    reason: ClosedReason::parse(reason.trim()),
                })
            }
            "crashed" => {
                let parts: Vec<&str> = rest.split(' ').filter(|part| !part.is_empty()).collect();
                if !parts.len().is_multiple_of(2) {
                    return None;
                }
                Some(Self::Crashed {
                    tabs: parts
                        .chunks(2)
                        .map(|pair| CrashedTab {
                            tab: pair[0].to_string(),
                            url: parse_token_field(pair[1]),
                        })
                        .collect(),
                })
            }
            "permission-request" => {
                let (parts, origin) = fields(rest, 3)?;
                Some(Self::PermissionRequest {
                    tab: parts[0].to_string(),
                    request: parts[1].parse().ok()?,
                    kinds: parse_kinds(parts[2])?,
                    origin: origin.to_string(),
                })
            }
            "permission-dismissed" => {
                let (parts, _) = fields(rest, 2)?;
                Some(Self::PermissionDismissed {
                    tab: parts[0].to_string(),
                    request: parts[1].parse().ok()?,
                })
            }
            "media-access" => {
                let (parts, _) = fields(rest, 3)?;
                Some(Self::MediaAccess {
                    tab: parts[0].to_string(),
                    video: parse_flag(parts[1])?,
                    audio: parse_flag(parts[2])?,
                })
            }
            "findresult" => {
                let (parts, _) = fields(rest, 4)?;
                Some(Self::FindResult {
                    tab: parts[0].to_string(),
                    count: parts[1].parse().ok()?,
                    active: parts[2].parse().ok()?,
                    final_update: parse_flag(parts[3])?,
                })
            }
            "pdf" => {
                let (parts, path) = fields(rest, 2)?;
                Some(Self::PdfDone {
                    tab: parts[0].to_string(),
                    ok: parse_flag(parts[1])?,
                    path: path.to_string(),
                })
            }
            "dlbegin" => {
                let (parts, name) = fields(rest, 4)?;
                Some(Self::DownloadBegin {
                    download: parts[0].parse().ok()?,
                    tab: parse_token_field(parts[1]),
                    total: parse_total(parts[2])?,
                    url: parse_token_field(parts[3]),
                    name: name.to_string(),
                })
            }
            "dlupdate" => {
                let (parts, path) = fields(rest, 4)?;
                Some(Self::DownloadUpdate {
                    download: parts[0].parse().ok()?,
                    received: parts[1].parse().ok()?,
                    total: parse_total(parts[2])?,
                    state: DownloadState::parse(parts[3])?,
                    path: path.to_string(),
                })
            }
            "filedialog" => {
                let (parts, default_path) = fields(rest, 4)?;
                Some(Self::FileDialog {
                    request: parts[0].parse().ok()?,
                    tab: parse_token_field(parts[1]),
                    mode: FileDialogMode::parse(parts[2])?,
                    accept: parse_accept(parts[3]),
                    default_path: default_path.to_string(),
                })
            }
            "pagemsg" => {
                let (parts, message) = fields(rest, 2)?;
                Some(Self::PageMessage {
                    tab: parts[0].to_string(),
                    url: parse_token_field(parts[1]),
                    message: message.to_string(),
                })
            }
            "devtools" => {
                let (parts, result) = fields(rest, 3)?;
                Some(Self::Devtools {
                    tab: parts[0].to_string(),
                    id: parts[1].parse().ok()?,
                    ok: parse_flag(parts[2])?,
                    result: result.to_string(),
                })
            }
            "devtools-event" => {
                let (parts, params) = fields(rest, 3)?;
                let session = match parts[1] {
                    "-" => None,
                    session if is_cdp_session_id(session) => Some(session.to_string()),
                    _ => return None,
                };
                Some(Self::DevtoolsEvent {
                    tab: parts[0].to_string(),
                    session,
                    method: parts[2].to_string(),
                    params: if params.is_empty() {
                        "{}".to_string()
                    } else {
                        params.to_string()
                    },
                })
            }
            "features" => Some(Self::Features {
                names: rest
                    .split(',')
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .collect(),
            }),
            "form" => {
                let (parts, payload) = fields(rest, 1)?;
                Some(Self::FormSubmitted {
                    tab: parts[0].to_string(),
                    payload: payload.to_string(),
                })
            }
            "extensions" => {
                let (parts, result) = fields(rest, 2)?;
                Some(Self::Extensions {
                    id: parts[0].parse().ok()?,
                    ok: parse_flag(parts[1])?,
                    result: result.to_string(),
                })
            }
            "challenge" => {
                let (parts, detail) = fields(rest, 5)?;
                let realm = parse_exact_field(parts[4])?;
                Some(Self::Challenge {
                    tab: parts[0].to_string(),
                    request: parts[1].parse().ok()?,
                    kind: ChallengeKind::parse(parts[2])?,
                    host: parse_exact_field(parts[3])?,
                    realm: (!realm.is_empty()).then_some(realm),
                    detail: (!detail.is_empty()).then(|| detail.to_string()),
                })
            }
            "challenge-closed" => {
                let (parts, _) = fields(rest, 2)?;
                Some(Self::ChallengeClosed {
                    tab: parts[0].to_string(),
                    request: parts[1].parse().ok()?,
                })
            }
            "dialog" => {
                let (parts, message) = fields(rest, 2)?;
                Some(Self::DialogOpened {
                    tab: parts[0].to_string(),
                    kind: parse_exact_field(parts[1])?,
                    message: message.to_string(),
                })
            }
            "dialog-closed" => {
                let (parts, _) = fields(rest, 1)?;
                Some(Self::DialogClosed {
                    tab: parts[0].to_string(),
                })
            }
            "osr-buffer" => {
                let (parts, path) = fields(rest, 6)?;
                let (width, height, stride, slots) = (
                    parts[2].parse().ok()?,
                    parts[3].parse().ok()?,
                    parts[4].parse().ok()?,
                    parts[5].parse().ok()?,
                );
                osr::BufferLayout::checked(width, height, stride, slots)?;
                (!path.is_empty()).then_some(())?;
                Some(Self::OsrBuffer {
                    tab: parts[0].to_string(),
                    generation: parts[1].parse().ok()?,
                    width,
                    height,
                    stride,
                    slots,
                    path: path.to_string(),
                })
            }
            "osr-frame" => {
                let (parts, tail) = fields(rest, 4)?;
                tail.is_empty().then_some(())?;
                Some(Self::OsrFrame {
                    tab: parts[0].to_string(),
                    generation: parts[1].parse().ok()?,
                    slot: parts[2].parse().ok()?,
                    damage: osr::parse_rects(parts[3])?,
                })
            }
            "osr-cursor" => {
                let (parts, tail) = fields(rest, 2)?;
                (tail.is_empty() && osr::is_cursor_name(parts[1])).then_some(())?;
                Some(Self::OsrCursor {
                    tab: parts[0].to_string(),
                    cursor: parts[1].to_string(),
                })
            }
            "osr-caret" => {
                let (parts, tail) = fields(rest, 5)?;
                tail.is_empty().then_some(())?;
                Some(Self::OsrCaret {
                    tab: parts[0].to_string(),
                    rect: parse_rect(&parts[1..5])?,
                })
            }
            "accelerator" => {
                let (parts, tail) = fields(rest, 2)?;
                tail.is_empty().then_some(())?;
                Some(Self::Accelerator {
                    tab: parts[0].to_string(),
                    chord: KeyChord::parse(parts[1])?,
                })
            }
            "focused" => {
                let (parts, _) = fields(rest, 1)?;
                Some(Self::Focused {
                    tab: parts[0].to_string(),
                })
            }
            "quit-requested" => rest.is_empty().then_some(Self::QuitRequested),
            "osr-context-menu" => {
                let (parts, tail) = fields(rest, 5)?;
                tail.is_empty().then_some(())?;
                if parts[4].len() > MAX_OSR_CONTEXT_MENU_WIRE_BYTES {
                    return None;
                }
                Some(Self::OsrContextMenu {
                    tab: parts[0].to_string(),
                    request_id: parts[1].parse().ok()?,
                    x: parts[2].parse().ok()?,
                    y: parts[3].parse().ok()?,
                    payload_json: parse_exact_field(parts[4])?,
                })
            }
            "adblock-blocked" => {
                let (parts, tail) = fields(rest, 3)?;
                tail.is_empty().then_some(())?;
                Some(Self::AdblockBlocked {
                    tab: parts[0].to_string(),
                    count: parts[1].parse().ok()?,
                    domain: parse_exact_field(parts[2])?,
                })
            }
            _ => None,
        }
    }
}

/// Maximum encoded wire bytes allowed for an `osr-context-menu` payload field.
pub const MAX_OSR_CONTEXT_MENU_WIRE_BYTES: usize = 128 * 1024;

/// Returns `true` when `payload_json` fits within [`MAX_OSR_CONTEXT_MENU_WIRE_BYTES`] after wire
/// encoding so the engine can cancel oversized menus instead of orphaning CEF callbacks.
pub fn osr_context_menu_fits(payload_json: &str) -> bool {
    exact_field(payload_json).len() <= MAX_OSR_CONTEXT_MENU_WIRE_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect() -> Rect {
        Rect {
            x: -4,
            y: 20,
            width: 800,
            height: 600,
        }
    }

    #[test]
    fn every_command_survives_a_round_trip() {
        let tab = "3ae2a12b-a92f:x.y_z".to_string();
        let commands = [
            Command::Open {
                tab: tab.clone(),
                rect: rect(),
                visible: true,
                url: "https://example.com/a b?q=1".into(),
                sub_profile: None,
            },
            Command::Open {
                tab: tab.clone(),
                rect: rect(),
                visible: false,
                url: "https://example.com/isolated".into(),
                sub_profile: Some("subprofile:default:qa-1".into()),
            },
            Command::Adopt {
                tab: tab.clone(),
                popup: 7,
            },
            Command::Bounds {
                tab: tab.clone(),
                rect: rect(),
            },
            Command::Show { tab: tab.clone() },
            Command::Hide { tab: tab.clone() },
            Command::Raise,
            Command::Close { tab: tab.clone() },
            Command::Navigate {
                tab: tab.clone(),
                url: "https://example.com/".into(),
            },
            Command::Back { tab: tab.clone() },
            Command::Forward { tab: tab.clone() },
            Command::Reload {
                tab: tab.clone(),
                ignore_cache: true,
            },
            Command::Raise,
            Command::Permission {
                request: u64::MAX,
                allow: true,
            },
            Command::Permission {
                request: 0,
                allow: false,
            },
            Command::Devtools {
                tab: tab.clone(),
                id: 42,
                method: "Runtime.evaluate".into(),
                params: r#"{"expression":"document.title + ' x'","returnByValue":true}"#.into(),
            },
            Command::SessionDevtools {
                tab: tab.clone(),
                id: 43,
                session: "8E3C0D4F9A2B".into(),
                method: "Runtime.evaluate".into(),
                params: r#"{"expression":"1","contextId":7}"#.into(),
            },
            Command::ImportCookies {
                path: "/data/browser-cef/default/ferryx import.tsv".into(),
            },
            Command::Focus {
                tab: tab.clone(),
                address: true,
            },
            Command::Focus {
                tab: tab.clone(),
                address: false,
            },
            Command::Appearance {
                dark: true,
                system: false,
                background: Some("#1e1e1e".into()),
            },
            Command::Appearance {
                dark: false,
                system: true,
                background: None,
            },
            Command::ShowDevTools { tab: tab.clone() },
            Command::AnswerChallenge {
                request: u64::MAX,
                answer: ChallengeAnswer::Proceed,
            },
            Command::AnswerChallenge {
                request: 0,
                answer: ChallengeAnswer::Cancel,
            },
            Command::AnswerChallenge {
                request: 9,
                answer: ChallengeAnswer::Credentials {
                    user: "me@corp".into(),
                    password: "hunter2".into(),
                },
            },
        ];
        for command in commands {
            assert_eq!(Command::parse(&command.to_line()), Some(command));
        }
    }

    #[test]
    fn a_challenge_answer_debug_hides_the_password() {
        let answer = ChallengeAnswer::Credentials {
            user: "me@corp".into(),
            password: "hunter2".into(),
        };
        let command = Command::AnswerChallenge {
            request: 9,
            answer: answer.clone(),
        };
        for debug in [
            format!("{answer:?}"),
            format!("{command:?}"),
            format!("{command:#?}"),
        ] {
            assert!(!debug.contains("hunter2"), "{debug}");
            assert!(debug.contains("me@corp"), "{debug}");
        }
    }

    #[test]
    fn an_appearance_line_without_the_system_flag_still_parses() {
        assert_eq!(
            Command::parse("appearance 1 #1e1e1e"),
            Some(Command::Appearance {
                dark: true,
                system: false,
                background: Some("#1e1e1e".into())
            })
        );
        assert_eq!(Command::parse("appearance 1 - x"), None);
    }

    #[test]
    fn credentials_with_spaces_percent_signs_and_line_breaks_survive() {
        let tricky = [
            ("DOMAIN\\me you", "100% sure\nreally\r\n"),
            ("", ""),
            ("-", "%2D"),
            (" ", "\t"),
            ("élève", "密碼 %zz"),
        ];
        for (user, password) in tricky {
            let command = Command::AnswerChallenge {
                request: 3,
                answer: ChallengeAnswer::Credentials {
                    user: user.into(),
                    password: password.into(),
                },
            };
            let line = command.to_line();
            assert!(!line.contains(['\n', '\r']), "{line:?}");
            assert_eq!(Command::parse(&line), Some(command));
        }
    }

    #[test]
    fn challenge_lines_with_a_bad_kind_or_action_are_refused() {
        assert_eq!(
            Event::parse("@ferryx challenge b1 4 telepathy a.test - "),
            None
        );
        assert_eq!(Event::parse("@ferryx challenge b1 x cert a.test - "), None);
        assert_eq!(
            Event::parse("@ferryx challenge b1 4 auth a.test %zz "),
            None
        );
        assert_eq!(Event::parse("@ferryx challenge b1 4 auth"), None);
        assert_eq!(Event::parse("@ferryx challenge-closed b1 x"), None);
        assert_eq!(Command::parse("challenge 4 maybe"), None);
        assert_eq!(Command::parse("challenge x proceed"), None);
        assert_eq!(Command::parse("challenge 4 proceed now"), None);
        assert_eq!(Command::parse("challenge 4 creds onlyuser"), None);
        assert_eq!(Command::parse("challenge 4 creds a b c"), None);
        assert_eq!(Command::parse("challenge 4 creds a%2 b"), None);
        assert_eq!(Command::parse("challenge 4 creds a %FF"), None);
        assert_eq!(Command::parse("challenge 4 creds a %+1"), None);
    }

    #[test]
    fn every_event_survives_a_round_trip() {
        let tab = "b1".to_string();
        let events = [
            Event::Created {
                tab: tab.clone(),
                handle: 132_456,
            },
            Event::Popup {
                popup: 3,
                handle: 0,
                url: "chrome://newtab/".into(),
                disposition: None,
                opener: None,
            },
            Event::Popup {
                popup: 4,
                handle: 9,
                url: "https://a.test/x".into(),
                disposition: Some("new_background_tab".into()),
                opener: None,
            },
            Event::Popup {
                popup: 5,
                handle: 9,
                url: "https://a.test/y".into(),
                disposition: Some("new_popup".into()),
                opener: Some("b1".into()),
            },
            Event::Popup {
                popup: 6,
                handle: 0,
                url: "https://a.test/z".into(),
                disposition: None,
                opener: Some("b2".into()),
            },
            Event::Crashed { tabs: Vec::new() },
            Event::Crashed {
                tabs: vec![
                    CrashedTab {
                        tab: "b1".into(),
                        url: "https://a.test/".into(),
                    },
                    CrashedTab {
                        tab: "b2".into(),
                        url: String::new(),
                    },
                ],
            },
            Event::Address {
                tab: tab.clone(),
                url: "https://a.test/".into(),
            },
            Event::Title {
                tab: tab.clone(),
                title: "Inbox (3) - mail".into(),
            },
            Event::Loading {
                tab: tab.clone(),
                loading: false,
                can_go_back: true,
                can_go_forward: false,
                url: None,
            },
            Event::Loading {
                tab: tab.clone(),
                loading: true,
                can_go_back: false,
                can_go_forward: false,
                url: Some("https://a.test/a b?q=1".into()),
            },
            Event::PermissionRequest {
                tab: tab.clone(),
                request: 42,
                kinds: vec![PermissionKind::Camera, PermissionKind::Microphone],
                origin: "https://meet.example.com:8443".into(),
            },
            Event::PermissionRequest {
                tab: tab.clone(),
                request: 43,
                kinds: PermissionKind::ALL.to_vec(),
                origin: "https://a.test".into(),
            },
            Event::PermissionDismissed {
                tab: tab.clone(),
                request: 42,
            },
            Event::MediaAccess {
                tab: tab.clone(),
                video: true,
                audio: false,
            },
            Event::Devtools {
                tab: tab.clone(),
                id: 9,
                ok: true,
                result: r#"{"result":{"type":"string","value":"a b"}}"#.into(),
            },
            Event::Devtools {
                tab: tab.clone(),
                id: 10,
                ok: false,
                result: r#"{"message":"no browser"}"#.into(),
            },
            Event::DevtoolsEvent {
                tab: tab.clone(),
                session: None,
                method: "Network.requestWillBeSent".into(),
                params: r#"{"requestId":"1.2","request":{"url":"https://a.test/x y"}}"#.into(),
            },
            Event::DevtoolsEvent {
                tab: tab.clone(),
                session: Some("A1B2C3".into()),
                method: "Target.attachedToTarget".into(),
                params: r#"{"sessionId":"D4","targetInfo":{"type":"iframe"}}"#.into(),
            },
            Event::Features {
                names: ENGINE_FEATURES
                    .iter()
                    .map(|name| name.to_string())
                    .collect(),
            },
            Event::Features { names: Vec::new() },
            Event::Challenge {
                tab: tab.clone(),
                request: 5,
                kind: ChallengeKind::Certificate,
                host: "self-signed.badssl.com".into(),
                realm: None,
                detail: Some("ERR_CERT_AUTHORITY_INVALID; self-signed.badssl.com".into()),
            },
            Event::Challenge {
                tab: tab.clone(),
                request: 6,
                kind: ChallengeKind::Credentials,
                host: "intranet.test:8080".into(),
                realm: Some("Staff only, 100% private".into()),
                detail: None,
            },
            Event::Challenge {
                tab: tab.clone(),
                request: 7,
                kind: ChallengeKind::Proxy,
                host: "proxy.corp:3128".into(),
                realm: Some("-".into()),
                detail: None,
            },
            Event::ChallengeClosed {
                tab: tab.clone(),
                request: 7,
            },
            Event::DialogOpened {
                tab: tab.clone(),
                kind: "confirm".into(),
                message: "Leave this page? 100% sure".into(),
            },
            Event::DialogOpened {
                tab: tab.clone(),
                kind: "alert".into(),
                message: String::new(),
            },
            Event::DialogClosed { tab: tab.clone() },
            Event::Closed {
                tab: tab.clone(),
                reason: ClosedReason::CreateFailed,
            },
            Event::Closed {
                tab: tab.clone(),
                reason: ClosedReason::EngineExited,
            },
            Event::Closed {
                tab: tab.clone(),
                reason: ClosedReason::Page,
            },
            Event::Focused { tab },
            Event::QuitRequested,
        ];
        for event in events {
            assert_eq!(Event::parse(&event.to_line()), Some(event));
        }
    }

    /// R6: a loading line from engine `156.2.0-ferryx.1` (no URL) still parses, and the new
    /// line keeps the four fields an older Ferryx parser reads first.
    #[test]
    fn a_loading_line_carries_the_main_frame_url_and_old_lines_still_parse() {
        assert_eq!(
            Event::parse("@ferryx loading b1 0 1 0"),
            Some(Event::Loading {
                tab: "b1".into(),
                loading: false,
                can_go_back: true,
                can_go_forward: false,
                url: None
            })
        );
        let event = Event::Loading {
            tab: "b1".into(),
            loading: false,
            can_go_back: true,
            can_go_forward: false,
            url: Some("https://a.test/next".into()),
        };
        assert_eq!(
            event.to_line(),
            "@ferryx loading b1 0 1 0 https://a.test/next"
        );
        assert_eq!(Event::parse(&event.to_line()), Some(event));
    }

    /// A closed line from an engine that predates the reason is a plain close, a plain close
    /// still writes the old line, and an unknown reason from a newer engine closes the tab.
    #[test]
    fn a_closed_line_carries_why_and_old_lines_still_parse() {
        assert_eq!(
            Event::parse("@ferryx closed b1"),
            Some(Event::Closed {
                tab: "b1".into(),
                reason: ClosedReason::Page
            })
        );
        assert_eq!(
            Event::Closed {
                tab: "b1".into(),
                reason: ClosedReason::Page
            }
            .to_line(),
            "@ferryx closed b1"
        );
        assert_eq!(
            Event::Closed {
                tab: "b1".into(),
                reason: ClosedReason::CreateFailed
            }
            .to_line(),
            "@ferryx closed b1 create-failed"
        );
        assert_eq!(
            Event::parse("@ferryx closed b1 future-reason"),
            Some(Event::Closed {
                tab: "b1".into(),
                reason: ClosedReason::Page
            })
        );
    }

    #[test]
    fn an_empty_title_and_a_line_break_in_a_title_stay_on_one_line() {
        let empty = Event::Title {
            tab: "b1".into(),
            title: String::new(),
        };
        assert_eq!(Event::parse(&empty.to_line()), Some(empty));
        let broken = Event::Title {
            tab: "b1".into(),
            title: "a\nb".into(),
        };
        assert!(!broken.to_line().contains('\n'));
        assert_eq!(
            Event::parse(&broken.to_line()),
            Some(Event::Title {
                tab: "b1".into(),
                title: "a b".into()
            })
        );
    }

    #[test]
    fn lines_without_the_prefix_or_with_bad_fields_are_ignored() {
        assert_eq!(Event::parse("launch browser process"), None);
        assert_eq!(Event::parse("@ferryx created b1 not-a-number"), None);
        assert_eq!(Event::parse("@ferryx loading b1 1 2 0"), None);
        assert_eq!(Event::parse("@ferryx unknown b1"), None);
        assert_eq!(Command::parse("open b1 0 0 800"), None);
        assert_eq!(Command::parse("show"), None);
        assert_eq!(Command::parse("dance b1"), None);
        assert_eq!(Command::parse("permission 7 yes"), None);
        assert_eq!(Command::parse("permission x 1"), None);
        assert_eq!(
            Event::parse("@ferryx permission-request b1 7 camera,teleport https://a.test"),
            None
        );
        assert_eq!(Event::parse("@ferryx media-access b1 1"), None);
        assert_eq!(Event::parse("@ferryx crashed b1"), None);
        assert_eq!(Command::parse("appearance maybe -"), None);
        assert_eq!(Command::parse("showdevtools"), None);
        assert_eq!(
            Event::parse("@ferryx popup 1 0 https://a.test/"),
            Some(Event::Popup {
                popup: 1,
                handle: 0,
                url: "https://a.test/".into(),
                disposition: None,
                opener: None
            })
        );
    }

    #[test]
    fn a_crlf_line_from_a_windows_pipe_parses() {
        assert_eq!(
            Event::parse("@ferryx closed b1\r\n"),
            Some(Event::Closed {
                tab: "b1".into(),
                reason: ClosedReason::Page
            })
        );
        assert_eq!(
            Command::parse("hide b1\r"),
            Some(Command::Hide { tab: "b1".into() })
        );
    }

    #[test]
    fn every_system_command_survives_a_round_trip() {
        let tab = "b1".to_string();
        let commands = [
            Command::Find {
                tab: tab.clone(),
                query: "two  words ".trim_end().into(),
                forward: false,
                match_case: true,
                find_next: true,
            },
            Command::StopFind {
                tab: tab.clone(),
                clear_selection: true,
            },
            Command::Zoom {
                tab: tab.clone(),
                percent: 125,
            },
            Command::Print { tab: tab.clone() },
            Command::PrintPdf {
                tab: tab.clone(),
                path: "/Users/me/My Docs/page.pdf".into(),
            },
            Command::PrintPdfWithOptions {
                tab: tab.clone(),
                path: "/Users/me/My Docs/landscape.pdf".into(),
                options: PrintPdfOptions {
                    format: Some("A4".into()),
                    landscape: true,
                    print_background: false,
                },
            },
            Command::PrintPdfWithOptions {
                tab: tab.clone(),
                path: "/tmp/default.pdf".into(),
                options: PrintPdfOptions::default(),
            },
            Command::DownloadPath {
                download: 4,
                path: "C:\\Users\\me\\Downloads\\a b.zip".into(),
            },
            Command::DownloadPath {
                download: 4,
                path: String::new(),
            },
            Command::DownloadControl {
                download: 4,
                action: DownloadAction::Pause,
            },
            Command::DownloadControl {
                download: 4,
                action: DownloadAction::Resume,
            },
            Command::DownloadControl {
                download: 4,
                action: DownloadAction::Cancel,
            },
            Command::FileChosen {
                request: 9,
                paths: vec!["/tmp/a b.png".into(), "/tmp/c.txt".into()],
            },
            Command::FileChosen {
                request: 9,
                paths: Vec::new(),
            },
            Command::NotificationPermission {
                tab,
                state: PagePermission::Granted,
            },
        ];
        for command in commands {
            assert_eq!(Command::parse(&command.to_line()), Some(command));
        }
    }

    #[test]
    fn every_system_event_survives_a_round_trip() {
        let tab = "b1".to_string();
        let events = [
            Event::FindResult {
                tab: tab.clone(),
                count: 12,
                active: 3,
                final_update: true,
            },
            Event::PdfDone {
                tab: tab.clone(),
                ok: true,
                path: "/tmp/My Page.pdf".into(),
            },
            Event::PdfDone {
                tab: tab.clone(),
                ok: false,
                path: String::new(),
            },
            Event::DownloadBegin {
                download: 7,
                tab: tab.clone(),
                total: Some(1 << 33),
                url: "https://a.test/f?x=1".into(),
                name: "My File (1).zip".into(),
            },
            Event::DownloadBegin {
                download: 8,
                tab: String::new(),
                total: None,
                url: String::new(),
                name: "x".into(),
            },
            Event::DownloadUpdate {
                download: 7,
                received: 1024,
                total: None,
                state: DownloadState::Paused,
                path: "/tmp/My File (1).zip".into(),
            },
            Event::DownloadUpdate {
                download: 7,
                received: 0,
                total: Some(10),
                state: DownloadState::Failed(DownloadFailure::DiskFull),
                path: String::new(),
            },
            Event::FileDialog {
                request: 2,
                tab: tab.clone(),
                mode: FileDialogMode::OpenMultiple,
                accept: vec![".png".into(), "image/*".into()],
                default_path: "/tmp/a b".into(),
            },
            Event::FileDialog {
                request: 3,
                tab: tab.clone(),
                mode: FileDialogMode::Save,
                accept: Vec::new(),
                default_path: String::new(),
            },
            Event::PageMessage {
                tab,
                url: "https://mail.test/inbox".into(),
                message: r#"{"op":"show","title":"New mail","body":"Hi there"}"#.into(),
            },
        ];
        for event in events {
            assert_eq!(Event::parse(&event.to_line()), Some(event));
        }
    }

    #[test]
    fn a_url_with_spaces_stays_one_field_and_bad_system_lines_are_ignored() {
        let event = Event::DownloadBegin {
            download: 1,
            tab: "b1".into(),
            total: None,
            url: "https://a.test/a b".into(),
            name: "a b".into(),
        };
        assert_eq!(
            Event::parse(&event.to_line()),
            Some(Event::DownloadBegin {
                download: 1,
                tab: "b1".into(),
                total: None,
                url: "https://a.test/a%20b".into(),
                name: "a b".into(),
            })
        );
        assert_eq!(
            Event::parse("@ferryx dlupdate 1 5 -1 exploded /tmp/x"),
            None
        );
        assert_eq!(Event::parse("@ferryx filedialog 1 b1 sideways - "), None);
        assert_eq!(Command::parse("dlctl 1 rewind"), None);
        assert_eq!(Command::parse("printpdf b1"), None);
        assert_eq!(Command::parse("zoom b1 big"), None);
    }

    #[test]
    fn the_notification_shim_carries_the_post_function() {
        let shim = notification_shim("window.__post");
        assert!(!shim.contains(NOTIFICATION_POST_PLACEHOLDER));
        assert!(shim.contains("window.__post"));
        assert_eq!(
            notification_permission_script(PagePermission::Denied),
            "window.__ferryxNotificationPermission && window.__ferryxNotificationPermission('denied')"
        );
    }

    #[test]
    fn a_devtools_call_without_params_gets_an_empty_object_and_a_bad_id_is_refused() {
        assert_eq!(
            Command::parse("devtools b1 3 Page.captureScreenshot"),
            Some(Command::Devtools {
                tab: "b1".into(),
                id: 3,
                method: "Page.captureScreenshot".into(),
                params: "{}".into(),
            })
        );
        assert_eq!(Command::parse("devtools b1 x Page.enable {}"), None);
        assert_eq!(Event::parse("@ferryx devtools b1 3 2 {}"), None);
    }

    #[test]
    fn session_calls_and_events_refuse_a_session_id_that_is_not_a_plain_token() {
        assert_eq!(
            Command::parse("sdevtools b1 3 S-1 Page.getFrameTree"),
            Some(Command::SessionDevtools {
                tab: "b1".into(),
                id: 3,
                session: "S-1".into(),
                method: "Page.getFrameTree".into(),
                params: "{}".into(),
            })
        );
        assert_eq!(Command::parse(r#"sdevtools b1 3 a"b Page.enable {}"#), None);
        assert_eq!(
            Event::parse(r#"@ferryx devtools-event b1 {x} Network.loadingFinished {}"#),
            None
        );
        assert!(!is_cdp_session_id(&"a".repeat(129)));
        assert!(is_forwarded_cdp_event("Network.responseReceived"));
        assert!(!is_forwarded_cdp_event("Network.dataReceived"));
        assert!(!is_forwarded_cdp_event("Runtime.consoleAPICalled"));
        assert!(is_forwarded_binding(MEDIA_FALLBACK_BINDING));
        assert!(is_forwarded_binding(ELEMENT_PICK_BINDING));
        assert!(!is_forwarded_binding(VAULT_BINDING_NAME));
        // An engine that predates features prints none; an empty line is no features.
        assert_eq!(
            Event::parse("@ferryx features"),
            Some(Event::Features { names: Vec::new() })
        );
    }

    #[test]
    fn vault_fill_and_form_lines_round_trip_on_one_line() {
        let fill = Command::Fill {
            tab: "b1".into(),
            script: "(() => { return 'a b'; })()".into(),
        };
        assert_eq!(Command::parse(&fill.to_line()), Some(fill));
        let form = Event::FormSubmitted {
            tab: "b1".into(),
            payload: r#"{"v":1,"kind":"formSubmitted","origin":"https://a.test","username":"u v","password":"p\nq"}"#.into(),
        };
        assert!(!form.to_line().contains('\n'));
        assert_eq!(Event::parse(&form.to_line()), Some(form));
        assert_eq!(Command::parse("fill"), None);
    }

    #[test]
    fn media_session_source_is_one_function_and_carries_both_forms() {
        assert!(MEDIA_SESSION_SOURCE.contains("function (post)"));
        assert!(!MEDIA_SESSION_SOURCE.contains("(() => {"));
        // Read-only towards the page: no eval, no page-global writes beyond the install flag.
        assert!(!MEDIA_SESSION_SOURCE.contains("eval("));
        assert!(!MEDIA_SESSION_SOURCE.contains("new Function"));
        assert!(MEDIA_SESSION_SOURCE.contains("navigator.mediaSession.metadata"));
        assert!(MEDIA_SESSION_SOURCE.contains("MAX_REPORTS_PER_SECOND = 2"));
        assert!(MEDIA_SESSION_SOURCE.contains("querySelectorAll('audio,video')"));

        let push = media_reporter_script("post");
        assert!(push.contains("function (post)"));
        assert!(push.contains(")(post);"));
        let pull = media_snapshot_script();
        assert!(pull.ends_with(")(null)"));
    }

    #[test]
    fn json_string_escapes_quotes_controls_and_line_separators() {
        assert_eq!(
            json_string("a\"b\\c\nd\u{1}\u{2028}"),
            r#""a\"b\\c\nd\u0001\u2028""#
        );
        assert!(VAULT_CAPTURE_SCRIPT.contains("formSubmitted"));
    }

    const EXTENSION: &str = "cjpalhdlnbpafiamejdnhcphjbkeiagm";

    #[test]
    fn every_extension_call_and_answer_survives_a_round_trip() {
        let calls = [
            ExtensionCall::List,
            ExtensionCall::SetEnabled {
                extension: EXTENSION.into(),
                enabled: false,
            },
            ExtensionCall::SetEnabled {
                extension: EXTENSION.into(),
                enabled: true,
            },
            ExtensionCall::Remove {
                extension: EXTENSION.into(),
            },
            ExtensionCall::Pin {
                extension: EXTENSION.into(),
                pinned: true,
            },
        ];
        for (id, call) in (1u32..).zip(calls) {
            let command = Command::Extensions { id, call };
            assert_eq!(Command::parse(&command.to_line()), Some(command));
        }
        let answers = [
            Event::Extensions {
                id: 1,
                ok: true,
                result: r#"[{"id":"a","name":"A b"}]"#.into(),
            },
            Event::Extensions {
                id: 2,
                ok: false,
                result: r#"{"message":"cancelled"}"#.into(),
            },
        ];
        for answer in answers {
            assert!(!answer.to_line().contains('\n'));
            assert_eq!(Event::parse(&answer.to_line()), Some(answer));
        }
    }

    #[test]
    fn extension_lines_with_bad_ids_or_fields_are_refused() {
        assert!(is_extension_id(EXTENSION));
        assert!(!is_extension_id("qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq"));
        assert!(!is_extension_id(&EXTENSION[..31]));
        assert_eq!(Command::parse("extensions 1 remove ../../etc"), None);
        assert_eq!(
            Command::parse(&format!("extensions 1 remove {}", EXTENSION.to_uppercase())),
            None
        );
        assert_eq!(
            Command::parse(&format!("extensions 1 enable {EXTENSION} yes")),
            None
        );
        assert_eq!(
            Command::parse(&format!("extensions 1 pin {EXTENSION}")),
            None
        );
        assert_eq!(
            Command::parse(&format!("extensions 1 remove {EXTENSION} extra")),
            None
        );
        assert_eq!(Command::parse("extensions x list"), None);
        assert_eq!(Command::parse("extensions 1 list extra"), None);
        assert_eq!(Command::parse("extensions 1 dance"), None);
        assert_eq!(Command::parse("extensions 1"), None);
        assert_eq!(Event::parse("@ferryx extensions 1 2 []"), None);
        assert_eq!(Event::parse("@ferryx extensions x 1 []"), None);
    }

    #[test]
    fn focused_event_round_trips_and_tolerates_forward_fields() {
        let focused = Event::Focused { tab: "b1".into() };
        assert_eq!(focused.to_line(), "@ferryx focused b1");
        assert_eq!(Event::parse(&focused.to_line()), Some(focused.clone()));
        assert_eq!(
            Event::parse("@ferryx focused b1 future-flag"),
            Some(focused)
        );
        assert_eq!(Event::parse("@ferryx focused"), None);
    }

    #[test]
    fn off_screen_commands_survive_a_round_trip() {
        let tab = "osr-1".to_string();
        let commands = [
            Command::OsrScale {
                tab: tab.clone(),
                scale_permille: 1250,
            },
            Command::OsrRelease {
                tab: tab.clone(),
                generation: 3,
                slot: 2,
            },
            Command::OsrMouse {
                tab: tab.clone(),
                action: MouseAction::Down,
                x: -3,
                y: 40,
                button: MouseButton::Left,
                clicks: 2,
                modifiers: osr::modifiers::SHIFT | osr::modifiers::LEFT_BUTTON,
            },
            Command::OsrMouse {
                tab: tab.clone(),
                action: MouseAction::Leave,
                x: 0,
                y: 0,
                button: MouseButton::None,
                clicks: 0,
                modifiers: 0,
            },
            Command::OsrWheel {
                tab: tab.clone(),
                x: 10,
                y: 20,
                delta_x: 0,
                delta_y: -120,
                modifiers: osr::modifiers::CONTROL,
            },
            Command::OsrKey {
                tab: tab.clone(),
                action: KeyAction::Down,
                key_code: 13,
                native_code: 36,
                character: 13,
                modifiers: 0,
            },
            Command::OsrKey {
                tab: tab.clone(),
                action: KeyAction::Char,
                key_code: 0,
                native_code: 0,
                character: 0xAC00,
                modifiers: 0,
            },
            Command::OsrIme {
                tab: tab.clone(),
                action: ImeAction::Set {
                    text: "한 글 ".into(),
                    start: 1,
                    end: 3,
                },
            },
            Command::OsrIme {
                tab: tab.clone(),
                action: ImeAction::Set {
                    text: String::new(),
                    start: 0,
                    end: 0,
                },
            },
            Command::OsrIme {
                tab: tab.clone(),
                action: ImeAction::Commit {
                    text: "100% done".into(),
                },
            },
            Command::OsrIme {
                tab: tab.clone(),
                action: ImeAction::Finish,
            },
            Command::OsrIme {
                tab: tab.clone(),
                action: ImeAction::Cancel,
            },
            Command::OsrFocus {
                tab: tab.clone(),
                focused: true,
            },
            Command::OsrFocus {
                tab: tab.clone(),
                focused: false,
            },
            Command::Accelerators { chords: Vec::new() },
            Command::Accelerators {
                chords: vec![
                    KeyChord::new(0x48, MODIFIER_COMMAND | MODIFIER_SHIFT),
                    KeyChord::new(0x4C, MODIFIER_CONTROL | MODIFIER_SHIFT),
                ],
            },
            Command::OsrContextMenuSelect {
                tab: tab.clone(),
                request_id: 42,
                command_id: Some(110),
            },
            Command::OsrContextMenuSelect {
                tab,
                request_id: 43,
                command_id: None,
            },
        ];
        for command in commands {
            assert_eq!(Command::parse(&command.to_line()), Some(command));
        }
    }

    #[test]
    fn malformed_off_screen_commands_are_refused() {
        for line in [
            "osr-scale t 0",
            "osr-scale t 99999",
            "osr-scale t 1000 x",
            "osr-release t 1",
            "osr-mouse t hover 1 2 left 1 0",
            "osr-mouse t down 1 2 thumb 1 0",
            "osr-mouse t down 1 2 left 1",
            "osr-wheel t 1 2 3 4",
            "osr-key t press 1 2 3 0",
            "osr-key t char 0 0 70000 0",
            "osr-ime t set 1 2",
            "osr-ime t commit a b",
            "osr-ime t finish now",
            "osr-ime t abort",
            "osr-focus t 2",
            "osr-context-menu-select t 1",
            "osr-context-menu-select t bad cancel",
            "osr-context-menu-select t 1 not-an-int",
        ] {
            assert_eq!(Command::parse(line), None, "{line:?}");
        }
        // Unknown modifier bits from the wire are dropped, not passed to CEF.
        assert_eq!(
            Command::parse("osr-wheel t 1 2 3 4 4294967295"),
            Some(Command::OsrWheel {
                tab: "t".into(),
                x: 1,
                y: 2,
                delta_x: 3,
                delta_y: 4,
                modifiers: osr::modifiers::KNOWN
            })
        );
    }

    #[test]
    fn off_screen_events_survive_a_round_trip() {
        let tab = "osr-1".to_string();
        let events = [
            Event::OsrBuffer {
                tab: tab.clone(),
                generation: 7,
                width: 1280,
                height: 720,
                stride: 5120,
                slots: osr::SLOT_COUNT,
                path: "/run/user/1000/ferryx-osr-41 a".into(),
            },
            Event::OsrFrame {
                tab: tab.clone(),
                generation: 7,
                slot: 1,
                damage: vec![],
            },
            Event::OsrFrame {
                tab: tab.clone(),
                generation: 7,
                slot: 0,
                damage: vec![
                    Rect {
                        x: 0,
                        y: 0,
                        width: 10,
                        height: 10,
                    },
                    Rect {
                        x: 40,
                        y: 2,
                        width: 1,
                        height: 1,
                    },
                ],
            },
            Event::OsrCursor {
                tab: tab.clone(),
                cursor: "ew-resize".into(),
            },
            Event::OsrCaret {
                tab: tab.clone(),
                rect: Rect {
                    x: 4,
                    y: 90,
                    width: 1,
                    height: 18,
                },
            },
            Event::Accelerator {
                tab: tab.clone(),
                chord: KeyChord::new(0x45, MODIFIER_COMMAND | MODIFIER_SHIFT),
            },
            Event::OsrContextMenu {
                tab,
                request_id: 9,
                x: 120,
                y: 240,
                payload_json: r#"[{"kind":"item","id":"110","label":"Copy Image","enabled":true}]"#
                    .into(),
            },
        ];
        for event in events {
            assert_eq!(Event::parse(&event.to_line()), Some(event));
        }
    }

    #[test]
    fn malformed_off_screen_events_are_refused() {
        for line in [
            // A stride shorter than a row, an empty frame, no path.
            "@ferryx osr-buffer t 1 100 100 399 3 /run/x",
            "@ferryx osr-buffer t 1 0 100 400 3 /run/x",
            "@ferryx osr-buffer t 1 100 100 400 3",
            "@ferryx osr-frame t 1 0 1,2,3",
            "@ferryx osr-frame t 1 0 - extra",
            "@ferryx osr-cursor t url(evil)",
            "@ferryx osr-caret t 1 2 3",
            "@ferryx osr-context-menu t 1 10 20",
            "@ferryx osr-context-menu t bad 10 20 []",
            "@ferryx osr-context-menu t 1 10 20 %ZZ",
        ] {
            assert_eq!(Event::parse(line), None, "{line:?}");
        }
        let huge = format!(
            "@ferryx osr-context-menu t 1 10 20 {}",
            "a".repeat(128 * 1024 + 1)
        );
        assert_eq!(Event::parse(&huge), None);
    }

    #[test]
    fn adblock_sub_profile_and_pdf_options_round_trip_and_stay_backwards_compatible() {
        // Legacy `open` wire format without `subprofile=` stays byte-identical.
        let legacy_open = Command::Open {
            tab: "b1".into(),
            rect: rect(),
            visible: true,
            url: "https://example.com/".into(),
            sub_profile: None,
        };
        assert_eq!(
            legacy_open.to_line(),
            "open b1 -4 20 800 600 1 https://example.com/"
        );
        assert_eq!(Command::parse(&legacy_open.to_line()), Some(legacy_open));

        // Sub-profile open carries `subprofile=<token>` before URL.
        let isolated = Command::Open {
            tab: "b2".into(),
            rect: rect(),
            visible: false,
            url: "https://example.com/a b".into(),
            sub_profile: Some("subprofile:default:work-1".into()),
        };
        let isolated_line = isolated.to_line();
        assert!(isolated_line.contains("subprofile=subprofile:default:work-1 "));
        assert_eq!(Command::parse(&isolated_line), Some(isolated));
        assert_eq!(Command::parse("open b2 0 0 100 100 1 subprofile=- https://a.test/"), None);

        // AdblockConfig command round-trips with populated, exception, and empty lists.
        for cfg in [
            Command::AdblockConfig {
                enabled: true,
                blocked_domains: vec!["doubleclick.net".into(), "taboola.com".into()],
                allowed_hosts: vec!["trusted.example.com".into()],
                exception_domains: Vec::new(),
            },
            Command::AdblockConfig {
                enabled: true,
                blocked_domains: vec!["doubleclick.net".into()],
                allowed_hosts: vec!["trusted.example.com".into()],
                exception_domains: vec!["allowed.doubleclick.net".into()],
            },
            Command::AdblockConfig {
                enabled: false,
                blocked_domains: Vec::new(),
                allowed_hosts: Vec::new(),
                exception_domains: Vec::new(),
            },
        ] {
            let line = cfg.to_line();
            assert!(!line.contains('\n'));
            assert_eq!(Command::parse(&line), Some(cfg));
        }
        // Legacy 3-field adblock-config line without exception_domains parses cleanly.
        assert_eq!(
            Command::parse("adblock-config 1 doubleclick.net trusted.example.com"),
            Some(Command::AdblockConfig {
                enabled: true,
                blocked_domains: vec!["doubleclick.net".into()],
                allowed_hosts: vec!["trusted.example.com".into()],
                exception_domains: Vec::new(),
            })
        );
        assert_eq!(Command::parse("adblock-config 2 - -"), None);
        assert_eq!(Command::parse("adblock-config 1 -"), None);
        assert_eq!(Command::parse("adblock-config 1 a,,b -"), None);
        assert_eq!(Command::parse("adblock-config 1 - - a,,b"), None);
        assert_eq!(Command::parse("adblock-config 1 - - ok extra"), None);

        // Protocol feature list includes sub-profiles, printpdf-opts, and adblock.
        assert!(ENGINE_FEATURES.contains(&FEATURE_SUB_PROFILES));
        assert!(ENGINE_FEATURES.contains(&FEATURE_PRINT_PDF_OPTIONS));
        assert!(ENGINE_FEATURES.contains(&FEATURE_ADBLOCK));

        // AdblockBlocked event round-trips and refuses malformed lines.
        let blocked = Event::AdblockBlocked {
            tab: "b1".into(),
            count: 7,
            domain: "doubleclick.net".into(),
        };
        assert_eq!(
            blocked.to_line(),
            "@ferryx adblock-blocked b1 7 doubleclick.net"
        );
        assert_eq!(Event::parse(&blocked.to_line()), Some(blocked));
        assert_eq!(Event::parse("@ferryx adblock-blocked b1 nope a.test"), None);
        assert_eq!(Event::parse("@ferryx adblock-blocked b1 1 a.test extra"), None);

        // PrintPdfWithOptions malformed lines are refused.
        assert_eq!(Command::parse("printpdf-opts b1 A4 1 1"), None);
        assert_eq!(Command::parse("printpdf-opts b1 A4 2 1 /tmp/a.pdf"), None);
    }
}
