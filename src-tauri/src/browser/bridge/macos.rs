//! macOS trusted bridge (design 3.1): a named WKContentWorld ("ferryx-bridge") carries
//! [`TRUSTED_BROKER_SCRIPT`] and a world-scoped `ferryxTrusted` script message handler.
//!
//! Page script runs in `WKContentWorld.pageWorld`; the handler is registered only in our
//! world, so the documented WebKit contract is that page script has no
//! `window.webkit.messageHandlers.ferryxTrusted` (UNVERIFIED by a live-engine probe here).
//! Every message is re-checked natively: it must come from the world named "ferryx-bridge"
//! (WebKit does not document that worldWithName returns one instance, so identity is by
//! name, which page script cannot choose: page script always runs in the page world) and
//! from the main frame, and its body must be a string. The host then
//! re-validates the envelope itself (`parse_envelope` / `admit`).
//!
//! macOS 10.15 has no WKContentWorld: a runtime selector probe fails and `install` returns
//! [`TrustedBridgeKind::Unavailable`], so the section 3.5 "Unavailable" rules apply.
//! `register_guest_view` still runs there, because native key attribution needs no world.

use super::{Attestation, BridgeInstallCtx, BridgeSink, TrustedBridgeKind, TRUSTED_BROKER_SCRIPT};
use crate::browser::security::BrowserError;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_foundation::{
    NSError, NSJSONSerialization, NSJSONWritingOptions, NSObject, NSObjectProtocol, NSString,
};
use objc2_web_kit::{
    WKContentWorld, WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKUserScript,
    WKUserScriptInjectionTime, WKWebView,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

/// Name of the isolated world. Also how it shows up in Web Inspector.
pub(crate) const WORLD_NAME: &str = "ferryx-bridge";
/// Name of the world-scoped script message handler the broker posts to.
pub(crate) const HANDLER_NAME: &str = "ferryxTrusted";
const EVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

thread_local! {
    /// The world each guest was installed with, keyed by tauri webview label. Main thread
    /// only (WebKit objects are MainThreadOnly); eval_in_world reuses it instead of asking
    /// worldWithName again.
    static INSTALLED_WORLDS: RefCell<HashMap<String, Retained<WKContentWorld>>> =
        RefCell::new(HashMap::new());
}

fn installed_world(label: &str) -> Option<Retained<WKContentWorld>> {
    INSTALLED_WORLDS.with(|worlds| worlds.borrow().get(label).cloned())
}

/// Drops the retained world when the browser session is removed. The map is main-thread
/// local, so call it on the main thread.
pub(crate) fn forget_webview(label: &str) {
    INSTALLED_WORLDS.with(|worlds| {
        worlds.borrow_mut().remove(label);
    });
}

/// Which WebKit APIs the running OS provides. All of them are macOS 11+.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorldApiProbe {
    pub content_world_class: bool,
    pub world_with_name: bool,
    pub add_handler_in_world: bool,
    pub user_script_in_world: bool,
    pub evaluate_in_world: bool,
}

/// The isolated world is usable only when every API it needs exists. Anything less
/// falls back to Unavailable rather than half-installing a channel.
pub(crate) fn world_api_available(probe: WorldApiProbe) -> bool {
    probe.content_world_class
        && probe.world_with_name
        && probe.add_handler_in_world
        && probe.user_script_in_world
        && probe.evaluate_in_world
}

fn class_responds(name: &std::ffi::CStr, sel: objc2::runtime::Sel) -> bool {
    AnyClass::get(name).is_some_and(|class| class.responds_to(sel))
}

/// Asks the Objective-C runtime (no engine needed) which world APIs exist.
pub(crate) fn probe_world_api() -> WorldApiProbe {
    let world_class = AnyClass::get(c"WKContentWorld");
    WorldApiProbe {
        content_world_class: world_class.is_some(),
        world_with_name: world_class
            .is_some_and(|class| class.metaclass().responds_to(sel!(worldWithName:))),
        add_handler_in_world: class_responds(
            c"WKUserContentController",
            sel!(addScriptMessageHandler:contentWorld:name:),
        ),
        user_script_in_world: class_responds(
            c"WKUserScript",
            sel!(initWithSource:injectionTime:forMainFrameOnly:inContentWorld:),
        ),
        evaluate_in_world: class_responds(
            c"WKWebView",
            sel!(evaluateJavaScript:inFrame:inContentWorld:completionHandler:),
        ),
    }
}

/// Why a script message was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageRejection {
    WrongHandler,
    ForeignWorld,
    Subframe,
    BodyNotString,
}

/// Native facts about one `WKScriptMessage`, gathered by the handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScriptMessageFacts {
    pub handler_name: String,
    /// Name of the world the message came from (None for the unnamed page/default world).
    pub message_world_name: Option<String>,
    pub is_main_frame: bool,
    /// The body, when it is an NSString.
    pub body: Option<String>,
}

