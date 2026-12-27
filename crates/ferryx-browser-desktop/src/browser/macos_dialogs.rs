//! macOS system webview: JavaScript `alert`, `confirm` and `prompt` for browser tabs.
//!
//! wry 0.55.1's `WryWebViewUIDelegate` implements none of WebKit's JavaScript panel methods, so
//! WKWebView shows nothing: `alert` returns at once, `confirm` returns `false` and `prompt`
//! returns `null`. Ferryx adds the three methods to wry's class (on the main thread, retried on
//! the next tab until the class is found). For a visible browser tab they present an `NSAlert`
//! sheet on the webview's window, titled with the frame's origin host; for any other webview
//! (Ferryx's own UI) they answer at once the way WebKit does without the methods.
//!
//! The sheet is modal for the whole Ferryx window, so a page may not hold it: a hidden tab's
//! dialogs are cancelled, and a tab that opens [`DIALOG_BURST`] dialogs within
//! [`DIALOG_WINDOW`], or whose user ticks the suppression checkbox (Chrome's "prevent this page
//! from creating additional dialogs"), has its dialogs cancelled until its next main-frame
//! navigation commits. Every path calls WebKit's completion handler exactly once.

use block2::{Block, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
use objc2::{ffi, msg_send, sel, MainThreadMarker};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSButton, NSControlStateValueOn, NSModalResponse,
    NSModalResponseCancel, NSResponder, NSTextField, NSView, NSWindow,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use objc2_web_kit::WKFrameInfo;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::CStr;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

/// Dialogs a tab may open within [`DIALOG_WINDOW`] before the rest are cancelled.
pub const DIALOG_BURST: usize = 3;
pub const DIALOG_WINDOW: Duration = Duration::from_secs(10);

/// A browser tab's dialog state. Main thread only.
struct TabDialogs {
    browser_id: String,
    budget: DialogBudget,
    open: Option<OpenSheet>,
}

/// The sheet a tab is showing, kept so closing the tab or its window can end it.
struct OpenSheet {
    alert: Retained<NSAlert>,
    window: Retained<NSWindow>,
}

impl OpenSheet {
    fn parent(&self) -> usize {
        Retained::as_ptr(&self.window) as usize
    }

    /// Ends the sheet; its handler answers the page with Cancel.
    fn cancel(self) {
        self.window
            .endSheet_returnCode(&self.alert.window(), NSModalResponseCancel);
    }
}

/// The tabs (WKWebView keys) whose open sheet is attached to `window`, from `(tab, parent)`
/// pairs.
pub fn tabs_on_window(open: impl IntoIterator<Item = (usize, usize)>, window: usize) -> Vec<usize> {
    open.into_iter()
        .filter(|(_, parent)| *parent == window)
        .map(|(tab, _)| tab)
        .collect()
}

type CommitImp = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, *mut AnyObject);

thread_local! {
    /// Browser tab webviews by WKWebView pointer. Main thread only.
    static TAB_VIEWS: RefCell<HashMap<usize, TabDialogs>> = RefCell::new(HashMap::new());
    static PANELS_ADDED: Cell<bool> = const { Cell::new(false) };
    static NAVIGATION_HOOKED: Cell<bool> = const { Cell::new(false) };
    /// wry's `webView:didCommitNavigation:`, called before Ferryx resets the tab's budget.
    static ORIGINAL_COMMIT: Cell<Option<CommitImp>> = const { Cell::new(None) };
}

/// A JavaScript panel WebKit asks the UI delegate to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt,
}

/// What the page receives when the panel closes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogAnswer {
    /// `alert` returned.
    Dismissed,
    /// `confirm` returned this value.
    Confirmed(bool),
    /// `prompt` returned this text, or `null`.
    Entered(Option<String>),
}

