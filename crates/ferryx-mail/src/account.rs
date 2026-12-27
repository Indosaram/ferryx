// Copyright 2026 Maho Browser. All rights reserved.

//! Account auth resolution and IMAP connection establishment.
//!
//! Scope for this task: IMAP onboarding via password and OAuth2 (Gmail /
//! Microsoft). Credentials are read from the `accounts` row columns when
//! present, else decrypted from `encrypted_credentials` with the injected
//! credential key. OAuth2 access tokens are proactively refreshed when expired.
//!
//! DEFERRED (not ported in this task): SMTP send/compose, calendar, PGP, S/MIME,
//! rules, templates, signatures, translation. See `lib.rs` for the full list.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ferryx_mail_core::imap_client::ImapClient;
use ferryx_mail_core::pop3_client::Pop3Client;
use ferryx_mail_core::mailbox::{
    create_backend, MailProtocol, MailboxBackend, MailboxConfig, Pop3Backend, ServerEndpoint,
};
use ferryx_mail_core::tls::{is_loopback_host, normalize_fingerprint};
use ferryx_mail_core::models::account::{
    Account, AccountResponse, CreateAccountRequest, Encryption,
};
use rusqlite::Connection;
use serde::Deserialize;
use uuid::Uuid;

use crate::credentials::{get_encrypted_credential, store_encrypted_credential};
use crate::error::{MailFfiError, Result};
use crate::oauth::host_token::{host_access_token, HostTokenRequest, HOST_TOKEN_CLIENT_ID};
use crate::state::AppCtx;

/// Resolved authentication material for an account.
pub use ferryx_mail_core::mailbox::MailboxAuth as ImapAuth;

#[derive(Clone)]
pub struct AccountAuth {
    pub account: Account,
    pub auth: ImapAuth,
}

/// Load the account row.
pub fn load_account(conn: &Connection, account_id: &str) -> Result<Account> {
    conn.query_row(
        "SELECT id, email, display_name, auth_type, imap_host, imap_port, imap_encryption,
                smtp_host, smtp_port, smtp_encryption, username, oauth2_client_id,
                oauth2_client_secret, oauth2_refresh_token, oauth2_access_token,
                oauth2_expires_at, password, tls_pin_sha256, protocol, created_at, updated_at
         FROM accounts WHERE id = ?1",
        [account_id],
        Account::from_row,
    )
    .map_err(|_| MailFfiError::AccountNotFound(account_id.to_string()))
}

/// Resolve usable IMAP auth for an account, refreshing OAuth2 tokens if needed.
///
/// `credential_key` decrypts values from `encrypted_credentials` when the
/// plaintext columns are empty. On successful OAuth2 refresh the new token is
/// persisted back to the `accounts` row.
pub fn resolve_account_auth(
    conn: &Connection,
    credential_key: &[u8; 32],
    account_id: &str,
) -> Result<AccountAuth> {
    let account = load_account(conn, account_id)?;

    if account.auth_type.starts_with("oauth2") {
        let access_token = resolve_oauth2_access_token(conn, credential_key, &account)?;
        Ok(AccountAuth {
            account,
            auth: ImapAuth::OAuth2 { access_token },
        })
    } else {
        let password = column_or_encrypted(
            account.password.clone(),
            conn,
            credential_key,
            account_id,
            "password",
        )?
        .ok_or_else(|| MailFfiError::MissingCredentials(account_id.to_string()))?;
        Ok(AccountAuth {
            account,
            auth: ImapAuth::Password(password),
        })
    }
}

/// The backend settings of an authenticated account.
fn mailbox_config(resolved: &AccountAuth) -> MailboxConfig {
    let account = &resolved.account;
    MailboxConfig {
        protocol: account.protocol,
        username: account.username.clone(),
        auth: resolved.auth.clone(),
        tls_pin_sha256: account.tls_pin_sha256.clone(),
        incoming: Some(ServerEndpoint {
            host: account.imap_host.clone(),
            port: account.imap_port,
            encryption: account.imap_encryption.clone(),
        }),
        outgoing: Some(ServerEndpoint {
            host: account.smtp_host.clone(),
            port: account.smtp_port,
            encryption: account.smtp_encryption.clone(),
        }),
    }
}

/// Open an authenticated mailbox for the resolved account.
/// Blocking — must be called from a blocking context (e.g. `spawn_blocking`).
pub fn connect_mailbox(resolved: &AccountAuth) -> Result<Box<dyn MailboxBackend>> {
    let config = mailbox_config(resolved);
    let mut mailbox: Box<dyn MailboxBackend> = if config.protocol == MailProtocol::Pop3 {
        Box::new(crate::pop3::Pop3Mailbox::new(
            Pop3Backend::new(config),
            crate::state::ctx()?.pool.clone(),
            resolved.account.id.clone(),
        ))
    } else {
        open_backend(config)?
    };
    mailbox.connect()?;
    Ok(mailbox)
}

/// The backend for `config`, adding the ones that live above the core factory.
pub(crate) fn open_backend(config: MailboxConfig) -> Result<Box<dyn MailboxBackend>> {
    Ok(match config.protocol {
        MailProtocol::Graph => crate::graph::from_config(&config)?,
        MailProtocol::Ews => crate::ews::from_config(&config)?,
        _ => create_backend(config)?,
    })
}

/// Check if an error represents an authentication failure from an IMAP/SMTP server
/// or credential resolution.
pub fn is_auth_error(err: &MailFfiError) -> bool {
    match err {
        MailFfiError::MissingCredentials(_) | MailFfiError::OAuth2Refresh(_) => true,
        MailFfiError::Core(ferryx_mail_core::error::AppError::Auth(_)) => true,
        MailFfiError::Core(ref app_err) => {
            let msg = app_err.to_string().to_uppercase();
            msg.contains("AUTHENTICATIONFAILED")
                || msg.contains("UNAUTHORIZED")
                || msg.contains("INVALID CREDENTIALS")
                || msg.contains("535")
        }
        _ => false,
    }
}

/// Invalidate cached OAuth2 access token in the database so the next
/// `resolve_account_auth` forces a fresh token exchange via the provider.
pub fn invalidate_oauth2_token(conn: &Connection, account_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE accounts SET oauth2_expires_at = '1970-01-01T00:00:00Z' WHERE id = ?1",
        [account_id],
    )
    .map_err(|e| MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e)))?;
    Ok(())
}

/// Open the account's mailbox, with one-shot token refresh and retry on OAuth2
/// authentication failure.
pub fn connect_mailbox_with_retry(
    conn: &Connection,
    credential_key: &[u8; 32],
    resolved: &mut AccountAuth,
) -> Result<Box<dyn MailboxBackend>> {
    connect_imap_with_retry_fn(conn, credential_key, resolved, connect_mailbox)
}

/// Parameterized connection helper accepting a custom connector for testing.
pub fn connect_imap_with_retry_fn<T, F>(
    conn: &Connection,
    credential_key: &[u8; 32],
    resolved: &mut AccountAuth,
    connect: F,
) -> Result<T>
where
    F: Fn(&AccountAuth) -> Result<T>,
{
    match connect(resolved) {
        Ok(client) => Ok(client),
        Err(err) if resolved.account.auth_type.starts_with("oauth2") && is_auth_error(&err) => {
            log::warn!(
                "[mail-ffi] IMAP authentication failed for oauth2 account {}; forcing token refresh and retrying once: {err}",
                resolved.account.id
            );
            invalidate_oauth2_token(conn, &resolved.account.id)?;
            let refreshed = resolve_account_auth(conn, credential_key, &resolved.account.id)?;
            *resolved = refreshed;
            connect(resolved)
        }
        Err(err) => Err(err),
    }
}

fn column_or_encrypted(
    column: Option<String>,
    conn: &Connection,
    credential_key: &[u8; 32],
    account_id: &str,
    credential_type: &str,
) -> Result<Option<String>> {
    if let Some(value) = column {
        if !value.is_empty() {
            return Ok(Some(value));
        }
    }
    get_encrypted_credential(conn, credential_key, account_id, credential_type)
}

fn resolve_oauth2_access_token(
    conn: &Connection,
    credential_key: &[u8; 32],
    account: &Account,
) -> Result<String> {
    let current = column_or_encrypted(
        account.oauth2_access_token.clone(),
        conn,
        credential_key,
        &account.id,
        "oauth2_access_token",
    )?;

    let expired = account
        .oauth2_expires_at
        .as_deref()
        .map(is_expired)
        .unwrap_or(false);

    if let Some(token) = current.as_ref() {
        if !expired {
            return Ok(token.clone());
        }
    }

    match refresh_oauth2_token(conn, credential_key, account) {
        Ok(new_token) => {
            crate::ffi::emit_refresh_succeeded_event(&account.id);
            Ok(new_token)
        }
        Err(refresh_err) => {
            crate::ffi::emit_reauth_event(
                &account.id,
                &account.auth_type,
                classify_reauth_reason(&refresh_err),
            );
            match current {
                Some(token) if !expired => {
                    log::warn!(
                        "[mail-ffi] oauth2 refresh failed for {}, using existing unexpired token: {refresh_err}",
                        account.id
                    );
                    Ok(token)
                }
                _ => Err(refresh_err),
            }
        }
    }
}

