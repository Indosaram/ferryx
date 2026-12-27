//! Mail sign-in on the phone. iOS uses `ASWebAuthenticationSession`; Android uses Google's
//! authorization client for Gmail and the system browser for Microsoft. The attempt, the redirect
//! check and the exchange are `ferryx_mail::oauth::native`; this module only opens the provider's
//! page and waits for the redirect. Client IDs the repository does not contain are build settings.

use std::sync::{Arc, Mutex, MutexGuard};

use ferryx_mail::oauth::native::{self, NativeSignIn, Purpose, SignInError, SignedIn};
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{Emitter, Manager, State};
use tokio::sync::oneshot;

use super::commands::{blocking, MailCommandError, MailHost};

const BUNDLE_ID: &str = "com.ferryx.mobile";
const GOOGLE_SUFFIX: &str = ".apps.googleusercontent.com";
/// `MailAuthRedirectActivity.REDIRECT_FILE`.
const REDIRECT_FILE: &str = "mail-oauth-redirect";
/// The code of a sign-in that failed with no command waiting for it, until the UI shows it.
const FAILURE_FILE: &str = "mail-oauth-failure";
/// Announces that such a sign-in finished, well or badly.
const SIGN_IN_EVENT: &str = "ferryx-mail:sign-in";

/// Build settings. An absent one makes the sign-in that needs it report "not configured".
#[derive(Debug, Clone, Copy, Default)]
struct OAuthConfig<'a> {
    google_ios_client_id: Option<&'a str>,
    google_server_client_id: Option<&'a str>,
    microsoft_android_signature_hash: Option<&'a str>,
}

const BUILD_CONFIG: OAuthConfig<'static> = OAuthConfig {
    google_ios_client_id: option_env!("FERRYX_GOOGLE_IOS_CLIENT_ID"),
    google_server_client_id: option_env!("FERRYX_GOOGLE_SERVER_CLIENT_ID"),
    microsoft_android_signature_hash: option_env!("FERRYX_MICROSOFT_ANDROID_SIGNATURE_HASH"),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    Ios,
    Android,
}

#[derive(Debug, PartialEq, Eq)]
enum Route {
    /// The provider's page, answered by a redirect to this app.
    Browser(Browser),
    /// Android's Google authorization client; there is no redirect and no refresh token.
    GoogleAuthorization,
}

#[derive(Debug, PartialEq, Eq)]
struct Browser {
    client_id: String,
    redirect_uri: String,
    callback_scheme: String,
}

fn not_configured(setting: &str) -> MailCommandError {
    let mut error = MailCommandError::new(
        "OAUTH_NOT_CONFIGURED",
        format!("this sign-in is not set up in this build ({setting})"),
    );
    error.details = json!({ "setting": setting });
    error
}

fn required<'a>(value: Option<&'a str>, setting: &str) -> Result<&'a str, MailCommandError> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| not_configured(setting))
}

fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn route(
    platform: Platform,
    provider: &str,
    config: OAuthConfig<'_>,
) -> Result<Route, MailCommandError> {
    let microsoft = || {
        ferryx_mail::oauth::resolve_client_id("outlook", "")
            .map_err(|_| not_configured("OUTLOOK_CLIENT_ID"))
    };
    match (platform, provider) {
        (Platform::Android, "gmail") => Ok(Route::GoogleAuthorization),
        (Platform::Ios, "gmail") => {
            let setting = "FERRYX_GOOGLE_IOS_CLIENT_ID";
            let client_id = required(config.google_ios_client_id, setting)?;
            let prefix = client_id
                .strip_suffix(GOOGLE_SUFFIX)
                .ok_or_else(|| not_configured(setting))?;
            let callback_scheme = format!("com.googleusercontent.apps.{prefix}");
            Ok(Route::Browser(Browser {
                client_id: client_id.to_string(),
                redirect_uri: format!("{callback_scheme}:/oauth2redirect"),
                callback_scheme,
            }))
        }
        (Platform::Ios, "outlook" | "outlook_graph") => Ok(Route::Browser(Browser {
            client_id: microsoft()?,
            redirect_uri: format!("msauth.{BUNDLE_ID}://auth"),
            callback_scheme: format!("msauth.{BUNDLE_ID}"),
        })),
        (Platform::Android, "outlook" | "outlook_graph") => {
            let hash = required(
                config.microsoft_android_signature_hash,
                "FERRYX_MICROSOFT_ANDROID_SIGNATURE_HASH",
            )?;
            Ok(Route::Browser(Browser {
                client_id: microsoft()?,
                redirect_uri: format!("msauth://{BUNDLE_ID}/{}", percent_encode(hash)),
                callback_scheme: "msauth".to_string(),
            }))
        }
        (_, other) => Err(MailCommandError::new(
            "INVALID_ARGUMENT",
            format!("unknown sign-in provider {other}"),
        )),
    }
}

