//! Modern macOS notification submission and its completion contract.

use super::model::{
    notification_identifier_for_target, NotificationContent, NotificationSound, NotificationTarget,
};
use block2::{Block, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSArray, NSDictionary, NSError, NSString};
use objc2_user_notifications::{
    UNMutableNotificationContent, UNNotificationRequest, UNNotificationSound,
    UNUserNotificationCenter,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

static SUBMISSION_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Canonical, ferryx-namespaced userInfo key carrying the click-routing target.
///
/// Stores canonical [`ferryx_notify::NavigationTarget`] JSON (using
/// `backend_session_id`, never a frontend ID) so the delegate can round-trip
/// it back to `DesktopNotificationActor` on click.
pub(crate) const TARGET_USER_INFO_KEY: &str = "ferryx.notification.target";

/// Canonical userInfo key carrying the originating [`ferryx_notify::AttentionKey`] JSON.
pub(crate) const ATTENTION_KEY_USER_INFO_KEY: &str = "ferryx_attention_key";

/// Canonical, ferryx-namespaced userInfo key controlling foreground presentation
/// in [`super::macos_delegate::FerryxNotificationDelegate`]:
/// `"banner_sound" | "banner_silent" | "none"`.
pub(crate) const PRESENT_IN_FOREGROUND_KEY: &str = "ferryx.present_in_foreground";

pub(crate) fn foreground_mode_value(content: &NotificationContent) -> &'static str {
    if !content.present_in_foreground {
        "none"
    } else if content.sound == NotificationSound::System {
        "banner_sound"
    } else {
        "banner_silent"
    }
}

fn encoded_target_json(content: &NotificationContent) -> Option<String> {
    if let Some(target) = &content.navigation_target {
        return serde_json::to_string(target).ok();
    }
    if let Some(target) = &content.target {
        return serde_json::to_string(target).ok();
    }
    None
}

fn native_content(content: &NotificationContent) -> Retained<UNMutableNotificationContent> {
    let native = UNMutableNotificationContent::new();
    native.setTitle(&NSString::from_str(&content.title));
    native.setBody(&NSString::from_str(&content.body));
    match content.sound {
        NotificationSound::System => native.setSound(Some(&UNNotificationSound::defaultSound())),
        NotificationSound::Silent => native.setSound(None),
    }

    let fg_key = NSString::from_str(PRESENT_IN_FOREGROUND_KEY);
    let fg_val = NSString::from_str(foreground_mode_value(content));
    let target_entry = encoded_target_json(content).map(|json| {
        (
            NSString::from_str(TARGET_USER_INFO_KEY),
            NSString::from_str(&json),
        )
    });
    let attention_key_entry = content
        .attention_key
        .as_ref()
        .and_then(|key| serde_json::to_string(key).ok())
        .map(|json| {
            (
                NSString::from_str(ATTENTION_KEY_USER_INFO_KEY),
                NSString::from_str(&json),
            )
        });

    let mut keys: Vec<&NSString> = Vec::with_capacity(3);
    let mut vals: Vec<&AnyObject> = Vec::with_capacity(3);
    keys.push(&*fg_key);
    let fg_obj: &AnyObject = &fg_val;
    vals.push(fg_obj);
    if let Some((k, v)) = target_entry.as_ref() {
        keys.push(&**k);
        let obj: &AnyObject = v;
        vals.push(obj);
    }
    if let Some((k, v)) = attention_key_entry.as_ref() {
        keys.push(&**k);
        let obj: &AnyObject = v;
        vals.push(obj);
    }

    let dict = NSDictionary::from_slices(&keys, &vals);
    // SAFETY: `NSDictionary<NSString, AnyObject>` has identical layout to untyped `NSDictionary`
    // and all keys/values are `NSString` instances retained by the dictionary.
    let user_info: Retained<NSDictionary> = unsafe { Retained::cast_unchecked(dict) };
    // SAFETY: `userInfo` accepts this immutable NSString-keyed dictionary.
    unsafe { native.setUserInfo(&user_info) };
    native
}

