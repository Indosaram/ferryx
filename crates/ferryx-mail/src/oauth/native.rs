//! Sign-in inside an app that receives the OAuth redirect itself (the phone), instead of over a
//! loopback listener. The pending attempt is written encrypted under the mail directory, so it
//! survives the process being killed while the browser is in front; it lives 30 minutes and is
//! used once.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use ferryx_mail_core::db::SqlitePool;
use ferryx_mail_core::models::account::AccountResponse;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::host_token::{HostToken, HOST_TOKEN_CLIENT_ID};
use super::transport::{
    OAuthTransport, ReqwestTransport, TokenExchange, TokenExchangeRequest, UserInfo,
};
use super::{
    account_request, build_authorization_url_with_options, generate_pkce, generate_state,
    provider_config, CompleteOAuthOptions, OAuthCompletion, PoolConn, StartOAuthOptions,
    StartOAuthResponse,
};
use crate::account;
use crate::error::{MailFfiError, Result};
use crate::state::{self, PkceEntry};

const TTL_MS: u64 = 30 * 60 * 1000;
const AAD: &[u8] = b"ferryx-mail oauth pending v1";
const IDENTITY_SCOPES: &str = "openid email";

/// Serializes read-check-delete of the pending file, so one redirect is used once.
static PENDING: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Purpose {
    /// Create or repair a mail account.
    Account,
    /// Fetch a Google ID token and keep nothing.
    IdentityToken,
    /// Consent to Graph new-mail subscriptions for an existing Outlook account.
    MailAlerts,
}

pub struct NativeSignIn<'a> {
    pub provider: &'a str,
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
    pub purpose: Purpose,
    pub reauthorize_account_id: Option<String>,
    pub nonce: Option<&'a str>,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    state: String,
    verifier: String,
    provider: String,
    client_id: String,
    redirect_uri: String,
    purpose: Purpose,
    reauthorize_account_id: Option<String>,
    created_at_ms: u64,
}

pub enum SignedIn {
    Account(Box<AccountResponse>),
    /// Never stored.
    IdentityToken(String),
}

#[derive(Debug, Error)]
pub enum SignInError {
    #[error("no sign-in is waiting for this redirect")]
    NoPendingSignIn,
    #[error("the redirect address does not match this sign-in")]
    RedirectMismatch,
    #[error("the redirect belongs to a different sign-in")]
    StateMismatch,
    #[error("access was not granted ({0})")]
    Denied(String),
    #[error("the sign-in took longer than 30 minutes; start again")]
    Expired,
    #[error("the provider did not grant offline access, so no account was added; remove Ferryx from your account's connected apps and sign in again")]
    MissingRefreshToken,
    #[error(transparent)]
    Mail(#[from] MailFfiError),
}

impl SignInError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoPendingSignIn => "OAUTH_NO_PENDING",
            Self::RedirectMismatch => "OAUTH_REDIRECT_MISMATCH",
            Self::StateMismatch => "OAUTH_STATE_MISMATCH",
            Self::Denied(_) => "OAUTH_DENIED",
            Self::Expired => "OAUTH_EXPIRED",
            Self::MissingRefreshToken => "OAUTH_MISSING_REFRESH_TOKEN",
            Self::Mail(_) => "OAUTH_FAILED",
        }
    }
}

/// The scopes a host token provider asks Google for.
pub fn google_scopes() -> Result<&'static str> {
    Ok(provider_config("gmail")?.scopes)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

fn lock() -> MutexGuard<'static, ()> {
    PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn pending_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mail").join("oauth-pending.bin")
}

fn storage(error: impl std::fmt::Display) -> MailFfiError {
    MailFfiError::OAuth(format!("pending sign-in storage: {error}"))
}

fn save(data_dir: &Path, key: &[u8; 32], pending: &Pending) -> Result<()> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(storage)?;
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let plaintext = serde_json::to_vec(pending)?;
    let sealed = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &plaintext,
                aad: AAD,
            },
        )
        .map_err(storage)?;
    let path = pending_path(data_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(storage)?;
    }
    let staged = path.with_extension("tmp");
    std::fs::write(&staged, [nonce.as_slice(), sealed.as_slice()].concat()).map_err(storage)?;
    std::fs::rename(&staged, &path).map_err(storage)
}

/// `None` when nothing is pending, or what is there cannot be opened with this key.
fn load(data_dir: &Path, key: &[u8; 32]) -> Option<Pending> {
    let bytes = std::fs::read(pending_path(data_dir)).ok()?;
    if bytes.len() < 12 {
        return None;
    }
    let (nonce, sealed) = bytes.split_at(12);
    let plaintext = Aes256Gcm::new_from_slice(key)
        .ok()?
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: sealed,
                aad: AAD,
            },
        )
        .ok()?;
    serde_json::from_slice(&plaintext).ok()
}

