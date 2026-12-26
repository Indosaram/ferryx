//! The daemon-owned mail backend (`ferryx-mail`): one store and one sync worker per account
//! for every client of this daemon.
//!
//! The store lives at `<data>/mail/mail.db`, a SQLCipher database. Its key (AES-256-GCM over
//! each stored secret, and through `ferryx_mail::host::store_passphrase` the whole store) lives
//! in the OS keystore, in the browser vault's service under the fixed account [`KEY_ACCOUNT`]
//! (vault keys use UUID accounts), created on first use. Without a keystore the mail backend
//! stays closed instead of keeping the key in plain text.
//!
//! `DaemonRequest::Mail` runs one UI method through [`ferryx_mail::dispatch::dispatch`];
//! `DaemonRequest::SubscribeMail` streams [`ferryx_mail::host::MailEvent`]s. Both are served
//! over the local owner socket only: mail is this machine's owner's, never a paired peer's.
//! Methods that send mail as the owner, export secret keys or change mail settings are further
//! refused to processes running inside Ferryx panes (`server.rs`, [`owner_only_reason`]); an
//! agent sends through `AgentSendEmail`, which always waits out an undo window.
//!
//! What this is not: a boundary against code that already runs as the same OS user outside a
//! pane. Such code can read the keystore entry the daemon reads and talk to the socket the GUI
//! talks to. The pane check and the store encryption narrow what a pane agent and an offline
//! copy of the disk can do; they do not make same-user shell access safe.

pub use ferryx_daemon_client::daemon::mail_service::{
    send_dedupe_key, MailStatus, MAIL_CAPABILITY,
};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

/// Wire code of a mail method refused to a process inside a Ferryx pane.
pub use ferryx_remote_gateway::mail_service::MAIL_OWNER_ONLY;

#[cfg(feature = "mail")]
mod enabled {
    use super::*;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use crate::browser::vault::keystore::{self, KeyStore};

    /// The keystore account of the mail store key.
    const KEY_ACCOUNT: &str = "ferryx-mail-store-key";

    /// Set once the backend opened; never set by a failure, so a later call retries.
    static OPENED: OnceLock<ferryx_mail::host::EventSender> = OnceLock::new();
    /// Woken when [`OPENED`] is set, so the hub's arrival watch starts without polling.
    static OPENED_SIGNAL: OnceLock<tokio::sync::Notify> = OnceLock::new();
    /// Serializes opening and the legacy import: two first callers must never each create a store
    /// key (the keystore would keep one, the open store the other) or open the store twice.
    static OPEN_GATE: OnceLock<tokio::sync::Mutex<OpenFailure>> = OnceLock::new();

    /// The last failed open, so a burst of calls does not re-prompt the keystore each time.
    #[derive(Default)]
    struct OpenFailure {
        last: Option<(IpcError, Instant)>,
        attempts: u32,
    }

    /// First retry 2 s after a failure, doubling to at most a minute.
    fn open_backoff(attempts: u32) -> Duration {
        let shift = attempts.saturating_sub(1).min(5);
        Duration::from_secs(2u64 << shift).min(Duration::from_secs(60))
    }

