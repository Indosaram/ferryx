//! The three things sync talks to: the account service ([`SyncServer`]), the vault broker that
//! seals the sync key to other devices ([`KeyBroker`]), and the OS keystore slot that keeps
//! this device's copy of the key ([`KeySlot`]).

use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::browser::vault::keystore::{self, KeyStore};
use crate::browser::vault::owner_client::{wire_error, OwnerTransport};
use crate::browser::vault::store::VaultError;
use ferryx_remote_core::browser_sync::{
    PutSyncDevice, PutSyncKey, SyncChange, SyncChanges, SyncDeleteCollectionResult, SyncMeta,
    SyncWriteBatch, SyncWriteResult, SYNC_KEY_HEADER,
};
use ferryx_vault::browser_sync_keys::SealedSyncKey;

use super::crypto::SyncKey;
use super::SyncError;

/// The account service's sync routes.
pub trait SyncServer: Send + Sync + 'static {
    fn meta(&self) -> Result<SyncMeta, SyncError>;
    fn put_key(&self, expected_key_id: Option<&str>, key_id: &str) -> Result<SyncMeta, SyncError>;
    fn put_device(&self, device_id: &str, name: &str) -> Result<(), SyncError>;
    fn delete_device(&self, device_id: &str) -> Result<(), SyncError>;
    fn delete_all(&self) -> Result<(), SyncError>;
    /// Deletes every record in one collection (`DELETE /api/account/v1/sync/collections/{name}`).
    fn delete_collection(
        &self,
        _key_id: &str,
        _collection: &str,
    ) -> Result<SyncDeleteCollectionResult, SyncError> {
        Err(SyncError::Server {
            status: 501,
            code: "SYNC_UNSUPPORTED".into(),
            message: "collection delete is not supported by this server".into(),
        })
    }
    fn changes(&self, since: i64, limit: usize) -> Result<SyncChanges, SyncError>;
    /// Like [`Self::changes`], optionally long-polling on the server for up to `wait_ms` ms.
    fn changes_wait(
        &self,
        since: i64,
        limit: usize,
        _wait_ms: Option<u64>,
    ) -> Result<SyncChanges, SyncError> {
        self.changes(since, limit)
    }
    /// Cancellable async long-poll for changes beyond `since` (up to `wait_ms` ms).
    ///
    /// Dropping the returned future cancels an in-flight HTTP long-poll immediately so local edits
    /// (300 ms debounce), pause (old app attach), or daemon handover never wait for the park to
    /// time out.
    fn changes_wait_async(
        self: Arc<Self>,
        since: i64,
        limit: usize,
        wait_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<SyncChanges, SyncError>> + Send>> {
        Box::pin(async move {
            ferryx_foundation::task::spawn_blocking(move || {
                self.changes_wait(since, limit, Some(wait_ms))
            })
            .await
            .map_err(SyncError::local)?
        })
    }
    fn record(&self, collection: &str, id: &str) -> Result<Option<SyncChange>, SyncError>;
    /// Writes a batch; a stale `expectedVersion` answers [`SyncError::Conflict`] with the
    /// server's current versions.
    fn write(&self, key_id: &str, batch: &SyncWriteBatch) -> Result<SyncWriteResult, WriteFailure>;
}

/// Why a write failed: a conflict carries the server's current version per record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteFailure {
    Conflict(Vec<(String, String, i64)>),
    Other(SyncError),
}

impl From<SyncError> for WriteFailure {
    fn from(error: SyncError) -> Self {
        Self::Other(error)
    }
}

/// The vault broker: this device's vault id and the sealing of the sync key to other approved
/// vault devices.
pub trait KeyBroker: Send + Sync {
    fn device_id(&self) -> Result<String, SyncError>;
    fn seal(&self, account_id: &str, key: &SyncKey) -> Result<Vec<SealedSyncKey>, SyncError>;
    fn unseal(&self, account_id: &str, sealed: &SealedSyncKey) -> Result<SyncKey, SyncError>;
}

/// Where this device keeps its copy of the sync key.
pub trait KeySlot: Send + Sync {
    fn load(&self, account_id: &str) -> Result<Option<SyncKey>, SyncError>;
    fn store(&self, account_id: &str, key: &SyncKey) -> Result<(), SyncError>;
    fn delete(&self, account_id: &str) -> Result<(), SyncError>;
}

