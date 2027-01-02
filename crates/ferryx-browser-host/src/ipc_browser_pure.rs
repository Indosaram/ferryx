//! Pure (Tauri-free) browser IPC script builders, parsers, cookie/URL/state helpers, off-screen
//! Chromium input protocol types, and opt-in search-engine suggestion client.
//!
//! Extracted from `src-tauri/src/ipc/{browser, browser_osr, browser_library}.rs` so both
//! `ferryx-browser-desktop` and headless `ferryx-browser-host` share one implementation without
//! pulling in Tauri.

use std::sync::OnceLock;

use base64::Engine as _;
use ferryx_browser::browser::bridge::TrustedBridgeKind;
#[cfg(feature = "desktop")]
use ferryx_browser::browser::model::BrowserAutomationRequest;
use ferryx_browser::browser::model::{
    BrowserAutomationAction, BrowserCookieEntry, BrowserDownloadRequest, BrowserEngine,
    BrowserOpenerLink, BrowserProfileId, BrowserSessionSummary, BrowserState, BrowserWaitCondition,
    CreateBrowserRequest, InstalledCookieImportBlock,
};
use ferryx_browser::browser::{BrowserError, BrowserManager};
use ferryx_browser_engine_protocol::{Command, ImeAction, KeyAction, MouseAction, MouseButton};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::browser_input::parse_keypress;

/// Event emitted when a browser tab's state changes.
pub const BROWSER_STATE_CHANGED_EVENT: &str = "browser_state_changed";

/// Closed-tab error code when a close request arrives for a superseded session.
pub const BROWSER_SESSION_SUPERSEDED: &str = "BROWSER_SESSION_SUPERSEDED";

/// Event emitted while the on-demand Chromium engine download is in progress.
pub const BROWSER_ENGINE_INSTALL_PROGRESS_EVENT: &str = "browser_engine_install_progress";

/// Placeholder origin text used in popup security diagnostics when a URL has no tuple origin.
pub const UNKNOWN_ORIGIN: &str = "(unknown origin)";

/// `{ browserId, cursor }`: the CSS cursor an off-screen tab's page asks for.
pub const BROWSER_OSR_CURSOR_EVENT: &str = "browser_osr_cursor";
/// `{ browserId, x, y, width, height }`: where an off-screen tab's text caret is, in page pixels.
pub const BROWSER_OSR_CARET_EVENT: &str = "browser_osr_caret";
/// `{ browserId, requestId, x, y, items }`: an off-screen page requested a context menu.
pub const BROWSER_OSR_CONTEXT_MENU_EVENT: &str = "browser_osr_context_menu";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineInstallProgress {
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
}

/// The page script for an action that addresses no element (keypress, window scroll, typing
/// into the focused element). Element actions go through `observe.js` by ref instead.
pub fn automation_script(action: &BrowserAutomationAction) -> Result<String, BrowserError> {
    match action {
        BrowserAutomationAction::Keypress { key } => {
            let parsed = parse_keypress(key)?;
            let key = serde_json::to_string(&parsed.key)
                .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
            let meta_key = parsed.meta_key;
            let ctrl_key = parsed.ctrl_key;
            let alt_key = parsed.alt_key;
            let shift_key = parsed.shift_key;
            Ok(format!(
                "(() => {{ const target = document.activeElement || document.body || document.documentElement; const init = {{ bubbles: true, cancelable: true, key: {key}, metaKey: {meta_key}, ctrlKey: {ctrl_key}, altKey: {alt_key}, shiftKey: {shift_key} }}; const keydown = new KeyboardEvent('keydown', init); const notPrevented = target ? target.dispatchEvent(keydown) : true; const keyup = new KeyboardEvent('keyup', init); if (target) {{ target.dispatchEvent(keyup); }} if (!notPrevented) {{ throw new Error('keydown prevented'); }} return 'ok'; }})()"
            ))
        }
        BrowserAutomationAction::Scroll {
            reference: None,
            x,
            y,
        } => {
            let dx = x.unwrap_or(0);
            let dy = y.unwrap_or(0);
            Ok(format!(
                "(() => {{ window.scrollBy({{ left: {dx}, top: {dy}, behavior: 'instant' }}); return 'ok'; }})()"
            ))
        }
        BrowserAutomationAction::Type {
            reference: None,
            text,
        } => {
            let text_json = serde_json::to_string(text)
                .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
            Ok(format!(
                "(() => {{ const element = document.activeElement || document.body; if (!element) throw new Error('element disappeared'); if (element.matches('input[type=\"password\"]')) return JSON.stringify({{ok:false,code:'BROWSER_CREDENTIAL_BLOCKED',message:'password fields require `ferryx browser vault`'}}); element.focus(); const str = {text_json}; for (const ch of str) {{ const init = {{ bubbles: true, cancelable: true, key: ch }}; element.dispatchEvent(new KeyboardEvent('keydown', init)); element.dispatchEvent(new KeyboardEvent('keypress', init)); if (element.value !== undefined) {{ element.value = (element.value || '') + ch; element.dispatchEvent(new Event('input', {{ bubbles: true }})); }} else if (element.isContentEditable) {{ document.execCommand('insertText', false, ch); }} element.dispatchEvent(new KeyboardEvent('keyup', init)); }} if (element.value !== undefined) {{ element.dispatchEvent(new Event('change', {{ bubbles: true }})); }} return JSON.stringify({{ok:true}}); }})()"
            ))
        }
        _ => Err(BrowserError::AutomationFailed(
            "element actions are addressed by ref".into(),
        )),
    }
}

/// Checks whether an untargeted `Type` action was refused by the page because the focused field
/// is a password input.
#[cfg(feature = "desktop")]
pub fn parse_type_refusal(
    request: &BrowserAutomationRequest,
    result: &str,
) -> Result<(), BrowserError> {
    if !matches!(
        request.action,
        BrowserAutomationAction::Type {
            reference: None,
            ..
        }
    ) {
        return Ok(());
    }
    ferryx_browser::browser::agent::observe::parse_act(result)?;
    Ok(())
}

/// Decides whether a freshly created browser child webview should be kept or
/// discarded. `session_exists` reflects whether the manager still holds the
/// browser session: when the async side of `cmd_browser_create` gives up
/// (timeout or dispatch failure) it removes the session and reports an error,
/// but the queued main-thread closure still runs afterwards — in that case it
/// must close the webview instead of leaving it shown and unmanageable.
pub fn keep_or_discard_fresh_webview(session_exists: bool) -> Result<(), String> {
    if session_exists {
        Ok(())
    } else {
        Err(
            "browser webview was created after its session was abandoned; closing the orphaned webview"
                .to_string(),
        )
    }
}

/// Whether a new tab's webview takes keyboard focus as it is created. WebView2 creation moves
/// focus with `ICoreWebView2Controller::MoveFocus`, which fails with E_INVALIDARG while the
/// host window is minimized and aborts the whole creation, so a minimized host gets an
/// unfocused webview (the user focuses the page when they restore the window).
pub fn focus_new_webview(host_minimized: bool) -> bool {
    !host_minimized
}

/// Tauri's `add_child` hands back a handle even when the engine failed to create the webview
/// (tauri-runtime-wry only logs the error), and that tab would stay dead for good. On the main
/// thread a bounds query for a webview that does not exist fails at once, so `probe` (the
/// fresh handle's `bounds()`) tells a created webview from a dead handle.
pub fn check_created_webview<T, E: std::fmt::Display>(probe: Result<T, E>) -> Result<(), String> {
    probe
        .map(|_| ())
        .map_err(|error| format!("the browser engine did not create the tab's webview ({error})"))
}

static CREATED_SESSION_IDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Re-checks the session once the platform bridge is installed. The 5 s creation timeout
/// can remove the session after the orphan check passed but before the install finished;
/// then `discard` must close the webview and forget the bridge state installed for it.
pub fn discard_if_abandoned_after_install(
    session_exists: impl FnOnce() -> bool,
    discard: impl FnOnce(),
) -> Result<(), String> {
    if session_exists() {
        return Ok(());
    }
    discard();
    Err("browser session was abandoned while its trusted bridge was installed; closing the orphaned webview".to_string())
}

/// Passes `result` through and, when it is an error, drops the session that was
/// already registered so neither the manager nor `CREATED_SESSION_IDS` keeps it.
pub fn discard_session_on_error<T, E>(
    manager: &BrowserManager,
    browser_id: &str,
    result: Result<T, E>,
) -> Result<T, E> {
    if result.is_err() {
        discard_failed_session(manager, browser_id);
    }
    result
}

/// Drops a session whose webview creation failed.
pub fn discard_failed_session(manager: &BrowserManager, browser_id: &str) {
    manager.remove_session(browser_id);
    CREATED_SESSION_IDS.lock().retain(|id| id != browser_id);
}

pub fn discard_failed_creation_with(
    manager: &BrowserManager,
    browser_id: &str,
    forget_bridge: impl FnOnce(&str),
) {
    if let Ok(state) = manager.get_state(browser_id) {
        forget_bridge(&state.webview_label);
    }
    discard_failed_session(manager, browser_id);
}

/// Queues a main-thread close of the webview of a session whose main-thread creation
/// step did not report back in time, then drops the session.
pub fn discard_timed_out_creation_with(
    webview_label: &str,
    browser_id: &str,
    discard: impl FnOnce(),
    queue_main_thread_close: impl FnOnce(String, String),
) {
    queue_main_thread_close(webview_label.to_string(), browser_id.to_string());
    discard();
}

pub fn record_session_created(browser_id: &str) {
    let mut ids = CREATED_SESSION_IDS.lock();
    ids.retain(|id| id != browser_id);
    ids.push(browser_id.to_string());
}

/// Removes `browser_id` from `CREATED_SESSION_IDS` when a tab closes.
pub fn forget_created_session_id(browser_id: &str) {
    CREATED_SESSION_IDS.lock().retain(|id| id != browser_id);
}

/// Returns whether `browser_id` is currently recorded in `CREATED_SESSION_IDS`.
pub fn is_session_id_tracked(browser_id: &str) -> bool {
    CREATED_SESSION_IDS.lock().iter().any(|id| id == browser_id)
}

pub fn identify_browser_session(manager: &BrowserManager) -> Option<BrowserSessionSummary> {
    let visible_sessions: Vec<BrowserSessionSummary> = manager
        .list_sessions()
        .into_iter()
        .filter(|s| s.visible)
        .collect();

    if visible_sessions.is_empty() {
        return None;
    }

    if visible_sessions.len() == 1 {
        return visible_sessions.into_iter().next();
    }

    let ids = CREATED_SESSION_IDS.lock();
    visible_sessions
        .into_iter()
        .max_by_key(|s| ids.iter().rposition(|id| id == &s.browser_id))
}

/// WebView2 runtime `101.0.1210.39` is the oldest one that honors `incognito`;
/// older runtimes ignore the flag and keep cookies and history for what the UI
/// calls a private profile.
pub const WEBVIEW2_PRIVATE_PROFILE_MINIMUM: (u32, u32, u32, u32) = (101, 0, 1210, 39);

