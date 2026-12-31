//! Android: a JNI bridge to `com.ferryx.mobile.MailAuthBridge`
//! (`mobile/android-templates/MailAuthBridge.kt`, installed by `scripts/init-android.mjs`).

use std::sync::Arc;

use ferryx_mail::oauth::host_token::{
    set_host_token_provider, HostToken, HostTokenError, HostTokenProvider, HostTokenRequest,
};
use ferryx_mail::oauth::native;
use jni::objects::{JString, JValue};

use super::commands::MailCommandError;
use crate::android::{with_class, BridgeCallError};

const BRIDGE_CLASS: &str = "com.ferryx.mobile.MailAuthBridge";
/// Google's authorization result carries no lifetime; ask again well inside the usual hour.
const TOKEN_REUSE_MINUTES: i64 = 15;

/// Calls a `@JvmStatic` bridge method `(Context, String..)` that returns a `String`. A thrown
/// exception's message is the error code.
fn call(method: &str, arguments: &[&str]) -> Result<String, String> {
    with_class(BRIDGE_CLASS, |env, class, context| {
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
            .call_static_method(class, method, &signature, &values)?
            .l()?;
        let answer = JString::from(answer);
        let answer = env.get_string(&answer)?.into();
        Ok(answer)
    })
    .map_err(|error| match error {
        BridgeCallError::Exception {
            message: Some(code),
            ..
        } => code,
        _ => "OAUTH_UNAVAILABLE".to_string(),
    })
}

fn command_error(code: String) -> MailCommandError {
    match code.as_str() {
        "OAUTH_DENIED" => MailCommandError::new(
            "OAUTH_DENIED",
            "access was not granted; no account was added",
        ),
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
    call("openBrowser", &[url]).map(drop).map_err(command_error)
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
/// keystore is opened, so every process that can sync has a provider.
pub(super) fn register_host_tokens() {
    set_host_token_provider(Arc::new(AndroidTokens));
}