/// The account service over HTTPS, authenticated with the account session bearer.
pub struct HttpSyncServer {
    origin: String,
    bearer: String,
    client: reqwest::Client,
}

impl HttpSyncServer {
    /// # Errors
    /// [`SyncError::Network`] when the HTTP client cannot be built.
    pub fn new(origin: &str, bearer: &str) -> Result<Self, SyncError> {
        static SHARED_CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
            std::sync::OnceLock::new();
        static LOOPBACK_CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
            std::sync::OnceLock::new();

        let origin = origin.trim_end_matches('/');
        // A self-hosted account service on this machine must not be routed through a proxy.
        let is_loopback = reqwest::Url::parse(origin)
            .ok()
            .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
            .is_some_and(|host| host == "localhost" || host == "127.0.0.1" || host == "[::1]");
        let client_slot = if is_loopback {
            &LOOPBACK_CLIENT
        } else {
            &SHARED_CLIENT
        };
        let client = client_slot
            .get_or_init(|| {
                let mut builder = reqwest::Client::builder()
                    // Exceeds the 25 s server long-poll park (`MAX_LONG_POLL_MS`) with comfortable headroom.
                    .timeout(Duration::from_secs(40))
                    .redirect(reqwest::redirect::Policy::none());
                if is_loopback {
                    builder = builder.no_proxy();
                }
                builder.build().map_err(|error| error.to_string())
            })
            .as_ref()
            .cloned()
            .map_err(|error| SyncError::Network(error.clone()))?;
        Ok(Self {
            origin: origin.to_string(),
            bearer: bearer.to_string(),
            client,
        })
    }

    /// From the account session this machine signed in with.
    ///
    /// # Errors
    /// [`SyncError::NotSignedIn`] without a stored session.
    pub fn from_account_session() -> Result<(Self, String), SyncError> {
        let session = ferryx_remote_core::enroll_client::load_account_session()
            .ok_or(SyncError::NotSignedIn)?;
        Ok((
            Self::new(&session.account_origin, &session.session_token)?,
            session.account_origin,
        ))
    }

    fn run<T: Send>(&self, future: impl std::future::Future<Output = T> + Send) -> T {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle.block_on(future),
            Err(_) => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime builds")
                .block_on(future),
        }
    }

    async fn call_async<T: DeserializeOwned + Send>(
        &self,
        method: reqwest::Method,
        path: &str,
        key_id: Option<&str>,
        body: Option<Value>,
    ) -> Result<Option<T>, (u16, Value, SyncError)> {
        let url = format!("{}{path}", self.origin);
        let mut request = self.client.request(method, url).bearer_auth(&self.bearer);
        if let Some(key_id) = key_id {
            request = request.header(SYNC_KEY_HEADER, key_id);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| (0, Value::Null, SyncError::Network(error.to_string())))?;
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|error| (status, Value::Null, SyncError::Network(error.to_string())))?;
        if (200..300).contains(&status) {
            if status == 204 || text.trim().is_empty() {
                return Ok(None);
            }
            return serde_json::from_str(&text).map(Some).map_err(|error| {
                (
                    status,
                    Value::Null,
                    SyncError::Server {
                        status,
                        code: "SYNC_BAD_RESPONSE".into(),
                        message: error.to_string(),
                    },
                )
            });
        }
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        Err((status, body.clone(), server_error(status, &body)))
    }

    fn call<T: DeserializeOwned + Send>(
        &self,
        method: reqwest::Method,
        path: &str,
        key_id: Option<&str>,
        body: Option<Value>,
    ) -> Result<Option<T>, (u16, Value, SyncError)> {
        self.run(self.call_async(method, path, key_id, body))
    }

    fn expect<T: DeserializeOwned + Send>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<T, SyncError> {
        match self.call(method, path, None, body) {
            Ok(Some(value)) => Ok(value),
            Ok(None) => Err(SyncError::Server {
                status: 204,
                code: "SYNC_BAD_RESPONSE".into(),
                message: "empty response".into(),
            }),
            Err((_, _, error)) => Err(error),
        }
    }
}

