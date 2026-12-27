// Copyright 2026 Maho Browser. All rights reserved.

//! OAuth2 PKCE onboarding for IMAP/SMTP providers (Gmail, Microsoft).
//!
//! The Rust crate owns only the token-side of the flow: it mints the PKCE
//! challenge and authorization URL (`start_oauth`), and later exchanges the
//! authorization code the browser delivers for tokens and creates the account
//! (`complete_oauth`). Opening a system browser / binding a loopback listener
//! is a C++-layer concern and deliberately NOT done here.
//!
//! Network calls live behind [`transport::OAuthTransport`] so unit tests inject
//! a fake and never touch the wire; live exchange is manual-QA only.
//!
//! [`loopback`] adds the browser-specific split: because only the C++ layer can
//! open a Maho tab, mail-core binds the ephemeral loopback redirect listener and
//! returns the authorization URL for the browser to open, then a background
//! thread catches the redirect and drives [`complete_oauth`].

pub mod host_token;
mod loopback;
pub mod native;
mod transport;

pub use loopback::{sign_in_with_oauth_loopback, sign_in_with_oauth_loopback_with_options};

use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Instant;

use ferryx_mail_core::models::account::{AccountResponse, CreateAccountRequest, Encryption};

use crate::account;
use crate::error::{MailFfiError, Result};
use crate::state::{self, PkceEntry};

use transport::{OAuthTransport, ReqwestTransport, TokenExchange, TokenExchangeRequest, UserInfo};

struct ProviderConfig {
    auth_endpoint: &'static str,
    userinfo_endpoint: &'static str,
    scopes: &'static str,
    imap_host: &'static str,
    imap_port: u16,
    smtp_host: &'static str,
    smtp_port: u16,
}

/// The scope profile of the separate Graph consent for new-mail subscriptions.
const MAIL_ALERTS_PROFILE: &str = "mail_alerts";
const MAIL_ALERTS_SCOPES: &str =
    "https://graph.microsoft.com/Mail.ReadBasic offline_access openid email profile";

fn provider_config(provider: &str) -> Result<ProviderConfig> {
    match provider {
        "gmail" => Ok(ProviderConfig {
            auth_endpoint: "https://accounts.google.com/o/oauth2/v2/auth",
            userinfo_endpoint: "https://openidconnect.googleapis.com/v1/userinfo",
            scopes: "https://mail.google.com/ https://www.googleapis.com/auth/calendar.events https://www.googleapis.com/auth/calendar.calendarlist.readonly openid email profile",
            imap_host: "imap.gmail.com",
            imap_port: 993,
            smtp_host: "smtp.gmail.com",
            smtp_port: 587,
        }),
        "outlook" => Ok(ProviderConfig {
            auth_endpoint: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
            userinfo_endpoint: "https://graph.microsoft.com/oidc/userinfo",
            scopes: "https://outlook.office365.com/IMAP.AccessAsUser.All https://outlook.office365.com/SMTP.Send offline_access openid email profile",
            imap_host: "outlook.office365.com",
            imap_port: 993,
            smtp_host: "smtp.office365.com",
            smtp_port: 587,
        }),
        // An existing Microsoft 365 account moving off IMAP and SMTP AUTH. Its servers are
        // the Exchange Online ones it already has.
        GRAPH_PROVIDER => Ok(ProviderConfig {
            scopes: "https://graph.microsoft.com/Mail.ReadWrite https://graph.microsoft.com/Mail.Send offline_access openid email profile",
            ..provider_config("outlook")?
        }),
        other => Err(MailFfiError::InvalidRequest(format!(
            "unknown oauth provider {other}"
        ))),
    }
}

/// The sign-in that grants Microsoft Graph instead of IMAP and SMTP.
pub const GRAPH_PROVIDER: &str = "outlook_graph";

/// The app registration a provider signs in with.
fn registration(provider: &str) -> &str {
    if provider == GRAPH_PROVIDER {
        "outlook"
    } else {
        provider
    }
}

/// Derive the RFC 7636 S256 code challenge from a verifier:
/// `BASE64URL-NO-PAD(SHA256(ASCII(verifier)))`.
pub fn pkce_challenge(verifier: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    BASE64_URL_SAFE_NO_PAD.encode(hasher.finalize())
}

/// Generate a `(verifier, S256 challenge)` PKCE pair. The verifier is 32 random
/// bytes (base64url-no-pad → 43 chars, within RFC 7636's 43–128 range).
pub fn generate_pkce() -> (String, String) {
    let verifier = BASE64_URL_SAFE_NO_PAD.encode(random_bytes_32());
    let challenge = pkce_challenge(&verifier);
    (verifier, challenge)
}

