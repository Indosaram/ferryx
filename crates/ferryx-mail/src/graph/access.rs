//! Whether a Microsoft 365 account can still use IMAP and SMTP AUTH, and the switch of
//! one that cannot to Microsoft Graph.

use ferryx_mail_core::db::SqlitePool;
use ferryx_mail_core::error::AppError;
use ferryx_mail_core::mailbox::MailProtocol;
use ferryx_mail_core::models::account::{AccountResponse, CreateAccountRequest};
use rusqlite::Connection;
use serde::Serialize;

use crate::account::{self, AccountAuth, ImapAuth};
use crate::credentials::store_encrypted_credential;
use crate::error::{MailFfiError, Result};

/// Folder epoch that no Graph listing reports, so the first one replaces the IMAP cache.
const STALE_EPOCH: i64 = u32::MAX as i64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Ok,
    /// The server refuses this protocol for the mailbox or the tenant.
    Disabled,
    /// Nothing can be concluded.
    Unreachable,
}

#[derive(Debug, Serialize)]
pub struct MicrosoftAccess {
    pub account_id: String,
    pub imap: Access,
    pub smtp: Access,
    pub switch_offered: bool,
}

fn is_microsoft_host(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    [".office365.com", ".outlook.com"]
        .iter()
        .any(|suffix| host.ends_with(suffix))
}

/// Exchange Online answers a disabled IMAP mailbox like a failed sign-in, with a token
/// that was just refreshed.
pub(crate) fn classify_imap(outcome: Result<()>) -> Access {
    let Err(error) = outcome else {
        return Access::Ok;
    };
    let message = error.to_string().to_ascii_lowercase();
    if matches!(error, MailFfiError::Core(AppError::Auth(_)))
        || message.contains("authenticate failed")
        || message.contains("login failed")
        || message.contains("authenticated but not connected")
    {
        Access::Disabled
    } else {
        Access::Unreachable
    }
}

/// Only Exchange Online's own "client authentication is disabled" answer counts.
pub(crate) fn classify_smtp(outcome: Result<()>) -> Access {
    match outcome {
        Ok(()) => Access::Ok,
        Err(error) if error.to_string().contains("5.7.139") => Access::Disabled,
        Err(_) => Access::Unreachable,
    }
}

/// Signs in to both servers of the account. No message is sent.
pub fn probe_microsoft_access(
    pool: &SqlitePool,
    credential_key: &[u8; 32],
    account_id: &str,
) -> Result<MicrosoftAccess> {
    probe_with(
        pool,
        credential_key,
        account_id,
        |resolved| account::connect_mailbox(resolved).map(account::safe_logout),
        |resolved| {
            let account = &resolved.account;
            let (secret, xoauth2) = match &resolved.auth {
                ImapAuth::Password(password) => (password, false),
                ImapAuth::OAuth2 { access_token } => (access_token, true),
            };
            Ok(ferryx_mail_core::smtp_client::probe_auth(
                &account.smtp_host,
                account.smtp_port,
                &account.smtp_encryption,
                &account.username,
                secret,
                xoauth2,
                account.tls_pin_sha256.as_deref(),
            )?)
        },
    )
}

pub(crate) fn probe_with(
    pool: &SqlitePool,
    credential_key: &[u8; 32],
    account_id: &str,
    imap: impl FnOnce(&AccountAuth) -> Result<()>,
    smtp: impl FnOnce(&AccountAuth) -> Result<()>,
) -> Result<MicrosoftAccess> {
    let account = {
        let conn = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
        account::load_account(&conn, account_id)?
    };
    let mut access = MicrosoftAccess {
        account_id: account_id.to_string(),
        imap: Access::Ok,
        smtp: Access::Ok,
        switch_offered: false,
    };
    if account.protocol != MailProtocol::Imap || !is_microsoft_host(&account.imap_host) {
        return Ok(access);
    }
    let resolved = account::resolve_account_auth_pooled(pool, credential_key, account_id)?;
    access.imap = classify_imap(imap(&resolved));
    access.smtp = classify_smtp(smtp(&resolved));
    access.switch_offered = access.imap == Access::Disabled || access.smtp == Access::Disabled;
    Ok(access)
}