/// The answer for the button the user chose (`NSAlertFirstButtonReturn` is OK) and the prompt's
/// text. Any other response, including no sheet at all, is Cancel.
pub fn dialog_answer(
    kind: DialogKind,
    response: NSModalResponse,
    text: Option<&str>,
) -> DialogAnswer {
    let ok = response == NSAlertFirstButtonReturn;
    match kind {
        DialogKind::Alert => DialogAnswer::Dismissed,
        DialogKind::Confirm => DialogAnswer::Confirmed(ok),
        DialogKind::Prompt => {
            DialogAnswer::Entered(ok.then(|| text.unwrap_or_default().to_string()))
        }
    }
}

/// The answer when no sheet is shown.
pub fn cancelled(kind: DialogKind) -> DialogAnswer {
    dialog_answer(kind, NSModalResponseCancel, None)
}

/// Whether a tab's dialog is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// Show the sheet; `offer_suppression` adds the "don't show again" checkbox, which Chrome
    /// offers from a page's second dialog on.
    Show {
        offer_suppression: bool,
    },
    Cancel,
}

/// The decision for a tab that is `hidden`, is `suppressed`, and showed `recent` dialogs within
/// [`DIALOG_WINDOW`].
pub fn dialog_gate(hidden: bool, suppressed: bool, recent: usize) -> Gate {
    if hidden || suppressed || recent >= DIALOG_BURST {
        Gate::Cancel
    } else {
        Gate::Show {
            offer_suppression: recent > 0,
        }
    }
}

/// A tab's recent dialogs and whether they are suppressed until the next navigation.
#[derive(Debug, Default)]
pub struct DialogBudget {
    shown: Vec<Instant>,
    suppressed: bool,
}

impl DialogBudget {
    /// Decides a dialog opened at `now`. A shown dialog is counted; a burst past the limit
    /// suppresses the tab. A hidden tab's dialog is cancelled without either.
    pub fn admit(&mut self, now: Instant, hidden: bool) -> Gate {
        self.shown
            .retain(|at| now.saturating_duration_since(*at) < DIALOG_WINDOW);
        let gate = dialog_gate(hidden, self.suppressed, self.shown.len());
        match gate {
            Gate::Show { .. } => self.shown.push(now),
            Gate::Cancel if !hidden => self.suppressed = true,
            Gate::Cancel => {}
        }
        gate
    }

    /// The user ticked the suppression checkbox.
    pub fn suppress(&mut self) {
        self.suppressed = true;
    }

