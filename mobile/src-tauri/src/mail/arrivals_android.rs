//! [`super::arrivals`] over `MailNoticeBridge.showNew`, which keeps the announced keys.

use jni::objects::JValue;

use super::arrivals::ArrivalSink;

pub(super) struct Sink;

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