fn platform() -> Result<Platform, MailCommandError> {
    if cfg!(target_os = "ios") {
        Ok(Platform::Ios)
    } else if cfg!(target_os = "android") {
        Ok(Platform::Android)
    } else {
        Err(unsupported())
    }
}

fn unsupported() -> MailCommandError {
    MailCommandError::new("MAIL_UNSUPPORTED", "sign-in runs only on iOS and Android")
}

fn cancelled() -> MailCommandError {
    MailCommandError::new(
        "OAUTH_CANCELLED",
        "sign-in was cancelled; no account was added",
    )
}

fn mail_error(error: ferryx_mail::error::MailFfiError) -> MailCommandError {
    MailCommandError::new("OAUTH_FAILED", error.to_string())
}

impl From<SignInError> for MailCommandError {
    fn from(error: SignInError) -> Self {
        Self::new(error.code(), error.to_string())
    }
}

/// The command waiting for the redirect of the attempt in progress.
struct Waiting {
    redirect: oneshot::Sender<Result<String, MailCommandError>>,
    /// The app has been behind the browser since the page was opened.
    left: bool,
}

static WAITING: Mutex<Option<Waiting>> = Mutex::new(None);

fn waiting() -> MutexGuard<'static, Option<Waiting>> {
    WAITING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Registers a new waiter; an earlier one is told it was cancelled.
fn wait() -> oneshot::Receiver<Result<String, MailCommandError>> {
    let (redirect, receiver) = oneshot::channel();
    if let Some(earlier) = waiting().replace(Waiting {
        redirect,
        left: false,
    }) {
        let _ = earlier.redirect.send(Err(cancelled()));
    }
    receiver
}

/// `false` when no command is waiting.
fn deliver(outcome: Result<String, MailCommandError>) -> bool {
    waiting()
        .take()
        .is_some_and(|waiter| waiter.redirect.send(outcome).is_ok())
}

/// The app went behind another one.
pub fn suspended() {
    if let Some(waiter) = waiting().as_mut() {
        waiter.left = true;
    }
}

/// Where `MailAuthRedirectActivity` leaves the redirect, which may arrive in a new process.
fn take_redirect(data_dir: &std::path::Path) -> Option<String> {
    let path = data_dir.join(REDIRECT_FILE);
    let redirect = std::fs::read_to_string(&path).ok()?;
    if let Err(error) = std::fs::remove_file(&path) {
        eprintln!("the sign-in redirect file was not removed: {error}");
    }
    Some(redirect.trim().to_string())
}

/// Hands the redirect to the waiting command, or returns it when none waits. Without a redirect
/// it ends the wait of a command whose user has come back.
fn claim_redirect(data_dir: &std::path::Path) -> Option<String> {
    // Resume and focus arrive together. The claim lasts until the redirect is delivered, or the
    // one that finds no file would cancel the wait the other is about to answer.
    static CLAIM: Mutex<()> = Mutex::new(());
    let _claim = CLAIM
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(redirect) = take_redirect(data_dir) else {
        let abandoned = waiting().take_if(|waiter| waiter.left);
        if let Some(waiter) = abandoned {
            let _ = waiter.redirect.send(Err(cancelled()));
        }
        return None;
    };
    (!deliver(Ok(redirect.clone()))).then_some(redirect)
}