    /// A main-frame navigation committed: the new page starts with a full budget.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The sheet's title: the host of the frame that opened it, so a page cannot pose as Ferryx or
/// as another site. A page with no host (`file:`, `about:blank`) is named by its scheme.
pub fn dialog_title(protocol: &str, host: &str) -> String {
    if !host.is_empty() {
        host.to_string()
    } else if !protocol.is_empty() {
        format!("{protocol}: page")
    } else {
        "This page".to_string()
    }
}

/// One WKUIDelegate method Ferryx adds: its selector and Objective-C type encoding
/// (return, self, _cmd, then one argument per selector part). objc2-web-kit declares these as
/// (WKWebView*, NSString*, [NSString*,] WKFrameInfo*, block) returning void.
pub struct PanelMethod {
    pub kind: DialogKind,
    pub selector: &'static CStr,
    pub types: &'static CStr,
}

pub const PANEL_METHODS: [PanelMethod; 3] = [
    PanelMethod {
        kind: DialogKind::Alert,
        selector: c"webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:",
        types: c"v@:@@@@?",
    },
    PanelMethod {
        kind: DialogKind::Confirm,
        selector: c"webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:",
        types: c"v@:@@@@?",
    },
    PanelMethod {
        kind: DialogKind::Prompt,
        selector: c"webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:",
        types: c"v@:@@@@@?",
    },
];

/// `webView:didCommitNavigation:` (WKWebView*, WKNavigation*) returning void.
pub const COMMIT_TYPES: &CStr = c"v@:@@";

type AlertImp = unsafe extern "C-unwind" fn(
    *mut AnyObject,
    Sel,
    *mut AnyObject,
    *mut NSString,
    *mut WKFrameInfo,
    *mut Block<dyn Fn()>,
);
type ConfirmImp = unsafe extern "C-unwind" fn(
    *mut AnyObject,
    Sel,
    *mut AnyObject,
    *mut NSString,
    *mut WKFrameInfo,
    *mut Block<dyn Fn(Bool)>,
);
type PromptImp = unsafe extern "C-unwind" fn(
    *mut AnyObject,
    Sel,
    *mut AnyObject,
    *mut NSString,
    *mut NSString,
    *mut WKFrameInfo,
    *mut Block<dyn Fn(*mut NSString)>,
);

fn implementation(kind: DialogKind) -> Imp {
    // SAFETY: each function has exactly the Objective-C signature its `PANEL_METHODS` entry
    // encodes, and the runtime calls it only through that selector.
    unsafe {
        match kind {
            DialogKind::Alert => std::mem::transmute::<AlertImp, Imp>(alert_panel),
            DialogKind::Confirm => std::mem::transmute::<ConfirmImp, Imp>(confirm_panel),
            DialogKind::Prompt => std::mem::transmute::<PromptImp, Imp>(prompt_panel),
        }
    }
}

/// Adds the panel methods to the class of `webview`'s UI delegate. False when the webview has
/// no UI delegate yet, so the next tab tries again.
fn add_panel_methods(webview: &AnyObject) -> bool {
    let Some(class) = crate::browser::site_permissions::macos::ui_delegate_class(webview) else {
        tracing::warn!(
            "the browser webview has no UI delegate: JavaScript dialogs stay silent for now"
        );
        return false;
    };
    for method in &PANEL_METHODS {
        let selector = Sel::register(method.selector);
        // SAFETY: the class is a registered Objective-C class, the implementation matches the
        // type encoding, and both strings are 'static.
        let added = unsafe {
            ffi::class_addMethod(
                class as *const AnyClass as *mut AnyClass,
                selector,
                implementation(method.kind),
                method.types.as_ptr(),
            )
        };
        if !added.as_bool() {
            tracing::warn!(selector = ?method.selector, "wry's UI delegate already has this JavaScript panel method; left as is");
        }
    }
    true
}

/// Sets `webview`'s UI delegate again. WebKit caches which methods the delegate answers when it
/// is set (`setUIDelegate:`), so the panel methods added after wry set it stay unseen until
/// then. The webview holds the delegate weakly; wry keeps its own strong reference.
fn refresh_ui_delegate(webview: &AnyObject) {
    // SAFETY: `webview` is a live WKWebView, and `UIDelegate` is a property read that returns
    // nil or an object.
    let delegate: *mut AnyObject = unsafe { msg_send![webview, UIDelegate] };
    if delegate.is_null() {
        return;
    }
    // SAFETY: `delegate` is the webview's live delegate, set back unchanged.
    unsafe {
        let _: () = msg_send![webview, setUIDelegate: null_mut::<AnyObject>()];
        let _: () = msg_send![webview, setUIDelegate: delegate];
    }
}

/// Chains Ferryx's budget reset after wry's `webView:didCommitNavigation:`. WKNavigationDelegate
/// reports main-frame navigations only. False when the webview has no navigation delegate yet.
fn hook_navigation(webview: &AnyObject) -> bool {
    // SAFETY: `webview` is a live WKWebView, and `navigationDelegate` is a property read that
    // returns nil or an object.
    let delegate: *mut AnyObject = unsafe { msg_send![webview, navigationDelegate] };
    // SAFETY: a non-null delegate is a live Objective-C object for the duration of the call.
    let Some(class) = (unsafe { delegate.as_ref() }).map(|delegate| delegate.class()) else {
        tracing::warn!("the browser webview has no navigation delegate: dialog suppression lasts until the tab closes");
        return false;
    };
    let replacement: CommitImp = did_commit_navigation;
    // SAFETY: `did_commit_navigation` has the selector's signature, encoded by `COMMIT_TYPES`.
    let imp = unsafe { std::mem::transmute::<CommitImp, Imp>(replacement) };
    let selector = sel!(webView:didCommitNavigation:);
    match class.instance_method(selector) {
        Some(method) if method.implementation() as usize == imp as usize => {}
        Some(method) => {
            // SAFETY: the replacement has the method's signature and calls the original first.
            let original = unsafe { method.set_implementation(imp) };
            // SAFETY: `original` is the IMP of this selector, so it has `CommitImp`'s signature.
            ORIGINAL_COMMIT.set(Some(unsafe {
                std::mem::transmute::<Imp, CommitImp>(original)
            }));
        }
        None => {
            // SAFETY: as in `add_panel_methods`.
            unsafe {
                ffi::class_addMethod(
                    class as *const AnyClass as *mut AnyClass,
                    selector,
                    imp,
                    COMMIT_TYPES.as_ptr(),
                );
            }
        }
    }
    true
}

/// Shows a browser tab's JavaScript dialogs as sheets. Main thread, after creation.
pub fn install<R: tauri::Runtime>(webview: &tauri::Webview<R>, browser_id: &str) {
    let browser_id = browser_id.to_string();
    let result = webview.with_webview(move |platform| {
        let view = platform.inner() as *mut AnyObject;
        // SAFETY: `view` is the live WKWebView wry hands to `with_webview` on the main thread.
        if let Some(webview) = unsafe { view.as_ref() } {
            if !PANELS_ADDED.get() {
                PANELS_ADDED.set(add_panel_methods(webview));
            }
            if PANELS_ADDED.get() {
                refresh_ui_delegate(webview);
            }
            if !NAVIGATION_HOOKED.get() {
                NAVIGATION_HOOKED.set(hook_navigation(webview));
            }
        }
        TAB_VIEWS.with_borrow_mut(|tabs| {
            tabs.entry(view as usize)
                .or_insert_with(|| TabDialogs {
                    browser_id: String::new(),
                    budget: DialogBudget::default(),
                    open: None,
                })
                .browser_id = browser_id;
        });
    });
    if let Err(error) = result {
        tracing::warn!(%error, "could not hook the browser tab's JavaScript dialogs; they stay silent");
    }
}

/// Forgets a closed tab's webview and ends its open sheet, which answers the page with Cancel.
/// Main thread.
pub fn forget_browser(browser_id: &str) {
    let open: Vec<OpenSheet> = TAB_VIEWS.with_borrow_mut(|tabs| {
        let mut open = Vec::new();
        tabs.retain(|_, tab| {
            if tab.browser_id != browser_id {
                return true;
            }
            open.extend(tab.open.take());
            false
        });
        open
    });
    for sheet in open {
        sheet.cancel();
    }
}

/// Whether any tab shows a sheet now. The destroy hook asks first, so a window that never had
/// one is not asked for its `NSWindow` (tauri's mock runtime has none behind it). Main thread.
pub fn any_sheet_open() -> bool {
    TAB_VIEWS.with_borrow(|tabs| tabs.values().any(|tab| tab.open.is_some()))
}

/// A Ferryx window is being destroyed: ends the sheets on it with Cancel, so WebKit's handlers
/// still run once. `window` is the `NSWindow` pointer. Main thread.
pub fn forget_window(window: usize) {
    let open: Vec<OpenSheet> = TAB_VIEWS.with_borrow_mut(|tabs| {
        let parents = tabs
            .iter()
            .filter_map(|(tab, dialogs)| Some((*tab, dialogs.open.as_ref()?.parent())));
        tabs_on_window(parents.collect::<Vec<_>>(), window)
            .into_iter()
            .filter_map(|tab| tabs.get_mut(&tab)?.open.take())
            .collect()
    });
    for sheet in open {
        sheet.cancel();
    }
}

/// WebKit's completion handler, called exactly once by [`Completion::finish`].
enum Completion {
    Alert(RcBlock<dyn Fn()>),
    Confirm(RcBlock<dyn Fn(Bool)>),
    Prompt(RcBlock<dyn Fn(*mut NSString)>),
}

impl Completion {
    fn kind(&self) -> DialogKind {
        match self {
            Self::Alert(_) => DialogKind::Alert,
            Self::Confirm(_) => DialogKind::Confirm,
            Self::Prompt(_) => DialogKind::Prompt,
        }
    }