/// The accept/reject decision for one script message: our handler, the world named
/// WORLD_NAME, the main frame and a string body. Returns the raw envelope to sink.
pub(crate) fn judge_script_message(facts: ScriptMessageFacts) -> Result<String, MessageRejection> {
    if facts.handler_name != HANDLER_NAME {
        return Err(MessageRejection::WrongHandler);
    }
    if facts.message_world_name.as_deref() != Some(WORLD_NAME) {
        return Err(MessageRejection::ForeignWorld);
    }
    if !facts.is_main_frame {
        return Err(MessageRejection::Subframe);
    }
    facts.body.ok_or(MessageRejection::BodyNotString)
}

/// A script message body as a Rust string, only when it is an NSString.
pub(crate) fn body_string(body: &AnyObject) -> Option<String> {
    body.downcast_ref::<NSString>().map(NSString::to_string)
}

pub(crate) struct HandlerIvars {
    browser_id: String,
    sink: BridgeSink,
}

define_class!(
    // SAFETY:
    // - NSObject has no subclassing requirements.
    // - WKScriptMessageHandler requires MainThreadOnly; WebKit calls it on the main thread.
    // - FerryxTrustedHandler does not implement Drop. Its ivars hold no reference back to
    //   the webview or its content controller, so the controller -> handler retain is not
    //   part of a cycle.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FerryxTrustedHandler"]
    #[ivars = HandlerIvars]
    pub(crate) struct FerryxTrustedHandler;

    unsafe impl NSObjectProtocol for FerryxTrustedHandler {}

    unsafe impl WKScriptMessageHandler for FerryxTrustedHandler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive_script_message(
            &self,
            _controller: &WKUserContentController,
            message: &WKScriptMessage,
        ) {
            self.handle_message(message);
        }
    }
);

impl FerryxTrustedHandler {
    fn new(mtm: MainThreadMarker, browser_id: String, sink: BridgeSink) -> Retained<Self> {
        let this = mtm
            .alloc::<Self>()
            .set_ivars(HandlerIvars { browser_id, sink });
        // SAFETY: freshly allocated, ivars initialised; NSObject's init is always valid.
        unsafe { msg_send![super(this), init] }
    }

    fn handle_message(&self, message: &WKScriptMessage) {
        let ivars = self.ivars();
        // SAFETY: plain property reads on a live WKScriptMessage, on the main thread.
        let facts = unsafe {
            ScriptMessageFacts {
                handler_name: message.name().to_string(),
                message_world_name: message.world().name().map(|name| name.to_string()),
                is_main_frame: message.frameInfo().isMainFrame(),
                body: body_string(&message.body()),
            }
        };
        match judge_script_message(facts) {
            Ok(body) => (ivars.sink)(&ivars.browser_id, &body, Attestation::IsolatedWorld),
            Err(reason) => tracing::warn!(
                browser_id = %ivars.browser_id,
                ?reason,
                "dropped a trusted bridge script message"
            ),
        }
    }
}

/// Installs the world, handler and broker on one guest webview. Must run on the main
/// thread (the create flow calls it inside `run_on_main_thread`).
pub(crate) fn install<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    ctx: &BridgeInstallCtx,
) -> TrustedBridgeKind {
    if MainThreadMarker::new().is_none() {
        tracing::warn!(browser_id = %ctx.browser_id, "trusted bridge install was called off the main thread");
        return TrustedBridgeKind::Unavailable;
    }
    let slot = Arc::new(Mutex::new(None::<TrustedBridgeKind>));
    let result_slot = Arc::clone(&slot);
    {
        use tauri::Manager;
        navigation_hooks::set_host(webview.app_handle(), &ctx.manager);
    }
    let ctx = ctx.clone();
    let label = webview.label().to_string();
    let dispatched = webview.with_webview(move |platform| {
        let kind = install_on_main(platform.inner(), platform.controller(), &ctx, &label);
        if let Ok(mut guard) = result_slot.lock() {
            *guard = Some(kind);
        }
    });
    if let Err(error) = dispatched {
        tracing::warn!(%error, "could not reach the guest webview to install the trusted bridge");
        return TrustedBridgeKind::Unavailable;
    }
    // On the main thread tauri-runtime-wry runs the closure synchronously, so the slot is
    // filled. If it is not, the conservative kind is reported.
    let kind = slot.lock().ok().and_then(|guard| *guard);
    kind.unwrap_or_else(|| {
        tracing::warn!("the trusted bridge install did not complete synchronously");
        TrustedBridgeKind::Unavailable
    })
}

