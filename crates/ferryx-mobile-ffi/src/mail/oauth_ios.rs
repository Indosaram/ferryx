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
use objc2_ui_kit::{UIApplication, UISceneActivationState, UIWindow, UIWindowScene};

use crate::platform::on_main;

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

/// The window the user is looking at.
fn window(main: MainThreadMarker) -> Option<Retained<UIWindow>> {
    let windows: Vec<_> = UIApplication::sharedApplication(main)
        .connectedScenes()
        .iter()
        .filter_map(|scene| scene.downcast::<UIWindowScene>().ok())
        .filter_map(|scene| {
            let window = scene
                .keyWindow()
                .or_else(|| scene.windows().firstObject())?;
            let in_front = scene.activationState() == UISceneActivationState::ForegroundActive;
            Some((in_front, window))
        })
        .collect();
    let front = windows.iter().position(|(in_front, _)| *in_front);
    windows
        .into_iter()
        .nth(front.unwrap_or(0))
        .map(|(_, window)| window)
}

/// `done` gets the redirect URL, or `None` when the sheet was closed or never opened.
pub(super) fn present(
    url: String,
    scheme: String,
    done: impl FnOnce(Option<String>) + Send + 'static,
) {
    let done = Arc::new(Mutex::new(Some(done)));
    on_main(move |main| {
        let finish = move |redirect: Option<String>| {
            let done = done
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(done) = done {
                done(redirect);
            }
        };
        let Some(window) = window(main) else {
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
    });
}

/// Closes the sheet, if one is up.
pub(super) fn cancel() {
    on_main(|_| {
        let current = CURRENT.with(|current| current.borrow_mut().take());
        if let Some((session, _anchor)) = current {
            // SAFETY: called on the main thread, where the session was created.
            unsafe { session.cancel() };
        }
    });
}