/// Keeps `code` for the UI. A redirect that belongs to no pending sign-in is not the user's
/// failure: any app can send one.
fn record_failure(data_dir: &std::path::Path, code: &str) {
    if matches!(
        code,
        "OAUTH_NO_PENDING" | "OAUTH_REDIRECT_MISMATCH" | "OAUTH_STATE_MISMATCH"
    ) {
        return;
    }
    if let Err(error) = std::fs::write(data_dir.join(FAILURE_FILE), code) {
        eprintln!("the sign-in failure was not kept: {error}");
    }
}

/// The kept failure, shown once.
fn take_failure(data_dir: &std::path::Path) -> Option<String> {
    let path = data_dir.join(FAILURE_FILE);
    let code = std::fs::read_to_string(&path).ok()?;
    if let Err(error) = std::fs::remove_file(&path) {
        eprintln!("the sign-in failure file was not removed: {error}");
    }
    Some(code)
}

/// Android: the app is in front again, or just launched. A redirect goes to the waiting command,
/// or is finished here when the process that started the sign-in is gone. Returning without one
/// ends the wait; the attempt stays valid should the browser still deliver it.
pub fn resume<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if !cfg!(target_os = "android") {
        return;
    }
    let host = Arc::clone(app.state::<Arc<MailHost>>().inner());
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let data_dir = match host.data_dir() {
            Ok(data_dir) => data_dir,
            Err(error) => return eprintln!("sign-in redirect not read: {}", error.code),
        };
        let Some(redirect) = claim_redirect(&data_dir) else {
            return;
        };
        if let Err(error) = finish(&host, &redirect) {
            eprintln!("sign-in did not finish after a restart: {}", error.code);
            record_failure(&data_dir, &error.code);
        }
        if let Err(error) = app.emit(SIGN_IN_EVENT, ()) {
            eprintln!("the sign-in result was not announced: {error}");
        }
    });
}

/// Opens the store if needed. Blocking.
fn store(host: &MailHost) -> Result<Arc<ferryx_mail::state::AppCtx>, MailCommandError> {
    host.ensure_open()?;
    ferryx_mail::state::ctx().map_err(mail_error)
}

/// Blocking.
fn finish(host: &MailHost, redirect: &str) -> Result<SignedIn, MailCommandError> {
    let ctx = store(host)?;
    let data_dir = host.data_dir()?;
    Ok(native::finish(
        &data_dir,
        &ctx.credential_key,
        &ctx.pool,
        redirect,
    )?)
}

/// Drops the pending attempt. Blocking.
fn forget(host: &MailHost, state: &str) -> Result<bool, MailCommandError> {
    let ctx = store(host)?;
    native::cancel(&host.data_dir()?, &ctx.credential_key, state).map_err(mail_error)
}

struct Attempt {
    provider: String,
    browser: Browser,
    purpose: Purpose,
    reauthorize_account_id: Option<String>,
    nonce: Option<String>,
}