fn await_submission(
    submit: impl FnOnce(&Block<dyn Fn(*mut NSError)>) -> Result<(), String>,
) -> Result<(), String> {
    let (tx, rx) = mpsc::sync_channel(1);
    let handler = RcBlock::new(move |error: *mut NSError| {
        let result = if error.is_null() {
            Ok(())
        } else {
            // SAFETY: Apple keeps a non-null NSError valid for the callback duration; only its owned description crosses threads.
            Err(unsafe { (*error).localizedDescription() }.to_string())
        };
        let _ = tx.try_send(result);
    });
    submit(&handler)?;
    drop(handler);
    rx.recv_timeout(Duration::from_secs(5))
        .map_err(|_| "UNUserNotificationCenter submission completion unavailable".to_string())?
}

pub(super) fn submit_notification(content: &NotificationContent) -> Result<(), String> {
    if !super::permission::macos::has_bundle_identity() {
        return Err("notifications require a bundled .app".into());
    }
    let identifier = submission_identifier(content);
    await_submission(|handler| {
        objc2::exception::catch(std::panic::AssertUnwindSafe(|| {
            let native = native_content(content);
            let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
                &NSString::from_str(&identifier),
                &native,
                None,
            );
            UNUserNotificationCenter::currentNotificationCenter()
                .addNotificationRequest_withCompletionHandler(&request, Some(handler));
        }))
        .map_err(|_| "UNUserNotificationCenter submission raised an exception".to_string())
    })
}

