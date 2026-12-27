//! Android notification taps. `MainActivity` hands every launch and resume intent to
//! `com.ferryx.mobile.NotificationTapBridge` (`mobile/android-templates/NotificationTapBridge.kt`,
//! copied into the generated project by `mobile/scripts/init-android.mjs`), which reads the
//! `ferryx_deep_link` extra and calls [`Java_com_ferryx_mobile_NotificationTapBridge_nativeOnTap`].
//! The link then takes the same path as an iOS tap: the canonical allowlist, the shared
//! `PendingTapUrl` cold-launch slot, and the `ferryx:native-open-url` window event.

/// The intent extra a Ferryx notification carries its relative deep link in.
#[cfg_attr(not(test), allow(dead_code))]
pub const DEEP_LINK_EXTRA: &str = "ferryx_deep_link";

/// The extra's value on the mail attention notice, which opens no particular screen.
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
const ATTENTION_LINK: &str = "ferryx-mail-attention";

/// Called once per intent, from `onCreate` (cold launch) and `onNewIntent` (warm resume).
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_NotificationTapBridge_nativeOnTap(
    mut env: jni::JNIEnv,
    _class: jni::objects::JClass,
    url: jni::objects::JString,
) {
    let Ok(url) = env.get_string(&url).map(String::from) else {
        let _ = env.exception_clear();
        return;
    };
    if url == ATTENTION_LINK {
        crate::mail::alerts::attention_tapped();
        return;
    }
    let _ = crate::apns::deliver_notification_tap(&url);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_extra_name_matches_the_kotlin_bridge() {
        let bridge = include_str!("../../android-templates/NotificationTapBridge.kt");
        assert!(bridge.contains(&format!("\"{DEEP_LINK_EXTRA}\"")));
        assert!(bridge.contains("external fun nativeOnTap(url: String)"));
        assert!(bridge.contains("fun ensurePushSealKey(context: Context, grant: String, candidateKeyB64: String): String"));
        assert!(bridge.contains("fun loadPushSealKey(context: Context, grant: String): ByteArray?"));
        assert!(bridge.contains("fun resetPushSeqLedger(context: Context, grant: String)"));
        assert!(bridge.contains("PushPayloadDecoder.sealKeyPrefKey"));

        let fcm = include_str!("../../android-templates/FerryxMessagingService.kt");
        assert!(fcm.contains("NotificationTapBridge.DEEP_LINK_EXTRA"));
        assert!(fcm.contains("NotificationTapBridge.loadPushSealKey"));
        assert!(fcm.contains("PushPayloadDecoder.resolveDeepLink"));
        assert!(bridge.contains(&format!("\"{ATTENTION_LINK}\"")));
        assert!(fcm.contains("deepLink = NotificationTapBridge.ATTENTION_LINK"));
    }

    #[test]
    fn a_chat_reply_tap_takes_the_same_path_as_an_ios_tap() {
        use crate::apns::{deliver_notification_tap, TapDelivery};
        let link = "/?panel=chat&thread=thr-123";
        assert!(matches!(
            deliver_notification_tap(link),
            TapDelivery::Queued(ref url) | TapDelivery::Dispatch(ref url) if url == link
        ));
        for hostile in [
            "https://evil.test/?panel=chat&thread=thr-123",
            "/?panel=chat&thread=thr-123&next=https://evil.test",
            "/?panel=chat&thread=",
        ] {
            assert_eq!(
                deliver_notification_tap(hostile),
                TapDelivery::Dropped,
                "{hostile}"
            );
        }
    }
}
