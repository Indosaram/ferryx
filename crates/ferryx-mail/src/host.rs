//! The host side of the mail backend: open the store, receive its events, and stop it.
//!
//! The daemon calls [`open`] with its data directory and the store's credential key before the
//! first mail call, then [`crate::dispatch::dispatch`] for every UI call. Events (new mail,
//! accounts changed, re-authentication required, scheduler, sync and dead-lettered offline
//! mutations) arrive on the channel [`open`] returns.
//!
//! The store is a SQLCipher database keyed with a passphrase derived from the credential key
//! ([`store_passphrase`]); the mail directory is private to the user on Unix (0700, store files
//! 0600). Neither is a boundary against code running as the same user: such code can read the
//! OS keystore entry the daemon reads. Encryption protects the store at rest (backups, another
//! account, a lost disk), and the daemon refuses send/export/settings methods from processes
//! inside Ferryx panes (see the daemon's mail gate).

use std::ffi::{c_char, CStr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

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
    /// A scheduler transition (contract C1). `event` is one of `sendLaterSent`,
    /// `sendLaterFailed`, `sendLaterUncertain`, `reminderTriggered`, `snoozeTriggered`,
    /// `agentSendQueued`, `agentSendSent`, `agentSendCancelled`, `agentSendFailed`.
    #[serde(rename_all = "camelCase")]
    Scheduler {
        event: String,
        item_id: String,
        account_id: Option<String>,
        email_id: Option<String>,
        error: Option<String>,
    },
    /// One account's sync pass: `state` is `started`, `finished` or `error`.
    #[serde(rename_all = "camelCase")]
    Sync {
        account_id: String,
        state: String,
        error: Option<String>,
    },
    /// An offline mutation was dead-lettered: it will never be replayed (contract C1, B5).
    #[serde(rename_all = "camelCase")]
    MutationFailed {
        account_id: String,
        email_ids: Vec<String>,
        op: String,
        error: String,
    },
    /// Whether an account reached its server on its last sync pass: `false` after a pass that
    /// failed on the network, `true` after one that succeeded. Sent on every pass, so a window
    /// that subscribes later learns the state at the next one.
    #[serde(rename_all = "camelCase")]
    Connection { account_id: String, connected: bool },
    /// The account's offline queue changed: `state` is `queued` (an intent could not be
    /// delivered and waits for a later flush) or `flushed` (queued intents left the queue).
    #[serde(rename_all = "camelCase")]
    PendingMutations { account_id: String, state: String },
    /// A calendar sync declined `count` invitations on the owner's behalf.
    #[serde(rename_all = "camelCase")]
    CalendarAutoDeclined { account_id: String, count: u32 },
    /// A queued RSVP organizer reply left the queue: `state` is `drained` (a later flush sent
    /// it) or `failed` (delivery is uncertain, so it is not retried automatically). A reply that
    /// could not be sent at once is reported to its caller (`MAIL_RSVP_REPLY_QUEUED`).
    #[serde(rename_all = "camelCase")]
    RsvpReply {
        account_id: String,
        state: String,
        event_id: String,
        summary: String,
        error: Option<String>,
    },
    /// Total unread inbox message count changed (after sync, read/unread, delete, move, snooze).
    #[serde(rename_all = "camelCase")]
    UnreadChanged { total_unread: u64 },
    /// A recent unread inbox message carried a one-time verification code (subject or backfilled body).
    #[serde(rename_all = "camelCase")]
    OtpDetected {
        account_id: String,
        email_id: String,
        sender: String,
        subject: String,
        code: String,
        expires_at_ms: i64,
    },
    /// Background body-backfill progress: `state` is `started`, `progress`, `completed`, or `error`.
    #[serde(rename_all = "camelCase")]
    Backfill {
        account_id: String,
        state: String,
        completed: u32,
        total: u32,
        error: Option<String>,
    },
    /// SMTP send outbox transition: `state` is `queued`, `flushed`, or `failed`.
    #[serde(rename_all = "camelCase")]
    Outbox {
        account_id: String,
        state: String,
        count: u32,
        error: Option<String>,
    },
    /// EML/MBOX/migration import progress: `state` is `started`, `progress`, `completed`, or `error`.
    #[serde(rename_all = "camelCase")]
    ImportProgress {
        account_id: String,
        state: String,
        processed: u32,
        total: u32,
        imported: u32,
        error: Option<String>,
    },
    /// `mail_behavior_prefs` or a `mail.*` app setting changed, so other windows/shell refresh.
    #[serde(rename_all = "camelCase")]
    BehaviorPrefsChanged,
    /// Mail backend lifecycle transition (`ready`, `stopped`, `failed`).
    #[serde(rename_all = "camelCase")]
    Lifecycle { state: String, generation: u64 },
    /// Streaming AI agent output (`chunk`, `complete`, `error`).
    #[serde(rename_all = "camelCase")]
    AgentStream {
        session_id: String,
        event: String,
        content: Option<String>,
        error: Option<String>,
    },
    /// A first-time sender arrived in Inbox and is waiting for Gatekeeper screening.
    #[serde(rename_all = "camelCase")]
    GatekeeperPending {
        account_id: String,
        sender_email: String,
        sender_name: Option<String>,
        email_id: String,
        subject: String,
        pending_count: u32,
    },
}