fn install_on_main(
    webview_ptr: *mut std::ffi::c_void,
    controller_ptr: *mut std::ffi::c_void,
    ctx: &BridgeInstallCtx,
    label: &str,
) -> TrustedBridgeKind {
    let Some(mtm) = MainThreadMarker::new() else {
        return TrustedBridgeKind::Unavailable;
    };
    if webview_ptr.is_null() || controller_ptr.is_null() {
        tracing::warn!(browser_id = %ctx.browser_id, "guest webview has no native handle");
        return TrustedBridgeKind::Unavailable;
    }
    // Native key attribution does not depend on the world, so register on every macOS.
    ctx.manager
        .register_guest_view(&ctx.browser_id, webview_ptr as usize);
    // Load errors and auth challenges come from the navigation delegate, not the world.
    navigation_hooks::install(webview_ptr.cast());

    let probe = probe_world_api();
    if !world_api_available(probe) {
        tracing::info!(browser_id = %ctx.browser_id, ?probe, "WKContentWorld is unavailable; trusted bridge disabled");
        return TrustedBridgeKind::Unavailable;
    }

    // SAFETY: tauri hands us the live WKUserContentController of this webview, valid for
    // the duration of the with_webview callback on the main thread.
    let controller: &WKUserContentController = unsafe { &*controller_ptr.cast() };
    let installed = objc2::exception::catch(AssertUnwindSafe(|| unsafe {
        let world = WKContentWorld::worldWithName(&NSString::from_str(WORLD_NAME), mtm);
        let handler = FerryxTrustedHandler::new(mtm, ctx.browser_id.clone(), Arc::clone(&ctx.sink));
        controller.addScriptMessageHandler_contentWorld_name(
            ProtocolObject::from_ref(&*handler),
            &world,
            &NSString::from_str(HANDLER_NAME),
        );
        let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            &NSString::from_str(TRUSTED_BROKER_SCRIPT),
            WKUserScriptInjectionTime::AtDocumentStart,
            true,
            &world,
        );
        controller.addUserScript(&script);
        world
    }));
    match installed {
        Ok(world) => {
            INSTALLED_WORLDS.with(|worlds| {
                worlds.borrow_mut().insert(label.to_string(), world);
            });
            TrustedBridgeKind::Isolated
        }
        Err(exception) => {
            tracing::warn!(
                browser_id = %ctx.browser_id,
                exception = ?exception,
                "WebKit rejected the trusted bridge install"
            );
            TrustedBridgeKind::Unavailable
        }
    }
}

/// Adds `script` as a page-world WKUserScript at document start, main frame only. WebKit runs a
/// controller's user scripts in the order they were added; none is removed here, because the
/// controller can only remove all of them, the broker and wry's own included. `done` hears the
/// outcome from inside the webview callback.
pub(crate) fn add_page_document_start_script<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    script: String,
    done: super::DocumentStartDone,
) -> Result<(), BrowserError> {
    webview
        .with_webview(move |platform| {
            let Some(mtm) = MainThreadMarker::new() else {
                done(Err(BrowserError::AutomationFailed(
                    "the document-start script callback ran off the main thread".into(),
                )));
                return;
            };
            let controller_ptr = platform.controller();
            if controller_ptr.is_null() {
                done(Err(BrowserError::AutomationFailed(
                    "the guest webview has no user content controller".into(),
                )));
                return;
            }
            // SAFETY: tauri hands us the live WKUserContentController on the main thread.
            let controller: &WKUserContentController = unsafe { &*controller_ptr.cast() };
            let added = objc2::exception::catch(AssertUnwindSafe(|| unsafe {
                let user_script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                    WKUserScript::alloc(mtm),
                    &NSString::from_str(&script),
                    WKUserScriptInjectionTime::AtDocumentStart,
                    true,
                );
                controller.addUserScript(&user_script);
            }));
            done(added.map_err(|exception| {
                BrowserError::AutomationFailed(format!(
                    "WebKit rejected the document-start script: {exception:?}"
                ))
            }));
        })
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))
}

/// Serialises a WebKit evaluation result like wry's page-world eval: JSON with fragments
/// allowed, and an empty string for nil.
fn result_json(value: *mut AnyObject) -> Result<String, BrowserError> {
    if value.is_null() {
        return Ok(String::new());
    }
    // SAFETY: WebKit passes a live object for the duration of the completion handler.
    let value = unsafe { &*value };
    let serialised = objc2::exception::catch(AssertUnwindSafe(|| unsafe {
        NSJSONSerialization::dataWithJSONObject_options_error(
            value,
            NSJSONWritingOptions::FragmentsAllowed,
        )
    }));
    match serialised {
        Ok(Ok(data)) => String::from_utf8(data.to_vec())
            .map_err(|error| BrowserError::AutomationFailed(error.to_string())),
        Ok(Err(error)) => Err(BrowserError::AutomationFailed(
            error.localizedDescription().to_string(),
        )),
        Err(_) => Err(BrowserError::AutomationFailed(
            "isolated world result is not JSON-serialisable".into(),
        )),
    }
}