/// Whether a WebView2 runtime version string predates the version that honors
/// `incognito`. Unparseable strings count as too old, so the caller warns
/// rather than staying silent.
pub fn webview2_version_is_below_private_profile_minimum(version: &str) -> bool {
    let mut parts = version
        .trim()
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let parsed = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    parsed < WEBVIEW2_PRIVATE_PROFILE_MINIMUM
}

/// Whether a tab being created is some tab's popup, which gives its page a `window.opener`.
pub fn creation_is_popup(
    request: &CreateBrowserRequest,
    opener: Option<&BrowserOpenerLink>,
) -> bool {
    opener.is_some()
        || request
            .browser_id
            .as_deref()
            .is_some_and(|id| ferryx_browser::browser::popup::lookup(id).is_some())
}

/// Both cookie-import commands report an unknown target profile and a profile with no open
/// tab with the same code and structured `reason`, so the settings UI handles them once.
pub fn unsupported_cookie_import_profile(profile_id: &str) -> IpcError {
    IpcError::new(
        IpcErrorCode::BrowserCookieImportFailed,
        format!("unsupported profile: {profile_id}"),
    )
    .with_details(serde_json::json!({ "reason": "no-profile" }))
}

pub fn no_cookie_import_tab(profile_id: &BrowserProfileId) -> IpcError {
    IpcError::new(
        IpcErrorCode::BrowserCookieImportFailed,
        format!(
            "open a browser tab using the {} profile before importing cookies",
            profile_id.as_str()
        ),
    )
    .with_details(serde_json::json!({ "reason": "no-tab" }))
}

/// The wire shape of one named block: the failure's wire `reason`, how many rows it cost, and
/// its measured HRESULT when it came from one.
pub fn installed_cookie_import_block(
    blocked: Option<ferryx_browser::browser::import::installed_cookies::InstalledCookieImportError>,
) -> Option<InstalledCookieImportBlock> {
    blocked.map(|blocked| InstalledCookieImportBlock {
        reason: blocked.reason.as_str().to_string(),
        skipped_count: blocked.rows.unwrap_or_default(),
        hresult: blocked.hresult.map(|hresult| format!("0x{hresult:08X}")),
    })
}

/// Builds a `Cookie:` header value from the cookies the webview itself would send
/// to the download URL.
pub fn cookie_header_from_cookies(cookies: &[cookie::Cookie<'static>]) -> Option<String> {
    let pairs: Vec<String> = cookies
        .iter()
        .filter(|cookie| !cookie.name().trim().is_empty())
        .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
        .collect();
    if pairs.is_empty() {
        None
    } else {
        Some(pairs.join("; "))
    }
}

/// Whether `cookie` from the WebKit store goes to `url`: its domain is the URL's host (an IP
/// host only the same address), its path path-matches (RFC 6265 5.1.4), and a `Secure`
/// cookie goes only to https or a loopback host.
pub fn cookie_matches_url(cookie: &cookie::Cookie<'_>, url: &url::Url) -> bool {
    use std::net::IpAddr;
    let Some(domain) = cookie.domain() else {
        return false;
    };
    let domain = domain
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let (host_matches, loopback) = match url.host() {
        Some(url::Host::Domain(host)) => {
            // `example.com.` is the same host as `example.com` to a browser's cookie jar.
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            (
                host == domain,
                host == "localhost" || host.ends_with(".localhost"),
            )
        }
        Some(url::Host::Ipv4(ip)) => (
            domain.parse::<IpAddr>().ok() == Some(IpAddr::V4(ip)),
            ip.is_loopback(),
        ),
        Some(url::Host::Ipv6(ip)) => (
            domain.parse::<IpAddr>().ok() == Some(IpAddr::V6(ip)),
            ip.is_loopback(),
        ),
        None => (false, false),
    };
    if !host_matches {
        return false;
    }
    let path = cookie
        .path()
        .filter(|path| path.starts_with('/'))
        .unwrap_or("/");
    let request_path = url.path();
    let path_matches = request_path == path
        || request_path
            .strip_prefix(path)
            .is_some_and(|rest| path.ends_with('/') || rest.starts_with('/'));
    path_matches && (!cookie.secure().unwrap_or(false) || url.scheme() == "https" || loopback)
}

/// Runs one registry download under `download_id`; every error says whether a record exists.
pub async fn download_with_registration_signal(
    request: &BrowserDownloadRequest,
    cookie_header: Option<&str>,
    download_id: &str,
) -> Result<ferryx_browser::browser::download::DownloadRecord, IpcError> {
    ferryx_browser::browser::download::download_url_with_cookies(
        &request.url,
        std::path::Path::new(&request.file_path),
        cookie_header,
        Some(download_id),
        request.browser_id.as_deref(),
    )
    .await
    .map_err(|error| with_download_registration(error.into(), download_id))?;

    ferryx_browser::browser::download::get_download(download_id).ok_or_else(|| {
        with_download_registration(
            IpcError::new(
                IpcErrorCode::BrowserDownloadFailed,
                "Download registered but missing from registry",
            ),
            download_id,
        )
    })
}

/// Tells the UI whether the failed download left a registry record (shown on the downloads
/// shelf) or failed before one existed (so the offer row must keep it with Retry).
pub fn with_download_registration(error: IpcError, download_id: &str) -> IpcError {
    let details = if ferryx_browser::browser::download::get_download(download_id).is_some() {
        serde_json::json!({ "downloadRegistered": true, "downloadId": download_id })
    } else {
        serde_json::json!({ "downloadRegistered": false })
    };
    error.with_details(details)
}

/// The engine a new tab asks for. Ferryx browser tabs unconditionally use Chromium (CEF) only;
/// popups and legacy per-site system-engine pins never fall back to the OS system webview.
pub fn requested_engine(
    _is_popup: bool,
    _chosen: Option<BrowserEngine>,
    _system_keeps_profile: bool,
) -> Result<BrowserEngine, SystemEngineLacksProfile> {
    Ok(BrowserEngine::Chromium)
}

/// A site pinned to the system engine, in a profile the system engine keeps no store for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemEngineLacksProfile;

/// Whether the system engine keeps a store for `profile` on this platform.
pub fn system_engine_keeps_profile(profile: Option<&BrowserProfileId>) -> bool {
    !(cfg!(target_os = "macos") && profile.is_some_and(BrowserProfileId::is_named))
}

#[derive(Debug, PartialEq, Eq)]
pub enum WindowsOpenRequest<'a> {
    ShellExecute { target: &'a str },
}

pub fn windows_open_request(target: &str) -> WindowsOpenRequest<'_> {
    WindowsOpenRequest::ShellExecute { target }
}

/// Whether an unproven native web new-window request raises the offer bar.
pub fn native_web_offer_allowed(kind: TrustedBridgeKind, windows: bool) -> bool {
    kind != TrustedBridgeKind::Isolated || !windows
}

/// The opener-side handle of a popup tab opened from a native new-window request, before (or
/// without) the page's own popupOpen handle.
pub fn native_popup_handle(popup_browser_id: &str) -> String {
    format!("native-{popup_browser_id}")
}

/// A native new-window request for `url` is proven when the platform saw the user ask for
/// exactly that URL within the activation window (only Windows records these today).
pub fn new_window_attested(manager: &BrowserManager, browser_id: &str, url: &str) -> bool {
    let window =
        std::time::Duration::from_millis(ferryx_browser::browser::bridge::ACTIVATION_WINDOW_MS);
    let now = std::time::Instant::now();
    let Ok(normalized) = url::Url::parse(url).map(|parsed| parsed.to_string()) else {
        return false;
    };
    manager
        .recent_native_user_initiated(browser_id)
        .iter()
        .any(|(seen, at)| {
            *seen == normalized
                && now
                    .checked_duration_since(*at)
                    .is_some_and(|age| age <= window)
        })
}

pub fn is_external_scheme_target(url: &str) -> bool {
    ferryx_browser::browser::bridge::validate_external_scheme_url(url).is_ok()
}

/// Largest `mailto:` / `tel:` URI accepted by `cmd_browser_open_contact_uri`.
pub const CONTACT_URI_MAX_BYTES: usize = 64 * 1024;

/// Validates a `mailto:` or `tel:` URI from Ferryx's own UI (chat/terminal markdown links).
/// Intentionally separate from `validate_url` (tab navigation) and `validate_external_scheme_url`
/// (untrusted web-page offers): accepts only opaque `mailto:` and RFC 3966 `tel:` URIs with no
/// authority (`mailto://...`) and no ASCII control characters.
pub fn validate_contact_uri(raw: &str) -> Result<String, IpcError> {
    let invalid = |msg: &str| IpcError::new(IpcErrorCode::BrowserUrlInvalid, msg);
    if raw.bytes().any(|b| b <= 0x1f || b == 0x7f) {
        return Err(invalid("Contact URI must not contain control characters"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid("Contact URI cannot be empty"));
    }
    if trimmed.len() > CONTACT_URI_MAX_BYTES {
        return Err(invalid("Contact URI exceeds maximum allowed length"));
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|err| IpcError::new(IpcErrorCode::BrowserUrlInvalid, err.to_string()))?;
    if !parsed.cannot_be_a_base() {
        return Err(invalid("Contact URI must not include an authority"));
    }
    match parsed.scheme() {
        "mailto" => {
            if parsed.fragment().is_some() {
                return Err(invalid("mailto: URI must not include a fragment"));
            }
            if trimmed
                .bytes()
                .any(|b| matches!(b, b'"' | b'\'' | b'\\' | b'<' | b'>' | b'`' | b' ' | b'\t'))
            {
                return Err(invalid(
                    "mailto: URI must percent-encode spaces, quotes, and shell delimiters",
                ));
            }
            let has_recipient = !parsed.path().trim().is_empty();
            let mut has_query_content = false;
            for (key, value) in parsed.query_pairs() {
                let lower_key = key.trim().to_ascii_lowercase();
                if matches!(
                    lower_key.as_str(),
                    "attach" | "attachment" | "x-attach" | "file"
                ) {
                    return Err(invalid(
                        "mailto: URI must not request local file attachments",
                    ));
                }
                if !lower_key.is_empty() || !value.trim().is_empty() {
                    has_query_content = true;
                }
            }
            if !has_recipient && !has_query_content {
                return Err(invalid("Empty mailto: URI"));
            }
            Ok(parsed.to_string())
        }
        "tel" => {
            if parsed.query().is_some() || parsed.fragment().is_some() {
                return Err(invalid("tel: URI must not include a query or fragment"));
            }
            let body = parsed.path();
            let mut segments = body.split(';');
            let number = segments.next().unwrap_or("");
            if number.is_empty()
                || number.starts_with('-')
                || !number.bytes().any(|b| b.is_ascii_digit())
                || !number.bytes().all(|b| {
                    b.is_ascii_digit()
                        || matches!(b, b'+' | b'-' | b'.' | b'(' | b')' | b'*' | b'#' | b',')
                })
            {
                return Err(invalid("Invalid tel: URI"));
            }
            for param in segments {
                let Some((key, value)) = param.split_once('=') else {
                    return Err(invalid("Invalid tel: URI parameter"));
                };
                if key.is_empty()
                    || value.is_empty()
                    || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    || !value.bytes().all(|b| {
                        b.is_ascii_alphanumeric()
                            || matches!(b, b'+' | b'-' | b'.' | b'_' | b'(' | b')' | b'*' | b'#')
                    })
                {
                    return Err(invalid("Invalid tel: URI parameter"));
                }
            }
            Ok(parsed.to_string())
        }
        _ => Err(IpcError::new(
            IpcErrorCode::BrowserUrlSchemeDenied,
            "Only mailto: and tel: URIs are allowed",
        )),
    }
}

pub fn decline_native_popup(
    manager: &BrowserManager,
    opener_browser_id: &str,
    new_browser_id: &str,
) {
    manager.release_native_popup_claim(opener_browser_id, new_browser_id);
    // Only a link to this opener and only while no session exists: never a live tab's link.
    if manager.get_state(new_browser_id).is_err()
        && ferryx_browser::browser::popup::lookup(new_browser_id)
            .is_some_and(|link| link.opener_browser_id == opener_browser_id)
    {
        ferryx_browser::browser::popup::unlink(new_browser_id);
    }
}

pub fn build_wait_condition_script(condition: &BrowserWaitCondition) -> String {
    match condition {
        BrowserWaitCondition::Selector { selector } => {
            let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{ try {{ return document.querySelector({sel_json}) !== null; }} catch (_) {{ return false; }} }})()"#
            )
        }
        BrowserWaitCondition::Text { text } => {
            let text_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{ try {{ return Boolean(document.body && document.body.innerText.includes({text_json})); }} catch (_) {{ return false; }} }})()"#
            )
        }
        BrowserWaitCondition::UrlContains { fragment } => {
            let frag_json = serde_json::to_string(fragment).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{ try {{ return location.href.includes({frag_json}); }} catch (_) {{ return false; }} }})()"#
            )
        }
        BrowserWaitCondition::LoadState { state } => {
            if state.eq_ignore_ascii_case("interactive")
                || state.eq_ignore_ascii_case("domcontentloaded")
            {
                r#"(() => { return document.readyState === "interactive" || document.readyState === "complete"; })()"#.into()
            } else if state.eq_ignore_ascii_case("complete") || state.eq_ignore_ascii_case("load") {
                r#"(() => { return document.readyState === "complete"; })()"#.into()
            } else {
                let state_json = serde_json::to_string(state).unwrap_or_else(|_| "\"\"".into());
                format!(r#"(() => {{ return document.readyState === {state_json}; }})()"#)
            }
        }
        BrowserWaitCondition::Function { script } => {
            let script_json = serde_json::to_string(script).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{ try {{ return Boolean(eval({script_json})); }} catch (_) {{ return false; }} }})()"#
            )
        }
        BrowserWaitCondition::WithTimeout { inner, .. } => build_wait_condition_script(inner),
    }
}

