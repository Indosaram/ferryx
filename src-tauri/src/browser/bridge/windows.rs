//! Windows trusted bridge (design 3.3): a CDP isolated world plus a world-scoped
//! Runtime.addBinding, guarded by a page-world leak probe. Independent of CDP, this module
//! also installs the native key source (AcceleratorKeyPressed, design 6.2 step 4) and the
//! IsUserInitiated observers that feed BrowserManager::record_native_user_initiated.
//!
//! # How install reports the kind
//!
//! Every CDP call completes asynchronously on the UI thread's message loop. install runs on
//! that same thread, so it must not block waiting for those completions: no completion can
//! be dispatched until install returns, so a wait would either deadlock or need a nested
//! message pump inside tauri's creation closure. install therefore returns
//! TrustedBridgeKind::Unavailable at once (the conservative kind, which the creation flow
//! records right away), and the CDP chain upgrades the tab later with
//! manager.set_trusted_bridge(Isolated) only after Runtime.addBinding succeeded, the leak
//! probe saw typeof __ferryxTrusted === "undefined" in the page world, and only then the
//! broker was registered with Page.addScriptToEvaluateOnNewDocument (ordering in
//! super::cdp_order). A degraded tab therefore never runs the broker and keeps native link
//! and download behaviour. Because the completions
//! run on the UI thread after the creation closure has returned, the upgrade cannot be
//! overwritten by the creation flow's own Unavailable write. Any later leak (re-probed on every
//! new main-frame ferryx-bridge context) downgrades the tab for good and removes the binding
//! and the broker script (by the identifier CDP returned).
//!
//! This module never sends the Runtime domain's disable command or any Debugger domain
//! method: an open DevTools window shares the target and owns that state (design 3.7).

use super::cdp_order::{
    leak_probe_outcome, parse_script_identifier, CdpBridgeCommand, CdpBridgeEvent,
    CdpBridgeLifecycle, ProbeOutcome, DISARM_BROKER_SCRIPT,
};
use super::keys::{chord_to_action, Chord, KeyId, KeyPlatform};
use super::{
    normalize_user_initiated_uri, Attestation, BridgeInstallCtx, TrustedBridgeKind,
    TRUSTED_BROKER_SCRIPT,
};
use crate::browser::load_error::{
    auth_header_realm, challenge_host, challenge_id, map_webview2_error, BrowserChallengeClosed,
    BROWSER_CHALLENGE_CLOSED_EVENT,
};
use crate::browser::manager::BrowserManager;
use crate::browser::model::{
    BrowserChallenge, BrowserChallengeAnswer, BrowserChallengeKind, BROWSER_CHALLENGE_EVENT,
};
use crate::browser::security::BrowserError;
use crate::browser::{BrowserShortcutRequestedPayload, BROWSER_SHORTCUT_REQUESTED_EVENT};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use std::time::Instant;
use tauri::{Emitter, Manager};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2, ICoreWebView2BasicAuthenticationRequestedEventArgs, ICoreWebView2Controller,
    ICoreWebView2Deferral, ICoreWebView2NavigationCompletedEventArgs2,
    ICoreWebView2ServerCertificateErrorDetectedEventArgs, ICoreWebView2_10, ICoreWebView2_14,
    COREWEBVIEW2_KEY_EVENT_KIND, COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN,
    COREWEBVIEW2_KEY_EVENT_KIND_KEY_UP, COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN,
    COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_UP, COREWEBVIEW2_PHYSICAL_KEY_STATUS,
    COREWEBVIEW2_PROCESS_FAILED_KIND, COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW,
    COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_CANCEL, COREWEBVIEW2_WEB_ERROR_STATUS,
};
use webview2_com::{
    take_pwstr, AcceleratorKeyPressedEventHandler, BasicAuthenticationRequestedEventHandler,
    CallDevToolsProtocolMethodCompletedHandler, DevToolsProtocolEventReceivedEventHandler,
    ExecuteScriptCompletedHandler, FocusChangedEventHandler, HistoryChangedEventHandler,
    NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, ProcessFailedEventHandler,
    ServerCertificateErrorDetectedEventHandler, SourceChangedEventHandler,
};
use windows::core::{Interface, BOOL, HSTRING, PWSTR};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CONTROL, VK_LCONTROL, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RWIN, VK_SHIFT,
};

/// The isolated world name, shared with the broker and Page.addScriptToEvaluateOnNewDocument.
pub const WORLD_NAME: &str = "ferryx-bridge";
/// The CDP binding the broker calls; it must exist only inside WORLD_NAME.
pub const BINDING_NAME: &str = "__ferryxTrusted";
/// Evaluated in the page world. Anything but "undefined" means the binding leaked.
pub const LEAK_PROBE_SCRIPT: &str = "typeof __ferryxTrusted";

// ---------------------------------------------------------------------------------------
// Pure CDP message builders and parsers (unit-tested on Windows).
// ---------------------------------------------------------------------------------------

