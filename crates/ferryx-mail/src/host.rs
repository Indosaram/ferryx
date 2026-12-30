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

pub use crate::sync::{AccountRunOutcome, AccountRunStatus, NewMailArrival, RunOnceReport};
pub use ferryx_mail_proto::MailEvent;

pub type EventSender = tokio::sync::broadcast::Sender<MailEvent>;

static EVENTS: OnceLock<EventSender> = OnceLock::new();
/// Set once, at the end of a successful [`open`] or [`open_idle`]; a failed open leaves it
/// unset so the next call retries.
static OPENED: OnceLock<EventSender> = OnceLock::new();
/// Serializes [`open`] and [`open_idle`]: two first callers must not both open the store and
/// install the context. Holds whether [`open`] has already started the daemon's services.
static OPEN_LOCK: Mutex<bool> = Mutex::new(false);
/// Held by [`run_once`] for its whole pass and by [`start_workers`], so a foreground start
/// waits for a bounded background pass. Taken before [`LIFECYCLE_LOCK`].
static WORKER_RUN_LOCK: Mutex<()> = Mutex::new(());
/// Makes starting and stopping the workers atomic with each other.
static LIFECYCLE_LOCK: Mutex<()> = Mutex::new(());
/// Counts [`stop_workers`] calls, so a start still waiting for [`run_once`] is cancelled by a
/// later stop.
static STOPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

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

#[cfg(unix)]
const ATTACHMENT_CACHE_PERM_MARKER: &str = ".attachment_cache_perms_v1";

#[cfg(unix)]
fn restrict_attachment_cache_entries(cache: &Path, marker: &Path) {
    if let Ok(entries) = std::fs::read_dir(cache) {
        for entry in entries.flatten() {
            restrict_to_owner(&entry.path());
        }
    }
    if std::fs::write(marker, b"1").is_ok() {
        restrict_to_owner(marker);
    }
}

/// The store, its sidecars and the attachment cache directory made private.
///
/// The attachment cache directory is restricted to `0o700` synchronously before
/// `ready`, and newly cached files are restricted to `0o600` on write. Legacy
/// pre-existing cache files are swept once off the startup path and tracked by
/// a marker file in the mail directory so cold startup stays O(1).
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
        #[cfg(unix)]
        if let Some(mail_dir) = cache.parent() {
            let marker = mail_dir.join(ATTACHMENT_CACHE_PERM_MARKER);
            if !marker.exists() {
                let cache_bg = cache.clone();
                let _ = std::thread::Builder::new()
                    .name("mail-cache-perms".into())
                    .spawn(move || {
                        restrict_attachment_cache_entries(&cache_bg, &marker);
                    });
            }
        }
    }
}

/// Opens (creating, migrating and, if it is still plaintext, encrypting) the store under
/// `data_dir` and makes it the backend's store without starting any background workers,
/// scheduler, or agent send recovery.
pub fn open_idle(data_dir: &Path, credential_key: [u8; 32]) -> Result<EventSender> {
    let _serialized = lock(&OPEN_LOCK);
    open_store(data_dir, credential_key, || Ok(()))
}

