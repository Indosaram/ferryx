//! The calls of both apps. The Tauri commands of `mobile/src-tauri/src/upgrade_store.rs` use the
//! ones for the web app, `native-app/modules/ferryx-migration` the others through UniFFI.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};

use super::document::{Change, Page, PageChange, PageSession, Writer};
use super::keys::{self, KeyRule};
use super::{hex, ImportReport, Opened, StoreError, UpgradeStore};
use crate::attach_bridge::{self, BridgeError, NativeDirectProbeRequest, ProvenRoute};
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

/// The exported part of the page's storage, and what it kept beside it.
#[derive(Clone, Deserialize, uniffi::Record)]
pub struct WebSnapshot {
    #[serde(default)]
    pub cursor: Option<String>,
    /// "signedIn" or "signedOut" while the store has not taken the page's last sign-in or sign-out.
    #[serde(default)]
    pub session: Option<String>,
    /// The token a sign-out ended, while the page still knows it.
    #[serde(default)]
    pub held: Option<String>,
    pub entries: Vec<StoreEntry>,
}

redacted_debug!(WebSnapshot {
    show: [cursor, session, entries],
    hide: [held]
});

/// A change in a running page, with the value it had before when the page knows that.
#[derive(Clone, Deserialize)]
pub struct PageEntry {
    pub key: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub base: Option<String>,
}

redacted_debug!(PageEntry {
    show: [key],
    hide: [value, base]
});

/// What a running page changed since the store last took something from it.
#[derive(Debug, Clone, Deserialize)]
pub struct PageChanges {
    #[serde(default)]
    pub cursor: Option<String>,
    pub entries: Vec<PageEntry>,
}

/// What the page has to do after its launch sync.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSync {
    /// To keep once every change of `apply` is made.
    pub cursor: String,
    pub apply: Vec<StoreEntry>,
    /// Theme backgrounds whose bytes the store does not have yet.
    pub wanted_blobs: Vec<String>,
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
    let store = UpgradeStore::new(app_platform()?)?;
    work(STORE.get_or_init(|| store))
}

fn values(entries: Vec<StoreEntry>) -> BTreeMap<String, String> {
    entries
        .into_iter()
        .filter_map(|entry| Some((entry.key, entry.value?)))
        .collect()
}

fn changes(entries: Vec<StoreEntry>) -> Vec<Change> {
    entries
        .into_iter()
        .map(|entry| (entry.key, entry.value))
        .collect()
}

/// Which keys of the web storage take part.
#[uniffi::export]
pub fn upgrade_store_rules() -> Vec<KeyRule> {
    keys::rules().to_vec()
}

fn split(snapshot: WebSnapshot) -> (BTreeMap<String, String>, Page) {
    let page = Page {
        cursor: snapshot.cursor,
        session: snapshot.session.as_deref().and_then(PageSession::from_mark),
        held: snapshot.held,
    };
    (values(snapshot.entries), page)
}

pub(super) fn page_sync(
    store: &UpgradeStore,
    snapshot: WebSnapshot,
) -> Result<WebSync, StoreError> {
    let (local, page) = split(snapshot);
    let (merge, cursor) = store.sync_web(local, &page)?;
    Ok(WebSync {
        cursor,
        apply: merge
            .apply
            .into_iter()
            .map(|(key, value)| StoreEntry { key, value })
            .collect(),
        wanted_blobs: merge.wanted_blobs,
    })
}

pub(super) fn page_record(
    store: &UpgradeStore,
    changes: PageChanges,
) -> Result<String, StoreError> {
    let page = Page {
        cursor: changes.cursor,
        ..Page::default()
    };
    let entries = changes
        .entries
        .into_iter()
        .map(|PageEntry { key, value, base }| PageChange { key, value, base })
        .collect();
    store.record_web(&page, entries)
}

