use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl LogicalRect {
    pub fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width >= 0.0
            && self.height >= 0.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BrowserProfileId {
    Default,
    Private,
    Named(String),
}

impl BrowserProfileId {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Default => "default",
            Self::Private => "private",
            Self::Named(id) => id.as_str(),
        }
    }

    pub fn from_id(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "default" => Some(Self::Default),
            "private" => Some(Self::Private),
            _ if is_valid_named_profile_id(trimmed) => Some(Self::Named(trimmed.to_string())),
            _ => None,
        }
    }

    pub fn is_private(&self) -> bool {
        matches!(self, Self::Private)
    }

    pub fn is_named(&self) -> bool {
        matches!(self, Self::Named(_))
    }
}

fn is_valid_named_profile_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'.' | b'_' | b'-'))
}

impl Serialize for BrowserProfileId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for BrowserProfileId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::from_id(&value).ok_or_else(|| serde::de::Error::custom("invalid browser profile id"))
    }
}

/// Links a newly created popup tab back to the tab that called `window.open`, so the
/// OAuth callback can be routed through the host. `handle` is the opener page's own
/// popup id (`window.__ferryxPopupHandles[handle]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserOpenerLink {
    pub browser_id: String,
    pub handle: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateBrowserRequest {
    pub browser_id: Option<String>,
    pub workspace_id: Option<String>,
    pub worktree_path: Option<String>,
    pub url: String,
    pub profile: Option<BrowserProfileId>,
    pub zoom_factor: Option<f64>,
    pub bounds: Option<LogicalRect>,
    pub visible: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportBrowserCookiesRequest {
    pub profile_id: String,
    pub file_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportBrowserCookiesResult {
    pub imported_count: usize,
}

/// Which engine draws a browser tab. New tabs ask for Chromium (`ipc::browser::requested_engine`);
/// `System` stays the `Default` because it is what a record written before this field existed
/// was drawn by, and what a session is registered with until its engine opens it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserEngine {
    /// The platform webview (WKWebView, WebView2, WebKitGTK).
    #[default]
    System,
    /// A Chromium engine process that draws its own toolbar, menus and extension buttons.
    Chromium,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserState {
    pub browser_id: String,
    pub webview_label: String,
    pub workspace_id: Option<String>,
    pub worktree_path: Option<String>,
    pub profile_id: BrowserProfileId,
    pub generation: u64,
    pub url: String,
    pub title: Option<String>,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub zoom_factor: f64,
    pub load_error: Option<String>,
    /// Machine-readable reason for `load_error` (`dns`, `timeout`, `tls`, ...); the UI branches
    /// on this, never on the message.
    #[serde(default)]
    pub load_error_code: Option<String>,
    /// The address the current load failure is for, as the engine reported it: a load the page
    /// started can fail before it commits, while `url` is still the previous page's. The error
    /// panel and Retry use it; cleared with `load_error_code`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_url: Option<String>,
    /// A private tab that could not get its own data store and shares the default one.
    #[serde(default)]
    pub private_profile_degraded: bool,
    pub visible: bool,
    /// The guest -> host channel this tab has. Old persisted state has no field and
    /// loads as `Unavailable`, the conservative kind.
    #[serde(default)]
    pub trusted_bridge: crate::browser::bridge::TrustedBridgeKind,
    #[serde(default)]
    pub engine: BrowserEngine,
    /// The tab's engine loads this URL's host past an untrusted certificate the user accepted
    /// (see `browser::certificate_overrides`), so an https address is not a secure connection.
    #[serde(default)]
    pub certificate_overridden: bool,
    /// Increases with every session the manager registers, across ids: a session re-created
    /// under the same `browser_id` always has a larger value than the one it replaced, which
    /// `generation` (a per-session document counter starting at 1) cannot promise.
    #[serde(default)]
    pub session_sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSessionSummary {
    pub browser_id: String,
    pub webview_label: String,
    pub workspace_id: Option<String>,
    pub profile_id: BrowserProfileId,
    pub url: String,
    pub title: Option<String>,
    pub visible: bool,
    /// Which engine draws the tab (`system` or `chromium`); `ferryx browser list` prints it.
    #[serde(default)]
    pub engine: BrowserEngine,
    /// The tab's page zoom (1.0 = 100%); `ferryx browser list` prints it.
    #[serde(default = "default_zoom_factor")]
    pub zoom_factor: f64,
    /// A tab the app restored (or the user unloaded) whose engine session does not exist yet.
    /// It is listed so a controller can lease it; the lease creates its session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suspended: bool,
}

fn default_zoom_factor() -> f64 {
    1.0
}

/// A tab the UI holds without an engine session (restored off screen at launch, or unloaded),
/// as the UI reports it so `ferryx browser list` shows it and a lease can create its session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuspendedBrowser {
    pub browser_id: String,
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub profile: Option<BrowserProfileId>,
    #[serde(default)]
    pub zoom_factor: Option<f64>,
}

impl SuspendedBrowser {
    pub fn summary(&self) -> BrowserSessionSummary {
        BrowserSessionSummary {
            browser_id: self.browser_id.clone(),
            webview_label: String::new(),
            workspace_id: self.workspace_id.clone(),
            profile_id: self.profile.clone().unwrap_or(BrowserProfileId::Default),
            url: self.url.clone(),
            title: self.title.clone(),
            visible: false,
            // `ipc::browser::list_tabs` lists the engine its create would open it on.
            engine: BrowserEngine::default(),
            zoom_factor: self.zoom_factor.unwrap_or_else(default_zoom_factor),
            suspended: true,
        }
    }

    /// The create that brings the tab back on its own id, hidden, as the UI's restore does.
    pub fn create_request(&self) -> CreateBrowserRequest {
        CreateBrowserRequest {
            browser_id: Some(self.browser_id.clone()),
            workspace_id: self.workspace_id.clone(),
            worktree_path: self.worktree_path.clone(),
            url: self.url.clone(),
            profile: self.profile.clone(),
            zoom_factor: self.zoom_factor,
            bounds: None,
            visible: Some(false),
        }
    }
}

impl From<&BrowserState> for BrowserSessionSummary {
    fn from(state: &BrowserState) -> Self {
        Self {
            browser_id: state.browser_id.clone(),
            webview_label: state.webview_label.clone(),
            workspace_id: state.workspace_id.clone(),
            profile_id: state.profile_id.clone(),
            url: state.url.clone(),
            title: state.title.clone(),
            visible: state.visible,
            engine: state.engine,
            zoom_factor: state.zoom_factor,
            suspended: false,
        }
    }
}

impl From<BrowserState> for BrowserSessionSummary {
    fn from(state: BrowserState) -> Self {
        Self::from(&state)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSessionCreatedPayload {
    pub browser: BrowserState,
    pub workspace_id: Option<String>,
    /// The page asked for a background tab (CEF `new_background_tab`): add it without focus.
    #[serde(default)]
    pub background: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserStateChangedPayload {
    pub browser_id: String,
    pub generation: u64,
    pub url: String,
    pub title: Option<String>,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub zoom_factor: f64,
    pub load_error: Option<String>,
    #[serde(default)]
    pub load_error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_url: Option<String>,
    #[serde(default)]
    pub private_profile_degraded: bool,
    /// Lets the toolbar re-read the pick capability when the bridge kind changes.
    pub trusted_bridge: crate::browser::bridge::TrustedBridgeKind,
    pub engine: BrowserEngine,
    #[serde(default)]
    pub certificate_overridden: bool,
}

impl From<&BrowserState> for BrowserStateChangedPayload {
    fn from(state: &BrowserState) -> Self {
        Self {
            browser_id: state.browser_id.clone(),
            generation: state.generation,
            url: state.url.clone(),
            title: state.title.clone(),
            loading: state.loading,
            can_go_back: state.can_go_back,
            can_go_forward: state.can_go_forward,
            zoom_factor: state.zoom_factor,
            load_error: state.load_error.clone(),
            load_error_code: state.load_error_code.clone(),
            failed_url: state.failed_url.clone(),
            private_profile_degraded: state.private_profile_degraded,
            trusted_bridge: state.trusted_bridge,
            engine: state.engine,
            certificate_overridden: state.certificate_overridden,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserOpenRequestedPayload {
    pub browser_id: String,
    pub target_url: String,
    pub profile_id: BrowserProfileId,
    pub worktree_path: Option<String>,
    /// Set when this open came from a page's `window.open`: the tab that called it.
    #[serde(default)]
    pub opener_browser_id: Option<String>,
    /// Set when this open came from a page's `window.open`: the opener page's popup id.
    #[serde(default)]
    pub popup_handle: Option<String>,
    /// The id the new tab must be created with, when the host already bound it: a native
    /// new-window tab, whose broker popupOpen may link its handle to this id before it exists.
    #[serde(default)]
    pub new_browser_id: Option<String>,
}

/// Why the host reports a session gone, so the UI can tell a tab that never came up (kept with
/// its error, like a failed restore) from one that was closed (dropped and archived).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserCloseReason {
    /// The page called `window.close()`, a popup handle was closed, or the CLI or an agent
    /// closed the tab.
    #[default]
    Closed,
    /// The engine could not create (or adopt) the tab's browser.
    CreateFailed,
    /// The tab's engine process ended without crashing and took the tab with it.
    EngineExited,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCloseRequestedPayload {
    /// The tab the host ended or wants closed.
    pub browser_id: String,
    #[serde(default)]
    pub reason: BrowserCloseReason,
    /// [`BrowserState::session_sequence`] of the session being closed, when one was registered:
    /// a close that arrives after the same id was created again names an older session and is
    /// ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_sequence: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDownloadRequestedPayload {
    pub browser_id: String,
    pub target_url: String,
    /// Set when the request could not be attributed to the user (design 3.5): the UI
    /// shows it as "needs confirmation" and fetches nothing until the user clicks Save.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_confirmation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserShortcutRequestedPayload {
    pub browser_id: String,
    pub action: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserPageFocusedPayload {
    pub browser_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserElementPickedPayload {
    pub browser_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserLinkClickedPayload {
    pub browser_id: String,
    pub target_url: String,
    pub modifier: bool,
    /// The anchor asked for a new browsing context (`target="_blank"`).
    #[serde(default)]
    pub blank: bool,
    /// The new tab should open without taking focus.
    #[serde(default)]
    pub background: bool,
    pub profile_id: BrowserProfileId,
    pub worktree_path: Option<String>,
}

/// What a page asked for that needs the user's answer before the load can go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserChallengeKind {
    /// The server's certificate is not trusted.
    Certificate,
    /// HTTP Basic/Digest (or NTLM) authentication.
    Credentials,
}

/// Event name for [`BrowserChallenge`].
pub const BROWSER_CHALLENGE_EVENT: &str = "browser_challenge";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserChallenge {
    pub browser_id: String,
    pub challenge_id: String,
    pub kind: BrowserChallengeKind,
    pub host: String,
    #[serde(default)]
    pub realm: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

/// The user's answer to a [`BrowserChallenge`]. Its `Debug` hides the password.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "action")]
pub enum BrowserChallengeAnswer {
    /// Certificate: proceed this once.
    Proceed,
    /// Either kind: stop the load.
    Cancel,
    Credentials {
        username: String,
        password: String,
    },
}

impl std::fmt::Debug for BrowserChallengeAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Proceed => f.write_str("Proceed"),
            Self::Cancel => f.write_str("Cancel"),
            Self::Credentials { username, .. } => f
                .debug_struct("Credentials")
                .field("username", username)
                .field("password", &"<redacted>")
                .finish(),
        }
    }
}

/// The app theme web content follows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAppearance {
    /// The scheme in effect now: the app's choice, or the OS scheme when `system` is set.
    pub dark: bool,
    /// The app theme is "system": engines follow the OS scheme themselves instead of pinning
    /// `dark`, so a later OS switch reaches pages without a push.
    #[serde(default)]
    pub system: bool,
    /// `#rrggbb` painted behind a page before it draws.
    #[serde(default)]
    pub background: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserSchemeKind {
    /// http(s): offered as a new Ferryx tab.
    Web,
    /// mailto:, tel:, custom app schemes: offered to the OS handler.
    External,
}

/// Event name for [`BrowserNewWindowOffer`].
pub const BROWSER_NEW_WINDOW_OFFER_EVENT: &str = "browser_new_window_offer";

/// A new window or external link the page asked for without a proven user gesture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserNewWindowOffer {
    pub browser_id: String,
    pub url: String,
    pub scheme_kind: BrowserSchemeKind,
}

/// Event name for [`BrowserEngineCrashedPayload`].
pub const BROWSER_ENGINE_CRASHED_EVENT: &str = "browser_engine_crashed";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserEngineCrashedTab {
    pub browser_id: String,
    pub url: String,
}

/// The Chromium engine of `profile` died; `will_retry` is false once restarts gave up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserEngineCrashedPayload {
    pub profile: String,
    pub tabs: Vec<BrowserEngineCrashedTab>,
    pub will_retry: bool,
}

/// Event name for [`BrowserPermissionRefusedPayload`].
pub const BROWSER_PERMISSION_REFUSED_EVENT: &str = "browser_permission_refused";

/// Refusal code: the OS gives this app no location service.
pub const GEOLOCATION_UNAVAILABLE_CODE: &str = "GEOLOCATION_UNAVAILABLE";

/// A permission Ferryx refused on its own, without asking, with the reason as a code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserPermissionRefusedPayload {
    pub browser_id: String,
    pub origin: String,
    pub kind: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserFindResult {
    pub match_count: usize,
    pub found: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAutomationTarget {
    pub reference: String,
    pub selector: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAutomationElement {
    pub reference: String,
    pub role: String,
    pub name: String,
    pub tag_name: String,
    #[serde(default)]
    pub disabled: bool,
    /// Checkbox, radio and ARIA checked state; absent for other elements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAutomationSnapshot {
    pub browser_id: String,
    pub generation: u64,
    pub url: String,
    pub title: String,
    pub elements: Vec<BrowserAutomationElement>,
    /// More elements exist than the observe cap returned.
    #[serde(default)]
    pub truncated: bool,
    /// Embedded frames: the ones the observe entered (their elements are listed with the rest,
    /// refs of a frame entered in its own world prefixed `f<n>:`) and the ones it could not
    /// (`entered: false` with a typed `reason`; their content is never read).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<BrowserAutomationFrame>,
    /// The page script ran in an isolated world the page's own scripts cannot reach
    /// (Chromium engine tabs); false means it shared the page's world.
    #[serde(default)]
    pub isolated: bool,
}

/// An embedded frame boundary in an observe: an iframe, frame, object or embed element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAutomationFrame {
    pub kind: String,
    pub title: String,
    pub src: String,
    /// The observe listed this frame's elements.
    #[serde(default)]
    pub entered: bool,
    /// The frame key (`f<n>`) prefixing the refs of a frame entered in its own isolated world
    /// (a cross-origin frame of a Chromium engine tab); absent for a same-origin frame, whose
    /// refs carry no prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
    /// The frame document's origin, when the engine reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Why the observe did not enter it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<crate::browser::agent::limits::AutomationLimit>,
}

/// What an act did. `dispatched` means the input reached the element; `applied` is set only
/// when the request carried a postcondition the page did not already show: true once the page
/// matched it, false if it did not before the timeout. Without one (or when the page matched
/// before the act) nothing claims the action took effect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserActOutcome {
    #[serde(default)]
    pub dispatched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum BrowserAutomationAction {
    Click {
        reference: String,
    },
    Fill {
        reference: String,
        value: String,
    },
    Keypress {
        key: String,
    },
    Dblclick {
        reference: String,
    },
    Hover {
        reference: String,
    },
    Focus {
        reference: String,
    },
    Check {
        reference: String,
    },
    Uncheck {
        reference: String,
    },
    #[serde(rename = "scrollIntoView", alias = "scroll-into-view")]
    ScrollIntoView {
        reference: String,
    },
    Select {
        reference: String,
        value: String,
    },
    Scroll {
        #[serde(default)]
        reference: Option<String>,
        #[serde(default, alias = "deltaX")]
        x: Option<i64>,
        #[serde(default, alias = "deltaY")]
        y: Option<i64>,
    },
    Type {
        #[serde(default)]
        reference: Option<String>,
        #[serde(alias = "value")]
        text: String,
    },
    /// A pointer drag from one end to the other: trusted mouse input, with HTML5 drag-and-drop
    /// delivered when the page starts one. Chromium engine tabs only.
    Drag {
        from: BrowserDragEnd,
        to: BrowserDragEnd,
    },
}

/// One end of a drag: an observed element (its center) or a viewport point in CSS pixels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BrowserDragEnd {
    Element {
        #[serde(alias = "ref")]
        reference: String,
    },
    Point {
        x: serde_json::Number,
        y: serde_json::Number,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDialogEntry {
    pub id: String,
    pub r#type: String,
    pub message: String,
    pub default_value: Option<String>,
    pub at_ms: u64,
    pub handled: bool,
    pub action: String,
    pub result: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDialogHandleRequest {
    pub browser_id: String,
    pub action: String,
    #[serde(default)]
    pub prompt_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDialogPolicyRequest {
    pub browser_id: String,
    pub policy: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDownloadRequest {
    pub url: String,
    pub file_path: String,
    #[serde(default)]
    pub browser_id: Option<String>,
    #[serde(default)]
    pub cookies: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAutomationRequest {
    pub browser_id: String,
    pub generation: u64,
    pub action: BrowserAutomationAction,
    /// Page state that shows the action took effect (text, selector, URL or load state,
    /// optionally wrapped with a timeout). Script conditions are refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub postcondition: Option<BrowserWaitCondition>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserWaitCondition {
    Selector {
        selector: String,
    },
    Text {
        text: String,
    },
    UrlContains {
        fragment: String,
    },
    LoadState {
        state: String,
    },
    Function {
        script: String,
    },
    WithTimeout {
        inner: Box<BrowserWaitCondition>,
        timeout_ms: u64,
    },
}

impl serde::Serialize for BrowserWaitCondition {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        match self {
            Self::Selector { selector } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("condition", "selector")?;
                map.serialize_entry("selector", selector)?;
                map.end()
            }
            Self::Text { text } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("condition", "text")?;
                map.serialize_entry("text", text)?;
                map.end()
            }
            Self::UrlContains { fragment } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("condition", "urlContains")?;
                map.serialize_entry("fragment", fragment)?;
                map.end()
            }
            Self::LoadState { state } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("condition", "loadState")?;
                map.serialize_entry("state", state)?;
                map.end()
            }
            Self::Function { script } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("condition", "function")?;
                map.serialize_entry("script", script)?;
                map.end()
            }
            Self::WithTimeout { inner, timeout_ms } => {
                let mut val = serde_json::to_value(inner).map_err(serde::ser::Error::custom)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("timeoutMs".into(), serde_json::json!(timeout_ms));
                }
                val.serialize(serializer)
            }
        }
    }
}

impl<'de> serde::Deserialize<'de> for BrowserWaitCondition {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(
            tag = "condition",
            rename_all = "camelCase",
            rename_all_fields = "camelCase"
        )]
        enum TaggedCondition {
            #[serde(rename_all = "camelCase")]
            Selector {
                selector: String,
                #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
                timeout_ms: Option<u64>,
            },
            #[serde(rename_all = "camelCase")]
            Text {
                text: String,
                #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
                timeout_ms: Option<u64>,
            },
            #[serde(rename_all = "camelCase")]
            UrlContains {
                fragment: String,
                #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
                timeout_ms: Option<u64>,
            },
            #[serde(rename_all = "camelCase")]
            LoadState {
                state: String,
                #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
                timeout_ms: Option<u64>,
            },
            #[serde(rename_all = "camelCase")]
            Function {
                script: String,
                #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
                timeout_ms: Option<u64>,
            },
        }

        #[derive(Deserialize)]
        #[serde(untagged, rename_all_fields = "camelCase")]
        enum Helper {
            Tagged(TaggedCondition),
            StringScript(String),
            #[serde(rename_all = "camelCase")]
            StringConditionWithTimeout {
                condition: String,
                #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
                timeout_ms: Option<u64>,
            },
            #[serde(rename_all = "camelCase")]
            UntaggedScript {
                script: String,
                #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
                timeout_ms: Option<u64>,
            },
            #[serde(rename_all = "camelCase")]
            UntaggedSelector {
                selector: String,
                #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
                timeout_ms: Option<u64>,
            },
            #[serde(rename_all = "camelCase")]
            UntaggedText {
                text: String,
                #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
                timeout_ms: Option<u64>,
            },
            #[serde(rename_all = "camelCase")]
            UntaggedUrl {
                fragment: String,
                #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
                timeout_ms: Option<u64>,
            },
            #[serde(rename_all = "camelCase")]
            UntaggedLoadState {
                state: String,
                #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
                timeout_ms: Option<u64>,
            },
        }

        fn wrap(base: BrowserWaitCondition, timeout_ms: Option<u64>) -> BrowserWaitCondition {
            match timeout_ms {
                Some(ms) => BrowserWaitCondition::WithTimeout {
                    inner: Box::new(base),
                    timeout_ms: ms,
                },
                None => base,
            }
        }

        match Helper::deserialize(deserializer)? {
            Helper::Tagged(TaggedCondition::Selector {
                selector,
                timeout_ms,
            }) => Ok(wrap(Self::Selector { selector }, timeout_ms)),
            Helper::Tagged(TaggedCondition::Text { text, timeout_ms }) => {
                Ok(wrap(Self::Text { text }, timeout_ms))
            }
            Helper::Tagged(TaggedCondition::UrlContains {
                fragment,
                timeout_ms,
            }) => Ok(wrap(Self::UrlContains { fragment }, timeout_ms)),
            Helper::Tagged(TaggedCondition::LoadState { state, timeout_ms }) => {
                Ok(wrap(Self::LoadState { state }, timeout_ms))
            }
            Helper::Tagged(TaggedCondition::Function { script, timeout_ms }) => {
                Ok(wrap(Self::Function { script }, timeout_ms))
            }
            Helper::StringScript(script) => Ok(Self::Function { script }),
            Helper::StringConditionWithTimeout {
                condition,
                timeout_ms,
            } => Ok(wrap(Self::Function { script: condition }, timeout_ms)),
            Helper::UntaggedScript { script, timeout_ms } => {
                Ok(wrap(Self::Function { script }, timeout_ms))
            }
            Helper::UntaggedSelector {
                selector,
                timeout_ms,
            } => Ok(wrap(Self::Selector { selector }, timeout_ms)),
            Helper::UntaggedText { text, timeout_ms } => Ok(wrap(Self::Text { text }, timeout_ms)),
            Helper::UntaggedUrl {
                fragment,
                timeout_ms,
            } => Ok(wrap(Self::UrlContains { fragment }, timeout_ms)),
            Helper::UntaggedLoadState { state, timeout_ms } => {
                Ok(wrap(Self::LoadState { state }, timeout_ms))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserConsoleEntry {
    pub level: String,
    pub text: String,
    #[serde(alias = "at_ms")]
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCookieEntry {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSnapshotRecord {
    pub snapshot_id: String,
    pub map_revision: u64,
    pub document_generation: u64,
    pub targets: std::collections::HashMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_close_payload_names_its_reason_and_session_and_old_payloads_still_parse() {
        let payload = BrowserCloseRequestedPayload {
            browser_id: "b1".into(),
            reason: BrowserCloseReason::CreateFailed,
            session_sequence: Some(7),
        };
        assert_eq!(
            serde_json::to_value(&payload).unwrap(),
            serde_json::json!({ "browserId": "b1", "reason": "createFailed", "sessionSequence": 7 })
        );
        let exited = BrowserCloseRequestedPayload {
            browser_id: "b2".into(),
            reason: BrowserCloseReason::EngineExited,
            session_sequence: None,
        };
        assert_eq!(
            serde_json::to_value(&exited).unwrap(),
            serde_json::json!({ "browserId": "b2", "reason": "engineExited" })
        );
        let old: BrowserCloseRequestedPayload =
            serde_json::from_str(r#"{"browserId":"b3"}"#).unwrap();
        assert_eq!(old.reason, BrowserCloseReason::Closed);
        assert_eq!(old.session_sequence, None);
    }

    #[test]
    fn a_challenge_answer_debug_hides_the_password() {
        let answer = BrowserChallengeAnswer::Credentials {
            username: "me@corp".into(),
            password: "hunter2".into(),
        };
        for debug in [
            format!("{answer:?}"),
            format!("{answer:#?}"),
            format!("{:?}", Some(&answer)),
        ] {
            assert!(!debug.contains("hunter2"), "{debug}");
            assert!(debug.contains("me@corp"), "{debug}");
        }
    }

    #[test]
    fn logical_rect_rejects_non_finite_fields() {
        // A-CORE-13: every field must be finite, not only the origin.
        let rect = |x: f64, y: f64, width: f64, height: f64| LogicalRect {
            x,
            y,
            width,
            height,
        };
        assert!(rect(0.0, 0.0, 10.0, 10.0).is_valid());
        assert!(!rect(0.0, 0.0, f64::INFINITY, 10.0).is_valid());
        assert!(!rect(0.0, 0.0, 10.0, f64::INFINITY).is_valid());
        assert!(!rect(0.0, 0.0, f64::NAN, 10.0).is_valid());
        assert!(!rect(0.0, 0.0, 10.0, f64::NAN).is_valid());
        assert!(!rect(f64::INFINITY, 0.0, 10.0, 10.0).is_valid());
        assert!(!rect(0.0, f64::NEG_INFINITY, 10.0, 10.0).is_valid());
        assert!(!rect(0.0, 0.0, -1.0, 10.0).is_valid());
    }

    #[test]
    fn test_r5_15_wait_condition_string_and_tagged_deserialization() {
        // String form (sent by UI)
        let from_str: BrowserWaitCondition =
            serde_json::from_str(r#""document.title !== ''""#).unwrap();
        assert_eq!(
            from_str,
            BrowserWaitCondition::Function {
                script: "document.title !== ''".into()
            }
        );

        // Tagged form
        let from_tagged: BrowserWaitCondition =
            serde_json::from_str(r##"{"condition":"selector","selector":"#ready"}"##).unwrap();
        assert_eq!(
            from_tagged,
            BrowserWaitCondition::Selector {
                selector: "#ready".into()
            }
        );

        // Untagged script object
        let from_script: BrowserWaitCondition =
            serde_json::from_str(r#"{"script":"1 + 1 === 2"}"#).unwrap();
        assert_eq!(
            from_script,
            BrowserWaitCondition::Function {
                script: "1 + 1 === 2".into()
            }
        );
    }

    #[test]
    fn test_r6_13_wait_condition_with_timeout_serde_roundtrip() {
        // Tagged selector condition with camelCase timeoutMs
        let expected = BrowserWaitCondition::WithTimeout {
            inner: Box::new(BrowserWaitCondition::Selector {
                selector: "#ready".into(),
            }),
            timeout_ms: 25,
        };

        // Forward: Deserialization from JSON with camelCase timeoutMs
        let json_input = r##"{"condition":"selector","selector":"#ready","timeoutMs":25}"##;
        let deserialized: BrowserWaitCondition = serde_json::from_str(json_input).unwrap();
        assert_eq!(deserialized, expected);

        // Backward: Serialization produces JSON with camelCase timeoutMs
        let serialized = serde_json::to_string(&expected).unwrap();
        let serialized_value: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        assert_eq!(
            serialized_value,
            serde_json::json!({
                "condition": "selector",
                "selector": "#ready",
                "timeoutMs": 25
            })
        );

        // Round-trip from serialized
        let roundtrip: BrowserWaitCondition = serde_json::from_str(&serialized).unwrap();
        assert_eq!(roundtrip, expected);

        // Tagged other conditions with camelCase timeoutMs
        let cases = vec![
            (
                r#"{"condition":"text","text":"hello","timeoutMs":100}"#,
                BrowserWaitCondition::WithTimeout {
                    inner: Box::new(BrowserWaitCondition::Text {
                        text: "hello".into(),
                    }),
                    timeout_ms: 100,
                },
            ),
            (
                r#"{"condition":"urlContains","fragment":"/auth","timeoutMs":50}"#,
                BrowserWaitCondition::WithTimeout {
                    inner: Box::new(BrowserWaitCondition::UrlContains {
                        fragment: "/auth".into(),
                    }),
                    timeout_ms: 50,
                },
            ),
            (
                r#"{"condition":"loadState","state":"complete","timeoutMs":200}"#,
                BrowserWaitCondition::WithTimeout {
                    inner: Box::new(BrowserWaitCondition::LoadState {
                        state: "complete".into(),
                    }),
                    timeout_ms: 200,
                },
            ),
            (
                r#"{"condition":"function","script":"window.loaded","timeoutMs":300}"#,
                BrowserWaitCondition::WithTimeout {
                    inner: Box::new(BrowserWaitCondition::Function {
                        script: "window.loaded".into(),
                    }),
                    timeout_ms: 300,
                },
            ),
            // Untagged variants with camelCase timeoutMs
            (
                r##"{"selector":"#btn","timeoutMs":500}"##,
                BrowserWaitCondition::WithTimeout {
                    inner: Box::new(BrowserWaitCondition::Selector {
                        selector: "#btn".into(),
                    }),
                    timeout_ms: 500,
                },
            ),
            (
                r#"{"text":"Click here","timeoutMs":400}"#,
                BrowserWaitCondition::WithTimeout {
                    inner: Box::new(BrowserWaitCondition::Text {
                        text: "Click here".into(),
                    }),
                    timeout_ms: 400,
                },
            ),
            (
                r#"{"script":"return true","timeoutMs":600}"#,
                BrowserWaitCondition::WithTimeout {
                    inner: Box::new(BrowserWaitCondition::Function {
                        script: "return true".into(),
                    }),
                    timeout_ms: 600,
                },
            ),
            (
                r#"{"condition":"custom.check()","timeoutMs":700}"#,
                BrowserWaitCondition::WithTimeout {
                    inner: Box::new(BrowserWaitCondition::Function {
                        script: "custom.check()".into(),
                    }),
                    timeout_ms: 700,
                },
            ),
            // Backward compatibility with snake_case timeout_ms
            (
                r##"{"condition":"selector","selector":"#ready","timeout_ms":25}"##,
                BrowserWaitCondition::WithTimeout {
                    inner: Box::new(BrowserWaitCondition::Selector {
                        selector: "#ready".into(),
                    }),
                    timeout_ms: 25,
                },
            ),
        ];

        for (json_str, expected_cond) in cases {
            let parsed: BrowserWaitCondition = serde_json::from_str(json_str).unwrap();
            assert_eq!(parsed, expected_cond, "Failed for JSON: {}", json_str);
            let reserialized = serde_json::to_string(&parsed).unwrap();
            let reparsed: BrowserWaitCondition = serde_json::from_str(&reserialized).unwrap();
            assert_eq!(
                reparsed, expected_cond,
                "Failed round-trip for: {}",
                json_str
            );
        }
    }

    #[test]
    fn test_automation_actions_serde_roundtrip() {
        let mut cases: Vec<(BrowserAutomationAction, &str)> = vec![
            (
                BrowserAutomationAction::Click {
                    reference: "btn1".into(),
                },
                r#"{"type":"click","reference":"btn1"}"#,
            ),
            (
                BrowserAutomationAction::Fill {
                    reference: "input1".into(),
                    value: "hello".into(),
                },
                r#"{"type":"fill","reference":"input1","value":"hello"}"#,
            ),
            (
                BrowserAutomationAction::Keypress {
                    key: "Enter".into(),
                },
                r#"{"type":"keypress","key":"Enter"}"#,
            ),
            (
                BrowserAutomationAction::Dblclick {
                    reference: "row1".into(),
                },
                r#"{"type":"dblclick","reference":"row1"}"#,
            ),
            (
                BrowserAutomationAction::Hover {
                    reference: "menu1".into(),
                },
                r#"{"type":"hover","reference":"menu1"}"#,
            ),
            (
                BrowserAutomationAction::Focus {
                    reference: "fld1".into(),
                },
                r#"{"type":"focus","reference":"fld1"}"#,
            ),
            (
                BrowserAutomationAction::Check {
                    reference: "chk1".into(),
                },
                r#"{"type":"check","reference":"chk1"}"#,
            ),
            (
                BrowserAutomationAction::Uncheck {
                    reference: "chk1".into(),
                },
                r#"{"type":"uncheck","reference":"chk1"}"#,
            ),
            (
                BrowserAutomationAction::ScrollIntoView {
                    reference: "item99".into(),
                },
                r#"{"type":"scrollIntoView","reference":"item99"}"#,
            ),
            (
                BrowserAutomationAction::Select {
                    reference: "opt1".into(),
                    value: "v2".into(),
                },
                r#"{"type":"select","reference":"opt1","value":"v2"}"#,
            ),
            (
                BrowserAutomationAction::Scroll {
                    reference: Some("pane".into()),
                    x: Some(0),
                    y: Some(150),
                },
                r#"{"type":"scroll","reference":"pane","x":0,"y":150}"#,
            ),
            (
                BrowserAutomationAction::Type {
                    reference: Some("txt".into()),
                    text: "abc".into(),
                },
                r#"{"type":"type","reference":"txt","text":"abc"}"#,
            ),
        ];

        cases.push((
            BrowserAutomationAction::Drag {
                from: BrowserDragEnd::Element {
                    reference: "f2:d.4".into(),
                },
                to: BrowserDragEnd::Point {
                    x: 10.into(),
                    y: serde_json::Number::from_f64(20.5).unwrap(),
                },
            },
            r#"{"type":"drag","from":{"reference":"f2:d.4"},"to":{"x":10,"y":20.5}}"#,
        ));
        for (action, expected_json) in cases {
            let serialized = serde_json::to_string(&action).unwrap();
            assert_eq!(serialized, expected_json);
            let deserialized: BrowserAutomationAction = serde_json::from_str(&serialized).unwrap();
            assert_eq!(deserialized, action);
        }

        // Test alias support for scroll-into-view and deltaX/deltaY and value for type
        let from_kebab: BrowserAutomationAction =
            serde_json::from_str(r#"{"type":"scroll-into-view","reference":"x1"}"#).unwrap();
        assert_eq!(
            from_kebab,
            BrowserAutomationAction::ScrollIntoView {
                reference: "x1".into()
            }
        );

        let scroll_alias: BrowserAutomationAction =
            serde_json::from_str(r#"{"type":"scroll","deltaX":10,"deltaY":20}"#).unwrap();
        assert_eq!(
            scroll_alias,
            BrowserAutomationAction::Scroll {
                reference: None,
                x: Some(10),
                y: Some(20),
            }
        );

        let type_alias: BrowserAutomationAction =
            serde_json::from_str(r#"{"type":"type","value":"typed-val"}"#).unwrap();
        assert_eq!(
            type_alias,
            BrowserAutomationAction::Type {
                reference: None,
                text: "typed-val".into(),
            }
        );
    }

    #[test]
    fn test_dialog_entry_serde_roundtrip() {
        let entry = BrowserDialogEntry {
            id: "d-1".into(),
            r#type: "confirm".into(),
            message: "Delete item?".into(),
            default_value: None,
            at_ms: 123456789,
            handled: true,
            action: "accept".into(),
            result: Some("true".into()),
        };
        let serialized = serde_json::to_string(&entry).unwrap();
        assert!(serialized.contains(r#""type":"confirm""#));
        assert!(serialized.contains(r#""message":"Delete item?""#));
        let deserialized: BrowserDialogEntry = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, entry);
    }

    #[test]
    fn test_import_installed_browser_cookies_dto_serde() {
        let req_json = r#"{"profileId":"default","source":"chrome","sourceProfile":"Profile 1"}"#;
        let req: ImportInstalledBrowserCookiesRequest = serde_json::from_str(req_json).unwrap();
        assert_eq!(req.profile_id, "default");
        assert_eq!(
            req.source,
            crate::browser::cookies::InstalledBrowserKind::Chrome
        );
        assert_eq!(req.source_profile.as_deref(), Some("Profile 1"));

        let res = ImportInstalledBrowserCookiesResult {
            imported_count: 42,
            skipped_count: 5,
            blocked: None,
        };
        let res_json = serde_json::to_string(&res).unwrap();
        assert_eq!(res_json, r#"{"importedCount":42,"skippedCount":5}"#);

        // A named refusal rides along with the rows that did import, under stable wire names.
        let blocked_res = ImportInstalledBrowserCookiesResult {
            imported_count: 3,
            skipped_count: 2,
            blocked: Some(InstalledCookieImportBlock {
                reason: "app-bound-key-refused".into(),
                skipped_count: 2,
                hresult: Some("0x8004A007".into()),
            }),
        };
        let blocked_json = serde_json::to_string(&blocked_res).unwrap();
        assert_eq!(
            blocked_json,
            r#"{"importedCount":3,"skippedCount":2,"blocked":{"reason":"app-bound-key-refused","skippedCount":2,"hresult":"0x8004A007"}}"#
        );
        let parsed: ImportInstalledBrowserCookiesResult =
            serde_json::from_str(&blocked_json).unwrap();
        assert_eq!(parsed, blocked_res);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportInstalledBrowserCookiesRequest {
    pub profile_id: String,
    pub source: crate::browser::cookies::InstalledBrowserKind,
    #[serde(default)]
    pub source_profile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportInstalledBrowserCookiesResult {
    pub imported_count: usize,
    pub skipped_count: usize,
    /// Why some rows were left unapplied even though the import succeeded, when the importer
    /// named a reason (today: the browser refusing its app-bound key, with the profile's `v10`
    /// cookies still imported). Absent when nothing was blocked, so it is additive on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<InstalledCookieImportBlock>,
}

/// A class of rows one installed-profile import could not apply, by stable `reason`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledCookieImportBlock {
    /// The same wire string the failure path uses (`app-bound-key-refused`).
    pub reason: String,
    /// How many rows this block left unapplied (the importer's "seen" count). A subset of the
    /// parent result's `skipped_count`; do not add the two.
    pub skipped_count: usize,
    /// The measured COM status behind the block, `0x`-prefixed, when it came from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hresult: Option<String>,
}