pub type EventSender = tokio::sync::broadcast::Sender<MailEvent>;

static EVENTS: OnceLock<EventSender> = OnceLock::new();
/// Set once, at the end of a successful [`open`]; a failed open leaves it unset so the next
/// call retries.
static OPENED: OnceLock<EventSender> = OnceLock::new();
/// Serializes [`open`]: two first callers must not both open the store, install the context
/// and re-arm the agent send queue.
static OPEN_LOCK: Mutex<()> = Mutex::new(());

/// Where the store lives under `data_dir`.
pub fn db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mail").join("mail.db")
}

/// Where fetched attachments are cached under `data_dir` (the backend writes there).
pub fn attachment_cache_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("mail").join("AttachmentCache")
}

/// Whether [`open`] has completed in this process.
pub fn is_open() -> bool {
    OPENED.get().is_some()
}

/// The SQLCipher passphrase of the store: 64 hex characters derived from the credential key
/// with a fixed domain label, so the store key and the per-secret key are never the same bytes
/// while both still come from the one key the OS keystore holds.
pub fn store_passphrase(credential_key: &[u8; 32]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"ferryx-mail sqlcipher store key v1\0");
    hasher.update(credential_key);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Makes `path` private to the user: 0700 for a directory, 0600 for a file. Unix only; on
