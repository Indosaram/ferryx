//! The calls of both apps. The Tauri commands of `mobile/src-tauri/src/upgrade_store.rs` use the
//! ones for the web app, `native-app/modules/ferryx-migration` the others through UniFFI.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::document::Change;
use super::keys::{self, Databases, KeyRule};
use super::{
    hex, AttachKeyState, Opened, PageCopy, PhoneKey, PinReport, StoreError, TakeOverChoice,
    TakeOverPlan, UpgradeStore, WebState,
};
use crate::attach_bridge::{self, BridgeError, NativeDirectProbeRequest, ProvenRoute};
use crate::car_bridge::credentials::CarStore;
use crate::mail::keystore::app_platform;
use crate::platform;
use crate::runtime::{run, run_blocking};

/// One stored value. A change without a value removes the key.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct StoreEntry {
    pub key: String,
    #[serde(default)]
    pub value: Option<String>,
}

// The value may be a token or a draft.
redacted_debug!(StoreEntry {
    show: [key],
    hide: [value]
});

/// All listed values of the page's storage, with its mark.
#[derive(Debug, Clone, Deserialize, uniffi::Record)]
pub struct WebSnapshot {
    /// The handover id of the page's mark.
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub edit: u64,
    pub entries: Vec<StoreEntry>,
    /// The starts of the keys in databases that could not be read.
    #[serde(default)]
    pub unread: Vec<String>,
}

/// What a page has to write before it may start.
#[derive(Debug, Clone, Serialize)]
pub struct WebHandover {
    pub id: String,
    pub edit: u64,
    pub entries: Vec<StoreEntry>,
}

/// The SHA-256 of one value, to compare two installs without showing the value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
pub struct StoreDigest {
    pub key: String,
    pub sha256: String,
}

/// The one store of the process, opened by the first call that can.
fn with_store<T>(
    work: impl FnOnce(&UpgradeStore) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    static STORE: OnceLock<UpgradeStore> = OnceLock::new();
    if let Some(store) = STORE.get() {
        return work(store);
    }
    let phone_key = || {
        Ok(PhoneKey {
            attach_dir: attach_dir().map_err(|_| StoreError::KeyUnavailable)?,
            car: CarStore::phone().map_err(|_| StoreError::KeyUnavailable)?,
        })
    };
    let store = UpgradeStore::new(app_platform()?, Box::new(phone_key))?;
    work(STORE.get_or_init(|| store))
}

fn values(entries: Vec<StoreEntry>) -> BTreeMap<String, String> {
    entries
        .into_iter()
        .filter_map(|entry| Some((entry.key, entry.value?)))
        .collect()
}

fn entries(values: BTreeMap<String, String>) -> Vec<StoreEntry> {
    values
        .into_iter()
        .map(|(key, value)| StoreEntry {
            key,
            value: Some(value),
        })
        .collect()
}

pub(super) fn page(snapshot: WebSnapshot) -> PageCopy {
    PageCopy {
        id: snapshot.id.and_then(|id| Uuid::parse_str(&id).ok()),
        edit: snapshot.edit,
        entries: values(snapshot.entries),
        unread: Databases::named(&snapshot.unread),
    }
}

fn mark_id(id: &str) -> Result<Uuid, StoreError> {
    Uuid::parse_str(id).map_err(|_| StoreError::InvalidRequest)
}

/// Which keys of the web storage take part.
#[uniffi::export]
pub fn upgrade_store_rules() -> Vec<KeyRule> {
    keys::rules().to_vec()
}

/// What the page finds when it starts, as JSON: the keys that take part, and whose the data was.
pub(super) fn page_start(state: WebState) -> String {
    #[derive(Serialize)]
    struct PageStart {
        rules: Vec<KeyRule>,
        #[serde(flatten)]
        state: WebState,
    }
    let start = PageStart {
        rules: upgrade_store_rules(),
        state,
    };
    serde_json::to_string(&start).expect("names, numbers and ids")
}