    fn finish(self, answer: DialogAnswer) {
        match self {
            Self::Alert(handler) => handler.call(()),
            Self::Confirm(handler) => {
                handler.call((Bool::new(answer == DialogAnswer::Confirmed(true)),));
            }
            Self::Prompt(handler) => match answer {
                DialogAnswer::Entered(Some(text)) => {
                    let text = NSString::from_str(&text);
                    handler.call((Retained::as_ptr(&text) as *mut NSString,));
                }
                _ => handler.call((null_mut(),)),
            },
        }
    }

    fn cancel(self) {
        let kind = self.kind();
        self.finish(cancelled(kind));
    }
}

/// `frame`'s origin host as the sheet title.
fn frame_title(frame: *mut WKFrameInfo) -> String {
    // SAFETY: WebKit passes a live frame info for the duration of the call, and its security
    // origin is a non-null property.
    let parts = unsafe { frame.as_ref() }.map(|frame| unsafe {
        let origin = frame.securityOrigin();
        (origin.protocol().to_string(), origin.host().to_string())
    });
    let (protocol, host) = parts.unwrap_or_default();
    dialog_title(&protocol, &host)
}

/// Presents the panel for a visible tab webview within its budget, or answers Cancel at once.
fn present(
    webview: *mut AnyObject,
    message: *mut NSString,
    default_text: *mut NSString,
    frame: *mut WKFrameInfo,
    completion: Completion,
) {
    let kind = completion.kind();
    let key = webview as usize;
    let Some(mtm) = MainThreadMarker::new() else {
        return completion.cancel();
    };
    // SAFETY: a WKWebView is an NSView, live for the duration of the call.
    let Some(view) = (unsafe { (webview as *const NSView).as_ref() }) else {
        return completion.cancel();
    };
    let Some(window) = view.window() else {
        return completion.cancel();
    };
    let hidden = view.isHiddenOrHasHiddenAncestor();
    let gate = TAB_VIEWS.with_borrow_mut(|tabs| match tabs.get_mut(&key) {
        // Not a browser tab (Ferryx's own UI): what WebKit does without the method.
        None => Gate::Cancel,
        Some(tab) if tab.open.is_some() => Gate::Cancel,
        Some(tab) => tab.budget.admit(Instant::now(), hidden),
    });
    let Gate::Show { offer_suppression } = gate else {
        return completion.cancel();
    };

    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(&frame_title(frame)));
    // SAFETY: WebKit passes a live (possibly nil) message string for the duration of the call.
    if let Some(message) = unsafe { message.as_ref() } {
        alert.setInformativeText(message);
    }
    // With no button added, AppKit adds its own localized OK. AppKit has no public localized
    // Cancel, so the two-button panels spell both titles.
    if kind != DialogKind::Alert {
        alert.addButtonWithTitle(&NSString::from_str("OK"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
    }
    alert.setShowsSuppressionButton(offer_suppression);
    let suppression: Option<Retained<NSButton>> = offer_suppression
        .then(|| alert.suppressionButton())
        .flatten();
    let field = (kind == DialogKind::Prompt).then(|| {
        // SAFETY: WebKit passes a live (possibly nil) default text for the duration of the call.
        let initial = unsafe { default_text.as_ref() }
            .map(|text| text.to_string())
            .unwrap_or_default();
        let field = NSTextField::textFieldWithString(&NSString::from_str(&initial), mtm);
        field.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(300.0, 24.0),
        ));
        let view: &NSView = &field;
        alert.setAccessoryView(Some(view));
        field
    });