fn is_expired(expires_at: &str) -> bool {
    match DateTime::parse_from_rfc3339(expires_at) {
        Ok(dt) => {
            let with_margin = dt.with_timezone(&Utc) - chrono::Duration::minutes(5);
            Utc::now() >= with_margin
        }
        Err(_) => true,
    }
}

fn classify_reauth_reason(err: &MailFfiError) -> &'static str {
    let MailFfiError::OAuth2Refresh(message) = err else {
        return "unknown";
    };
    let lower = message.to_ascii_lowercase();
    if lower.contains("consent_required") {
        return "consent_required";
    }
    if lower.contains("missing refresh_token") {
        return "refresh_token_missing";
    }
    if lower.contains("invalid_grant") {
        return "invalid_grant";
    }
    if lower.contains("invalid_client") {
        return "invalid_client";
    }
    "unknown"
}

#[derive(serde::Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: Option<i64>,
    refresh_token: Option<String>,
}

/// Build `refresh_token` grant params, including `client_secret` ONLY when
/// non-empty. Public/desktop PKCE clients have no secret; sending an empty
/// `client_secret=` makes Google reject the refresh with `invalid_request`
/// ("client_secret is missing."). Confidential clients that supply one still
/// forward it.
fn build_refresh_params<'a>(
    client_id: &'a str,
    client_secret: &'a str,
    refresh_token: &'a str,
) -> Vec<(&'static str, &'a str)> {
    let mut params: Vec<(&'static str, &'a str)> = vec![
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("refresh_token", refresh_token),
    ];
    if !client_secret.is_empty() {
        params.push(("client_secret", client_secret));
    }
    params
}

/// Refresh an OAuth2 access token via the provider token endpoint and persist
/// it. Blocking (uses `reqwest::blocking`); call from a blocking context.
fn persist_refreshed_oauth2_credentials(
    conn: &Connection,
    credential_key: &[u8; 32],
    account_id: &str,
    access_token: &str,
    refresh_token: Option<&str>,
    expires_at: Option<&str>,
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    store_encrypted_credential(
        &tx,
        credential_key,
        account_id,
        "oauth2_access_token",
        access_token,
    )?;
    if let Some(refresh_token) = refresh_token.filter(|value| !value.is_empty()) {
        store_encrypted_credential(
            &tx,
            credential_key,
            account_id,
            "oauth2_refresh_token",
            refresh_token,
        )?;
    }

    tx.execute(
        "UPDATE accounts SET oauth2_access_token = NULL, oauth2_expires_at = ?1,
             oauth2_refresh_token = NULL,
             updated_at = datetime('now')
         WHERE id = ?2",
        rusqlite::params![expires_at, account_id],
    )
    .map_err(|e| MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e)))?;
    tx.commit()?;
    Ok(())
}

fn refresh_oauth2_token(
    conn: &Connection,
    credential_key: &[u8; 32],
    account: &Account,
) -> Result<String> {
    let plan = prepare_oauth2_refresh(conn, credential_key, account)?;
    let refreshed = execute_oauth2_refresh(&plan)?;
    persist_refreshed_oauth2_credentials(
        conn,
        credential_key,
        &account.id,
        &refreshed.access_token,
        refreshed.refresh_token.as_deref(),
        refreshed.expires_at.as_deref(),
    )?;
    Ok(refreshed.access_token)
}

/// Everything the token endpoint call needs, read from the store up front so
/// the HTTP round trip (up to 30 s) runs without the database connection.
struct OAuth2RefreshPlan {
    token_url: String,
    form: Vec<(&'static str, String)>,
    /// Set for accounts whose tokens the host provides; no token endpoint is called.
    host: Option<HostTokenRequest>,
}

struct OAuth2Refreshed {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<String>,
}

fn prepare_oauth2_refresh(
    conn: &Connection,
    credential_key: &[u8; 32],
    account: &Account,
) -> Result<OAuth2RefreshPlan> {
    let token_url = token_endpoint(&account.auth_type).ok_or_else(|| {
        MailFfiError::OAuth2Refresh(format!("unknown provider {}", account.auth_type))
    })?;

    if account.oauth2_client_id.as_deref() == Some(HOST_TOKEN_CLIENT_ID) {
        let rejected_token = column_or_encrypted(
            account.oauth2_access_token.clone(),
            conn,
            credential_key,
            &account.id,
            "oauth2_access_token",
        )?;
        return Ok(OAuth2RefreshPlan {
            token_url: String::new(),
            form: Vec::new(),
            host: Some(HostTokenRequest {
                provider: "gmail".to_string(),
                email: account.email.clone(),
                rejected_token,
            }),
        });
    }

    #[cfg(test)]
    let token_url = if account.oauth2_client_id.as_deref() == Some("review-loopback") {
        account.smtp_host.as_str()
    } else {
        token_url
    };

    let client_id = account
        .oauth2_client_id
        .clone()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MailFfiError::OAuth2Refresh("missing client_id".into()))?;

    let client_secret = column_or_encrypted(
        account.oauth2_client_secret.clone(),
        conn,
        credential_key,
        &account.id,
        "oauth2_client_secret",
    )?
    .unwrap_or_default();

    let refresh_token = column_or_encrypted(
        account.oauth2_refresh_token.clone(),
        conn,
        credential_key,
        &account.id,
        "oauth2_refresh_token",
    )?
    .ok_or_else(|| MailFfiError::OAuth2Refresh("missing refresh_token".into()))?;

    let form = build_refresh_params(&client_id, &client_secret, &refresh_token)
        .into_iter()
        .map(|(name, value)| (name, value.to_string()))
        .collect();
    Ok(OAuth2RefreshPlan {
        token_url: token_url.to_string(),
        form,
        host: None,
    })
}

/// What refreshes an account's access token, for a copy the phone's notification extension keeps.
pub struct RefreshCredential {
    pub client_id: String,
    /// Empty for a public client.
    pub client_secret: String,
    pub refresh_token: String,
}

/// Sender addresses the account blocked, as stored (lowercased).
pub fn blocked_senders(conn: &Connection, account_id: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT sender_email FROM sender_screening WHERE account_id = ?1 AND status = 'blocked'",
    )?;
    let senders = statement
        .query_map([account_id], |row| row.get(0))?
        .collect::<std::result::Result<Vec<String>, _>>()?;
    Ok(senders)
}

/// `None` for an account without a refresh token of its own.
pub fn refresh_credential(
    conn: &Connection,
    credential_key: &[u8; 32],
    account_id: &str,
) -> Result<Option<RefreshCredential>> {
    let account = load_account(conn, account_id)?;
    let Some(client_id) = account
        .oauth2_client_id
        .clone()
        .filter(|id| !id.is_empty() && id != HOST_TOKEN_CLIENT_ID)
    else {
        return Ok(None);
    };
    let client_secret = column_or_encrypted(
        account.oauth2_client_secret.clone(),
        conn,
        credential_key,
        account_id,
        "oauth2_client_secret",
    )?
    .unwrap_or_default();
    let refresh_token = column_or_encrypted(
        account.oauth2_refresh_token.clone(),
        conn,
        credential_key,
        account_id,
        "oauth2_refresh_token",
    )?;
    Ok(refresh_token.map(|refresh_token| RefreshCredential {
        client_id,
        client_secret,
        refresh_token,
    }))
}

