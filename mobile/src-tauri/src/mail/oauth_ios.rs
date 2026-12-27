//! `ASWebAuthenticationSession`: the provider page in a system sheet that hands the redirect for
//! the app's scheme back to this session only.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_authentication_services::{
    ASWebAuthenticationPresentationContextProviding, ASWebAuthenticationSession,
};
use objc2_foundation::{NSError, NSString, NSURL};
use objc2_ui_kit::{UIViewController, UIWindow};

define_class!(
    // SAFETY: NSObject has no subclassing requirements.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Retained<UIWindow>]
    struct Anchor;

    unsafe impl NSObjectProtocol for Anchor {}

    unsafe impl ASWebAuthenticationPresentationContextProviding for Anchor {}

    impl Anchor {
        // The bindings declare this protocol method for macOS only.
        #[unsafe(method_id(presentationAnchorForWebAuthenticationSession:))]
        fn anchor(&self, _session: &ASWebAuthenticationSession) -> Retained<UIWindow> {
            self.ivars().clone()
        }
    }
);

impl Anchor {
    fn new(main: MainThreadMarker, window: Retained<UIWindow>) -> Retained<Self> {
        let this = Self::alloc(main).set_ivars(window);
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    /// The session and its anchor, which the session holds weakly. Main thread only.
    static CURRENT: RefCell<Option<(Retained<ASWebAuthenticationSession>, Retained<Anchor>)>> =
        const { RefCell::new(None) };
}

/// `done` gets the redirect URL, or `None` when the sheet was closed or never opened.
pub(super) fn present(
    window: &tauri::WebviewWindow,
    url: String,
    scheme: String,
    done: impl FnOnce(Option<String>) + Send + 'static,
) -> Result<(), String> {
    let done = Arc::new(Mutex::new(Some(done)));
    window
        .with_webview(move |webview| {
            let answered = Arc::clone(&done);
            let finish = move |redirect: Option<String>| {
                let done = answered
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(done) = done {
                    done(redirect);
                }
            };
            // `with_webview` runs on the main thread.
            let Some(main) = MainThreadMarker::new() else {
                return finish(None);
            };
            let controller = webview.view_controller();
            if controller.is_null() {
                return finish(None);
            }
            // SAFETY: the pointer is the live UIViewController Tauri owns for this window.
            let controller: &UIViewController =
                unsafe { &*(controller as *const UIViewController) };
            let Some(window) = controller.view().and_then(|view| view.window()) else {
                return finish(None);
            };
            let Some(url) = NSURL::URLWithString(&NSString::from_str(&url)) else {
                return finish(None);
            };
            let completed = finish.clone();
            let handler = RcBlock::new(move |redirect: *mut NSURL, _error: *mut NSError| {
                // SAFETY: the session passes a URL or null.
                let redirect = unsafe { redirect.as_ref() }
                    .and_then(|url| url.absoluteString())
                    .map(|url| url.to_string());
                completed(redirect);
            });
            // SAFETY: the block matches the completion handler type and the session copies it.
            // The replacement initializer needs iOS 17.4; the app supports 15.
            #[allow(deprecated)]
            let session = unsafe {
                ASWebAuthenticationSession::initWithURL_callbackURLScheme_completionHandler(
                    ASWebAuthenticationSession::alloc(),
                    &url,
                    Some(&NSString::from_str(&scheme)),
                    &*handler as *const _ as *mut _,
                )
            };
            let anchor = Anchor::new(main, window);
            // SAFETY: the anchor outlives the session; both are kept in CURRENT.
            let started = unsafe {
                session.setPresentationContextProvider(Some(ProtocolObject::from_ref(&*anchor)));
                session.start()
            };
            if started {
                CURRENT.with(|current| *current.borrow_mut() = Some((session, anchor)));
            } else {
                finish(None);
            }
        })
        .map_err(|error| format!("the sign-in sheet did not open: {error}"))
}

/// Closes the sheet, if one is up.
pub(super) fn cancel(app: &tauri::AppHandle) {
    let scheduled = app.run_on_main_thread(|| {
        let current = CURRENT.with(|current| current.borrow_mut().take());
        if let Some((session, _anchor)) = current {
            // SAFETY: called on the main thread, where the session was created.
            unsafe { session.cancel() };
        }
    });
    if let Err(error) = scheduled {
        eprintln!("the sign-in sheet was not closed: {error}");
    }
}