/// Identifier for one submission request.
fn submission_identifier(content: &NotificationContent) -> String {
    if let Some(tag) = content
        .stable_tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return tag.to_string();
    }
    if let Some(target) = &content.target {
        return notification_identifier_for_target(target);
    }
    format!(
        "ferryx-{}-{}",
        std::process::id(),
        SUBMISSION_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Remove the delivered notification with `identifier` from Notification Center.
pub(super) fn withdraw_by_tag(identifier: &str) -> Result<(), String> {
    if !super::permission::macos::has_bundle_identity() {
        return Ok(());
    }
    let identifier = identifier.trim();
    if identifier.is_empty() {
        return Ok(());
    }
    objc2::exception::catch(std::panic::AssertUnwindSafe(|| {
        let id_ns = NSString::from_str(identifier);
        let ids = NSArray::from_retained_slice(&[id_ns]);
        UNUserNotificationCenter::currentNotificationCenter()
            .removeDeliveredNotificationsWithIdentifiers(&ids);
    }))
    .map_err(|_| "UNUserNotificationCenter withdrawal raised an exception".to_string())
}

/// Remove the delivered notification for legacy `target` from Notification Center.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn withdraw_notification(target: &NotificationTarget) -> Result<(), String> {
    withdraw_by_tag(&notification_identifier_for_target(target))
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Build the production native content (userInfo included) for tests in
    /// sibling modules so they exercise the real encoder, not a copy.
    pub(crate) fn native_content_for_test(
        content: &NotificationContent,
    ) -> Retained<UNMutableNotificationContent> {
        native_content(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::activation::{parse_attention_key, parse_navigation_target};
    use crate::notification::model::{format_notification, DispatchNotificationRequest};
    use ferryx_notify::{AttentionKey, BannerContent, NavigationTarget, SystemNoticeKind};

    fn user_info_string(
        content: &objc2_user_notifications::UNMutableNotificationContent,
        key: &str,
    ) -> Option<String> {
        let key = NSString::from_str(key);
        content
            .userInfo()
            .objectForKey(&key)
            .and_then(|obj| obj.downcast::<NSString>().ok())
            .map(|s| s.to_string())
    }

    #[test]
    fn native_content_encodes_canonical_navigation_target_and_foreground_mode() {
        let key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-11".into(),
        };
        let nav = NavigationTarget::Session {
            host_id: "local".into(),
            backend_session_id: "bk-11".into(),
            workspace_hint: Some("ws-5".into()),
        };
        let content = NotificationContent::from_banner(
            &key,
            &BannerContent {
                title: "Claude needs input".into(),
                body: "ws-5".into(),
                target: Some(nav.clone()),
                prompt_action: None,
            },
            true,
            true,
        );
        let native = native_content(&content);
        assert_eq!(
            user_info_string(&native, PRESENT_IN_FOREGROUND_KEY).as_deref(),
            Some("banner_sound")
        );
        let raw_target =
            user_info_string(&native, TARGET_USER_INFO_KEY).expect("userInfo carries target");
        assert_eq!(parse_navigation_target(&raw_target), Some(nav));
        let raw_key = user_info_string(&native, ATTENTION_KEY_USER_INFO_KEY)
            .expect("userInfo carries originating attention key");
        assert_eq!(parse_attention_key(&raw_key), Some(key));
    }

    #[test]
    fn native_content_encodes_mcp_attention_key_alongside_session_target() {
        let key = AttentionKey::System {
            kind: SystemNoticeKind::Mcp,
            id: "mcp-42".into(),
        };
        let nav = NavigationTarget::Session {
            host_id: "local".into(),
            backend_session_id: "bk-11".into(),
            workspace_hint: Some("ws-5".into()),
        };
        let content = NotificationContent::from_banner(
            &key,
            &BannerContent {
                title: "Build done".into(),
                body: "42 tests passed".into(),
                target: Some(nav.clone()),
                prompt_action: None,
            },
            false,
            true,
        );
        let native = native_content(&content);
        let raw_target =
            user_info_string(&native, TARGET_USER_INFO_KEY).expect("userInfo carries target");
        let raw_key = user_info_string(&native, ATTENTION_KEY_USER_INFO_KEY)
            .expect("userInfo carries mcp attention key");
        assert_eq!(parse_navigation_target(&raw_target), Some(nav));
        assert_eq!(parse_attention_key(&raw_key), Some(key));
    }

    #[test]
    fn native_content_encodes_banner_silent_and_none_foreground_modes() {
        let key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-12".into(),
        };
        let silent = NotificationContent::from_banner(
            &key,
            &BannerContent {
                title: "t".into(),
                body: "b".into(),
                target: None,
                prompt_action: None,
            },
            true,
            false,
        );
        assert_eq!(
            user_info_string(&native_content(&silent), PRESENT_IN_FOREGROUND_KEY).as_deref(),
            Some("banner_silent")
        );
        let none = NotificationContent::from_banner(
            &key,
            &BannerContent {
                title: "t".into(),
                body: "b".into(),
                target: None,
                prompt_action: None,
            },
            false,
            true,
        );
        assert_eq!(
            user_info_string(&native_content(&none), PRESENT_IN_FOREGROUND_KEY).as_deref(),
            Some("none")
        );
    }

    #[test]
    fn native_content_without_target_omits_the_target_user_info_key() {
        let request: DispatchNotificationRequest = serde_json::from_value(serde_json::json!({
            "source": "test"
        }))
        .unwrap();
        let native = native_content(&format_notification(&request));
        assert_eq!(user_info_string(&native, TARGET_USER_INFO_KEY), None);
        assert_eq!(
            user_info_string(&native, PRESENT_IN_FOREGROUND_KEY).as_deref(),
            Some("banner_sound")
        );
    }

    #[test]
    fn submission_waits_for_the_registered_completion() {
        assert!(await_submission(|handler| {
            handler.call((std::ptr::null_mut(),));
            Ok(())
        })
        .is_ok());
    }

    #[test]
    fn submission_propagates_native_rejection() {
        // SAFETY: The domain NSString is valid for the call and NSError retains it; no userInfo is supplied.
        let error = unsafe {
            objc2_foundation::NSError::errorWithDomain_code_userInfo(
                &objc2_foundation::NSString::from_str("FerryxNotificationTest"),
                17,
                None,
            )
        };
        assert!(await_submission(|handler| {
            handler.call((objc2::rc::Retained::as_ptr(&error).cast_mut(),));
            Ok(())
        })
        .is_err());
    }

    #[test]
    fn submission_does_not_report_success_without_a_callback() {
        assert!(await_submission(|_| Ok(())).is_err());
    }

    #[test]
    fn submission_identifier_uses_stable_tag_when_present() {
        let key = AttentionKey::Session {
            host_id: "local".into(),
            backend_session_id: "bk-99".into(),
        };
        let content = NotificationContent::from_banner(
            &key,
            &BannerContent {
                title: "t".into(),
                body: "b".into(),
                target: None,
                prompt_action: None,
            },
            true,
            true,
        );
        assert_eq!(submission_identifier(&content), key.stable_id());
    }

    #[test]
    fn withdraw_by_tag_is_a_clean_no_op_without_a_bundle() {
        if super::super::permission::macos::has_bundle_identity() {
            return;
        }
        assert_eq!(withdraw_by_tag("ferryx.s.5:local.bk-1"), Ok(()));
    }
}
