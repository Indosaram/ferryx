//! Android entry points, called by `com.ferryx.mobile.PushBridge`
//! (`mobile/android-templates/PushBridge.kt`). They work in a process FCM woke without the
//! activity: the Kotlin object loads this library and passes the application context.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::sys::jint;
use jni::{JNIEnv, JavaVM};

use super::hook::{run_bounded, HookOutcome};
use super::registration::{self, PushEnableResult, PushSystem, TokenStore};
use super::sync::PhoneSync;
use super::{attached_app, router, Trigger};
use crate::mail::alerts::{Alerts, Reason, Relay};
use crate::mail::keystore::android::AndroidKeystore;

/// FCM expects `onMessageReceived` to return within about 20 seconds.
const MESSAGE_BUDGET: Duration = Duration::from_secs(18);

static APP_CONTEXT: OnceLock<GlobalRef> = OnceLock::new();
/// Kept beside [`APP_CONTEXT`]: `ndk_context` is empty in a process woken without the activity.
static APP_VM: OnceLock<JavaVM> = OnceLock::new();

/// What the activity's startup would have done: the certificate verifier needs the JVM and the
/// application context before the first TLS connection.
fn prepare_process(env: &mut JNIEnv, context: &JObject) -> Result<(), String> {
    let failed = |error: jni::errors::Error| error.to_string();
    let process_vm = env.get_java_vm().map_err(failed)?;
    let global = match APP_CONTEXT.get() {
        Some(global) => global,
        None => {
            let global = env.new_global_ref(context).map_err(failed)?;
            APP_CONTEXT.get_or_init(|| global)
        }
    };
    let vm = APP_VM.get_or_init(|| process_vm);
    // SAFETY: the process JavaVM and a global reference that lives as long as the process.
    unsafe {
        ferryx_mail_core::tls::init_android_tls(
            vm.get_java_vm_pointer().cast(),
            global.as_obj().as_raw().cast(),
        )
    }
}

fn syncer(env: &mut JNIEnv, context: &JObject) -> Result<PhoneSync, String> {
    prepare_process(env, context)?;
    Ok(match attached_app() {
        Some(app) => PhoneSync::App(app),
        None => PhoneSync::Cold(Box::new(
            AndroidKeystore::from_context(env, context).map_err(|error| format!("{error:?}"))?,
        )),
    })
}

/// Runs the hook and returns the outcome as `PushBridge` logs it.
fn run(env: &mut JNIEnv, context: &JObject, trigger: Trigger) -> jint {
    // A panic must not cross into Java: the hook still returns its outcome.
    let prepared = catch_unwind(AssertUnwindSafe(|| syncer(env, context)))
        .unwrap_or_else(|_| Err("the hook setup panicked".to_string()));
    let outcome = match prepared {
        Ok(syncer) => run_bounded(MESSAGE_BUDGET, move |deadline| {
            router().dispatch(&trigger, &syncer, deadline)
        }),
        Err(error) => {
            eprintln!("the push hook could not start: {error}");
            HookOutcome::Failed
        }
    };
    match outcome {
        HookOutcome::Synced { .. } => 0,
        HookOutcome::LeftToWorkers => 1,
        HookOutcome::Ignored => 2,
        HookOutcome::TimedOut => 3,
        HookOutcome::Failed => 4,
    }
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_PushBridge_nativeOnSignal<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
    data: JString<'local>,
) -> jint {
    let Ok(data) = env.get_string(&data).map(String::from) else {
        let _ = env.exception_clear();
        return 4;
    };
    // Anything that is not a JSON object has no kind and is ignored.
    let fields = serde_json::from_str(&data).unwrap_or_default();
    run(&mut env, &context, Trigger::Signal(fields))
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_PushBridge_nativeOnDeletedMessages<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
) -> jint {
    run(&mut env, &context, Trigger::DeletedMessages)
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_PushBridge_nativeOnPeriodic<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
) -> jint {
    run(&mut env, &context, Trigger::Periodic)
}

