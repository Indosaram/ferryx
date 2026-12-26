//! [`super::arrivals`] over `MailNoticeBridge.showNew`, which keeps the announced keys.

use jni::objects::JValue;

use super::arrivals::ArrivalSink;

pub(super) struct Sink;

const BRIDGE: &str = "com.ferryx.mobile.MailNoticeBridge";

/// Calls a bridge method that takes the context and one identifier.
fn with_id(method: &str, id: &str) -> Result<(), String> {
    crate::push::android::with_app_class(BRIDGE, |env, class, context| {
        let id = env.new_string(id)?;
        env.call_static_method(
            class,
            method,
            "(Landroid/content/Context;Ljava/lang/String;)V",
            &[JValue::Object(context), JValue::Object(&id)],
        )?
        .v()
    })?
    .ok_or_else(|| "the notice bridge is missing".to_string())
}

/// The generic "new mail" alert of a failed sync.
pub(crate) fn show_fallback(id: &str) -> Result<(), String> {
    with_id("showFallback", id)
}

pub(crate) fn remove(id: &str) -> Result<(), String> {
    with_id("remove", id)
}

pub(super) fn publish_rules(json: &str) -> Result<(), String> {
    crate::push::android::with_app_class(
        "com.ferryx.mobile.MailNoticeBridge",
        |env, class, context| {
            let json = env.new_string(json)?;
            env.call_static_method(
                class,
                "setRules",
                "(Landroid/content/Context;Ljava/lang/String;)V",
                &[JValue::Object(context), JValue::Object(&json)],
            )?
            .v()
        },
    )?
    .ok_or_else(|| "the notice bridge is missing".to_string())
}

impl ArrivalSink for Sink {
    fn post_once(&self, key: &str, title: &str, body: &str) -> Result<(), String> {
        crate::push::android::with_app_class(
            "com.ferryx.mobile.MailNoticeBridge",
            |env, class, context| {
                let key = env.new_string(key)?;
                let title = env.new_string(title)?;
                let body = env.new_string(body)?;
                env.call_static_method(
                    class,
                    "showNew",
                    "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                    &[
                        JValue::Object(context),
                        JValue::Object(&key),
                        JValue::Object(&title),
                        JValue::Object(&body),
                    ],
                )?
                .v()
            },
        )?
        .ok_or_else(|| "the notice bridge is missing".to_string())
    }
}