pub fn parse_eval_boolean(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed == "true" || trimmed == "\"true\"" {
        return true;
    }
    if let Ok(b) = serde_json::from_str::<bool>(trimmed) {
        return b;
    }
    if let Ok(s) = serde_json::from_str::<String>(trimmed) {
        return s == "true";
    }
    false
}

pub const MAX_EVAL_BYTES: usize = 65536;

pub fn truncate_eval_result(result: String) -> (String, bool) {
    if result.len() <= MAX_EVAL_BYTES {
        (result, false)
    } else {
        let mut end = MAX_EVAL_BYTES;
        while end > 0 && !result.is_char_boundary(end) {
            end -= 1;
        }
        (result[..end].to_string(), true)
    }
}

pub fn parse_document_cookie(raw: &str) -> Vec<BrowserCookieEntry> {
    let unquoted = if let Ok(s) = serde_json::from_str::<String>(raw) {
        s
    } else {
        raw.to_string()
    };
    let mut entries = Vec::new();
    for part in unquoted.split(';') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((name, val)) = trimmed.split_once('=') {
            entries.push(BrowserCookieEntry {
                name: name.trim().to_string(),
                value: val.trim().to_string(),
            });
        }
    }
    entries
}

pub fn build_cookie_script(
    action: &str,
    name: Option<&str>,
    value: Option<&str>,
    domain: Option<&str>,
    path: Option<&str>,
) -> Result<String, String> {
    // Every part is spliced into one `document.cookie` assignment, where `;` starts a new
    // attribute: a value like `v; domain=.x` would otherwise set attributes of its own.
    fn check_cookie_part(label: &str, part: &str, extra: &[char]) -> Result<(), String> {
        match part
            .chars()
            .find(|c| *c == ';' || c.is_control() || extra.contains(c))
        {
            Some(c) => Err(format!(
                "cookie {label} contains a forbidden character {c:?}"
            )),
            None => Ok(()),
        }
    }
    if let Some(name) = name {
        check_cookie_part("name", name, &['='])?;
    }
    if let Some(value) = value {
        check_cookie_part("value", value, &[])?;
    }
    if let Some(domain) = domain {
        check_cookie_part("domain", domain, &[])?;
    }
    if let Some(path) = path {
        check_cookie_part("path", path, &[])?;
    }
    match action.to_ascii_lowercase().as_str() {
        "get" | "list" => Ok("(() => { return document.cookie; })()".to_string()),
        "set" => {
            let name = name.ok_or_else(|| "cookie name is required for set".to_string())?;
            let value = value.unwrap_or("");
            let mut cookie_str = format!("{name}={value}");
            if let Some(d) = domain {
                cookie_str.push_str(&format!("; domain={d}"));
            }
            if let Some(p) = path {
                cookie_str.push_str(&format!("; path={p}"));
            } else {
                cookie_str.push_str("; path=/");
            }
            let encoded = serde_json::to_string(&cookie_str).map_err(|e| e.to_string())?;
            Ok(format!(
                "(() => {{ document.cookie = {encoded}; return document.cookie; }})()"
            ))
        }
        "clear" | "delete" => {
            let name = name.ok_or_else(|| "cookie name is required for clear".to_string())?;
            let mut cookie_str =
                format!("{name}=; Max-Age=0; expires=Thu, 01 Jan 1970 00:00:00 GMT");
            if let Some(d) = domain {
                cookie_str.push_str(&format!("; domain={d}"));
            }
            if let Some(p) = path {
                cookie_str.push_str(&format!("; path={p}"));
            } else {
                cookie_str.push_str("; path=/");
            }
            let encoded = serde_json::to_string(&cookie_str).map_err(|e| e.to_string())?;
            Ok(format!(
                "(() => {{ document.cookie = {encoded}; return document.cookie; }})()"
            ))
        }
        other => Err(format!("unknown cookie action: {other}")),
    }
}

pub fn build_storage_script_extended(
    kind: &str,
    action: &str,
    key: Option<&str>,
    value: Option<&str>,
    clear_all: bool,
    url: Option<&str>,
    domain: Option<&str>,
) -> Result<String, String> {
    let storage_obj = match kind.to_ascii_lowercase().as_str() {
        "local" | "localstorage" => "localStorage",
        "session" | "sessionstorage" => "sessionStorage",
        _ => return Err(format!("invalid storage kind: {kind}")),
    };
    match action.to_ascii_lowercase().as_str() {
        "get" => {
            if let Some(key_str) = key {
                let key_json = serde_json::to_string(key_str).map_err(|e| e.to_string())?;
                Ok(format!(
                    "(() => {{ return {storage_obj}.getItem({key_json}); }})()"
                ))
            } else {
                Ok(format!(
                    r#"(() => {{
  const res = {{}};
  for (let i = 0; i < {storage_obj}.length; i++) {{
    const k = {storage_obj}.key(i);
    if (k !== null) res[k] = {storage_obj}.getItem(k);
  }}
  return JSON.stringify(res);
}})()"#
                ))
            }
        }
        "set" => {
            let key_str = key.ok_or_else(|| "key is required for storage set".to_string())?;
            let val_str = value.unwrap_or("");
            let key_json = serde_json::to_string(key_str).map_err(|e| e.to_string())?;
            let val_json = serde_json::to_string(val_str).map_err(|e| e.to_string())?;
            Ok(format!("(() => {{ {storage_obj}.setItem({key_json}, {val_json}); return {storage_obj}.getItem({key_json}); }})()"))
        }
        "clear" | "delete" | "remove" => {
            if clear_all && key.is_some() {
                return Err("cannot specify both key and --all for storage clear".to_string());
            }
            let u_filter = url.map(|u| serde_json::to_string(u).unwrap_or_else(|_| "\"\"".into()));
            // A domain scope matches the host itself or a subdomain of it, never any host that
            // merely contains the text (`example.com` must not match `notexample.com`).
            let d_filter = domain.map(|d| {
                let normalized = d.trim().trim_start_matches('.').to_ascii_lowercase();
                let d_json = serde_json::to_string(&normalized).unwrap_or_else(|_| "\"\"".into());
                format!(
                    "((h, d) => h === d || h.endsWith(\".\" + d))(location.hostname.toLowerCase(), {d_json})"
                )
            });

            let scope_check = match (u_filter, d_filter) {
                (Some(u), Some(d)) => {
                    format!("if (!location.href.includes({u}) || !{d}) return null;")
                }
                (Some(u), None) => format!("if (!location.href.includes({u})) return null;"),
                (None, Some(d)) => format!("if (!{d}) return null;"),
                (None, None) => "".to_string(),
            };

            if let Some(k) = key {
                let key_json = serde_json::to_string(k).map_err(|e| e.to_string())?;
                Ok(format!(
                    "(() => {{ {scope_check} {storage_obj}.removeItem({key_json}); return null; }})()"
                ))
            } else {
                Ok(format!(
                    "(() => {{ {scope_check} {storage_obj}.clear(); return null; }})()"
                ))
            }
        }
        other => Err(format!("unknown storage action: {other}")),
    }
}

pub fn parse_storage_result(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed == "null" || trimmed == "undefined" || trimmed.is_empty() {
        return None;
    }
    if let Ok(s) = serde_json::from_str::<String>(trimmed) {
        Some(s)
    } else {
        Some(trimmed.to_string())
    }
}

pub const DEFAULT_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Upper bound on a single browser wait; remote and CLI callers pass unclamped `timeoutMs`.
pub const MAX_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

pub fn wait_deadline(
    now: tokio::time::Instant,
    timeout: Option<std::time::Duration>,
) -> tokio::time::Instant {
    let timeout = timeout
        .unwrap_or(DEFAULT_WAIT_TIMEOUT)
        .min(MAX_WAIT_TIMEOUT);
    now.checked_add(timeout).unwrap_or(now)
}

pub fn encode_browser_thumbnail(bytes: &[u8]) -> Result<String, IpcError> {
    let image = image::load_from_memory(bytes)
        .map_err(|error| BrowserError::AutomationFailed(format!("thumbnail decode: {error}")))?;
    let thumbnail = image.thumbnail(208, 120);
    let mut png = std::io::Cursor::new(Vec::new());
    thumbnail
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|error| BrowserError::AutomationFailed(format!("thumbnail encode: {error}")))?;
    Ok(format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png.into_inner())
    ))
}