/// One CDP method call: (method name, parameters as a JSON object string).
pub type CdpMessage = (&'static str, String);

pub fn page_enable() -> CdpMessage {
    ("Page.enable", "{}".into())
}

/// Reloads the main frame bypassing the HTTP cache (the hard reload WebView2 has no API for).
pub fn page_reload_ignore_cache() -> CdpMessage {
    ("Page.reload", json!({ "ignoreCache": true }).to_string())
}

pub fn page_get_frame_tree() -> CdpMessage {
    ("Page.getFrameTree", "{}".into())
}

pub fn runtime_enable() -> CdpMessage {
    ("Runtime.enable", "{}".into())
}

pub fn add_broker_script(source: &str) -> CdpMessage {
    (
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": source, "worldName": WORLD_NAME }).to_string(),
    )
}

pub fn add_binding() -> CdpMessage {
    (
        "Runtime.addBinding",
        json!({ "name": BINDING_NAME, "executionContextName": WORLD_NAME }).to_string(),
    )
}

pub fn remove_binding() -> CdpMessage {
    (
        "Runtime.removeBinding",
        json!({ "name": BINDING_NAME }).to_string(),
    )
}

pub fn remove_broker_script(identifier: &str) -> CdpMessage {
    (
        "Page.removeScriptToEvaluateOnNewDocument",
        json!({ "identifier": identifier }).to_string(),
    )
}

/// Catch-up world for a document that started before the new-document script was registered.
pub fn create_isolated_world(frame_id: &str) -> CdpMessage {
    (
        "Page.createIsolatedWorld",
        json!({ "frameId": frame_id, "worldName": WORLD_NAME, "grantUniveralAccess": false })
            .to_string(),
    )
}

pub fn evaluate_in_context(expression: &str, context_id: i64) -> CdpMessage {
    (
        "Runtime.evaluate",
        json!({
            "expression": expression,
            "contextId": context_id,
            "returnByValue": true,
            "awaitPromise": false,
        })
        .to_string(),
    )
}

/// Page.getFrameTree result -> main frame id.
pub fn parse_frame_tree_main_id(result: &str) -> Option<String> {
    let value: Value = serde_json::from_str(result).ok()?;
    value["frameTree"]["frame"]["id"]
        .as_str()
        .map(str::to_string)
}

/// Page.createIsolatedWorld result -> execution context id.
pub fn parse_created_world_context(result: &str) -> Option<i64> {
    let value: Value = serde_json::from_str(result).ok()?;
    value["executionContextId"].as_i64()
}

/// Runtime.evaluate result -> JSON text of the value, shaped like WebView2 ExecuteScript
/// output (a string comes back JSON-quoted, undefined as "null"), so callers can use
/// crate::browser::picker::unwrap_eval_json exactly as for the page world.
pub fn parse_evaluate_response(result: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(result)
        .map_err(|error| format!("bad Runtime.evaluate reply: {error}"))?;
    if let Some(details) = value.get("exceptionDetails") {
        let message = details["exception"]["description"]
            .as_str()
            .or_else(|| details["text"].as_str())
            .unwrap_or("script threw in the ferryx-bridge world");
        return Err(message.to_string());
    }
    let remote = &value["result"];
    Ok(match remote.get("value") {
        Some(inner) => inner.to_string(),
        None => "null".into(),
    })
}

/// The leak-probe decision: only an exact "undefined" (ExecuteScript returns it JSON-quoted)
/// proves the page world cannot see the binding. See cdp_order::leak_probe_outcome for how
/// errors (inconclusive, retried) differ from a positive leak.
#[cfg(test)]
pub fn leak_probe_passed(raw: &str) -> bool {
    leak_probe_outcome(Some(raw)) == ProbeOutcome::Passed
}

/// Runtime.bindingCalled params -> payload, only when the call came from one of the tracked
/// main-frame ferryx-bridge contexts under our binding name.
pub fn accept_binding_call(params: &str, main_contexts: &[i64]) -> Option<String> {
    let value: Value = serde_json::from_str(params).ok()?;
    if value["name"].as_str() != Some(BINDING_NAME) {
        return None;
    }
    if !value["executionContextId"]
        .as_i64()
        .is_some_and(|id| main_contexts.contains(&id))
    {
        return None;
    }
    value["payload"].as_str().map(str::to_string)
}

/// Tracks the ferryx-bridge execution contexts of the main frame from CDP events.
///
/// One document can get several contexts named ferryx-bridge (WebView2 reports a new one
/// for every isolated world created under that name). The broker registered with
/// Page.addScriptToEvaluateOnNewDocument runs in the first one, so that one is the main
/// context, and a binding call from any of them is the bridge's own.
#[derive(Debug, Default, Clone)]
pub struct ContextTracker {
    main_frame_id: Option<String>,
    /// frameId -> ferryx-bridge context ids in creation order, for every frame (subframes are
    /// kept only so a later main-frame id can be resolved without waiting for another event).
    contexts: HashMap<String, Vec<i64>>,
}

impl ContextTracker {
    pub fn set_main_frame(&mut self, frame_id: String) {
        self.main_frame_id = Some(frame_id);
    }

    /// Page.frameNavigated: a frame without parentId is the main frame.
    pub fn on_frame_navigated(&mut self, params: &str) {
        let Ok(value) = serde_json::from_str::<Value>(params) else {
            return;
        };
        let frame = &value["frame"];
        if frame.get("parentId").is_none_or(Value::is_null) {
            if let Some(id) = frame["id"].as_str() {
                self.main_frame_id = Some(id.to_string());
            }
        }
    }

    /// Runtime.executionContextCreated. Returns true when the new context is the main
    /// frame's first ferryx-bridge world of its document.
    pub fn on_context_created(&mut self, params: &str) -> bool {
        let Ok(value) = serde_json::from_str::<Value>(params) else {
            return false;
        };
        let context = &value["context"];
        if context["name"].as_str() != Some(WORLD_NAME) {
            return false;
        }
        let aux = &context["auxData"];
        if aux["isDefault"].as_bool() == Some(true) {
            return false;
        }
        let (Some(id), Some(frame)) = (context["id"].as_i64(), aux["frameId"].as_str()) else {
            return false;
        };
        let ids = self.contexts.entry(frame.to_string()).or_default();
        ids.push(id);
        ids.len() == 1 && self.main_frame_id.as_deref() == Some(frame)
    }

    /// Records a world this module created itself with Page.createIsolatedWorld.
    pub fn on_world_created(&mut self, frame_id: &str, context_id: i64) {
        let ids = self.contexts.entry(frame_id.to_string()).or_default();
        if !ids.contains(&context_id) {
            ids.push(context_id);
        }
    }

    /// Runtime.executionContextDestroyed.
    pub fn on_context_destroyed(&mut self, params: &str) {
        let Ok(value) = serde_json::from_str::<Value>(params) else {
            return;
        };
        if let Some(id) = value["executionContextId"].as_i64() {
            for ids in self.contexts.values_mut() {
                ids.retain(|existing| *existing != id);
            }
            self.contexts.retain(|_, ids| !ids.is_empty());
        }
    }

    /// Runtime.executionContextsCleared.
    pub fn on_contexts_cleared(&mut self) {
        self.contexts.clear();
    }

    pub fn main_frame_id(&self) -> Option<&str> {
        self.main_frame_id.as_deref()
    }

    pub fn main_context(&self) -> Option<i64> {
        self.main_contexts().first().copied()
    }

    /// Every live ferryx-bridge context of the main frame, oldest first.
    pub fn main_contexts(&self) -> &[i64] {
        self.main_frame_id
            .as_deref()
            .and_then(|frame| self.contexts.get(frame))
            .map_or(&[], Vec::as_slice)
    }
}

// ---------------------------------------------------------------------------------------
// Pure key mapping (unit-tested on Windows).
// ---------------------------------------------------------------------------------------

const VK_TAB: u32 = 0x09;
const VK_PRIOR: u32 = 0x21;
const VK_NEXT: u32 = 0x22;
const VK_OEM_PLUS: u32 = 0xBB;
const VK_OEM_COMMA: u32 = 0xBC;
const VK_OEM_MINUS: u32 = 0xBD;
const VK_OEM_4: u32 = 0xDB;
const VK_OEM_6: u32 = 0xDD;
/// IME composition placeholder (keyCode 229): never a chord.
pub const VK_PROCESSKEY: u32 = 0xE5;

/// Windows virtual-key code to the platform-neutral key the chord table names.
pub fn windows_key_id(virtual_key: u32) -> KeyId {
    match virtual_key {
        0x41..=0x5A => KeyId::Letter(char::from(b'a' + (virtual_key - 0x41) as u8)),
        0x30..=0x39 => KeyId::Digit((virtual_key - 0x30) as u8),
        VK_OEM_COMMA => KeyId::Comma,
        VK_OEM_PLUS => KeyId::Equal,
        VK_OEM_MINUS => KeyId::Minus,
        VK_OEM_4 => KeyId::BracketLeft,
        VK_OEM_6 => KeyId::BracketRight,
        VK_TAB => KeyId::Tab,
        VK_PRIOR => KeyId::PageUp,
        VK_NEXT => KeyId::PageDown,
        _ => KeyId::Other,
    }
}

/// Modifier state read with GetKeyState at event time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WinModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

pub fn windows_chord(virtual_key: u32, mods: WinModifiers) -> Chord {
    Chord {
        key: windows_key_id(virtual_key),
        ctrl: mods.ctrl,
        meta: mods.win,
        alt: mods.alt,
        shift: mods.shift,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceleratorOutcome {
    /// Not ours: leave the event to WebView2 and the page.
    Ignore,
    /// First press of an app-chrome chord: emit it and mark the event handled.
    Emit(&'static str),
    /// Auto-repeat of an app-chrome chord: mark handled, emit nothing (dedupe).
    Swallow,
    /// Control released: emit the action but leave the event to the page (not handled).
    Notify(&'static str),
}

/// Decides one AcceleratorKeyPressed event. Chords count on KeyDown/SystemKeyDown only; a key
/// that was already down (auto-repeat) is swallowed without a second emit. A Control key-up
/// (WebView2 raises the event for releases too) notifies the tab switcher without consuming it.
pub fn accelerator_outcome(
    kind: i32,
    was_key_down: bool,
    virtual_key: u32,
    mods: WinModifiers,
) -> AcceleratorOutcome {
    let up = kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_UP.0
        || kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_UP.0;
    let control = [VK_CONTROL.0, VK_LCONTROL.0, VK_RCONTROL.0]
        .map(u32::from)
        .contains(&virtual_key);
    if up && control {
        return AcceleratorOutcome::Notify(crate::browser::bridge::keys::CONTROL_RELEASED_ACTION);
    }
    let down = kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN.0
        || kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN.0;
    if !down || virtual_key == VK_PROCESSKEY {
        return AcceleratorOutcome::Ignore;
    }
    match chord_to_action(windows_chord(virtual_key, mods), KeyPlatform::Windows) {
        None => AcceleratorOutcome::Ignore,
        Some(_) if was_key_down => AcceleratorOutcome::Swallow,
        Some(action) => AcceleratorOutcome::Emit(action),
    }
}

// ---------------------------------------------------------------------------------------
// Per-webview world state (Send: read by eval_in_world off the UI thread).
// ---------------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct WorldState {
    tracker: ContextTracker,
    /// Setup ordering: Isolated only after binding, probe and broker registration;
    /// Downgraded is sticky and means binding and broker were removed.
    life: CdpBridgeLifecycle,
}

/// Keyed by webview label (eval_in_world only receives the webview).
static WORLDS: LazyLock<Mutex<HashMap<String, WorldState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn with_world<T>(label: &str, f: impl FnOnce(&mut WorldState) -> T) -> Option<T> {
    WORLDS.lock().get_mut(label).map(f)
}

/// Drops the per-webview world state when the browser session is removed.
pub(crate) fn forget_webview(label: &str) {
    WORLDS.lock().remove(label);
}

// ---------------------------------------------------------------------------------------
// COM glue (UI thread only).
// ---------------------------------------------------------------------------------------

pub(crate) type Done<T> = Box<dyn FnOnce(T)>;

/// Shared single-use completion for one CDP call.
type CdpDoneSlot = Rc<RefCell<Option<Done<Result<String, String>>>>>;

/// Calls one CDP method; done gets the result JSON or an error string exactly once.
pub(crate) fn cdp_call(
    core: &ICoreWebView2,
    message: CdpMessage,
    done: Done<Result<String, String>>,
) {
    let (method, params) = message;
    let slot: CdpDoneSlot = Rc::new(RefCell::new(Some(done)));
    let handler_slot = Rc::clone(&slot);
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
        move |result: windows::core::Result<()>, json: String| {
            if let Some(done) = handler_slot.borrow_mut().take() {
                done(
                    result
                        .map(|()| json)
                        .map_err(|error| format!("{method}: {error}")),
                );
            }
            Ok(())
        },
    ));
    let issued = unsafe {
        core.CallDevToolsProtocolMethod(&HSTRING::from(method), &HSTRING::from(params), &handler)
    };
    if let Err(error) = issued {
        if let Some(done) = slot.borrow_mut().take() {
            done(Err(format!("{method}: {error}")));
        }
    }
}

/// Runs CDP calls strictly one after another; stops at the first failure.
pub(crate) fn cdp_chain(
    core: ICoreWebView2,
    mut steps: VecDeque<(CdpMessage, Option<Done<String>>)>,
    finish: Done<Result<(), String>>,
) {
    let Some((message, on_ok)) = steps.pop_front() else {
        finish(Ok(()));
        return;
    };
    let next_core = core.clone();
    cdp_call(
        &core,
        message,
        Box::new(move |result| match result {
            Ok(json) => {
                if let Some(on_ok) = on_ok {
                    on_ok(json);
                }
                cdp_chain(next_core, steps, finish);
            }
            Err(error) => finish(Err(error)),
        }),
    );
}

/// Evaluates LEAK_PROBE_SCRIPT in the page world. An ExecuteScript error is Inconclusive,
/// never a leak.
fn leak_probe(core: &ICoreWebView2, done: Done<ProbeOutcome>) {
    let slot: Rc<RefCell<Option<Done<ProbeOutcome>>>> = Rc::new(RefCell::new(Some(done)));
    let handler_slot = Rc::clone(&slot);
    let handler = ExecuteScriptCompletedHandler::create(Box::new(
        move |result: windows::core::Result<()>, json: String| {
            if let Some(done) = handler_slot.borrow_mut().take() {
                done(leak_probe_outcome(result.ok().map(|()| json.as_str())));
            }
            Ok(())
        },
    ));
    let issued = unsafe { core.ExecuteScript(&HSTRING::from(LEAK_PROBE_SCRIPT), &handler) };
    if issued.is_err() {
        if let Some(done) = slot.borrow_mut().take() {
            done(ProbeOutcome::Inconclusive);
        }
    }
}

/// Everything the CDP callbacks need, cheap to clone into each closure.
#[derive(Clone)]
struct Installed {
    label: String,
    window_label: String,
    ctx: BridgeInstallCtx,
}

impl Installed {
    fn set_kind(&self, kind: TrustedBridgeKind) {
        if let Err(error) = self
            .ctx
            .manager
            .set_trusted_bridge(&self.ctx.browser_id, kind)
        {
            tracing::debug!(browser_id = %self.ctx.browser_id, %error, "trusted bridge kind not recorded (tab gone)");
        }
    }

    /// Feeds one event to the ordering state machine and runs the commands it returns.
    fn drive(&self, core: &ICoreWebView2, event: CdpBridgeEvent, reason: &str) {
        let commands = with_world(&self.label, |world| {
            let main_context = world.tracker.main_context();
            world.life.on(event, main_context)
        })
        .unwrap_or_default();
        if commands.contains(&CdpBridgeCommand::MarkUnavailable) {
            tracing::warn!(browser_id = %self.ctx.browser_id, reason, "WebView2 trusted bridge unavailable");
        }
        for command in commands {
            self.run(core, command);
        }
    }

    fn run(&self, core: &ICoreWebView2, command: CdpBridgeCommand) {
        let browser_id = self.ctx.browser_id.clone();
        match command {
            CdpBridgeCommand::RunLeakProbe => {
                let this = self.clone();
                let next_core = core.clone();
                leak_probe(
                    core,
                    Box::new(move |outcome: ProbeOutcome| {
                        let reason = match outcome {
                            ProbeOutcome::Leaked => {
                                "typeof __ferryxTrusted is not undefined in the page world"
                            }
                            _ => "the leak probe failed twice without a verdict",
                        };
                        this.drive(&next_core, outcome.event(), reason);
                    }),
                );
            }
            CdpBridgeCommand::RegisterBroker => {
                let this = self.clone();
                let next_core = core.clone();
                cdp_call(
                    core,
                    add_broker_script(TRUSTED_BROKER_SCRIPT),
                    Box::new(move |result| {
                        match result.map(|json| parse_script_identifier(&json)) {
                            Ok(Some(id)) => {
                                this.drive(&next_core, CdpBridgeEvent::BrokerRegistered(id), "")
                            }
                            Ok(None) => this.drive(
                                &next_core,
                                CdpBridgeEvent::Failed,
                                "Page.addScriptToEvaluateOnNewDocument returned no identifier",
                            ),
                            Err(error) => this.drive(&next_core, CdpBridgeEvent::Failed, &error),
                        }
                    }),
                );
            }
            CdpBridgeCommand::BecomeIsolated => {
                self.set_kind(TrustedBridgeKind::Isolated);
                self.catch_up_world(core);
            }
            // Runtime.removeBinding leaves the function on the world's global, so the broker
            // in the current document must be told the channel is gone before the downgrade.
            CdpBridgeCommand::DisarmBroker(context) => cdp_call(
                core,
                evaluate_in_context(DISARM_BROKER_SCRIPT, context),
                Box::new(move |result| {
                    if let Err(error) = result.and_then(|json| parse_evaluate_response(&json)) {
                        tracing::warn!(browser_id = %browser_id, %error, "disarming the broker failed");
                    }
                }),
            ),
            CdpBridgeCommand::RemoveBinding => cdp_call(
                core,
                remove_binding(),
                Box::new(move |result| {
                    if let Err(error) = result {
                        tracing::warn!(browser_id = %browser_id, %error, "Runtime.removeBinding failed");
                    }
                }),
            ),
            CdpBridgeCommand::RemoveBroker(id) => cdp_call(
                core,
                remove_broker_script(&id),
                Box::new(move |result| {
                    if let Err(error) = result {
                        tracing::warn!(browser_id = %browser_id, %error, "Page.removeScriptToEvaluateOnNewDocument failed");
                    }
                }),
            ),
            CdpBridgeCommand::MarkUnavailable => self.set_kind(TrustedBridgeKind::Unavailable),
        }
    }

    /// The current document started before the broker was registered as a new-document
    /// script (it is registered only after the binding and the leak probe): give it a world
    /// and the broker now. Runs only on BecomeIsolated.
    fn catch_up_world(&self, core: &ICoreWebView2) {
        let Some(frame) = with_world(&self.label, |world| {
            match (world.tracker.main_context(), world.tracker.main_frame_id()) {
                (None, Some(frame)) => Some(frame.to_string()),
                _ => None,
            }
        })
        .flatten() else {
            return;
        };
        let this = self.clone();
        let eval_core = core.clone();
        cdp_call(
            core,
            create_isolated_world(&frame),
            Box::new(move |result| {
                let context = match result.map(|json| parse_created_world_context(&json)) {
                    Ok(Some(context)) => context,
                    Ok(None) => return,
                    Err(error) => {
                        tracing::debug!(browser_id = %this.ctx.browser_id, %error, "no catch-up world");
                        return;
                    }
                };
                with_world(&this.label, |world| {
                    world.tracker.on_world_created(&frame, context)
                });
                // A downgrade may have landed while createIsolatedWorld was in flight; a
                // broker injected now would find the binding and cancel clicks nobody accepts.
                if !with_world(&this.label, |world| world.life.is_isolated()).unwrap_or(false) {
                    return;
                }
                let browser_id = this.ctx.browser_id.clone();
                cdp_call(
                    &eval_core,
                    evaluate_in_context(TRUSTED_BROKER_SCRIPT, context),
                    Box::new(move |result| {
                        if let Err(error) = result.and_then(|json| parse_evaluate_response(&json)) {
                            tracing::warn!(browser_id = %browser_id, %error, "catch-up broker failed");
                        }
                    }),
                );
            }),
        );
    }
}

fn subscribe(
    core: &ICoreWebView2,
    event: &str,
    mut on_event: impl FnMut(Option<ICoreWebView2>, &str) + 'static,
) -> windows::core::Result<()> {
    let receiver = unsafe { core.GetDevToolsProtocolEventReceiver(&HSTRING::from(event)) }?;
    let handler =
        DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let mut raw = PWSTR::null();
            unsafe { args.ParameterObjectAsJson(&mut raw) }?;
            on_event(sender, &take_pwstr(raw));
            Ok(())
        }));
    let mut token = 0i64;
    unsafe { receiver.add_DevToolsProtocolEventReceived(&handler, &mut token) }
}