    let pending = Cell::new(Some(completion));
    let reply_field = field.clone();
    let on_end = RcBlock::new(move |response: NSModalResponse| {
        let suppress = suppression
            .as_ref()
            .is_some_and(|button| button.state() == NSControlStateValueOn);
        TAB_VIEWS.with_borrow_mut(|tabs| {
            if let Some(tab) = tabs.get_mut(&key) {
                tab.open = None;
                if suppress {
                    tab.budget.suppress();
                }
            }
        });
        if let Some(completion) = pending.take() {
            let text = reply_field
                .as_ref()
                .map(|field| field.stringValue().to_string());
            completion.finish(dialog_answer(kind, response, text.as_deref()));
        }
    });
    TAB_VIEWS.with_borrow_mut(|tabs| {
        if let Some(tab) = tabs.get_mut(&key) {
            tab.open = Some(OpenSheet {
                alert: alert.clone(),
                window: window.clone(),
            });
        }
    });
    alert.beginSheetModalForWindow_completionHandler(&window, Some(&*on_end));
    if let Some(field) = &field {
        let responder: &NSResponder = field;
        alert.window().makeFirstResponder(Some(responder));
    }
}

unsafe extern "C-unwind" fn did_commit_navigation(
    this: *mut AnyObject,
    cmd: Sel,
    webview: *mut AnyObject,
    navigation: *mut AnyObject,
) {
    if let Some(original) = ORIGINAL_COMMIT.get() {
        // SAFETY: `original` is wry's implementation of this selector, called with WebKit's own
        // arguments.
        unsafe { original(this, cmd, webview, navigation) };
    }
    TAB_VIEWS.with_borrow_mut(|tabs| {
        if let Some(tab) = tabs.get_mut(&(webview as usize)) {
            tab.budget.reset();
        }
    });
}