/// For a target under the agent screenshot root: creates its folder owner-only and refuses it
/// when the folder, once symlinks are resolved, is not inside the root, or when the file
/// already exists (a planted link would redirect the write). Other targets pass untouched.
pub fn confine_agent_screenshot(
    root: &std::path::Path,
    target: &std::path::Path,
) -> Result<(), IpcError> {
    if !target.starts_with(root) {
        return Ok(());
    }
    let refuse = |why: String| {
        IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("agent screenshot path {} {why}", target.display()),
        )
    };
    let parent = target
        .parent()
        .ok_or_else(|| refuse("has no folder".into()))?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(parent)
        .map_err(|error| refuse(format!("cannot be created: {error}")))?;
    let real_root =
        std::fs::canonicalize(root).map_err(|error| refuse(format!("has no root: {error}")))?;
    let real_parent = std::fs::canonicalize(parent)
        .map_err(|error| refuse(format!("cannot be resolved: {error}")))?;
    if !real_parent.starts_with(&real_root) {
        return Err(refuse("leaves the agent screenshot folder".into()));
    }
    if std::fs::symlink_metadata(target).is_ok() {
        return Err(refuse("already exists".into()));
    }
    Ok(())
}

pub struct BrowserCookieParams<'a> {
    pub action: &'a str,
    pub name: Option<&'a str>,
    pub value: Option<&'a str>,
    pub domain: Option<&'a str>,
    pub path: Option<&'a str>,
}

/// The name and value of each cookie a store returned; a cookie with no name is skipped, as
/// `cookie_header_from_cookies` skips it.
pub fn cookie_entries(cookies: &[cookie::Cookie<'static>]) -> Vec<BrowserCookieEntry> {
    cookies
        .iter()
        .filter(|cookie| !cookie.name().trim().is_empty())
        .map(|cookie| BrowserCookieEntry {
            name: cookie.name().to_string(),
            value: cookie.value().to_string(),
        })
        .collect()
}

/// Narrows a `get`/`list` result to the named cookie. The action matches case-insensitively,
/// like `build_cookie_script`, so `GET name` filters the same way `get name` does.
pub fn filter_cookie_entries(
    action: &str,
    name: Option<&str>,
    mut entries: Vec<BrowserCookieEntry>,
) -> Vec<BrowserCookieEntry> {
    if action.eq_ignore_ascii_case("get") || action.eq_ignore_ascii_case("list") {
        if let Some(target_name) = name {
            entries.retain(|c| c.name == target_name);
        }
    }
    entries
}

pub struct BrowserStorageParams<'a> {
    pub kind: &'a str,
    pub action: &'a str,
    pub key: Option<&'a str>,
    pub value: Option<&'a str>,
    pub clear_all: bool,
    pub url: Option<&'a str>,
    pub domain: Option<&'a str>,
}

/// Persistent state representation for saving and restoring browser state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserPersistentState {
    #[serde(default = "default_state_version")]
    pub version: u32,
    pub browser_id: String,
    pub url: String,
    #[serde(default)]
    pub cookies: Vec<ferryx_browser::browser::state_cookies::PersistedCookie>,
    #[serde(default)]
    pub local_storage: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub session_storage: std::collections::BTreeMap<String, String>,
}

fn default_state_version() -> u32 {
    2
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDumpResult {
    pub local_storage: std::collections::BTreeMap<String, String>,
    pub session_storage: std::collections::BTreeMap<String, String>,
}

pub const BROWSER_DUMP_STATE_SCRIPT: &str = r##"(() => {
  const local = {};
  for (let i = 0; i < localStorage.length; i++) {
    const k = localStorage.key(i);
    if (k !== null) local[k] = localStorage.getItem(k);
  }
  const session = {};
  for (let i = 0; i < sessionStorage.length; i++) {
    const k = sessionStorage.key(i);
    if (k !== null) session[k] = sessionStorage.getItem(k);
  }
  return JSON.stringify({
    localStorage: local,
    sessionStorage: session,
  });
})()"##;

pub fn write_browser_state_file(path: &std::path::Path, json_bytes: &[u8]) -> Result<(), IpcError> {
    use std::io::Write;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            std::fs::create_dir_all(parent).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("failed to create directory for state file: {e}"),
                )
            })?;
            parent
        }
        _ => std::path::Path::new("."),
    };
    let write_error = |e: std::io::Error| {
        IpcError::new(
            IpcErrorCode::InternalError,
            format!("failed to write state file '{}': {e}", path.display()),
        )
    };
    // The state holds HttpOnly session cookies: tempfile creates the file owner-only (0600 on
    // unix), and the rename publishes it complete or not at all.
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(write_error)?;
    file.write_all(json_bytes).map_err(write_error)?;
    file.persist(path).map_err(|e| write_error(e.error))?;
    Ok(())
}

pub fn prepare_restored_cookies(
    persistent_state: &BrowserPersistentState,
) -> Result<Vec<cookie::Cookie<'static>>, IpcError> {
    let mut restored = Vec::with_capacity(persistent_state.cookies.len());
    for persisted_cookie in &persistent_state.cookies {
        let cookie = persisted_cookie
            .to_cookie_for_url(&persistent_state.url)
            .map_err(|e| {
                IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("invalid cookie '{}' in state: {e}", persisted_cookie.name),
                )
            })?;
        restored.push(cookie);
    }
    Ok(restored)
}

/// True when both URLs parse and share a tuple (scheme, host, port) origin. Opaque origins
/// (about:blank, data:, malformed URLs) never match.
pub fn same_web_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => {
            let (a, b) = (a.origin(), b.origin());
            a.is_tuple() && a == b
        }
        _ => false,
    }
}

/// Trait hook for external daemon transport to execute authoritative desktop reclaim (R5-5).
pub trait DaemonReclaimTransport: Send + Sync {
    fn reclaim_daemon_broker<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u64, IpcError>> + Send + 'a>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PureGuiMode(pub bool);

/// Whether a forwarded `snapshot` asks for the text-mode observe (`params.mode == "text"`).
pub fn remote_snapshot_is_text(params: Option<&serde_json::Value>) -> bool {
    params
        .and_then(|params| params.get("mode"))
        .and_then(serde_json::Value::as_str)
        == Some("text")
}

/// Whether `browser_id` has been closed from its Chromium engine without losing the tab's state.
pub fn is_engine_tab_gone(state: &BrowserState, is_cef_tab: bool, opening: bool) -> bool {
    state.engine == BrowserEngine::Chromium && !is_cef_tab && !opening
}

/// Pure fallback file-drop replay script used when `ferryx-browser-desktop`'s host hook is
/// unregistered (e.g. standalone tests). Mirrors `src-tauri/src/system_file_drop.rs`.
pub fn fallback_file_drop_script(paths: &[String], point: (f64, f64)) -> String {
    fn json_string(value: &str) -> String {
        let mut out = String::with_capacity(value.len() + 2);
        out.push('"');
        for ch in value.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                control if (control as u32) < 0x20 => {
                    out.push_str(&format!("\\u{:04x}", control as u32));
                }
                other => out.push(other),
            }
        }
        out.push('"');
        out
    }

    let files: Vec<String> = paths
        .iter()
        .map(|path| {
            let name = std::path::Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());
            let bytes = base64::engine::general_purpose::STANDARD
                .encode(std::fs::read(path).unwrap_or_default());
            format!(
                "{{ name: {}, bytes: {} }}",
                json_string(&name),
                json_string(&bytes)
            )
        })
        .collect();
    let files = files.join(",");
    let paths = paths
        .iter()
        .map(|path| json_string(path))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        r#"(() => {{
  const paths = [{paths}];
  const files = [{files}];
  const data = new DataTransfer();
  for (const file of files) {{
    const raw = atob(file.bytes);
    const buffer = new Uint8Array(raw.length);
    for (let i = 0; i < raw.length; i += 1) buffer[i] = raw.charCodeAt(i);
    data.items.add(new File([buffer], file.name));
  }}
  data.setData('text/uri-list', paths.map((p) => 'file://' + p).join('\r\n'));
  const target = document.elementFromPoint({x}, {y}) || document.body;
  for (const type of ['dragenter', 'dragover', 'drop']) {{
    target.dispatchEvent(new DragEvent(type, {{ bubbles: true, cancelable: true, dataTransfer: data }}));
  }}
}})();"#,
        x = point.0,
        y = point.1
    )
}

// ---------------------------------------------------------------------------------------------
// Off-screen Chromium input protocol (extracted from `ipc/browser_osr.rs`)
// ---------------------------------------------------------------------------------------------