/// The script with [`page_start`] that the shell runs before the first one of the page.
pub fn page_script() -> String {
    let state = app_platform().map_or_else(
        |error| {
            eprintln!("the upgrade store cannot be reached: {error}");
            WebState::unknown()
        },
        |platform| WebState::before_page(platform.as_ref()),
    );
    format!("window.__FERRYX_UPGRADE__ = {};", page_start(state))
}

/// What a page asks, one variant for each command. The exporter's tests send the same requests.
#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "camelCase")]
pub enum WebRequest {
    /// Whose the data is, and whether the page's session was ended elsewhere.
    State {
        token: Option<String>,
    },
    /// A copy of the whole page. Answers the theme backgrounds to send first.
    Export {
        snapshot: WebSnapshot,
        replace: bool,
    },
    StageBlob {
        key: String,
        value: String,
        data: String,
    },
    EndSession {
        token: String,
    },
    /// See [`UpgradeStore::begin_web`].
    Begin {
        snapshot: WebSnapshot,
    },
    Commit {
        id: String,
        #[serde(rename = "notWritten")]
        not_written: Vec<String>,
    },
    /// The values of databases the page could not write at its hand over.
    RestoreEntries,
    Restored {
        databases: Vec<String>,
    },
    OlderData {
        entries: Vec<StoreEntry>,
    },
    Blob {
        key: String,
    },
    Settle {
        settled: bool,
        id: String,
        edit: u64,
    },
}

pub(super) fn answer(
    store: &UpgradeStore,
    request: WebRequest,
) -> Result<serde_json::Value, StoreError> {
    use serde_json::json;
    Ok(match request {
        WebRequest::State { token } => {
            // Again after the shell did: a page can also start anew in the same process.
            if let Err(error) = store.mark_pending() {
                eprintln!("the upgrade store could not be marked: {error}");
            }
            let state: WebState = store.web_state(token.as_deref())?;
            json!(state)
        }
        WebRequest::Export { snapshot, replace } => {
            json!(store.export_web(page(snapshot), replace)?)
        }
        WebRequest::StageBlob { key, value, data } => {
            let bytes = BASE64
                .decode(data)
                .map_err(|_| StoreError::InvalidRequest)?;
            json!(store.stage_blob(key, value, &bytes)?)
        }
        WebRequest::EndSession { token } => json!(store.end_session(&token)?),
        WebRequest::Begin { snapshot } => {
            let handover = store.begin_web(page(snapshot))?;
            json!(WebHandover {
                id: handover.id.to_string(),
                edit: handover.edit,
                entries: entries(handover.entries),
            })
        }
        WebRequest::Commit { id, not_written } => {
            json!(store.commit_web(mark_id(&id)?, Databases::named(&not_written))?)
        }
        WebRequest::RestoreEntries => json!(entries(store.restore_entries()?)),
        WebRequest::Restored { databases } => {
            json!(store.restored(Databases::named(&databases))?)
        }
        WebRequest::OlderData { entries: page } => {
            json!(entries(store.older_data(values(page))?))
        }
        WebRequest::Blob { key } => json!(store.blob(&key)?.map(|bytes| BASE64.encode(bytes))),
        WebRequest::Settle { settled, id, edit } => {
            json!(store.settle_web(settled, mark_id(&id)?, edit)?)
        }
    })
}

/// A request of the page in the Tauri app.
pub async fn web_request(request: WebRequest) -> Result<serde_json::Value, StoreError> {
    run_blocking(move || with_store(|store| answer(store, request))).await
}

/// The bytes of a stored theme background.
#[uniffi::export]
pub async fn upgrade_store_blob(key: String) -> Result<Option<Vec<u8>>, StoreError> {
    run_blocking(move || with_store(|store| store.blob(&key))).await
}