fn generate_state() -> String {
    BASE64_URL_SAFE_NO_PAD.encode(random_bytes_32())
}

fn random_bytes_32() -> [u8; 32] {
    let mut out = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut out);
    out
}

/// Authorization URL + opaque CSRF/lookup state returned to the caller.
#[derive(Debug, Clone, Serialize)]
pub struct StartOAuthResponse {
    pub state: String,
    pub auth_url: String,
}

/// Optional identity-binding inputs supplied by the main Google sign-in flow.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct StartOAuthOptions {
    #[serde(default)]
    pub login_hint: Option<String>,
    #[serde(default)]
    pub expected_google_sub: Option<String>,
    #[serde(default)]
    pub reauthorize_account_id: Option<String>,
    #[serde(default)]
    pub scope_profile: Option<String>,
}

/// Optional completion input for platforms that complete outside the pending
/// start flow. A value here overrides the subject captured at start.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CompleteOAuthOptions {
    #[serde(default)]
    pub expected_google_sub: Option<String>,
}

fn normalize_expected_google_sub(value: Option<String>) -> Result<Option<String>> {
    match value {
        Some(value) => {
            let normalized = value.trim();
            if normalized.is_empty() {
                return Err(MailFfiError::InvalidRequest(
                    "expected_google_sub must not be empty or whitespace".to_string(),
                ));
            }
            Ok(Some(normalized.to_string()))
        }
        None => Ok(None),
    }
}

/// Build the provider authorization URL with PKCE S256, correctly
/// percent-encoded (via the `url` crate re-exported by reqwest — no extra dep).
pub fn build_authorization_url(
    provider: &str,
    client_id: &str,
    redirect_uri: &str,
    challenge: &str,
    state: &str,
    scopes: &str,
) -> Result<String> {
    build_authorization_url_with_options(
        provider,
        client_id,
        redirect_uri,
        challenge,
        state,
        scopes,
        &StartOAuthOptions::default(),
    )
}

pub fn build_authorization_url_with_options(
    provider: &str,
    client_id: &str,
    redirect_uri: &str,
    challenge: &str,
    state: &str,
    scopes: &str,
    options: &StartOAuthOptions,
) -> Result<String> {
    let config = provider_config(provider)?;
    let mut url = reqwest::Url::parse(config.auth_endpoint)
        .map_err(|e| MailFfiError::OAuth(format!("authorization url build failed: {e}")))?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", scopes)
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent")
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state);
        if provider == "gmail" {
            query.append_pair("include_granted_scopes", "true");
        }
        if let Some(login_hint) = options
            .login_hint
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            query.append_pair("login_hint", login_hint);
        }
    }
    Ok(url.into())
}

/// Ferryx's own Google OAuth desktop registration (project maho, brand
/// "Ferryx", client "Ferryx Desktop"). This is the identity the consent screen
/// shows as "Ferryx". It is a public desktop client (a loopback redirect +
/// PKCE), so the embedded "secret" is not a credential; it accepts any
/// `http://127.0.0.1:<port>` / `http://localhost:<port>` redirect and carries
/// the Gmail scope mail onboarding needs. Shipping it means Gmail sign-in works
/// out of the box and shows Ferryx on the consent screen instead of failing
/// with "missing client_id" or borrowing another app's identity. A first-party
/// `GMAIL_CLIENT_ID` baked at build time always wins over this default.
const DEFAULT_GMAIL_CLIENT_ID: &str =
    "789444705286-c0roj9f9vs7d37mmlgtfj0eletq1pqdf.apps.googleusercontent.com";
// Compiled out of phone builds, so the shipped app does not contain it.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
const DEFAULT_GMAIL_CLIENT_SECRET: &str = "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";
/// Outlook signs in with Ferryx's own Microsoft Entra registration (desktop
/// public client), so the consent screen shows Ferryx out of the box instead of
/// borrowing another app's identity. A first-party `OUTLOOK_CLIENT_ID` baked at
/// build time always wins over this default.
const DEFAULT_OUTLOOK_CLIENT_ID: &str = "cd096c5b-e91c-42ec-92e1-efba1b3c92ed";