/// The token endpoint round trip. Touches no database state.
fn execute_oauth2_refresh(plan: &OAuth2RefreshPlan) -> Result<OAuth2Refreshed> {
    if let Some(request) = &plan.host {
        let token = host_access_token(request)?;
        return Ok(OAuth2Refreshed {
            access_token: token.access_token,
            refresh_token: None,
            expires_at: Some(token.expires_at),
        });
    }
    let http = ferryx_mail_core::tls::http_blocking_client_builder()
        .map_err(MailFfiError::Core)?
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| MailFfiError::OAuth2Refresh(format!("http client: {e}")))?;

    let resp = http
        .post(plan.token_url.as_str())
        .form(&plan.form)
        .send()
        .map_err(|e| MailFfiError::OAuth2Refresh(format!("request: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        let sanitized = sanitize_oauth_error_body(&body);
        let error_msg = if sanitized.is_empty() {
            format!("token endpoint returned {status}")
        } else {
            format!("token endpoint returned {status}: {sanitized}")
        };
        return Err(MailFfiError::OAuth2Refresh(error_msg));
    }

    let token: TokenResponse = resp
        .json()
        .map_err(|e| MailFfiError::OAuth2Refresh(format!("parse response: {e}")))?;

    let expires_at = token
        .expires_in
        .map(|secs| (Utc::now() + chrono::Duration::seconds(secs)).to_rfc3339());

    Ok(OAuth2Refreshed {
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_at,
    })
}

/// Serializes token refreshes per account. The refresh itself runs without the
/// database connection, so two callers could otherwise both spend the same
/// (possibly rotating) refresh token.
fn oauth_refresh_lock(account_id: &str) -> Arc<std::sync::Mutex<()>> {
    static LOCKS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::Mutex<()>>>>,
    > = std::sync::LazyLock::new(Default::default);
    let mut locks = LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(locks.entry(account_id.to_string()).or_default())
}

pub const CALENDAR_REAUTH_REQUIRED: &str = "CALENDAR_REAUTH_REQUIRED";
pub const MS_GRAPH_RESOURCE: &str = "ms_graph";
pub const MS_GRAPH_TOKEN_CREDENTIAL: &str = "oauth2_access_token:ms_graph";
pub const MS_GRAPH_CALENDAR_SCOPE: &str =
    "https://graph.microsoft.com/Calendars.ReadWrite offline_access";

/// One Microsoft Graph delegation with its own consent and cached access token.
pub struct GraphProfile {
    resource: &'static str,
    credential: &'static str,
    pub scopes: &'static str,
    /// Leads the error that asks the user to consent.
    pub consent_required: &'static str,
    purpose: &'static str,
}

pub const GRAPH_CALENDAR: GraphProfile = GraphProfile {
    resource: MS_GRAPH_RESOURCE,
    credential: MS_GRAPH_TOKEN_CREDENTIAL,
    scopes: MS_GRAPH_CALENDAR_SCOPE,
    consent_required: CALENDAR_REAUTH_REQUIRED,
    purpose: "Calendar",
};

pub const MAIL_ALERTS_REAUTH_REQUIRED: &str = "MAIL_ALERTS_REAUTH_REQUIRED";

/// New-mail subscriptions only. Never widened to `Mail.Read` without a new decision.
pub const GRAPH_MAIL_ALERTS: GraphProfile = GraphProfile {
    resource: "ms_graph_mail_alerts",
    credential: "oauth2_access_token:ms_graph_mail_alerts",
    scopes: "https://graph.microsoft.com/Mail.ReadBasic offline_access",
    consent_required: MAIL_ALERTS_REAUTH_REQUIRED,
    purpose: "new-mail alert",
};

/// Persist a Microsoft Graph access token obtained via incremental calendar consent
/// (without disturbing the account's existing IMAP/SMTP access token).
pub fn store_microsoft_graph_token(
    conn: &Connection,
    credential_key: &[u8; 32],
    account_id: &str,
    access_token: &str,
    refresh_token: Option<&str>,
    expires_at: Option<&str>,
) -> Result<AccountResponse> {
    store_graph_token(
        &GRAPH_CALENDAR,
        conn,
        credential_key,
        account_id,
        access_token,
        refresh_token,
        expires_at,
    )
}

pub fn store_graph_token(
    profile: &GraphProfile,
    conn: &Connection,
    credential_key: &[u8; 32],
    account_id: &str,
    access_token: &str,
    refresh_token: Option<&str>,
    expires_at: Option<&str>,
) -> Result<AccountResponse> {
    let account = load_account(conn, account_id)?;
    let tx = conn.unchecked_transaction()?;
    store_encrypted_credential(
        &tx,
        credential_key,
        account_id,
        profile.credential,
        access_token,
    )?;
    if let Some(rt) = refresh_token.filter(|v| !v.is_empty()) {
        store_encrypted_credential(&tx, credential_key, account_id, "oauth2_refresh_token", rt)?;
        tx.execute(
            "UPDATE accounts SET oauth2_refresh_token = NULL, updated_at = datetime('now') WHERE id = ?1",
            [account_id],
        )?;
    }
    tx.execute(
        "INSERT INTO account_oauth_tokens (account_id, resource, scopes, expires_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
         ON CONFLICT(account_id, resource) DO UPDATE SET
             scopes = excluded.scopes,
             expires_at = excluded.expires_at,
             updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')",
        rusqlite::params![
            account_id,
            profile.resource,
            profile.scopes,
            expires_at
        ],
    )?;
    tx.commit()?;
    Ok(AccountResponse::from_account(&account))
}

/// Resolve a Microsoft Graph Calendar access token for an `oauth2_outlook` account.
///
/// Shares the account's [`oauth_refresh_lock`] so rotating Entra ID refresh tokens never race
/// IMAP token refreshes. When the account has not yet consented to `Calendars.ReadWrite`, returns
/// a `CALENDAR_REAUTH_REQUIRED` error so the UI prompts for one-click incremental consent.
pub fn resolve_microsoft_graph_token_pooled(
    pool: &ferryx_mail_core::db::SqlitePool,
    credential_key: &[u8; 32],
    account_id: &str,
) -> Result<String> {
    resolve_graph_token_pooled(&GRAPH_CALENDAR, pool, credential_key, account_id)
}

/// The cached or refreshed access token of one [`GraphProfile`].
pub fn resolve_graph_token_pooled(
    profile: &GraphProfile,
    pool: &ferryx_mail_core::db::SqlitePool,
    credential_key: &[u8; 32],
    account_id: &str,
) -> Result<String> {
    let lock = oauth_refresh_lock(account_id);
    let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

    let (account, cached_token, cached_expires, plan) = {
        let conn = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
        let account = load_account(&conn, account_id)?;
        if account.auth_type != "oauth2_outlook" {
            return Err(MailFfiError::InvalidRequest(
                "Microsoft Graph requires an Outlook OAuth2 account".into(),
            ));
        }
        let cached_token =
            get_encrypted_credential(&conn, credential_key, account_id, profile.credential)?;
        let cached_expires: Option<String> = conn
            .query_row(
                "SELECT expires_at FROM account_oauth_tokens WHERE account_id = ?1 AND resource = ?2",
                rusqlite::params![account_id, profile.resource],
                |row| row.get(0),
            )
            .ok()
            .flatten();

        if let Some(ref token) = cached_token {
            let expired = cached_expires.as_deref().map(is_expired).unwrap_or(true);
            if !expired && !token.is_empty() {
                return Ok(token.clone());
            }
        }

        let mut plan = prepare_oauth2_refresh(&conn, credential_key, &account)?;
        plan.form
            .push(("scope", profile.scopes.to_string()));
        (account, cached_token, cached_expires, plan)
    };

    let _ = (&account, &cached_token, &cached_expires);
    let refreshed = match execute_oauth2_refresh(&plan) {
        Ok(r) => r,
        Err(err) => {
            let lower = err.to_string().to_ascii_lowercase();
            if lower.contains("invalid_grant")
                || lower.contains("interaction_required")
                || lower.contains("consent_required")
                || lower.contains("aadsts65001")
                || lower.contains("invalid_scope")
            {
                return Err(MailFfiError::OAuth2Refresh(format!(
                    "{}: Microsoft {} consent required ({err})",
                    profile.consent_required, profile.purpose
                )));
            }
            return Err(err);
        }
    };

    let conn = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
    store_graph_token(
        profile,
        &conn,
        credential_key,
        account_id,
        &refreshed.access_token,
        refreshed.refresh_token.as_deref(),
        refreshed.expires_at.as_deref(),
    )?;
    Ok(refreshed.access_token)
}

/// [`resolve_account_auth`] for callers that hold the shared pool rather than
/// a connection: the store is read in one short lease, an OAuth2 refresh (an
/// HTTP round trip of up to 30 s) runs with no lease held, and the rotated
/// token is written back in a second short lease. The pool is one connection
/// behind a mutex, so holding it across the refresh would stall every other
/// mail operation in the process.
pub fn resolve_account_auth_pooled(
    pool: &ferryx_mail_core::db::SqlitePool,
    credential_key: &[u8; 32],
    account_id: &str,
) -> Result<AccountAuth> {
    enum Lease {
        Ready(AccountAuth),
        Refresh {
            account: Account,
            current: Option<String>,
            expired: bool,
            plan: Result<OAuth2RefreshPlan>,
        },
    }
    let read = |pool: &ferryx_mail_core::db::SqlitePool| -> Result<Lease> {
        let conn = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
        let account = load_account(&conn, account_id)?;
        if !account.auth_type.starts_with("oauth2") {
            return resolve_account_auth(&conn, credential_key, account_id).map(Lease::Ready);
        }
        let current = column_or_encrypted(
            account.oauth2_access_token.clone(),
            &conn,
            credential_key,
            &account.id,
            "oauth2_access_token",
        )?;
        let expired = account
            .oauth2_expires_at
            .as_deref()
            .map(is_expired)
            .unwrap_or(false);
        if let Some(token) = current.as_ref().filter(|_| !expired) {
            return Ok(Lease::Ready(AccountAuth {
                account,
                auth: ImapAuth::OAuth2 {
                    access_token: token.clone(),
                },
            }));
        }
        let plan = prepare_oauth2_refresh(&conn, credential_key, &account);
        Ok(Lease::Refresh {
            account,
            current,
            expired,
            plan,
        })
    };

    if let Lease::Ready(auth) = read(pool)? {
        return Ok(auth);
    }
    let refresh_lock = oauth_refresh_lock(account_id);
    let _refreshing = refresh_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Another caller may have refreshed while this one waited for the lock.
    let (account, current, expired, plan) = match read(pool)? {
        Lease::Ready(auth) => return Ok(auth),
        Lease::Refresh {
            account,
            current,
            expired,
            plan,
        } => (account, current, expired, plan),
    };
    let refreshed = plan
        .and_then(|plan| execute_oauth2_refresh(&plan))
        .and_then(|refreshed| {
            let conn = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
            persist_refreshed_oauth2_credentials(
                &conn,
                credential_key,
                &account.id,
                &refreshed.access_token,
                refreshed.refresh_token.as_deref(),
                refreshed.expires_at.as_deref(),
            )?;
            Ok(refreshed.access_token)
        });
    let access_token = match refreshed {
        Ok(token) => {
            crate::ffi::emit_refresh_succeeded_event(&account.id);
            token
        }
        Err(refresh_err) => {
            crate::ffi::emit_reauth_event(
                &account.id,
                &account.auth_type,
                classify_reauth_reason(&refresh_err),
            );
            match current {
                Some(token) if !expired => token,
                _ => return Err(refresh_err),
            }
        }
    };
    Ok(AccountAuth {
        account,
        auth: ImapAuth::OAuth2 { access_token },
    })
}

/// [`connect_mailbox_with_retry`] for pool holders: the IMAP connect and any
/// forced OAuth2 refresh run with no database lease held.
pub fn connect_mailbox_with_retry_pooled(
    pool: &ferryx_mail_core::db::SqlitePool,
    credential_key: &[u8; 32],
    resolved: &mut AccountAuth,
) -> Result<Box<dyn MailboxBackend>> {
    match connect_mailbox(resolved) {
        Ok(client) => Ok(client),
        Err(err) if resolved.account.auth_type.starts_with("oauth2") && is_auth_error(&err) => {
            log::warn!(
                "[mail-ffi] IMAP authentication failed for oauth2 account {}; forcing token refresh and retrying once: {err}",
                resolved.account.id
            );
            {
                let conn = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
                invalidate_oauth2_token(&conn, &resolved.account.id)?;
            }
            *resolved = resolve_account_auth_pooled(pool, credential_key, &resolved.account.id)?;
            connect_mailbox(resolved)
        }
        Err(err) => Err(err),
    }
}

#[derive(serde::Deserialize)]
struct OAuthErrorPayload {
    error: Option<String>,
    error_description: Option<String>,
}

pub(crate) fn sanitize_oauth_error_body(body: &str) -> String {
    let mut msg = String::new();
    if let Ok(payload) = serde_json::from_str::<OAuthErrorPayload>(body) {
        if let Some(err) = payload.error {
            let trimmed = err.trim();
            if !trimmed.is_empty() {
                msg.push_str(trimmed);
            }
        }
        if let Some(desc) = payload.error_description {
            let trimmed = desc.trim();
            if !trimmed.is_empty() {
                if !msg.is_empty() {
                    msg.push_str(": ");
                }
                msg.push_str(trimmed);
            }
        }
    }
    if msg.chars().count() > 200 {
        msg.chars().take(200).collect()
    } else {
        msg
    }
}

pub(crate) fn token_endpoint(auth_type: &str) -> Option<&'static str> {
    let lower = auth_type.to_ascii_lowercase();
    if lower.contains("google") || lower.contains("gmail") {
        Some("https://oauth2.googleapis.com/token")
    } else if lower.contains("microsoft") || lower.contains("outlook") || lower.contains("office") {
        Some("https://login.microsoftonline.com/common/oauth2/v2.0/token")
    } else {
        None
    }
}