pub(super) fn page_put_blob(
    store: &UpgradeStore,
    cursor: Option<String>,
    key: String,
    value: String,
    data: String,
) -> Result<String, StoreError> {
    let bytes = BASE64
        .decode(data)
        .map_err(|_| StoreError::InvalidRequest)?;
    let page = Page {
        cursor,
        ..Page::default()
    };
    store.put_web_blob(&page, key, value, &bytes)
}

/// The launch of the web app, and the first contact of a page whose launch had none. See
/// [`UpgradeStore::sync_web`].
pub async fn sync_web(snapshot: WebSnapshot) -> Result<WebSync, StoreError> {
    run_blocking(move || with_store(|store| page_sync(store, snapshot))).await
}

/// Changes the web app just made in its own storage. Returns the new cursor.
pub async fn record_web(changes: PageChanges) -> Result<String, StoreError> {
    run_blocking(move || with_store(|store| page_record(store, changes))).await
}

/// Stores a theme background of the web app. Its bytes cross the bridge as base64.
pub async fn put_web_blob(
    cursor: Option<String>,
    key: String,
    value: String,
    data: String,
) -> Result<String, StoreError> {
    run_blocking(move || with_store(|store| page_put_blob(store, cursor, key, value, data))).await
}

pub async fn web_blob(key: String) -> Result<Option<String>, StoreError> {
    let bytes = upgrade_store_blob(key).await?;
    Ok(bytes.map(|bytes| BASE64.encode(bytes)))
}

/// See [`UpgradeStore::settle_web`].
pub async fn settle_web(settled: bool) -> Result<(), StoreError> {
    run_blocking(move || with_store(|store| store.settle_web(settled))).await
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

/// Takes what the hidden page of the old origin read, and returns the theme backgrounds to fetch.
#[uniffi::export]
pub async fn upgrade_store_import_web(snapshot: WebSnapshot) -> Result<Vec<String>, StoreError> {
    run_blocking(move || {
        with_store(|store| {
            let (local, page) = split(snapshot);
            Ok(store.sync_web(local, &page)?.0.wanted_blobs)
        })
    })
    .await
}

/// A theme background of the old origin, in base64 as its page sends it.
#[uniffi::export]
pub async fn upgrade_store_import_web_blob(
    key: String,
    value: String,
    data: String,
) -> Result<(), StoreError> {
    put_web_blob(None, key, value, data).await.map(drop)
}

/// Ends the import of a launch, also when there was nothing to take over. `web_unread` says that the
/// old web storage was needed and could not be read in full. See [`UpgradeStore::finish_import`].
#[uniffi::export]
pub async fn upgrade_store_finish_import(web_unread: bool) -> Result<ImportReport, StoreError> {
    run_blocking(move || {
        let attach_dir = attach_dir().map_err(|_| StoreError::KeyUnavailable)?;
        with_store(|store| store.finish_import(&attach_dir, web_unread))
    })
    .await
}

#[uniffi::export]
pub async fn upgrade_store_entries() -> Result<Vec<StoreEntry>, StoreError> {
    run_blocking(|| {
        Ok(with_store(UpgradeStore::entries)?
            .into_iter()
            .map(|(key, value)| StoreEntry {
                key,
                value: Some(value),
            })
            .collect())
    })
    .await
}

/// Changes of the React Native app, all or none. Removing the account token signs out: it also
/// removes the identity and what was kept for the account.
#[uniffi::export]
pub async fn upgrade_store_record(entries: Vec<StoreEntry>) -> Result<(), StoreError> {
    run_blocking(move || {
        with_store(|store| store.record(Writer::Native, changes(entries)).map(drop))
    })
    .await
}

#[uniffi::export]
pub async fn upgrade_store_put_blob(
    key: String,
    value: String,
    bytes: Vec<u8>,
) -> Result<(), StoreError> {
    run_blocking(move || {
        with_store(|store| store.put_blob(Writer::Native, key, value, &bytes).map(drop))
    })
    .await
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