/// Stores a Graph grant on the account and moves it to Graph in one transaction. The
/// caller has already opened the mailbox with the new token, so a failure anywhere
/// leaves the account as it was.
pub(crate) fn switch_to_graph(
    conn: &mut Connection,
    credential_key: &[u8; 32],
    account_id: &str,
    request: CreateAccountRequest,
) -> Result<AccountResponse> {
    let account = account::load_account(conn, account_id)?;
    if !matches!(account.protocol, MailProtocol::Imap | MailProtocol::Graph)
        || account.auth_type == "oauth2_gmail"
    {
        return Err(MailFfiError::InvalidRequest(format!(
            "account {account_id} is not a Microsoft 365 account"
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
    let present = |value: &Option<String>| value.clone().filter(|value| !value.is_empty());
    let access_token = present(&request.oauth2_access_token)
        .ok_or_else(|| MailFfiError::OAuth("missing access_token".to_string()))?;
    let refresh_token = present(&request.oauth2_refresh_token)
        .ok_or_else(|| MailFfiError::OAuth("missing refresh_token".to_string()))?;

    // Stops the IMAP workers before the account changes under them.
    crate::state::registry().stop_account(account_id);
    let switched = (|| -> Result<()> {
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE accounts
             SET protocol = 'graph', auth_type = 'oauth2_outlook', password = NULL,
                 oauth2_client_id = ?1, oauth2_client_secret = NULL,
                 oauth2_refresh_token = NULL, oauth2_access_token = NULL,
                 oauth2_expires_at = ?2, updated_at = datetime('now')
             WHERE id = ?3",
            rusqlite::params![
                request.oauth2_client_id,
                request.oauth2_expires_at,
                account_id
            ],
        )?;
        tx.execute(
            "DELETE FROM encrypted_credentials WHERE account_id = ?1
             AND credential_type IN ('password', 'oauth2_client_secret')",
            [account_id],
        )?;
        store_encrypted_credential(
            &tx,
            credential_key,
            account_id,
            "oauth2_access_token",
            &access_token,
        )?;
        store_encrypted_credential(
            &tx,
            credential_key,
            account_id,
            "oauth2_refresh_token",
            &refresh_token,
        )?;
        if account.protocol == MailProtocol::Imap {
            tx.execute(
                "UPDATE folders SET uid_validity = ?1 WHERE account_id = ?2 AND uid_validity != 0",
                rusqlite::params![STALE_EPOCH, account_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    })();
    // Restarted either way: after a failure the account is unchanged and has to keep syncing.
    crate::state::spawn_account_workers_if_ready(account_id);
    switched?;
    crate::ffi::emit_refresh_succeeded_event(account_id);
    crate::ffi::emit_accounts_changed_event(account_id);
    Ok(AccountResponse::from_account(&account::load_account(
        conn, account_id,
    )?))
}

#[cfg(test)]
mod tests {
    use ferryx_mail_core::models::account::Encryption;

    use super::*;

    const KEY: [u8; 32] = [7u8; 32];

    fn pool() -> SqlitePool {
        let pool = crate::test_support::pool_with_seeded_data();
        pool.get()
            .unwrap()
            .execute_batch(
                "UPDATE accounts SET imap_host = 'outlook.office365.com',
                     smtp_host = 'smtp.office365.com' WHERE id = 'acc1';
                 UPDATE folders SET uid_validity = 9 WHERE id = 'fold1';",
            )
            .unwrap();
        pool
    }

    fn grant(email: &str) -> CreateAccountRequest {
        CreateAccountRequest {
            email: email.into(),
            display_name: "Test".into(),
            auth_type: Some("oauth2_outlook".into()),
            imap_host: "outlook.office365.com".into(),
            imap_port: 993,
            imap_encryption: Encryption::Tls,
            smtp_host: "smtp.office365.com".into(),
            smtp_port: 587,
            smtp_encryption: Encryption::StartTls,
            username: email.into(),
            password: None,
            oauth2_client_id: Some("client".into()),
            oauth2_client_secret: None,
            oauth2_access_token: Some("graph-access".into()),
            oauth2_refresh_token: Some("graph-refresh".into()),
            oauth2_expires_at: None,
            tls_pin_sha256: None,
        }
    }

    fn refused(message: &str) -> Result<()> {
        Err(MailFfiError::Core(AppError::Auth(message.into())))
    }

    #[test]
    fn a_tenant_with_only_smtp_auth_disabled_is_offered_the_switch() {
        let access = probe_with(
            &pool(),
            &KEY,
            "acc1",
            |_| Ok(()),
            |_| refused("permanent error (535): 5.7.139 Authentication unsuccessful"),
        )
        .unwrap();

        assert_eq!((access.imap, access.smtp), (Access::Ok, Access::Disabled));
        assert!(access.switch_offered);
    }

    #[test]
    fn a_tenant_with_imap_disabled_is_offered_the_switch() {
        let access = probe_with(
            &pool(),
            &KEY,
            "acc1",
            |_| refused("AUTHENTICATE failed."),
            |_| Ok(()),
        )
        .unwrap();

        assert_eq!(access.imap, Access::Disabled);
        assert!(access.switch_offered);
    }

    #[test]
    fn a_working_or_unreachable_account_is_not_moved() {
        let unreachable = |_: &AccountAuth| {
            Err(MailFfiError::Core(AppError::Network("timed out".into())))
        };
        let access = probe_with(&pool(), &KEY, "acc1", unreachable, |_| Ok(())).unwrap();

        assert_eq!(access.imap, Access::Unreachable);
        assert!(!access.switch_offered);
    }

    #[test]
    fn switching_keeps_the_account_and_marks_the_imap_cache_stale() {
        let pool = pool();
        let mut conn = pool.get().unwrap();

        switch_to_graph(&mut conn, &KEY, "acc1", grant("user@example.com")).unwrap();

        let account = account::load_account(&conn, "acc1").unwrap();
        assert_eq!(account.protocol, MailProtocol::Graph);
        assert_eq!(account.auth_type, "oauth2_outlook");
        assert_eq!(account.password, None);
        let epoch: i64 = conn
            .query_row(
                "SELECT uid_validity FROM folders WHERE id = 'fold1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(epoch, STALE_EPOCH);
    }

    #[test]
    fn a_switch_that_fails_midway_keeps_the_imap_account_and_its_password() {
        let pool = pool();
        let mut conn = pool.get().unwrap();
        conn.execute_batch(
            "CREATE TRIGGER refuse_grant BEFORE INSERT ON encrypted_credentials
             WHEN NEW.credential_type = 'oauth2_refresh_token'
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();

        assert!(switch_to_graph(&mut conn, &KEY, "acc1", grant("user@example.com")).is_err());

        let account = account::load_account(&conn, "acc1").unwrap();
        assert_eq!(account.protocol, MailProtocol::Imap);
        assert_eq!(account.password.as_deref(), Some("secret_password_123"));
    }

    #[test]
    fn a_grant_for_another_mailbox_leaves_the_account_as_it_was() {
        let pool = pool();
        let mut conn = pool.get().unwrap();

        assert!(switch_to_graph(&mut conn, &KEY, "acc1", grant("other@example.com")).is_err());

        let account = account::load_account(&conn, "acc1").unwrap();
        assert_eq!(account.protocol, MailProtocol::Imap);
        assert_eq!(account.password.as_deref(), Some("secret_password_123"));
    }
}