#[no_mangle]
pub extern "system" fn Java_com_ferryx_mobile_PushBridge_nativeOnToken<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
    token: JString<'local>,
) {
    let Ok(token) = env.get_string(&token).map(String::from) else {
        let _ = env.exception_clear();
        return;
    };
    let saved = AndroidKeystore::from_context(&mut env, &context)
        .map_err(|error| format!("{error:?}"))
        .and_then(|platform| {
            let changed = TokenStore::open(&platform)?.save(&token, false)?;
            Ok((changed, platform))
        });
    match saved {
        // On this thread: the process may end once the service callback returns.
        Ok((true, platform)) => {
            let alerts = Alerts::new(&platform, Relay::from_build())
                .until(Instant::now() + MESSAGE_BUDGET);
            if let Err(error) = alerts.run(Reason::Background) {
                eprintln!("the rotated FCM token was not registered: {error}");
            }
        }
        Ok((false, _)) => {}
        Err(error) => eprintln!("the FCM token was not stored: {error}"),
    }
}

/// Calls `work` with a class of the app and the application context; `None` when the build
/// does not have the class.
pub(crate) fn with_app_class<T>(
    name: &str,
    work: impl for<'local> FnOnce(
        &mut JNIEnv<'local>,
        &JClass<'local>,
        &JObject<'static>,
    ) -> jni::errors::Result<T>,
) -> Result<Option<T>, String> {
    let failed = |error: jni::errors::Error| error.to_string();
    let (vm, context) = match (APP_VM.get(), APP_CONTEXT.get()) {
        (Some(vm), Some(context)) => (vm.get_java_vm_pointer(), context.as_obj().as_raw()),
        _ => {
            let android = ndk_context::android_context();
            (android.vm().cast(), android.context().cast())
        }
    };
    // SAFETY: the process JavaVM and a global reference to the application context, both
    // alive for the whole process.
    let vm = unsafe { JavaVM::from_raw(vm) }.map_err(failed)?;
    let context = unsafe { JObject::from_raw(context) };
    let mut guard = vm.attach_current_thread().map_err(failed)?;
    let env: &mut JNIEnv = &mut guard;
    let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<Option<T>> {
        let loader = env
            .call_method(&context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
            .l()?;
        let name = env.new_string(name)?;
        let class = env
            .call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&name)],
            )
            .and_then(|value| value.l());
        let Ok(class) = class else {
            // A build without google-services.json has no FCM classes.
            env.exception_clear()?;
            return Ok(None);
        };
        work(env, &JClass::from(class), &context).map(Some)
    });
    outcome.map_err(|error| {
        let _ = env.exception_clear();
        failed(error)
    })
}

/// The permission prompt and FCM token of the running app.
struct AppPush;

impl PushSystem for AppPush {
    fn request_permission(&self) -> Result<bool, String> {
        with_app_class("com.ferryx.mobile.PushBridge", |env, class, context| {
            env.call_static_method(
                class,
                "requestPermission",
                "(Landroid/content/Context;)Z",
                &[JValue::Object(context)],
            )?
            .z()
        })?
        .ok_or_else(|| "the push bridge is missing".to_string())
    }

    fn token(&self) -> Result<Option<(String, bool)>, String> {
        let token = with_app_class("com.ferryx.mobile.FcmTokenSource", |env, class, context| {
            let token = env
                .call_static_method(
                    class,
                    "fetch",
                    "(Landroid/content/Context;)Ljava/lang/String;",
                    &[JValue::Object(context)],
                )?
                .l()?;
            Ok(String::from(env.get_string(&JString::from(token))?))
        })?;
        Ok(token.map(|token| (token, false)))
    }
}

pub fn enable() -> Result<PushEnableResult, String> {
    let platform = AndroidKeystore::from_app().map_err(|error| format!("{error:?}"))?;
    registration::enable(&AppPush, &TokenStore::open(&platform)?)
}