/// Windows the per-user profile ACL already keeps other users out. Best effort: a failure is
/// logged, never fatal.
pub fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return;
        };
        if metadata.file_type().is_symlink() {
            return;
        }
        let mode = if metadata.is_dir() { 0o700 } else { 0o600 };
        if metadata.permissions().mode() & 0o777 != mode {
            if let Err(error) =
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            {
                log::warn!(
                    "could not restrict {} to its owner: {error}",
                    path.display()
                );
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// The store, its sidecars and the attachment cache (and every cached file) made private.
fn restrict_store(data_dir: &Path, db_path: &Path) {
    if let Some(mail_dir) = db_path.parent() {
        restrict_to_owner(mail_dir);
    }
    restrict_to_owner(db_path);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        restrict_to_owner(Path::new(&sidecar));
    }
    let cache = attachment_cache_dir(data_dir);
    if std::fs::create_dir_all(&cache).is_ok() {
        restrict_to_owner(&cache);
        if let Ok(entries) = std::fs::read_dir(&cache) {
            for entry in entries.flatten() {
                restrict_to_owner(&entry.path());
            }
        }
    }
}

/// Opens (creating, migrating and, if it is still plaintext, encrypting) the store under
/// `data_dir`, makes it the backend's store, re-arms agent sends still inside their undo
/// window, starts the scheduler (the daemon owns it: contract C2) and starts sync for every
/// account.
///
/// `credential_key` encrypts each stored secret (AES-256-GCM) and, through
/// [`store_passphrase`], the whole store (SQLCipher); it never touches the disk next to the
/// store. Returns the event channel. Calls are serialized: a second call after a success
/// returns the same channel and keeps the store that is already open; a call after a failure
/// tries again.
///
/// Blocking (disk, SQLCipher key derivation): call it off the async runtime.
pub fn open(data_dir: &Path, credential_key: [u8; 32]) -> Result<EventSender> {
    let _serialized = OPEN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(events) = OPENED.get() {
        return Ok(events.clone());
    }
    let _ = rustls::crypto::ring::default_provider().install_default();
    let db_path = db_path(data_dir);
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| MailFfiError::Internal(format!("mail store directory: {e}")))?;
        restrict_to_owner(parent);
    }
    let passphrase = store_passphrase(&credential_key);
    let opened = ferryx_mail_core::db::init_encrypted_database_pool(&db_path, &passphrase)?;
    restrict_store(data_dir, &db_path);
    let ctx = Arc::new(AppCtx {
        pool: opened.pool,
        db_path,
        // The transfer artifact keys its database copy with this; empty while the store is
        // still plaintext (a conversion that failed this run is retried at the next open).
        sqlcipher_key: if opened.encrypted {
            passphrase
        } else {
            String::new()
        },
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
    // Scheduled sends, snoozes, reminders and the agent send backstop run while the daemon
    // does, whether or not a mail window is open.
    crate::ffi::organize_api::start_scheduler(Arc::clone(&ctx));
    if !crate::ffi::MahoMailStartAllAccountSync() {
        log::error!("mail sync did not start for the stored accounts");
    }
    let _ = OPENED.set(events.clone());
    send(MailEvent::Lifecycle {
        state: "ready".into(),
        generation: 1,
    });
    if let Ok(total_unread) = crate::read::total_inbox_unread(&ctx) {
        send(MailEvent::UnreadChanged { total_unread });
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

/// Maps one call of the backend's 4-string event callback to a [`MailEvent`].
///
/// Wire encoding per `event_type`:
/// - `accounts-changed`, `auth-reauth-required` (`provider`, `reason`), `auth-refresh-succeeded`;
/// - `scheduler`: `account_id` may be empty, `provider` is the event name, `reason` is JSON
///   `{"itemId": String, "emailId": String|null, "error": String|null}`;
/// - `sync`: `provider` is the state (`started` | `finished` | `error`), `reason` the error
///   text (empty for none);
/// - `mutationFailed`: `provider` is the operation, `reason` is JSON
///   `{"emailIds": [String], "error": String}`;
/// - `connection`: `provider` is `connected` or `disconnected`;
/// - `pendingMutations`: `provider` is the state (`queued` | `flushed`);
/// - `calendarAutoDeclined`: `provider` is the decimal count;
/// - `rsvpReply`: `provider` is the state (`failed` | `drained`), `reason` is JSON
///   `{"eventId": String, "summary": String, "error": String|null}`.
fn map_event(
    event_type: &str,
    account_id: String,
    provider: String,
    reason: String,
) -> Option<MailEvent> {
    let non_empty = |text: String| Some(text).filter(|text| !text.is_empty());
    Some(match event_type {
        "accounts-changed" => MailEvent::AccountsChanged { account_id },
        "auth-reauth-required" => MailEvent::AuthRequired {
            account_id,
            provider,
            reason,
        },
        "auth-refresh-succeeded" => MailEvent::AuthRefreshSucceeded { account_id },
        "scheduler" => {
            let detail: serde_json::Value = serde_json::from_str(&reason).unwrap_or_default();
            let field = |name: &str| {
                detail
                    .get(name)
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            };
            MailEvent::Scheduler {
                event: provider,
                item_id: field("itemId").unwrap_or_default(),
                account_id: non_empty(account_id),
                email_id: field("emailId"),
                error: field("error"),
            }
        }
        "sync" => MailEvent::Sync {
            account_id,
            state: provider,
            error: non_empty(reason),
        },
        "mutationFailed" => {
            let detail: serde_json::Value = serde_json::from_str(&reason).unwrap_or_default();
            MailEvent::MutationFailed {
                account_id,
                email_ids: detail
                    .get("emailIds")
                    .and_then(|ids| ids.as_array())
                    .map(|ids| {
                        ids.iter()
                            .filter_map(|id| id.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default(),
                op: provider,
                error: detail
                    .get("error")
                    .and_then(|error| error.as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| reason.clone()),
            }
        }
        "connection" => MailEvent::Connection {
            account_id,
            connected: provider == "connected",
        },
        "pendingMutations" => MailEvent::PendingMutations {
            account_id,
            state: provider,
        },
        "calendarAutoDeclined" => MailEvent::CalendarAutoDeclined {
            account_id,
            count: provider.parse().unwrap_or_default(),
        },
        "rsvpReply" => {
            let detail: serde_json::Value = serde_json::from_str(&reason).unwrap_or_default();
            let field = |name: &str| {
                detail
                    .get(name)
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            };
            MailEvent::RsvpReply {
                account_id,
                state: provider,
                event_id: field("eventId").unwrap_or_default(),
                summary: field("summary").unwrap_or_default(),
                error: field("error"),
            }
        }
        "unreadChanged" => MailEvent::UnreadChanged {
            total_unread: provider.parse().unwrap_or_default(),
        },
        "otpDetected" => {
            let detail: serde_json::Value = serde_json::from_str(&reason).unwrap_or_default();
            let field = |name: &str| {
                detail
                    .get(name)
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            };
            MailEvent::OtpDetected {
                account_id,
                email_id: field("emailId").unwrap_or_default(),
                sender: field("sender").unwrap_or_default(),
                subject: field("subject").unwrap_or_default(),
                code: provider,
                expires_at_ms: detail
                    .get("expiresAtMs")
                    .and_then(|v| v.as_i64())
                    .unwrap_or_default(),
            }
        }
        "backfill" => {
            let detail: serde_json::Value = serde_json::from_str(&reason).unwrap_or_default();
            MailEvent::Backfill {
                account_id,
                state: provider,
                completed: detail
                    .get("completed")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_default() as u32,
                total: detail
                    .get("total")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_default() as u32,
                error: detail
                    .get("error")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
            }
        }
        "outbox" => {
            let detail: serde_json::Value = serde_json::from_str(&reason).unwrap_or_default();
            MailEvent::Outbox {
                account_id,
                state: provider,
                count: detail
                    .get("count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_default() as u32,
                error: detail
                    .get("error")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
            }
        }
        "importProgress" => {
            let detail: serde_json::Value = serde_json::from_str(&reason).unwrap_or_default();
            MailEvent::ImportProgress {
                account_id,
                state: provider,
                processed: detail
                    .get("processed")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_default() as u32,
                total: detail
                    .get("total")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_default() as u32,
                imported: detail
                    .get("imported")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_default() as u32,
                error: detail
                    .get("error")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
            }
        }
        "behaviorPrefsChanged" => MailEvent::BehaviorPrefsChanged,
        "lifecycle" => MailEvent::Lifecycle {
            state: provider,
            generation: reason.parse().unwrap_or(1),
        },
        "agentStream" => {
            let detail: serde_json::Value = serde_json::from_str(&reason).unwrap_or_default();
            MailEvent::AgentStream {
                session_id: account_id,
                event: provider,
                content: detail
                    .get("content")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                error: detail
                    .get("error")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
            }
        }
        "gatekeeperPending" => {
            let detail: serde_json::Value = serde_json::from_str(&reason).unwrap_or_default();
            MailEvent::GatekeeperPending {
                account_id,
                sender_email: provider,
                sender_name: detail
                    .get("senderName")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                email_id: detail
                    .get("emailId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                subject: detail
                    .get("subject")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                pending_count: detail
                    .get("pendingCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_default() as u32,
            }
        }
        other => {
            log::warn!("mail event {other} has no host mapping");
            return None;
        }
    })
}

unsafe extern "C" fn on_event(
    event_type: *const c_char,
    account_id: *const c_char,
    provider: *const c_char,
    reason: *const c_char,
) {
    if let Some(event) = map_event(
        &text(event_type),
        text(account_id),
        text(provider),
        text(reason),
    ) {
        send(event);
    }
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
        assert_eq!(
            attachment_cache_dir(Path::new("/d")),
            PathBuf::from("/d/mail/AttachmentCache")
        );
    }

    #[test]
    fn the_store_passphrase_is_derived_not_the_credential_key() {
        let key = [7u8; 32];
        let passphrase = store_passphrase(&key);
        assert_eq!(passphrase.len(), 64);
        assert!(passphrase.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(passphrase, store_passphrase(&key), "stable across opens");
        let raw: String = key.iter().map(|b| format!("{b:02x}")).collect();
        assert_ne!(passphrase, raw);
        assert_ne!(passphrase, store_passphrase(&[8u8; 32]));
    }

    #[test]
    fn scheduler_events_map_to_the_c1_shape() {
        let event = map_event(
            "scheduler",
            "acct".into(),
            "sendLaterFailed".into(),
            r#"{"itemId":"s1","emailId":null,"error":"smtp down"}"#.into(),
        )
        .unwrap();
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "kind": "scheduler",
                "event": "sendLaterFailed",
                "itemId": "s1",
                "accountId": "acct",
                "emailId": null,
                "error": "smtp down",
            })
        );
        let no_account = map_event(
            "scheduler",
            String::new(),
            "reminderTriggered".into(),
            r#"{"itemId":"e1","emailId":"e1"}"#.into(),
        )
        .unwrap();
        assert!(matches!(
            no_account,
            MailEvent::Scheduler {
                account_id: None,
                email_id: Some(_),
                error: None,
                ..
            }
        ));
    }

    #[test]
    fn sync_and_mutation_events_map_to_the_c1_shape() {
        let sync = serde_json::to_value(
            map_event("sync", "a".into(), "error".into(), "timeout".into()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            sync,
            serde_json::json!({"kind": "sync", "accountId": "a", "state": "error", "error": "timeout"})
        );
        let done = serde_json::to_value(
            map_event("sync", "a".into(), "finished".into(), String::new()).unwrap(),
        )
        .unwrap();
        assert_eq!(done["error"], serde_json::Value::Null);
        let failed = map_event(
            "mutationFailed",
            "a".into(),
            "move".into(),
            r#"{"emailIds":["e1","e2"],"error":"UIDVALIDITY changed"}"#.into(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(failed).unwrap(),
            serde_json::json!({
                "kind": "mutationFailed",
                "accountId": "a",
                "emailIds": ["e1", "e2"],
                "op": "move",
                "error": "UIDVALIDITY changed",
            })
        );
        assert!(map_event("something-new", "a".into(), String::new(), String::new()).is_none());
    }

    #[test]
    fn connection_queue_and_calendar_events_map_to_their_wire_shape() {
        let wire = |event_type: &str, provider: &str, reason: &str| {
            serde_json::to_value(
                map_event(event_type, "a".into(), provider.into(), reason.into()).unwrap(),
            )
            .unwrap()
        };
        assert_eq!(
            wire("connection", "disconnected", ""),
            serde_json::json!({"kind": "connection", "accountId": "a", "connected": false})
        );
        assert_eq!(wire("connection", "connected", "")["connected"], true);
        assert_eq!(
            wire("pendingMutations", "queued", ""),
            serde_json::json!({"kind": "pendingMutations", "accountId": "a", "state": "queued"})
        );
        assert_eq!(
            wire("calendarAutoDeclined", "3", ""),
            serde_json::json!({"kind": "calendarAutoDeclined", "accountId": "a", "count": 3})
        );
        assert_eq!(
            wire(
                "rsvpReply",
                "failed",
                r#"{"eventId":"ev1","summary":"Review","error":"rejected"}"#
            ),
            serde_json::json!({
                "kind": "rsvpReply",
                "accountId": "a",
                "state": "failed",
                "eventId": "ev1",
                "summary": "Review",
                "error": "rejected",
            })
        );
        assert_eq!(
            wire(
                "rsvpReply",
                "drained",
                r#"{"eventId":"ev1","summary":"","error":null}"#
            )["error"],
            serde_json::Value::Null
        );
        assert_eq!(
            wire("unreadChanged", "7", ""),
            serde_json::json!({"kind": "unreadChanged", "totalUnread": 7})
        );
        assert_eq!(
            wire(
                "otpDetected",
                "482910",
                r#"{"emailId":"e1","sender":"auth@acme.test","subject":"Code","expiresAtMs":1700000000000}"#
            ),
            serde_json::json!({
                "kind": "otpDetected",
                "accountId": "a",
                "emailId": "e1",
                "sender": "auth@acme.test",
                "subject": "Code",
                "code": "482910",
                "expiresAtMs": 1700000000000i64,
            })
        );
        assert_eq!(
            wire(
                "backfill",
                "progress",
                r#"{"completed":10,"total":25,"error":null}"#
            ),
            serde_json::json!({"kind": "backfill", "accountId": "a", "state": "progress", "completed": 10, "total": 25, "error": null})
        );
        assert_eq!(
            wire("outbox", "flushed", r#"{"count":2,"error":null}"#),
            serde_json::json!({"kind": "outbox", "accountId": "a", "state": "flushed", "count": 2, "error": null})
        );
        assert_eq!(
            wire(
                "importProgress",
                "completed",
                r#"{"processed":5,"total":5,"imported":4,"error":null}"#
            ),
            serde_json::json!({"kind": "importProgress", "accountId": "a", "state": "completed", "processed": 5, "total": 5, "imported": 4, "error": null})
        );
        assert_eq!(
            wire("behaviorPrefsChanged", "", ""),
            serde_json::json!({"kind": "behaviorPrefsChanged"})
        );
        assert_eq!(
            wire("lifecycle", "ready", "2"),
            serde_json::json!({"kind": "lifecycle", "state": "ready", "generation": 2})
        );
        assert_eq!(
            wire(
                "agentStream",
                "chunk",
                r#"{"content":"hello","error":null}"#
            ),
            serde_json::json!({"kind": "agentStream", "sessionId": "a", "event": "chunk", "content": "hello", "error": null})
        );
    }

    #[cfg(unix)]
    #[test]
    fn restrict_to_owner_makes_directories_0700_and_files_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "ferryx-mail-perm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mail.db");
        std::fs::write(&file, b"x").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        restrict_to_owner(&dir);
        restrict_to_owner(&file);
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