/// Opens the provider page, waits for the redirect and exchanges it.
async fn browser_sign_in(
    window: tauri::WebviewWindow,
    host: Arc<MailHost>,
    attempt: Attempt,
) -> Result<(String, SignedIn), MailCommandError> {
    let scheme = attempt.browser.callback_scheme.clone();
    let starting = Arc::clone(&host);
    let started = blocking(move || {
        let ctx = store(&starting)?;
        let request = NativeSignIn {
            provider: &attempt.provider,
            client_id: &attempt.browser.client_id,
            redirect_uri: &attempt.browser.redirect_uri,
            purpose: attempt.purpose,
            reauthorize_account_id: attempt.reauthorize_account_id,
            nonce: attempt.nonce.as_deref(),
        };
        native::begin(&starting.data_dir()?, &ctx.credential_key, request).map_err(mail_error)
    })
    .await?;
    let receiver = wait();
    let redirect = match open_page(&window, &started.auth_url, &scheme) {
        Ok(()) => receiver.await.unwrap_or_else(|_| Err(cancelled())),
        Err(error) => Err(error),
    };
    let redirect = match redirect {
        Ok(redirect) => redirect,
        Err(error) => {
            // iOS cannot deliver a redirect once its sheet is closed.
            if cfg!(target_os = "ios") {
                let state = started.state;
                blocking(move || forget(&host, &state)).await?;
            }
            return Err(error);
        }
    };
    let signed_in = blocking(move || finish(&host, &redirect)).await?;
    Ok((started.state, signed_in))
}

#[cfg(target_os = "ios")]
fn open_page(
    window: &tauri::WebviewWindow,
    url: &str,
    scheme: &str,
) -> Result<(), MailCommandError> {
    super::oauth_ios::present(window, url.to_string(), scheme.to_string(), |redirect| {
        deliver(redirect.ok_or_else(cancelled));
    })
    .map_err(|error| MailCommandError::new("OAUTH_FAILED", error))
}

