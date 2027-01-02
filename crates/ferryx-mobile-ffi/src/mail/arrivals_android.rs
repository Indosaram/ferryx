//! [`super::arrivals`] over `MailNoticeBridge.showNew`, which keeps the announced keys.

use jni::objects::{JClass, JValue, JValueOwned};
use jni::JNIEnv;

use super::arrivals::{fallback_id, notification_key, ArrivalSink};

pub(super) struct Sink;

const BRIDGE: &str = "com.ferryx.mobile.MailNoticeBridge";

/// Calls a bridge method that takes the context and one identifier. Each caller writes the name and
/// the signature out, so that a release build can check them (`jniChecks.js`).
fn with_id(
    id: &str,
    method: impl for<'local> FnOnce(
        &mut JNIEnv<'local>,
        &JClass<'local>,
        &[JValue],
    ) -> jni::errors::Result<JValueOwned<'local>>,
) -> Result<(), String> {
    crate::push::android::with_app_class(BRIDGE, |env, class, context| {
        let id = env.new_string(id)?;
        method(
            env,
            class,
            &[JValue::Object(context), JValue::Object(&id)],
        )?
        .v()
    })?
    .ok_or_else(|| "the notice bridge is missing".to_string())
}

/// The generic "new mail" alert of a failed sync.
pub(crate) fn show_fallback(id: &str) -> Result<(), String> {
    with_id(id, |env, class, arguments| {
        env.call_static_method(
            class,
            "showFallback",
            "(Landroid/content/Context;Ljava/lang/String;)V",
            arguments,
        )
    })
}

pub(crate) fn remove(id: &str) -> Result<(), String> {
    with_id(id, |env, class, arguments| {
        env.call_static_method(
            class,
            "remove",
            "(Landroid/content/Context;Ljava/lang/String;)V",
            arguments,
        )
    })
}

/// Mail stored this long before the generic alert may still be what it stood for.
const FALLBACK_MARGIN_MS: i64 = 10 * 60 * 1000;

/// Removes the account's generic alert after a sync that brought nothing new, but only when all
/// unread Inbox mail stored since shortly before it was posted has been announced.
pub(super) fn settle_fallback(account_id: &str) -> Result<(), String> {
    let id = fallback_id(account_id);
    let posted_at = crate::push::android::with_app_class(BRIDGE, |env, class, context| {
        let id = env.new_string(&id)?;
        env.call_static_method(
            class,
            "postedAt",
            "(Landroid/content/Context;Ljava/lang/String;)J",
            &[JValue::Object(context), JValue::Object(&id)],
        )?
        .j()
    })?
    .ok_or_else(|| "the notice bridge is missing".to_string())?;
    if posted_at == 0 {
        return Ok(());
    }
    let keys: Vec<String> = ferryx_mail::state::ctx()
        .and_then(|ctx| {
            ctx.with_db(|conn| {
                ferryx_mail::alert_policy::unread_inbox_since(
                    conn,
                    account_id,
                    posted_at - FALLBACK_MARGIN_MS,
                )
            })
        })
        .map_err(|error| error.to_string())?
        .iter()
        .map(|message_id| notification_key(account_id, message_id))
        .collect();
    let keys = keys.join("\n");
    crate::push::android::with_app_class(BRIDGE, |env, class, context| {
        let id = env.new_string(&id)?;
        let keys = env.new_string(&keys)?;
        env.call_static_method(
            class,
            "removeIfAnnounced",
            "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)V",
            &[
                JValue::Object(context),
                JValue::Object(&id),
                JValue::Object(&keys),
            ],
        )?
        .v()
    })?
    .ok_or_else(|| "the notice bridge is missing".to_string())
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
    fn clear_fallback(&self, account_id: &str) -> Result<(), String> {
        remove(&fallback_id(account_id))
    }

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