fn discard(data_dir: &Path) -> Result<()> {
    match std::fs::remove_file(pending_path(data_dir)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(storage(error)),
        _ => Ok(()),
    }
}

/// Writes the pending attempt (replacing an earlier one) and returns the page to open.
pub fn begin(
    data_dir: &Path,
    key: &[u8; 32],
    request: NativeSignIn<'_>,
) -> Result<StartOAuthResponse> {
    begin_at(data_dir, key, request, now_ms())
}

fn begin_at(
    data_dir: &Path,
    key: &[u8; 32],
    request: NativeSignIn<'_>,
    now: u64,
) -> Result<StartOAuthResponse> {
    let config = provider_config(request.provider)?;
    let (verifier, challenge) = generate_pkce();
    let state_token = generate_state();
    let scopes = match request.purpose {
        Purpose::Account => config.scopes,
        Purpose::IdentityToken => IDENTITY_SCOPES,
        Purpose::MailAlerts => {
            // Without an account to attach to, the grant would create a second mailbox.
            if request.provider != "outlook" || request.reauthorize_account_id.is_none() {
                return Err(MailFfiError::InvalidRequest(
                    "new-mail alert consent needs an existing Outlook account".into(),
                ));
            }
            super::MAIL_ALERTS_SCOPES
        }
    };
    let mut auth_url = build_authorization_url_with_options(
        request.provider,
        request.client_id,
        request.redirect_uri,
        &challenge,
        &state_token,
        scopes,
        &StartOAuthOptions::default(),
    )?;
    if let Some(nonce) = request.nonce.filter(|nonce| !nonce.is_empty()) {
        let mut url = reqwest::Url::parse(&auth_url).map_err(storage)?;
        url.query_pairs_mut().append_pair("nonce", nonce);
        auth_url = url.into();
    }
    let pending = Pending {
        state: state_token.clone(),
        verifier,
        provider: request.provider.to_string(),
        client_id: request.client_id.to_string(),
        redirect_uri: request.redirect_uri.to_string(),
        purpose: request.purpose,
        reauthorize_account_id: request.reauthorize_account_id,
        created_at_ms: now,
    };
    let _pending = lock();
    save(data_dir, key, &pending)?;
    Ok(StartOAuthResponse {
        state: state_token,
        auth_url,
    })
}