/// Evaluates `script` in the "ferryx-bridge" world of the main frame.
pub(crate) async fn eval_in_world<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    script: String,
) -> Result<String, BrowserError> {
    if !world_api_available(probe_world_api()) {
        return Err(BrowserError::PlatformUnsupported(
            "no isolated JS world is available for this browser tab".into(),
        ));
    }
    let (sender, receiver) = tokio::sync::oneshot::channel::<Result<String, BrowserError>>();
    let sender = Arc::new(Mutex::new(Some(sender)));
    let send = move |result: Result<String, BrowserError>| {
        if let Some(sender) = sender.lock().ok().and_then(|mut slot| slot.take()) {
            let _ = sender.send(result);
        }
    };
    let send = Arc::new(send);
    let label = webview.label().to_string();
    webview
        .with_webview(move |platform| {
            if MainThreadMarker::new().is_none() {
                send(Err(BrowserError::AutomationFailed(
                    "isolated world evaluation ran off the main thread".into(),
                )));
                return;
            }
            // The world retained at install; a tab that never got one has no world.
            let Some(world) = installed_world(&label) else {
                send(Err(BrowserError::PlatformUnsupported(
                    "no isolated JS world is available for this browser tab".into(),
                )));
                return;
            };
            let webview_ptr = platform.inner();
            if webview_ptr.is_null() {
                send(Err(BrowserError::AutomationFailed(
                    "guest webview has no native handle".into(),
                )));
                return;
            }
            // SAFETY: tauri hands us the live WKWebView on the main thread.
            let native: &WKWebView = unsafe { &*webview_ptr.cast() };
            let completion_send = Arc::clone(&send);
            let handler =
                block2::RcBlock::new(move |value: *mut AnyObject, error: *mut NSError| {
                    let result = if error.is_null() {
                        result_json(value)
                    } else {
                        // SAFETY: WebKit passes a live NSError for the duration of the call.
                        Err(BrowserError::AutomationFailed(unsafe {
                            (*error).localizedDescription().to_string()
                        }))
                    };
                    completion_send(result);
                });
            let started = objc2::exception::catch(AssertUnwindSafe(|| unsafe {
                native.evaluateJavaScript_inFrame_inContentWorld_completionHandler(
                    &NSString::from_str(&script),
                    None,
                    &world,
                    Some(&handler),
                );
            }));
            if started.is_err() {
                send(Err(BrowserError::AutomationFailed(
                    "WebKit rejected the isolated world evaluation".into(),
                )));
            }
        })
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
    tokio::time::timeout(EVAL_TIMEOUT, receiver)
        .await
        .map_err(|_| BrowserError::AutomationFailed("webview evaluation timed out".into()))?
        .map_err(|_| BrowserError::AutomationFailed("webview evaluation was cancelled".into()))?
}

/// Load failures and authentication challenges of browser tabs (design 16). wry's navigation
/// delegate implements neither `webView:didFail...Navigation:withError:` nor
/// `webView:didReceiveAuthenticationChallenge:completionHandler:`, so they are added to its
/// class once. Every other webview of that class (Ferryx's own UI) keeps WebKit's default.
mod navigation_hooks {
    use crate::browser::load_error::{
        challenge_id, challenge_kind, map_nsurl_error, BrowserChallengeClosed,
        BROWSER_CHALLENGE_CLOSED_EVENT,
    };
    use crate::browser::model::{
        BrowserChallenge, BrowserChallengeAnswer, BrowserChallengeKind, BrowserStateChangedPayload,
        BROWSER_CHALLENGE_EVENT,
    };
    use crate::browser::BrowserManager;
    use block2::{Block, RcBlock};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::{msg_send, sel};
    use objc2_foundation::{
        NSError, NSString, NSURLAuthenticationChallenge, NSURLCredential,
        NSURLCredentialPersistence,
    };
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::ffi::c_void;
    use std::sync::{Arc, OnceLock};

    // NSURLSessionAuthChallengeDisposition.
    const USE_CREDENTIAL: isize = 0;
    const DEFAULT_HANDLING: isize = 1;
    const CANCEL: isize = 2;

    type Emit = Arc<dyn Fn(&'static str, serde_json::Value) + Send + Sync>;
    type RunOnMain = Arc<dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync>;
    type Completion = Block<dyn Fn(isize, *mut NSURLCredential)>;

    struct Host {
        manager: Arc<BrowserManager>,
        emit: Emit,
        run_on_main: RunOnMain,
    }

    struct Pending {
        handler: RcBlock<dyn Fn(isize, *mut NSURLCredential)>,
        /// The retained SecTrust of a certificate challenge.
        trust: Option<usize>,
    }

    static HOST: OnceLock<Host> = OnceLock::new();

    thread_local! {
        /// Delegate classes already given the methods. Main thread only.
        static HOOKED: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());
        /// Completion handlers waiting for the user, by challenge id. Main thread only.
        static PENDING: RefCell<HashMap<String, Pending>> = RefCell::new(HashMap::new());
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecTrustEvaluateWithError(trust: *mut c_void, error: *mut *mut c_void) -> bool;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRetain(object: *const c_void) -> *const c_void;
        fn CFRelease(object: *const c_void);
    }

