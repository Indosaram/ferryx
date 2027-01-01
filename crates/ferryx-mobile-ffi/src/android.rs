//! The process's `JavaVM` and application `Context`.
//!
//! Nothing in this crate reads `ndk-context`. One call to [`initialize`] must come before any
//! other Rust call, from whichever component starts the process:
//!
//! - Kotlin calls `com.ferryx.core.RustContext.nativeInitialize(context)` from
//!   `Application.onCreate`, so an activity, a push service, a periodic job and an Android Auto
//!   service all find Rust ready;
//! - entry points that receive a `Context` (`PushBridge`, `CarRustBridge`) initialize with it
//!   themselves, so they also work when nothing ran before them;
//! - the Tauri app passes the pointers tao registered ([`initialize_from_raw`]).
//!
//! It may run any number of times. Until it has, bridge calls fail with
//! [`BridgeCallError::NotInitialized`] instead of crashing the process.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::OnceLock;

use jni::errors::Error as JniError;
use jni::objects::{GlobalRef, JClass, JObject, JString, JThrowable, JValue};
use jni::{JNIEnv, JavaVM};

/// Why a call into Java did not return a value.
#[derive(Debug)]
pub enum BridgeCallError {
    /// No component has passed a `Context` yet.
    NotInitialized,
    /// This build has no such class.
    MissingClass,
    /// The bridge threw. `message` is the exception's own message, `text` its `toString()`.
    Exception {
        message: Option<String>,
        text: String,
    },
    Jni(JniError),
}

impl std::fmt::Display for BridgeCallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInitialized => formatter.write_str("the Android context was never set"),
            Self::MissingClass => formatter.write_str("the bridge class is missing"),
            Self::Exception { .. } => formatter.write_str("Java exception was thrown"),
            Self::Jni(error) => error.fmt(formatter),
        }
    }
}

impl From<JniError> for BridgeCallError {
    fn from(error: JniError) -> Self {
        Self::Jni(error)
    }
}

/// The process `JavaVM` and a global reference to the application context.
struct AppContext {
    vm: JavaVM,
    context: GlobalRef,
}

static APP: OnceLock<AppContext> = OnceLock::new();

/// Keeps the application context of `context`, for an entry point that opens no mail connection.
/// Later calls keep the first one: both belong to this process.
pub fn remember(env: &mut JNIEnv, context: &JObject) -> Result<(), BridgeCallError> {
    remembered(env, context).map(drop)
}

fn remembered(env: &mut JNIEnv, context: &JObject) -> Result<&'static AppContext, BridgeCallError> {
    if let Some(app) = APP.get() {
        return Ok(app);
    }
    if context.is_null() {
        return Err(BridgeCallError::Jni(JniError::NullPtr("Context")));
    }
    let application = env
        .call_method(
            context,
            "getApplicationContext",
            "()Landroid/content/Context;",
            &[],
        )
        .and_then(|value| value.l());
    let context = match application {
        Ok(application) if !application.is_null() => env.new_global_ref(application)?,
        // `Application.attachBaseContext` runs before there is an application context.
        Ok(_) => env.new_global_ref(context)?,
        Err(_) => {
            env.exception_clear()?;
            env.new_global_ref(context)?
        }
    };
    let app = AppContext {
        vm: env.get_java_vm()?,
        context,
    };
    Ok(APP.get_or_init(|| app))
}

/// What must run before any other Rust call: keeps the context, and gives the platform
/// certificate verifier the JVM it needs before the first mail TLS connection.
pub fn initialize(env: &mut JNIEnv, context: &JObject) -> Result<(), String> {
    let app = remembered(env, context).map_err(|error| error.to_string())?;
    // SAFETY: the process JavaVM and a global reference that lives as long as the process.
    unsafe {
        ferryx_mail_core::tls::init_android_tls(
            app.vm.get_java_vm_pointer().cast(),
            app.context.as_obj().as_raw().cast(),
        )
    }
}