#[cfg(target_os = "android")]
fn open_page(_: &tauri::WebviewWindow, url: &str, _: &str) -> Result<(), MailCommandError> {
    super::oauth_android::open_browser(url)
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn open_page(_: &tauri::WebviewWindow, _: &str, _: &str) -> Result<(), MailCommandError> {
    Err(unsupported())
}

/// Gmail on Android: the visible authorization, then the account. Blocking.
#[cfg(target_os = "android")]
fn google_authorization(
    host: &MailHost,
    reauthorize_account_id: Option<&str>,
) -> Result<(), MailCommandError> {
    let ctx = store(host)?;
    let email = match reauthorize_account_id {
        Some(id) => {
            ctx.with_db(|conn| ferryx_mail::account::load_account(conn, id))
                .map_err(mail_error)?
                .email
        }
        None => String::new(),
    };
    let token = super::oauth_android::authorize_google(&email)?;
    native::complete_host_sign_in(
        &ctx.pool,
        &ctx.credential_key,
        token,
        reauthorize_account_id,
    )
    .map_err(mail_error)?;
    Ok(())
}

#[cfg(not(target_os = "android"))]
fn google_authorization(_: &MailHost, _: Option<&str>) -> Result<(), MailCommandError> {
    Err(unsupported())
}

#[derive(Debug, Clone, Serialize)]
pub struct OAuthStarted {
    pub state: String,
}

/// Resolves when the account exists; a refusal, denial or cancellation rejects.
#[tauri::command]
pub async fn cmd_mail_oauth_start(
    window: tauri::WebviewWindow,
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    provider: String,
    reauthorize_account_id: String,
) -> Result<OAuthStarted, MailCommandError> {
    mail.authorize(&launch)?;
    let host = Arc::clone(mail.inner());
    // A new attempt replaces the failure of an earlier one.
    let stale = Arc::clone(&host);
    blocking(move || {
        take_failure(&stale.data_dir()?);
        Ok(())
    })
    .await?;
    let reauthorize = Some(reauthorize_account_id).filter(|id| !id.is_empty());
    let state = match route(platform()?, &provider, BUILD_CONFIG)? {
        Route::GoogleAuthorization => {
            blocking(move || google_authorization(&host, reauthorize.as_deref())).await?;
            "google-authorization".to_string()
        }
        Route::Browser(browser) => {
            let attempt = Attempt {
                provider,
                browser,
                purpose: Purpose::Account,
                reauthorize_account_id: reauthorize,
                nonce: None,
            };
            browser_sign_in(window, host, attempt).await?.0
        }
    };
    Ok(OAuthStarted { state })
}

/// The code of a sign-in that failed while nothing was waiting for it, for example after the
/// system killed the app behind the browser. Returned once.
#[tauri::command]
pub async fn cmd_mail_oauth_take_failure(
    mail: State<'_, Arc<MailHost>>,
    launch: String,
) -> Result<Option<String>, MailCommandError> {
    mail.authorize(&launch)?;
    let host = Arc::clone(mail.inner());
    blocking(move || Ok(take_failure(&host.data_dir()?))).await
}

#[tauri::command]
pub async fn cmd_mail_oauth_cancel(
    app: tauri::AppHandle,
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    state: String,
) -> Result<Value, MailCommandError> {
    mail.authorize(&launch)?;
    close_page(&app);
    let delivered = deliver(Err(cancelled()));
    let host = Arc::clone(mail.inner());
    let dropped = blocking(move || forget(&host, &state)).await?;
    Ok(json!({ "accepted": delivered || dropped }))
}

#[cfg(target_os = "ios")]
fn close_page(app: &tauri::AppHandle) {
    super::oauth_ios::cancel(app);
}

/// The system browser is not the app's to close.
#[cfg(not(target_os = "ios"))]
fn close_page(_: &tauri::AppHandle) {}

/// The separate Graph `Mail.ReadBasic` consent that Outlook new-mail alerts need.
#[tauri::command]
pub async fn cmd_mail_graph_alerts_consent(
    window: tauri::WebviewWindow,
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    account_id: String,
) -> Result<(), MailCommandError> {
    mail.authorize(&launch)?;
    let Route::Browser(browser) = route(platform()?, "outlook", BUILD_CONFIG)? else {
        return Err(unsupported());
    };
    let attempt = Attempt {
        provider: "outlook".to_string(),
        browser,
        purpose: Purpose::MailAlerts,
        reauthorize_account_id: Some(account_id),
        nonce: None,
    };
    browser_sign_in(window, Arc::clone(mail.inner()), attempt)
        .await
        .map(drop)
}

/// A Google ID token for relay registration. It is returned to the caller and never stored.
#[tauri::command]
pub async fn cmd_mail_google_id_token(
    window: tauri::WebviewWindow,
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    nonce: String,
) -> Result<String, MailCommandError> {
    mail.authorize(&launch)?;
    match platform()? {
        Platform::Android => {
            let client_id = required(
                BUILD_CONFIG.google_server_client_id,
                "FERRYX_GOOGLE_SERVER_CLIENT_ID",
            )?;
            google_id_token(client_id, nonce).await
        }
        Platform::Ios => {
            let Route::Browser(browser) = route(Platform::Ios, "gmail", BUILD_CONFIG)? else {
                return Err(unsupported());
            };
            let attempt = Attempt {
                provider: "gmail".to_string(),
                browser,
                purpose: Purpose::IdentityToken,
                reauthorize_account_id: None,
                nonce: Some(nonce),
            };
            let host = Arc::clone(mail.inner());
            match browser_sign_in(window, host, attempt).await?.1 {
                SignedIn::IdentityToken(token) => Ok(token),
                SignedIn::Account(_) => Err(unsupported()),
            }
        }
    }
}

#[cfg(target_os = "android")]
async fn google_id_token(
    client_id: &'static str,
    nonce: String,
) -> Result<String, MailCommandError> {
    blocking(move || super::oauth_android::google_id_token(client_id, &nonce)).await
}

#[cfg(not(target_os = "android"))]
async fn google_id_token(_: &str, _: String) -> Result<String, MailCommandError> {
    Err(unsupported())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIGURED: OAuthConfig<'static> = OAuthConfig {
        google_ios_client_id: Some("123-abc.apps.googleusercontent.com"),
        google_server_client_id: Some("web"),
        microsoft_android_signature_hash: Some("ab+/cd="),
    };

    fn redirect_of(platform: Platform, provider: &str) -> String {
        match route(platform, provider, CONFIGURED).expect("configured") {
            Route::Browser(browser) => browser.redirect_uri,
            Route::GoogleAuthorization => String::new(),
        }
    }

    #[test]
    fn redirects_are_the_registered_forms() {
        assert_eq!(
            redirect_of(Platform::Ios, "gmail"),
            "com.googleusercontent.apps.123-abc:/oauth2redirect"
        );
        assert_eq!(
            redirect_of(Platform::Ios, "outlook"),
            "msauth.com.ferryx.mobile://auth"
        );
        assert_eq!(
            redirect_of(Platform::Android, "outlook"),
            "msauth://com.ferryx.mobile/ab%2B%2Fcd%3D"
        );
        assert_eq!(
            route(Platform::Android, "gmail", OAuthConfig::default()).unwrap(),
            Route::GoogleAuthorization
        );
    }

    #[test]
    fn a_missing_build_setting_is_reported_as_not_configured() {
        for (platform, provider, setting) in [
            (Platform::Ios, "gmail", "FERRYX_GOOGLE_IOS_CLIENT_ID"),
            (
                Platform::Android,
                "outlook",
                "FERRYX_MICROSOFT_ANDROID_SIGNATURE_HASH",
            ),
        ] {
            let error = route(platform, provider, OAuthConfig::default()).expect_err(setting);
            assert_eq!(error.code, "OAUTH_NOT_CONFIGURED");
            assert_eq!(error.details["setting"], setting);
        }
    }

    #[test]
    fn a_failure_without_a_waiting_command_is_shown_once_and_forged_redirects_never() {
        let dir = tempfile::tempdir().unwrap();
        for code in [
            "OAUTH_NO_PENDING",
            "OAUTH_REDIRECT_MISMATCH",
            "OAUTH_STATE_MISMATCH",
        ] {
            record_failure(dir.path(), code);
        }
        assert_eq!(take_failure(dir.path()), None);
        record_failure(dir.path(), "OAUTH_DENIED");
        assert_eq!(take_failure(dir.path()).as_deref(), Some("OAUTH_DENIED"));
        assert_eq!(take_failure(dir.path()), None);
    }

    // One test: the waiter is process-wide.
    #[test]
    fn a_redirect_reaches_the_waiting_sign_in_once_and_a_new_one_cancels_the_old() {
        let mut first = wait();
        let mut second = wait();
        assert_eq!(
            first.try_recv().unwrap().unwrap_err().code,
            "OAUTH_CANCELLED"
        );
        assert!(deliver(Ok("redirect".into())));
        assert_eq!(second.try_recv().unwrap().unwrap(), "redirect");
        assert!(!deliver(Ok("again".into())));

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(REDIRECT_FILE), "msauth://x?code=1\n").unwrap();
        assert_eq!(
            take_redirect(dir.path()).as_deref(),
            Some("msauth://x?code=1")
        );
        assert_eq!(take_redirect(dir.path()), None);

        // Resume and focus look for it at once: whichever comes second must not cancel the wait.
        for _ in 0..64 {
            let mut waiter = wait();
            suspended();
            std::fs::write(dir.path().join(REDIRECT_FILE), "msauth://x?code=1").unwrap();
            let together = std::sync::Barrier::new(2);
            let resume = || {
                together.wait();
                claim_redirect(dir.path())
            };
            let unclaimed = std::thread::scope(|scope| {
                let (one, other) = (scope.spawn(resume), scope.spawn(resume));
                [one.join().unwrap(), other.join().unwrap()]
            });
            assert_eq!(unclaimed, [None, None]);
            assert_eq!(waiter.try_recv().unwrap().unwrap(), "msauth://x?code=1");
        }
        let mut abandoned = wait();
        suspended();
        assert_eq!(claim_redirect(dir.path()), None);
        assert_eq!(
            abandoned.try_recv().unwrap().unwrap_err().code,
            "OAUTH_CANCELLED"
        );
    }
}