/// Resolve the effective OAuth client_id for `provider`.
///
/// Priority: a build-time-baked `GMAIL_CLIENT_ID` / `OUTLOOK_CLIENT_ID` (first-party)
/// always wins, then the built-in Ferryx identity for Gmail/Outlook, then a
/// caller-supplied value for providers with no known identity (self-hosted/custom
/// setups). The built-in identity is never overridable by the caller, because this
/// value reaches the authorization URL: letting an untrusted caller override the
/// client_id for a known provider would point the consent screen at a third-party
/// OAuth app and hand that app the resulting grant. Returns `InvalidRequest`
/// (never a panic) only when no client_id is available at all.
pub fn resolve_client_id(provider: &str, client_id: &str) -> Result<String> {
    let provider = registration(provider);
    let baked = match provider {
        "gmail" => option_env!("GMAIL_CLIENT_ID"),
        "outlook" => option_env!("OUTLOOK_CLIENT_ID"),
        _ => None,
    };
    if let Some(value) = baked.filter(|value| !value.is_empty()) {
        return Ok(value.to_string());
    }
    let built_in = match provider {
        "gmail" => Some(DEFAULT_GMAIL_CLIENT_ID),
        "outlook" => Some(DEFAULT_OUTLOOK_CLIENT_ID),
        _ => None,
    };
    if let Some(value) = built_in {
        return Ok(value.to_string());
    }
    // No known identity for this provider: fall back to the caller value.
    if !client_id.is_empty() {
        return Ok(client_id.to_string());
    }
    Err(MailFfiError::InvalidRequest(format!(
        "missing client_id for provider {provider}"
    )))
}

/// True when `redirect_uri` is an OAuth redirect Maho is willing to use.
///
/// Only loopback redirects are accepted. The redirect target is embedded in the
/// authorization URL, so an arbitrary value would let a caller have the
/// provider deliver the authorization code to a remote endpoint it controls.
pub fn is_allowed_redirect_uri(redirect_uri: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(redirect_uri) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    matches!(
        url.host_str(),
        Some("127.0.0.1") | Some("localhost") | Some("[::1]")
    )
}

/// Resolve the OAuth client secret for `provider`.
///
/// Priority: a build-time-baked `GMAIL_CLIENT_SECRET` / `OUTLOOK_CLIENT_SECRET`
/// (first-party, confidential client) wins, then the built-in Ferryx Gmail secret.
/// That secret belongs to a public desktop OAuth client (it is not a confidential
/// server credential) and is only ever sent to Google's token endpoint over TLS;
/// it is never accepted from renderer-controlled onboarding input. Outlook's
/// built-in registration is a pure PKCE public client, so it has no secret. An
/// empty result is omitted from the token request.
pub fn resolve_client_secret(provider: &str, client_secret: &str) -> String {
    let provider = registration(provider);
    // Phone registrations are public clients: nothing is baked into or added by a phone build.
    #[cfg(any(target_os = "ios", target_os = "android"))]
    {
        let _ = provider;
        client_secret.to_string()
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        desktop_client_secret(provider, client_secret)
    }
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn desktop_client_secret(provider: &str, client_secret: &str) -> String {
    let baked = match provider {
        "gmail" => option_env!("GMAIL_CLIENT_SECRET"),
        "outlook" => option_env!("OUTLOOK_CLIENT_SECRET"),
        _ => None,
    };
    if let Some(value) = baked.filter(|value| !value.is_empty()) {
        return value.to_string();
    }
    if provider == "gmail" {
        return DEFAULT_GMAIL_CLIENT_SECRET.to_string();
    }
    client_secret.to_string()
}

/// Begin PKCE onboarding: mint verifier/challenge/state, register the pending
/// entry, and return the authorization URL for the browser to open.
pub fn start_oauth(
    provider: &str,
    client_id: &str,
    redirect_uri: &str,
) -> Result<StartOAuthResponse> {
    start_oauth_with_options(
        provider,
        client_id,
        redirect_uri,
        StartOAuthOptions::default(),
    )
}

pub fn start_oauth_with_options(
    provider: &str,
    client_id: &str,
    redirect_uri: &str,
    options: StartOAuthOptions,
) -> Result<StartOAuthResponse> {
    let expected_google_sub = normalize_expected_google_sub(options.expected_google_sub.clone())?;
    let config = provider_config(provider)?;
    if !is_allowed_redirect_uri(redirect_uri) {
        return Err(MailFfiError::InvalidRequest(
            "redirect_uri must be a loopback address".to_string(),
        ));
    }
    let client_id = resolve_client_id(provider, client_id)?;
    let client_secret = resolve_client_secret(provider, "");
    let (verifier, challenge) = generate_pkce();
    let state_token = generate_state();
    let scope_profile = options.scope_profile.clone();
    let scopes = if provider == "outlook" && scope_profile.as_deref() == Some("calendar") {
        "https://graph.microsoft.com/Calendars.ReadWrite offline_access openid email profile"
    } else {
        config.scopes
    };
    let auth_url = build_authorization_url_with_options(
        provider,
        &client_id,
        redirect_uri,
        &challenge,
        &state_token,
        scopes,
        &options,
    )?;

    state::pending_pkce().insert(
        state_token.clone(),
        PkceEntry {
            code_verifier: verifier,
            provider: provider.to_string(),
            client_id,
            client_secret,
            redirect_uri: redirect_uri.to_string(),
            expected_google_sub,
            reauthorize_account_id: options.reauthorize_account_id,
            scope_profile,
            created_at: Instant::now(),
        },
    );

    Ok(StartOAuthResponse {
        state: state_token,
        auth_url,
    })
}

/// Where the completion gets its database connection for the final write.
///
/// The token exchange and userinfo fetch are network round trips (up to 30 s each); the
/// shared connection must not be held across them, or every other mail call stalls. A
/// [`PoolConn`] takes the connection only for the persisting step.
trait ConnSource {
    fn with_conn<T>(&mut self, work: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T>;
}

impl ConnSource for &mut Connection {
    fn with_conn<T>(&mut self, work: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        work(&mut **self)
    }
}

/// Takes the shared connection from the pool only when the account is written.
pub(crate) struct PoolConn<'a>(pub(crate) &'a ferryx_mail_core::db::SqlitePool);

impl ConnSource for PoolConn<'_> {
    fn with_conn<T>(&mut self, work: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut conn = self
            .0
            .get()
            .map_err(|e| MailFfiError::Pool(e.to_string()))?;
        work(&mut conn)
    }
}

