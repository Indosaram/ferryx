//! The daemon-owned mail backend (`ferryx-mail`): one store and one sync worker per account
//! for every client of this daemon.
//!
//! The store lives at `<data>/mail/mail.db`. Its credential key (AES-256-GCM over each stored
//! secret) lives in the OS keystore, in the browser vault's service under the fixed account
//! [`KEY_ACCOUNT`] (vault keys use UUID accounts), created on first use. Without a keystore
//! the mail backend stays closed instead of keeping the key in plain text.
//!
//! `DaemonRequest::Mail` runs one UI method through [`ferryx_mail::dispatch::dispatch`];
//! `DaemonRequest::SubscribeMail` streams [`ferryx_mail::host::MailEvent`]s. Both are served
//! over the local owner socket only: mail is this machine's owner's, never a paired peer's.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::browser::vault::keystore::{self, KeyStore};
use crate::ipc::{IpcError, IpcErrorCode};

/// The keystore account of the mail store key.
const KEY_ACCOUNT: &str = "ferryx-mail-store-key";

/// Advertised in `GetCapabilities` by a daemon that serves `Mail` and `SubscribeMail`.
pub const MAIL_CAPABILITY: &str = "mailV1";

static OPENED: OnceLock<Result<ferryx_mail::host::EventSender, IpcError>> = OnceLock::new();

/// `<data>/mail` lives under the Ferryx data directory, like worktree settings.
fn data_dir() -> Option<PathBuf> {
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
}