fn register_cdp_events(core: &ICoreWebView2, installed: &Installed) -> windows::core::Result<()> {
    let this = installed.clone();
    subscribe(core, "Runtime.bindingCalled", move |_, params| {
        let main = with_world(&this.label, |world| {
            if world.life.is_isolated() {
                world.tracker.main_contexts().to_vec()
            } else {
                Vec::new()
            }
        })
        .unwrap_or_default();
        match accept_binding_call(params, &main) {
            Some(payload) => {
                (this.ctx.sink)(&this.ctx.browser_id, &payload, Attestation::IsolatedWorld)
            }
            None => {
                tracing::warn!(browser_id = %this.ctx.browser_id, "dropped a binding call outside the main-frame ferryx-bridge world")
            }
        }
    })?;

    let this = installed.clone();
    subscribe(
        core,
        "Runtime.executionContextCreated",
        move |sender, params| {
            let (reprobe, disarm) = with_world(&this.label, |world| {
                let main = world.tracker.on_context_created(params);
                // A main-frame document that committed after the downgrade but before CDP
                // processed Runtime.removeBinding may still get the binding and the broker.
                let disarm = if main && world.life.is_downgraded() {
                    world.tracker.main_context()
                } else {
                    None
                };
                (main && world.life.is_isolated(), disarm)
            })
            .unwrap_or((false, None));
            if let (Some(context), Some(core)) = (disarm, sender.as_ref()) {
                this.run(core, CdpBridgeCommand::DisarmBroker(context));
            }
            // Every new main-frame document re-checks that the binding stayed out of the page
            // (MainWorldCreated -> RunLeakProbe, with one retry on a probe error).
            if let (true, Some(core)) = (reprobe, sender) {
                this.drive(&core, CdpBridgeEvent::MainWorldCreated, "");
            }
        },
    )?;

    let label = installed.label.clone();
    subscribe(
        core,
        "Runtime.executionContextDestroyed",
        move |_, params| {
            with_world(&label, |world| world.tracker.on_context_destroyed(params));
        },
    )?;

    let label = installed.label.clone();
    subscribe(core, "Runtime.executionContextsCleared", move |_, _| {
        with_world(&label, |world| world.tracker.on_contexts_cleared());
    })?;

    let label = installed.label.clone();
    subscribe(core, "Page.frameNavigated", move |_, params| {
        with_world(&label, |world| world.tracker.on_frame_navigated(params));
    })
}