    fn opened_signal() -> &'static tokio::sync::Notify {
        OPENED_SIGNAL.get_or_init(tokio::sync::Notify::new)
    }

    fn open_gate() -> &'static tokio::sync::Mutex<OpenFailure> {
        OPEN_GATE.get_or_init(|| tokio::sync::Mutex::new(OpenFailure::default()))
    }

    /// `<data>/mail` lives under the Ferryx data directory, like worktree settings.
    fn data_dir() -> Option<PathBuf> {
        crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
    }

    /// Resolves `path` (an answer of the backend's `DownloadAttachment`) if and only if it is an
    /// existing regular file inside `<data>/mail/AttachmentCache`. Shared by both desktop IPC and
    /// the remote owner gateway so neither ever reads or opens arbitrary host paths.
    pub fn cached_attachment(path: &str) -> Result<PathBuf, IpcError> {
        let invalid = || {
            IpcError::new(
                IpcErrorCode::InvalidArgument,
                "not a fetched mail attachment",
            )
        };
        let dir = data_dir()
            .ok_or_else(|| IpcError::new(IpcErrorCode::IoError, "no Ferryx data directory"))?;
        let cache = ferryx_mail::host::attachment_cache_dir(&dir)
            .canonicalize()
            .map_err(|_| invalid())?;
        let file = Path::new(path).canonicalize().map_err(|_| invalid())?;
        if file.starts_with(&cache) && file.is_file() {
            Ok(file)
        } else {
            Err(invalid())
        }
    }

    /// The store key from the OS keystore, created on first use. Blocking. Callers hold
    /// [`open_gate`], so the create path never runs twice at once.
    fn store_key(keystore: &dyn KeyStore) -> Result<[u8; 32], IpcError> {
        let unavailable = |error: keystore::KeystoreError| {
            IpcError::new(
                IpcErrorCode::Custom("MAIL_UNAVAILABLE".into()),
                format!("mail store key: {error}"),
            )
        };
        if let Some(bytes) = keystore.load(KEY_ACCOUNT).map_err(unavailable)? {
            return <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| {
                IpcError::new(
                    IpcErrorCode::Custom("MAIL_CORRUPTED".into()),
                    "the OS keystore holds a malformed mail store key",
                )
            });
        }
        let mut key = [0u8; 32];
        rand::RngCore::try_fill_bytes(&mut rand::rngs::OsRng, &mut key)
            .map_err(|error| IpcError::internal(format!("mail store key generation: {error}")))?;
        keystore.store(KEY_ACCOUNT, &key).map_err(unavailable)?;
        // Read it back: the key the store is opened with must be the key the next start loads.
        match keystore.load(KEY_ACCOUNT).map_err(unavailable)? {
            Some(stored) if stored.as_slice() == key.as_slice() => Ok(key),
            _ => Err(IpcError::new(
                IpcErrorCode::Custom("MAIL_UNAVAILABLE".into()),
                "the OS keystore did not keep the new mail store key",
            )),
        }
    }

    fn open_at(
        dir: &Path,
        keystore: &dyn KeyStore,
    ) -> Result<ferryx_mail::host::EventSender, IpcError> {
        let key = store_key(keystore)?;
        ferryx_mail::host::open(dir, key).map_err(|error| {
            IpcError::new(
                IpcErrorCode::Custom("MAIL_UNAVAILABLE".into()),
                format!("mail store: {error}"),
            )
        })
    }

    /// Returns whether mail has been configured on this machine and whether it is currently open,
    /// without creating `mail.db` or touching the OS keystore.
    pub async fn status() -> MailStatus {
        if OPENED.get().is_some() {
            return MailStatus {
                configured: true,
                opened: true,
            };
        }
        let configured = ferryx_foundation::blocking::run_blocking(|| {
            Ok(data_dir().is_some_and(|dir| ferryx_mail::host::db_path(&dir).exists()))
        })
        .await
        .unwrap_or(false);
        MailStatus {
            configured,
            opened: false,
        }
    }

    /// Returns the live event sender if the mail backend is already open.
    pub fn current_events() -> Option<ferryx_mail::host::EventSender> {
        OPENED.get().cloned()
    }

    /// Opens the mail backend if `<data>/mail/mail.db` already exists on disk. Never creates a new
    /// database or touches the OS keystore on machines where Mail has never been configured.
    pub async fn open_if_configured() -> bool {
        if OPENED.get().is_some() {
            return true;
        }
        let used = ferryx_foundation::blocking::run_blocking(|| {
            Ok(data_dir().is_some_and(|dir| ferryx_mail::host::db_path(&dir).exists()))
        })
        .await
        .unwrap_or(false);
        used && ensure_open().await.is_ok()
    }

    /// Waits without polling until the mail backend opens, returning its event sender.
    pub async fn wait_until_opened() -> ferryx_mail::host::EventSender {
        loop {
            if let Some(events) = OPENED.get() {
                return events.clone();
            }
            let notified = opened_signal().notified();
            if let Some(events) = OPENED.get() {
                return events.clone();
            }
            notified.await;
        }
    }

    /// Opens the backend once per daemon (store, key, scheduler, sync for every stored account) and
    /// returns its event channel.
    ///
    /// Only a success is kept. A failure (a locked Linux keyring at boot, a keystore prompt the
    /// owner dismissed) is answered again without touching the keystore until its backoff passes
    /// ([`open_backoff`]: 2 s doubling to a minute), then the next call tries again; the error's
    /// details carry `retryAfterMs`.
    pub async fn ensure_open() -> Result<ferryx_mail::host::EventSender, IpcError> {
        if let Some(events) = OPENED.get() {
            return Ok(events.clone());
        }
        let mut failure = open_gate().lock().await;
        if let Some(events) = OPENED.get() {
            return Ok(events.clone());
        }
        if let Some((error, at)) = &failure.last {
            let wait = open_backoff(failure.attempts);
            let elapsed = at.elapsed();
            if elapsed < wait {
                let mut error = error.clone();
                error.details = Some(serde_json::json!({
                    "retryAfterMs": (wait - elapsed).as_millis() as u64,
                    "attempts": failure.attempts,
                }));
                return Err(error);
            }
        }
        let opened = ferryx_foundation::blocking::run_blocking(|| {
            let dir = data_dir().ok_or_else(|| {
                IpcError::new(
                    IpcErrorCode::Custom("MAIL_UNAVAILABLE".into()),
                    "no Ferryx data directory",
                )
            })?;
            // On Windows the DPAPI-protected key file sits beside the store.
            let keystore = keystore::platform(&dir.join("mail"));
            Ok(open_at(&dir, keystore.as_ref()))
        })
        .await
        .and_then(|opened| opened);
        match opened {
            Ok(events) => {
                let events = OPENED.get_or_init(|| events).clone();
                *failure = OpenFailure::default();
                opened_signal().notify_waiters();
                Ok(events)
            }
            Err(error) => {
                failure.attempts = failure.attempts.saturating_add(1);
                failure.last = Some((error.clone(), Instant::now()));
                tracing::warn!(attempts = failure.attempts, code = %error.code, "mail backend did not open: {}", error.message);
                Err(error)
            }
        }
    }

    /// The name the CLI gives the decrypted Maho copy, inside a private `ferryx-maho-import-*`
    /// temporary directory (`cli/mail.rs`).
    const IMPORT_COPY_NAME: &str = "plain.db";
    const IMPORT_DIR_PREFIX: &str = "ferryx-maho-import-";

    /// `plain_copy` if it is the CLI's decrypted copy: a regular file named [`IMPORT_COPY_NAME`]
    /// directly inside a real (not linked) `ferryx-maho-import-*` directory. The import deletes the
    /// copy afterwards, so any other path a client names is refused before it is read or removed.
    fn import_copy_path(plain_copy: &Path) -> Result<PathBuf, String> {
        let refuse = || {
            format!(
            "the decrypted copy must be {IMPORT_DIR_PREFIX}*/{IMPORT_COPY_NAME} in a temporary directory, not {}",
            plain_copy.display()
        )
        };
        if !plain_copy.is_absolute()
            || plain_copy.file_name().and_then(|name| name.to_str()) != Some(IMPORT_COPY_NAME)
        {
            return Err(refuse());
        }
        let parent = plain_copy.parent().ok_or_else(refuse)?;
        let prefixed = parent
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with(IMPORT_DIR_PREFIX) && name.len() > IMPORT_DIR_PREFIX.len()
            });
        if !prefixed {
            return Err(refuse());
        }
        let parent_meta = std::fs::symlink_metadata(parent).map_err(|_| refuse())?;
        let file_meta = std::fs::symlink_metadata(plain_copy).map_err(|_| refuse())?;
        if !parent_meta.is_dir() || !file_meta.file_type().is_file() {
            return Err(refuse());
        }
        Ok(plain_copy.to_path_buf())
    }

    /// Imports a Maho Mail store as this machine's mail store. Allowed only before the store has
    /// ever been created here: the import never merges into or replaces live mail.
    ///
    /// `plain_copy` is Maho's `maho_mail.db` already decrypted to plain SQLite (the CLI runs
    /// `sqlcipher_export`) and must be the CLI's `ferryx-maho-import-*/plain.db`
    /// ([`import_copy_path`]); `legacy_key` is Maho's `.encryption_key` (32 bytes). The copy is
    /// removed after the import, success or not. The imported store is plaintext until the next
    /// open encrypts it in place.
    pub async fn import_legacy(
        plain_copy: PathBuf,
        legacy_key: Vec<u8>,
    ) -> Result<serde_json::Value, IpcError> {
        let failed = |message: String| {
            IpcError::new(IpcErrorCode::Custom("MAIL_IMPORT_FAILED".into()), message)
        };
        let plain_copy = import_copy_path(&plain_copy)
            .map_err(|message| IpcError::new(IpcErrorCode::InvalidPath, message))?;
        // Held for the whole import, so no open can create the store (or the key) meanwhile.
        let _gate = open_gate().lock().await;
        if OPENED.get().is_some() {
            return Err(failed(
                "the mail store is already open; import into a machine that has no Ferryx mail yet"
                    .into(),
            ));
        }
        let legacy_key: [u8; 32] = legacy_key
            .as_slice()
            .try_into()
            .map_err(|_| failed("the Maho credential key must be 32 bytes".into()))?;
        ferryx_foundation::blocking::run_blocking(move || {
            let dir = data_dir().ok_or_else(|| failed("no Ferryx data directory".into()))?;
            let keystore = keystore::platform(&dir.join("mail"));
            let result = store_key(keystore.as_ref()).and_then(|key| {
                ferryx_mail::legacy_import::import_legacy_store(
                    &plain_copy,
                    &ferryx_mail::host::db_path(&dir),
                    &legacy_key,
                    &key,
                )
                .map_err(|error| failed(error.to_string()))
            });
            let _ = std::fs::remove_file(&plain_copy);
            let report = result?;
            Ok(serde_json::to_value(report).unwrap_or_default())
        })
        .await
    }

    /// Why `method` (with its `args`) is the owner's alone, or `None` for a method any local
    /// client may call. Sending as the owner, exporting secret keys, changing accounts, AI
    /// endpoints, rules or settings, and the legacy import are the owner's.
    pub fn owner_only_reason(method: &str, args: &serde_json::Value) -> Option<&'static str> {
        ferryx_mail::dispatch::owner_only_reason(method, args)
    }

    /// The error a pane process gets for an owner-only mail method.
    pub fn owner_only_refusal(method: &str, reason: &str, peer: String) -> IpcError {
        IpcError::new(
            IpcErrorCode::Custom(MAIL_OWNER_ONLY.into()),
            format!("{method} {reason}, which only the Ferryx app may do: {peer}"),
        )
        .with_details(serde_json::json!({ "method": method, "reason": reason }))
    }

    /// The hub inbox's view of the mail backend: every account's new inbox mail and stored bodies.
    ///
    /// The hub opens the store only once mail has been used on this machine (the store file
    /// exists), so a hub start on a machine without mail never creates a keystore entry or prompts
    /// for one. Until then it sees no mail and its arrival watch waits for the owner to open mail.
    /// Once the store exists, the hub's open is what brings sync and scheduled sends back after a
    /// daemon restart; a failed open (a keyring still locked at boot) is retried with
    /// [`ensure_open`]'s backoff.
    #[cfg(feature = "hub")]
    pub struct HubMailSource;

    /// Whether the store is open for the hub (see [`HubMailSource`]), opening an existing store.
    #[cfg(feature = "hub")]
    async fn hub_store_open() -> bool {
        open_if_configured().await
    }

    #[cfg(feature = "hub")]
    fn hub_error(error: impl std::fmt::Display) -> ferryx_hub::error::HubError {
        ferryx_hub::error::HubError::message(format!("mail backend: {error}"))
    }

    #[cfg(feature = "hub")]
    #[async_trait::async_trait]
    impl ferryx_hub::inbox_mail::MailSource for HubMailSource {
        async fn inbox_since(
            &self,
            after: ferryx_hub::inbox_mail::MailCursor,
            limit: usize,
        ) -> ferryx_hub::error::Result<Vec<ferryx_hub::inbox_mail::MailMessage>> {
            use ferryx_hub::inbox_mail::{DateTime, MailCursor, Utc};
            if !hub_store_open().await {
                return Ok(Vec::new());
            }
            // The cursor is the store's local insert order (A5): a future-dated, late or
            // same-second message can neither freeze nor slip past it.
            let (after_seq, not_before) = match after {
                MailCursor::Start => (0, None),
                MailCursor::Seq(seq) => (seq, None),
                MailCursor::LegacyDate(at) => (0, Some(at.to_rfc3339())),
            };
            let rows = ferryx_foundation::blocking::run_blocking(move || {
                let ctx = ferryx_mail::state::ctx()
                    .map_err(|error| IpcError::internal(error.to_string()))?;
                ferryx_mail::read::inbox_after_seq(
                    &ctx,
                    after_seq,
                    not_before.as_deref(),
                    limit as i64,
                )
                .map_err(|error| IpcError::internal(error.to_string()))
            })
            .await
            .map_err(|error| hub_error(error.message))?;
            let parse = |value: &str| {
                DateTime::parse_from_rfc3339(value)
                    .ok()
                    .map(|at| at.with_timezone(&Utc))
            };
            Ok(rows
                .into_iter()
                .map(|row| {
                    // Received no later than the store inserted it, so a future `Date` header is
                    // clamped; an unreadable one falls back to the insert time.
                    let inserted = parse(&row.inserted_at).unwrap_or_else(Utc::now);
                    let received_at = parse(&row.date).map_or(inserted, |at| at.min(inserted));
                    let sender = match row.from_name.filter(|name| !name.trim().is_empty()) {
                        Some(name) => format!("{name} <{}>", row.from_address),
                        None => row.from_address,
                    };
                    ferryx_hub::inbox_mail::MailMessage {
                        account_id: row.account_id,
                        account_email: row.account_email,
                        email_id: row.id,
                        message_id: row.message_id,
                        sender,
                        subject: row.subject,
                        snippet: row.snippet,
                        received_at,
                        category: row.smart_category,
                        seq: row.seq,
                    }
                })
                .collect())
        }

        async fn excluded_accounts(&self) -> ferryx_hub::error::Result<Vec<String>> {
            // Nothing was collected while the store was closed, so there is nothing to purge.
            if OPENED.get().is_none() {
                return Ok(Vec::new());
            }
            ferryx_foundation::blocking::run_blocking(|| {
                let ctx = ferryx_mail::state::ctx()
                    .map_err(|error| IpcError::internal(error.to_string()))?;
                ferryx_mail::read::ai_excluded_accounts(&ctx)
                    .map_err(|error| IpcError::internal(error.to_string()))
            })
            .await
            .map_err(|error| hub_error(error.message))
        }

        async fn body(&self, email_id: &str) -> ferryx_hub::error::Result<Option<String>> {
            if !hub_store_open().await {
                return Ok(None);
            }
            let email_id = email_id.to_owned();
            ferryx_foundation::blocking::run_blocking(move || {
                let ctx = ferryx_mail::state::ctx()
                    .map_err(|error| IpcError::internal(error.to_string()))?;
                ferryx_mail::read::body_text(&ctx, &email_id)
                    .map_err(|error| IpcError::internal(error.to_string()))
            })
            .await
            .map_err(|error| hub_error(error.message))
        }

        async fn arrival(&self) {
            let events = loop {
                if hub_store_open().await {
                    if let Some(events) = OPENED.get() {
                        break events.clone();
                    }
                }
                // Woken when the owner opens mail; the timeout retries an existing store whose
                // open failed (its backoff caps at a minute) and covers a wake that raced the check.
                let _ =
                    tokio::time::timeout(Duration::from_secs(60), opened_signal().notified()).await;
            };
            let mut events = events.subscribe();
            loop {
                match events.recv().await {
                    Ok(ferryx_mail::host::MailEvent::NewMail { .. }) => return,
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        return std::future::pending().await
                    }
                }
            }
        }
    }

    /// How long a delivered send's answer is replayed to an identical retry.
    const SENT_REPLAY_WINDOW: Duration = Duration::from_secs(10 * 60);

    /// One send that is running or recently delivered, keyed by [`send_dedupe_key`].
    enum SendSlot {
        Running(tokio::sync::watch::Receiver<Option<Result<serde_json::Value, IpcError>>>),
        Delivered(Instant, serde_json::Value),
    }

    static SENDS: OnceLock<Mutex<HashMap<[u8; 32], SendSlot>>> = OnceLock::new();

    fn sends() -> std::sync::MutexGuard<'static, HashMap<[u8; 32], SendSlot>> {
        SENDS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Runs `send` at most once per key while it runs and for [`SENT_REPLAY_WINDOW`] after it
    /// succeeded. The send runs on its own task, so a client that hangs up cannot cancel it
    /// half-way. A failed send is forgotten: retrying it sends again.
    async fn deduplicated<F>(key: [u8; 32], send: F) -> Result<serde_json::Value, IpcError>
    where
        F: std::future::Future<Output = Result<serde_json::Value, IpcError>> + Send + 'static,
    {
        enum Role {
            Run(tokio::sync::watch::Sender<Option<Result<serde_json::Value, IpcError>>>),
            Join(tokio::sync::watch::Receiver<Option<Result<serde_json::Value, IpcError>>>),
            Replay(serde_json::Value),
        }
        let role = {
            let mut slots = sends();
            slots.retain(|_, slot| !matches!(slot, SendSlot::Delivered(at, _) if at.elapsed() > SENT_REPLAY_WINDOW));
            match slots.get(&key) {
                Some(SendSlot::Running(outcome)) => Role::Join(outcome.clone()),
                Some(SendSlot::Delivered(_, value)) => Role::Replay(value.clone()),
                None => {
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    slots.insert(key, SendSlot::Running(rx));
                    Role::Run(tx)
                }
            }
        };
        match role {
            Role::Replay(value) => {
                tracing::info!("mail send retry answered from the delivered send");
                Ok(value)
            }
            Role::Join(mut outcome) => loop {
                let ready = outcome.borrow().clone();
                if let Some(result) = ready {
                    return result;
                }
                if outcome.changed().await.is_err() {
                    return Err(IpcError::new(
                    IpcErrorCode::OperationOutcomeUnknown,
                    "the identical send this retry joined ended without an answer; check Sent and the outbox before sending again",
                ));
                }
            },
            Role::Run(tx) => {
                let task = ferryx_foundation::task::spawn(async move {
                    let result = send.await;
                    {
                        let mut slots = sends();
                        match &result {
                            Ok(value) => {
                                slots.insert(
                                    key,
                                    SendSlot::Delivered(Instant::now(), value.clone()),
                                );
                            }
                            Err(_) => {
                                slots.remove(&key);
                            }
                        }
                    }
                    let _ = tx.send(Some(result.clone()));
                    result
                });
                task.await.unwrap_or_else(|error| {
                sends().remove(&key);
                Err(IpcError::new(
                    IpcErrorCode::OperationOutcomeUnknown,
                    format!("the mail send task ended unexpectedly ({error}); check Sent and the outbox before sending again"),
                ))
            })
            }
        }
    }

    /// Runs one mail UI method. `args` is the method's positional argument array. A send is
    /// deduplicated against an identical running or recently delivered send ([`send_dedupe_key`]).
    pub async fn call(
        method: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, IpcError> {
        ensure_open().await?;
        let run = |method: String, args: serde_json::Value| async move {
            ferryx_mail::dispatch::dispatch(&method, args)
                .await
                .map_err(|error| {
                    IpcError::new(IpcErrorCode::Custom(error.code().into()), error.to_string())
                })
        };
        match send_dedupe_key(method, &args) {
            Some(key) => deduplicated(key, run(method.to_owned(), args)).await,
            None => run(method.to_owned(), args).await,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::collections::HashMap;
        use std::sync::Mutex;

        #[derive(Default)]
        struct MemoryKeystore(Mutex<HashMap<String, Vec<u8>>>);

        impl KeyStore for MemoryKeystore {
            fn backend(&self) -> &'static str {
                "memory"
            }
            fn load(&self, account: &str) -> Result<Option<Vec<u8>>, keystore::KeystoreError> {
                Ok(self.0.lock().unwrap().get(account).cloned())
            }
            fn store(&self, account: &str, secret: &[u8]) -> Result<(), keystore::KeystoreError> {
                self.0
                    .lock()
                    .unwrap()
                    .insert(account.into(), secret.to_vec());
                Ok(())
            }
            fn delete(&self, account: &str) -> Result<(), keystore::KeystoreError> {
                self.0.lock().unwrap().remove(account);
                Ok(())
            }
        }

        #[test]
        fn the_store_key_is_created_once_and_then_reused() {
            let keystore = MemoryKeystore::default();
            let first = store_key(&keystore).unwrap();
            let second = store_key(&keystore).unwrap();
            assert_eq!(first, second);
            assert_ne!(first, [0u8; 32]);
        }

        #[test]
        fn a_malformed_key_is_reported_and_never_replaced() {
            let keystore = MemoryKeystore::default();
            keystore.store(KEY_ACCOUNT, b"short").unwrap();
            let error = store_key(&keystore).unwrap_err();
            assert_eq!(error.code.to_string(), "MAIL_CORRUPTED");
            assert_eq!(keystore.load(KEY_ACCOUNT).unwrap().unwrap(), b"short");
        }

        #[test]
        fn open_failures_back_off_from_two_seconds_to_a_minute() {
            assert_eq!(open_backoff(1), Duration::from_secs(2));
            assert_eq!(open_backoff(2), Duration::from_secs(4));
            assert_eq!(open_backoff(5), Duration::from_secs(32));
            assert_eq!(open_backoff(6), Duration::from_secs(60));
            assert_eq!(open_backoff(u32::MAX), Duration::from_secs(60));
        }

        #[test]
        fn the_import_only_takes_the_clis_private_copy() {
            let root = std::env::temp_dir().join(format!(
                "ferryx-mail-import-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let staging = root.join("ferryx-maho-import-abc123");
            std::fs::create_dir_all(&staging).unwrap();
            let copy = staging.join("plain.db");
            std::fs::write(&copy, b"db").unwrap();
            assert_eq!(import_copy_path(&copy).unwrap(), copy);

            let elsewhere = root.join("notes.db");
            std::fs::write(&elsewhere, b"x").unwrap();
            assert!(
                import_copy_path(&elsewhere).is_err(),
                "any other file is refused"
            );
            let wrong_dir = root.join("plain.db");
            std::fs::write(&wrong_dir, b"x").unwrap();
            assert!(
                import_copy_path(&wrong_dir).is_err(),
                "the private staging directory is required"
            );
            assert!(
                import_copy_path(Path::new("ferryx-maho-import-x/plain.db")).is_err(),
                "relative paths are refused"
            );
            assert!(import_copy_path(&staging.join("missing").join("plain.db")).is_err());
            #[cfg(unix)]
            {
                let linked = root.join("ferryx-maho-import-link");
                std::fs::create_dir_all(&linked).unwrap();
                std::os::unix::fs::symlink(&elsewhere, linked.join("plain.db")).unwrap();
                assert!(
                    import_copy_path(&linked.join("plain.db")).is_err(),
                    "a link to another file is refused"
                );
            }
            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn only_sending_methods_get_an_idempotency_key() {
            let send = serde_json::json!(["SendEmail", "{\"to\":[\"a@b\"]}"]);
            assert!(send_dedupe_key("CallBackend", &send).is_some());
            assert!(
                send_dedupe_key("CallBackend", &serde_json::json!(["AgentSendEmail", "{}"]))
                    .is_some()
            );
            assert!(send_dedupe_key("SendEmail", &serde_json::json!(["{}"])).is_some());
            assert!(
                send_dedupe_key("CallBackend", &serde_json::json!(["ListOutbox", "{}"])).is_none()
            );
            assert!(send_dedupe_key("ListEmails", &serde_json::json!(["a", "f", 50, 0])).is_none());
            assert_eq!(
                send_dedupe_key("CallBackend", &send),
                send_dedupe_key("CallBackend", &send.clone())
            );
            let other = serde_json::json!(["SendEmail", "{\"to\":[\"c@d\"]}"]);
            assert_ne!(
                send_dedupe_key("CallBackend", &send),
                send_dedupe_key("CallBackend", &other)
            );
        }

        #[tokio::test]
        async fn an_identical_retry_joins_the_running_send_and_then_replays_it() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static RUNS: AtomicUsize = AtomicUsize::new(0);
            let key = [42u8; 32];
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            let first = tokio::spawn(deduplicated(key, async move {
                RUNS.fetch_add(1, Ordering::SeqCst);
                let _ = released.await;
                Ok(serde_json::json!({"status": "sent"}))
            }));
            tokio::task::yield_now().await;
            while !matches!(sends().get(&key), Some(SendSlot::Running(_))) {
                tokio::task::yield_now().await;
            }
            let joined = tokio::spawn(deduplicated(key, async {
                RUNS.fetch_add(1, Ordering::SeqCst);
                Ok(serde_json::json!({"status": "second"}))
            }));
            tokio::task::yield_now().await;
            release.send(()).unwrap();
            assert_eq!(first.await.unwrap().unwrap()["status"], "sent");
            assert_eq!(joined.await.unwrap().unwrap()["status"], "sent");
            let replayed = deduplicated(key, async {
                RUNS.fetch_add(1, Ordering::SeqCst);
                Ok(serde_json::json!({"status": "third"}))
            })
            .await
            .unwrap();
            assert_eq!(replayed["status"], "sent");
            assert_eq!(RUNS.load(Ordering::SeqCst), 1, "the message was sent once");
        }

        #[tokio::test]
        async fn a_failed_send_is_forgotten_so_a_retry_sends_again() {
            let key = [7u8; 32];
            let failed = deduplicated(key, async { Err(IpcError::internal("smtp down")) }).await;
            assert!(failed.is_err());
            let retried = deduplicated(key, async { Ok(serde_json::json!({"status": "sent"})) })
                .await
                .unwrap();
            assert_eq!(retried["status"], "sent");
        }
    }
} // mod enabled

#[cfg(feature = "mail")]
pub use enabled::*;

/// Gateway adapter wiring `ferryx-remote-gateway`'s `/api/v1/mail/*` routes into the daemon-owned
/// mail backend without pulling `ferryx-mail` into `ferryx-remote-gateway`.
#[cfg(feature = "mail")]
pub struct DaemonMailGatewayService;

#[cfg(feature = "mail")]
impl ferryx_remote_gateway::mail_service::MailGatewayService for DaemonMailGatewayService {
    fn is_enabled(&self) -> bool {
        true
    }

    fn call<'a>(
        &'a self,
        method: &'a str,
        args: serde_json::Value,
    ) -> futures_util::future::BoxFuture<'a, Result<serde_json::Value, IpcError>> {
        Box::pin(call(method, args))
    }

    fn status(&self) -> futures_util::future::BoxFuture<'_, MailStatus> {
        Box::pin(status())
    }

    fn wait_until_opened(
        &self,
    ) -> futures_util::future::BoxFuture<'_, ferryx_remote_gateway::mail_service::MailEventSender>
    {
        Box::pin(wait_until_opened())
    }

    fn ensure_open(
        &self,
    ) -> futures_util::future::BoxFuture<
        '_,
        Result<ferryx_remote_gateway::mail_service::MailEventSender, IpcError>,
    > {
        Box::pin(ensure_open())
    }

    fn cached_attachment(&self, path: &str) -> Result<std::path::PathBuf, IpcError> {
        cached_attachment(path)
    }
}