/// The hash of every stored value, for the upgrade checks on a device.
#[uniffi::export]
pub async fn upgrade_store_digests() -> Result<Vec<StoreDigest>, StoreError> {
    use sha2::{Digest, Sha256};
    run_blocking(|| {
        Ok(with_store(UpgradeStore::entries)?
            .into_iter()
            .map(|(key, value)| StoreDigest {
                key,
                sha256: hex(&Sha256::digest(value.as_bytes())),
            })
            .collect())
    })
    .await
}

/// The start of the React Native app, before anything reads a value.
#[uniffi::export]
pub async fn upgrade_store_open() -> Result<Opened, StoreError> {
    run_blocking(|| with_store(UpgradeStore::open_native)).await
}

/// See [`UpgradeStore::plan_take_over`].
#[uniffi::export]
pub async fn upgrade_store_plan_take_over(
    snapshot: Option<WebSnapshot>,
) -> Result<TakeOverPlan, StoreError> {
    let page = snapshot.map(page);
    run_blocking(move || with_store(|store| store.plan_take_over(page.as_ref()))).await
}

/// A theme background of the old storage, in base64 as its page sends it.
#[uniffi::export]
pub async fn upgrade_store_stage_blob(
    key: String,
    value: String,
    data: String,
) -> Result<(), StoreError> {
    web_request(WebRequest::StageBlob { key, value, data })
        .await
        .map(drop)
}

/// See [`UpgradeStore::take_over`].
#[uniffi::export]
pub async fn upgrade_store_take_over(
    snapshot: Option<WebSnapshot>,
    choice: TakeOverChoice,
) -> Result<(), StoreError> {
    let page = snapshot.map(page);
    run_blocking(move || with_store(|store| store.take_over(page.as_ref(), choice))).await
}

/// See [`UpgradeStore::add_pins`].
#[uniffi::export]
pub async fn upgrade_store_add_pins() -> Result<PinReport, StoreError> {
    run_blocking(|| {
        let attach_dir = attach_dir().map_err(|_| StoreError::KeyUnavailable)?;
        with_store(|store| store.add_pins(&attach_dir))
    })
    .await
}

#[uniffi::export]
pub async fn upgrade_store_attach_key() -> Result<AttachKeyState, StoreError> {
    run_blocking(|| with_store(UpgradeStore::attach_key_state)).await
}

#[uniffi::export]
pub async fn upgrade_store_entries() -> Result<Vec<StoreEntry>, StoreError> {
    run_blocking(|| Ok(entries(with_store(UpgradeStore::entries)?))).await
}

/// Changes of the React Native app, all or none. Removing the account token signs out: it also
/// removes the identity and what was kept for the account.
#[uniffi::export]
pub async fn upgrade_store_record(entries: Vec<StoreEntry>) -> Result<(), StoreError> {
    let changes: Vec<Change> = entries
        .into_iter()
        .map(|entry| (entry.key, entry.value))
        .collect();
    run_blocking(move || with_store(|store| store.record(changes))).await
}

#[uniffi::export]
pub async fn upgrade_store_put_blob(
    key: String,
    value: String,
    bytes: Vec<u8>,
) -> Result<(), StoreError> {
    run_blocking(move || with_store(|store| store.put_blob(key, value, &bytes))).await
}

fn attach_dir() -> Result<std::path::PathBuf, BridgeError> {
    platform::app_data_dir()
        .map(|dir| attach_bridge::attach_dir(&dir))
        .map_err(|_| BridgeError::StoreFailed)
}

/// A handshake with a paired machine under the imported attach key and the pinned machine keys. It
/// shows that the machine still admits this phone, and sends no application byte.
#[uniffi::export]
pub async fn upgrade_store_prove_route(
    request: NativeDirectProbeRequest,
) -> Result<ProvenRoute, BridgeError> {
    run(async move {
        let identity = run_blocking(|| with_store(UpgradeStore::attach_identity))
            .await
            .map_err(|_| BridgeError::StoreFailed)?
            .ok_or(BridgeError::StoreFailed)?;
        attach_bridge::prove_direct_route(&attach_dir()?, &identity, &request).await
    })
    .await
}
