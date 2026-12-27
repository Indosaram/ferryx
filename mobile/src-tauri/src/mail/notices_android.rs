//! [`super::notices`] over `com.ferryx.mobile.MailNoticeBridge`
//! (`mobile/android-templates/MailNoticeBridge.kt`): inexact `setAndAllowWhileIdle` alarms.

use jni::objects::{JClass, JObject, JString, JValue};
use jni::{JNIEnv, JavaVM};

use super::notices::{tap_link, NoticePlatform, ScheduledNotice, OUTBOX_ID};

pub(super) struct Notices;

fn with_bridge<T>(
    work: impl for<'local> FnOnce(
        &mut JNIEnv<'local>,
        &JClass<'local>,
        &JObject<'static>,
    ) -> jni::errors::Result<T>,
) -> Result<T, String> {
    let failed = |error: jni::errors::Error| error.to_string();
    let android = ndk_context::android_context();
    // SAFETY: ndk-context hands out the process JavaVM and a global reference to the
    // application context, both alive for the whole process.
    let vm = unsafe { JavaVM::from_raw(android.vm().cast()) }.map_err(failed)?;
    let context = unsafe { JObject::from_raw(android.context().cast()) };
    let mut guard = vm.attach_current_thread().map_err(failed)?;
    let env: &mut JNIEnv = &mut guard;
    let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<T> {
        // A native thread's class loader does not see app classes; the context's does.
        let loader = env
            .call_method(&context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
            .l()?;
        let name = env.new_string("com.ferryx.mobile.MailNoticeBridge")?;
        let class = env
            .call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&name)],
            )?
            .l()?;
        work(env, &JClass::from(class), &context)
    });
    outcome.map_err(|error| {
        let _ = env.exception_clear();
        failed(error)
    })
}

impl NoticePlatform for Notices {
    fn permission(&self) -> Result<bool, String> {
        with_bridge(|env, class, context| {
            env.call_static_method(
                class,
                "permission",
                "(Landroid/content/Context;)Z",
                &[JValue::Object(context)],
            )?
            .z()
        })
    }

    fn known(&self) -> Result<Vec<String>, String> {
        let joined = with_bridge(|env, class, context| {
            let value = env
                .call_static_method(
                    class,
                    "known",
                    "(Landroid/content/Context;)Ljava/lang/String;",
                    &[JValue::Object(context)],
                )?
                .l()?;
            Ok(String::from(env.get_string(&JString::from(value))?))
        })?;
        Ok(joined.lines().map(str::to_string).collect())
    }

    fn arm(&self, identifier: &str, notice: &ScheduledNotice) -> Result<(), String> {
        with_bridge(|env, class, context| {
            let identifier = env.new_string(identifier)?;
            let title = env.new_string(&notice.title)?;
            let body = env.new_string(&notice.body)?;
            let link = env.new_string(tap_link(&notice.id))?;
            env.call_static_method(
                class,
                "arm",
                "(Landroid/content/Context;Ljava/lang/String;JLjava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                &[
                    JValue::Object(context),
                    JValue::Object(&identifier),
                    JValue::Long(notice.due_at_ms),
                    JValue::Object(&title),
                    JValue::Object(&body),
                    JValue::Object(&link),
                ],
            )?
            .v()
        })
    }

    fn remove(&self, identifier: &str) -> Result<(), String> {
        with_bridge(|env, class, context| {
            let identifier = env.new_string(identifier)?;
            env.call_static_method(
                class,
                "remove",
                "(Landroid/content/Context;Ljava/lang/String;)V",
                &[JValue::Object(context), JValue::Object(&identifier)],
            )?
            .v()
        })
    }
}

impl Notices {
    pub(super) fn show_attention(&self) -> Result<(), String> {
        with_bridge(|env, class, context| {
            env.call_static_method(
                class,
                "showAttention",
                "(Landroid/content/Context;)V",
                &[JValue::Object(context)],
            )?
            .v()
        })
    }

    pub(super) fn show_outbox(&self, title: &str, body: &str) -> Result<(), String> {
        with_bridge(|env, class, context| {
            let identifier = env.new_string(OUTBOX_ID)?;
            let title = env.new_string(title)?;
            let body = env.new_string(body)?;
            env.call_static_method(
                class,
                "show",
                "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                &[
                    JValue::Object(context),
                    JValue::Object(&identifier),
                    JValue::Object(&title),
                    JValue::Object(&body),
                ],
            )?
            .v()
        })
    }
}