#[cfg(not(feature = "mail"))]
mod disabled {
    use super::*;
    use std::path::PathBuf;

    pub const MAIL_FEATURE_NOT_COMPILED: &str = "MAIL_FEATURE_NOT_COMPILED";

    fn not_compiled() -> IpcError {
        IpcError::new(
            IpcErrorCode::Custom(MAIL_FEATURE_NOT_COMPILED.into()),
            "mail is not compiled in this build",
        )
    }

    pub fn cached_attachment(_path: &str) -> Result<PathBuf, IpcError> {
        Err(not_compiled())
    }

    pub async fn status() -> MailStatus {
        MailStatus {
            configured: false,
            opened: false,
        }
    }

    pub fn current_events() -> Option<tokio::sync::broadcast::Sender<ferryx_mail_proto::MailEvent>>
    {
        None
    }

    pub async fn open_if_configured() -> bool {
        false
    }

    pub async fn wait_until_opened() -> tokio::sync::broadcast::Sender<ferryx_mail_proto::MailEvent>
    {
        std::future::pending().await
    }

    pub async fn ensure_open(
    ) -> Result<tokio::sync::broadcast::Sender<ferryx_mail_proto::MailEvent>, IpcError> {
        Err(not_compiled())
    }

    pub async fn import_legacy(
        _plain_copy: PathBuf,
        _legacy_key: Vec<u8>,
    ) -> Result<serde_json::Value, IpcError> {
        Err(not_compiled())
    }

    pub fn owner_only_reason(_method: &str, _args: &serde_json::Value) -> Option<&'static str> {
        None
    }

    pub fn owner_only_refusal(method: &str, reason: &str, peer: String) -> IpcError {
        IpcError::new(
            IpcErrorCode::Custom(MAIL_OWNER_ONLY.into()),
            format!("{method} {reason}, which only the Ferryx app may do: {peer}"),
        )
        .with_details(serde_json::json!({ "method": method, "reason": reason }))
    }

    pub async fn call(
        _method: &str,
        _args: serde_json::Value,
    ) -> Result<serde_json::Value, IpcError> {
        Err(not_compiled())
    }
}

#[cfg(not(feature = "mail"))]
pub use disabled::*;
