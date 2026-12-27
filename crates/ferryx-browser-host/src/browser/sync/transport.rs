//! The three things sync talks to: the account service ([`SyncServer`]), the vault broker that
//! seals the sync key to other devices ([`KeyBroker`]), and the OS keystore slot that keeps
//! this device's copy of the key ([`KeySlot`]).

use std::path::Path;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::browser::vault::keystore::{self, KeyStore};
use crate::browser::vault::owner_client::OwnerTransport;
use ferryx_remote_core::browser_sync::{
    PutSyncDevice, PutSyncKey, SyncChange, SyncChanges, SyncMeta, SyncWriteBatch, SyncWriteResult,
    SYNC_KEY_HEADER,
};
use ferryx_vault::browser_sync_keys::SealedSyncKey;

use super::crypto::SyncKey;
use super::SyncError;

/// The account service's sync routes.
pub trait SyncServer: Send + Sync {
    fn meta(&self) -> Result<SyncMeta, SyncError>;
    fn put_key(&self, expected_key_id: Option<&str>, key_id: &str) -> Result<SyncMeta, SyncError>;
    fn put_device(&self, device_id: &str, name: &str) -> Result<(), SyncError>;
    fn delete_device(&self, device_id: &str) -> Result<(), SyncError>;
    fn delete_all(&self) -> Result<(), SyncError>;
    fn changes(&self, since: i64, limit: usize) -> Result<SyncChanges, SyncError>;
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
        let origin = origin.trim_end_matches('/');
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        // A self-hosted account service on this machine must not be routed through a proxy.
        if reqwest::Url::parse(origin)
            .ok()
            .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
            .is_some_and(|host| host == "localhost" || host == "127.0.0.1" || host == "[::1]")
        {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|error| SyncError::Network(error.to_string()))?;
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

    fn call<T: DeserializeOwned + Send>(
        &self,
        method: reqwest::Method,
        path: &str,
        key_id: Option<&str>,
        body: Option<Value>,
    ) -> Result<Option<T>, (u16, Value, SyncError)> {
        let url = format!("{}{path}", self.origin);
        self.run(async {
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
        })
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

    fn changes(&self, since: i64, limit: usize) -> Result<SyncChanges, SyncError> {
        self.expect(
            reqwest::Method::GET,
            &format!("/api/account/v1/sync/changes?since={since}&limit={limit}"),
            None,
        )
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

/// The OS keystore slot (Keychain, DPAPI, Secret Service) for the sync key, one per account.
pub struct OsKeySlot {
    store: Box<dyn KeyStore>,
}

impl OsKeySlot {
    #[must_use]
    pub fn new(sync_dir: &Path) -> Self {
        Self {
            store: keystore::platform(sync_dir),
        }
    }

    #[must_use]
    pub fn with_store(store: Box<dyn KeyStore>) -> Self {
        Self { store }
    }

    fn slot(account_id: &str) -> String {
        format!("browser-sync-{account_id}")
    }
}

impl KeySlot for OsKeySlot {
    fn load(&self, account_id: &str) -> Result<Option<SyncKey>, SyncError> {
        let bytes = self
            .store
            .load(&Self::slot(account_id))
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
            .store(&Self::slot(account_id), key.bytes())
            .map_err(|error| SyncError::Local(error.to_string()))
    }

    fn delete(&self, account_id: &str) -> Result<(), SyncError> {
        self.store
            .delete(&Self::slot(account_id))
            .map_err(|error| SyncError::Local(error.to_string()))
    }
}