    pub(super) fn set_host<R: tauri::Runtime>(
        app: &tauri::AppHandle<R>,
        manager: &Arc<BrowserManager>,
    ) {
        use tauri::Emitter;
        let emitter = app.clone();
        let runner = app.clone();
        let _ = HOST.set(Host {
            manager: Arc::clone(manager),
            emit: Arc::new(move |event, payload| {
                let _ = emitter.emit(event, payload);
            }),
            run_on_main: Arc::new(move |task| {
                if let Err(error) = runner.run_on_main_thread(task) {
                    tracing::warn!(%error, "could not answer a browser challenge on the main thread");
                }
            }),
        });
    }

    type FailImp = unsafe extern "C-unwind" fn(
        *mut AnyObject,
        Sel,
        *mut AnyObject,
        *mut AnyObject,
        *mut NSError,
    );
    type AuthImp = unsafe extern "C-unwind" fn(
        *mut AnyObject,
        Sel,
        *mut AnyObject,
        *mut NSURLAuthenticationChallenge,
        *mut Completion,
    );

    /// Adds the methods to `class` unless it already has them. Returns how many were added.
    pub(super) fn add_methods(class: &AnyClass) -> usize {
        let fail: FailImp = did_fail;
        let auth: AuthImp = did_receive_challenge;
        // SAFETY: each IMP has exactly the C signature of its WKNavigationDelegate selector,
        // and the type strings spell that signature.
        let methods: [(Sel, Imp, &std::ffi::CStr); 3] = unsafe {
            [
                (
                    sel!(webView:didFailProvisionalNavigation:withError:),
                    std::mem::transmute::<FailImp, Imp>(fail),
                    c"v@:@@@",
                ),
                (
                    sel!(webView:didFailNavigation:withError:),
                    std::mem::transmute::<FailImp, Imp>(fail),
                    c"v@:@@@",
                ),
                (
                    sel!(webView:didReceiveAuthenticationChallenge:completionHandler:),
                    std::mem::transmute::<AuthImp, Imp>(auth),
                    c"v@:@@@?",
                ),
            ]
        };
        let class_ptr = class as *const AnyClass as *mut AnyClass;
        methods
            .into_iter()
            // SAFETY: `class` is a registered class; class_addMethod refuses an existing selector.
            .filter(|(name, imp, types)| {
                unsafe { objc2::ffi::class_addMethod(class_ptr, *name, *imp, types.as_ptr()) }
                    .as_bool()
            })
            .count()
    }

    pub(super) fn install(webview: *mut AnyObject) {
        // SAFETY: `webview` is the live WKWebView; navigationDelegate is a property read.
        let delegate: *mut AnyObject = unsafe { msg_send![webview, navigationDelegate] };
        // SAFETY: a non-null delegate is a live object for the duration of the call.
        let Some(class) = (unsafe { delegate.as_ref() }).map(|delegate| delegate.class()) else {
            tracing::warn!("browser webview has no navigation delegate: load errors stay generic");
            return;
        };
        let key = class as *const AnyClass as usize;
        if HOOKED.with_borrow_mut(|hooked| hooked.insert(key)) {
            add_methods(class);
        }
        // WebKit caches which methods the delegate answers when it is set (NavigationState::
        // setNavigationDelegate), so methods added after wry set it stay unseen until it is set
        // again. The webview holds the delegate weakly; wry keeps its own strong reference.
        // SAFETY: `delegate` is the webview's live delegate, set back unchanged.
        unsafe {
            let _: () =
                msg_send![webview, setNavigationDelegate: std::ptr::null_mut::<AnyObject>()];
            let _: () = msg_send![webview, setNavigationDelegate: delegate];
        }
    }

    fn tab_of(webview: *mut AnyObject) -> Option<(&'static Host, String)> {
        let host = HOST.get()?;
        let browser_id = host.manager.browser_for_guest_view(webview as usize)?;
        Some((host, browser_id))
    }

    unsafe extern "C-unwind" fn did_fail(
        _this: *mut AnyObject,
        _cmd: Sel,
        webview: *mut AnyObject,
        _navigation: *mut AnyObject,
        error: *mut NSError,
    ) {
        let Some((host, browser_id)) = tab_of(webview) else {
            return;
        };
        // The load ended (failed, stopped, or superseded with -999), so a challenge it raised
        // can no longer be answered; its waiter closes it.
        host.manager.cancel_tab_challenges(&browser_id);
        // SAFETY: WebKit passes a live NSError for the duration of the call.
        let Some(error) = (unsafe { error.as_ref() }) else {
            return;
        };
        let Some(code) = map_nsurl_error(&error.domain().to_string(), error.code() as i64) else {
            return;
        };
        let failing_url = error
            .userInfo()
            .objectForKey(&NSString::from_str("NSErrorFailingURLStringKey"))
            .and_then(|value| value.downcast::<NSString>().ok())
            .map(|value| value.to_string());
        // WebKit reports a page-started load's address only at commit, so a load that fails before
        // it leaves the session on the previous page; Retry needs the address that failed.
        if let Ok(state) = host
            .manager
            .fail_load(&browser_id, code, failing_url.as_deref())
        {
            if let Ok(payload) = serde_json::to_value(BrowserStateChangedPayload::from(&state)) {
                (host.emit)(crate::ipc::browser::BROWSER_STATE_CHANGED_EVENT, payload);
            }
        }
    }