/// Best-effort logout that never surfaces an error (used on teardown paths).
pub fn safe_logout(mut mailbox: Box<dyn MailboxBackend>) {
    let _ = mailbox.disconnect();
}

/// Create an account row from `request`, persist its secrets encrypted in
/// `encrypted_credentials` (keyed by the injected `credential_key`), and null
/// the plaintext secret columns on the row so secrets live only in the
/// encrypted table. Returns a secret-free [`AccountResponse`].
pub fn create_account(
    conn: &mut Connection,
    credential_key: &[u8; 32],
    request: CreateAccountRequest,
) -> Result<AccountResponse> {
    create_account_with_incoming(conn, credential_key, request, IncomingChoice::default())
}

/// How a new account receives mail, sent beside the [`CreateAccountRequest`] fields.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct IncomingChoice {
    /// `imap` or `pop3`; for POP3 the `imap_*` fields name the POP3 server.
    #[serde(default)]
    pub protocol: MailProtocol,
    /// POP3 only. Off leaves mail on the server.
    #[serde(default)]
    pub pop3_delete_after_download: bool,
}

pub fn create_account_with_incoming(
    conn: &mut Connection,
    credential_key: &[u8; 32],
    request: CreateAccountRequest,
    incoming: IncomingChoice,
) -> Result<AccountResponse> {
    match incoming.protocol {
        MailProtocol::Imap => {}
        MailProtocol::Pop3 => {
            if matches!(request.imap_encryption, Encryption::None) {
                return Err(MailFfiError::InvalidRequest(
                    "POP3 password sign-in requires TLS or STARTTLS".into(),
                ));
            }
            if request
                .auth_type
                .as_deref()
                .is_some_and(|auth| auth.starts_with("oauth2"))
            {
                return Err(MailFfiError::InvalidRequest(
                    "POP3 accounts sign in with a password".into(),
                ));
            }
        }
        // For EWS both server fields hold the service's HTTPS address.
        MailProtocol::Ews => {
            crate::ews::server_url(&request.imap_host)?;
            crate::ews::server_url(&request.smtp_host)?;
            if request
                .auth_type
                .as_deref()
                .is_some_and(|auth| auth.starts_with("oauth2"))
            {
                return Err(MailFfiError::InvalidRequest(
                    "Exchange accounts sign in with a password".into(),
                ));
            }
        }
        _ => {
            return Err(MailFfiError::InvalidRequest(
                "protocol must be imap, pop3 or ews".into(),
            ))
        }
    }
    if request.email.trim().is_empty() {
        return Err(MailFfiError::InvalidRequest("email is required".into()));
    }
    if request.imap_host.trim().is_empty() {
        return Err(MailFfiError::InvalidRequest("imap_host is required".into()));
    }
    if request.smtp_host.trim().is_empty() {
        return Err(MailFfiError::InvalidRequest("smtp_host is required".into()));
    }

    let id = Uuid::new_v4().to_string();
    let auth_type = request
        .auth_type
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "password".to_string());
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let pin = account_pin(
        request.tls_pin_sha256.as_deref(),
        &request.imap_host,
        &request.smtp_host,
    )?;

    let tx = conn.transaction()?;

    tx.execute(
        "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, imap_port,
             imap_encryption, smtp_host, smtp_port, smtp_encryption, username, password,
             oauth2_client_id, oauth2_client_secret, oauth2_refresh_token, oauth2_access_token,
             oauth2_expires_at, created_at, updated_at, tls_pin_sha256, protocol,
             pop3_delete_after_download)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12, NULL, NULL, NULL, ?13, ?14, ?15, ?16, ?17, ?18)",
        rusqlite::params![
            id,
            request.email,
            request.display_name,
            auth_type,
            request.imap_host,
            request.imap_port,
            request.imap_encryption.as_str(),
            request.smtp_host,
            request.smtp_port,
            request.smtp_encryption.as_str(),
            request.username,
            request.oauth2_client_id,
            request.oauth2_expires_at,
            now,
            now,
            pin,
            incoming.protocol.as_str(),
            incoming.protocol == MailProtocol::Pop3 && incoming.pop3_delete_after_download,
        ],
    )?;

    for (credential_type, value) in [
        ("password", request.password.as_deref()),
        (
            "oauth2_access_token",
            request.oauth2_access_token.as_deref(),
        ),
        (
            "oauth2_refresh_token",
            request.oauth2_refresh_token.as_deref(),
        ),
        (
            "oauth2_client_secret",
            request.oauth2_client_secret.as_deref(),
        ),
    ] {
        if let Some(secret) = value.filter(|value| !value.is_empty()) {
            store_encrypted_credential(&tx, credential_key, &id, credential_type, secret)?;
        }
    }

    tx.commit()?;

    let account = load_account(conn, &id)?;
    crate::state::spawn_account_workers_if_ready(&id);
    crate::ffi::emit_accounts_changed_event(&id);
    Ok(AccountResponse::from_account(&account))
}