/// Drops the pending attempt `state`; an empty `state` drops whichever one is pending.
pub fn cancel(data_dir: &Path, key: &[u8; 32], state_token: &str) -> Result<bool> {
    let _pending = lock();
    match load(data_dir, key) {
        Some(pending) if state_token.is_empty() || pending.state == state_token => {
            discard(data_dir)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// The one value of `name`; a repeated parameter is refused.
fn single(params: &[(String, String)], name: &str) -> Option<String> {
    let mut values = params.iter().filter(|(key, _)| key == name);
    let first = values.next()?;
    values.next().is_none().then(|| first.1.clone())
}

/// Checks `callback` against the pending attempt and consumes it. A redirect to another address
/// or with another state leaves the attempt waiting for its own.
fn take(
    data_dir: &Path,
    key: &[u8; 32],
    callback: &str,
    now: u64,
) -> std::result::Result<(Pending, String), SignInError> {
    let _pending = lock();
    let pending = load(data_dir, key).ok_or(SignInError::NoPendingSignIn)?;
    if now.saturating_sub(pending.created_at_ms) >= TTL_MS {
        discard(data_dir)?;
        return Err(SignInError::Expired);
    }
    let address_end = callback.find(['?', '#']).unwrap_or(callback.len());
    if callback[..address_end] != pending.redirect_uri {
        return Err(SignInError::RedirectMismatch);
    }
    let params: Vec<(String, String)> = reqwest::Url::parse(callback)
        .map_err(|_| SignInError::RedirectMismatch)?
        .query_pairs()
        .into_owned()
        .collect();
    if single(&params, "state").as_deref() != Some(pending.state.as_str()) {
        return Err(SignInError::StateMismatch);
    }
    discard(data_dir)?;
    if let Some(error) = single(&params, "error") {
        let error = error
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(64)
            .collect();
        return Err(SignInError::Denied(error));
    }
    let code = single(&params, "code")
        .filter(|code| !code.is_empty())
        .ok_or_else(|| MailFfiError::OAuth("the redirect carried no authorization code".into()))?;
    Ok((pending, code))
}

/// Refuses a grant without a refresh token before anything is stored.
struct RequireRefreshToken<'a> {
    inner: &'a dyn OAuthTransport,
    missing: Cell<bool>,
}

impl OAuthTransport for RequireRefreshToken<'_> {
    fn exchange_code(&self, request: &TokenExchangeRequest<'_>) -> Result<TokenExchange> {
        let token = self.inner.exchange_code(request)?;
        if token.refresh_token.as_deref().is_none_or(str::is_empty) {
            self.missing.set(true);
            return Err(MailFfiError::OAuth("missing refresh_token".into()));
        }
        Ok(token)
    }

    fn fetch_userinfo(&self, userinfo_url: &str, access_token: &str) -> Result<UserInfo> {
        self.inner.fetch_userinfo(userinfo_url, access_token)
    }

    fn verify_graph_mailbox(&self, access_token: &str) -> Result<()> {
        self.inner.verify_graph_mailbox(access_token)
    }
}

/// Exchanges the redirect's code. Blocking; no database connection is held over the network.
pub fn finish(
    data_dir: &Path,
    key: &[u8; 32],
    pool: &SqlitePool,
    callback: &str,
) -> std::result::Result<SignedIn, SignInError> {
    finish_with(data_dir, key, pool, callback, &ReqwestTransport, now_ms())
}

fn finish_with(
    data_dir: &Path,
    key: &[u8; 32],
    pool: &SqlitePool,
    callback: &str,
    transport: &dyn OAuthTransport,
    now: u64,
) -> std::result::Result<SignedIn, SignInError> {
    let (pending, code) = take(data_dir, key, callback, now)?;
    if pending.purpose == Purpose::IdentityToken {
        let token_url = account::token_endpoint(&format!("oauth2_{}", pending.provider))
            .ok_or_else(|| MailFfiError::OAuth("unknown provider".into()))?;
        let id_token = transport.exchange_id_token(&TokenExchangeRequest {
            token_url,
            client_id: &pending.client_id,
            client_secret: "",
            redirect_uri: &pending.redirect_uri,
            code: &code,
            verifier: &pending.verifier,
        })?;
        return Ok(SignedIn::IdentityToken(id_token));
    }
    state::pending_pkce().insert(
        pending.state.clone(),
        PkceEntry {
            code_verifier: pending.verifier,
            provider: pending.provider,
            client_id: pending.client_id,
            // Phone registrations are public clients; the desktop secret is never sent.
            client_secret: String::new(),
            redirect_uri: pending.redirect_uri,
            expected_google_sub: None,
            reauthorize_account_id: pending.reauthorize_account_id,
            scope_profile: (pending.purpose == Purpose::MailAlerts)
                .then(|| super::MAIL_ALERTS_PROFILE.to_string()),
            created_at: Instant::now(),
        },
    );
    let transport = RequireRefreshToken {
        inner: transport,
        missing: Cell::new(false),
    };
    let outcome = OAuthCompletion {
        conn: PoolConn(pool),
        credential_key: key,
        transport: &transport,
    }
    .complete_with_options(&pending.state, &code, CompleteOAuthOptions::default());
    if transport.missing.get() {
        return Err(SignInError::MissingRefreshToken);
    }
    Ok(SignedIn::Account(Box::new(outcome?)))
}

/// Creates or repairs a Gmail account whose tokens stay with the host. Blocking.
pub fn complete_host_sign_in(
    pool: &SqlitePool,
    key: &[u8; 32],
    token: HostToken,
    reauthorize_account_id: Option<&str>,
) -> Result<AccountResponse> {
    host_sign_in_with(pool, key, token, reauthorize_account_id, &ReqwestTransport)
}

fn host_sign_in_with(
    pool: &SqlitePool,
    key: &[u8; 32],
    token: HostToken,
    reauthorize_account_id: Option<&str>,
    transport: &dyn OAuthTransport,
) -> Result<AccountResponse> {
    let config = provider_config("gmail")?;
    let userinfo = transport.fetch_userinfo(config.userinfo_endpoint, &token.access_token)?;
    let request = account_request(
        &config,
        "oauth2_gmail".to_string(),
        userinfo,
        HOST_TOKEN_CLIENT_ID.to_string(),
        None,
        TokenExchange {
            access_token: token.access_token,
            refresh_token: None,
            expires_at: Some(token.expires_at),
        },
    );
    let mut conn = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
    match reauthorize_account_id {
        Some(account_id) => account::replace_oauth_credentials(&mut conn, key, account_id, request),
        None => account::create_account(&mut conn, key, request),
    }
}

#[cfg(test)]
#[path = "native_tests.rs"]
mod native_tests;
