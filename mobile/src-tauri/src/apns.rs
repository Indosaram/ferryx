//! Native APNs registration for the iOS shell.
//!
//! An iOS WKWebView has no `PushManager`, so the remote UI cannot use Web Push on the installed
//! app. This module registers with APNs and hands the device token to the web shell.
//!
//! It also owns the notification tap path shared by iOS and Android (`android_notify`): a tapped
//! notification's deep link is checked against the canonical relative forms, held in
//! [`PendingTapUrl`] until the page drains it with `take_pending_notification_url`, and forwarded
//! as a `ferryx:native-open-url` window event. On iOS the same delegate suppresses the OS banner
//! while the app is in front or the screen is being captured, and reports capture changes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::sync::OnceLock;

#[derive(Debug, Clone, Default)]
pub enum Registration {
    #[default]
    Idle,
    Registered(String),
    Failed(String),
}

/// A token plus the APNs environment it was minted for. A development build's token is only
/// valid on the sandbox host, so the gateway must be told which one to post to.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PushRegistration {
    pub token: String,
    pub sandbox: bool,
}

static STATE: OnceLock<Mutex<Registration>> = OnceLock::new();

fn state() -> &'static Mutex<Registration> {
    STATE.get_or_init(|| Mutex::new(Registration::Idle))
}

/// The start of the error a denied alert prompt returns.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub(crate) const PERMISSION_DENIED: &str = "notifications were not allowed";

/// Runs `work` on the main thread, or in place before the app handle exists.
#[cfg(target_os = "ios")]
pub(crate) fn on_main_thread(work: impl FnOnce() + Send + 'static) {
    match APP.get() {
        Some(app) => {
            if let Err(error) = app.run_on_main_thread(work) {
                eprintln!("main thread work was dropped: {error}");
            }
        }
        None => work(),
    }
}

pub fn set_registered(token: String) {
    *state()
        .lock()
        .expect("the APNs state lock is never poisoned") = Registration::Registered(token);
}

pub fn set_failed(reason: String) {
    *state()
        .lock()
        .expect("the APNs state lock is never poisoned") = Registration::Failed(reason);
}

pub fn current() -> Registration {
    state()
        .lock()
        .expect("the APNs state lock is never poisoned")
        .clone()
}

/// APNs hands the shell 32 raw bytes; the gateway validates exactly 64 lowercase hex characters.
pub fn hex_token(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The environment is decided here, not by the caller, because a mismatch is fatal: a token
/// minted for one environment answers `BadDeviceToken` on the other, and the gateway treats that
/// as a dead token and drops it.
///
/// What actually decides it is the signing profile: the `aps-environment` entitlement iOS embeds
/// comes from the profile, not from the plist this project ships. A development-signed build gets
/// the sandbox; Apple re-signs App Store and TestFlight builds with a distribution profile whose
/// entitlement is `production`. `debug_assertions` tracks that split for every build this repo
/// produces, and `PUSH_SANDBOX` overrides it for the one case it does not: a release build signed
/// with a development profile.
fn apns_sandbox() -> bool {
    resolve_sandbox(
        std::env::var("FERRYX_APNS_SANDBOX").ok().as_deref(),
        cfg!(debug_assertions),
    )
}

/// Pure resolution, so the split can be tested without mutating process-global env in a suite
/// that runs its cases in parallel.
fn resolve_sandbox(override_value: Option<&str>, debug_build: bool) -> bool {
    match override_value {
        Some("1") | Some("true") => true,
        Some("0") | Some("false") => false,
        _ => debug_build,
    }
}

/// The window event a tapped notification's link arrives as (`detail.url`); the page side is
/// `ui/src/remote/decisionDeepLink.ts`.
pub const NATIVE_OPEN_URL_EVENT: &str = "ferryx:native-open-url";
/// Where links tapped before the page listened are queued for `useDecisionDeepLink`.
pub const NATIVE_PENDING_OPEN_URLS_KEY: &str = "__ferryxPendingOpenUrls";
/// The window event carrying `{ captured: bool }` when screen recording or mirroring toggles.
pub const SCREEN_CAPTURE_EVENT: &str = "ferryx:screen-capture-changed";

const TAP_URL_PREFIXES: [&str; 5] = [
    "/?panel=decision&session=",
    "/?panel=session&session=",
    "/?panel=chat&thread=",
    "/#/supervisor?session=",
    // A due scheduled mail (`mail::notices`).
    "/?panel=mail&scheduled=",
];
/// The links that open a panel without naming a card: the hub's decision and session panels, and
/// a new-mail alert (a watching computer's sealed one, or the phone's own notice).
const PANEL_ONLY_TAP_URLS: [&str; 3] = ["/?panel=decision", "/?panel=session", "/?panel=mail"];
const MAX_TAP_URL_LEN: usize = 2048;

/// Accepts only the relative links the hub mints (`push_policy::{decision,session}_deep_link`,
/// `push_policy::supervisor_chat_deep_link`, plus the legacy `/#/supervisor?session=` form). The
/// session or thread value must be form-urlencoded ASCII whose escapes decode to printable ASCII,
/// so a scheme (`javascript:`, `https://`), a protocol-relative `//host`, a raw or escaped control
/// character, and any bidi override are all refused before the link reaches the page. Hub thread
/// ids (`thr-<uuid>`) and caller-chosen ones (percent-encoded by the hub) both pass that rule.
pub fn validate_tap_url(raw: &str) -> Option<String> {
    if raw.len() > MAX_TAP_URL_LEN {
        return None;
    }
    if PANEL_ONLY_TAP_URLS.contains(&raw) {
        return Some(raw.to_owned());
    }
    let value = TAP_URL_PREFIXES
        .iter()
        .find_map(|prefix| raw.strip_prefix(prefix))?;
    link_value_is_safe(value).then(|| raw.to_owned())
}

fn link_value_is_safe(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let Some(decoded) = bytes
                    .get(index + 1..index + 3)
                    .and_then(|hex| std::str::from_utf8(hex).ok())
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                else {
                    return false;
                };
                if !(0x20..0x7f).contains(&decoded) {
                    return false;
                }
                index += 3;
            }
            byte if byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'_' | b'.' | b'*' | b'+') =>
            {
                index += 1;
            }
            _ => return false,
        }
    }
    true
}

/// What a validated tap turned into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapDelivery {
    /// Not a canonical link; nothing is kept or forwarded.
    Dropped,
    /// The page has not drained the queue yet (cold launch): kept for
    /// `take_pending_notification_url`, and offered to any early listener as well.
    Queued(String),
    /// The page already drained once and is listening: forward it now.
    Dispatch(String),
}

/// The single-slot buffer for a tapped link. A tap that lands before the page subscribed (a cold
/// launch, or a reload) waits here; the newest tap wins, and the first drain also marks the page
/// as listening, so later taps go straight to the event.
#[derive(Debug, Default)]
pub struct PendingTapUrl {
    slot: Mutex<Option<String>>,
    listening: AtomicBool,
}

impl PendingTapUrl {
    pub const fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            listening: AtomicBool::new(false),
        }
    }

    pub fn offer(&self, raw: &str) -> TapDelivery {
        let Some(url) = validate_tap_url(raw) else {
            return TapDelivery::Dropped;
        };
        if self.listening.load(Ordering::Acquire) {
            return TapDelivery::Dispatch(url);
        }
        *self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(url.clone());
        TapDelivery::Queued(url)
    }

    /// Hands out the queued link at most once.
    pub fn take(&self) -> Option<String> {
        self.listening.store(true, Ordering::Release);
        self.slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Puts a link back when it could not be forwarded (no webview yet).
    fn requeue(&self, url: String) {
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(url);
        }
    }
}

static PENDING_TAP: PendingTapUrl = PendingTapUrl::new();
static APP: OnceLock<tauri::AppHandle> = OnceLock::new();

/// Keeps the handle the native tap and capture callbacks forward through.
pub fn remember_app(app: tauri::AppHandle) {
    let _ = APP.set(app);
}

/// The script that forwards a link to the page. The URL is embedded only as a JSON string
/// literal, so no character of it can break out of the expression.
pub fn native_open_url_script(url: &str, queue_for_cold_launch: bool) -> String {
    let url = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".into());
    let event = serde_json::to_string(NATIVE_OPEN_URL_EVENT).unwrap_or_default();
    let key = serde_json::to_string(NATIVE_PENDING_OPEN_URLS_KEY).unwrap_or_default();
    let queue = if queue_for_cold_launch {
        format!("var q=w[{key}];if(!Array.isArray(q)){{q=[];w[{key}]=q;}}q.push(u);")
    } else {
        String::new()
    };
    format!(
        "(function(){{var w=window;var u={url};{queue}w.dispatchEvent(new CustomEvent({event},{{detail:{{url:u}}}}));}})();"
    )
}

pub fn screen_capture_script(captured: bool) -> String {
    let event = serde_json::to_string(SCREEN_CAPTURE_EVENT).unwrap_or_default();
    format!("window.dispatchEvent(new CustomEvent({event},{{detail:{{captured:{captured}}}}}));")
}

fn eval_in_main_webview(script: &str) -> bool {
    use tauri::Manager;
    APP.get()
        .and_then(|app| app.get_webview_window("main"))
        .is_some_and(|window| window.eval(script).is_ok())
}

/// Entry point for a tapped notification on any platform.
pub fn deliver_notification_tap(raw: &str) -> TapDelivery {
    let delivery = PENDING_TAP.offer(raw);
    match &delivery {
        TapDelivery::Dropped => {}
        TapDelivery::Queued(url) => {
            // The slot keeps the link: the script may run in the document a page load is about to
            // replace. The page ignores the copy it already followed.
            eval_in_main_webview(&native_open_url_script(url, true));
        }
        TapDelivery::Dispatch(url) => {
            if !eval_in_main_webview(&native_open_url_script(url, false)) {
                PENDING_TAP.requeue(url.clone());
            }
        }
    }
    delivery
}

/// Drains the link a notification tap queued before the page listened, at most once.
#[tauri::command]
pub fn take_pending_notification_url() -> Option<String> {
    PENDING_TAP.take()
}