/// The certificate pin to store for an account: canonical, and only when both of its
/// servers are on this device. An absent or empty value means no pin.
pub(crate) fn account_pin(
    pin: Option<&str>,
    imap_host: &str,
    smtp_host: &str,
) -> Result<Option<String>> {
    let Some(raw) = pin.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    if !is_loopback_host(imap_host) || !is_loopback_host(smtp_host) {
        return Err(MailFfiError::InvalidRequest(
            "a certificate can be pinned only for mail servers on this device".into(),
        ));
    }
    normalize_fingerprint(raw).map(Some).ok_or_else(|| {
        MailFfiError::InvalidRequest("tls_pin_sha256 is not a SHA-256 fingerprint".into())
    })
}

/// Both servers of a loopback account, whose certificate is to be confirmed.
#[derive(Debug, Clone, Deserialize)]
pub struct CertificateProbeParams {
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_encryption: Encryption,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_encryption: Encryption,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CertificateProbe {
    pub fingerprint: String,
}

/// Read the certificate fingerprint of a loopback mail server without sending any
/// credential. Both protocols must present the same certificate, because an account has
/// one pin. Blocking.
pub fn probe_server_certificate(params: &CertificateProbeParams) -> Result<CertificateProbe> {
    if !is_loopback_host(&params.imap_host) || !is_loopback_host(&params.smtp_host) {
        return Err(MailFfiError::InvalidRequest(
            "a certificate can be pinned only for mail servers on this device".into(),
        ));
    }
    let imap = ferryx_mail_core::imap_client::peer_certificate_sha256(
        &params.imap_host,
        params.imap_port,
        &params.imap_encryption,
    )?;
    let smtp = ferryx_mail_core::smtp_client::peer_certificate_sha256(
        &params.smtp_host,
        params.smtp_port,
        &params.smtp_encryption,
    )?;
    if imap != smtp {
        return Err(MailFfiError::InvalidRequest(
            "the IMAP and SMTP servers present different certificates".into(),
        ));
    }
    Ok(CertificateProbe { fingerprint: imap })
}

/// Stored identity an OAuth reconnect must re-consent: the account's email
/// (login hint) and the OAuth provider its credentials belong to.
#[derive(Debug, PartialEq, Eq)]
pub struct OAuthReauthorizationTarget {
    pub email: String,
    pub provider: &'static str,
}

pub fn oauth_reauthorization_target(
    conn: &Connection,
    account_id: &str,
) -> Result<OAuthReauthorizationTarget> {
    let account = load_account(conn, account_id)?;
    let provider = match account.auth_type.as_str() {
        "oauth2_outlook" if account.protocol == MailProtocol::Graph => "outlook_graph",
        "oauth2_gmail" => "gmail",
        "oauth2_outlook" => "outlook",
        _ => {
            return Err(MailFfiError::InvalidRequest(format!(
                "account {account_id} is not a supported OAuth account"
            )))
        }
    };
    Ok(OAuthReauthorizationTarget {
        email: account.email,
        provider,
    })
}

pub fn replace_oauth_credentials(
    conn: &mut Connection,
    credential_key: &[u8; 32],
    account_id: &str,
    request: CreateAccountRequest,
) -> Result<AccountResponse> {
    let account = load_account(conn, account_id)?;
    if account.protocol == MailProtocol::Graph {
        return Err(MailFfiError::InvalidRequest(format!(
            "account {account_id} uses Microsoft Graph; sign in again for Microsoft Graph"
        )));
    }
    if !matches!(
        account.auth_type.as_str(),
        "oauth2_gmail" | "oauth2_outlook"
    ) || request.auth_type.as_deref() != Some(account.auth_type.as_str())
    {
        return Err(MailFfiError::InvalidRequest(format!(
            "account {account_id} OAuth provider does not match"
        )));
    }
    if !account
        .email
        .trim()
        .eq_ignore_ascii_case(request.email.trim())
    {
        return Err(MailFfiError::InvalidRequest(format!(
            "OAuth account mismatch: expected {}, got {}",
            account.email, request.email
        )));
    }
    let access_token = request
        .oauth2_access_token
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| MailFfiError::OAuth("missing access_token".to_string()))?;
    let host_tokens = request.oauth2_client_id.as_deref() == Some(HOST_TOKEN_CLIENT_ID);
    let refresh_token = request
        .oauth2_refresh_token
        .as_deref()
        .filter(|value| !value.is_empty());
    if refresh_token.is_none() && !host_tokens {
        return Err(MailFfiError::OAuth("missing refresh_token".to_string()));
    }

    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE accounts
         SET oauth2_client_id = ?1,
             oauth2_client_secret = NULL,
             oauth2_refresh_token = NULL,
             oauth2_access_token = NULL,
             oauth2_expires_at = ?2,
             updated_at = datetime('now')
         WHERE id = ?3",
        rusqlite::params![
            request.oauth2_client_id,
            request.oauth2_expires_at,
            account_id,
        ],
    )?;
    store_encrypted_credential(
        &tx,
        credential_key,
        account_id,
        "oauth2_access_token",
        access_token,
    )?;
    match refresh_token {
        Some(refresh_token) => store_encrypted_credential(
            &tx,
            credential_key,
            account_id,
            "oauth2_refresh_token",
            refresh_token,
        )?,
        None => {
            tx.execute(
                "DELETE FROM encrypted_credentials
                 WHERE account_id = ?1 AND credential_type = 'oauth2_refresh_token'",
                [account_id],
            )?;
        }
    }
    tx.execute(
        "DELETE FROM encrypted_credentials
         WHERE account_id = ?1 AND credential_type = 'oauth2_client_secret'",
        [account_id],
    )?;
    if let Some(client_secret) = request
        .oauth2_client_secret
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        store_encrypted_credential(
            &tx,
            credential_key,
            account_id,
            "oauth2_client_secret",
            client_secret,
        )?;
    }
    tx.commit()?;

    crate::state::registry().stop_account(account_id);
    crate::state::spawn_account_workers_if_ready(account_id);
    crate::ffi::emit_refresh_succeeded_event(account_id);
    crate::ffi::emit_accounts_changed_event(account_id);
    Ok(AccountResponse::from_account(&load_account(
        conn, account_id,
    )?))
}

/// Stop any running sync/backfill workers for `account_id`, delete every
/// persisted S/MIME key while its database references are still available,
/// then remove all database state in a single transaction.
pub fn delete_account(ctx: &AppCtx, account_id: &str) -> Result<()> {
    crate::state::registry().stop_account(account_id);

    let mut conn = ctx
        .pool
        .get()
        .map_err(|e| MailFfiError::Pool(e.to_string()))?;
    let tx = conn.transaction()?;
    let smime_identity_ids =
        crate::ffi::crypto_api::cleanup_smime_keys_for_account(ctx, &tx, account_id)?;
    tx.execute(
        "DELETE FROM attachments WHERE email_id IN (SELECT id FROM emails WHERE account_id = ?1)",
        [account_id],
    )?;
    tx.execute("DELETE FROM emails WHERE account_id = ?1", [account_id])?;
    tx.execute("DELETE FROM folders WHERE account_id = ?1", [account_id])?;
    for identity_id in &smime_identity_ids {
        tx.execute(
            "DELETE FROM encrypted_credentials WHERE account_id = ?1 AND credential_type = 'smime_private_key'",
            [identity_id],
        )?;
    }
    tx.execute(
        "DELETE FROM encrypted_credentials WHERE account_id = ?1",
        [account_id],
    )?;
    tx.execute("DELETE FROM accounts WHERE id = ?1", [account_id])?;
    tx.commit()?;
    crate::ffi::emit_accounts_changed_event(account_id);
    Ok(())
}

pub fn reconnect_account_with_runtime(
    ctx: &Arc<AppCtx>,
    account_id: &str,
    rt: Option<&tokio::runtime::Runtime>,
) -> Result<()> {
    crate::state::registry().stop_account(account_id);
    resolve_account_auth_pooled(&ctx.pool, &ctx.credential_key, account_id)?;
    let rt = rt.ok_or(MailFfiError::NotInitialized)?;
    crate::state::start_account_workers(rt, ctx, account_id);
    crate::ffi::emit_accounts_changed_event(account_id);
    Ok(())
}

/// Stop any running sync/backfill workers for `account_id`, then re-resolve the
/// account's IMAP auth (refreshing OAuth2 tokens if expired) so the next sync
/// starts from a healthy session. Recovers a stale account without deleting
/// local data.
pub fn reconnect_account(ctx: &Arc<AppCtx>, account_id: &str) -> Result<()> {
    reconnect_account_with_runtime(ctx, account_id, crate::runtime::runtime())
}