unsafe extern "C-unwind" fn alert_panel(
    _this: *mut AnyObject,
    _cmd: Sel,
    webview: *mut AnyObject,
    message: *mut NSString,
    frame: *mut WKFrameInfo,
    handler: *mut Block<dyn Fn()>,
) {
    // SAFETY: WebKit passes a live completion block for the duration of the call.
    let Some(handler) = (unsafe { handler.as_ref() }) else {
        return;
    };
    present(
        webview,
        message,
        null_mut(),
        frame,
        Completion::Alert(handler.copy()),
    );
}

unsafe extern "C-unwind" fn confirm_panel(
    _this: *mut AnyObject,
    _cmd: Sel,
    webview: *mut AnyObject,
    message: *mut NSString,
    frame: *mut WKFrameInfo,
    handler: *mut Block<dyn Fn(Bool)>,
) {
    // SAFETY: WebKit passes a live completion block for the duration of the call.
    let Some(handler) = (unsafe { handler.as_ref() }) else {
        return;
    };
    present(
        webview,
        message,
        null_mut(),
        frame,
        Completion::Confirm(handler.copy()),
    );
}

unsafe extern "C-unwind" fn prompt_panel(
    _this: *mut AnyObject,
    _cmd: Sel,
    webview: *mut AnyObject,
    prompt: *mut NSString,
    default_text: *mut NSString,
    frame: *mut WKFrameInfo,
    handler: *mut Block<dyn Fn(*mut NSString)>,
) {
    // SAFETY: WebKit passes a live completion block for the duration of the call.
    let Some(handler) = (unsafe { handler.as_ref() }) else {
        return;
    };
    present(
        webview,
        prompt,
        default_text,
        frame,
        Completion::Prompt(handler.copy()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::encode::Encoding;

    /// Re-setting the UI delegate clears it, then sets the same delegate back, so WebKit
    /// re-reads the methods added to its class.
    #[test]
    fn refreshing_the_ui_delegate_sets_it_again() {
        use objc2::runtime::ClassBuilder;
        use std::sync::atomic::{AtomicPtr, Ordering};
        use std::sync::Mutex;

        static DELEGATE: AtomicPtr<AnyObject> = AtomicPtr::new(null_mut());
        static SET: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        unsafe extern "C-unwind" fn get(_this: &AnyObject, _cmd: Sel) -> *mut AnyObject {
            DELEGATE.load(Ordering::SeqCst)
        }
        unsafe extern "C-unwind" fn set(_this: &AnyObject, _cmd: Sel, delegate: *mut AnyObject) {
            SET.lock().unwrap().push(delegate as usize);
        }

        let pid = std::process::id();
        let delegate_name = std::ffi::CString::new(format!("FerryxUIDelegateProbe{pid}")).unwrap();
        let delegate_class = ClassBuilder::new(&delegate_name, objc2::class!(NSObject))
            .unwrap()
            .register();
        let view_name = std::ffi::CString::new(format!("FerryxUIViewProbe{pid}")).unwrap();
        let mut view_class = ClassBuilder::new(&view_name, objc2::class!(NSObject)).unwrap();
        // SAFETY: the IMPs match the getter and setter signatures.
        unsafe {
            view_class.add_method(
                sel!(UIDelegate),
                get as unsafe extern "C-unwind" fn(_, _) -> _,
            );
            view_class.add_method(
                sel!(setUIDelegate:),
                set as unsafe extern "C-unwind" fn(_, _, _),
            );
        }
        let view_class = view_class.register();
        // SAFETY: both are plain NSObject subclasses.
        let delegate: Retained<AnyObject> = unsafe { msg_send![delegate_class, new] };
        let view: Retained<AnyObject> = unsafe { msg_send![view_class, new] };

        refresh_ui_delegate(&view);
        assert!(
            SET.lock().unwrap().is_empty(),
            "no delegate: nothing to set again"
        );

        DELEGATE.store(
            Retained::as_ptr(&delegate) as *mut AnyObject,
            Ordering::SeqCst,
        );
        refresh_ui_delegate(&view);
        let delegate_ptr = Retained::as_ptr(&delegate) as usize;
        assert_eq!(
            *SET.lock().unwrap(),
            vec![0, delegate_ptr],
            "cleared, then the same delegate set again"
        );
    }

    /// The encoding of a void method taking `objects` object arguments, then a block if `block`.
    fn void_method_encoding(objects: usize, block: bool) -> String {
        let mut types = format!("{}{}{}", Encoding::Void, Encoding::Object, Encoding::Sel);
        for _ in 0..objects {
            types.push_str(&Encoding::Object.to_string());
        }
        if block {
            types.push_str(&Encoding::Block.to_string());
        }
        types
    }

    #[test]
    fn panel_encodings_match_their_selectors() {
        for method in &PANEL_METHODS {
            let selector = method.selector.to_str().unwrap();
            let arguments = selector.matches(':').count();
            assert!(selector.ends_with(":completionHandler:"), "{selector}");
            // Every argument but the trailing completion block is an object.
            assert_eq!(
                method.types.to_str().unwrap(),
                void_method_encoding(arguments - 1, true),
                "{selector}"
            );
        }
        let kinds: Vec<_> = PANEL_METHODS.iter().map(|method| method.kind).collect();
        assert_eq!(
            kinds,
            vec![DialogKind::Alert, DialogKind::Confirm, DialogKind::Prompt]
        );
        assert_eq!(PANEL_METHODS[2].types.to_str().unwrap(), "v@:@@@@@?");
        assert_eq!(
            COMMIT_TYPES.to_str().unwrap(),
            void_method_encoding(2, false)
        );
    }

    #[test]
    fn titles_name_the_frame_host() {
        assert_eq!(dialog_title("https", "shop.test"), "shop.test");
        assert_eq!(dialog_title("file", ""), "file: page");
        assert_eq!(dialog_title("", ""), "This page");
    }

    #[test]
    fn answers_follow_the_chosen_button() {
        let ok = NSAlertFirstButtonReturn;
        let cancel = ok + 1;
        assert_eq!(
            dialog_answer(DialogKind::Alert, ok, None),
            DialogAnswer::Dismissed
        );
        assert_eq!(
            dialog_answer(DialogKind::Confirm, ok, None),
            DialogAnswer::Confirmed(true)
        );
        assert_eq!(
            dialog_answer(DialogKind::Confirm, cancel, None),
            DialogAnswer::Confirmed(false)
        );
        assert_eq!(
            dialog_answer(DialogKind::Prompt, ok, Some("typed")),
            DialogAnswer::Entered(Some("typed".into()))
        );
        assert_eq!(
            dialog_answer(DialogKind::Prompt, ok, None),
            DialogAnswer::Entered(Some(String::new()))
        );
        assert_eq!(
            dialog_answer(DialogKind::Prompt, cancel, Some("typed")),
            DialogAnswer::Entered(None)
        );
        // A sheet ended by closing its tab.
        assert_eq!(
            dialog_answer(DialogKind::Prompt, NSModalResponseCancel, Some("typed")),
            DialogAnswer::Entered(None)
        );
    }

    #[test]
    fn without_a_sheet_every_panel_cancels() {
        assert_eq!(cancelled(DialogKind::Alert), DialogAnswer::Dismissed);
        assert_eq!(
            cancelled(DialogKind::Confirm),
            DialogAnswer::Confirmed(false)
        );
        assert_eq!(cancelled(DialogKind::Prompt), DialogAnswer::Entered(None));
    }

    #[test]
    fn the_gate_cancels_hidden_suppressed_and_bursting_tabs() {
        assert_eq!(
            dialog_gate(false, false, 0),
            Gate::Show {
                offer_suppression: false
            }
        );
        assert_eq!(
            dialog_gate(false, false, 1),
            Gate::Show {
                offer_suppression: true
            }
        );
        assert_eq!(
            dialog_gate(false, false, DIALOG_BURST - 1),
            Gate::Show {
                offer_suppression: true
            }
        );
        assert_eq!(dialog_gate(false, false, DIALOG_BURST), Gate::Cancel);
        assert_eq!(dialog_gate(true, false, 0), Gate::Cancel);
        assert_eq!(dialog_gate(false, true, 0), Gate::Cancel);
    }

    #[test]
    fn a_burst_suppresses_the_tab_until_navigation() {
        let start = Instant::now();
        let mut budget = DialogBudget::default();
        for second in 0..DIALOG_BURST as u64 {
            assert!(matches!(
                budget.admit(start + Duration::from_secs(second), false),
                Gate::Show { .. }
            ));
        }
        assert_eq!(
            budget.admit(start + Duration::from_secs(3), false),
            Gate::Cancel
        );
        // Suppression outlasts the window.
        assert_eq!(
            budget.admit(start + Duration::from_secs(60), false),
            Gate::Cancel
        );
        budget.reset();
        assert_eq!(
            budget.admit(start + Duration::from_secs(61), false),
            Gate::Show {
                offer_suppression: false
            }
        );
    }

    #[test]
    fn dialogs_spread_past_the_window_keep_showing() {
        let start = Instant::now();
        let mut budget = DialogBudget::default();
        for step in 0..10u64 {
            let at = start + DIALOG_WINDOW * step as u32 / 2;
            assert!(
                matches!(budget.admit(at, false), Gate::Show { .. }),
                "step {step}"
            );
        }
    }

    #[test]
    fn hidden_dialogs_neither_count_nor_suppress() {
        let start = Instant::now();
        let mut budget = DialogBudget::default();
        for _ in 0..5 {
            assert_eq!(budget.admit(start, true), Gate::Cancel);
        }
        assert_eq!(
            budget.admit(start, false),
            Gate::Show {
                offer_suppression: false
            }
        );
    }

    #[test]
    fn the_suppression_checkbox_cancels_later_dialogs() {
        let start = Instant::now();
        let mut budget = DialogBudget::default();
        assert!(matches!(budget.admit(start, false), Gate::Show { .. }));
        budget.suppress();
        assert_eq!(budget.admit(start + DIALOG_WINDOW * 2, false), Gate::Cancel);
    }

    #[test]
    fn only_sheets_on_the_destroyed_window_are_selected() {
        let open = [(10, 1), (11, 2), (12, 1)];
        let mut on_first = tabs_on_window(open, 1);
        on_first.sort();
        assert_eq!(on_first, vec![10, 12]);
        assert_eq!(tabs_on_window(open, 2), vec![11]);
        assert!(tabs_on_window(open, 3).is_empty());
        assert!(tabs_on_window([], 1).is_empty());
    }
}
