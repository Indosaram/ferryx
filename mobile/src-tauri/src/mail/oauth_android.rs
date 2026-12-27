//! Android: a JNI bridge to `com.ferryx.mobile.MailAuthBridge`
//! (`mobile/android-templates/MailAuthBridge.kt`, installed by `scripts/init-android.mjs`).

use std::sync::{Arc, OnceLock};

use ferryx_mail::oauth::host_token::{
    set_host_token_provider, HostToken, HostTokenError, HostTokenProvider, HostTokenRequest,
};
use ferryx_mail::oauth::native;
use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::{JNIEnv, JavaVM};

use super::commands::MailCommandError;

const BRIDGE_CLASS: &str = "com.ferryx.mobile.MailAuthBridge";
/// Google's authorization result carries no lifetime; ask again well inside the usual hour.
const TOKEN_REUSE_MINUTES: i64 = 15;

/// The context of a process without an activity (a push or a periodic job), where ndk-context
/// is never filled.
static APP: OnceLock<(JavaVM, GlobalRef)> = OnceLock::new();

/// Calls a `@JvmStatic` bridge method `(Context, String..)` that returns a `String`. A thrown
/// exception's message is the error code.
fn call(method: &str, arguments: &[&str]) -> Result<String, String> {
    let unavailable = |_| "OAUTH_UNAVAILABLE".to_string();
    let borrowed_vm;
    let borrowed_context;
    let (vm, context): (&JavaVM, &JObject) = match APP.get() {
        Some((vm, context)) => (vm, context.as_obj()),
        None => {
            let android = ndk_context::android_context();
            // SAFETY: ndk-context hands out the process JavaVM and a global reference to the
            // application context, both alive for the whole process.
            borrowed_vm = unsafe { JavaVM::from_raw(android.vm().cast()) }.map_err(unavailable)?;
            borrowed_context = unsafe { JObject::from_raw(android.context().cast()) };
            (&borrowed_vm, &borrowed_context)
        }
    };
    let mut guard = vm.attach_current_thread().map_err(unavailable)?;
    let env: &mut JNIEnv = &mut guard;
    let outcome = env.with_local_frame(32, |env| -> jni::errors::Result<String> {
        // A native worker thread sees only the system class loader.
        let loader = env
            .call_method(context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
            .l()?;
        let name = env.new_string(BRIDGE_CLASS)?;
        let class = env
            .call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&name)],
            )?
            .l()?;
        let strings = arguments
            .iter()
            .map(|argument| env.new_string(argument))
            .collect::<jni::errors::Result<Vec<_>>>()?;
        let mut values = vec![JValue::Object(context)];
        values.extend(strings.iter().map(|string| JValue::Object(string)));
        let signature = format!(
            "(Landroid/content/Context;{})Ljava/lang/String;",
            "Ljava/lang/String;".repeat(arguments.len())
        );
        let answer = env
            .call_static_method(&JClass::from(class), method, &signature, &values)?
            .l()?;
        let answer = JString::from(answer);
        let answer = env.get_string(&answer)?.into();
        Ok(answer)
    });
    outcome.map_err(|_| exception_code(env).unwrap_or_else(|| "OAUTH_UNAVAILABLE".to_string()))
}

/// The pending exception's message, clearing it.
fn exception_code(env: &mut JNIEnv) -> Option<String> {
    let throwable = env.exception_occurred().ok()?;
    env.exception_clear().ok()?;
    if throwable.is_null() {
        return None;
    }
    let message = env
        .call_method(&throwable, "getMessage", "()Ljava/lang/String;", &[])
        .ok()?
        .l()
        .ok()?;
    if message.is_null() {
        return None;
    }
    let message = JString::from(message);
    let code = env.get_string(&message).ok()?.into();
    Some(code)
}

fn command_error(code: String) -> MailCommandError {
    match code.as_str() {
        "OAUTH_DENIED" => {
            MailCommandError::new("OAUTH_DENIED", "access was not granted; no account was added")
        }
        "CONSENT_REQUIRED" => {
            MailCommandError::new("OAUTH_CONSENT_REQUIRED", "sign in to this account again")
        }
        _ => MailCommandError::new("OAUTH_FAILED", "Google sign-in is not available"),
    }
}

fn google_token(email: &str, rejected: &str, interactive: bool) -> Result<HostToken, String> {
    let scopes = native::google_scopes().map_err(|_| "OAUTH_UNAVAILABLE".to_string())?;
    let interactive = if interactive { "interactive" } else { "" };
    let access_token = call("googleToken", &[email, rejected, scopes, interactive])?;
    let expires_at = chrono::Utc::now() + chrono::Duration::minutes(TOKEN_REUSE_MINUTES);
    Ok(HostToken {
        access_token,
        expires_at: expires_at.to_rfc3339(),
    })
}

/// The visible authorization. Blocks until the user answers.
pub(super) fn authorize_google(email: &str) -> Result<HostToken, MailCommandError> {
    google_token(email, "", true).map_err(command_error)
}

pub(super) fn google_id_token(client_id: &str, nonce: &str) -> Result<String, MailCommandError> {
    call("googleIdToken", &[client_id, nonce]).map_err(command_error)
}

pub(super) fn open_browser(url: &str) -> Result<(), MailCommandError> {
    call("openBrowser", &[url])
        .map(drop)
        .map_err(command_error)
}

struct AndroidTokens;

impl HostTokenProvider for AndroidTokens {
    fn access_token(&self, request: &HostTokenRequest) -> Result<HostToken, HostTokenError> {
        let rejected = request.rejected_token.as_deref().unwrap_or_default();
        google_token(&request.email, rejected, false).map_err(|code| {
            if code == "CONSENT_REQUIRED" {
                HostTokenError::ConsentRequired
            } else {
                HostTokenError::Unavailable(code)
            }
        })
    }
}

/// Lets the engine renew Gmail tokens, also from background work. Called wherever the mail
/// keystore is opened from a `Context`, so every process that can sync has a provider.
pub(super) fn register_host_tokens(env: &mut JNIEnv, context: &JObject) -> jni::errors::Result<()> {
    if APP.get().is_none() {
        let app = (env.get_java_vm()?, env.new_global_ref(context)?);
        // A concurrent caller stored the same process's context.
        let _ = APP.set(app);
    }
    set_host_token_provider(Arc::new(AndroidTokens));
    Ok(())
}