/// Maps the service's structured `{code, message}` body to a [`SyncError`].
fn server_error(status: u16, body: &Value) -> SyncError {
    let code = body
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("SYNC_SERVER_ERROR")
        .to_string();
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    match (status, code.as_str()) {
        (401, _) => SyncError::NotSignedIn,
        (_, "SYNC_KEY_MISMATCH" | "SYNC_KEY_UNSET") => SyncError::KeyChanged,
        (_, "SYNC_QUOTA_EXCEEDED") => SyncError::QuotaExceeded,
        (_, "SYNC_CONFLICT") => SyncError::Conflict,
        _ => SyncError::Server {
            status,
            code,
            message,
        },
    }
}

impl SyncServer for HttpSyncServer {
    fn meta(&self) -> Result<SyncMeta, SyncError> {
        self.expect(reqwest::Method::GET, "/api/account/v1/sync/meta", None)
    }

    fn put_key(&self, expected_key_id: Option<&str>, key_id: &str) -> Result<SyncMeta, SyncError> {
        let body = serde_json::to_value(PutSyncKey {
            expected_key_id: expected_key_id.map(str::to_string),
            key_id: key_id.to_string(),
        })
        .map_err(SyncError::local)?;
        match self.call(
            reqwest::Method::PUT,
            "/api/account/v1/sync/key",
            None,
            Some(body),
        ) {
            Ok(Some(meta)) => Ok(meta),
            Ok(None) => Err(SyncError::Server {
                status: 204,
                code: "SYNC_BAD_RESPONSE".into(),
                message: "empty response".into(),
            }),
            Err((409, body, _))
                if body.get("code").and_then(Value::as_str) == Some("SYNC_KEY_CONFLICT") =>
            {
                Err(SyncError::KeyChanged)
            }
            Err((_, _, error)) => Err(error),
        }
    }

    fn put_device(&self, device_id: &str, name: &str) -> Result<(), SyncError> {
        let body = serde_json::to_value(PutSyncDevice {
            name: name.to_string(),
        })
        .map_err(SyncError::local)?;
        self.expect::<Value>(
            reqwest::Method::PUT,
            &format!("/api/account/v1/sync/devices/{device_id}"),
            Some(body),
        )
        .map(|_| ())
    }

    fn delete_device(&self, device_id: &str) -> Result<(), SyncError> {
        match self.call::<Value>(
            reqwest::Method::DELETE,
            &format!("/api/account/v1/sync/devices/{device_id}"),
            None,
            None,
        ) {
            Ok(_) | Err((404, _, _)) => Ok(()),
            Err((_, _, error)) => Err(error),
        }
    }

    fn delete_all(&self) -> Result<(), SyncError> {
        self.call::<Value>(reqwest::Method::DELETE, "/api/account/v1/sync", None, None)
            .map(|_| ())
            .map_err(|(_, _, error)| error)
    }

    fn delete_collection(
        &self,
        key_id: &str,
        collection: &str,
    ) -> Result<SyncDeleteCollectionResult, SyncError> {
        match self.call(
            reqwest::Method::DELETE,
            &format!("/api/account/v1/sync/collections/{collection}"),
            Some(key_id),
            None,
        ) {
            Ok(Some(result)) => Ok(result),
            Ok(None) => Err(SyncError::Server {
                status: 204,
                code: "SYNC_BAD_RESPONSE".into(),
                message: "empty response".into(),
            }),
            Err((_, _, error)) => Err(error),
        }
    }

    fn changes(&self, since: i64, limit: usize) -> Result<SyncChanges, SyncError> {
        self.changes_wait(since, limit, None)
    }

    fn changes_wait(
        &self,
        since: i64,
        limit: usize,
        wait_ms: Option<u64>,
    ) -> Result<SyncChanges, SyncError> {
        let path = match wait_ms.filter(|ms| *ms > 0) {
            Some(ms) => {
                format!("/api/account/v1/sync/changes?since={since}&limit={limit}&waitMs={ms}")
            }
            None => format!("/api/account/v1/sync/changes?since={since}&limit={limit}"),
        };
        self.expect(reqwest::Method::GET, &path, None)
    }