/// Whether the screen is being recorded, mirrored or AirPlayed. Only iOS reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenCaptureState {
    pub supported: bool,
    pub captured: bool,
}

static SCREEN_CAPTURED: AtomicBool = AtomicBool::new(false);

#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
fn set_screen_captured(captured: bool) {
    if SCREEN_CAPTURED.swap(captured, Ordering::AcqRel) != captured {
        let _ = eval_in_main_webview(&screen_capture_script(captured));
    }
}

#[tauri::command]
pub fn get_screen_captured() -> ScreenCaptureState {
    ScreenCaptureState {
        supported: cfg!(target_os = "ios"),
        captured: cfg!(target_os = "ios") && SCREEN_CAPTURED.load(Ordering::Acquire),
    }
}

/// `UNNotificationPresentationOptions` bits.
const PRESENT_SOUND: usize = 1 << 1;
const PRESENT_LIST: usize = 1 << 3;
const PRESENT_BANNER: usize = 1 << 4;
/// `UNNotificationInterruptionLevel.passive`.
const INTERRUPTION_PASSIVE: usize = 0;

/// Shared App Group identifier matching `FerryxSharedConstants.appGroupIdentifier` and
/// `mobile/scripts/ios-patches.mjs`.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
const APP_GROUP_ID: &str = "group.com.ferryx.mobile";
/// Shared replay ledger path inside the App Group container (`FerryxSharedConstants.seqLedgerRelativePath`).
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
const SEQ_LEDGER_RELATIVE_PATH: &str = "push/seq-ledger.json";
/// Sealed envelope kind carrying a silent notification withdrawal.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
const CLEAR_ENVELOPE_KIND: &str = "clear";

/// `UIBackgroundFetchResult` (`NSUInteger`) values passed to
/// `application:didReceiveRemoteNotification:fetchCompletionHandler:`.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
const BG_FETCH_NEW_DATA: usize = 0;
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
const BG_FETCH_NO_DATA: usize = 1;
#[allow(dead_code)]
const BG_FETCH_FAILED: usize = 2;

/// Raw representation of APNs `userInfo["envelope"]` before parsing (JSON string or serialized
/// `NSDictionary` bytes, matching `NotificationService.swift::extractEnvelope`).
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
enum RawEnvelopePayload<'a> {
    JsonStr(&'a str),
    JsonBytes(&'a [u8]),
}

#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
fn parse_raw_envelope(payload: RawEnvelopePayload<'_>) -> Option<crate::push_seal::SealedEnvelope> {
    match payload {
        RawEnvelopePayload::JsonStr(raw) => serde_json::from_str(raw).ok(),
        RawEnvelopePayload::JsonBytes(bytes) => serde_json::from_slice(bytes).ok(),
    }
}

/// Extracts a [`SealedEnvelope`](crate::push_seal::SealedEnvelope) from a JSON representation of
/// APNs `userInfo`, accepting either a JSON string or a JSON object under `"envelope"`.
#[cfg_attr(not(test), allow(dead_code))]
fn extract_envelope_from_user_info_json(
    user_info: &serde_json::Value,
) -> Option<crate::push_seal::SealedEnvelope> {
    match user_info.get("envelope")? {
        serde_json::Value::String(raw) => parse_raw_envelope(RawEnvelopePayload::JsonStr(raw)),
        serde_json::Value::Object(map) => {
            let bytes = serde_json::to_vec(map).ok()?;
            parse_raw_envelope(RawEnvelopePayload::JsonBytes(&bytes))
        }
        _ => None,
    }
}

#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
fn is_clear_envelope(envelope: &crate::push_seal::SealedEnvelope) -> bool {
    envelope.kind == CLEAR_ENVELOPE_KIND
}

/// Where the replay ledger lives: the App Group container shared with the notification extension,
/// or the app's own sandbox when the signing profile does not grant the group. Without the group
/// the extension cannot read the shared ledger either, so the app is its only reader.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
fn ledger_container(
    app_group: Option<std::path::PathBuf>,
    home: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    app_group.or_else(|| Some(home?.join("Library/Application Support")))
}

#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
fn shared_ledger_path_in(container: &std::path::Path) -> std::path::PathBuf {
    container.join(SEQ_LEDGER_RELATIVE_PATH)
}

/// Loads the seal key for `grant` (`seal-key:<grant>`), falling back to the legacy
/// `master-key-v1` Keychain account (matching `NotificationService.swift::loadSealKeyFromKeychain`).
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
fn load_seal_key_with_fallback<F>(
    grant: &str,
    mut load_account: F,
) -> Option<zeroize::Zeroizing<[u8; crate::push_seal::KEY_LEN]>>
where
    F: FnMut(&str) -> Option<zeroize::Zeroizing<[u8; crate::push_seal::KEY_LEN]>>,
{
    let primary = crate::push_seal::seal_key_account(grant);
    if let Some(key) = load_account(&primary) {
        return Some(key);
    }
    if primary != crate::push_seal::KEYCHAIN_MASTER_KEY_ACCOUNT {
        return load_account(crate::push_seal::KEYCHAIN_MASTER_KEY_ACCOUNT);
    }
    None
}

/// Outcome of evaluating a silent background remote notification for `kind == "clear"` withdrawal.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
enum BackgroundClearDecision {
    /// Not a `kind == "clear"` envelope; leave untouched for any other handler.
    NotClear,
    /// A `kind == "clear"` envelope failed key lookup, AEAD verification, replay check, or
    /// ledger persistence; do not withdraw notifications.
    Rejected,
    /// Authenticated `kind == "clear"` envelope; withdraw delivered notifications matching
    /// `structural_key`.
    Withdraw { structural_key: String },
}

/// Authenticates a silent `kind == "clear"` envelope against the shared
/// [`crate::push_seal::SeqLedger`], persisting the updated replay floor before authorizing
/// withdrawal of `envelope.structural_key`.
///
/// Non-`"clear"` envelopes return [`BackgroundClearDecision::NotClear`] without touching the key
/// store or ledger.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
fn process_clear_envelope<F>(
    envelope: &crate::push_seal::SealedEnvelope,
    ledger_path: &std::path::Path,
    mut load_key: F,
) -> BackgroundClearDecision
where
    F: FnMut(&str) -> Option<zeroize::Zeroizing<[u8; crate::push_seal::KEY_LEN]>>,
{
    if !is_clear_envelope(envelope) {
        return BackgroundClearDecision::NotClear;
    }
    if envelope.structural_key.trim().is_empty() {
        return BackgroundClearDecision::Rejected;
    }
    let Some(master_key) = load_key(&envelope.grant) else {
        return BackgroundClearDecision::Rejected;
    };
    let verified = crate::push_seal::with_ledger_lock(ledger_path, || {
        let mut ledger = crate::push_seal::SeqLedger::load_from_path(ledger_path)?;
        crate::push_seal::unseal_with_ledger(&*master_key, envelope, &mut ledger)?;
        ledger.save_to_path(ledger_path)?;
        Ok(())
    });
    if verified.is_err() {
        return BackgroundClearDecision::Rejected;
    }
    BackgroundClearDecision::Withdraw {
        structural_key: envelope.structural_key.clone(),
    }
}

#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
fn reset_ledger_grant_at_path(ledger_path: &std::path::Path, grant: &str) -> Result<(), String> {
    crate::push_seal::with_ledger_lock(ledger_path, || {
        let mut ledger = crate::push_seal::SeqLedger::load_from_path(ledger_path)?;
        ledger.reset_grant(grant);
        ledger.save_to_path(ledger_path)
    })
    .map_err(|e| e.to_string())
}

/// Returns true when a delivered notification matches `structural_key` via either its
/// `threadIdentifier` or `userInfo["structural_key"]`. Rejects empty/blank keys so an empty
/// default `threadIdentifier` can never match unrelated notifications.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
fn delivered_notification_matches_clear(
    structural_key: &str,
    thread_id: Option<&str>,
    user_info_structural_key: Option<&str>,
) -> bool {
    if structural_key.trim().is_empty() {
        return false;
    }
    thread_id == Some(structural_key) || user_info_structural_key == Some(structural_key)
}

/// The banner decision for a notification arriving while the app runs. In front (the in-app
/// alert chip already covers it) or while the screen is captured (nothing may leak into a
/// recording) the OS shows nothing; otherwise a passive alert only lands in the list.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
fn presentation_options(app_active: bool, captured: bool, interruption_level: usize) -> usize {
    if app_active || captured {
        0
    } else if interruption_level == INTERRUPTION_PASSIVE {
        PRESENT_LIST
    } else {
        PRESENT_BANNER | PRESENT_LIST | PRESENT_SOUND
    }
}

#[cfg(target_os = "ios")]
pub fn register_at_launch(app: tauri::AppHandle) {
    // The delegate must exist before the request goes out: APNs can answer on the next run loop,
    // and a selector added after that answer is a callback nobody is left to receive. Both steps
    // therefore run inside one main-thread block, install first.
    let _ = app.run_on_main_thread(move || {
        ios::install_delegate_methods_now();
        use objc2::MainThreadMarker;
        use objc2_ui_kit::UIApplication;
        // A fresh install has never asked, so this is also what makes the token exist. iOS
        // shows the prompt only while the app is foregrounded, which launch satisfies.
        match MainThreadMarker::new() {
            Some(mtm) => {
                UIApplication::sharedApplication(mtm).registerForRemoteNotifications();
                ios::record_launch_note("delegate installed, registerForRemoteNotifications sent");
            }
            None => ios::record_launch_note("no main thread marker at launch"),
        }
    });
}

/// Ensures a 32-byte E2EE push seal key exists for `grant` in shared App Group Keychain (iOS)
/// or app-private storage (Android), returning its base64url encoding for upload during APNs
/// registration.
#[tauri::command]
pub async fn cmd_mobile_ensure_push_seal_key(grant: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || crate::push_seal::ensure_push_seal_key(&grant))
        .await
        .map_err(|error| format!("push seal key worker failed: {error}"))?
}