fn account_request(
    config: &ProviderConfig,
    auth_type: String,
    userinfo: UserInfo,
    client_id: String,
    client_secret: Option<String>,
    token: TokenExchange,
) -> CreateAccountRequest {
    CreateAccountRequest {
        email: userinfo.email.clone(),
        display_name: userinfo.name,
        auth_type: Some(auth_type),
        imap_host: config.imap_host.to_string(),
        imap_port: config.imap_port,
        imap_encryption: Encryption::Tls,
        smtp_host: config.smtp_host.to_string(),
        smtp_port: config.smtp_port,
        smtp_encryption: Encryption::StartTls,
        username: userinfo.email,
        password: None,
        oauth2_client_id: Some(client_id),
        oauth2_client_secret: client_secret,
        oauth2_access_token: Some(token.access_token),
        oauth2_refresh_token: token.refresh_token,
        oauth2_expires_at: token.expires_at,
        tls_pin_sha256: None,
    }
}

struct OAuthCompletion<'a, C: ConnSource> {
    conn: C,
    credential_key: &'a [u8; 32],
    transport: &'a dyn OAuthTransport,
}

impl<C: ConnSource> OAuthCompletion<'_, C> {
    #[cfg(test)]
    fn complete(&mut self, state_token: &str, code: &str) -> Result<AccountResponse> {
        self.complete_with_options(state_token, code, CompleteOAuthOptions::default())
    }

    fn complete_with_options(
        &mut self,
        state_token: &str,
        code: &str,
        options: CompleteOAuthOptions,
    ) -> Result<AccountResponse> {
        if code.trim().is_empty() {
            return Err(MailFfiError::OAuth("empty authorization code".to_string()));
        }
        let completion_expected_google_sub =
            normalize_expected_google_sub(options.expected_google_sub)?;
        let (entry, completion) = state::pending_pkce().begin(state_token)?;
        let captured_expected_google_sub =
            normalize_expected_google_sub(entry.expected_google_sub.clone())?;

        let config = provider_config(&entry.provider)?;
        let auth_type = format!("oauth2_{}", registration(&entry.provider));
        let token_url = account::token_endpoint(&auth_type)
            .ok_or_else(|| MailFfiError::OAuth(format!("unknown provider {}", entry.provider)))?;

        let token = self.transport.exchange_code(&TokenExchangeRequest {
            token_url,
            client_id: &entry.client_id,
            client_secret: &entry.client_secret,
            redirect_uri: &entry.redirect_uri,
            code,
            verifier: &entry.code_verifier,
        })?;
        let userinfo = self
            .transport
            .fetch_userinfo(config.userinfo_endpoint, &token.access_token)?;

        let expected_google_sub = completion_expected_google_sub.or(captured_expected_google_sub);
        if entry.provider == "gmail" {
            if let Some(expected) = expected_google_sub {
                let actual = userinfo
                    .subject
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or(MailFfiError::GoogleIdentityMissingSubject)?;
                if actual != expected {
                    return Err(MailFfiError::GoogleIdentityMismatch {
                        expected,
                        actual: actual.to_string(),
                    });
                }
            }
        }

        let request = account_request(
            &config,
            auth_type,
            userinfo,
            entry.client_id,
            Some(entry.client_secret).filter(|s| !s.is_empty()),
            token,
        );
        let credential_key = self.credential_key;
        if entry.provider == GRAPH_PROVIDER {
            let account_id = entry.reauthorize_account_id.ok_or_else(|| {
                MailFfiError::InvalidRequest(
                    "Microsoft Graph is offered to an account that already exists".into(),
                )
            })?;
            // Checked before anything is written, so a refusal changes nothing.
            self.transport
                .verify_graph_mailbox(request.oauth2_access_token.as_deref().unwrap_or_default())?;
            let conn = &mut self.conn;
            return completion.commit(|| {
                conn.with_conn(|conn| {
                    crate::graph::access::switch_to_graph(
                        conn,
                        credential_key,
                        &account_id,
                        request,
                    )
                })
            });
        }
        let conn = &mut self.conn;
        let graph = match entry.scope_profile.as_deref() {
            Some("calendar") => Some(&account::GRAPH_CALENDAR),
            Some(MAIL_ALERTS_PROFILE) => Some(&account::GRAPH_MAIL_ALERTS),
            _ => None,
        };
        if let Some(profile) = graph.filter(|_| entry.provider == "outlook") {
            if let Some(account_id) = entry.reauthorize_account_id {
                let access_token = request.oauth2_access_token.unwrap_or_default();
                let refresh_token = request.oauth2_refresh_token;
                let expires_at = request.oauth2_expires_at;
                return completion.commit(|| {
                    conn.with_conn(|conn| {
                        account::store_graph_token(
                            profile,
                            conn,
                            credential_key,
                            &account_id,
                            &access_token,
                            refresh_token.as_deref(),
                            expires_at.as_deref(),
                        )
                    })
                });
            }
        }
        completion.commit(|| {
            conn.with_conn(|conn| match entry.reauthorize_account_id {
                Some(account_id) => {
                    account::replace_oauth_credentials(conn, credential_key, &account_id, request)
                }
                None => account::create_account(conn, credential_key, request),
            })
        })
    }
}