/// One input event from the pane, tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum OffscreenInput {
    Mouse {
        action: MouseActionInput,
        x: f64,
        y: f64,
        button: MouseButtonInput,
        clicks: u32,
        modifiers: u32,
    },
    Wheel {
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
        modifiers: u32,
    },
    Key {
        action: KeyActionInput,
        key_code: i32,
        native_code: i32,
        character: u32,
        modifiers: u32,
    },
    Ime {
        action: ImeActionInput,
        #[serde(default)]
        text: String,
        #[serde(default)]
        start: u32,
        #[serde(default)]
        end: u32,
    },
    Focus {
        focused: bool,
    },
    ContextMenuSelect {
        request_id: u64,
        #[serde(default)]
        command_id: Option<i32>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MouseActionInput {
    Move,
    Down,
    Up,
    Leave,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MouseButtonInput {
    None,
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyActionInput {
    Down,
    Up,
    Char,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ImeActionInput {
    Set,
    Commit,
    Finish,
    Cancel,
}

/// A CSS-pixel coordinate as the engine's integer page pixel; NaN and infinities become 0.
fn pixel(value: f64) -> i32 {
    if value.is_finite() {
        value.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32
    } else {
        0
    }
}

impl OffscreenInput {
    /// The engine command for this input to tab `tab`.
    pub fn command(self, tab: String) -> Command {
        match self {
            Self::Mouse {
                action,
                x,
                y,
                button,
                clicks,
                modifiers,
            } => Command::OsrMouse {
                tab,
                action: match action {
                    MouseActionInput::Move => MouseAction::Move,
                    MouseActionInput::Down => MouseAction::Down,
                    MouseActionInput::Up => MouseAction::Up,
                    MouseActionInput::Leave => MouseAction::Leave,
                },
                x: pixel(x),
                y: pixel(y),
                button: match button {
                    MouseButtonInput::None => MouseButton::None,
                    MouseButtonInput::Left => MouseButton::Left,
                    MouseButtonInput::Middle => MouseButton::Middle,
                    MouseButtonInput::Right => MouseButton::Right,
                },
                clicks: clicks.min(3),
                modifiers,
            },
            Self::Wheel {
                x,
                y,
                delta_x,
                delta_y,
                modifiers,
            } => Command::OsrWheel {
                tab,
                x: pixel(x),
                y: pixel(y),
                delta_x: pixel(delta_x),
                delta_y: pixel(delta_y),
                modifiers,
            },
            Self::Key {
                action,
                key_code,
                native_code,
                character,
                modifiers,
            } => Command::OsrKey {
                tab,
                action: match action {
                    KeyActionInput::Down => KeyAction::Down,
                    KeyActionInput::Up => KeyAction::Up,
                    KeyActionInput::Char => KeyAction::Char,
                },
                key_code,
                native_code,
                character: character.min(0xFFFF),
                modifiers,
            },
            Self::Ime {
                action,
                text,
                start,
                end,
            } => Command::OsrIme {
                tab,
                action: match action {
                    ImeActionInput::Set => ImeAction::Set { text, start, end },
                    ImeActionInput::Commit => ImeAction::Commit { text },
                    ImeActionInput::Finish => ImeAction::Finish,
                    ImeActionInput::Cancel => ImeAction::Cancel,
                },
            },
            Self::Focus { focused } => Command::OsrFocus { tab, focused },
            Self::ContextMenuSelect {
                request_id,
                command_id,
            } => Command::OsrContextMenuSelect {
                tab,
                request_id,
                command_id,
            },
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Opt-in search-engine suggestions (extracted from `ipc/browser_library.rs`)
// ---------------------------------------------------------------------------------------------

static SUGGEST_HTTP_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

pub fn suggest_http_client(user_agent_version: &str) -> Result<&'static reqwest::Client, IpcError> {
    SUGGEST_HTTP_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(format!("Ferryx/{user_agent_version}"))
                .timeout(std::time::Duration::from_millis(1500))
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| IpcError::internal(error.clone()))
}

/// Opt-in search-engine suggestions. Any failure (offline, timeout, unexpected body) is an
/// error the omnibox answers by showing local suggestions only.
pub async fn search_suggest(
    engine: String,
    query: String,
    user_agent_version: &str,
) -> Result<Vec<String>, IpcError> {
    let unavailable = |message: String| IpcError::new(IpcErrorCode::HostUnavailable, message);
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let url = ferryx_browser::browser::library::suggest::suggest_url(&engine, &query).ok_or_else(
        || {
            IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("unknown search engine: {engine}"),
            )
        },
    )?;
    let client = suggest_http_client(user_agent_version)?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| unavailable(error.to_string()))?;
    if !response.status().is_success() {
        return Err(unavailable(format!(
            "suggest endpoint answered {}",
            response.status()
        )));
    }
    let body = response
        .bytes()
        .await
        .map_err(|error| unavailable(error.to_string()))?;
    ferryx_browser::browser::library::suggest::parse_open_search(&body, 6)
        .ok_or_else(|| unavailable("suggest endpoint sent an unexpected body".into()))
}

#[cfg(test)]
mod automation_tests {
    use super::*;
    use crate::browser_input::{ParsedKeypress, AUTOMATION_SNAPSHOT_SCRIPT};

    #[test]
    fn automation_snapshot_never_reads_field_values_and_names_password_fields_by_label() {
        assert!(AUTOMATION_SNAPSHOT_SCRIPT.contains("element.type === 'password'"));
        assert!(!AUTOMATION_SNAPSHOT_SCRIPT.contains(".value"));
    }

    #[test]
    fn untargeted_actions_encode_text_as_json_and_element_actions_need_a_ref() {
        let typed = automation_script(&BrowserAutomationAction::Type {
            reference: None,
            text: "hello'); window.bad = true; //".into(),
        })
        .expect("type into the focused element");
        assert!(typed.contains("const str = \"hello'); window.bad = true; //\""));
        let scroll = automation_script(&BrowserAutomationAction::Scroll {
            reference: None,
            x: Some(0),
            y: Some(200),
        })
        .expect("window scroll");
        assert!(scroll.contains("window.scrollBy({ left: 0, top: 200"));
        let error = automation_script(&BrowserAutomationAction::Click {
            reference: "d1.1".into(),
        })
        .expect_err("element actions go through observe.js");
        assert_eq!(
            error,
            BrowserError::AutomationFailed("element actions are addressed by ref".into())
        );
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn untargeted_type_refuses_a_focused_password_field_in_band() {
        let typed = || BrowserAutomationRequest {
            postcondition: None,
            browser_id: "b1".into(),
            generation: 1,
            action: BrowserAutomationAction::Type {
                reference: None,
                text: "pw".into(),
            },
        };
        let script = automation_script(&typed().action).expect("type into the focused element");
        assert!(script.contains(r#"element.matches('input[type="password"]')"#));
        assert!(script.contains("BROWSER_CREDENTIAL_BLOCKED"));
        let error = parse_type_refusal(
            &typed(),
            r#"{"ok":false,"code":"BROWSER_CREDENTIAL_BLOCKED"}"#,
        )
        .expect_err("a password refusal is not a successful act");
        assert_eq!(
            IpcError::from(error).code.to_string(),
            "BROWSER_CREDENTIAL_BLOCKED"
        );
        let mut click = typed();
        click.action = BrowserAutomationAction::Focus {
            reference: "d1.1".into(),
        };
        assert!(parse_type_refusal(&click, r#"{"ok":true}"#).is_ok());
    }

    #[test]
    fn parse_keypress_valid_combinations() {
        assert_eq!(
            parse_keypress("Meta+ArrowLeft").unwrap(),
            ParsedKeypress {
                key: "ArrowLeft".into(),
                meta_key: true,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Control+Shift+ArrowRight").unwrap(),
            ParsedKeypress {
                key: "ArrowRight".into(),
                meta_key: false,
                ctrl_key: true,
                alt_key: false,
                shift_key: true,
            }
        );
        assert_eq!(
            parse_keypress("Ctrl+Shift+ArrowRight").unwrap(),
            ParsedKeypress {
                key: "ArrowRight".into(),
                meta_key: false,
                ctrl_key: true,
                alt_key: false,
                shift_key: true,
            }
        );
        assert_eq!(
            parse_keypress("Alt+Backspace").unwrap(),
            ParsedKeypress {
                key: "Backspace".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: true,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Meta+Delete").unwrap(),
            ParsedKeypress {
                key: "Delete".into(),
                meta_key: true,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Shift+Home").unwrap(),
            ParsedKeypress {
                key: "Home".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: true,
            }
        );
        assert_eq!(
            parse_keypress("End").unwrap(),
            ParsedKeypress {
                key: "End".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("PageUp").unwrap(),
            ParsedKeypress {
                key: "PageUp".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("PageDown").unwrap(),
            ParsedKeypress {
                key: "PageDown".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Enter").unwrap(),
            ParsedKeypress {
                key: "Enter".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Escape").unwrap(),
            ParsedKeypress {
                key: "Escape".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Tab").unwrap(),
            ParsedKeypress {
                key: "Tab".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("ArrowUp").unwrap(),
            ParsedKeypress {
                key: "ArrowUp".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("ArrowDown").unwrap(),
            ParsedKeypress {
                key: "ArrowDown".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("a").unwrap(),
            ParsedKeypress {
                key: "a".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("ñ").unwrap(),
            ParsedKeypress {
                key: "ñ".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("+").unwrap(),
            ParsedKeypress {
                key: "+".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Ctrl++").unwrap(),
            ParsedKeypress {
                key: "+".into(),
                meta_key: false,
                ctrl_key: true,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Meta+Alt+Control+Shift+Tab").unwrap(),
            ParsedKeypress {
                key: "Tab".into(),
                meta_key: true,
                ctrl_key: true,
                alt_key: true,
                shift_key: true,
            }
        );
    }

    #[test]
    fn keypress_script_encodes_modifiers_and_events() {
        let cases = [
            (
                "Meta+ArrowLeft",
                "\"ArrowLeft\"",
                "metaKey: true",
                "ctrlKey: false",
                "altKey: false",
                "shiftKey: false",
            ),
            (
                "Control+Shift+ArrowRight",
                "\"ArrowRight\"",
                "metaKey: false",
                "ctrlKey: true",
                "altKey: false",
                "shiftKey: true",
            ),
            (
                "Ctrl+Shift+ArrowRight",
                "\"ArrowRight\"",
                "metaKey: false",
                "ctrlKey: true",
                "altKey: false",
                "shiftKey: true",
            ),
            (
                "Alt+Backspace",
                "\"Backspace\"",
                "metaKey: false",
                "ctrlKey: false",
                "altKey: true",
                "shiftKey: false",
            ),
            (
                "Meta+Delete",
                "\"Delete\"",
                "metaKey: true",
                "ctrlKey: false",
                "altKey: false",
                "shiftKey: false",
            ),
            (
                "a",
                "\"a\"",
                "metaKey: false",
                "ctrlKey: false",
                "altKey: false",
                "shiftKey: false",
            ),
            (
                "ñ",
                "\"ñ\"",
                "metaKey: false",
                "ctrlKey: false",
                "altKey: false",
                "shiftKey: false",
            ),
        ];

        for (input, expected_key, expected_meta, expected_ctrl, expected_alt, expected_shift) in
            cases
        {
            let script = automation_script(&BrowserAutomationAction::Keypress {
                key: input.to_string(),
            })
            .unwrap_or_else(|err| panic!("failed to build script for '{input}': {err:?}"));

            assert!(
                script.contains(&format!("key: {expected_key}")),
                "script for '{input}' should contain key: {expected_key}, got: {script}"
            );
            assert!(
                script.contains(expected_meta),
                "script for '{input}' should contain {expected_meta}, got: {script}"
            );
            assert!(
                script.contains(expected_ctrl),
                "script for '{input}' should contain {expected_ctrl}, got: {script}"
            );
            assert!(
                script.contains(expected_alt),
                "script for '{input}' should contain {expected_alt}, got: {script}"
            );
            assert!(
                script.contains(expected_shift),
                "script for '{input}' should contain {expected_shift}, got: {script}"
            );
            assert!(
                script.contains("bubbles: true"),
                "script for '{input}' should contain bubbles: true"
            );
            assert!(
                script.contains("cancelable: true"),
                "script for '{input}' should contain cancelable: true"
            );
            assert!(
                script.contains("'keydown'"),
                "script for '{input}' should dispatch keydown"
            );
            assert!(
                script.contains("'keyup'"),
                "script for '{input}' should dispatch keyup"
            );
            assert!(
                script.contains("throw new Error(") || script.contains("throw new Error"),
                "script for '{input}' should throw error if keydown was prevented"
            );
        }
    }

    #[test]
    fn keypress_script_rejects_invalid_inputs() {
        let invalid_cases = [
            "",
            "Meta",
            "Ctrl",
            "Control",
            "Alt",
            "Shift",
            "Ctrl+Shift",
            "Meta+Alt",
            "ArrowLeft+ArrowRight",
            "a+b",
            "Ctrl+a+b",
            "Enter+Tab",
            "Ctrl+",
            "+a",
            "++",
            "Ctrl+++",
            "Command+ArrowLeft",
            "Super+a",
            "F1",
            "Ctrl+Ctrl+a",
        ];

        for input in invalid_cases {
            let res = automation_script(&BrowserAutomationAction::Keypress {
                key: input.to_string(),
            });
            assert!(
                res.is_err(),
                "keypress input '{input}' should fail validation, but succeeded with: {:?}",
                res.ok()
            );
        }
    }
}

#[cfg(test)]
mod thumbnail_tests {
    #[test]
    fn thumbnail_is_bounded_png_and_invalid_bytes_are_rejected() {
        use base64::Engine;
        let image = image::DynamicImage::new_rgb8(1000, 500);
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let data = super::encode_browser_thumbnail(png.get_ref()).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (208, 104));
        assert!(super::encode_browser_thumbnail(b"invalid").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn agent_screenshots_stay_inside_the_agent_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("agent-screenshots");
        let own = root.join("c1").join("a.png");
        super::confine_agent_screenshot(&root, &own).expect("the controller's own folder");
        assert!(own.parent().unwrap().is_dir());
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("c2")).unwrap();
        assert!(super::confine_agent_screenshot(&root, &root.join("c2").join("a.png")).is_err());
        std::fs::write(&own, b"x").unwrap();
        assert!(super::confine_agent_screenshot(&root, &own).is_err());
        super::confine_agent_screenshot(&root, &outside.join("b.png")).unwrap();
    }
}

#[cfg(test)]
mod osr_tests {
    use super::*;

    fn parse(json: serde_json::Value) -> OffscreenInput {
        serde_json::from_value(json).expect("input")
    }

    #[test]
    fn pane_events_become_engine_commands() {
        let mouse = parse(serde_json::json!({
            "kind": "mouse", "action": "down", "x": 10.6, "y": -2.2, "button": "right", "clicks": 7, "modifiers": 2
        }));
        assert_eq!(
            mouse.command("t".into()),
            Command::OsrMouse {
                tab: "t".into(),
                action: MouseAction::Down,
                x: 11,
                y: -2,
                button: MouseButton::Right,
                clicks: 3,
                modifiers: 2
            }
        );
        let wheel = parse(
            serde_json::json!({ "kind": "wheel", "x": 1, "y": 2, "deltaX": 0, "deltaY": -53.4, "modifiers": 0 }),
        );
        assert_eq!(
            wheel.command("t".into()),
            Command::OsrWheel {
                tab: "t".into(),
                x: 1,
                y: 2,
                delta_x: 0,
                delta_y: -53,
                modifiers: 0
            }
        );
        let key = parse(serde_json::json!({
            "kind": "key", "action": "char", "keyCode": 65, "nativeCode": 0, "character": 97, "modifiers": 0
        }));
        assert_eq!(
            key.command("t".into()),
            Command::OsrKey {
                tab: "t".into(),
                action: KeyAction::Char,
                key_code: 65,
                native_code: 0,
                character: 97,
                modifiers: 0
            }
        );
        let ime = parse(
            serde_json::json!({ "kind": "ime", "action": "set", "text": "한", "start": 1, "end": 1 }),
        );
        assert_eq!(
            ime.command("t".into()),
            Command::OsrIme {
                tab: "t".into(),
                action: ImeAction::Set {
                    text: "한".into(),
                    start: 1,
                    end: 1
                }
            }
        );
        let cancel = parse(serde_json::json!({ "kind": "ime", "action": "cancel" }));
        assert_eq!(
            cancel.command("t".into()),
            Command::OsrIme {
                tab: "t".into(),
                action: ImeAction::Cancel
            }
        );
        let focus = parse(serde_json::json!({ "kind": "focus", "focused": true }));
        assert_eq!(
            focus.command("t".into()),
            Command::OsrFocus {
                tab: "t".into(),
                focused: true
            }
        );
        let select = parse(serde_json::json!({
            "kind": "contextMenuSelect", "requestId": 7, "commandId": 110
        }));
        assert_eq!(
            select.command("t".into()),
            Command::OsrContextMenuSelect {
                tab: "t".into(),
                request_id: 7,
                command_id: Some(110),
            }
        );
        let cancel_menu = parse(serde_json::json!({
            "kind": "contextMenuSelect", "requestId": 8
        }));
        assert_eq!(
            cancel_menu.command("t".into()),
            Command::OsrContextMenuSelect {
                tab: "t".into(),
                request_id: 8,
                command_id: None,
            }
        );
        let null_cancel = parse(serde_json::json!({
            "kind": "contextMenuSelect", "requestId": 9, "commandId": null
        }));
        assert_eq!(
            null_cancel.command("t".into()),
            Command::OsrContextMenuSelect {
                tab: "t".into(),
                request_id: 9,
                command_id: None,
            }
        );
    }

    #[test]
    fn non_finite_coordinates_do_not_reach_the_engine() {
        assert_eq!(pixel(f64::NAN), 0);
        assert_eq!(pixel(f64::INFINITY), 0);
        assert_eq!(pixel(1e20), i32::MAX);
    }

    #[test]
    fn unknown_input_kinds_are_refused() {
        assert!(
            serde_json::from_value::<OffscreenInput>(serde_json::json!({ "kind": "touch" }))
                .is_err()
        );
        assert!(serde_json::from_value::<OffscreenInput>(serde_json::json!({
            "kind": "mouse", "action": "hover", "x": 0, "y": 0, "button": "left", "clicks": 1, "modifiers": 0
        }))
        .is_err());
    }
}

#[cfg(test)]
mod suggest_client_tests {
    use super::*;

    #[test]
    fn suggest_http_client_reuses_same_static_instance() {
        let first = suggest_http_client("0.1.0").expect("suggest HTTP client should initialize");
        let second = suggest_http_client("0.1.0").expect("suggest HTTP client should be reused");
        assert!(std::ptr::eq(first, second));
    }
}

#[cfg(test)]
mod pure_tests {
    use super::*;
    use ferryx_browser::browser::model::ImportInstalledBrowserCookiesResult;

    #[test]
    fn a_mixed_import_keeps_the_app_bound_refusal_alongside_the_imported_rows() {
        use ferryx_browser::browser::import::installed_cookies::{
            InstalledCookieImportError, InstalledCookieImportFailureReason,
        };

        let blocked = installed_cookie_import_block(Some(InstalledCookieImportError {
            reason: InstalledCookieImportFailureReason::AppBoundKeyRefused,
            message: "app-bound-key-refused: the browser refused its app-bound key".into(),
            hresult: Some(0x8004_A007),
            rows: Some(2),
        }))
        .expect("a named refusal is carried into the result, not dropped on the success path");
        assert_eq!(blocked.reason, "app-bound-key-refused");
        assert_eq!(
            blocked.skipped_count, 2,
            "the block names how many rows it cost"
        );
        assert_eq!(blocked.hresult.as_deref(), Some("0x8004A007"));

        let result = ImportInstalledBrowserCookiesResult {
            imported_count: 3,
            skipped_count: 2,
            blocked: Some(blocked),
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["importedCount"], 3);
        assert_eq!(json["blocked"]["reason"], "app-bound-key-refused");
        assert_eq!(json["blocked"]["skippedCount"], 2);
        assert_eq!(json["blocked"]["hresult"], "0x8004A007");

        assert!(installed_cookie_import_block(None).is_none());
        let clean = ImportInstalledBrowserCookiesResult {
            imported_count: 3,
            skipped_count: 2,
            blocked: None,
        };
        assert_eq!(
            serde_json::to_string(&clean).unwrap(),
            r#"{"importedCount":3,"skippedCount":2}"#
        );
    }

    #[test]
    fn failed_creation_forgets_the_installed_bridge_world() {
        let manager = BrowserManager::new();
        let state = manager
            .register_session(CreateBrowserRequest {
                browser_id: None,
                workspace_id: Some("ws-forget".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        record_session_created(&state.browser_id);
        let mut forgotten: Vec<String> = Vec::new();
        discard_failed_creation_with(&manager, &state.browser_id, |label| {
            forgotten.push(label.to_string())
        });
        assert_eq!(forgotten, vec![state.webview_label.clone()]);
        assert!(manager.get_state(&state.browser_id).is_err());
        assert!(!is_session_id_tracked(&state.browser_id));
    }

    #[test]
    fn failed_creation_prunes_created_session_id() {
        let manager = BrowserManager::new();
        let state = manager
            .register_session(CreateBrowserRequest {
                browser_id: None,
                workspace_id: Some("ws-prune".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        record_session_created(&state.browser_id);
        discard_failed_session(&manager, &state.browser_id);
        assert!(manager.get_state(&state.browser_id).is_err());
        assert!(
            !is_session_id_tracked(&state.browser_id),
            "a session whose creation failed must not stay in CREATED_SESSION_IDS"
        );
    }

    #[test]
    fn session_removed_during_install_discards_the_webview() {
        let manager = BrowserManager::new();
        let state = manager
            .register_session(CreateBrowserRequest {
                browser_id: None,
                workspace_id: Some("ws-install-race".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        let mut discarded = 0;
        assert!(discard_if_abandoned_after_install(
            || manager.get_state(&state.browser_id).is_ok(),
            || discarded += 1,
        )
        .is_ok());
        assert_eq!(discarded, 0, "a live session keeps its webview");
        manager.remove_session(&state.browser_id);
        let outcome = discard_if_abandoned_after_install(
            || manager.get_state(&state.browser_id).is_ok(),
            || discarded += 1,
        );
        assert!(outcome.unwrap_err().contains("abandoned"));
        assert_eq!(
            discarded, 1,
            "an abandoned session must close and forget its webview"
        );
    }

    #[test]
    fn timed_out_creation_queues_a_close_of_its_webview_before_discarding() {
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        discard_timed_out_creation_with(
            "browser-label-1",
            "browser-id-1",
            || calls.borrow_mut().push("discard".into()),
            |label, browser_id| {
                calls
                    .borrow_mut()
                    .push(format!("close {label} {browser_id}"))
            },
        );
        assert_eq!(
            calls.into_inner(),
            vec![
                "close browser-label-1 browser-id-1".to_string(),
                "discard".to_string()
            ],
            "a timed-out creation must queue its webview close before it drops the session"
        );
    }

    #[test]
    fn a_forwarded_snapshot_runs_text_mode_only_when_asked() {
        assert!(remote_snapshot_is_text(Some(
            &serde_json::json!({ "mode": "text" })
        )));
        assert!(!remote_snapshot_is_text(Some(
            &serde_json::json!({ "mode": "interactive" })
        )));
        assert!(!remote_snapshot_is_text(Some(&serde_json::json!({}))));
        assert!(!remote_snapshot_is_text(None));
    }

    #[test]
    fn webview2_private_profile_minimum_matches_the_documented_runtime() {
        assert!(webview2_version_is_below_private_profile_minimum(
            "100.0.1185.50"
        ));
        assert!(webview2_version_is_below_private_profile_minimum(
            "101.0.1210.38"
        ));
        assert!(!webview2_version_is_below_private_profile_minimum(
            "101.0.1210.39"
        ));
        assert!(!webview2_version_is_below_private_profile_minimum(
            "130.0.2849.68"
        ));
        assert!(webview2_version_is_below_private_profile_minimum("unknown"));
    }

    #[test]
    fn external_open_preserves_target_without_shell() {
        let tricky = "https://example.test/open?a=1&b=2%20\"quoted\"";
        assert_eq!(
            windows_open_request(tricky),
            WindowsOpenRequest::ShellExecute { target: tricky }
        );
    }

    #[test]
    fn keep_or_discard_fresh_webview_covers_both_branches() {
        assert!(keep_or_discard_fresh_webview(true).is_ok());
        let err = keep_or_discard_fresh_webview(false).unwrap_err();
        assert!(err.contains("abandoned"), "{err}");
    }

    #[test]
    fn a_minimized_host_creates_the_tab_webview_without_focus() {
        assert!(!focus_new_webview(true));
        assert!(focus_new_webview(false));
    }

    #[test]
    fn wait_deadline_clamps_huge_timeouts_without_overflow() {
        let now = tokio::time::Instant::now();
        assert_eq!(
            wait_deadline(now, Some(std::time::Duration::MAX)),
            now + MAX_WAIT_TIMEOUT
        );
        assert_eq!(
            wait_deadline(now, Some(std::time::Duration::from_millis(u64::MAX))),
            now + MAX_WAIT_TIMEOUT
        );
        assert_eq!(wait_deadline(now, None), now + DEFAULT_WAIT_TIMEOUT);
        assert_eq!(
            wait_deadline(now, Some(std::time::Duration::from_secs(2))),
            now + std::time::Duration::from_secs(2)
        );
    }

    #[test]
    fn test_build_wait_condition_script() {
        let s = build_wait_condition_script(&BrowserWaitCondition::Selector {
            selector: "#my-id".into(),
        });
        assert!(s.contains("document.querySelector"));

        let t = build_wait_condition_script(&BrowserWaitCondition::Text {
            text: "Loaded".into(),
        });
        assert!(t.contains("innerText.includes"));

        let u = build_wait_condition_script(&BrowserWaitCondition::UrlContains {
            fragment: "/done".into(),
        });
        assert!(u.contains("location.href.includes"));

        let lc = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "complete".into(),
        });
        assert!(lc.contains("document.readyState"));

        let li = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "interactive".into(),
        });
        assert!(li.contains("interactive"));
        assert!(li.contains("complete"));

        let f = build_wait_condition_script(&BrowserWaitCondition::Function {
            script: "1 + 1 === 2".into(),
        });
        assert!(f.contains("eval"));
    }

    #[test]
    fn test_build_wait_condition_script_load_and_domcontentloaded_states() {
        let load_script = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "load".into(),
        });
        assert!(
            load_script.contains(r#"document.readyState === "complete""#),
            r#"script for "load" must check document.readyState === "complete", got: {load_script}"#
        );
        assert!(
            !load_script.contains(r#"document.readyState === "load""#),
            r#"script for "load" must never check impossible document.readyState === "load""#
        );

        let dcl_script = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "domcontentloaded".into(),
        });
        assert!(
            dcl_script.contains(
                r#"document.readyState === "interactive" || document.readyState === "complete""#
            ),
            r#"script for "domcontentloaded" must check interactive or complete, got: {dcl_script}"#
        );
        assert!(
            !dcl_script.contains(r#"document.readyState === "domcontentloaded""#),
            r#"script for "domcontentloaded" must never check impossible document.readyState === "domcontentloaded""#
        );

        let upper_load = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "LOAD".into(),
        });
        assert!(upper_load.contains(r#"document.readyState === "complete""#));

        let upper_dcl = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "DOMContentLoaded".into(),
        });
        assert!(upper_dcl.contains(
            r#"document.readyState === "interactive" || document.readyState === "complete""#
        ));
    }

    #[test]
    fn test_truncate_eval_result() {
        let short = "small string".to_string();
        let (res, truncated) = truncate_eval_result(short.clone());
        assert_eq!(res, short);
        assert!(!truncated);

        let long = "中".repeat(30_000);
        let (res, truncated) = truncate_eval_result(long);
        assert!(truncated);
        assert!(res.len() <= 65536);
        assert!(std::str::from_utf8(res.as_bytes()).is_ok());
    }

    #[test]
    fn cookie_matches_url_like_a_browser_sends_it() {
        let matches = |cookie: &str, url: &str| {
            cookie_matches_url(
                &cookie::Cookie::parse(cookie).unwrap(),
                &url::Url::parse(url).unwrap(),
            )
        };
        assert!(matches(
            "s=1; Domain=127.0.0.1; Path=/; HttpOnly",
            "http://127.0.0.1:8080/app"
        ));
        assert!(!matches(
            "s=1; Domain=127.0.0.2; Path=/",
            "http://127.0.0.1/"
        ));
        assert!(matches("s=1; Domain=::1; Path=/", "http://[::1]:3000/"));
        assert!(matches(
            "s=1; Domain=example.com; Path=/",
            "https://example.com/"
        ));
        assert!(matches(
            "s=1; Domain=.example.com; Path=/",
            "https://Example.com/x"
        ));
        assert!(matches(
            "s=1; Domain=example.com; Path=/",
            "https://example.com./"
        ));
        assert!(!matches(
            "s=1; Domain=example.com; Path=/",
            "https://app.example.com/"
        ));
        assert!(!matches(
            "s=1; Domain=example.com; Path=/",
            "https://badexample.com/"
        ));
        assert!(!matches(
            "s=1; Domain=app.example.com; Path=/",
            "https://example.com/"
        ));
        assert!(!matches("s=1; Path=/", "https://example.com/"));
        assert!(matches(
            "s=1; Domain=example.com; Path=/docs",
            "https://example.com/docs/a"
        ));
        assert!(matches(
            "s=1; Domain=example.com; Path=/docs/",
            "https://example.com/docs/a"
        ));
        assert!(!matches(
            "s=1; Domain=example.com; Path=/docs",
            "https://example.com/docsx"
        ));
        assert!(!matches(
            "s=1; Domain=example.com; Path=/; Secure",
            "http://example.com/"
        ));
        assert!(matches(
            "s=1; Domain=example.com; Path=/; Secure",
            "https://example.com/"
        ));
        assert!(matches(
            "s=1; Domain=127.0.0.1; Path=/; Secure",
            "http://127.0.0.1/"
        ));
        assert!(matches(
            "s=1; Domain=localhost; Path=/; Secure",
            "http://localhost:5173/"
        ));
    }

    #[test]
    fn test_cookie_parse_and_script() {
        let raw = "a=1; b=2; c=3";
        let parsed = parse_document_cookie(raw);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].name, "a");
        assert_eq!(parsed[0].value, "1");

        let get_script = build_cookie_script("get", None, None, None, None).unwrap();
        assert!(get_script.contains("document.cookie"));

        let set_script =
            build_cookie_script("set", Some("k"), Some("v"), Some("example.com"), Some("/"))
                .unwrap();
        assert!(set_script.contains("document.cookie ="));
        assert!(set_script.contains("k=v"));
        assert!(set_script.contains("domain=example.com"));

        let clear_script = build_cookie_script("clear", Some("k"), None, None, None).unwrap();
        assert!(clear_script.contains("Max-Age=0") || clear_script.contains("expires="));
    }

    #[test]
    fn cookie_script_rejects_attribute_injection() {
        assert!(
            build_cookie_script("set", Some("k"), Some("v; domain=.evil.test"), None, None)
                .is_err()
        );
        assert!(build_cookie_script("set", Some("k; path=/"), Some("v"), None, None).is_err());
        assert!(build_cookie_script("set", Some("k"), Some("v\r\nX"), None, None).is_err());
        assert!(
            build_cookie_script("set", Some("k"), Some("v"), Some("a.com; secure"), None).is_err()
        );
        assert!(build_cookie_script("clear", Some("k"), None, None, Some("/; domain=x")).is_err());
        assert!(build_cookie_script("set", Some("k"), Some("a=b"), None, None).is_ok());
    }

    #[test]
    fn cookie_get_filter_ignores_action_case() {
        let entries = parse_document_cookie(r#""a=1; b=2""#);
        assert_eq!(entries.len(), 2);
        let filtered = filter_cookie_entries("GET", Some("b"), entries.clone());
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "b");
        assert_eq!(filter_cookie_entries("set", Some("b"), entries).len(), 2);
    }

    #[test]
    fn test_storage_script() {
        let script = |kind, action, key, value| {
            build_storage_script_extended(kind, action, key, value, false, None, None)
        };
        let get_s = script("local", "get", Some("key1"), None).unwrap();
        assert!(get_s.contains("localStorage.getItem"));

        let set_s = script("session", "set", Some("key2"), Some("val2")).unwrap();
        assert!(set_s.contains("sessionStorage.setItem"));

        let clear_k = script("local", "clear", Some("key1"), None).unwrap();
        assert!(clear_k.contains("localStorage.removeItem"));

        let clear_all = script("local", "clear", None, None).unwrap();
        assert!(clear_all.contains("localStorage.clear"));
    }

    #[test]
    fn test_storage_script_extended_all_and_scope() {
        let clear_all =
            build_storage_script_extended("local", "clear", None, None, true, None, None).unwrap();
        assert!(clear_all.contains("localStorage.clear"));

        let clear_domain = build_storage_script_extended(
            "local",
            "clear",
            None,
            None,
            false,
            None,
            Some("example.com"),
        )
        .unwrap();
        assert!(
            !clear_domain.contains("location.hostname.includes"),
            "a domain scope must not match by substring"
        );
        assert!(clear_domain.contains(r#"h === d || h.endsWith("." + d)"#));
        assert!(clear_domain.contains(r#""example.com""#));
        let dotted = build_storage_script_extended(
            "local",
            "clear",
            None,
            None,
            false,
            None,
            Some(".Example.COM"),
        )
        .unwrap();
        assert!(dotted.contains(r#""example.com""#));

        let clear_url = build_storage_script_extended(
            "session",
            "clear",
            None,
            None,
            false,
            Some("https://example.com/app"),
            None,
        )
        .unwrap();
        assert!(clear_url.contains("location.href.includes"));
        assert!(clear_url.contains("sessionStorage.clear"));
    }

    #[test]
    fn test_storage_script_extended_rejects_key_with_all() {
        let err =
            build_storage_script_extended("local", "clear", Some("mykey"), None, true, None, None)
                .expect_err("cannot specify both key and --all");
        assert!(err.contains("cannot specify both key and --all"));
    }

    #[test]
    fn test_browser_persistent_state_round_trip() {
        let mut local = std::collections::BTreeMap::new();
        local.insert("auth_token".to_string(), "xyz123".to_string());
        local.insert("theme".to_string(), "dark".to_string());

        let mut session = std::collections::BTreeMap::new();
        session.insert("draft_id".to_string(), "d-99".to_string());

        let state = BrowserPersistentState {
            version: 2,
            browser_id: "browser-test-1".into(),
            url: "https://example.com/dashboard".into(),
            cookies: vec![ferryx_browser::browser::state_cookies::PersistedCookie {
                name: "session".into(),
                value: "abc".into(),
                domain: Some("example.com".into()),
                path: Some("/".into()),
                expires_unix: Some(1_900_000_000),
                secure: true,
                http_only: true,
                same_site: Some("lax".into()),
            }],
            local_storage: local,
            session_storage: session,
        };

        let json = serde_json::to_string(&state).unwrap();
        let parsed: BrowserPersistentState = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, state);
    }

    #[test]
    fn test_browser_persistent_state_backward_compatibility() {
        let old_json = r#"{
            "version": 1,
            "browserId": "browser-legacy-1",
            "url": "https://example.com/login",
            "cookies": [
                { "name": "legacy_sid", "value": "old-val-123" }
            ],
            "localStorage": { "pref": "light" },
            "sessionStorage": {}
        }"#;

        let parsed: BrowserPersistentState = serde_json::from_str(old_json).unwrap();
        assert_eq!(parsed.version, 1);
        assert_eq!(parsed.browser_id, "browser-legacy-1");
        assert_eq!(parsed.cookies.len(), 1);
        assert_eq!(parsed.cookies[0].name, "legacy_sid");
        assert_eq!(parsed.cookies[0].value, "old-val-123");
        assert_eq!(parsed.cookies[0].path.as_deref(), Some("/"));
        assert!(!parsed.cookies[0].secure);
        assert!(!parsed.cookies[0].http_only);
    }

    #[test]
    fn test_persisted_cookie_from_to_cookie_preserves_httponly_and_attributes() {
        use cookie::time::OffsetDateTime;
        use cookie::{Cookie, SameSite};

        let original = Cookie::build(("session_token", "secret123"))
            .domain("auth.example.com")
            .path("/auth")
            .secure(true)
            .http_only(true)
            .same_site(SameSite::Strict)
            .expires(OffsetDateTime::from_unix_timestamp(1_893_456_000).unwrap())
            .build();

        let persisted =
            ferryx_browser::browser::state_cookies::PersistedCookie::from_cookie(&original);
        assert_eq!(persisted.name, "session_token");
        assert_eq!(persisted.value, "secret123");
        assert_eq!(persisted.domain.as_deref(), Some("auth.example.com"));
        assert_eq!(persisted.path.as_deref(), Some("/auth"));
        assert!(persisted.secure);
        assert!(persisted.http_only);
        assert_eq!(persisted.same_site.as_deref(), Some("strict"));
        assert_eq!(persisted.expires_unix, Some(1_893_456_000));

        let restored = persisted.to_cookie().unwrap();
        assert_eq!(restored.name(), "session_token");
        assert_eq!(restored.value(), "secret123");
        assert_eq!(restored.domain(), Some("auth.example.com"));
        assert_eq!(restored.path(), Some("/auth"));
        assert_eq!(restored.secure(), Some(true));
        assert_eq!(restored.http_only(), Some(true));
        assert_eq!(restored.same_site(), Some(SameSite::Strict));
    }

    #[test]
    fn test_browser_dump_state_script_contains_no_document_cookie() {
        assert!(!BROWSER_DUMP_STATE_SCRIPT.contains("document.cookie"));
    }

    #[tokio::test]
    async fn download_refused_before_registration_reports_no_record() {
        let id = uuid::Uuid::new_v4().to_string();
        let request = BrowserDownloadRequest {
            url: "http://127.0.0.1:9/file.bin".into(),
            file_path: String::new(),
            browser_id: None,
            cookies: Some("a=b".into()),
        };
        let error = download_with_registration_signal(&request, request.cookies.as_deref(), &id)
            .await
            .expect_err("a destination without a file name must fail");
        assert_eq!(error.code, IpcErrorCode::BrowserDownloadFailed);
        assert_eq!(
            error.message,
            "Browser download failed: download destination must name a file"
        );
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "downloadRegistered": false }))
        );
        assert!(ferryx_browser::browser::download::get_download(&id).is_none());
    }

    #[tokio::test]
    async fn download_failing_after_registration_reports_its_record() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let port = listener.local_addr().expect("stub addr").port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write 500");
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let id = uuid::Uuid::new_v4().to_string();
        let request = BrowserDownloadRequest {
            url: format!("http://127.0.0.1:{port}/file.bin"),
            file_path: dir.path().join("file.bin").to_string_lossy().into_owned(),
            browser_id: None,
            cookies: Some("a=b".into()),
        };
        let error = download_with_registration_signal(&request, request.cookies.as_deref(), &id)
            .await
            .expect_err("an HTTP 500 must fail");
        server.await.expect("stub server");
        assert_eq!(error.code, IpcErrorCode::BrowserDownloadFailed);
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "downloadRegistered": true, "downloadId": id }))
        );
        let record =
            ferryx_browser::browser::download::get_download(&id).expect("failed record kept");
        assert_eq!(
            record.status,
            ferryx_browser::browser::download::DownloadStatus::Failed
        );
    }

    #[test]
    fn test_save_browser_state_fails_on_unwritable_parent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").expect("write blocker file");
        let fake_path = blocker.join("nested").join("state.json");
        let err = write_browser_state_file(&fake_path, b"{}")
            .expect_err("creating a directory under a regular file must fail");
        assert_eq!(err.code, IpcErrorCode::InternalError);
        assert!(err.message.contains("failed to create directory"));
    }

    #[cfg(unix)]
    #[test]
    fn saved_browser_state_file_is_owner_only_and_replaces_existing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.json");
        std::fs::write(&path, b"old").expect("seed existing state");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_browser_state_file(&path, b"{\"v\":2}").expect("write state");
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"v\":2}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "state file holds session cookies and must be owner-only"
        );
    }

    #[test]
    fn storage_restore_requires_the_saved_origin() {
        assert!(same_web_origin("https://a.com/x", "https://a.com/y?q=1"));
        assert!(!same_web_origin("https://b.com/", "https://a.com/"));
        assert!(!same_web_origin("http://a.com/", "https://a.com/"));
        assert!(!same_web_origin("https://a.com:8443/", "https://a.com/"));
        assert!(!same_web_origin("about:blank", "about:blank"));
        assert!(!same_web_origin("not a url", "not a url"));
    }

    #[test]
    fn test_old_v1_load_domain_fallback() {
        let old_json = r#"{
            "version": 1,
            "browserId": "browser-legacy-1",
            "url": "https://auth.example.com:8443/login?redirect=1",
            "cookies": [
                { "name": "legacy_sid", "value": "old-val-123" }
            ],
            "localStorage": {},
            "sessionStorage": {}
        }"#;

        let parsed: BrowserPersistentState = serde_json::from_str(old_json).unwrap();
        let restored =
            prepare_restored_cookies(&parsed).expect("legacy v1 cookie restoration must succeed");
        assert_eq!(restored.len(), 1);
        let cookie = &restored[0];
        assert_eq!(cookie.name(), "legacy_sid");
        assert_eq!(cookie.value(), "old-val-123");
        assert_eq!(cookie.domain(), Some("auth.example.com"));
        assert_eq!(cookie.path(), Some("/"));
        assert_eq!(cookie.http_only(), Some(false));
        assert_eq!(cookie.secure(), Some(false));
    }

    #[test]
    fn test_old_v1_load_malformed_url_refusal() {
        let malformed_states = [
            r#"{
                "version": 1,
                "browserId": "b1",
                "url": "not-a-valid-url",
                "cookies": [{ "name": "c1", "value": "v1" }]
            }"#,
            r#"{
                "version": 1,
                "browserId": "b2",
                "url": "javascript:alert(1)",
                "cookies": [{ "name": "c2", "value": "v2" }]
            }"#,
            r#"{
                "version": 1,
                "browserId": "b3",
                "url": "",
                "cookies": [{ "name": "c3", "value": "v3" }]
            }"#,
        ];

        for raw_json in malformed_states {
            let state: BrowserPersistentState = serde_json::from_str(raw_json).unwrap();
            let err = prepare_restored_cookies(&state).expect_err(
                "cookie restoration with domainless cookie and malformed URL must fail",
            );
            assert_eq!(err.code, IpcErrorCode::InternalError);
        }
    }

    #[test]
    fn test_old_v1_load_preserves_explicit_domain_and_attributes() {
        let json = r#"{
            "version": 1,
            "browserId": "b1",
            "url": "https://example.com/login",
            "cookies": [
                {
                    "name": "explicit_cookie",
                    "value": "v_explicit",
                    "domain": "api.different.com",
                    "path": "/v1",
                    "secure": true,
                    "httpOnly": true,
                    "sameSite": "strict"
                }
            ]
        }"#;

        let state: BrowserPersistentState = serde_json::from_str(json).unwrap();
        let restored = prepare_restored_cookies(&state).unwrap();
        assert_eq!(restored.len(), 1);
        let cookie = &restored[0];
        assert_eq!(cookie.name(), "explicit_cookie");
        assert_eq!(cookie.domain(), Some("api.different.com"));
        assert_eq!(cookie.path(), Some("/v1"));
        assert_eq!(cookie.secure(), Some(true));
        assert_eq!(cookie.http_only(), Some(true));
        assert_eq!(cookie.same_site(), Some(cookie::SameSite::Strict));
    }

    #[test]
    fn test_browser_highlight_script_structure() {
        let script =
            crate::browser::picker::browser_highlight_script(".target-class", 1800).unwrap();
        assert!(script.contains(".target-class"));
        assert!(script.contains("1800"));
        assert!(script.contains("__ferryx_highlight_overlay"));
    }

    #[test]
    fn all_tabs_and_popups_use_chromium_cef_only() {
        use BrowserEngine::{Chromium, System};
        assert_eq!(requested_engine(false, None, true), Ok(Chromium));
        assert_eq!(requested_engine(false, Some(Chromium), true), Ok(Chromium));
        assert_eq!(requested_engine(true, None, true), Ok(Chromium));
        assert_eq!(requested_engine(false, Some(System), true), Ok(Chromium));
        assert_eq!(requested_engine(true, Some(System), true), Ok(Chromium));
        assert_eq!(requested_engine(false, Some(System), false), Ok(Chromium));
    }

    #[test]
    fn an_unproven_isolated_web_new_window_is_offered_off_windows_only() {
        assert!(!native_web_offer_allowed(TrustedBridgeKind::Isolated, true));
        assert!(native_web_offer_allowed(TrustedBridgeKind::Isolated, false));
        assert!(native_web_offer_allowed(
            TrustedBridgeKind::Unavailable,
            true
        ));
        assert!(native_web_offer_allowed(
            TrustedBridgeKind::Unavailable,
            false
        ));
    }

    #[test]
    fn contact_uri_validator_accepts_safe_mailto_and_tel_and_rejects_authority_or_other_schemes() {
        assert_eq!(
            validate_contact_uri("mailto:dev@example.com").unwrap(),
            "mailto:dev@example.com"
        );
        assert_eq!(
            validate_contact_uri("  mailto:a@b.com?subject=Hi  ").unwrap(),
            "mailto:a@b.com?subject=Hi"
        );
        assert_eq!(
            validate_contact_uri("tel:+1-555-123-4567").unwrap(),
            "tel:+1-555-123-4567"
        );
        assert_eq!(
            validate_contact_uri("tel:(555)123-4567;ext=42").unwrap(),
            "tel:(555)123-4567;ext=42"
        );

        for rejected in [
            "",
            "mailto:",
            "mailto:?",
            "mailto://evil.example/foo",
            "mailto:a@b.com#frag",
            "mailto:a@b.com\" /a \"C:\\secret.txt",
            "mailto:a@b.com?subject=hello world",
            "mailto:a@b.com?attach=/etc/passwd",
            "mailto:a@b.com?Attachment=~/.ssh/id_rsa",
            "mailto:a@b.com?x-attach=/tmp/file",
            "mailto:a@b.com?file=/etc/hosts",
            "tel:",
            "tel://evil.example/123",
            "tel:-flag",
            "tel:abc",
            "tel:+1234\n",
            "tel:+15551234567?evil=1",
            "tel:+15551234567#frag",
            "mailto:a@b.com\r\nBcc:evil@x.com",
            "https://example.com",
            "http://localhost:3000",
            "file:///etc/passwd",
            "javascript:alert(1)",
        ] {
            assert!(
                validate_contact_uri(rejected).is_err(),
                "contact URI {rejected:?} must be rejected"
            );
        }
    }
}