/// Resets the persisted replay-protection sequence ledger for `grant` (called after key
/// rotation or device re-pair so fresh `seq = 1` envelopes are accepted).
#[tauri::command]
pub async fn cmd_mobile_reset_push_seq_ledger(grant: String) -> Result<(), String> {
    let grant = crate::push_seal::validate_grant(&grant)?;
    #[cfg(target_os = "ios")]
    {
        tauri::async_runtime::spawn_blocking(move || {
            // SAFETY: `ledger_path` only queries Foundation for the App Group container URL.
            let Some(ledger_path) = (unsafe { ios::ledger_path() }) else {
                return Err("push ledger directory unavailable".to_string());
            };
            reset_ledger_grant_at_path(&ledger_path, &grant)
        })
        .await
        .map_err(|error| format!("push seq ledger reset worker failed: {error}"))?
    }
    #[cfg(target_os = "android")]
    {
        tauri::async_runtime::spawn_blocking(move || {
            crate::push_seal::reset_push_seq_ledger(&grant)
        })
        .await
        .map_err(|error| format!("push seq ledger reset worker failed: {error}"))?
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        let _ = grant;
        Ok(())
    }
}

/// Asks for alert permission, registers with APNs, and returns the registered token and the
/// APNs environment that token belongs to.
///
/// Must run from a user gesture: iOS shows the prompt only then.
#[tauri::command]
pub async fn request_push_permission(
    app: tauri::AppHandle,
) -> Result<Option<PushRegistration>, String> {
    #[cfg(target_os = "ios")]
    {
        ios::install_delegate_methods(app.clone());
        ios::request(&app).await?;
        let sandbox = apns_sandbox();
        ios::await_token()
            .await
            .map(|token| Some(PushRegistration { token, sandbox }))
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = app;
        Ok(None)
    }
}

#[cfg(target_os = "ios")]
mod ios {
    use super::{hex_token, set_failed, set_registered, Registration};
    use std::sync::mpsc::{channel, Sender};
    use std::sync::Mutex;

    static PENDING: Mutex<Option<Sender<()>>> = Mutex::new(None);

    fn notify_waiter() {
        if let Some(sender) = PENDING
            .lock()
            .expect("the APNs pending lock is never poisoned")
            .take()
        {
            let _ = sender.send(());
        }
    }

    pub(super) fn handle_token(bytes: &[u8]) {
        let token = hex_token(bytes);
        record_launch_note(&format!("token received {}", token.len()));
        record_token_for_diagnostics(&token);
        crate::push::ios::store_token(&token, super::apns_sandbox());
        set_registered(token);
        notify_waiter();
    }

    /// Drops the token into the app container so a device-side check can read the exact value a
    /// run registered. The token is not a secret worth guarding beyond the app sandbox: it only
    /// addresses notifications for this install, and Apple invalidates it on uninstall.
    fn record_token_for_diagnostics(token: &str) {
        let Some(documents) = app_container_documents() else {
            return;
        };
        let _ = std::fs::create_dir_all(&documents);
        let _ = std::fs::write(documents.join("apns-token.txt"), token);
    }