/// Finish PKCE onboarding: recover the verifier by `state` (rejecting unknown or
/// expired state before any network), exchange the code for tokens, fetch
/// userinfo, and create the account with secrets stored encrypted.
pub fn complete_oauth(
    conn: &mut Connection,
    credential_key: &[u8; 32],
    state_token: &str,
    code: &str,
) -> Result<AccountResponse> {
    complete_oauth_with_options(
        conn,
        credential_key,
        state_token,
        code,
        CompleteOAuthOptions::default(),
    )
}

pub fn complete_oauth_with_options(
    conn: &mut Connection,
    credential_key: &[u8; 32],
    state_token: &str,
    code: &str,
    options: CompleteOAuthOptions,
) -> Result<AccountResponse> {
    OAuthCompletion {
        conn,
        credential_key,
        transport: &ReqwestTransport,
    }
    .complete_with_options(state_token, code, options)
}

/// [`complete_oauth_with_options`] for callers holding the pool rather than a connection: the
/// network exchange runs with no connection held, which is taken only to store the account.
/// Blocking; call it from a blocking thread.
pub(crate) fn complete_oauth_from_pool(
    pool: &ferryx_mail_core::db::SqlitePool,
    credential_key: &[u8; 32],
    state_token: &str,
    code: &str,
    options: CompleteOAuthOptions,
) -> Result<AccountResponse> {
    OAuthCompletion {
        conn: PoolConn(pool),
        credential_key,
        transport: &ReqwestTransport,
    }
    .complete_with_options(state_token, code, options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_random_bytes_32_entropy_not_fixed_uuid_version() {
        let mut all_have_uuid_v4_nibble = true;
        for _ in 0..50 {
            let bytes = random_bytes_32();
            // If random_bytes_32 concatenates two UUIDv4s, byte 6 has fixed version nibble 0x4
            if (bytes[6] >> 4) != 0x4 {
                all_have_uuid_v4_nibble = false;
                break;
            }
        }
        assert!(
            !all_have_uuid_v4_nibble,
            "random_bytes_32 should not be derived from UUIDv4 (fixed version bit 0x4 in byte 6)"
        );
    }
}

#[cfg(test)]
#[path = "oauth_tests.rs"]
mod oauth_tests;

#[cfg(test)]
#[path = "account_review_tests.rs"]
mod account_review_tests;