/// The store key from the OS keystore, created on first use. Blocking.
fn store_key(keystore: &dyn KeyStore) -> Result<[u8; 32], IpcError> {
    let unavailable = |error: keystore::KeystoreError| {
        IpcError::new(IpcErrorCode::Custom("MAIL_UNAVAILABLE".into()), format!("mail store key: {error}"))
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
    Ok(key)
}

fn open_at(dir: &Path, keystore: &dyn KeyStore) -> Result<ferryx_mail::host::EventSender, IpcError> {
    let key = store_key(keystore)?;
    ferryx_mail::host::open(dir, key).map_err(|error| {
        IpcError::new(IpcErrorCode::Custom("MAIL_UNAVAILABLE".into()), format!("mail store: {error}"))
    })
}

/// Opens the backend once per daemon (store, key, sync for every stored account) and returns
/// its event channel. A failure is remembered: the next call reports it again without retrying
/// the keystore, which may be prompting the user.
pub async fn ensure_open() -> Result<ferryx_mail::host::EventSender, IpcError> {
    if let Some(opened) = OPENED.get() {
        return opened.clone();
    }
    let opened = crate::ipc::run_blocking(|| {
        let dir = data_dir().ok_or_else(|| {
            IpcError::new(IpcErrorCode::Custom("MAIL_UNAVAILABLE".into()), "no Ferryx data directory")
        })?;
        // On Windows the DPAPI-protected key file sits beside the store.
        let keystore = keystore::platform(&dir.join("mail"));
        Ok(open_at(&dir, keystore.as_ref()))
    })
    .await
    .and_then(|opened| opened);
    OPENED.get_or_init(|| opened).clone()
}

/// Imports a Maho Mail store as this machine's mail store. Allowed only before the store has
/// ever been created here: the import never merges into or replaces live mail.
///
/// `plain_copy` is Maho's `maho_mail.db` already decrypted to plain SQLite (the CLI runs
/// `sqlcipher_export`); `legacy_key` is Maho's `.encryption_key` (32 bytes). The copy is
/// removed after the import, success or not.
pub async fn import_legacy(plain_copy: PathBuf, legacy_key: Vec<u8>) -> Result<serde_json::Value, IpcError> {
    let failed = |message: String| IpcError::new(IpcErrorCode::Custom("MAIL_IMPORT_FAILED".into()), message);
    if OPENED.get().is_some() {
        return Err(failed("the mail store is already open; import into a machine that has no Ferryx mail yet".into()));
    }
    let legacy_key: [u8; 32] = legacy_key
        .as_slice()
        .try_into()
        .map_err(|_| failed("the Maho credential key must be 32 bytes".into()))?;
    crate::ipc::run_blocking(move || {
        let dir = data_dir().ok_or_else(|| failed("no Ferryx data directory".into()))?;
        let keystore = keystore::platform(&dir.join("mail"));
        let result = store_key(keystore.as_ref()).and_then(|key| {
            ferryx_mail::legacy_import::import_legacy_store(&plain_copy, &ferryx_mail::host::db_path(&dir), &legacy_key, &key)
                .map_err(|error| failed(error.to_string()))
        });
        let _ = std::fs::remove_file(&plain_copy);
        let report = result?;
        Ok(serde_json::to_value(report).unwrap_or_default())
    })
    .await
}

/// The hub inbox's view of the mail backend: every account's new inbox mail and stored bodies.
/// Opening the store is deferred to the first call, so a hub start never prompts the keystore
/// before the owner uses mail.
pub struct HubMailSource;

fn hub_error(error: impl std::fmt::Display) -> ferryx_hub::error::HubError {
    ferryx_hub::error::HubError::message(format!("mail backend: {error}"))
}

#[async_trait::async_trait]
impl ferryx_hub::inbox_mail::MailSource for HubMailSource {
    async fn inbox_since(
        &self,
        after: Option<ferryx_hub::inbox_mail::DateTime<ferryx_hub::inbox_mail::Utc>>,
        limit: usize,
    ) -> ferryx_hub::error::Result<Vec<ferryx_hub::inbox_mail::MailMessage>> {
        ensure_open().await.map_err(|error| hub_error(error.message))?;
        let after = after.map(|at| at.to_rfc3339());
        let rows = crate::ipc::run_blocking(move || {
            let ctx = ferryx_mail::state::ctx().map_err(|error| IpcError::internal(error.to_string()))?;
            ferryx_mail::read::list_all_inboxes(&ctx, after.as_deref(), true, limit as i64, 0)
                .map_err(|error| IpcError::internal(error.to_string()))
        })
        .await
        .map_err(|error| hub_error(error.message))?;
        // A message whose Date header does not parse is not something the inbox can order.
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let received_at = ferryx_hub::inbox_mail::DateTime::parse_from_rfc3339(&row.date).ok()?.with_timezone(&ferryx_hub::inbox_mail::Utc);
                let sender = match row.from_name.filter(|name| !name.trim().is_empty()) {
                    Some(name) => format!("{name} <{}>", row.from_address),
                    None => row.from_address,
                };
                Some(ferryx_hub::inbox_mail::MailMessage {
                    account_id: row.account_id,
                    account_email: row.account_email,
                    email_id: row.id,
                    message_id: row.message_id,
                    sender,
                    subject: row.subject,
                    snippet: row.snippet,
                    received_at,
                    category: row.smart_category,
                })
            })
            .collect())
    }

    async fn body(&self, email_id: &str) -> ferryx_hub::error::Result<Option<String>> {
        ensure_open().await.map_err(|error| hub_error(error.message))?;
        let email_id = email_id.to_owned();
        crate::ipc::run_blocking(move || {
            let ctx = ferryx_mail::state::ctx().map_err(|error| IpcError::internal(error.to_string()))?;
            ferryx_mail::read::body_text(&ctx, &email_id).map_err(|error| IpcError::internal(error.to_string()))
        })
        .await
        .map_err(|error| hub_error(error.message))
    }

    async fn arrival(&self) {
        let Ok(events) = ensure_open().await else {
            // No mail store here (no keystore): nothing will ever arrive.
            return std::future::pending().await;
        };
        let mut events = events.subscribe();
        loop {
            match events.recv().await {
                Ok(ferryx_mail::host::MailEvent::NewMail { .. }) => return,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return std::future::pending().await,
            }
        }
    }
}

/// Runs one mail UI method. `args` is the method's positional argument array.
pub async fn call(method: &str, args: serde_json::Value) -> Result<serde_json::Value, IpcError> {
    ensure_open().await?;
    ferryx_mail::dispatch::dispatch(method, args).await.map_err(|error| {
        IpcError::new(IpcErrorCode::Custom(error.code().into()), error.to_string())
    })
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
            self.0.lock().unwrap().insert(account.into(), secret.to_vec());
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
}