    /// The SecTrust of a server-trust challenge, retained for the caller.
    fn server_trust(challenge: &NSURLAuthenticationChallenge) -> Option<usize> {
        let space = challenge.protectionSpace();
        // Sent untyped: the SecTrustRef return has no objc2 encoding.
        // SAFETY: `serverTrust` is a property getter returning a CF pointer or NULL.
        let trust: *mut c_void = unsafe {
            let send: unsafe extern "C-unwind" fn(*const AnyObject, Sel) -> *mut c_void =
                std::mem::transmute(objc2::ffi::objc_msgSend as unsafe extern "C-unwind" fn());
            send(Retained::as_ptr(&space).cast(), sel!(serverTrust))
        };
        // SAFETY: a non-null SecTrustRef is a live CF object.
        (!trust.is_null()).then(|| unsafe { CFRetain(trust) } as usize)
    }

    fn trust_credential(trust: usize) -> *mut NSURLCredential {
        // SAFETY: `trust` is a retained SecTrustRef; credentialForTrust: returns an autoreleased
        // credential the completion handler retains.
        unsafe {
            let send: unsafe extern "C-unwind" fn(
                *const AnyClass,
                Sel,
                *mut c_void,
            ) -> *mut NSURLCredential =
                std::mem::transmute(objc2::ffi::objc_msgSend as unsafe extern "C-unwind" fn());
            send(
                objc2::class!(NSURLCredential),
                sel!(credentialForTrust:),
                trust as *mut c_void,
            )
        }
    }

    unsafe extern "C-unwind" fn did_receive_challenge(
        _this: *mut AnyObject,
        _cmd: Sel,
        webview: *mut AnyObject,
        challenge: *mut NSURLAuthenticationChallenge,
        handler: *mut Completion,
    ) {
        // SAFETY: WebKit passes a live completion block for the duration of the call.
        let Some(handler) = (unsafe { handler.as_ref() }) else {
            return;
        };
        // SAFETY: and a live challenge.
        let challenge = unsafe { challenge.as_ref() };
        let tab = tab_of(webview);
        let (Some((host, browser_id)), Some(challenge)) = (tab, challenge) else {
            handler.call((DEFAULT_HANDLING, std::ptr::null_mut()));
            return;
        };
        let space = challenge.protectionSpace();
        let Some(kind) = challenge_kind(&space.authenticationMethod().to_string()) else {
            handler.call((DEFAULT_HANDLING, std::ptr::null_mut()));
            return;
        };
        let server = space.host().to_string();
        let pending = Pending {
            handler: handler.copy(),
            trust: None,
        };
        let id = challenge_id(&browser_id);
        let ask = BrowserChallenge {
            browser_id,
            challenge_id: id.clone(),
            kind,
            host: server.clone(),
            realm: space.realm().map(|realm| realm.to_string()),
            detail: None,
        };
        if kind == BrowserChallengeKind::Credentials {
            PENDING.with_borrow_mut(|pending_map| pending_map.insert(id, pending));
            ask_user(host, ask);
            return;
        }
        let Some(trust) = server_trust(challenge) else {
            pending
                .handler
                .call((DEFAULT_HANDLING, std::ptr::null_mut()));
            return;
        };
        PENDING.with_borrow_mut(|pending_map| {
            pending_map.insert(
                id.clone(),
                Pending {
                    trust: Some(trust),
                    ..pending
                },
            )
        });
        // The tab's own profile proceeded past this host before (a private tab's exception
        // stays in the private session; see `certificate_overrides`).
        if host.manager.accepts_certificate(&ask.browser_id, &server) {
            finish(&id, BrowserChallengeAnswer::Proceed);
            return;
        }
        // A trusted certificate keeps WebKit's own handling. Evaluation can block on the
        // network (revocation), so it runs off the main thread.
        let run_on_main = Arc::clone(&host.run_on_main);
        dispatch2::DispatchQueue::global_queue(dispatch2::GlobalQueueIdentifier::QualityOfService(
            dispatch2::DispatchQoS::UserInitiated,
        ))
        .exec_async(move || {
            // SAFETY: the trust is retained until `finish` releases it on the main thread.
            let trusted =
                unsafe { SecTrustEvaluateWithError(trust as *mut c_void, std::ptr::null_mut()) };
            run_on_main(Box::new(move || {
                if trusted {
                    complete_default(&id);
                } else if let Some(host) = HOST.get() {
                    ask_user(host, ask);
                }
            }));
        });
    }