    /// `$HOME/Documents` inside the sandbox: iOS sets `HOME` to the app container.
    fn app_container_documents() -> Option<std::path::PathBuf> {
        Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join("Documents"))
    }

    /// Leaves a breadcrumb for the launch path so a device check can tell "never called" from
    /// "called and APNs stayed silent", which look identical from outside the app. Each note is
    /// appended as its own line, prefixed with Unix epoch seconds.millis, so a later note never
    /// hides an earlier one.
    pub(super) fn record_launch_note(note: &str) {
        use std::io::Write;
        let Some(documents) = app_container_documents() else {
            return;
        };
        let _ = std::fs::create_dir_all(&documents);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| format!("{}.{:03}", elapsed.as_secs(), elapsed.subsec_millis()))
            .unwrap_or_else(|_| "0.000".into());
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(documents.join("apns-launch.txt"))
        {
            let _ = writeln!(file, "{stamp} {note}");
        }
    }

    /// `set_failed` that also reaches disk: the in-memory state dies with the process, and a
    /// device check can only read the file.
    fn fail_setup(reason: String) {
        record_launch_note(&format!("set_failed: {reason}"));
        set_failed(reason);
    }

    pub(super) fn handle_failure(reason: String) {
        record_failure_for_diagnostics(&reason);
        fail_setup(reason);
        notify_waiter();
    }

    fn record_failure_for_diagnostics(reason: &str) {
        let Some(documents) = app_container_documents() else {
            return;
        };
        let _ = std::fs::create_dir_all(&documents);
        let _ = std::fs::write(documents.join("apns-error.txt"), reason);
    }

    /// Adds the APNs callbacks to the app delegate `tao` already registered, rather than
    /// installing a second delegate or replacing an existing method.
    ///
    /// Hop to the main thread and install; callers that already run there use
    /// [`install_delegate_methods_now`] instead, because a queued hop would land after the APNs
    /// request and miss the answer it is waiting to receive.
    pub(super) fn install_delegate_methods(app: tauri::AppHandle) {
        let _ = app.run_on_main_thread(install_delegate_methods_now);
    }

    /// The class patching itself. Must run on the main thread, and must finish before
    /// `registerForRemoteNotifications` is sent.
    pub(super) fn install_delegate_methods_now() {
        use objc2::runtime::{AnyClass, AnyObject, Sel};
        use std::ffi::CStr;
        use std::sync::Once;

        static ONCE: Once = Once::new();
        ONCE.call_once(|| unsafe {
            // H1 diagnostics: the methods must land on the class of the live delegate object,
            // not merely on a class named `AppDelegate`.
            let live_class = match objc2::MainThreadMarker::new() {
                Some(mtm) => {
                    let app = objc2_ui_kit::UIApplication::sharedApplication(mtm);
                    let delegate: Option<objc2::rc::Retained<AnyObject>> =
                        objc2::msg_send![&*app, delegate];
                    match delegate {
                        Some(delegate) => delegate.class().name().to_string_lossy().into_owned(),
                        None => "<nil delegate>".to_string(),
                    }
                }
                None => "<off main thread>".to_string(),
            };
            record_launch_note(&format!("live delegate class: {live_class}"));
            let looked_up = AnyClass::get(c"AppDelegate");
            record_launch_note(&format!(
                "AnyClass::get(AppDelegate): {}",
                if looked_up.is_some() {
                    "found"
                } else {
                    "not found"
                }
            ));
            let Some(class) = looked_up else {
                fail_setup("the app delegate was not registered".into());
                return;
            };
            // `class` is already a shared reference to the registered class, so the cast
            // takes its address directly; reborrowing through `&*` is what clippy flags.
            let raw = class as *const AnyClass as *mut AnyClass;

            extern "C-unwind" fn did_register(
                _this: &AnyObject,
                _cmd: Sel,
                _application: *mut AnyObject,
                device_token: *mut AnyObject,
            ) {
                if device_token.is_null() {
                    handle_failure("APNs returned an empty device token".into());
                    return;
                }
                // SAFETY: the delegate passes a live NSData for the token as the second
                // Objective-C argument (`application:didRegisterForRemoteNotificationsWithDeviceToken:`).
                let data = unsafe { &*(device_token as *const objc2_foundation::NSData) };
                handle_token(&nsdata_bytes(data));
            }
            extern "C-unwind" fn did_fail(
                _this: &AnyObject,
                _cmd: Sel,
                _application: *mut AnyObject,
                error: *mut AnyObject,
            ) {
                let reason = if error.is_null() {
                    "APNs registration failed".to_string()
                } else {
                    // SAFETY: the delegate passes a live NSError as the second Objective-C
                    // argument (`application:didFailToRegisterForRemoteNotificationsWithError:`).
                    let error = unsafe { &*(error as *const objc2_foundation::NSError) };
                    format!("APNs registration failed: {}", error.localizedDescription())
                };
                handle_failure(reason);
            }
            const VOID_APP_OBJECT: &CStr = c"v@:@@";
            let registered_sel =
                Sel::register(c"application:didRegisterForRemoteNotificationsWithDeviceToken:");
            let failed_sel =
                Sel::register(c"application:didFailToRegisterForRemoteNotificationsWithError:");
            // `class_addMethod` answers false when the selector already exists, and it then
            // leaves the existing implementation in place. Swallowing that would surface only
            // as a 30-second wait with no token, so report it as the setup failure it is.
            let added_registered = objc2::ffi::class_addMethod(
                raw,
                registered_sel,
                std::mem::transmute::<
                    extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject, *mut AnyObject),
                    objc2::runtime::Imp,
                >(did_register),
                VOID_APP_OBJECT.as_ptr(),
            );
            let added_failed = objc2::ffi::class_addMethod(
                raw,
                failed_sel,
                std::mem::transmute::<
                    extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject, *mut AnyObject),
                    objc2::runtime::Imp,
                >(did_fail),
                VOID_APP_OBJECT.as_ptr(),
            );
            record_launch_note(&format!(
                "class_addMethod didRegisterForRemoteNotificationsWithDeviceToken: {}",
                added_registered.as_bool()
            ));
            record_launch_note(&format!(
                "class_addMethod didFailToRegisterForRemoteNotificationsWithError: {}",
                added_failed.as_bool()
            ));
            if !added_registered.as_bool() || !added_failed.as_bool() {
                fail_setup(
                    "another framework already handles the APNs delegate callbacks".to_string(),
                );
            }
            let did_receive_remote = std::mem::transmute::<
                extern "C-unwind" fn(
                    &AnyObject,
                    Sel,
                    *mut AnyObject,
                    *mut AnyObject,
                    &block2::Block<dyn Fn(usize)>,
                ),
                objc2::runtime::Imp,
            >(did_receive_remote_notification);
            let previous_remote = add_or_wrap(
                class,
                Sel::register(c"application:didReceiveRemoteNotification:fetchCompletionHandler:"),
                did_receive_remote,
                c"v@:@@@?",
            );
            let wrapped_remote = previous_remote.is_some();
            if let Some(previous) = previous_remote {
                let _ = PREVIOUS_DID_RECEIVE_REMOTE.set(std::mem::transmute::<
                    objc2::runtime::Imp,
                    DidReceiveRemoteImp,
                >(previous));
            }
            record_launch_note(if wrapped_remote {
                "wrapped application:didReceiveRemoteNotification:fetchCompletionHandler:"
            } else {
                "installed application:didReceiveRemoteNotification:fetchCompletionHandler:"
            });
            // UIKit reads the delegate's `respondsToSelector:` answers once, when the delegate
            // is assigned, and caches them. `tao` assigned it before these methods existed, so
            // without a re-assignment iOS never dispatches either callback (measured on device:
            // methods added, no token and no failure). Setting it again makes UIKit re-read.
            reassign_app_delegate();
            observe_did_become_active();
            install_notification_delegate();
            observe_screen_capture();
        });
    }

    type DidReceiveRemoteImp = unsafe extern "C-unwind" fn(
        &AnyObject,
        Sel,
        *mut AnyObject,
        *mut AnyObject,
        &block2::Block<dyn Fn(usize)>,
    );
    type DidReceiveImp = unsafe extern "C-unwind" fn(
        &AnyObject,
        Sel,
        *mut AnyObject,
        *mut AnyObject,
        &block2::Block<dyn Fn()>,
    );
    type WillPresentImp = unsafe extern "C-unwind" fn(
        &AnyObject,
        Sel,
        *mut AnyObject,
        *mut AnyObject,
        &block2::Block<dyn Fn(usize)>,
    );
    use objc2::runtime::{AnyClass, AnyObject, Sel};

    /// An implementation another framework (tao, a CarPlay scene, a push SDK) had already put on
    /// the delegate. Ours runs first and then hands the call, completion handler included, to it.
    static PREVIOUS_DID_RECEIVE_REMOTE: std::sync::OnceLock<DidReceiveRemoteImp> =
        std::sync::OnceLock::new();
    static PREVIOUS_DID_RECEIVE: std::sync::OnceLock<DidReceiveImp> = std::sync::OnceLock::new();
    static PREVIOUS_WILL_PRESENT: std::sync::OnceLock<WillPresentImp> = std::sync::OnceLock::new();

    unsafe fn finish_unhandled_remote_notification(
        this: &AnyObject,
        cmd: Sel,
        application: *mut AnyObject,
        user_info: *mut AnyObject,
        completion: &block2::Block<dyn Fn(usize)>,
    ) {
        match PREVIOUS_DID_RECEIVE_REMOTE.get() {
            // SAFETY: the stored implementation has exactly this selector's signature.
            Some(previous) => previous(this, cmd, application, user_info, completion),
            None => completion.call((super::BG_FETCH_NO_DATA,)),
        }
    }

    extern "C-unwind" fn did_receive_remote_notification(
        this: &AnyObject,
        cmd: Sel,
        application: *mut AnyObject,
        user_info: *mut AnyObject,
        completion: &block2::Block<dyn Fn(usize)>,
    ) {
        // SAFETY: UIKit passes a live NSDictionary (or nil) for `userInfo`.
        let envelope = unsafe { extract_envelope_from_user_info(user_info) };
        // A silent agent withdrawal keeps its own path below; relay signals go to the hooks.
        if !envelope.as_ref().is_some_and(super::is_clear_envelope) {
            // SAFETY: as above.
            let signal = unsafe { user_info_json(user_info) }
                .and_then(|info| crate::push::fields_from_apns(&info));
            if let Some(fields) = signal {
                crate::push::ios::handle_signal(fields, completion);
                return;
            }
        }
        let Some(envelope) = envelope else {
            unsafe {
                finish_unhandled_remote_notification(this, cmd, application, user_info, completion);
            }
            return;
        };
        if !super::is_clear_envelope(&envelope) {
            unsafe {
                finish_unhandled_remote_notification(this, cmd, application, user_info, completion);
            }
            return;
        }
        // SAFETY: `ledger_path` only queries Foundation for the App Group container URL.
        let Some(ledger_path) = (unsafe { ledger_path() }) else {
            record_launch_note("silent clear rejected: ledger directory unavailable");
            unsafe {
                finish_unhandled_remote_notification(this, cmd, application, user_info, completion);
            }
            return;
        };
        match super::process_clear_envelope(&envelope, &ledger_path, load_seal_key_from_keychain) {
            super::BackgroundClearDecision::Withdraw { structural_key } => {
                record_launch_note("silent clear verified; withdrawing delivered notifications");
                let completion = completion.copy();
                // SAFETY: queries UNUserNotificationCenter and invokes the heap-copied completion
                // handler when matching delivered notifications have been removed.
                unsafe { withdraw_delivered_notifications(structural_key, completion) };
            }
            super::BackgroundClearDecision::Rejected => {
                record_launch_note("silent clear rejected: key, auth, replay, or ledger failed");
                unsafe {
                    finish_unhandled_remote_notification(
                        this,
                        cmd,
                        application,
                        user_info,
                        completion,
                    );
                }
            }
            super::BackgroundClearDecision::NotClear => unsafe {
                finish_unhandled_remote_notification(this, cmd, application, user_info, completion);
            },
        }
    }

    unsafe fn nsstring_object_to_rust(value: &AnyObject) -> Option<String> {
        let string_class = AnyClass::get(c"NSString")?;
        let is_string: objc2::runtime::Bool = objc2::msg_send![value, isKindOfClass: string_class];
        if !is_string.as_bool() {
            return None;
        }
        let utf8: *const std::ffi::c_char = objc2::msg_send![value, UTF8String];
        if utf8.is_null() {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr(utf8)
                .to_string_lossy()
                .into_owned(),
        )
    }

    unsafe fn dict_string_value(dict: &AnyObject, key_name: &str) -> Option<String> {
        let key = objc2_foundation::NSString::from_str(key_name);
        let value: Option<objc2::rc::Retained<AnyObject>> =
            objc2::msg_send![dict, objectForKey: &*key];
        let value = value?;
        nsstring_object_to_rust(&value)
    }

    /// Reads `userInfo["envelope"]`, accepting either a JSON `NSString` or a JSON-compatible
    /// `NSDictionary` (matching `NotificationService.swift::extractEnvelope`).
    unsafe fn extract_envelope_from_user_info(
        user_info: *mut AnyObject,
    ) -> Option<crate::push_seal::SealedEnvelope> {
        let user_info = user_info.as_ref()?;
        let key = objc2_foundation::NSString::from_str("envelope");
        let value: Option<objc2::rc::Retained<AnyObject>> =
            objc2::msg_send![user_info, objectForKey: &*key];
        let value = value?;

        if let Some(raw) = nsstring_object_to_rust(&value) {
            return super::parse_raw_envelope(super::RawEnvelopePayload::JsonStr(&raw));
        }

        let dict_class = AnyClass::get(c"NSDictionary")?;
        let is_dict: objc2::runtime::Bool = objc2::msg_send![&*value, isKindOfClass: dict_class];
        if !is_dict.as_bool() {
            return None;
        }
        let json_class = AnyClass::get(c"NSJSONSerialization")?;
        let is_valid: objc2::runtime::Bool =
            objc2::msg_send![json_class, isValidJSONObject: &*value];
        if !is_valid.as_bool() {
            return None;
        }
        let data: Result<
            objc2::rc::Retained<objc2_foundation::NSData>,
            objc2::rc::Retained<objc2_foundation::NSError>,
        > = objc2::msg_send![
            json_class,
            dataWithJSONObject: &*value,
            options: 0usize,
            error: _
        ];
        let data = data.ok()?;
        let bytes = nsdata_bytes(&data);
        super::parse_raw_envelope(super::RawEnvelopePayload::JsonBytes(&bytes))
    }

    /// The whole `userInfo` as JSON; APNs payloads are JSON objects.
    unsafe fn user_info_json(user_info: *mut AnyObject) -> Option<serde_json::Value> {
        let user_info = user_info.as_ref()?;
        let json_class = AnyClass::get(c"NSJSONSerialization")?;
        let is_valid: objc2::runtime::Bool =
            objc2::msg_send![json_class, isValidJSONObject: user_info];
        if !is_valid.as_bool() {
            return None;
        }
        let data: Result<
            objc2::rc::Retained<objc2_foundation::NSData>,
            objc2::rc::Retained<objc2_foundation::NSError>,
        > = objc2::msg_send![
            json_class,
            dataWithJSONObject: user_info,
            options: 0usize,
            error: _
        ];
        let data = data.ok()?;
        serde_json::from_slice(&nsdata_bytes(&data)).ok()
    }

    pub(super) unsafe fn ledger_path() -> Option<std::path::PathBuf> {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        super::ledger_container(app_group_container(), home)
            .map(|container| super::shared_ledger_path_in(&container))
    }

    unsafe fn app_group_container() -> Option<std::path::PathBuf> {
        let fm_class = AnyClass::get(c"NSFileManager")?;
        let fm: Option<objc2::rc::Retained<AnyObject>> = objc2::msg_send![fm_class, defaultManager];
        let fm = fm?;
        let group = objc2_foundation::NSString::from_str(super::APP_GROUP_ID);
        let url: Option<objc2::rc::Retained<AnyObject>> = objc2::msg_send![
            &*fm,
            containerURLForSecurityApplicationGroupIdentifier: &*group
        ];
        let url = url?;
        let path: Option<objc2::rc::Retained<objc2_foundation::NSString>> =
            objc2::msg_send![&*url, path];
        Some(std::path::PathBuf::from(path?.to_string()))
    }

    fn load_keychain_seal_key_item(
        account: &str,
    ) -> Option<zeroize::Zeroizing<[u8; crate::push_seal::KEY_LEN]>> {
        use core_foundation::base::{CFType, CFTypeRef, TCFType};
        use core_foundation::boolean::CFBoolean;
        use core_foundation::data::{CFData, CFDataRef};
        use core_foundation::dictionary::CFDictionary;
        use core_foundation::string::{CFString, CFStringRef};
        use security_framework_sys::base::errSecSuccess;
        use security_framework_sys::item::{
            kSecAttrAccessGroup, kSecAttrAccount, kSecAttrService, kSecClass,
            kSecClassGenericPassword, kSecReturnData,
        };
        use security_framework_sys::keychain_item::SecItemCopyMatching;

        fn cf_key(constant: CFStringRef) -> CFString {
            // SAFETY: Security.framework key constants are immortal CFStrings.
            unsafe { CFString::wrap_under_get_rule(constant) }
        }

        let mut pairs: Vec<(CFString, CFType)> = vec![
            (
                cf_key(unsafe { kSecClass }),
                cf_key(unsafe { kSecClassGenericPassword }).as_CFType(),
            ),
            (
                cf_key(unsafe { kSecAttrService }),
                CFString::new(crate::push_seal::KEYCHAIN_SERVICE).as_CFType(),
            ),
            (
                cf_key(unsafe { kSecAttrAccount }),
                CFString::new(account).as_CFType(),
            ),
            (
                cf_key(unsafe { kSecReturnData }),
                CFBoolean::true_value().as_CFType(),
            ),
        ];
        if let Some(access_group) = crate::push_seal::ios_keychain_access_group() {
            pairs.push((
                cf_key(unsafe { kSecAttrAccessGroup }),
                CFString::new(&access_group).as_CFType(),
            ));
        }
        let query = CFDictionary::from_CFType_pairs(&pairs);
        let mut result: CFTypeRef = std::ptr::null();
        // SAFETY: valid CFDictionary query and out-pointer.
        let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
        if status != errSecSuccess || result.is_null() {
            return None;
        }
        // SAFETY: with kSecReturnData, result is an owned CFDataRef.
        let data = unsafe { CFData::wrap_under_create_rule(result as CFDataRef) };
        let bytes = data.bytes();
        if bytes.len() != crate::push_seal::KEY_LEN {
            return None;
        }
        let mut key = zeroize::Zeroizing::new([0u8; crate::push_seal::KEY_LEN]);
        key.copy_from_slice(bytes);
        Some(key)
    }

    fn load_seal_key_from_keychain(
        grant: &str,
    ) -> Option<zeroize::Zeroizing<[u8; crate::push_seal::KEY_LEN]>> {
        super::load_seal_key_with_fallback(grant, load_keychain_seal_key_item)
    }

    unsafe fn collect_matching_delivered_ids(
        delivered: *mut AnyObject,
        structural_key: &str,
    ) -> Vec<objc2::rc::Retained<objc2_foundation::NSString>> {
        use objc2::rc::Retained;
        let Some(delivered) = delivered.as_ref() else {
            return Vec::new();
        };
        let count: usize = objc2::msg_send![delivered, count];
        let mut matching = Vec::new();
        for index in 0..count {
            let notification: Option<Retained<AnyObject>> =
                objc2::msg_send![delivered, objectAtIndex: index];
            let Some(notification) = notification else {
                continue;
            };
            let request: Option<Retained<AnyObject>> = objc2::msg_send![&*notification, request];
            let Some(request) = request else {
                continue;
            };
            let identifier: Option<Retained<objc2_foundation::NSString>> =
                objc2::msg_send![&*request, identifier];
            let Some(identifier) = identifier else {
                continue;
            };
            let content: Option<Retained<AnyObject>> = objc2::msg_send![&*request, content];
            let Some(content) = content else {
                continue;
            };
            let thread_id: Option<Retained<objc2_foundation::NSString>> =
                objc2::msg_send![&*content, threadIdentifier];
            let thread_id = thread_id.map(|s| s.to_string());
            let user_info: Option<Retained<AnyObject>> = objc2::msg_send![&*content, userInfo];
            let user_info_key = match user_info.as_deref() {
                Some(dict) => dict_string_value(dict, "structural_key"),
                None => None,
            };
            if super::delivered_notification_matches_clear(
                structural_key,
                thread_id.as_deref(),
                user_info_key.as_deref(),
            ) {
                matching.push(identifier);
            }
        }
        matching
    }

    struct SendCompletionBlock(block2::RcBlock<dyn Fn(usize)>);
    // SAFETY: Objective-C heap-copied blocks (`Block::copy`) are atomically reference-counted and
    // safe to transport back to the main thread where UIKit requires `fetchCompletionHandler` to
    // be invoked.
    unsafe impl Send for SendCompletionBlock {}

    unsafe fn withdraw_delivered_notifications(
        structural_key: String,
        completion: block2::RcBlock<dyn Fn(usize)>,
    ) {
        use objc2_user_notifications::UNUserNotificationCenter;
        use std::sync::{Arc, Mutex, PoisonError};

        let center = UNUserNotificationCenter::currentNotificationCenter();
        let completion_slot = Arc::new(Mutex::new(Some(SendCompletionBlock(completion))));
        let handler = block2::RcBlock::new(move |delivered: *mut AnyObject| {
            // SAFETY: UNUserNotificationCenter invokes this callback with a live
            // NSArray<UNNotification *> (or nil).
            let ids = unsafe { collect_matching_delivered_ids(delivered, &structural_key) };
            if !ids.is_empty() {
                let array = objc2_foundation::NSArray::from_retained_slice(&ids);
                let center = UNUserNotificationCenter::currentNotificationCenter();
                center.removeDeliveredNotificationsWithIdentifiers(&array);
            }
            let slot = Arc::clone(&completion_slot);
            let dispatched = super::APP
                .get()
                .and_then(|app| {
                    let main_slot = Arc::clone(&slot);
                    app.run_on_main_thread(move || {
                        if let Some(block) = main_slot
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .take()
                        {
                            block.0.call((super::BG_FETCH_NEW_DATA,));
                        }
                    })
                    .ok()
                })
                .is_some();
            if !dispatched {
                if let Some(block) = slot.lock().unwrap_or_else(PoisonError::into_inner).take() {
                    block.0.call((super::BG_FETCH_NEW_DATA,));
                }
            }
        });
        let _: () = objc2::msg_send![
            &*center,
            getDeliveredNotificationsWithCompletionHandler: &*handler
        ];
    }

    extern "C-unwind" fn did_receive_response(
        this: &AnyObject,
        cmd: Sel,
        center: *mut AnyObject,
        response: *mut AnyObject,
        completion: &block2::Block<dyn Fn()>,
    ) {
        // SAFETY: UIKit passes a live UNNotificationResponse (or nil).
        if unsafe { is_attention_response(response) } {
            if let Ok(platform) = crate::mail::keystore::app_platform() {
                crate::mail::alerts::spawn_run(
                    platform,
                    crate::mail::alerts::Reason::AttentionNotice,
                );
            }
        }
        // SAFETY: as above.
        if let Some(url) = unsafe { response_url(response) } {
            let delivery = super::deliver_notification_tap(&url);
            record_launch_note(match delivery {
                super::TapDelivery::Dropped => "notification tap dropped: not a canonical link",
                super::TapDelivery::Queued(_) => "notification tap queued",
                super::TapDelivery::Dispatch(_) => "notification tap forwarded",
            });
        }
        match PREVIOUS_DID_RECEIVE.get() {
            // SAFETY: the stored implementation has exactly this selector's signature.
            Some(previous) => unsafe { previous(this, cmd, center, response, completion) },
            None => completion.call(()),
        }
    }

    extern "C-unwind" fn will_present_notification(
        this: &AnyObject,
        cmd: Sel,
        center: *mut AnyObject,
        notification: *mut AnyObject,
        completion: &block2::Block<dyn Fn(usize)>,
    ) {
        let captured = super::SCREEN_CAPTURED.load(std::sync::atomic::Ordering::Acquire);
        // A due scheduled send has no in-app chip, so it is announced in front too.
        // SAFETY: UIKit calls this on the main thread with a live UNNotification.
        if !captured && unsafe { is_due_mail_notice(notification) } {
            completion.call((super::PRESENT_BANNER | super::PRESENT_LIST | super::PRESENT_SOUND,));
            return;
        }
        // SAFETY: UIKit calls this on the main thread with a live UNNotification.
        let (active, level) = unsafe { (app_is_active(), interruption_level(notification)) };
        if active || captured {
            completion.call((0,));
            return;
        }
        match PREVIOUS_WILL_PRESENT.get() {
            // SAFETY: the stored implementation has exactly this selector's signature.
            Some(previous) => unsafe { previous(this, cmd, center, notification, completion) },
            None => completion.call((super::presentation_options(active, captured, level),)),
        }
    }

    unsafe fn app_is_active() -> bool {
        let Some(mtm) = objc2::MainThreadMarker::new() else {
            return false;
        };
        let app = objc2_ui_kit::UIApplication::sharedApplication(mtm);
        // `UIApplicationStateActive` is 0.
        let state: isize = objc2::msg_send![&*app, applicationState];
        state == 0
    }

    unsafe fn is_due_mail_notice(notification: *mut AnyObject) -> bool {
        let Some(notification) = notification.as_ref() else {
            return false;
        };
        let request: *mut AnyObject = objc2::msg_send![notification, request];
        let Some(request) = request.as_ref() else {
            return false;
        };
        let identifier: *mut objc2_foundation::NSString = objc2::msg_send![request, identifier];
        identifier
            .as_ref()
            .is_some_and(|identifier| crate::mail::notices::is_due_notice(&identifier.to_string()))
    }

    unsafe fn interruption_level(notification: *mut AnyObject) -> usize {
        let Some(notification) = notification.as_ref() else {
            return 1;
        };
        let request: *mut AnyObject = objc2::msg_send![notification, request];
        let Some(request) = request.as_ref() else {
            return 1;
        };
        let content: *mut AnyObject = objc2::msg_send![request, content];
        match content.as_ref() {
            Some(content) => objc2::msg_send![content, interruptionLevel],
            None => 1,
        }
    }

    /// `response.notification.request.content.userInfo["url"]`, when it is a string.
    unsafe fn response_user_info(response: *mut AnyObject) -> Option<*mut AnyObject> {
        let response = response.as_ref()?;
        let notification: *mut AnyObject = objc2::msg_send![response, notification];
        let request: *mut AnyObject = objc2::msg_send![notification.as_ref()?, request];
        let content: *mut AnyObject = objc2::msg_send![request.as_ref()?, content];
        Some(objc2::msg_send![content.as_ref()?, userInfo])
    }

    /// Whether the tapped notification is the relay's attention notice.
    unsafe fn is_attention_response(response: *mut AnyObject) -> bool {
        response_user_info(response)
            .and_then(|user_info| user_info_json(user_info))
            .is_some_and(|info| info["ferryx"]["kind"] == "attention-notice")
    }

    unsafe fn response_url(response: *mut AnyObject) -> Option<String> {
        let user_info = response_user_info(response)?;
        let key = objc2_foundation::NSString::from_str("url");
        let value: *mut AnyObject = objc2::msg_send![user_info.as_ref()?, objectForKey: &*key];
        let value = value.as_ref()?;
        let string_class = AnyClass::get(c"NSString")?;
        let is_string: objc2::runtime::Bool = objc2::msg_send![value, isKindOfClass: string_class];
        if !is_string.as_bool() {
            return None;
        }
        let utf8: *const std::ffi::c_char = objc2::msg_send![value, UTF8String];
        if utf8.is_null() {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr(utf8)
                .to_string_lossy()
                .into_owned(),
        )
    }

    /// Puts our method on `class`, or, when the class already answers the selector, swaps ours in
    /// and keeps the original so it still runs after us. Returns the original, if any.
    unsafe fn add_or_wrap(
        class: &AnyClass,
        selector: Sel,
        implementation: objc2::runtime::Imp,
        types: &std::ffi::CStr,
    ) -> Option<objc2::runtime::Imp> {
        match class.instance_method(selector) {
            Some(method) => Some(method.set_implementation(implementation)),
            None => {
                let raw = class as *const AnyClass as *mut AnyClass;
                let added =
                    objc2::ffi::class_addMethod(raw, selector, implementation, types.as_ptr());
                if !added.as_bool() {
                    record_launch_note("notification delegate method could not be added");
                }
                None
            }
        }
    }

    /// Becomes (or extends) the `UNUserNotificationCenter` delegate. A delegate another framework
    /// installed first keeps its object and its behaviour: our methods wrap its own.
    unsafe fn install_notification_delegate() {
        use objc2::rc::Retained;
        let Some(center_class) = AnyClass::get(c"UNUserNotificationCenter") else {
            record_launch_note("notification delegate skipped: UNUserNotificationCenter not found");
            return;
        };
        let center: Retained<AnyObject> = objc2::msg_send![center_class, currentNotificationCenter];
        let existing: Option<Retained<AnyObject>> = objc2::msg_send![&*center, delegate];
        let target = match existing.clone() {
            Some(delegate) => delegate,
            None => {
                let Some(mtm) = objc2::MainThreadMarker::new() else {
                    record_launch_note("notification delegate skipped: off the main thread");
                    return;
                };
                let app = objc2_ui_kit::UIApplication::sharedApplication(mtm);
                let delegate: Option<Retained<AnyObject>> = objc2::msg_send![&*app, delegate];
                let Some(delegate) = delegate else {
                    record_launch_note("notification delegate skipped: nil app delegate");
                    return;
                };
                delegate
            }
        };
        let class = target.class();
        const DELEGATE_TYPES: &std::ffi::CStr = c"v@:@@@?";
        let did_receive = std::mem::transmute::<
            extern "C-unwind" fn(
                &AnyObject,
                Sel,
                *mut AnyObject,
                *mut AnyObject,
                &block2::Block<dyn Fn()>,
            ),
            objc2::runtime::Imp,
        >(did_receive_response);
        let will_present = std::mem::transmute::<
            extern "C-unwind" fn(
                &AnyObject,
                Sel,
                *mut AnyObject,
                *mut AnyObject,
                &block2::Block<dyn Fn(usize)>,
            ),
            objc2::runtime::Imp,
        >(will_present_notification);
        if let Some(previous) = add_or_wrap(
            class,
            Sel::register(
                c"userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:",
            ),
            did_receive,
            DELEGATE_TYPES,
        ) {
            let _ = PREVIOUS_DID_RECEIVE
                .set(std::mem::transmute::<objc2::runtime::Imp, DidReceiveImp>(
                    previous,
                ));
        }
        if let Some(previous) = add_or_wrap(
            class,
            Sel::register(c"userNotificationCenter:willPresentNotification:withCompletionHandler:"),
            will_present,
            DELEGATE_TYPES,
        ) {
            let _ = PREVIOUS_WILL_PRESENT
                .set(std::mem::transmute::<objc2::runtime::Imp, WillPresentImp>(
                    previous,
                ));
        }
        // Assigning (or re-assigning) the delegate makes UNUserNotificationCenter re-read which
        // optional methods it answers, the same cache refresh `reassign_app_delegate` needs.
        let _: () = objc2::msg_send![&*center, setDelegate: std::ptr::null_mut::<AnyObject>()];
        let _: () = objc2::msg_send![&*center, setDelegate: &*target];
        std::mem::forget(target);
        record_launch_note(if existing.is_some() {
            "notification delegate wrapped the installed one"
        } else {
            "notification delegate installed on the app delegate"
        });
    }

    unsafe fn screen_is_captured() -> bool {
        let Some(screen_class) = AnyClass::get(c"UIScreen") else {
            return false;
        };
        let screen: *mut AnyObject = objc2::msg_send![screen_class, mainScreen];
        match screen.as_ref() {
            Some(screen) => {
                let captured: objc2::runtime::Bool = objc2::msg_send![screen, isCaptured];
                captured.as_bool()
            }
            None => false,
        }
    }

    /// Seeds the capture state and follows `UIScreenCapturedDidChangeNotification`.
    unsafe fn observe_screen_capture() {
        use objc2::rc::Retained;
        super::set_screen_captured(screen_is_captured());
        let (Some(center_class), Some(queue_class)) = (
            AnyClass::get(c"NSNotificationCenter"),
            AnyClass::get(c"NSOperationQueue"),
        ) else {
            record_launch_note("capture observer skipped: Foundation classes not found");
            return;
        };
        let center: Retained<AnyObject> = objc2::msg_send![center_class, defaultCenter];
        let main_queue: Retained<AnyObject> = objc2::msg_send![queue_class, mainQueue];
        let name = objc2_foundation::NSString::from_str("UIScreenCapturedDidChangeNotification");
        let block = block2::RcBlock::new(|_notification: *mut AnyObject| {
            // SAFETY: the observer runs on the main operation queue.
            super::set_screen_captured(unsafe { screen_is_captured() });
        });
        let observer: Option<Retained<AnyObject>> = objc2::msg_send![
            &*center,
            addObserverForName: &*name,
            object: std::ptr::null_mut::<AnyObject>(),
            queue: &*main_queue,
            usingBlock: &*block
        ];
        record_launch_note(if observer.is_some() {
            "capture observer installed"
        } else {
            "capture observer was not installed"
        });
    }

    /// Re-assigns the live app delegate to itself so UIKit refreshes its cached selector table.
    /// `UIApplication.delegate` does not own the object, so the delegate is retained across the
    /// nil assignment and one extra retain is leaked to keep it alive for the process lifetime.
    unsafe fn reassign_app_delegate() {
        use objc2::rc::Retained;
        use objc2::runtime::AnyObject;
        let Some(mtm) = objc2::MainThreadMarker::new() else {
            record_launch_note("delegate re-assign skipped: off the main thread");
            return;
        };
        let app = objc2_ui_kit::UIApplication::sharedApplication(mtm);
        let delegate: Option<Retained<AnyObject>> = objc2::msg_send![&*app, delegate];
        let Some(delegate) = delegate else {
            record_launch_note("delegate re-assign skipped: nil delegate");
            return;
        };
        let _: () = objc2::msg_send![&*app, setDelegate: std::ptr::null_mut::<AnyObject>()];
        let _: () = objc2::msg_send![&*app, setDelegate: &*delegate];
        std::mem::forget(delegate);
        record_launch_note("delegate re-assigned");
    }

    /// Registration is only honoured while the app is active, and a request sent before the
    /// scene finishes activating can be dropped with no callback. An `NSNotificationCenter`
    /// observer does not depend on the delegate's selector cache, unlike an added
    /// `applicationDidBecomeActive:` method, which was measured never to run.
    unsafe fn observe_did_become_active() {
        use objc2::rc::Retained;
        use objc2::runtime::{AnyClass, AnyObject};
        let (Some(center_class), Some(queue_class)) = (
            AnyClass::get(c"NSNotificationCenter"),
            AnyClass::get(c"NSOperationQueue"),
        ) else {
            record_launch_note("active observer skipped: Foundation classes not found");
            return;
        };
        let center: Retained<AnyObject> = objc2::msg_send![center_class, defaultCenter];
        let main_queue: Retained<AnyObject> = objc2::msg_send![queue_class, mainQueue];
        // The value of the `UIApplicationDidBecomeActiveNotification` constant; names match by
        // string equality.
        let name = objc2_foundation::NSString::from_str("UIApplicationDidBecomeActiveNotification");
        let block = block2::RcBlock::new(|_notification: *mut AnyObject| {
            if matches!(super::current(), Registration::Registered(_)) {
                return;
            }
            use objc2::MainThreadMarker;
            use objc2_ui_kit::UIApplication;
            // The observer is queued on the main operation queue.
            match MainThreadMarker::new() {
                Some(mtm) => {
                    UIApplication::sharedApplication(mtm).registerForRemoteNotifications();
                    record_launch_note(
                        "active (notification): registerForRemoteNotifications sent",
                    );
                }
                None => record_launch_note("active (notification) off the main thread"),
            }
        });
        let observer: Option<Retained<AnyObject>> = objc2::msg_send![
            &*center,
            addObserverForName: &*name,
            object: std::ptr::null_mut::<AnyObject>(),
            queue: &*main_queue,
            usingBlock: &*block
        ];
        // The center retains a block observer until it is removed, which this process never
        // does, so dropping our reference keeps it registered.
        if observer.is_some() {
            record_launch_note("active observer installed");
        } else {
            record_launch_note("active observer was not installed");
        }
    }

    fn nsdata_bytes(data: &objc2_foundation::NSData) -> Vec<u8> {
        use std::ptr::NonNull;
        let length = data.length();
        if length == 0 {
            return Vec::new();
        }
        let mut bytes = vec![0u8; length];
        let Some(buffer) = NonNull::new(bytes.as_mut_ptr().cast()) else {
            return Vec::new();
        };
        // SAFETY: `getBytes:length:` copies at most `length` bytes into a buffer of that size.
        unsafe { data.getBytes_length(buffer, length) };
        bytes
    }

    /// Requests alert permission, then registers with APNs from the main thread.
    pub(super) async fn request(app: &tauri::AppHandle) -> Result<(), String> {
        use objc2::runtime::Bool;
        use objc2_user_notifications::{UNAuthorizationOptions, UNUserNotificationCenter};

        let (sender, receiver) = channel::<Result<(), String>>();
        let handle = app.clone();
        let submitted = app.run_on_main_thread(move || {
            let center = UNUserNotificationCenter::currentNotificationCenter();
            let options = UNAuthorizationOptions::Alert
                | UNAuthorizationOptions::Badge
                | UNAuthorizationOptions::Sound;
            let handler = block2::RcBlock::new(
                move |granted: Bool, error: *mut objc2_foundation::NSError| {
                    if !granted.as_bool() {
                        let reason = if error.is_null() {
                            super::PERMISSION_DENIED.to_string()
                        } else {
                            // SAFETY: a non-null error is the object the callback passed.
                            let error = unsafe { &*error };
                            format!(
                                "{}: {}",
                                super::PERMISSION_DENIED,
                                error.localizedDescription()
                            )
                        };
                        let _ = sender.send(Err(reason));
                        return;
                    }
                    // `registerForRemoteNotifications` is main-thread only, and this callback is not.
                    let inner = sender.clone();
                    let _ = handle.run_on_main_thread(move || {
                        use objc2::MainThreadMarker;
                        use objc2_ui_kit::UIApplication;
                        // This closure runs on the main thread by construction, which is what
                        // `MainThreadMarker` vouches for; APNs refuses registration off it.
                        match MainThreadMarker::new() {
                            Some(mtm) => {
                                UIApplication::sharedApplication(mtm)
                                    .registerForRemoteNotifications();
                            }
                            None => {
                                let _ = inner.send(Err(
                                    "APNs registration needs the main thread".to_string()
                                ));
                                return;
                            }
                        }
                        let _ = inner.send(Ok(()));
                    });
                },
            );
            center.requestAuthorizationWithOptions_completionHandler(options, &handler);
        });
        submitted.map_err(|error| format!("the permission prompt could not be shown: {error}"))?;
        tauri::async_runtime::spawn_blocking(move || {
            receiver
                .recv_timeout(std::time::Duration::from_secs(120))
                .unwrap_or_else(|_| Err("the notification permission prompt did not answer".into()))
        })
        .await
        .map_err(|error| format!("the permission result was lost: {error}"))?
    }

    /// Waits for the delegate callback that carries the token.
    pub(super) async fn await_token() -> Result<String, String> {
        let (sender, receiver) = channel::<()>();
        // Install the waiter before reading the state: APNs can answer between the permission
        // grant and this call, and checking first would then wait the full timeout for an
        // event that already happened.
        *PENDING
            .lock()
            .expect("the APNs pending lock is never poisoned") = Some(sender);
        if !matches!(super::current(), Registration::Idle) {
            // The callback already ran; drop the waiter it never saw.
            let _ = PENDING
                .lock()
                .expect("the APNs pending lock is never poisoned")
                .take();
        } else {
            tauri::async_runtime::spawn_blocking(move || {
                let _ = receiver.recv_timeout(std::time::Duration::from_secs(30));
            })
            .await
            .map_err(|error| format!("the APNs token wait was lost: {error}"))?;
        }
        match super::current() {
            Registration::Registered(token) => Ok(token),
            Registration::Failed(reason) => Err(reason),
            Registration::Idle => Err("APNs registered no device token".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_token_is_lowercase_and_doubles_the_length() {
        assert_eq!(hex_token(&[0x00, 0x0f, 0xa1, 0xff]), "000fa1ff");
        assert_eq!(hex_token(&[0u8; 32]).len(), 64);
    }

    #[test]
    fn the_ledger_falls_back_to_the_app_sandbox_without_an_app_group() {
        let home = Some(std::path::PathBuf::from("/home"));
        let group = Some(std::path::PathBuf::from("/group"));
        assert_eq!(ledger_container(group.clone(), home.clone()), group);
        assert_eq!(
            ledger_container(None, home),
            Some("/home/Library/Application Support".into())
        );
        assert_eq!(ledger_container(None, None), None);
    }

    #[test]
    fn a_late_token_replaces_an_earlier_failure() {
        set_failed("not asked".into());
        assert!(matches!(current(), Registration::Failed(_)));
        set_registered(hex_token(&[0xab; 32]));
        match current() {
            Registration::Registered(token) => assert_eq!(token.len(), 64),
            other => panic!("expected a registered token, got {other:?}"),
        }
    }

    // A build/env mismatch is not recoverable at runtime: the wrong host answers BadDeviceToken
    // and the gateway drops the token, so the split has to be right before anything is sent.
    #[test]
    fn the_sandbox_flag_follows_the_build_and_the_override() {
        assert!(
            resolve_sandbox(None, true),
            "a debug build registers on the sandbox"
        );
        assert!(
            !resolve_sandbox(None, false),
            "a release build registers on production"
        );
        assert!(resolve_sandbox(Some("1"), false));
        assert!(resolve_sandbox(Some("true"), false));
        assert!(!resolve_sandbox(Some("0"), true));
        assert!(!resolve_sandbox(Some("false"), true));
        // An unrecognised value must not silently pick the wrong host.
        assert!(resolve_sandbox(Some("yes please"), true));
        assert!(!resolve_sandbox(Some(""), false));
    }

    #[test]
    fn only_the_canonical_relative_links_are_accepted() {
        for url in [
            "/?panel=decision&session=mac%3As1",
            "/?panel=session&session=mac%3As1",
            "/#/supervisor?session=mac%3As1",
            "/?panel=decision",
            "/?panel=session",
            "/?panel=mail",
            "/?panel=chat&thread=thr-123",
            "/?panel=chat&thread=thr-0b8f6c2e-4d1a-4f7e-9c3b-5a2d7e1f8c90",
            "/?panel=chat&thread=thr+a%2Fb",
        ] {
            assert_eq!(validate_tap_url(url).as_deref(), Some(url), "{url}");
        }
        for url in [
            "https://evil.test",
            "javascript:alert(1)",
            "//evil.test/?panel=decision&session=a%3Ab",
            "/?panel=decision&session=",
            "/?panel=decision&session=a%3Ab&next=https://evil.test",
            "/?panel=decision&session=a%3Ab\r\nSet-Cookie:x",
            "/?panel=decision&session=a%0Ab",
            "/?panel=decision&session=a%E2%80%AEb",
            "/?panel=decision&session=a\u{202e}b",
            "/?panel=decision&session=a%3",
            "/?panel=other&session=a%3Ab",
            " /?panel=decision&session=a%3Ab",
            "/?panel=chat",
            "/?panel=chat&thread=",
            "/?panel=chat&session=mac%3As1",
            "/?panel=chat&thread=thr-1&next=https://evil.test",
            "/?panel=chat&thread=thr-1#https://evil.test",
            "/?panel=chat&thread=thr%0A1",
            "/?panel=chat&thread=thr\u{202e}1",
            "//evil.test/?panel=chat&thread=thr-1",
        ] {
            assert_eq!(validate_tap_url(url), None, "{url:?}");
        }
        let long = format!("/?panel=decision&session={}", "a".repeat(MAX_TAP_URL_LEN));
        assert_eq!(validate_tap_url(&long), None);
    }

    #[test]
    fn a_cold_launch_tap_waits_and_is_drained_exactly_once() {
        let pending = PendingTapUrl::new();
        assert_eq!(pending.offer("javascript:alert(1)"), TapDelivery::Dropped);
        let first = "/?panel=session&session=mac%3As1";
        let newest = "/?panel=decision&session=mac%3As2";
        assert_eq!(pending.offer(first), TapDelivery::Queued(first.into()));
        assert_eq!(pending.offer(newest), TapDelivery::Queued(newest.into()));
        assert_eq!(pending.offer("https://evil.test"), TapDelivery::Dropped);
        assert_eq!(
            pending.take().as_deref(),
            Some(newest),
            "the newest tap wins"
        );
        assert_eq!(pending.take(), None, "a drained tap never replays");
        // Once drained the page is listening, so a later tap is forwarded instead of queued.
        assert_eq!(pending.offer(first), TapDelivery::Dispatch(first.into()));
        assert_eq!(pending.take(), None);
        pending.requeue(first.into());
        assert_eq!(
            pending.take().as_deref(),
            Some(first),
            "an undeliverable tap is kept"
        );
    }

    #[test]
    fn reset_ledger_grant_at_path_clears_only_target_grant_under_lock() {
        let dir = tempfile::tempdir().unwrap();
        let ledger_path = shared_ledger_path_in(dir.path());
        let mut ledger = crate::push_seal::SeqLedger::new();
        ledger.record("dev-grant-01", 43, "id-43");
        ledger.record("dev-grant-02", 9, "id-9");
        ledger.save_to_path(&ledger_path).unwrap();

        reset_ledger_grant_at_path(&ledger_path, "dev-grant-01").unwrap();
        assert!(crate::push_seal::ledger_lock_path(&ledger_path).exists());

        let reloaded = crate::push_seal::SeqLedger::load_from_path(&ledger_path).unwrap();
        assert_eq!(reloaded.floor("dev-grant-01"), 0);
        assert!(reloaded.check("dev-grant-01", 1, "id-1").is_ok());
        assert_eq!(reloaded.floor("dev-grant-02"), 9);
    }

    #[test]
    fn the_forwarding_script_embeds_the_link_as_a_json_string_only() {
        let hostile = "/?panel=decision&session=a\"));alert(1);//";
        let script = native_open_url_script(hostile, false);
        let encoded = serde_json::to_string(hostile).unwrap();
        assert!(script.contains(&format!("var u={encoded};")));
        assert!(script.contains("new CustomEvent(\"ferryx:native-open-url\",{detail:{url:u}})"));
        assert!(!script.contains("__ferryxPendingOpenUrls"));
        let queued = native_open_url_script("/?panel=decision", true);
        assert!(queued.contains("w[\"__ferryxPendingOpenUrls\"]"));
        assert!(queued.contains("q.push(u);"));
        assert_eq!(
            screen_capture_script(true),
            "window.dispatchEvent(new CustomEvent(\"ferryx:screen-capture-changed\",{detail:{captured:true}}));"
        );
    }

    #[test]
    fn banners_are_suppressed_in_front_and_while_captured() {
        assert_eq!(presentation_options(true, false, 1), 0);
        assert_eq!(presentation_options(false, true, 2), 0);
        assert_eq!(
            presentation_options(false, false, INTERRUPTION_PASSIVE),
            PRESENT_LIST
        );
        assert_eq!(
            presentation_options(false, false, 2),
            PRESENT_BANNER | PRESENT_LIST | PRESENT_SOUND
        );
    }

    #[test]
    fn only_ios_reports_screen_capture() {
        let state = get_screen_captured();
        assert_eq!(state.supported, cfg!(target_os = "ios"));
        if !state.supported {
            assert!(!state.captured);
        }
    }

    #[test]
    fn wire_vector_expected_url_is_accepted_by_validate_tap_url() {
        let raw = include_str!("../../../contracts/notification-wire-vectors.json");
        let root: serde_json::Value = serde_json::from_str(raw).unwrap();
        let url = root["sealedPush"]["alert"]["expectedUrl"].as_str().unwrap();
        assert_eq!(validate_tap_url(url).as_deref(), Some(url));
    }

    #[test]
    fn background_fetch_result_constants_match_uikit_enum() {
        assert_eq!(BG_FETCH_NEW_DATA, 0);
        assert_eq!(BG_FETCH_NO_DATA, 1);
        assert_eq!(BG_FETCH_FAILED, 2);
        assert_eq!(
            shared_ledger_path_in(std::path::Path::new("/var/mobile/AppGroup")),
            std::path::PathBuf::from("/var/mobile/AppGroup/push/seq-ledger.json")
        );
    }

    #[test]
    fn extract_envelope_accepts_json_object_and_json_string() {
        let raw = include_str!("../../../contracts/notification-wire-vectors.json");
        let root: serde_json::Value = serde_json::from_str(raw).unwrap();
        let clear_apns = &root["sealedPush"]["clear"]["apns"];

        let from_dict =
            extract_envelope_from_user_info_json(clear_apns).expect("dictionary envelope parses");
        assert!(is_clear_envelope(&from_dict));
        assert_eq!(from_dict.grant, "dev-grant-01");
        assert_eq!(from_dict.seq, 43);
        assert_eq!(from_dict.structural_key, "decision:sess-abc:tool_approval");

        let stringified = serde_json::json!({
            "aps": clear_apns["aps"],
            "envelope": serde_json::to_string(&clear_apns["envelope"]).unwrap(),
        });
        let from_string = extract_envelope_from_user_info_json(&stringified)
            .expect("JSON string envelope parses");
        assert_eq!(from_string, from_dict);

        assert_eq!(
            extract_envelope_from_user_info_json(&serde_json::json!({})),
            None
        );
        assert_eq!(
            extract_envelope_from_user_info_json(&serde_json::json!({"envelope": "not-json"})),
            None
        );
        assert_eq!(
            extract_envelope_from_user_info_json(&serde_json::json!({"envelope": 123})),
            None
        );
    }

    #[test]
    fn clear_envelope_verifies_advances_ledger_and_rejects_replays_and_tampering() {
        let raw = include_str!("../../../contracts/notification-wire-vectors.json");
        let root: serde_json::Value = serde_json::from_str(raw).unwrap();
        let sealed = &root["sealedPush"];
        let master =
            crate::push_seal::decode_key_b64(sealed["masterKeyB64url"].as_str().unwrap()).unwrap();
        let alert_env = extract_envelope_from_user_info_json(&sealed["alert"]["apns"]).unwrap();
        let clear_env = extract_envelope_from_user_info_json(&sealed["clear"]["apns"]).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let ledger_path = shared_ledger_path_in(dir.path());

        // Non-clear alert envelope is ignored without touching key lookup or ledger.
        let mut key_called = false;
        assert_eq!(
            process_clear_envelope(&alert_env, &ledger_path, |_| {
                key_called = true;
                Some(master.clone())
            }),
            BackgroundClearDecision::NotClear
        );
        assert!(!key_called);
        assert!(!ledger_path.exists());

        // Missing key rejects clear without creating ledger.
        assert_eq!(
            process_clear_envelope(&clear_env, &ledger_path, |_| None),
            BackgroundClearDecision::Rejected
        );
        assert!(!ledger_path.exists());

        // Valid clear authenticates, persists ledger floor=43, and authorizes withdrawal.
        assert_eq!(
            process_clear_envelope(&clear_env, &ledger_path, |_| Some(master.clone())),
            BackgroundClearDecision::Withdraw {
                structural_key: "decision:sess-abc:tool_approval".to_string()
            }
        );
        let saved = crate::push_seal::SeqLedger::load_from_path(&ledger_path).unwrap();
        assert_eq!(saved.floor("dev-grant-01"), 43);

        // Replaying the same clear envelope is rejected.
        assert_eq!(
            process_clear_envelope(&clear_env, &ledger_path, |_| Some(master.clone())),
            BackgroundClearDecision::Rejected
        );

        // Tampered clear with higher seq fails AEAD and does not advance the persisted floor.
        let mut tampered = clear_env.clone();
        tampered.seq = 44;
        tampered.id = "notif-0003".to_string();
        assert_eq!(
            process_clear_envelope(&tampered, &ledger_path, |_| Some(master.clone())),
            BackgroundClearDecision::Rejected
        );
        let after_tamper = crate::push_seal::SeqLedger::load_from_path(&ledger_path).unwrap();
        assert_eq!(after_tamper.floor("dev-grant-01"), 43);

        // Wrong key rejects without advancing the floor.
        let mut wrong_key = zeroize::Zeroizing::new([0u8; crate::push_seal::KEY_LEN]);
        wrong_key.copy_from_slice(master.as_ref());
        wrong_key[0] ^= 0xff;
        let next_valid = crate::push_seal::seal_push_envelope(
            &*master,
            "dev-grant-01",
            "notif-0004",
            "clear",
            44,
            "decision:sess-abc:tool_approval",
            br#"{"state":"clear"}"#,
        )
        .unwrap();
        assert_eq!(
            process_clear_envelope(&next_valid, &ledger_path, |_| Some(wrong_key.clone())),
            BackgroundClearDecision::Rejected
        );
        assert_eq!(
            crate::push_seal::SeqLedger::load_from_path(&ledger_path)
                .unwrap()
                .floor("dev-grant-01"),
            43
        );

        // Next valid clear succeeds after earlier rejected attempts and advances the floor to 44.
        assert_eq!(
            process_clear_envelope(&next_valid, &ledger_path, |_| Some(master.clone())),
            BackgroundClearDecision::Withdraw {
                structural_key: "decision:sess-abc:tool_approval".to_string()
            }
        );
        assert_eq!(
            crate::push_seal::SeqLedger::load_from_path(&ledger_path)
                .unwrap()
                .floor("dev-grant-01"),
            44
        );

        // Blank structural_key is rejected even if sealed with valid key.
        let empty_skey = crate::push_seal::seal_push_envelope(
            &*master,
            "dev-grant-01",
            "notif-0005",
            "clear",
            45,
            "   ",
            br#"{"state":"clear"}"#,
        )
        .unwrap();
        assert_eq!(
            process_clear_envelope(&empty_skey, &ledger_path, |_| Some(master.clone())),
            BackgroundClearDecision::Rejected
        );
    }

    #[test]
    fn seal_key_lookup_prefers_per_grant_and_falls_back_to_master() {
        let per_grant_key = zeroize::Zeroizing::new([0x11u8; crate::push_seal::KEY_LEN]);
        let master_key = zeroize::Zeroizing::new([0x22u8; crate::push_seal::KEY_LEN]);

        let mut queried = Vec::new();
        let found = load_seal_key_with_fallback("dev-grant-01", |account| {
            queried.push(account.to_string());
            if account == "seal-key:dev-grant-01" {
                Some(per_grant_key.clone())
            } else if account == "master-key-v1" {
                Some(master_key.clone())
            } else {
                None
            }
        });
        assert_eq!(found.as_deref(), Some(&*per_grant_key));
        assert_eq!(queried, vec!["seal-key:dev-grant-01"]);

        queried.clear();
        let fallback = load_seal_key_with_fallback("dev-grant-02", |account| {
            queried.push(account.to_string());
            (account == "master-key-v1").then(|| master_key.clone())
        });
        assert_eq!(fallback.as_deref(), Some(&*master_key));
        assert_eq!(queried, vec!["seal-key:dev-grant-02", "master-key-v1"]);

        // Blank grant queries master-key-v1 only once.
        queried.clear();
        let missing = load_seal_key_with_fallback("   ", |account| {
            queried.push(account.to_string());
            None
        });
        assert!(missing.is_none());
        assert_eq!(queried, vec!["master-key-v1"]);
    }

    #[test]
    fn delivered_notification_matching_checks_thread_id_and_user_info_structural_key() {
        let skey = "decision:sess-abc:tool_approval";
        assert!(delivered_notification_matches_clear(skey, Some(skey), None));
        assert!(delivered_notification_matches_clear(
            skey,
            Some(""),
            Some(skey)
        ));
        assert!(delivered_notification_matches_clear(
            skey,
            Some("other"),
            Some(skey)
        ));
        assert!(!delivered_notification_matches_clear(
            skey,
            Some("other"),
            Some("other")
        ));
        assert!(!delivered_notification_matches_clear(skey, None, None));
        assert!(!delivered_notification_matches_clear("", Some(""), None));
        assert!(!delivered_notification_matches_clear(
            "   ",
            Some("   "),
            Some("   ")
        ));
    }
}