/// Opens the store once, running `before_ready` ahead of the `ready` event. The caller holds
/// [`OPEN_LOCK`].
fn open_store(
    data_dir: &Path,
    credential_key: [u8; 32],
    before_ready: impl FnOnce() -> Result<()>,
) -> Result<EventSender> {
    if let Some(events) = OPENED.get() {
        before_ready()?;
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
    before_ready()?;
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

/// Starts the scheduler and the sync and backfill workers. Idempotent: an account that
/// already has live workers gets no new ones, and a running scheduler is kept. Waits for a
/// [`run_once`] in progress; a [`stop_workers`] made while waiting cancels the start.
///
/// Blocking: call it off the async runtime.
pub fn start_workers() -> Result<()> {
    let stops = STOPS.load(std::sync::atomic::Ordering::SeqCst);
    let _run = lock(&WORKER_RUN_LOCK);
    let _lifecycle = lock(&LIFECYCLE_LOCK);
    if STOPS.load(std::sync::atomic::Ordering::SeqCst) != stops {
        return Ok(());
    }
    let ctx = state::ctx()?;
    // Scheduled sends, snoozes, reminders and the agent send backstop run while the daemon
    // does, whether or not a mail window is open.
    crate::ffi::organize_api::start_scheduler(Arc::clone(&ctx));
    if !crate::ffi::MahoMailStartAllAccountSync() {
        log::error!("mail sync did not start for the stored accounts");
    }
    crate::decision_sync::start(ctx);
    Ok(())
}

/// Stops every sync and backfill worker as well as the scheduler. The store stays open.
/// Does not wait for a [`run_once`] in progress.
pub fn stop_workers() {
    let _lifecycle = lock(&LIFECYCLE_LOCK);
    STOPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    state::registry().stop_all_sync();
    state::registry().stop_all_backfill();
    crate::decision_sync::stop();
    crate::ffi::organize_api::stop_scheduler_for_host();
}

/// Resolves once no delivery flush started by a sync worker is under way. [`stop_workers`]
/// does not cut such a flush off; a host about to be suspended waits here.
pub async fn sends_settled() {
    crate::sync::flushes_settled().await;
}

/// Runs one receive-only sync pass of `accounts`, returning by `deadline` apart from store
/// writes already started. It sends nothing: no outbox, calendar, pending-mutation,
/// scheduled or agent delivery.
///
/// Blocking: call it off the async runtime.
pub fn run_once(deadline: std::time::Instant, accounts: &[String]) -> Result<RunOnceReport> {
    let _run = lock(&WORKER_RUN_LOCK);
    let ctx = state::ctx()?;
    let rt = crate::runtime::runtime()
        .ok_or_else(|| MailFfiError::Internal("tokio runtime unavailable".to_string()))?;
    Ok(rt.block_on(crate::sync::run_once_receive_only(ctx, deadline, accounts)))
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
/// tries again. After [`open_idle`], the first call starts what that one left out.
///
/// Blocking (disk, SQLCipher key derivation): call it off the async runtime.
pub fn open(data_dir: &Path, credential_key: [u8; 32]) -> Result<EventSender> {
    let mut started = lock(&OPEN_LOCK);
    let start = !*started;
    let events = open_store(data_dir, credential_key, || {
        if start {
            let ctx = state::ctx()?;
            if let Err(e) = crate::ffi::agent_send_delay::resume_pending(&ctx) {
                log::error!("agent send queue recovery failed: {e}");
            }
            start_workers()?;
        }
        Ok(())
    })?;
    *started = true;
    Ok(events)
}

/// Stops every sync and backfill worker. The store stays open.
pub fn stop() {
    stop_workers();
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
/// - `auth-sign-in-failed`: `provider` is the OAuth `state`;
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
        "auth-sign-in-failed" => MailEvent::AuthSignInFailed { state: provider },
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
    category: *const c_char,
    cursor: u64,
    epoch: u64,
) {
    send(MailEvent::NewMail {
        account_id: text(account_id),
        email_id: text(email_id),
        message_id: text(message_id),
        sender: text(sender),
        subject: text(subject),
        category: text(category),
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
            category: "personal".into(),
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
        let refused = map_event(
            "auth-sign-in-failed",
            String::new(),
            "state-1".into(),
            String::new(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(refused).unwrap(),
            serde_json::json!({"kind": "authSignInFailed", "state": "state-1"})
        );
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

    #[cfg(unix)]
    #[test]
    fn restrict_store_sweeps_legacy_cache_off_startup_and_writes_marker() {
        use std::os::unix::fs::PermissionsExt;
        let data_dir = std::env::temp_dir().join(format!(
            "ferryx-mail-store-perm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let db = db_path(&data_dir);
        let mail_dir = db.parent().unwrap();
        let cache = attachment_cache_dir(&data_dir);
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&db, b"db").unwrap();
        let legacy_file = cache.join("legacy.pdf");
        std::fs::write(&legacy_file, b"pdf").unwrap();
        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&legacy_file, std::fs::Permissions::from_mode(0o644)).unwrap();

        restrict_store(&data_dir, &db);

        // Directory is restricted synchronously before returning.
        assert_eq!(
            std::fs::metadata(&cache).unwrap().permissions().mode() & 0o777,
            0o700
        );

        // Background one-time sweep restricts legacy files and writes the marker in mail/.
        let marker = mail_dir.join(ATTACHMENT_CACHE_PERM_MARKER);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(marker.exists(), "expected marker file in mail dir");
        assert!(
            !cache.join(ATTACHMENT_CACHE_PERM_MARKER).exists(),
            "marker must not live inside AttachmentCache"
        );
        assert_eq!(
            std::fs::metadata(&legacy_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_restrict_store_warm_cache() {
        let data_dir = std::env::temp_dir().join(format!(
            "ferryx-mail-store-bench-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let db = db_path(&data_dir);
        let mail_dir = db.parent().unwrap();
        let cache = attachment_cache_dir(&data_dir);
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&db, b"db").unwrap();
        for i in 0..1000 {
            std::fs::write(cache.join(format!("att_{i}.bin")), b"x").unwrap();
        }
        std::fs::write(mail_dir.join(ATTACHMENT_CACHE_PERM_MARKER), b"1").unwrap();

        let t0 = std::time::Instant::now();
        for _ in 0..50 {
            restrict_store(&data_dir, &db);
        }
        let avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / 50.0;
        println!("10WH_BENCH restrict_store_1000_cached_files_avg_ms={avg_ms:.4}");
        let _ = std::fs::remove_dir_all(&data_dir);
    }
}

#[cfg(test)]
mod worker_lifecycle_tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::*;

    struct FakeServer {
        port: u16,
        stall_sent: Arc<AtomicBool>,
        commands: Arc<Mutex<Vec<String>>>,
    }

    /// One untagged reply set for a two-folder mailbox holding messages 1 and 2 in each.
    fn reply(tag: &str, command: &str) -> String {
        let upper = command.to_uppercase();
        let mut out = String::new();
        if upper.starts_with("LIST ") {
            out.push_str("* LIST () \"/\" \"INBOX\"\r\n* LIST () \"/\" \"Sent\"\r\n");
        } else if upper.starts_with("SELECT ") {
            out.push_str(
                "* 2 EXISTS\r\n* OK [UIDVALIDITY 1234] epoch\r\n* OK [UIDNEXT 3] next\r\n",
            );
        } else if upper.starts_with("SEARCH ") {
            out.push_str("* SEARCH 1 2\r\n");
        } else if upper.starts_with("UID FETCH ") || upper.starts_with("FETCH ") {
            for uid in 1..=2 {
                out.push_str(&format!("* {uid} FETCH (UID {uid} FLAGS ()"));
                if upper.contains("ENVELOPE") {
                    out.push_str(&format!(" ENVELOPE (\"Fri, 04 Sep 2026 23:30:00 -0700\" \"Message {uid}\" ((NIL NIL \"sender\" \"example.invalid\")) NIL NIL NIL NIL NIL NIL \"<{uid}@example.invalid>\") RFC822.SIZE 100"));
                }
                out.push_str(")\r\n");
            }
        } else if upper == "LOGOUT" {
            out.push_str("* BYE done\r\n");
        }
        out.push_str(&format!("{tag} OK complete\r\n"));
        out
    }

    /// Loopback IMAP over TLS serving any number of connections. While `stall_sent` is set
    /// it never answers a SELECT of Sent.
    fn fake_server() -> FakeServer {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cert = rustls::pki_types::CertificateDer::from(
            include_bytes!("../../ferryx-mail-core/src/imap_review_fixtures/localhost.der")
                .to_vec(),
        );
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("../../ferryx-mail-core/src/imap_review_fixtures/localhost-key.der")
                .to_vec(),
        );
        let config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone()], key.into())
                .expect("server config"),
        );
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).expect("fixture root");
        ferryx_mail_core::imap_client::set_test_root_certs_for_fixture(Some(roots));

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("address").port();
        let stall_sent = Arc::new(AtomicBool::new(false));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let (stall, recorded) = (Arc::clone(&stall_sent), Arc::clone(&commands));
        std::thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let (config, stall, recorded) = (
                    Arc::clone(&config),
                    Arc::clone(&stall),
                    Arc::clone(&recorded),
                );
                std::thread::spawn(move || {
                    let connection = rustls::ServerConnection::new(config).expect("server");
                    let mut wire = BufReader::new(rustls::StreamOwned::new(connection, socket));
                    let mut line = String::new();
                    while wire.read_line(&mut line).is_ok_and(|read| read > 0) {
                        let (tag, command) =
                            line.trim_end().split_once(' ').expect("tagged command");
                        recorded.lock().unwrap().push(command.to_string());
                        let upper = command.to_uppercase();
                        let stalled = stall.load(Ordering::SeqCst)
                            && upper.starts_with("SELECT ")
                            && upper.contains("SENT");
                        if !stalled {
                            if wire
                                .get_mut()
                                .write_all(reply(tag, command).as_bytes())
                                .is_err()
                            {
                                break;
                            }
                            let _ = wire.get_mut().flush();
                        }
                        line.clear();
                    }
                });
            }
        });
        FakeServer {
            port,
            stall_sent,
            commands,
        }
    }

    struct FixtureRoots;

    impl Drop for FixtureRoots {
        fn drop(&mut self) {
            ferryx_mail_core::imap_client::set_test_root_certs_for_fixture(None);
        }
    }

    /// The seeded store with `acc1` pointed at a loopback port and no cached mail.
    fn install_store(port: u16) -> ferryx_mail_core::db::SqlitePool {
        let pool = crate::test_support::pool_with_seeded_data();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch("DELETE FROM emails;").unwrap();
            conn.execute(
                "UPDATE accounts SET imap_host = 'localhost', imap_port = ?1 WHERE id = 'acc1'",
                [port],
            )
            .unwrap();
        }
        state::set_ctx(crate::test_support::ctx_arc(pool.clone())).expect("set_ctx");
        pool
    }

    fn count(pool: &ferryx_mail_core::db::SqlitePool, sql: &str) -> i64 {
        pool.get()
            .unwrap()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    const AGENT_TABLE: &str = "CREATE TABLE IF NOT EXISTS agent_send_queue (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, request_json TEXT NOT NULL, send_at_ms INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending', result_json TEXT, last_error TEXT, created_at TEXT NOT NULL DEFAULT (datetime('now')), updated_at TEXT NOT NULL DEFAULT (datetime('now')));";

    // The only test of this binary that opens a store through the host, so both calls below
    // are the first of their kind in the process.
    #[test]
    fn open_idle_starts_nothing_and_open_then_starts_everything_once() {
        let _guard = crate::test_support::global_ctx_guard();
        stop_workers();
        let dir = std::env::temp_dir().join(format!("fx-mail-idle-{}", uuid::Uuid::new_v4()));
        let key = [9u8; 32];
        let interrupted = "SELECT COUNT(*) FROM agent_send_queue WHERE status = 'sending'";
        {
            let seeded = ferryx_mail_core::db::init_encrypted_database_pool(
                &db_path(&dir),
                &store_passphrase(&key),
            )
            .expect("seed store");
            let conn = seeded.pool.get().unwrap();
            conn.execute_batch(AGENT_TABLE).unwrap();
            conn.execute_batch(
                "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption, smtp_host, smtp_port, smtp_encryption, username, auth_type, password, created_at)
                 VALUES ('idle1', 'idle@example.com', 'Idle', '127.0.0.1', 1, 'Tls', '127.0.0.1', 1, 'Tls', 'idle@example.com', 'password', 'x', '2024-01-01T00:00:00Z');
                 INSERT INTO agent_send_queue (id, account_id, request_json, send_at_ms, status) VALUES ('a1', 'idle1', '{}', 0, 'sending');",
            )
            .unwrap();
        }

        open_idle(&dir, key).expect("open_idle");
        let pool = state::ctx().expect("ctx").pool.clone();
        assert!(!state::registry().is_sync_running("idle1"));
        assert!(!state::registry().is_backfill_running("idle1"));
        assert!(!crate::ffi::organize_api::scheduler_is_running());
        assert_eq!(
            count(&pool, interrupted),
            1,
            "open_idle must not recover agent sends"
        );

        open(&dir, key).expect("open");
        assert!(state::registry().is_sync_running("idle1"));
        assert!(state::registry().is_backfill_running("idle1"));
        assert!(crate::ffi::organize_api::scheduler_is_running());
        assert_eq!(count(&pool, interrupted), 0, "open recovers agent sends");

        let wake = state::registry().backfill_wake("idle1").expect("backfill");
        start_workers().expect("second start");
        assert!(Arc::ptr_eq(
            &wake,
            &state::registry().backfill_wake("idle1").expect("backfill")
        ));

        stop_workers();
        assert!(!state::registry().is_sync_running("idle1"));
        assert!(!state::registry().is_backfill_running("idle1"));
        assert!(!crate::ffi::organize_api::scheduler_is_running());

        start_workers().expect("restart");
        assert!(state::registry().is_sync_running("idle1"));
        assert!(crate::ffi::organize_api::scheduler_is_running());
        stop_workers();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_once_with_expired_deadline_makes_no_connection() {
        let _guard = crate::test_support::global_ctx_guard();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        install_store(listener.local_addr().unwrap().port());

        let expired = Instant::now() - Duration::from_secs(1);
        let report = run_once(expired, &["acc1".to_string()]).expect("run_once");

        assert_eq!(report.accounts[0].status, AccountRunStatus::Partial);
        assert_eq!(report.accounts[0].folders_synced, 0);
        assert_eq!(
            listener.accept().map(|_| ()).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn run_once_stops_at_a_stalled_folder_and_the_next_pass_finishes() {
        let _guard = crate::test_support::global_ctx_guard();
        let _roots = FixtureRoots;
        let server = fake_server();
        let pool = install_store(server.port);
        let accounts = ["acc1".to_string()];
        let inbox = "SELECT COUNT(*) FROM emails WHERE folder_id = 'fold1'";
        let sent = "SELECT COUNT(*) FROM emails WHERE folder_id = 'fold2'";

        server.stall_sent.store(true, Ordering::SeqCst);
        let started = Instant::now();
        let report = run_once(started + Duration::from_secs(4), &accounts).expect("run_once");
        // Well under the 15 s default socket timeout: the deadline ended the pass.
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(report.accounts[0].status, AccountRunStatus::Partial);
        assert_eq!(report.accounts[0].folders_synced, 1, "Inbox goes first");
        assert_eq!(report.accounts[0].folders_remaining, 1);
        assert_eq!(count(&pool, inbox), 2);
        assert_eq!(count(&pool, sent), 0);

        server.stall_sent.store(false, Ordering::SeqCst);
        let report = run_once(Instant::now() + Duration::from_secs(30), &accounts).expect("resume");
        assert_eq!(report.accounts[0].status, AccountRunStatus::Complete);
        assert_eq!(report.accounts[0].folders_remaining, 0);
        assert_eq!(count(&pool, inbox), 2, "nothing is inserted twice");
        assert_eq!(count(&pool, sent), 2);
    }

    #[test]
    fn run_once_leaves_every_queued_send_untouched() {
        let _guard = crate::test_support::global_ctx_guard();
        let _roots = FixtureRoots;
        let server = fake_server();
        let pool = install_store(server.port);
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(AGENT_TABLE).unwrap();
            conn.execute_batch(
                "INSERT INTO outbox (id, account_id) VALUES ('out1', 'acc1');
                 INSERT INTO send_later (id, account_id, scheduled_at) VALUES ('later1', 'acc1', '2024-01-01T00:00:00Z');
                 INSERT INTO agent_send_queue (id, account_id, request_json, send_at_ms) VALUES ('a1', 'acc1', '{}', 0);
                 INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type) VALUES ('m1', 'acc1', 99, 'INBOX', 'mark_read');",
            )
            .unwrap();
        }

        let report = run_once(
            Instant::now() + Duration::from_secs(30),
            &["acc1".to_string()],
        )
        .expect("run_once");

        assert_eq!(report.accounts[0].status, AccountRunStatus::Complete);
        for sql in [
            "SELECT COUNT(*) FROM outbox WHERE status = 'queued' AND retry_count = 0",
            "SELECT COUNT(*) FROM send_later WHERE status = 'pending'",
            "SELECT COUNT(*) FROM agent_send_queue WHERE status = 'pending'",
            "SELECT COUNT(*) FROM pending_mutations",
        ] {
            assert_eq!(count(&pool, sql), 1, "{sql}");
        }
        let commands = server.commands.lock().unwrap();
        assert!(!commands.is_empty());
        for command in commands.iter() {
            let upper = command.to_uppercase();
            for write in ["STORE", "APPEND", "MOVE", "COPY", "EXPUNGE"] {
                assert!(
                    !upper.split_whitespace().any(|word| word == write),
                    "{upper}"
                );
            }
        }
    }
}