fn start_cdp_chain(core: ICoreWebView2, installed: Installed) {
    let label = installed.label.clone();
    let frame_tree: Done<String> = Box::new(move |json| {
        if let Some(frame) = parse_frame_tree_main_id(&json) {
            with_world(&label, |world| world.tracker.set_main_frame(frame));
        }
    });
    let steps: VecDeque<(CdpMessage, Option<Done<String>>)> = VecDeque::from([
        (page_enable(), None),
        (page_get_frame_tree(), Some(frame_tree)),
        (runtime_enable(), None),
        (add_binding(), None),
    ]);
    let probe_core = core.clone();
    cdp_chain(
        core,
        steps,
        // Fail safe: no broker exists yet, so a failure leaves the tab on native behaviour.
        // removeBinding is harmless if addBinding never applied.
        Box::new(move |result| match result {
            Ok(()) => installed.drive(&probe_core, CdpBridgeEvent::SetupSucceeded, ""),
            Err(error) => installed.drive(&probe_core, CdpBridgeEvent::Failed, &error),
        }),
    );
}

fn read_modifiers() -> WinModifiers {
    let down = |vk: u16| unsafe { GetKeyState(i32::from(vk)) } < 0;
    WinModifiers {
        ctrl: down(VK_CONTROL.0),
        alt: down(VK_MENU.0),
        shift: down(VK_SHIFT.0),
        win: down(VK_LWIN.0) || down(VK_RWIN.0),
    }
}

fn register_accelerators<R: tauri::Runtime>(
    controller: &ICoreWebView2Controller,
    app: tauri::AppHandle<R>,
    browser_id: String,
) -> windows::core::Result<()> {
    let handler = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
        unsafe { args.KeyEventKind(&mut kind) }?;
        let mut virtual_key = 0u32;
        unsafe { args.VirtualKey(&mut virtual_key) }?;
        let mut status = COREWEBVIEW2_PHYSICAL_KEY_STATUS::default();
        unsafe { args.PhysicalKeyStatus(&mut status) }?;
        match accelerator_outcome(
            kind.0,
            status.WasKeyDown.as_bool(),
            virtual_key,
            read_modifiers(),
        ) {
            AcceleratorOutcome::Ignore => {}
            AcceleratorOutcome::Swallow => unsafe { args.SetHandled(true) }?,
            AcceleratorOutcome::Notify(action) => {
                let _ = app.emit(
                    BROWSER_SHORTCUT_REQUESTED_EVENT,
                    BrowserShortcutRequestedPayload {
                        browser_id: browser_id.clone(),
                        action: action.to_string(),
                    },
                );
            }
            AcceleratorOutcome::Emit(action) => {
                let _ = app.emit(
                    BROWSER_SHORTCUT_REQUESTED_EVENT,
                    BrowserShortcutRequestedPayload {
                        browser_id: browser_id.clone(),
                        action: action.to_string(),
                    },
                );
                unsafe { args.SetHandled(true) }?;
            }
        }
        Ok(())
    }));
    let mut token = 0i64;
    unsafe { controller.add_AcceleratorKeyPressed(&handler, &mut token) }
}

/// Observe only: never SetCancel/SetHandled; wry's own handlers keep deciding (design 3.3).
fn register_user_initiated_observers(
    core: &ICoreWebView2,
    ctx: &BridgeInstallCtx,
) -> windows::core::Result<()> {
    let record = {
        let manager = Arc::clone(&ctx.manager);
        let browser_id = ctx.browser_id.clone();
        move |uri: PWSTR, user: BOOL| {
            let uri = take_pwstr(uri);
            if user.as_bool() {
                if let Some(url) = normalize_user_initiated_uri(&uri) {
                    manager.record_native_user_initiated(&browser_id, &url, Instant::now());
                }
            }
        }
    };
    let navigation_record = record.clone();
    let navigation = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut user = BOOL::default();
        unsafe { args.IsUserInitiated(&mut user) }?;
        let mut uri = PWSTR::null();
        unsafe { args.Uri(&mut uri) }?;
        navigation_record(uri, user);
        Ok(())
    }));
    let mut token = 0i64;
    unsafe { core.add_NavigationStarting(&navigation, &mut token) }?;

    let new_window = NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut user = BOOL::default();
        unsafe { args.IsUserInitiated(&mut user) }?;
        let mut uri = PWSTR::null();
        unsafe { args.Uri(&mut uri) }?;
        record(uri, user);
        Ok(())
    }));
    let mut token = 0i64;
    unsafe { core.add_NewWindowRequested(&new_window, &mut token) }
}

/// A WebView2 request held open (by its deferral) until the user answers it.
enum PendingRequest {
    Certificate {
        args: ICoreWebView2ServerCertificateErrorDetectedEventArgs,
        deferral: ICoreWebView2Deferral,
    },
    Credentials {
        args: ICoreWebView2BasicAuthenticationRequestedEventArgs,
        deferral: ICoreWebView2Deferral,
    },
}

thread_local! {
    /// Requests waiting for the user, by challenge id. UI thread only: the COM objects never
    /// leave it, only the id and the answer cross threads.
    static PENDING_REQUESTS: RefCell<HashMap<String, PendingRequest>> = RefCell::new(HashMap::new());
}

/// Completes challenge `id` with the user's answer. UI thread.
fn finish_challenge(id: &str, answer: BrowserChallengeAnswer) {
    let Some(pending) = PENDING_REQUESTS.with_borrow_mut(|pending| pending.remove(id)) else {
        return;
    };
    let (answered, deferral) = match pending {
        PendingRequest::Certificate { args, deferral } => {
            // ALWAYS_ALLOW lasts for this WebView2 session and this certificate only.
            let action = if answer == BrowserChallengeAnswer::Proceed {
                COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW
            } else {
                COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_CANCEL
            };
            (unsafe { args.SetAction(action) }, deferral)
        }
        PendingRequest::Credentials { args, deferral } => {
            let answered = match answer {
                BrowserChallengeAnswer::Credentials { username, password } => (|| unsafe {
                    let response = args.Response()?;
                    response.SetUserName(&HSTRING::from(username.as_str()))?;
                    response.SetPassword(&HSTRING::from(password.as_str()))
                })(),
                // The server's 401 page stands.
                BrowserChallengeAnswer::Proceed | BrowserChallengeAnswer::Cancel => unsafe {
                    args.SetCancel(true)
                },
            };
            (answered, deferral)
        }
    };
    if let Err(error) = answered {
        tracing::warn!(%error, "could not apply the browser challenge answer");
    }
    if let Err(error) = unsafe { deferral.Complete() } {
        tracing::warn!(%error, "could not resume the challenged browser request");
    }
}

/// Holds `pending`, asks the pane, and completes the request with the answer (or a cancel
/// after the challenge timeout) back on the UI thread.
fn ask_user<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    manager: &Arc<BrowserManager>,
    ask: BrowserChallenge,
    pending: PendingRequest,
) {
    let id = ask.challenge_id.clone();
    PENDING_REQUESTS.with_borrow_mut(|requests| requests.insert(id.clone(), pending));
    manager.mark_load_answered(&ask.browser_id);
    let runner = app.clone();
    let closed = BrowserChallengeClosed {
        browser_id: ask.browser_id.clone(),
        challenge_id: id.clone(),
    };
    manager.wait_for_challenge_answer(&ask, move |answer| {
        let _ = runner.emit(BROWSER_CHALLENGE_CLOSED_EVENT, &closed);
        if let Err(error) = runner.run_on_main_thread(move || finish_challenge(&id, answer)) {
            tracing::warn!(%error, "could not answer a browser challenge on the UI thread");
        }
    });
    if let Err(error) = app.emit(BROWSER_CHALLENGE_EVENT, &ask) {
        tracing::warn!(%error, "could not show a browser challenge");
    }
}

/// Whether a SourceChanged ends the tab's loading: only a same-document move with no main-frame
/// navigation in flight. A pushState during a running load (or by the old page just after the
/// user started a new one) must leave that load, and the URL it is heading for, alone.
fn source_change_clears_loading(new_document: bool, navigations_in_flight: usize) -> bool {
    !new_document && navigations_in_flight == 0
}