/// Transient IMAP probe parameters (no persisted account row). Parsed at the
/// FFI boundary from JSON.
#[derive(Debug, Clone, Deserialize)]
pub struct ProbeParams {
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_encryption: Encryption,
    pub username: String,
    #[serde(default)]
    pub auth_type: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub oauth2_access_token: Option<String>,
    #[serde(default)]
    pub tls_pin_sha256: Option<String>,
    /// For POP3 the `imap_*` fields name the POP3 server.
    #[serde(default)]
    pub protocol: MailProtocol,
    /// When all three are given, SMTP sign-in is tested too. Nothing is sent.
    #[serde(default)]
    pub smtp_host: Option<String>,
    #[serde(default)]
    pub smtp_port: Option<u16>,
    #[serde(default)]
    pub smtp_encryption: Option<Encryption>,
}

/// Test an incoming-server connection for onboarding using transient credentials, without
/// touching the database. Malformed parameters are rejected before any network
/// call (the unit-testable seam); a real connect failure is surfaced as a typed
/// error rather than a panic. Blocking — call from a blocking context.
pub fn probe_imap_connection(params: &ProbeParams) -> Result<()> {
    let auth = resolve_probe_auth(params)?;
    if params.protocol == MailProtocol::Ews {
        let ImapAuth::Password(password) = &auth else {
            return Err(MailFfiError::InvalidRequest(
                "Exchange accounts sign in with a password".into(),
            ));
        };
        // EWS both reads and sends, so there is no SMTP sign-in to test.
        crate::ews::verify_access(&params.imap_host, &params.username, password)?;
        return Ok(());
    }
    if params.protocol == MailProtocol::Pop3 {
        let ImapAuth::Password(password) = &auth else {
            return Err(MailFfiError::InvalidRequest(
                "POP3 accounts sign in with a password".into(),
            ));
        };
        let mut client = Pop3Client::connect(
            &params.imap_host,
            params.imap_port,
            &params.imap_encryption,
            &params.username,
            password,
            params.tls_pin_sha256.as_deref().filter(|pin| !pin.is_empty()),
        )?;
        let _ = client.quit();
    } else {
        let mut client = connect_probe(params, &auth)?;
        let _ = client.logout();
    }
    probe_smtp_login(params, &auth)
}

fn probe_smtp_login(params: &ProbeParams, auth: &ImapAuth) -> Result<()> {
    let (Some(host), Some(port), Some(encryption)) = (
        params.smtp_host.as_deref().filter(|host| !host.trim().is_empty()),
        params.smtp_port,
        params.smtp_encryption.as_ref(),
    ) else {
        return Ok(());
    };
    let (secret, xoauth2) = match auth {
        ImapAuth::Password(password) => (password, false),
        ImapAuth::OAuth2 { access_token } => (access_token, true),
    };
    ferryx_mail_core::smtp_client::probe_auth(
        host,
        port,
        encryption,
        &params.username,
        secret,
        xoauth2,
        params.tls_pin_sha256.as_deref().filter(|pin| !pin.is_empty()),
    )?;
    Ok(())
}

fn resolve_probe_auth(params: &ProbeParams) -> Result<ImapAuth> {
    if params.imap_host.trim().is_empty() {
        return Err(MailFfiError::InvalidRequest("imap_host is required".into()));
    }
    if params.username.trim().is_empty() {
        return Err(MailFfiError::InvalidRequest("username is required".into()));
    }

    let is_oauth = params
        .auth_type
        .as_deref()
        .is_some_and(|auth_type| auth_type.starts_with("oauth2"));
    if is_oauth {
        let token = params.oauth2_access_token.as_deref().unwrap_or_default();
        if token.is_empty() {
            return Err(MailFfiError::InvalidRequest(
                "oauth2_access_token is required".into(),
            ));
        }
        Ok(ImapAuth::OAuth2 {
            access_token: token.to_string(),
        })
    } else {
        let password = params.password.as_deref().unwrap_or_default();
        if password.is_empty() {
            return Err(MailFfiError::InvalidRequest("password is required".into()));
        }
        Ok(ImapAuth::Password(password.to_string()))
    }
}

fn connect_probe(params: &ProbeParams, auth: &ImapAuth) -> Result<ImapClient> {
    let client = match auth {
        ImapAuth::Password(password) => ImapClient::connect_pinned(
            &params.imap_host,
            params.imap_port,
            &params.imap_encryption,
            &params.username,
            password,
            params.tls_pin_sha256.as_deref().filter(|pin| !pin.is_empty()),
        )?,
        ImapAuth::OAuth2 { access_token } => ImapClient::connect_oauth2(
            &params.imap_host,
            params.imap_port,
            &params.imap_encryption,
            &params.username,
            access_token,
        )?,
    };
    Ok(client)
}

