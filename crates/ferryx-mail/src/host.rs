//! The host side of the mail backend: open the store, receive its events, and stop it.
//!
//! The daemon calls [`open`] once at start with its data directory and the store's credential
//! key, then [`crate::dispatch::dispatch`] for every UI call. Events (new mail, accounts
//! changed, re-authentication required) arrive on the channel [`open`] returns.

use std::ffi::{c_char, CStr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::error::{MailFfiError, Result};
use crate::state::{self, AppCtx};

/// One backend event, as the mail UI receives it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MailEvent {
    #[serde(rename_all = "camelCase")]
    AccountsChanged { account_id: String },
    #[serde(rename_all = "camelCase")]
    AuthRequired {
        account_id: String,
        provider: String,
        reason: String,
    },
    #[serde(rename_all = "camelCase")]
    AuthRefreshSucceeded { account_id: String },
    /// A message newly arrived in an inbox (not a backfilled one). `cursor` orders arrivals
    /// within the account; `epoch` is the folder's UIDVALIDITY generation.
    #[serde(rename_all = "camelCase")]
    NewMail {
        account_id: String,
        email_id: String,
        message_id: String,
        sender: String,
        subject: String,
        cursor: u64,
        epoch: u64,
    },
}

pub type EventSender = tokio::sync::broadcast::Sender<MailEvent>;

static EVENTS: OnceLock<EventSender> = OnceLock::new();

/// Where the store lives under `data_dir`.
pub fn db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mail").join("mail.db")
}

/// Opens (creating and migrating) the store under `data_dir`, makes it the backend's store,
/// re-arms agent sends still inside their undo window, and starts sync for every account.
///
/// `credential_key` encrypts each stored secret (AES-256-GCM); it never touches the disk
/// next to the store. Returns the event channel; a second call returns the same channel and
/// keeps the store that is already open.
pub fn open(data_dir: &Path, credential_key: [u8; 32]) -> Result<EventSender> {
    if let Some(events) = EVENTS.get() {
        return Ok(events.clone());
    }
    let _ = rustls::crypto::ring::default_provider().install_default();
    let db_path = db_path(data_dir);
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| MailFfiError::Internal(format!("mail store directory: {e}")))?;
    }
    let pool = ferryx_mail_core::db::init_database_pool(&db_path)?;
    let ctx = Arc::new(AppCtx {
        pool,
        db_path,
        sqlcipher_key: String::new(),
        credential_key,
    });
    state::set_ctx(Arc::clone(&ctx))?;
    let events = EVENTS
        .get_or_init(|| tokio::sync::broadcast::channel(256).0)
        .clone();
    // The backend reports through two process-wide callbacks; they forward into the channel.
    crate::ffi::MahoMailRegisterEventCallback(Some(on_event));
    crate::ffi::MahoMailRegisterNewMailCallback(Some(on_new_mail));
    if let Err(e) = crate::ffi::agent_send_delay::resume_pending(&ctx) {
        log::error!("agent send queue recovery failed: {e}");
    }
    if !crate::ffi::MahoMailStartAllAccountSync() {
        log::error!("mail sync did not start for the stored accounts");
    }
    Ok(events)
}

/// Stops every sync and backfill worker. The store stays open.
pub fn stop() {
    state::registry().stop_all_sync();
    state::registry().stop_all_backfill();
}

fn send(event: MailEvent) {
    if let Some(events) = EVENTS.get() {
        // No receiver is fine: nobody has the mail surface open.
        let _ = events.send(event);
    }
}

fn text(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: the backend passes NUL-terminated strings valid for the callback's duration.
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

unsafe extern "C" fn on_event(
    event_type: *const c_char,
    account_id: *const c_char,
    provider: *const c_char,
    reason: *const c_char,
) {
    let account_id = text(account_id);
    let event = match text(event_type).as_str() {
        "accounts-changed" => MailEvent::AccountsChanged { account_id },
        "auth-reauth-required" => MailEvent::AuthRequired {
            account_id,
            provider: text(provider),
            reason: text(reason),
        },
        "auth-refresh-succeeded" => MailEvent::AuthRefreshSucceeded { account_id },
        other => {
            log::warn!("mail event {other} has no host mapping");
            return;
        }
    };
    send(event);
}

unsafe extern "C" fn on_new_mail(
    account_id: *const c_char,
    email_id: *const c_char,
    message_id: *const c_char,
    sender: *const c_char,
    subject: *const c_char,
    cursor: u64,
    epoch: u64,
) {
    send(MailEvent::NewMail {
        account_id: text(account_id),
        email_id: text(email_id),
        message_id: text(message_id),
        sender: text(sender),
        subject: text(subject),
        cursor,
        epoch,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_serialize_with_a_kind_tag() {
        let value = serde_json::to_value(MailEvent::NewMail {
            account_id: "a".into(),
            email_id: "e".into(),
            message_id: "m".into(),
            sender: "s".into(),
            subject: "t".into(),
            cursor: 3,
            epoch: 9,
        })
        .unwrap();
        assert_eq!(value["kind"], "newMail");
        assert_eq!(value["accountId"], "a");
        assert_eq!(value["cursor"], 3);
    }

    #[test]
    fn the_store_lives_in_a_mail_directory() {
        assert_eq!(db_path(Path::new("/d")), PathBuf::from("/d/mail/mail.db"));
    }
}