    /// Asks the pane; the answer, or a cancel after the challenge timeout, completes it. The
    /// load now waits for the user, so the stall watchdog leaves it alone.
    fn ask_user(host: &'static Host, ask: BrowserChallenge) {
        let id = ask.challenge_id.clone();
        let closed = BrowserChallengeClosed {
            browser_id: ask.browser_id.clone(),
            challenge_id: id.clone(),
        };
        host.manager.mark_load_answered(&ask.browser_id);
        host.manager.wait_for_challenge_answer(&ask, move |answer| {
            if let Ok(payload) = serde_json::to_value(&closed) {
                (host.emit)(BROWSER_CHALLENGE_CLOSED_EVENT, payload);
            }
            (host.run_on_main)(Box::new(move || finish(&id, answer)));
        });
        if let Ok(payload) = serde_json::to_value(&ask) {
            (host.emit)(BROWSER_CHALLENGE_EVENT, payload);
        }
    }

    fn take(id: &str) -> Option<Pending> {
        PENDING.with_borrow_mut(|pending| pending.remove(id))
    }

    fn release(pending: &Pending) {
        if let Some(trust) = pending.trust {
            // SAFETY: balanced with the CFRetain in `server_trust`.
            unsafe { CFRelease(trust as *const c_void) };
        }
    }

    fn complete_default(id: &str) {
        if let Some(pending) = take(id) {
            pending
                .handler
                .call((DEFAULT_HANDLING, std::ptr::null_mut()));
            release(&pending);
        }
    }

