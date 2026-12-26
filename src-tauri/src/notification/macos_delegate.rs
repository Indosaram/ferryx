//! macOS `UNUserNotificationCenter` click & presentation delegate.
//!
//! The notification center holds its delegate *weakly*, so the app keeps the
//! sole strong reference alive for the process lifetime through managed state.
//! Delegate callbacks arrive on a background GCD queue, so this class is not
//! main-thread-only; it only touches the thread-safe activation queue and the
//! completion handler, never AppKit.

use super::activation::{route_activation, ActivationAction, NotificationActivations};
use super::macos_submission::{
    ATTENTION_KEY_USER_INFO_KEY, PRESENT_IN_FOREGROUND_KEY, TARGET_USER_INFO_KEY,
};
use block2::DynBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};
use objc2_user_notifications::{
    UNNotificationContent, UNNotificationDefaultActionIdentifier,
    UNNotificationPresentationOptions, UNNotificationResponse, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use std::sync::Arc;

pub struct DelegateIvars {
    activations: Arc<NotificationActivations>,
}

define_class!(
    // SAFETY:
    // - NSObject has no subclassing requirements.
    // - FerryxNotificationDelegate does not implement Drop.
    // - Callbacks run on a background queue and touch only the thread-safe
    //   activation queue, so the class is intentionally not MainThreadOnly.
    #[unsafe(super(NSObject))]
    #[name = "FerryxNotificationDelegate"]
    #[ivars = DelegateIvars]
    pub struct FerryxNotificationDelegate;

    unsafe impl NSObjectProtocol for FerryxNotificationDelegate {}

    unsafe impl UNUserNotificationCenterDelegate for FerryxNotificationDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &UNUserNotificationCenter,
            notification: &objc2_user_notifications::UNNotification,
            completion_handler: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            let content = notification.request().content();
            let options = presentation_options_for_content(&content);
            completion_handler.call((options,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive_response(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion_handler: &DynBlock<dyn Fn()>,
        ) {
            self.handle_response(response);
            // The OS requires the completion handler be called exactly once,
            // even when we ignore the response.
            completion_handler.call(());
        }
    }
);

impl FerryxNotificationDelegate {
    pub(super) fn new(activations: Arc<NotificationActivations>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars { activations });
        // SAFETY: `this` is a freshly allocated, ivars-initialized instance of
        // this class; `init` on NSObject is always valid and returns the same
        // (now initialized) instance.
        unsafe { msg_send![super(this), init] }
    }

    fn handle_response(&self, response: &UNNotificationResponse) {
        let action = classify_action(&response.actionIdentifier());
        let content = response.notification().request().content();
        route_from_content(self.ivars().activations.as_ref(), action, &content);
    }
}

/// Decision 1-A: read `ferryx.present_in_foreground` (`"banner_sound" | "banner_silent" | "none"`)
/// off `UNNotificationContent.userInfo` so foregrounded test probes, remote mic alerts, and
/// background-tab/window alerts present visibly while Ferryx is frontmost.
pub(crate) fn presentation_options_for_content(
    content: &UNNotificationContent,
) -> UNNotificationPresentationOptions {
    let key = NSString::from_str(PRESENT_IN_FOREGROUND_KEY);
    let mode = content
        .userInfo()
        .objectForKey(&key)
        .and_then(|obj| obj.downcast::<NSString>().ok())
        .map(|s| s.to_string());
    match mode.as_deref() {
        Some("banner_sound") => {
            UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound
        }
        Some("banner_silent") => {
            UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List
        }
        _ => UNNotificationPresentationOptions::empty(),
    }
}

/// Map an action identifier to our default-vs-dismiss decision.
fn classify_action(identifier: &NSString) -> ActivationAction {
    // SAFETY: `UNNotificationDefaultActionIdentifier` is an immutable framework
    // global string constant, valid for the process lifetime; `isEqual:`
    // borrows it only for the comparison.
    let default_id = unsafe { UNNotificationDefaultActionIdentifier };
    if identifier.isEqual(Some(default_id)) {
        ActivationAction::Default
    } else {
        ActivationAction::Dismiss
    }
}

/// Production routing path shared by the delegate callback and its tests.
fn route_from_content(
    queue: &NotificationActivations,
    action: ActivationAction,
    content: &UNNotificationContent,
) -> bool {
    if action != ActivationAction::Default {
        return false;
    }
    let key = NSString::from_str(TARGET_USER_INFO_KEY);
    let raw = content
        .userInfo()
        .objectForKey(&key)
        .and_then(|obj| obj.downcast::<NSString>().ok())
        .map(|s| s.to_string());
    let attention_key_ns = NSString::from_str(ATTENTION_KEY_USER_INFO_KEY);
    let raw_attention_key = content
        .userInfo()
        .objectForKey(&attention_key_ns)
        .and_then(|obj| obj.downcast::<NSString>().ok())
        .map(|s| s.to_string());
    route_activation(queue, action, raw.as_deref(), raw_attention_key.as_deref())
}

/// Install the delegate on the shared notification center and keep the strong
/// reference alive by handing it back to the caller (managed app state).
pub(super) fn install_delegate(
    activations: Arc<NotificationActivations>,
) -> Retained<FerryxNotificationDelegate> {
    let delegate = FerryxNotificationDelegate::new(activations);
    let proto = ProtocolObject::from_ref(&*delegate);
    if objc2::exception::catch(std::panic::AssertUnwindSafe(|| {
        UNUserNotificationCenter::currentNotificationCenter().setDelegate(Some(proto));
    }))
    .is_err()
    {
        tracing::error!(
            "failed to install UNUserNotificationCenter delegate; notification clicks will not route"
        );
    }
    delegate
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::activation::NotificationActivation;
    use crate::notification::macos_submission::test_support::native_content_for_test;
    use crate::notification::model::NotificationContent;
    use ferryx_notify::{AttentionKey, BannerContent, NavigationTarget, SystemNoticeKind};

    fn content_for(
        target: Option<NavigationTarget>,
        present_in_foreground: bool,
        sound: bool,
    ) -> Retained<UNNotificationContent> {
        let key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-1".into(),
        };
        let content = NotificationContent::from_banner(
            &key,
            &BannerContent {
                title: "Claude".into(),
                body: "ws".into(),
                target,
                prompt_action: None,
            },
            present_in_foreground,
            sound,
        );
        let mutable = native_content_for_test(&content);
        Retained::into_super(mutable)
    }

    #[test]
    fn will_present_options_follow_foreground_flag() {
        let banner_sound = presentation_options_for_content(&content_for(None, true, true));
        assert!(banner_sound.contains(UNNotificationPresentationOptions::Banner));
        assert!(banner_sound.contains(UNNotificationPresentationOptions::List));
        assert!(banner_sound.contains(UNNotificationPresentationOptions::Sound));

        let banner_silent = presentation_options_for_content(&content_for(None, true, false));
        assert!(banner_silent.contains(UNNotificationPresentationOptions::Banner));
        assert!(banner_silent.contains(UNNotificationPresentationOptions::List));
        assert!(!banner_silent.contains(UNNotificationPresentationOptions::Sound));

        let none = presentation_options_for_content(&content_for(None, false, true));
        assert_eq!(none, UNNotificationPresentationOptions::empty());
    }

    #[test]
    fn classify_action_matches_the_system_default_identifier() {
        let default_id = unsafe { UNNotificationDefaultActionIdentifier };
        assert_eq!(classify_action(default_id), ActivationAction::Default);
        assert_eq!(
            classify_action(&NSString::from_str("some.custom.action")),
            ActivationAction::Dismiss
        );
    }

    #[test]
    fn default_action_with_canonical_target_reads_user_info_and_enqueues() {
        let queue = NotificationActivations::new();
        let nav = NavigationTarget::Session {
            host_id: "local".into(),
            backend_session_id: "bk-1".into(),
            workspace_hint: Some("ws".into()),
        };
        let content = content_for(Some(nav.clone()), true, true);

        assert!(route_from_content(
            &queue,
            ActivationAction::Default,
            &content
        ));
        assert_eq!(
            queue.drain(),
            vec![NotificationActivation::new(
                nav,
                Some(AttentionKey::Session {
                    host_id: "local".into(),
                    backend_session_id: "bk-1".into(),
                }),
            )]
        );
    }

    #[test]
    fn default_action_preserves_mcp_attention_key_from_user_info() {
        let queue = NotificationActivations::new();
        let mcp_key = AttentionKey::System {
            kind: SystemNoticeKind::Mcp,
            id: "mcp-9".into(),
        };
        let nav = NavigationTarget::Session {
            host_id: "local".into(),
            backend_session_id: "bk-1".into(),
            workspace_hint: Some("ws".into()),
        };
        let content = NotificationContent::from_banner(
            &mcp_key,
            &BannerContent {
                title: "MCP".into(),
                body: "Done".into(),
                target: Some(nav.clone()),
                prompt_action: None,
            },
            true,
            true,
        );
        let native = Retained::into_super(native_content_for_test(&content));
        assert!(route_from_content(
            &queue,
            ActivationAction::Default,
            &native
        ));
        assert_eq!(
            queue.drain(),
            vec![NotificationActivation::new(nav, Some(mcp_key))]
        );
    }

    #[test]
    fn dismiss_action_never_routes_even_with_a_valid_target() {
        let queue = NotificationActivations::new();
        let nav = NavigationTarget::Session {
            host_id: "local".into(),
            backend_session_id: "bk-1".into(),
            workspace_hint: None,
        };
        let content = content_for(Some(nav), true, true);
        assert!(!route_from_content(
            &queue,
            ActivationAction::Dismiss,
            &content
        ));
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn default_action_without_a_target_key_does_not_route() {
        let queue = NotificationActivations::new();
        let content = content_for(None, true, true);
        assert!(!route_from_content(
            &queue,
            ActivationAction::Default,
            &content
        ));
        assert_eq!(queue.len(), 0);
    }
}