/// Main-frame navigations between NavigationStarting and NavigationCompleted, by navigation id
/// (a redirect keeps its id), each with the address it is heading for (a redirect's start brings
/// the new one). Only navigations that will report a completion count: one a
/// NavigationStarting handler cancelled (wry cancels external-scheme links, blocked targets and
/// downloads) may never complete, and one in a process that died never will.
#[derive(Default)]
struct NavigationsInFlight(HashMap<u64, String>);

impl NavigationsInFlight {
    /// A redirect starts again under its navigation's id, so a cancelled start also ends a
    /// navigation already in flight under that id.
    fn started(&mut self, id: u64, uri: String, cancelled: bool) {
        if cancelled {
            self.0.remove(&id);
        } else {
            self.0.insert(id, uri);
        }
    }

    /// Ends navigation `id` and hands back the address it was loading. NavigationCompleted names
    /// no address, and a failed page-started load never committed one to the session.
    fn completed(&mut self, id: u64) -> Option<String> {
        self.0.remove(&id)
    }

    /// A browser or page renderer exit ends every running main-frame navigation; a GPU,
    /// utility or iframe process exit, or an unresponsive renderer, leaves them running.
    fn process_failed(&mut self, kind: COREWEBVIEW2_PROCESS_FAILED_KIND) {
        if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
            || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
        {
            self.0.clear();
        }
    }

    fn len(&self) -> usize {
        self.0.len()
    }
}

fn history_flags(core: &ICoreWebView2) -> windows::core::Result<(bool, bool)> {
    let mut back = BOOL::default();
    let mut forward = BOOL::default();
    unsafe { core.CanGoBack(&mut back) }?;
    unsafe { core.CanGoForward(&mut forward) }?;
    Ok((back.as_bool(), forward.as_bool()))
}

/// Moves the guest's own history one step. False when the engine has no entry that way.
pub(crate) fn history_step(
    platform: &tauri::webview::PlatformWebview,
    forward: bool,
) -> Result<bool, String> {
    (|| -> windows::core::Result<bool> {
        let core = unsafe { platform.controller().CoreWebView2() }?;
        let (back, ahead) = history_flags(&core)?;
        let can_move = if forward { ahead } else { back };
        if can_move {
            unsafe {
                if forward {
                    core.GoForward()
                } else {
                    core.GoBack()
                }
            }?;
        }
        Ok(can_move)
    })()
    .map_err(|error| error.to_string())
}

/// Starts a cache-bypassing reload; `on_error` hears any failure, now or from the CDP reply.
pub(crate) fn hard_reload(
    platform: &tauri::webview::PlatformWebview,
    on_error: Box<dyn FnOnce(String) + Send>,
) {
    match unsafe { platform.controller().CoreWebView2() } {
        Ok(core) => cdp_call(
            &core,
            page_reload_ignore_cache(),
            Box::new(move |result| {
                if let Err(error) = result {
                    on_error(error);
                }
            }),
        ),
        Err(error) => on_error(error.to_string()),
    }
}

/// Load failures, certificate and HTTP auth challenges, and engine history flags.
fn register_navigation_observers<R: tauri::Runtime>(
    core: &ICoreWebView2,
    app: &tauri::AppHandle<R>,
    ctx: &BridgeInstallCtx,
) -> windows::core::Result<()> {
    let manager = Arc::clone(&ctx.manager);
    let browser_id = ctx.browser_id.clone();
    // Main-frame navigations that will still report a completion. UI thread only, like every
    // handler here.
    let in_flight: Rc<RefCell<NavigationsInFlight>> = Rc::default();
    let starting_in_flight = Rc::clone(&in_flight);
    let starting = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut id = 0u64;
        unsafe { args.NavigationId(&mut id) }?;
        // wry's handler runs first and may already have cancelled this navigation.
        let mut cancelled = BOOL::default();
        unsafe { args.Cancel(&mut cancelled) }?;
        let mut uri = PWSTR::null();
        unsafe { args.Uri(&mut uri) }?;
        starting_in_flight
            .borrow_mut()
            .started(id, take_pwstr(uri), cancelled.as_bool());
        Ok(())
    }));
    let mut token = 0i64;
    unsafe { core.add_NavigationStarting(&starting, &mut token) }?;

    let failed_in_flight = Rc::clone(&in_flight);
    let process_failed = ProcessFailedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
        unsafe { args.ProcessFailedKind(&mut kind) }?;
        failed_in_flight.borrow_mut().process_failed(kind);
        Ok(())
    }));
    let mut token = 0i64;
    unsafe { core.add_ProcessFailed(&process_failed, &mut token) }?;

    let completed_in_flight = Rc::clone(&in_flight);
    let completed = NavigationCompletedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut id = 0u64;
        unsafe { args.NavigationId(&mut id) }?;
        let failed_uri = completed_in_flight.borrow_mut().completed(id);
        let mut success = BOOL::default();
        unsafe { args.IsSuccess(&mut success) }?;
        if success.as_bool() {
            return Ok(());
        }
        // The load ended (failed, stopped or superseded), so a challenge it raised can no
        // longer be answered; its waiter closes it.
        manager.cancel_tab_challenges(&browser_id);
        let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
        unsafe { args.WebErrorStatus(&mut status) }?;
        // An HTTP error page the server sent also completes with IsSuccess false.
        let http_status = args
            .cast::<ICoreWebView2NavigationCompletedEventArgs2>()
            .ok()
            .and_then(|args| {
                let mut code = 0i32;
                unsafe { args.HttpStatusCode(&mut code) }
                    .ok()
                    .map(|()| code)
            });
        if let Some(code) = map_webview2_error(status.0, http_status) {
            if let Ok(state) = manager.fail_load(&browser_id, code, failed_uri.as_deref()) {
                manager.notify_state(&state);
            }
        }
        Ok(())
    }));
    let mut token = 0i64;
    unsafe { core.add_NavigationCompleted(&completed, &mut token) }?;

    // Same-document entries (pushState, fragments) never reach the shadow history, so the
    // engine's flags own Back/Forward. Loading is left alone: this can fire mid-load.
    let manager = Arc::clone(&ctx.manager);
    let browser_id = ctx.browser_id.clone();
    let history = HistoryChangedEventHandler::create(Box::new(move |sender, _| {
        let Some(core) = sender else {
            return Ok(());
        };
        let (back, forward) = history_flags(&core)?;
        if let Ok(state) = manager.update_navigation_state(
            &browser_id,
            None,
            None,
            None,
            Some(back),
            Some(forward),
            None,
        ) {
            manager.notify_state(&state);
        }
        Ok(())
    }));
    let mut token = 0i64;
    unsafe { core.add_HistoryChanged(&history, &mut token) }?;

    // A same-document move (Back onto a pushState entry, a fragment) raises no ContentLoading
    // or NavigationCompleted, so the loading a history dispatch set is cleared here, unless a
    // real navigation is still in flight (a pushState while the next document loads).
    let manager = Arc::clone(&ctx.manager);
    let browser_id = ctx.browser_id.clone();
    let source = SourceChangedEventHandler::create(Box::new(move |sender, args| {
        let (Some(core), Some(args)) = (sender, args) else {
            return Ok(());
        };
        let mut new_document = BOOL::default();
        unsafe { args.IsNewDocument(&mut new_document) }?;
        if !source_change_clears_loading(new_document.as_bool(), in_flight.borrow().len()) {
            return Ok(());
        }
        let mut uri = PWSTR::null();
        unsafe { core.Source(&mut uri) }?;
        let url = Some(take_pwstr(uri)).filter(|url| !url.is_empty());
        if let Ok(state) =
            manager.update_navigation_state(&browser_id, url, None, Some(false), None, None, None)
        {
            manager.notify_state(&state);
        }
        Ok(())
    }));
    let mut token = 0i64;
    unsafe { core.add_SourceChanged(&source, &mut token) }?;

    match core.cast::<ICoreWebView2_14>() {
        Ok(core) => {
            let manager = Arc::clone(&ctx.manager);
            let browser_id = ctx.browser_id.clone();
            let app = app.clone();
            let certificate =
                ServerCertificateErrorDetectedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let mut uri = PWSTR::null();
                    unsafe { args.RequestUri(&mut uri) }?;
                    let uri = take_pwstr(uri);
                    let deferral = unsafe { args.GetDeferral() }?;
                    let ask = BrowserChallenge {
                        browser_id: browser_id.clone(),
                        challenge_id: challenge_id(&browser_id),
                        kind: BrowserChallengeKind::Certificate,
                        host: challenge_host(&uri),
                        realm: None,
                        detail: None,
                    };
                    ask_user(
                        &app,
                        &manager,
                        ask,
                        PendingRequest::Certificate { args, deferral },
                    );
                    Ok(())
                }));
            let mut token = 0i64;
            unsafe { core.add_ServerCertificateErrorDetected(&certificate, &mut token) }?;
        }
        Err(error) => {
            tracing::warn!(browser_id = %ctx.browser_id, %error, "this WebView2 runtime reports no certificate errors; they show as load errors")
        }
    }

    match core.cast::<ICoreWebView2_10>() {
        Ok(core) => {
            let manager = Arc::clone(&ctx.manager);
            let browser_id = ctx.browser_id.clone();
            let app = app.clone();
            let credentials =
                BasicAuthenticationRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let mut uri = PWSTR::null();
                    unsafe { args.Uri(&mut uri) }?;
                    let uri = take_pwstr(uri);
                    let mut header = PWSTR::null();
                    unsafe { args.Challenge(&mut header) }?;
                    let header = take_pwstr(header);
                    let deferral = unsafe { args.GetDeferral() }?;
                    let ask = BrowserChallenge {
                        browser_id: browser_id.clone(),
                        challenge_id: challenge_id(&browser_id),
                        kind: BrowserChallengeKind::Credentials,
                        host: challenge_host(&uri),
                        realm: auth_header_realm(&header),
                        detail: None,
                    };
                    ask_user(
                        &app,
                        &manager,
                        ask,
                        PendingRequest::Credentials { args, deferral },
                    );
                    Ok(())
                }));
            let mut token = 0i64;
            unsafe { core.add_BasicAuthenticationRequested(&credentials, &mut token) }?;
        }
        Err(error) => {
            tracing::warn!(browser_id = %ctx.browser_id, %error, "this WebView2 runtime has no HTTP auth event; WebView2 keeps its own prompt")
        }
    }
    Ok(())
}