/// [`initialize`] with the raw pointers `ndk_context::android_context` returns.
///
/// # Safety
///
/// `vm` must be the process `JavaVM` and `context` a live reference to an
/// `android.content.Context`.
pub unsafe fn initialize_from_raw(vm: *mut c_void, context: *mut c_void) -> Result<(), String> {
    // SAFETY: the caller passes the process JavaVM.
    let vm = unsafe { JavaVM::from_raw(vm.cast()) }.map_err(|error| error.to_string())?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| error.to_string())?;
    // SAFETY: the caller keeps the reference alive; `JObject` does not delete it.
    let context = unsafe { JObject::from_raw(context.cast()) };
    initialize(&mut env, &context)
}

/// `com.ferryx.core.RustContext.nativeInitialize(Context)`. Throws `IllegalStateException` when
/// the context cannot be kept or the certificate verifier cannot start.
#[no_mangle]
pub extern "system" fn Java_com_ferryx_core_RustContext_nativeInitialize<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
) {
    let initialized = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        initialize(&mut env, &context)
    }))
    .unwrap_or_else(|_| Err("the native setup panicked".to_string()));
    if let Err(message) = initialized {
        eprintln!("the Rust core did not initialize: {message}");
        let _ = env.exception_clear();
        let _ = env.throw_new("java/lang/IllegalStateException", message);
    }
}

/// Runs `work` with the application context on an attached thread. A thrown exception is
/// cleared and returned.
pub fn with_context<T>(
    work: impl FnOnce(&mut JNIEnv, &JObject<'static>) -> jni::errors::Result<T>,
) -> Result<T, BridgeCallError> {
    let app = APP.get().ok_or(BridgeCallError::NotInitialized)?;
    let mut guard = app.vm.attach_current_thread()?;
    let env: &mut JNIEnv = &mut guard;
    let context = app.context.as_obj();
    env.with_local_frame(32, |env| work(env, context))
        .map_err(|error| match error {
            JniError::JavaException => take_exception(env),
            error => BridgeCallError::Jni(error),
        })
}

/// [`with_context`] with a class of the app.
pub fn with_class<T>(
    name: &str,
    work: impl for<'local> FnOnce(
        &mut JNIEnv<'local>,
        &JClass<'local>,
        &JObject<'static>,
    ) -> jni::errors::Result<T>,
) -> Result<T, BridgeCallError> {
    let mut missing = false;
    let outcome = with_context(|env, context| {
        // A native worker thread sees only the system class loader; app classes come from the
        // context's loader.
        let loader = env
            .call_method(context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
            .l()?;
        let name = env.new_string(name)?;
        let class = env
            .call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&name)],
            )
            .and_then(|value| value.l())
            .inspect_err(|_| missing = true)?;
        work(env, &JClass::from(class), context)
    });
    if missing {
        return Err(BridgeCallError::MissingClass);
    }
    outcome
}

/// The absolute path of a `java.io.File`-returning method of the context.
pub(crate) fn directory(method: &str) -> Result<Option<PathBuf>, BridgeCallError> {
    with_context(|env, context| {
        let directory = env
            .call_method(context, method, "()Ljava/io/File;", &[])?
            .l()?;
        if directory.is_null() {
            return Ok(None);
        }
        let path = env
            .call_method(&directory, "getAbsolutePath", "()Ljava/lang/String;", &[])?
            .l()?;
        let path = JString::from(path);
        let path = String::from(env.get_string(&path)?);
        Ok(Some(PathBuf::from(path)))
    })
}

/// The pending exception, clearing it.
fn take_exception(env: &mut JNIEnv) -> BridgeCallError {
    let throwable = env.exception_occurred().ok();
    let _ = env.exception_clear();
    let throwable = throwable.filter(|throwable| !throwable.is_null());
    let mut call = |method: &str| {
        throwable
            .as_ref()
            .and_then(|throwable| string_method(env, throwable, method))
    };
    BridgeCallError::Exception {
        message: call("getMessage"),
        text: call("toString").unwrap_or_else(|| "Java exception".to_string()),
    }
}

fn string_method(env: &mut JNIEnv, throwable: &JThrowable, method: &str) -> Option<String> {
    let value = env
        .call_method(throwable, method, "()Ljava/lang/String;", &[])
        .and_then(|value| value.l());
    let Ok(value) = value else {
        let _ = env.exception_clear();
        return None;
    };
    if value.is_null() {
        return None;
    }
    env.get_string(&JString::from(value)).ok().map(String::from)
}