    /// Completes challenge `id` with the user's answer. Main thread.
    pub(super) fn finish(id: &str, answer: BrowserChallengeAnswer) {
        let Some(pending) = take(id) else { return };
        match (answer, pending.trust) {
            // The manager recorded the exception for the tab's profile before this runs.
            (BrowserChallengeAnswer::Proceed, Some(trust)) => {
                pending
                    .handler
                    .call((USE_CREDENTIAL, trust_credential(trust)));
            }
            (BrowserChallengeAnswer::Credentials { username, password }, None) => {
                let credential = NSURLCredential::credentialWithUser_password_persistence(
                    &NSString::from_str(&username),
                    &NSString::from_str(&password),
                    NSURLCredentialPersistence::ForSession,
                );
                pending
                    .handler
                    .call((USE_CREDENTIAL, Retained::as_ptr(&credential) as *mut _));
            }
            (BrowserChallengeAnswer::Proceed, None) => {
                pending
                    .handler
                    .call((DEFAULT_HANDLING, std::ptr::null_mut()));
            }
            _ => pending.handler.call((CANCEL, std::ptr::null_mut())),
        }
        release(&pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_hooks_are_added_once_per_class() {
        use objc2::runtime::ClassBuilder;
        let name = format!("FerryxNavHookProbe{}", std::process::id());
        let name = std::ffi::CString::new(name).unwrap();
        let class = ClassBuilder::new(&name, objc2::class!(NSObject))
            .unwrap()
            .register();
        assert_eq!(navigation_hooks::add_methods(class), 3);
        assert_eq!(navigation_hooks::add_methods(class), 0);
        assert!(class
            .instance_method(sel!(webView:didFailNavigation:withError:))
            .is_some());
    }

    /// WebKit reads the delegate's methods only when it is set, so installing the hooks must
    /// set the (now hooked) delegate on the webview again.
    #[test]
    fn installing_navigation_hooks_sets_the_delegate_again() {
        use objc2::rc::Retained;
        use objc2::runtime::{AnyObject, ClassBuilder, Sel};
        use std::sync::atomic::{AtomicPtr, Ordering};

        static DELEGATE: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
        static SET: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        unsafe extern "C-unwind" fn get(_this: &AnyObject, _cmd: Sel) -> *mut AnyObject {
            DELEGATE.load(Ordering::SeqCst)
        }
        unsafe extern "C-unwind" fn set(_this: &AnyObject, _cmd: Sel, delegate: *mut AnyObject) {
            SET.lock().unwrap().push(delegate as usize);
        }

        let pid = std::process::id();
        let delegate_name = std::ffi::CString::new(format!("FerryxNavDelegateProbe{pid}")).unwrap();
        let delegate_class = ClassBuilder::new(&delegate_name, objc2::class!(NSObject))
            .unwrap()
            .register();
        let view_name = std::ffi::CString::new(format!("FerryxNavViewProbe{pid}")).unwrap();
        let mut view_class = ClassBuilder::new(&view_name, objc2::class!(NSObject)).unwrap();
        // SAFETY: the IMPs match the getter and setter signatures.
        unsafe {
            view_class.add_method(
                sel!(navigationDelegate),
                get as unsafe extern "C-unwind" fn(_, _) -> _,
            );
            view_class.add_method(
                sel!(setNavigationDelegate:),
                set as unsafe extern "C-unwind" fn(_, _, _),
            );
        }
        let view_class = view_class.register();
        // SAFETY: both are plain NSObject subclasses.
        let delegate: Retained<AnyObject> = unsafe { msg_send![delegate_class, new] };
        let view: Retained<AnyObject> = unsafe { msg_send![view_class, new] };
        DELEGATE.store(
            Retained::as_ptr(&delegate) as *mut AnyObject,
            Ordering::SeqCst,
        );

        navigation_hooks::install(Retained::as_ptr(&view) as *mut AnyObject);

        let delegate_ptr = Retained::as_ptr(&delegate) as usize;
        assert_eq!(
            *SET.lock().unwrap(),
            vec![0, delegate_ptr],
            "cleared, then the hooked delegate set again"
        );
        assert!(delegate_class
            .instance_method(sel!(webView:didFailProvisionalNavigation:withError:))
            .is_some());
    }

    fn all_present() -> WorldApiProbe {
        WorldApiProbe {
            content_world_class: true,
            world_with_name: true,
            add_handler_in_world: true,
            user_script_in_world: true,
            evaluate_in_world: true,
        }
    }

    fn facts() -> ScriptMessageFacts {
        ScriptMessageFacts {
            handler_name: HANDLER_NAME.into(),
            message_world_name: Some(WORLD_NAME.into()),
            is_main_frame: true,
            body: Some(r#"{"v":1,"kind":"popupSelfClose"}"#.into()),
        }
    }

    #[test]
    fn world_api_requires_every_selector() {
        assert!(world_api_available(all_present()));
        let missing: [fn(&mut WorldApiProbe); 5] = [
            |p| p.content_world_class = false,
            |p| p.world_with_name = false,
            |p| p.add_handler_in_world = false,
            |p| p.user_script_in_world = false,
            |p| p.evaluate_in_world = false,
        ];
        for knock_out in missing {
            let mut probe = all_present();
            knock_out(&mut probe);
            assert!(
                !world_api_available(probe),
                "{probe:?} must fall back to Unavailable"
            );
        }
    }

    #[test]
    fn runtime_probe_finds_the_world_api_on_this_host() {
        // Host-dependent by design: every supported dev/CI Mac runs macOS 11 or newer.
        assert_eq!(probe_world_api(), all_present());
    }

    #[test]
    fn accepts_only_the_named_world_main_frame_string_body() {
        assert_eq!(
            judge_script_message(facts()),
            Ok(r#"{"v":1,"kind":"popupSelfClose"}"#.to_string())
        );
    }

    #[test]
    fn rejects_a_message_from_another_world() {
        // The page world and the default client world have no name.
        let mut page_world = facts();
        page_world.message_world_name = None;
        assert_eq!(
            judge_script_message(page_world),
            Err(MessageRejection::ForeignWorld)
        );
        let mut other = facts();
        other.message_world_name = Some("another-world".into());
        assert_eq!(
            judge_script_message(other),
            Err(MessageRejection::ForeignWorld)
        );
        let mut empty = facts();
        empty.message_world_name = Some(String::new());
        assert_eq!(
            judge_script_message(empty),
            Err(MessageRejection::ForeignWorld)
        );
    }

    #[test]
    fn rejects_a_subframe_message_even_from_our_world() {
        let mut subframe = facts();
        subframe.is_main_frame = false;
        assert_eq!(
            judge_script_message(subframe),
            Err(MessageRejection::Subframe)
        );
    }

    #[test]
    fn rejects_non_string_bodies_and_other_handlers() {
        let mut object_body = facts();
        object_body.body = None;
        assert_eq!(
            judge_script_message(object_body),
            Err(MessageRejection::BodyNotString)
        );
        let mut other = facts();
        other.handler_name = "ipc".into();
        assert_eq!(
            judge_script_message(other),
            Err(MessageRejection::WrongHandler)
        );
    }

    #[test]
    fn body_extraction_takes_only_nsstring() {
        let text = NSString::from_str(r#"{"v":1}"#);
        assert_eq!(body_string(&text).as_deref(), Some(r#"{"v":1}"#));
        let object = NSObject::new();
        assert_eq!(body_string(&object), None);
    }

    #[test]
    fn world_results_serialise_like_page_eval() {
        assert_eq!(result_json(std::ptr::null_mut()), Ok(String::new()));
        let text = NSString::from_str("armed");
        let ptr = Retained::as_ptr(&text) as *mut AnyObject;
        assert_eq!(result_json(ptr), Ok("\"armed\"".to_string()));
        let object = NSObject::new();
        let ptr = Retained::as_ptr(&object) as *mut AnyObject;
        assert!(result_json(ptr).is_err());
    }
}