fn install_on_ui_thread<R: tauri::Runtime>(
    controller: ICoreWebView2Controller,
    app: tauri::AppHandle<R>,
    installed: Installed,
) {
    let browser_id = installed.ctx.browser_id.clone();
    let core = match unsafe { controller.CoreWebView2() } {
        Ok(core) => core,
        Err(error) => {
            tracing::warn!(browser_id = %browser_id, %error, "no CoreWebView2 for the trusted bridge");
            return;
        }
    };
    // Independent of CDP: native shortcuts and user-initiated attestation.
    if let Err(error) = register_navigation_observers(&core, &app, &installed.ctx) {
        tracing::warn!(browser_id = %browser_id, %error, "navigation observer registration failed; load errors stay generic");
    }
    if let Err(error) = register_accelerators(&controller, app.clone(), browser_id.clone()) {
        tracing::warn!(browser_id = %browser_id, %error, "AcceleratorKeyPressed registration failed");
    }
    if let Err(error) = register_focus_observers(
        &controller,
        app,
        &installed.ctx,
        &installed.window_label,
    ) {
        tracing::warn!(browser_id = %browser_id, %error, "GotFocus/LostFocus registration failed");
    }
    if let Err(error) = register_user_initiated_observers(&core, &installed.ctx) {
        tracing::warn!(browser_id = %browser_id, %error, "IsUserInitiated observer registration failed");
    }
    // Subscribe before Runtime.enable so the replayed executionContextCreated events land.
    if let Err(error) = register_cdp_events(&core, &installed) {
        tracing::warn!(browser_id = %browser_id, %error, "CDP event subscription failed; the trusted bridge stays unavailable");
        return;
    }
    start_cdp_chain(core, installed);
}

fn register_focus_observers<R: tauri::Runtime>(
    controller: &ICoreWebView2Controller,
    app: tauri::AppHandle<R>,
    ctx: &BridgeInstallCtx,
    window_label: &str,
) -> webview2_com::Result<()> {
    let got_manager = Arc::clone(&ctx.manager);
    let got_id = ctx.browser_id.clone();
    let got_window = window_label.to_string();
    let got_focus = FocusChangedEventHandler::create(Box::new(move |_, _| {
        crate::ipc::browser::note_user_page_focused(&app, &got_manager, Some(&got_window), &got_id);
        Ok(())
    }));
    let mut got_token = 0i64;
    unsafe { controller.add_GotFocus(&got_focus, &mut got_token) }?;

    let lost_manager = Arc::clone(&ctx.manager);
    let lost_id = ctx.browser_id.clone();
    let lost_window = window_label.to_string();
    let lost_focus = FocusChangedEventHandler::create(Box::new(move |_, _| {
        lost_manager.clear_user_page_focus_if(Some(&lost_window), &lost_id);
        Ok(())
    }));
    let mut lost_token = 0i64;
    unsafe { controller.add_LostFocus(&lost_focus, &mut lost_token) }?;
    Ok(())
}

/// Clears the window's tracked focused page when the Ferryx app webview takes focus back from a
/// guest or Chromium pane, so clicking back into that same page emits `browser_page_focused`.
pub(crate) fn install_app_webview_focus_observer<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
) {
    let app = window.app_handle().clone();
    let window_label = window.label().to_string();
    if let Err(error) = window.with_webview(move |platform| {
        let controller = platform.controller();
        let handler = FocusChangedEventHandler::create(Box::new(move |_, _| {
            if let Some(manager) = app.try_state::<Arc<BrowserManager>>() {
                manager.clear_user_page_focus(Some(&window_label));
            }
            Ok(())
        }));
        let mut token = 0i64;
        if let Err(error) = unsafe { controller.add_GotFocus(&handler, &mut token) } {
            tracing::warn!(%error, "app webview GotFocus registration failed");
        }
    }) {
        tracing::warn!(%error, "could not attach app webview focus observer on Windows");
    }
}

/// See the module docs: returns Unavailable now and upgrades asynchronously.
pub(crate) fn install<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    ctx: &BridgeInstallCtx,
) -> TrustedBridgeKind {
    let label = webview.label().to_string();
    let window_label = webview.window().label().to_string();
    WORLDS.lock().insert(label.clone(), WorldState::default());
    let installed = Installed {
        label: label.clone(),
        window_label,
        ctx: ctx.clone(),
    };
    let app = webview.app_handle().clone();
    if let Err(error) = webview.with_webview(move |platform| {
        install_on_ui_thread(platform.controller(), app, installed);
    }) {
        tracing::warn!(browser_id = %ctx.browser_id, %error, "with_webview failed; the trusted bridge stays unavailable");
        WORLDS.lock().remove(&label);
    }
    TrustedBridgeKind::Unavailable
}

/// A page-world new-document script (no `worldName`), for [`add_page_document_start_script`].
pub fn add_page_script(source: &str) -> CdpMessage {
    (
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": source }).to_string(),
    )
}

/// Adds `script` to the page world of every later document over CDP. `done` hears the CDP
/// completion. Order relative to the guest bridge: wry registers its initialization script with
/// `AddScriptToExecuteOnDocumentCreated` while it builds the webview, so it is registered first,
/// but neither WebView2 nor CDP documents how scripts from the two APIs interleave when a
/// document starts. The policy script and the guest bridge each create
/// `__FERRYX_DIALOG_STATE__` if it is missing and reuse it otherwise, so either order leaves the
/// policy in force.
pub(crate) fn add_page_document_start_script<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    script: String,
    done: super::DocumentStartDone,
) -> Result<(), BrowserError> {
    webview
        .with_webview(move |platform| match unsafe { platform.controller().CoreWebView2() } {
            Ok(core) => cdp_call(
                &core,
                add_page_script(&script),
                Box::new(move |result| {
                    done(
                        result
                            .and_then(|json| {
                                parse_script_identifier(&json).map(|_| ()).ok_or_else(|| {
                                    "Page.addScriptToEvaluateOnNewDocument returned no identifier".to_string()
                                })
                            })
                            .map_err(BrowserError::AutomationFailed),
                    )
                }),
            ),
            Err(error) => done(Err(BrowserError::AutomationFailed(error.to_string()))),
        })
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))
}