    fn changes_wait_async(
        self: Arc<Self>,
        since: i64,
        limit: usize,
        wait_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<SyncChanges, SyncError>> + Send>> {
        Box::pin(async move {
            let path = if wait_ms > 0 {
                format!("/api/account/v1/sync/changes?since={since}&limit={limit}&waitMs={wait_ms}")
            } else {
                format!("/api/account/v1/sync/changes?since={since}&limit={limit}")
            };
            match self
                .call_async(reqwest::Method::GET, &path, None, None)
                .await
            {
                Ok(Some(value)) => Ok(value),
                Ok(None) => Err(SyncError::Server {
                    status: 204,
                    code: "SYNC_BAD_RESPONSE".into(),
                    message: "empty response".into(),
                }),
                Err((_, _, error)) => Err(error),
            }
        })
    }

    fn record(&self, collection: &str, id: &str) -> Result<Option<SyncChange>, SyncError> {
        match self.call(
            reqwest::Method::GET,
            &format!("/api/account/v1/sync/records/{collection}/{id}"),
            None,
            None,
        ) {
            Ok(value) => Ok(value),
            Err((404, _, _)) => Ok(None),
            Err((_, _, error)) => Err(error),
        }
    }

    fn write(&self, key_id: &str, batch: &SyncWriteBatch) -> Result<SyncWriteResult, WriteFailure> {
        let body = serde_json::to_value(batch).map_err(SyncError::local)?;
        match self.call(
            reqwest::Method::POST,
            "/api/account/v1/sync/records",
            Some(key_id),
            Some(body),
        ) {
            Ok(Some(result)) => Ok(result),
            Ok(None) => Err(WriteFailure::Other(SyncError::Server {
                status: 204,
                code: "SYNC_BAD_RESPONSE".into(),
                message: "empty response".into(),
            })),
            Err((409, body, _))
                if body.get("code").and_then(Value::as_str) == Some("SYNC_CONFLICT") =>
            {
                Err(WriteFailure::Conflict(conflicts(&body)))
            }
            Err((_, _, error)) => Err(WriteFailure::Other(error)),
        }
    }
}

fn conflicts(body: &Value) -> Vec<(String, String, i64)> {
    body.pointer("/details/conflicts")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    Some((
                        row.get("collection")?.as_str()?.to_string(),
                        row.get("id")?.as_str()?.to_string(),
                        row.get("currentVersion")?.as_i64()?,
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The running daemon's vault broker, reached over the owner surface.
pub struct VaultKeyBroker<T: OwnerTransport> {
    owner: T,
}

impl<T: OwnerTransport> VaultKeyBroker<T> {
    pub fn new(owner: T) -> Self {
        Self { owner }
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, SyncError> {
        self.owner
            .call(method, params)
            .map_err(|error| SyncError::Vault(error.to_string()))
    }
}

impl<T: OwnerTransport> KeyBroker for VaultKeyBroker<T> {
    fn device_id(&self) -> Result<String, SyncError> {
        let status = self.call("status", json!({}))?;
        status
            .get("device_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| SyncError::Vault("the vault did not report a device id".into()))
    }

    fn seal(&self, account_id: &str, key: &SyncKey) -> Result<Vec<SealedSyncKey>, SyncError> {
        let reply = self.call(
            "browser_sync.seal_key",
            json!({ "accountId": account_id, "keyId": key.key_id(), "keyB64": BASE64.encode(key.bytes()) }),
        )?;
        serde_json::from_value(reply.get("sealed").cloned().unwrap_or(Value::Null))
            .map_err(|error| SyncError::Vault(format!("unexpected seal reply: {error}")))
    }

    fn unseal(&self, account_id: &str, sealed: &SealedSyncKey) -> Result<SyncKey, SyncError> {
        let reply = self.call(
            "browser_sync.unseal_key",
            json!({ "accountId": account_id, "sealed": sealed }),
        )?;
        let raw = reply
            .get("keyB64")
            .and_then(Value::as_str)
            .and_then(|text| BASE64.decode(text).ok())
            .ok_or_else(|| SyncError::Vault("unexpected unseal reply".into()))?;
        SyncKey::from_slice(&zeroize::Zeroizing::new(raw))
            .map_err(|_| SyncError::Vault("unexpected unseal reply".into()))
    }
}

/// Direct in-process [`OwnerTransport`] backed by the daemon's own [`ferryx_vault::VaultBrokerSlot`],
/// avoiding UDS loopback calls from inside the daemon process.
pub struct InProcessVaultOwner {
    vault: Arc<ferryx_vault::VaultBrokerSlot>,
    runtime: tokio::runtime::Handle,
}

impl InProcessVaultOwner {
    #[must_use]
    pub fn new(vault: Arc<ferryx_vault::VaultBrokerSlot>, runtime: tokio::runtime::Handle) -> Self {
        Self { vault, runtime }
    }
}

impl OwnerTransport for InProcessVaultOwner {
    fn call(&self, method: &str, params: Value) -> Result<Value, VaultError> {
        let vault = Arc::clone(&self.vault);
        let op = json!({ "method": method, "params": params });
        let id = uuid::Uuid::new_v4().to_string();
        match self.runtime.block_on(vault.owner(id, op)) {
            Ok(value) => Ok(value),
            Err(error) => {
                let (message, code, _) = error.to_daemon_error();
                Err(wire_error(
                    code.as_deref().unwrap_or("BROKER_ERROR"),
                    message,
                ))
            }
        }
    }
}

/// The OS keystore slot (Keychain, DPAPI, Secret Service) for the sync key, one per account.
///
/// When `FERRYX_DATA_DIR` is explicitly overridden (isolated dev/QA daemons), the slot is scoped
/// by a stable hash of `sync_dir` so separate isolated data directories never collide with each
/// other or with the user's production OS keystore entry. Production runs without
/// `FERRYX_DATA_DIR` keep the canonical `"browser-sync-{account_id}"` slot unchanged.
pub struct OsKeySlot {
    store: Box<dyn KeyStore>,
    scope_suffix: Option<String>,
}

impl OsKeySlot {
    #[must_use]
    pub fn new(sync_dir: &Path) -> Self {
        let scope_suffix = std::env::var_os("FERRYX_DATA_DIR")
            .filter(|v| !v.is_empty())
            .map(|_| sync_dir_scope_suffix(sync_dir));
        Self {
            store: keystore::platform(sync_dir),
            scope_suffix,
        }
    }

    #[must_use]
    pub fn with_store(store: Box<dyn KeyStore>) -> Self {
        Self {
            store,
            scope_suffix: None,
        }
    }

    fn slot(&self, account_id: &str) -> String {
        format_slot_name(account_id, self.scope_suffix.as_deref())
    }
}

fn format_slot_name(account_id: &str, scope_suffix: Option<&str>) -> String {
    match scope_suffix {
        Some(suffix) => format!("browser-sync-{account_id}-{suffix}"),
        None => format!("browser-sync-{account_id}"),
    }
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut suffix: Vec<OsString> = Vec::new();
    let mut current = path;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(mut canonical) = std::fs::canonicalize(parent) {
            for part in suffix.into_iter().rev() {
                canonical.push(part);
            }
            return canonical;
        }
        current = parent;
    }
    path.to_path_buf()
}

fn sync_dir_scope_suffix(sync_dir: &Path) -> String {
    let canonical = canonicalize_best_effort(sync_dir);
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl KeySlot for OsKeySlot {
    fn load(&self, account_id: &str) -> Result<Option<SyncKey>, SyncError> {
        let bytes = self
            .store
            .load(&self.slot(account_id))
            .map_err(|error| SyncError::Local(error.to_string()))?;
        bytes
            .map(|bytes| {
                SyncKey::from_slice(&zeroize::Zeroizing::new(bytes))
                    .map_err(|_| SyncError::Local("the stored sync key is malformed".into()))
            })
            .transpose()
    }

    fn store(&self, account_id: &str, key: &SyncKey) -> Result<(), SyncError> {
        self.store
            .store(&self.slot(account_id), key.bytes())
            .map_err(|error| SyncError::Local(error.to_string()))
    }

    fn delete(&self, account_id: &str) -> Result<(), SyncError> {
        self.store
            .delete(&self.slot(account_id))
            .map_err(|error| SyncError::Local(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_without_scope_keeps_canonical_account_name() {
        assert_eq!(format_slot_name("acct-42", None), "browser-sync-acct-42");
    }

    #[test]
    fn scoped_slot_isolates_distinct_sync_dirs_and_is_stable_across_dir_creation() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir_a = root.path().join("machine-a").join("browser").join("sync");
        let dir_b = root.path().join("machine-b").join("browser").join("sync");

        let before_create = sync_dir_scope_suffix(&dir_a);
        std::fs::create_dir_all(&dir_a).expect("create dir_a");
        let after_create = sync_dir_scope_suffix(&dir_a);
        assert_eq!(before_create, after_create);

        let suffix_b = sync_dir_scope_suffix(&dir_b);
        assert_ne!(before_create, suffix_b);
        assert_ne!(
            format_slot_name("acct-1", Some(&before_create)),
            format_slot_name("acct-1", Some(&suffix_b))
        );
    }
}