#[cfg(test)]
#[path = "account_review_tests.rs"]
mod account_review_tests;

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_oauth_error_body_does_not_leak_secrets_in_raw_body() {
        let raw_body =
            "refresh_token=secret_refresh_token_12345&client_secret=secret_xyz".repeat(50);
        assert!(raw_body.len() > 2000);
        let sanitized = sanitize_oauth_error_body(&raw_body);
        assert!(
            !sanitized.contains("refresh_token=secret_refresh_token"),
            "sanitized error must not contain secret tokens from raw response body"
        );
        assert!(
            !sanitized.contains("client_secret=secret_xyz"),
            "sanitized error must not contain client secrets"
        );
        assert!(
            sanitized.len() <= 200,
            "sanitized error must be <= 200 chars"
        );
    }

    #[test]
    fn sanitize_oauth_error_body_parses_standard_oauth_fields() {
        let json_body = r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked.","sensitive_data":"super_secret_leak"}"#;
        let sanitized = sanitize_oauth_error_body(json_body);
        assert!(sanitized.contains("invalid_grant"));
        assert!(sanitized.contains("Token has been expired or revoked."));
        assert!(
            !sanitized.contains("super_secret_leak"),
            "non-standard fields must not be leaked"
        );
        assert!(sanitized.len() <= 200);
    }

    #[test]
    fn sanitize_oauth_error_body_truncates_long_description() {
        let long_desc = "A".repeat(500);
        let json_body =
            format!(r#"{{"error":"invalid_request","error_description":"{long_desc}"}}"#);
        let sanitized = sanitize_oauth_error_body(&json_body);
        assert!(sanitized.starts_with("invalid_request"));
        assert!(sanitized.len() <= 200);
    }

    #[test]
    fn token_endpoint_detection() {
        assert!(token_endpoint("oauth2_gmail")
            .unwrap()
            .contains("googleapis"));
        assert!(token_endpoint("oauth2_google")
            .unwrap()
            .contains("googleapis"));
        assert!(token_endpoint("oauth2_outlook")
            .unwrap()
            .contains("microsoftonline"));
        assert!(token_endpoint("oauth2_microsoft")
            .unwrap()
            .contains("microsoftonline"));
        assert!(token_endpoint("oauth2_unknown").is_none());
    }

    #[test]
    fn expiry_detection() {
        let past = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let future = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        assert!(is_expired(&past));
        assert!(!is_expired(&future));
        assert!(is_expired("not-a-date"));
    }

    #[test]
    fn classify_reauth_reasons_is_stable() {
        assert_eq!(
            classify_reauth_reason(&MailFfiError::OAuth2Refresh("missing refresh_token".into())),
            "refresh_token_missing"
        );
        assert_eq!(
            classify_reauth_reason(&MailFfiError::OAuth2Refresh(
                "token endpoint returned 400 Bad Request: {\"error\":\"invalid_grant\"}".into()
            )),
            "invalid_grant"
        );
        assert_eq!(
            classify_reauth_reason(&MailFfiError::OAuth2Refresh(
                "token endpoint returned 401 Unauthorized: {\"error\":\"invalid_client\"}".into()
            )),
            "invalid_client"
        );
        assert_eq!(
            classify_reauth_reason(&MailFfiError::OAuth2Refresh("something else".into())),
            "unknown"
        );
    }

    #[test]
    fn refresh_params_omit_empty_client_secret() {
        let params = build_refresh_params("client-id", "", "refresh-tok");
        assert!(
            !params.iter().any(|(k, _)| *k == "client_secret"),
            "empty client_secret must be omitted for public/desktop PKCE clients"
        );
        assert!(params.contains(&("grant_type", "refresh_token")));
        assert!(params.contains(&("client_id", "client-id")));
        assert!(params.contains(&("refresh_token", "refresh-tok")));
    }

    #[test]
    fn refresh_params_include_present_client_secret() {
        let params = build_refresh_params("client-id", "shhh", "refresh-tok");
        assert!(
            params.contains(&("client_secret", "shhh")),
            "non-empty client_secret must be forwarded for confidential clients"
        );
    }

    fn migrated_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn
    }

    fn password_request(email: &str) -> CreateAccountRequest {
        CreateAccountRequest {
            email: email.to_string(),
            display_name: "New User".to_string(),
            auth_type: Some("password".to_string()),
            imap_host: "imap.example.com".to_string(),
            imap_port: 993,
            imap_encryption: Encryption::Tls,
            smtp_host: "smtp.example.com".to_string(),
            smtp_port: 587,
            smtp_encryption: Encryption::StartTls,
            username: email.to_string(),
            password: Some("hunter2".to_string()),
            oauth2_client_id: None,
            oauth2_client_secret: None,
            oauth2_access_token: None,
            oauth2_refresh_token: None,
            oauth2_expires_at: None,
            tls_pin_sha256: None,
        }
    }

    #[test]
    fn create_account_persists_row_and_encrypts_password() {
        let mut conn = migrated_conn();
        let key = [21u8; 32];

        let response =
            create_account(&mut conn, &key, password_request("new@example.com")).unwrap();

        let loaded = load_account(&conn, &response.id).unwrap();
        assert_eq!(loaded.email, "new@example.com");
        assert_eq!(loaded.auth_type, "password");
        assert!(
            loaded.password.is_none(),
            "plaintext password column must be nulled"
        );

        let recovered = get_encrypted_credential(&conn, &key, &response.id, "password").unwrap();
        assert_eq!(recovered.as_deref(), Some("hunter2"));
    }

    #[test]
    fn create_account_rejects_empty_email() {
        let mut conn = migrated_conn();
        let mut request = password_request("new@example.com");
        request.email = String::new();
        assert!(matches!(
            create_account(&mut conn, &[0u8; 32], request),
            Err(MailFfiError::InvalidRequest(_))
        ));
    }

    #[test]
    fn create_account_rollback_on_failure() {
        let mut conn = migrated_conn();
        let key = [21u8; 32];

        let count_accounts = |c: &Connection| -> i64 {
            c.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0))
                .unwrap()
        };
        let count_creds = |c: &Connection| -> i64 {
            c.query_row("SELECT COUNT(*) FROM encrypted_credentials", [], |r| {
                r.get(0)
            })
            .unwrap()
        };

        let initial_accounts = count_accounts(&conn);
        let initial_creds = count_creds(&conn);

        // Install trigger that fails insertion on encrypted_credentials
        conn.execute(
            "CREATE TRIGGER fail_cred BEFORE INSERT ON encrypted_credentials
             BEGIN
                 SELECT RAISE(ABORT, 'forced credential failure');
             END;",
            [],
        )
        .unwrap();

        let result = create_account(&mut conn, &key, password_request("fail@example.com"));
        assert!(result.is_err());

        assert_eq!(
            count_accounts(&conn),
            initial_accounts,
            "accounts table must be rolled back"
        );
        assert_eq!(
            count_creds(&conn),
            initial_creds,
            "creds table must be rolled back"
        );
    }

    #[test]
    fn create_account_secrets_are_null_from_start() {
        let mut conn = migrated_conn();
        let key = [21u8; 32];
        let response = create_account(
            &mut conn,
            &key,
            password_request("null_from_start@example.com"),
        )
        .unwrap();

        // Directly query DB to make sure secrets are NULL
        let (pw, client_sec, ref_tok, acc_tok): (Option<String>, Option<String>, Option<String>, Option<String>) = conn.query_row(
            "SELECT password, oauth2_client_secret, oauth2_refresh_token, oauth2_access_token FROM accounts WHERE id = ?1",
            [&response.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        ).unwrap();

        assert!(pw.is_none());
        assert!(client_sec.is_none());
        assert!(ref_tok.is_none());
        assert!(acc_tok.is_none());
    }

    #[test]
    fn persist_refreshed_oauth2_credentials_encrypts_tokens_and_nulls_plaintext_columns() {
        let mut conn = migrated_conn();
        let key = [17u8; 32];
        let request = CreateAccountRequest {
            email: "oauth@example.com".to_string(),
            display_name: "OAuth User".to_string(),
            auth_type: Some("oauth2_gmail".to_string()),
            imap_host: "imap.gmail.com".to_string(),
            imap_port: 993,
            imap_encryption: Encryption::Tls,
            smtp_host: "smtp.gmail.com".to_string(),
            smtp_port: 587,
            smtp_encryption: Encryption::StartTls,
            username: "oauth@example.com".to_string(),
            password: None,
            oauth2_client_id: Some("cid".to_string()),
            oauth2_client_secret: Some("secret".to_string()),
            oauth2_access_token: Some("initial-access".to_string()),
            oauth2_refresh_token: Some("initial-refresh".to_string()),
            oauth2_expires_at: Some("2026-01-01T00:00:00Z".to_string()),
            tls_pin_sha256: None,
        };
        let response = create_account(&mut conn, &key, request).unwrap();

        persist_refreshed_oauth2_credentials(
            &conn,
            &key,
            &response.id,
            "refreshed-access",
            Some("rotated-refresh"),
            Some("2026-02-01T00:00:00Z"),
        )
        .unwrap();

        let loaded = load_account(&conn, &response.id).unwrap();
        assert!(loaded.oauth2_access_token.is_none());
        assert!(loaded.oauth2_refresh_token.is_none());
        assert_eq!(
            loaded.oauth2_expires_at.as_deref(),
            Some("2026-02-01T00:00:00Z")
        );
        assert_eq!(
            get_encrypted_credential(&conn, &key, &response.id, "oauth2_access_token")
                .unwrap()
                .as_deref(),
            Some("refreshed-access")
        );
        assert_eq!(
            get_encrypted_credential(&conn, &key, &response.id, "oauth2_refresh_token")
                .unwrap()
                .as_deref(),
            Some("rotated-refresh")
        );
    }

    #[test]
    fn resolve_account_auth_does_not_return_known_expired_token_after_refresh_failure() {
        let mut conn = migrated_conn();
        let key = [18u8; 32];
        let request = CreateAccountRequest {
            email: "expired@example.com".to_string(),
            display_name: "Expired OAuth".to_string(),
            auth_type: Some("oauth2_gmail".to_string()),
            imap_host: "imap.gmail.com".to_string(),
            imap_port: 993,
            imap_encryption: Encryption::Tls,
            smtp_host: "smtp.gmail.com".to_string(),
            smtp_port: 587,
            smtp_encryption: Encryption::StartTls,
            username: "expired@example.com".to_string(),
            password: None,
            oauth2_client_id: Some("cid".to_string()),
            oauth2_client_secret: None,
            oauth2_access_token: Some("known-expired-token".to_string()),
            oauth2_refresh_token: None,
            oauth2_expires_at: Some((Utc::now() - chrono::Duration::hours(1)).to_rfc3339()),
            tls_pin_sha256: None,
        };
        let response = create_account(&mut conn, &key, request).unwrap();

        let result = resolve_account_auth(&conn, &key, &response.id);
        assert!(matches!(
            result,
            Err(MailFfiError::OAuth2Refresh(message)) if message.contains("missing refresh_token")
        ));
    }

    #[test]
    fn delete_account_removes_row_and_all_children() {
        let pool = crate::test_support::pool_with_seeded_data();
        let mut ctx = crate::test_support::ctx(pool);
        ctx.db_path = std::env::temp_dir()
            .join("profile")
            .join("MahoMail")
            .join("maho_mail.db");
        {
            let conn = ctx.pool.get().unwrap();
            store_encrypted_credential(&conn, &ctx.credential_key, "acc1", "password", "pw")
                .unwrap();
            conn.execute(
                "INSERT INTO smime_identities
                 (id, account_id, email, subject, issuer, serial_number, fingerprint, not_before, not_after, cert_pem, is_default)
                 VALUES ('smime-1', 'acc1', 'a@example.com', 'subject', 'issuer', '01', 'fingerprint', 'before', 'after', 'certificate', 0)",
                [],
            )
            .unwrap();
            store_encrypted_credential(
                &conn,
                &ctx.credential_key,
                "smime-1",
                "smime_private_key",
                "private-key",
            )
            .unwrap();
        }

        delete_account(&ctx, "acc1").unwrap();

        let conn = ctx.pool.get().unwrap();
        assert!(matches!(
            load_account(&conn, "acc1"),
            Err(MailFfiError::AccountNotFound(_))
        ));
        let counts = |table: &str| -> i64 {
            conn.query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE account_id = 'acc1'"),
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(counts("encrypted_credentials"), 0);
        assert_eq!(counts("emails"), 0);
        assert_eq!(counts("folders"), 0);
        assert_eq!(counts("smime_identities"), 0);
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM encrypted_credentials WHERE account_id = 'smime-1'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            0,
            "identity-scoped S/MIME credential must be removed before its identity reference"
        );
    }

    fn probe_params(encryption: Encryption, host: &str, password: Option<&str>) -> ProbeParams {
        ProbeParams {
            imap_host: host.to_string(),
            imap_port: 993,
            imap_encryption: encryption,
            username: "u@example.com".to_string(),
            auth_type: None,
            password: password.map(str::to_string),
            oauth2_access_token: None,
            tls_pin_sha256: None,
            protocol: MailProtocol::Imap,
            smtp_host: None,
            smtp_port: None,
            smtp_encryption: None,
        }
    }

    #[test]
    fn a_pop3_account_is_stored_leaving_mail_on_the_server_and_refuses_plaintext() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        let request = |encryption: &str| -> CreateAccountRequest {
            serde_json::from_value(serde_json::json!({
                "email": "a@example.com", "display_name": "A",
                "imap_host": "pop.example.com", "imap_port": 995, "imap_encryption": encryption,
                "smtp_host": "smtp.example.com", "smtp_port": 465, "smtp_encryption": "Tls",
                "username": "a@example.com", "password": "pw",
            }))
            .unwrap()
        };
        let pop3: IncomingChoice = serde_json::from_str(r#"{"protocol":"pop3"}"#).unwrap();

        assert!(matches!(
            create_account_with_incoming(&mut conn, &[0; 32], request("None"), pop3),
            Err(MailFfiError::InvalidRequest(_))
        ));
        let account =
            create_account_with_incoming(&mut conn, &[0; 32], request("Tls"), pop3).unwrap();

        let stored: (String, bool) = conn
            .query_row(
                "SELECT protocol, pop3_delete_after_download FROM accounts WHERE id = ?1",
                [&account.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, ("pop3".to_string(), false));
    }

    #[test]
    fn probe_rejects_empty_host_before_connect() {
        let params = probe_params(Encryption::Tls, "", Some("pw"));
        assert!(matches!(
            probe_imap_connection(&params),
            Err(MailFfiError::InvalidRequest(_))
        ));
    }

    #[test]
    fn probe_rejects_missing_password() {
        let params = probe_params(Encryption::Tls, "imap.example.com", None);
        assert!(matches!(
            probe_imap_connection(&params),
            Err(MailFfiError::InvalidRequest(_))
        ));
    }

    #[test]
    fn probe_rejects_missing_oauth_token() {
        let mut params = probe_params(Encryption::Tls, "imap.example.com", None);
        params.auth_type = Some("oauth2_gmail".to_string());
        assert!(matches!(
            probe_imap_connection(&params),
            Err(MailFfiError::InvalidRequest(_))
        ));
    }

    #[test]
    fn probe_plaintext_encryption_is_rejected_deterministically() {
        let params = probe_params(Encryption::None, "imap.example.com", Some("pw"));
        assert!(probe_imap_connection(&params).is_err());
    }

    #[test]
    fn reconnect_resolves_existing_password_account() {
        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx_arc(pool);
        assert!(reconnect_account(&ctx, "acc1").is_ok());
    }

    #[test]
    fn reconnect_unknown_account_errors() {
        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx_arc(pool);
        assert!(matches!(
            reconnect_account(&ctx, "ghost"),
            Err(MailFfiError::AccountNotFound(_))
        ));
    }

    #[test]
    fn reconnect_with_no_runtime_returns_not_initialized() {
        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx_arc(pool);
        assert!(matches!(
            reconnect_account_with_runtime(&ctx, "acc1", None),
            Err(MailFfiError::NotInitialized)
        ));
    }

    #[test]
    fn create_account_auto_start_seam_registers_workers_once() {
        let rt = crate::runtime::runtime().expect("runtime");
        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx_arc(pool);

        let mut conn = ctx.pool.get().unwrap();
        let response = create_account(
            &mut conn,
            &ctx.credential_key,
            password_request("auto@example.com"),
        )
        .unwrap();
        drop(conn);

        // `create_account` opportunistically auto-starts through the
        // process-global context. Other tests may have initialized that
        // context, so remove that optional worker before exercising this
        // test's explicit local-worker seam.
        crate::state::registry().stop_account(&response.id);

        let (sync, backfill) = crate::state::start_account_workers(rt, &ctx, &response.id);
        assert!(sync && backfill, "first auto-start spawns both workers");
        assert!(crate::state::registry().is_sync_running(&response.id));

        let (sync_again, _) = crate::state::start_account_workers(rt, &ctx, &response.id);
        assert!(
            !sync_again,
            "second auto-start does not respawn the live sync worker"
        );

        crate::state::registry().stop_account(&response.id);
    }

    #[test]
    fn reconnect_account_releases_db_pool_lock_during_oauth_refresh() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let token_url = format!("http://{}", listener.local_addr().unwrap());
        let (arrived_tx, arrived_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let token_server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut wire = BufReader::new(socket);
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                assert!(wire.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = len.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; content_len];
            wire.read_exact(&mut body).unwrap();
            let _ = arrived_tx.send(());
            release_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("main thread must acquire pool lock while HTTP refresh is in flight");
            let payload = r#"{"access_token":"reconnected-access","refresh_token":"rotated-refresh","expires_in":3600}"#;
            write!(
                wire.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            )
            .unwrap();
        });

        let pool = crate::test_support::pool_with_seeded_data();
        let ctx = crate::test_support::ctx_arc(pool);
        {
            let conn = ctx.pool.get().unwrap();
            conn.execute(
                "UPDATE accounts SET smtp_host=?1, auth_type='oauth2_gmail', oauth2_client_id='review-loopback', \
                 oauth2_refresh_token='old-refresh', oauth2_access_token=NULL, oauth2_expires_at='2000-01-01T00:00:00Z' \
                 WHERE id='acc1'",
                [&token_url],
            )
            .unwrap();
        }

        let ctx_bg = Arc::clone(&ctx);
        let worker =
            std::thread::spawn(move || reconnect_account_with_runtime(&ctx_bg, "acc1", None));

        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reconnect must initiate OAuth2 token refresh");
        {
            let conn = ctx
                .pool
                .get()
                .expect("pool lock must not be held during OAuth2 HTTP refresh");
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
                .unwrap();
            assert!(count >= 1);
        }
        let _ = release_tx.send(());

        let result = worker.join().unwrap();
        token_server.join().unwrap();
        assert!(matches!(result, Err(MailFfiError::NotInitialized)));

        let conn = ctx.pool.get().unwrap();
        assert_eq!(
            crate::credentials::get_encrypted_credential(
                &conn,
                &ctx.credential_key,
                "acc1",
                "oauth2_access_token"
            )
            .unwrap()
            .as_deref(),
            Some("reconnected-access")
        );
    }

    #[test]
    fn a_certificate_pin_is_stored_only_for_servers_on_this_device() {
        let mut conn = migrated_conn();
        let key = [21u8; 32];
        let pin = "ab".repeat(32);

        let mut remote = password_request("remote@example.com");
        remote.tls_pin_sha256 = Some(pin.clone());
        assert!(matches!(
            create_account(&mut conn, &key, remote),
            Err(MailFfiError::InvalidRequest(_))
        ));

        let mut bridge = password_request("bridge@proton.me");
        bridge.imap_host = "127.0.0.1".to_string();
        bridge.smtp_host = "127.0.0.1".to_string();
        bridge.tls_pin_sha256 = Some(pin);
        let created = create_account(&mut conn, &key, bridge).unwrap();
        let stored = load_account(&conn, &created.id).unwrap().tls_pin_sha256;
        assert_eq!(stored, Some(["AB"; 32].join(":")));
    }

    #[test]
    fn create_account_preserves_separate_username() {
        let pool = crate::test_support::pool_with_seeded_data();
        let mut conn = pool.get().unwrap();
        let key = [0x11u8; 32];
        let request = CreateAccountRequest {
            email: "user@example.com".to_string(),
            display_name: "User".to_string(),
            auth_type: Some("password".to_string()),
            imap_host: "imap.example.com".to_string(),
            imap_port: 993,
            imap_encryption: Encryption::Tls,
            smtp_host: "smtp.example.com".to_string(),
            smtp_port: 465,
            smtp_encryption: Encryption::Tls,
            username: "custom-login-id".to_string(),
            password: Some("app-password".to_string()),
            oauth2_client_id: None,
            oauth2_client_secret: None,
            oauth2_refresh_token: None,
            oauth2_access_token: None,
            oauth2_expires_at: None,
            tls_pin_sha256: None,
        };
        let created = create_account(&mut conn, &key, request).expect("create_account should succeed");
        assert_eq!(created.email, "user@example.com");
        assert_eq!(created.username, "custom-login-id");
        let loaded = load_account(&conn, &created.id).expect("load_account should succeed");
        assert_eq!(loaded.username, "custom-login-id");
    }
}

#[cfg(test)]
#[path = "account_auth_retry_review_tests.rs"]
mod auth_retry_review_tests;