/// Runtime.evaluate in the tracked main-frame ferryx-bridge context.
pub(crate) async fn eval_in_world<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    script: String,
) -> Result<String, BrowserError> {
    let label = webview.label().to_string();
    let context = with_world(&label, |world| {
        if world.life.is_isolated() {
            Ok(world.tracker.main_context())
        } else {
            Err(())
        }
    });
    let context_id = match context {
        Some(Ok(Some(id))) => id,
        Some(Ok(None)) => {
            return Err(BrowserError::AutomationFailed(
                "the ferryx-bridge world is not ready in this document".into(),
            ))
        }
        _ => {
            return Err(BrowserError::PlatformUnsupported(
                "no isolated JS world is available for this browser tab".into(),
            ))
        }
    };
    let message = evaluate_in_context(&script, context_id);
    let (sender, receiver) = tokio::sync::oneshot::channel::<Result<String, String>>();
    webview
        .with_webview(
            move |platform| match unsafe { platform.controller().CoreWebView2() } {
                Ok(core) => cdp_call(
                    &core,
                    message,
                    Box::new(move |result| {
                        let _ = sender.send(result.and_then(|json| parse_evaluate_response(&json)));
                    }),
                ),
                Err(error) => {
                    let _ = sender.send(Err(error.to_string()));
                }
            },
        )
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
    tokio::time::timeout(std::time::Duration::from_secs(5), receiver)
        .await
        .map_err(|_| BrowserError::AutomationFailed("isolated-world evaluation timed out".into()))?
        .map_err(|_| {
            BrowserError::AutomationFailed("isolated-world evaluation was cancelled".into())
        })?
        .map_err(BrowserError::AutomationFailed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_DOWN: i32 = COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN.0;
    const SYSTEM_KEY_DOWN: i32 = COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN.0;
    const KEY_UP: i32 = COREWEBVIEW2_KEY_EVENT_KIND_KEY_UP.0;
    const SYSTEM_KEY_UP: i32 = COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_UP.0;
    const CTRL: WinModifiers = WinModifiers {
        ctrl: true,
        alt: false,
        shift: false,
        win: false,
    };
    const ALT: WinModifiers = WinModifiers {
        ctrl: false,
        alt: true,
        shift: false,
        win: false,
    };

    #[test]
    fn virtual_keys_map_to_physical_keys() {
        assert_eq!(windows_key_id(0x41), KeyId::Letter('a'));
        assert_eq!(windows_key_id(0x57), KeyId::Letter('w'));
        assert_eq!(windows_key_id(0x5A), KeyId::Letter('z'));
        assert_eq!(windows_key_id(0x30), KeyId::Digit(0));
        assert_eq!(windows_key_id(0x39), KeyId::Digit(9));
        assert_eq!(windows_key_id(0xBC), KeyId::Comma);
        assert_eq!(windows_key_id(0xBB), KeyId::Equal);
        assert_eq!(windows_key_id(0xBD), KeyId::Minus);
        assert_eq!(windows_key_id(0xDB), KeyId::BracketLeft);
        assert_eq!(windows_key_id(0xDD), KeyId::BracketRight);
        assert_eq!(windows_key_id(0x09), KeyId::Tab);
        assert_eq!(windows_key_id(0x21), KeyId::PageUp);
        assert_eq!(windows_key_id(0x22), KeyId::PageDown);
        assert_eq!(windows_key_id(0x70), KeyId::Other); // F1
        assert_eq!(windows_key_id(0x60), KeyId::Other); // numpad 0 is not the top-row digit
    }

    #[test]
    fn windows_chords_map_through_the_single_table() {
        let chord = |vk, mods| chord_to_action(windows_chord(vk, mods), KeyPlatform::Windows);
        assert_eq!(chord(0x57, CTRL), Some("tab-close"));
        assert_eq!(chord(0x54, CTRL), Some("tab-new-browser"));
        assert_eq!(chord(0x4C, CTRL), Some("focus-address"));
        assert_eq!(
            chord(
                0x54,
                WinModifiers {
                    shift: true,
                    ..CTRL
                }
            ),
            Some("tab-reopen-closed")
        );
        assert_eq!(chord(0x31, ALT), Some("workspace-select-1"));
        assert_eq!(chord(0x33, CTRL), Some("tab-select-3"));
        assert_eq!(chord(0x09, CTRL), Some("tab-next"));
        assert_eq!(
            chord(
                0x09,
                WinModifiers {
                    shift: true,
                    ..CTRL
                }
            ),
            Some("tab-previous")
        );
        assert_eq!(chord(0x22, CTRL), Some("tab-next"));
        // AltGr arrives as Ctrl+Alt and must never be a chord.
        assert_eq!(chord(0x57, WinModifiers { alt: true, ..CTRL }), None);
        // The Windows key is not the primary modifier on Windows.
        assert_eq!(
            chord(
                0x57,
                WinModifiers {
                    win: true,
                    ..WinModifiers::default()
                }
            ),
            None
        );
        assert_eq!(chord(0x57, WinModifiers::default()), None);
        // Ctrl+R is self-scoped and stays on the page route.
        assert_eq!(chord(0x52, CTRL), None);
    }

    #[test]
    fn accelerator_emits_once_and_swallows_repeats() {
        assert_eq!(
            accelerator_outcome(KEY_DOWN, false, 0x57, CTRL),
            AcceleratorOutcome::Emit("tab-close")
        );
        assert_eq!(
            accelerator_outcome(KEY_DOWN, true, 0x57, CTRL),
            AcceleratorOutcome::Swallow
        );
        assert_eq!(
            accelerator_outcome(SYSTEM_KEY_DOWN, false, 0x31, ALT),
            AcceleratorOutcome::Emit("workspace-select-1")
        );
        assert_eq!(
            accelerator_outcome(KEY_UP, false, 0x57, CTRL),
            AcceleratorOutcome::Ignore
        );
        // Releasing Control (generic, left or right; plain or system key-up) commits the switcher
        // and is never consumed; pressing it is not a chord.
        for vk in [0x11, 0xA2, 0xA3] {
            for up in [KEY_UP, SYSTEM_KEY_UP] {
                assert_eq!(
                    accelerator_outcome(up, false, vk, WinModifiers::default()),
                    AcceleratorOutcome::Notify("control-released")
                );
            }
            assert_eq!(
                accelerator_outcome(KEY_DOWN, false, vk, CTRL),
                AcceleratorOutcome::Ignore
            );
        }
        assert_eq!(
            accelerator_outcome(3, false, 0x31, ALT),
            AcceleratorOutcome::Ignore
        );
        assert_eq!(
            accelerator_outcome(KEY_DOWN, false, VK_PROCESSKEY, CTRL),
            AcceleratorOutcome::Ignore
        );
        assert_eq!(
            accelerator_outcome(KEY_DOWN, false, 0x41, CTRL),
            AcceleratorOutcome::Ignore
        );
        assert_eq!(
            accelerator_outcome(KEY_DOWN, true, 0x41, CTRL),
            AcceleratorOutcome::Ignore
        );
    }

    #[test]
    fn cdp_builders_produce_the_documented_messages() {
        let (method, params) = page_reload_ignore_cache();
        assert_eq!(method, "Page.reload");
        assert_eq!(
            serde_json::from_str::<Value>(&params).unwrap(),
            json!({ "ignoreCache": true })
        );

        let (method, params) = add_page_script("SRC");
        assert_eq!(method, "Page.addScriptToEvaluateOnNewDocument");
        assert_eq!(
            serde_json::from_str::<Value>(&params).unwrap(),
            json!({ "source": "SRC" })
        );

        let (method, params) = add_broker_script("SRC");
        assert_eq!(method, "Page.addScriptToEvaluateOnNewDocument");
        let value: Value = serde_json::from_str(&params).unwrap();
        assert_eq!(
            value,
            json!({ "source": "SRC", "worldName": "ferryx-bridge" })
        );

        let (method, params) = add_binding();
        assert_eq!(method, "Runtime.addBinding");
        assert_eq!(
            serde_json::from_str::<Value>(&params).unwrap(),
            json!({ "name": "__ferryxTrusted", "executionContextName": "ferryx-bridge" })
        );

        let (method, params) = remove_binding();
        assert_eq!(method, "Runtime.removeBinding");
        assert_eq!(
            serde_json::from_str::<Value>(&params).unwrap(),
            json!({ "name": "__ferryxTrusted" })
        );

        let (method, params) = remove_broker_script("12");
        assert_eq!(method, "Page.removeScriptToEvaluateOnNewDocument");
        assert_eq!(
            serde_json::from_str::<Value>(&params).unwrap(),
            json!({ "identifier": "12" })
        );

        let (method, params) = evaluate_in_context("1 + \"x\"", 42);
        assert_eq!(method, "Runtime.evaluate");
        let value: Value = serde_json::from_str(&params).unwrap();
        assert_eq!(value["expression"], "1 + \"x\"");
        assert_eq!(value["contextId"], 42);
        assert_eq!(value["returnByValue"], true);

        let (method, params) = create_isolated_world("F1");
        assert_eq!(method, "Page.createIsolatedWorld");
        let value: Value = serde_json::from_str(&params).unwrap();
        assert_eq!(value["frameId"], "F1");
        assert_eq!(value["worldName"], "ferryx-bridge");

        for (method, params) in [page_enable(), page_get_frame_tree(), runtime_enable()] {
            assert!(["Page.enable", "Page.getFrameTree", "Runtime.enable"].contains(&method));
            assert_eq!(params, "{}");
        }
        // The module must never touch state the DevTools frontend owns.
        let source = include_str!("windows.rs");
        let forbidden_disable = ["Runtime", ".disable"].concat();
        let forbidden_debugger = ["\"Debugger", "."].concat();
        assert!(!source.contains(&forbidden_disable));
        assert!(!source.contains(&forbidden_debugger));
    }

    #[test]
    fn evaluate_and_frame_tree_replies_parse() {
        assert_eq!(
            parse_frame_tree_main_id(r#"{"frameTree":{"frame":{"id":"MAIN","loaderId":"L"}}}"#)
                .as_deref(),
            Some("MAIN")
        );
        assert_eq!(parse_frame_tree_main_id("{}"), None);
        assert_eq!(
            parse_created_world_context(r#"{"executionContextId":7}"#),
            Some(7)
        );
        assert_eq!(
            parse_evaluate_response(r#"{"result":{"type":"string","value":"{\"a\":1}"}}"#).unwrap(),
            r#""{\"a\":1}""#
        );
        assert_eq!(
            crate::browser::picker::unwrap_eval_json(
                &parse_evaluate_response(r#"{"result":{"type":"string","value":"armed"}}"#)
                    .unwrap()
            ),
            "armed"
        );
        assert_eq!(
            parse_evaluate_response(r#"{"result":{"type":"undefined"}}"#).unwrap(),
            "null"
        );
        assert_eq!(
            parse_evaluate_response(
                r#"{"result":{"type":"object","subtype":"null","value":null}}"#
            )
            .unwrap(),
            "null"
        );
        let error = parse_evaluate_response(
            r#"{"result":{"type":"object"},"exceptionDetails":{"text":"Uncaught","exception":{"description":"Error: no world"}}}"#,
        )
        .unwrap_err();
        assert_eq!(error, "Error: no world");
        assert!(parse_evaluate_response("not json").is_err());
    }

    #[test]
    fn leak_probe_passes_only_for_undefined() {
        assert!(leak_probe_passed("\"undefined\""));
        assert!(leak_probe_passed(" \"undefined\"\n"));
        assert!(!leak_probe_passed("\"function\""));
        assert!(!leak_probe_passed("\"object\""));
        assert!(!leak_probe_passed("undefined"));
        assert!(!leak_probe_passed("null"));
        assert!(!leak_probe_passed(""));
    }

    fn created(id: i64, name: &str, frame: &str, is_default: bool) -> String {
        json!({
            "context": {
                "id": id,
                "origin": "https://example.com",
                "name": name,
                "auxData": { "isDefault": is_default, "type": if is_default { "default" } else { "isolated" }, "frameId": frame }
            }
        })
        .to_string()
    }

    #[test]
    fn tracker_follows_the_main_frame_world_only() {
        let mut tracker = ContextTracker::default();
        // A context that arrives before the frame tree still resolves later.
        assert!(!tracker.on_context_created(&created(5, WORLD_NAME, "MAIN", false)));
        tracker.set_main_frame("MAIN".into());
        assert_eq!(tracker.main_context(), Some(5));
        // The page world and other worlds are ignored.
        assert!(!tracker.on_context_created(&created(6, "", "MAIN", true)));
        assert!(!tracker.on_context_created(&created(7, "other-world", "MAIN", false)));
        assert_eq!(tracker.main_context(), Some(5));
        // A subframe world is never the main context.
        assert!(!tracker.on_context_created(&created(8, WORLD_NAME, "SUB", false)));
        assert_eq!(tracker.main_context(), Some(5));
        // Navigation: old world destroyed, new one created.
        tracker.on_context_destroyed(r#"{"executionContextId":5}"#);
        assert_eq!(tracker.main_context(), None);
        tracker.on_frame_navigated(r#"{"frame":{"id":"SUB","parentId":"MAIN"}}"#);
        assert_eq!(tracker.main_frame_id(), Some("MAIN"));
        tracker.on_frame_navigated(r#"{"frame":{"id":"MAIN2","loaderId":"L2"}}"#);
        assert_eq!(tracker.main_frame_id(), Some("MAIN2"));
        assert!(tracker.on_context_created(&created(9, WORLD_NAME, "MAIN2", false)));
        assert_eq!(tracker.main_context(), Some(9));
        tracker.on_contexts_cleared();
        assert_eq!(tracker.main_context(), None);
        tracker.on_world_created("MAIN2", 11);
        assert_eq!(tracker.main_context(), Some(11));
    }

    #[test]
    fn a_document_with_several_bridge_worlds_keeps_the_first_as_main_and_accepts_all() {
        let mut tracker = ContextTracker::default();
        tracker.set_main_frame("MAIN".into());
        // Only the first world of a document asks for a leak re-probe.
        assert!(tracker.on_context_created(&created(45, WORLD_NAME, "MAIN", false)));
        assert!(!tracker.on_context_created(&created(46, WORLD_NAME, "MAIN", false)));
        assert!(!tracker.on_context_created(&created(51, WORLD_NAME, "MAIN", false)));
        assert!(!tracker.on_context_created(&created(60, WORLD_NAME, "SUB", false)));
        assert_eq!(tracker.main_context(), Some(45));
        assert_eq!(tracker.main_contexts(), &[45, 46, 51]);
        let envelope =
            r#"{"v":1,"kind":"download","url":"http://127.0.0.1/download/ferryx-qa.txt"}"#;
        let call = |ctx: i64| {
            json!({ "name": BINDING_NAME, "payload": envelope, "executionContextId": ctx })
                .to_string()
        };
        // The broker that saw the click runs in the first world: its call is the bridge's.
        assert_eq!(
            accept_binding_call(&call(45), tracker.main_contexts()).as_deref(),
            Some(envelope)
        );
        assert_eq!(
            accept_binding_call(&call(51), tracker.main_contexts()).as_deref(),
            Some(envelope)
        );
        // A subframe world is still refused.
        assert_eq!(
            accept_binding_call(&call(60), tracker.main_contexts()),
            None
        );
        tracker.on_context_destroyed(r#"{"executionContextId":45}"#);
        assert_eq!(tracker.main_context(), Some(46));
        // A new document starts over and asks for one re-probe.
        tracker.on_contexts_cleared();
        assert!(tracker.main_contexts().is_empty());
        assert!(tracker.on_context_created(&created(70, WORLD_NAME, "MAIN", false)));
    }

    #[test]
    fn binding_calls_are_accepted_only_from_the_main_frame_world() {
        let call = |name: &str, ctx: i64, payload: Value| {
            json!({ "name": name, "payload": payload, "executionContextId": ctx }).to_string()
        };
        let envelope = r#"{"v":1,"kind":"download","url":"https://e.com/a"}"#;
        assert_eq!(
            accept_binding_call(&call(BINDING_NAME, 9, json!(envelope)), &[9]).as_deref(),
            Some(envelope)
        );
        // Page world or subframe world context ids are dropped.
        assert_eq!(
            accept_binding_call(&call(BINDING_NAME, 1, json!(envelope)), &[9]),
            None
        );
        // No tracked context means nothing is trusted.
        assert_eq!(
            accept_binding_call(&call(BINDING_NAME, 9, json!(envelope)), &[]),
            None
        );
        // Another binding name, a non-string payload, or garbage are dropped.
        assert_eq!(
            accept_binding_call(&call("other", 9, json!(envelope)), &[9]),
            None
        );
        assert_eq!(
            accept_binding_call(&call(BINDING_NAME, 9, json!({"v":1})), &[9]),
            None
        );
        assert_eq!(accept_binding_call("not json", &[9]), None);
    }

    /// N2: a same-document URL change ends loading only when no real navigation is running.
    #[test]
    fn source_change_clears_loading_only_with_no_navigation_in_flight() {
        assert!(
            source_change_clears_loading(false, 0),
            "Back onto a pushState entry"
        );
        assert!(
            !source_change_clears_loading(false, 1),
            "pushState while a document loads"
        );
        assert!(!source_change_clears_loading(false, 2));
        assert!(
            !source_change_clears_loading(true, 0),
            "a new document reports its own load"
        );
        assert!(!source_change_clears_loading(true, 1));
    }

    /// R2: a navigation wry already cancelled, or one whose process died, never holds the tab's
    /// same-document loading clear back, so Back onto a pushState entry still ends loading.
    #[test]
    fn only_navigations_that_will_complete_stay_in_flight() {
        let mut in_flight = NavigationsInFlight::default();
        in_flight.started(1, "https://a.test/".into(), true);
        assert_eq!(
            in_flight.len(),
            0,
            "a cancelled navigation raises no completion"
        );
        assert!(source_change_clears_loading(false, in_flight.len()));

        in_flight.started(2, "https://a.test/".into(), false);
        in_flight.started(3, "https://b.test/".into(), false);
        in_flight.completed(2);
        assert_eq!(in_flight.len(), 1);
        in_flight.process_failed(COREWEBVIEW2_PROCESS_FAILED_KIND(6)); // GPU process
        in_flight.process_failed(COREWEBVIEW2_PROCESS_FAILED_KIND(3)); // iframe renderer
        assert_eq!(in_flight.len(), 1, "the page's navigation is still running");
        in_flight.process_failed(COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED);
        assert_eq!(in_flight.len(), 0);

        in_flight.started(4, "https://c.test/".into(), false);
        in_flight.process_failed(COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED);
        assert!(source_change_clears_loading(false, in_flight.len()));
    }

    /// R4 defect 2: a redirect reuses its navigation's id; when the redirect is cancelled, the
    /// navigation raises no completion, so its id leaves the in-flight set.
    #[test]
    fn a_cancelled_redirect_ends_its_navigation() {
        let mut in_flight = NavigationsInFlight::default();
        in_flight.started(7, "https://a.test/".into(), false);
        in_flight.started(7, "https://b.test/".into(), true);
        assert_eq!(in_flight.len(), 0);
        assert!(source_change_clears_loading(false, in_flight.len()));
    }

    /// A failed navigation hands back the address it was loading, after any redirect, so Retry
    /// loads that address and not the page the tab still shows.
    #[test]
    fn a_completed_navigation_hands_back_the_address_it_was_loading() {
        let mut in_flight = NavigationsInFlight::default();
        in_flight.started(9, "https://link.test/".into(), false);
        in_flight.started(9, "https://redirected.test/".into(), false);
        assert_eq!(
            in_flight.completed(9).as_deref(),
            Some("https://redirected.test/")
        );
        assert_eq!(
            in_flight.completed(9),
            None,
            "one completion per navigation"
        );
        in_flight.started(10, "https://gone.test/".into(), false);
        in_flight.process_failed(COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED);
        assert_eq!(in_flight.completed(10), None);
    }
}
