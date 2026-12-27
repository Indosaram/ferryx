//! End-to-end and unit tests for the encrypted vault account mailbox (`vault::account_mailbox`).
//!
//! Exercises the real in-process account server (`AccountState` + Axum HTTP + SQLite), real
//! `BrowserRegistryService` (`registry.sqlite` daemon cursor & `sync_mirror`), real
//! `DaemonBrowserSyncService`, real `keyferryx_core::store::Store` + age encryption + Ed25519
//! signatures, and real `VaultAccountMailbox` without touching the host OS keystore.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::audit::{Audit, WriterLock};
use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use keyferryx_core::presence::{Presence, PresenceMethod, ScriptedPresence};
use keyferryx_core::store::{
    Device, Item, ItemId, ItemKind, SecretString, Store, StoreError, UnixSeconds,
};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::account::browser_sync::{
    SyncChange, SyncChanges, SyncDeleteCollectionResult, SyncMeta, SyncWriteBatch, SyncWriteResult,
    MAX_RECORD_BYTES, VAULT_COLLECTION,
};
use crate::browser::library::bookmarks::BAR_ROOT;
use crate::browser::sync::crypto::{open_record, SyncKey, KEY_LEN};
use crate::browser::sync::engine::sync_once;
use crate::browser::sync::transport::{
    HttpSyncServer, KeyBroker, KeySlot, SyncServer, WriteFailure,
};
use crate::browser::sync::{SharedSyncBackend, SyncContext, SyncError, SyncReport};
use crate::daemon::browser_registry::BrowserRegistryService;
use crate::daemon::browser_sync::{DaemonBrowserSyncService, LoopTimings, SyncProviders};
use crate::daemon::protocol::{BrowserSyncOp, DaemonRemoteEvent};
use crate::vault::account_mailbox::{
    load_removal_state, vault_chunk_record_id, vault_device_record_id, vault_item_record_id,
    vault_policy_record_id, DirectDeviceStatus, DirectVaultStoreAccess, RemovalRotationStep,
    SealedVaultPolicyRecord, VaultAccountMailbox, VaultAwareSharedBackend, VaultMailboxEnvelope,
    VaultPolicyHook, VaultSyncRoute, REMOVE_MACHINE_CONFIRM_TEXT,
};
use crate::vault::browser_sync_keys::{seal_for_devices, unseal, SealedSyncKey};
use crate::vault::device_sync::{
    approve_device_join, open_authorized_store, parked_item_ids, request_device_join,
    DevicePubkeys, SyncContext as VaultSyncContext, VaultDeviceJoinV1,
};
use ferryx_account::mailer::FileMailer;
use ferryx_account::service::{router, AccountState};
use ferryx_account::store::{now_secs, random_token, token_hash, SessionRecord, UserRecord};

struct TestAccountServer {
    dir: tempfile::TempDir,
    url: String,
    state: Arc<AccountState>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestAccountServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestAccountServer {
    async fn start() -> Self {
        let dir = tempfile::tempdir().expect("server tempdir");
        let mailer = Arc::new(FileMailer::with_dir(dir.path().join("mail")));
        let state = Arc::new(AccountState::new(dir.path(), "https://relay.test", mailer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let url = format!("http://{}", listener.local_addr().expect("local addr"));
        let app = router(Arc::clone(&state));
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            dir,
            url,
            state,
            task,
        }
    }

    fn session(&self, user_id: &str) -> String {
        let token = random_token();
        self.state
            .mutate(|store| {
                store
                    .users
                    .entry(user_id.into())
                    .or_insert_with(|| UserRecord {
                        user_id: user_id.into(),
                        email: format!("{user_id}@test.local"),
                        created_at: 1,
                    });
                store.sessions.insert(
                    token_hash(&token),
                    SessionRecord {
                        user_id: user_id.into(),
                        expires_at: now_secs() + 3600,
                    },
                );
                Ok(())
            })
            .expect("create account session");
        token
    }

    /// Returns `(collection, record_id, version, ciphertext_bytes)` for every stored row.
    fn stored_rows(&self) -> Vec<(String, String, i64, Vec<u8>)> {
        let conn = ferryx_account::store::store_sqlite::open_sqlite_connection(self.dir.path())
            .expect("open account sqlite");
        let mut stmt = conn
            .prepare("SELECT collection, record_id, version, ciphertext FROM sync_records")
            .expect("prepare query");
        stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("query rows")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect rows")
    }

    fn vault_rows(&self) -> Vec<(String, i64, Vec<u8>)> {
        self.stored_rows()
            .into_iter()
            .filter(|(col, ..)| col == VAULT_COLLECTION)
            .map(|(_, id, ver, blob)| (id, ver, blob))
            .collect()
    }
}

#[derive(Default)]
struct MemoryKeySlot {
    keys: Mutex<HashMap<String, [u8; KEY_LEN]>>,
}

impl KeySlot for MemoryKeySlot {
    fn load(&self, account_id: &str) -> Result<Option<SyncKey>, SyncError> {
        Ok(self
            .keys
            .lock()
            .unwrap()
            .get(account_id)
            .map(|bytes| SyncKey::from_bytes(*bytes)))
    }

    fn store(&self, account_id: &str, key: &SyncKey) -> Result<(), SyncError> {
        self.keys
            .lock()
            .unwrap()
            .insert(account_id.to_string(), *key.bytes());
        Ok(())
    }

    fn delete(&self, account_id: &str) -> Result<(), SyncError> {
        self.keys.lock().unwrap().remove(account_id);
        Ok(())
    }
}

/// Real per-node `KeyBroker` backed by that node's own `vault.db` device registry.
struct StoreBackedKeyBroker {
    vault_home: PathBuf,
    identity: Arc<Identity>,
}

impl KeyBroker for StoreBackedKeyBroker {
    fn device_id(&self) -> Result<String, SyncError> {
        Ok(self.identity.device_id().to_string())
    }

    fn seal(&self, account_id: &str, key: &SyncKey) -> Result<Vec<SealedSyncKey>, SyncError> {
        let _lock = crate::vault::store_lock::acquire(&self.vault_home)
            .map_err(|e| SyncError::Vault(e.to_string()))?;
        let store = open_authorized_store(&self.vault_home, &self.identity)
            .map_err(|e| SyncError::Vault(e.to_string()))?;
        let devices = store
            .list_devices()
            .map_err(|e| SyncError::Vault(e.to_string()))?;
        seal_for_devices(
            &self.identity,
            &devices,
            account_id,
            &key.key_id(),
            key.bytes(),
        )
        .map_err(|e| SyncError::Vault(e.to_string()))
    }

    fn unseal(&self, account_id: &str, sealed: &SealedSyncKey) -> Result<SyncKey, SyncError> {
        let _lock = crate::vault::store_lock::acquire(&self.vault_home)
            .map_err(|e| SyncError::Vault(e.to_string()))?;
        let store = open_authorized_store(&self.vault_home, &self.identity)
            .map_err(|e| SyncError::Vault(e.to_string()))?;
        let devices = store
            .list_devices()
            .map_err(|e| SyncError::Vault(e.to_string()))?;
        let raw = unseal(&self.identity, &devices, account_id, sealed)
            .map_err(|e| SyncError::Vault(e.to_string()))?;
        Ok(SyncKey::from_bytes(*raw))
    }
}

/// `SyncServer` wrapper that simulates clean server outages on demand.
struct ToggleableServer {
    inner: Arc<dyn SyncServer>,
    offline: Arc<AtomicBool>,
}

impl ToggleableServer {
    fn check(&self) -> Result<(), SyncError> {
        if self.offline.load(Ordering::Acquire) {
            return Err(SyncError::Network("simulated account server outage".into()));
        }
        Ok(())
    }
}

impl SyncServer for ToggleableServer {
    fn meta(&self) -> Result<SyncMeta, SyncError> {
        self.check()?;
        self.inner.meta()
    }
    fn put_key(&self, expected_key_id: Option<&str>, key_id: &str) -> Result<SyncMeta, SyncError> {
        self.check()?;
        self.inner.put_key(expected_key_id, key_id)
    }
    fn put_device(&self, device_id: &str, name: &str) -> Result<(), SyncError> {
        self.check()?;
        self.inner.put_device(device_id, name)
    }
    fn delete_device(&self, device_id: &str) -> Result<(), SyncError> {
        self.check()?;
        self.inner.delete_device(device_id)
    }
    fn delete_all(&self) -> Result<(), SyncError> {
        self.check()?;
        self.inner.delete_all()
    }
    fn delete_collection(
        &self,
        key_id: &str,
        collection: &str,
    ) -> Result<SyncDeleteCollectionResult, SyncError> {
        self.check()?;
        self.inner.delete_collection(key_id, collection)
    }
    fn changes(&self, since: i64, limit: usize) -> Result<SyncChanges, SyncError> {
        self.check()?;
        self.inner.changes(since, limit)
    }
    fn changes_wait(
        &self,
        since: i64,
        limit: usize,
        wait_ms: Option<u64>,
    ) -> Result<SyncChanges, SyncError> {
        self.check()?;
        self.inner.changes_wait(since, limit, wait_ms)
    }
    fn record(&self, collection: &str, id: &str) -> Result<Option<SyncChange>, SyncError> {
        self.check()?;
        self.inner.record(collection, id)
    }
    fn write(&self, key_id: &str, batch: &SyncWriteBatch) -> Result<SyncWriteResult, WriteFailure> {
        if let Err(err) = self.check() {
            return Err(WriteFailure::Other(err));
        }
        self.inner.write(key_id, batch)
    }
}

/// Runs a hook once immediately before the first `write` to deterministically provoke a 409 conflict.
struct RaceServer {
    inner: Arc<dyn SyncServer>,
    before_write: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl SyncServer for RaceServer {
    fn meta(&self) -> Result<SyncMeta, SyncError> {
        self.inner.meta()
    }
    fn put_key(&self, expected_key_id: Option<&str>, key_id: &str) -> Result<SyncMeta, SyncError> {
        self.inner.put_key(expected_key_id, key_id)
    }
    fn put_device(&self, device_id: &str, name: &str) -> Result<(), SyncError> {
        self.inner.put_device(device_id, name)
    }
    fn delete_device(&self, device_id: &str) -> Result<(), SyncError> {
        self.inner.delete_device(device_id)
    }
    fn delete_all(&self) -> Result<(), SyncError> {
        self.inner.delete_all()
    }
    fn delete_collection(
        &self,
        key_id: &str,
        collection: &str,
    ) -> Result<SyncDeleteCollectionResult, SyncError> {
        self.inner.delete_collection(key_id, collection)
    }
    fn changes(&self, since: i64, limit: usize) -> Result<SyncChanges, SyncError> {
        self.inner.changes(since, limit)
    }
    fn changes_wait(
        &self,
        since: i64,
        limit: usize,
        wait_ms: Option<u64>,
    ) -> Result<SyncChanges, SyncError> {
        self.inner.changes_wait(since, limit, wait_ms)
    }
    fn record(&self, collection: &str, id: &str) -> Result<Option<SyncChange>, SyncError> {
        self.inner.record(collection, id)
    }
    fn write(&self, key_id: &str, batch: &SyncWriteBatch) -> Result<SyncWriteResult, WriteFailure> {
        if let Some(hook) = self.before_write.lock().unwrap().take() {
            hook();
        }
        self.inner.write(key_id, batch)
    }
}

fn fast_timings() -> LoopTimings {
    LoopTimings {
        long_poll_wait_ms: 200,
        local_push_debounce: Duration::from_millis(20),
        poll_fallback_interval: Duration::from_millis(200),
        first_backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
        lock_retry_interval: Duration::from_millis(20),
    }
}

/// Complete hermetic machine with its own data dir, `BrowserRegistryService` (`registry.sqlite`),
/// `DaemonBrowserSyncService`, real `vault.db` + `Identity`, and `VaultAccountMailbox`.
struct MachineNode {
    _root: tempfile::TempDir,
    data_dir: PathBuf,
    vault_home: PathBuf,
    identity: Arc<Identity>,
    key_slot: Arc<MemoryKeySlot>,
    registry: Arc<BrowserRegistryService>,
    mailbox: Arc<VaultAccountMailbox>,
    sync: Arc<DaemonBrowserSyncService>,
    server: Arc<dyn SyncServer>,
    offline: Arc<AtomicBool>,
    name: String,
}

impl MachineNode {
    fn new(name: &str, server_url: &str, token: &str) -> Self {
        let root = tempfile::Builder::new()
            .prefix(&format!("ferryx-vault-mailbox-{name}-"))
            .tempdir()
            .expect("node tempdir");
        let data_dir = root.path().join("data");
        let vault_home = root.path().join("vault");
        std::fs::create_dir_all(&data_dir).expect("create data_dir");
        std::fs::create_dir_all(&vault_home).expect("create vault_home");

        let identity =
            Arc::new(load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("identity"));
        let presence: Arc<dyn Presence> =
            Arc::new(ScriptedPresence::new(vec![
                Ok(PresenceMethod::Scripted);
                32
            ]));
        let access = Arc::new(DirectVaultStoreAccess::new(
            vault_home.clone(),
            Arc::clone(&identity),
            presence,
        ));
        let mailbox = Arc::new(VaultAccountMailbox::new(access));
        let key_slot = Arc::new(MemoryKeySlot::default());
        let offline = Arc::new(AtomicBool::new(false));

        let http = Arc::new(HttpSyncServer::new(server_url, token).expect("http sync server"));
        let toggleable: Arc<dyn SyncServer> = Arc::new(ToggleableServer {
            inner: http,
            offline: Arc::clone(&offline),
        });

        let (events_tx, _) = broadcast::channel::<DaemonRemoteEvent>(64);
        let registry = Arc::new(BrowserRegistryService::with_broadcast(
            data_dir.clone(),
            Some(identity.device_id().to_string()),
            events_tx.clone(),
        ));

        let server_for_factory = Arc::clone(&toggleable);
        let origin_for_factory = server_url.to_string();
        let broker_home = vault_home.clone();
        let broker_id = Arc::clone(&identity);
        let slot_for_factory = Arc::clone(&key_slot);

        let sync = Arc::new(
            DaemonBrowserSyncService::with_providers(
                data_dir.clone(),
                Arc::clone(&registry),
                events_tx,
                SyncProviders {
                    server_factory: Arc::new(move || {
                        Ok((Arc::clone(&server_for_factory), origin_for_factory.clone()))
                    }),
                    broker_factory: Arc::new(move || {
                        Arc::new(StoreBackedKeyBroker {
                            vault_home: broker_home.clone(),
                            identity: Arc::clone(&broker_id),
                        }) as Arc<dyn KeyBroker>
                    }),
                    key_slot_factory: Arc::new(move |_| {
                        Arc::clone(&slot_for_factory) as Arc<dyn KeySlot>
                    }),
                    signed_in_probe: Arc::new(|| true),
                    old_app_running_probe: Arc::new(|| false),
                    shared_override: None,
                    timings: fast_timings(),
                },
            )
            .with_vault_mailbox(Arc::clone(&mailbox)),
        );

        Self {
            _root: root,
            data_dir,
            vault_home,
            identity,
            key_slot,
            registry,
            mailbox,
            sync,
            server: toggleable,
            offline,
            name: name.to_string(),
        }
    }

    fn device_id(&self) -> String {
        self.identity.device_id().to_string()
    }

    fn pubkeys(&self) -> DevicePubkeys {
        DevicePubkeys::from_identity(&self.identity)
    }

    fn enroll_peer(&self, peer: &MachineNode) {
        let _lock = crate::vault::store_lock::acquire(&self.vault_home).expect("lock");
        let mut store = open_authorized_store(&self.vault_home, &self.identity).expect("store");
        store
            .add_device(&Device {
                device_id: peer.identity.device_id(),
                x25519_recipient: peer.identity.recipient(),
                ed25519_pub: peer.identity.verifying_key().to_bytes(),
                name: peer.name.clone(),
                added_at: UnixSeconds::new(1),
                revoked_at: None,
            })
            .expect("add device");
    }

    fn add_item(&self, item: &Item) {
        let _lock = crate::vault::store_lock::acquire(&self.vault_home).expect("lock");
        let mut store = open_authorized_store(&self.vault_home, &self.identity).expect("store");
        store.add(item).expect("add item");
    }

    fn update_item(&self, item: &Item) {
        let _lock = crate::vault::store_lock::acquire(&self.vault_home).expect("lock");
        let mut store = open_authorized_store(&self.vault_home, &self.identity).expect("store");
        store.update(item).expect("update item");
    }

    fn get_item(&self, id: &ItemId) -> Result<Item, StoreError> {
        let _lock = crate::vault::store_lock::acquire(&self.vault_home).expect("lock");
        let store = open_authorized_store(&self.vault_home, &self.identity).expect("store");
        store.get(id).map(|stored| stored.item)
    }

    fn item_versions(&self, id: &ItemId) -> Vec<keyferryx_core::store::ItemVersionSummary> {
        let _lock = crate::vault::store_lock::acquire(&self.vault_home).expect("lock");
        let store = open_authorized_store(&self.vault_home, &self.identity).expect("store");
        store.item_versions(id).expect("item_versions")
    }

    fn is_device_revoked(&self, peer_device_id: &str) -> bool {
        let _lock = crate::vault::store_lock::acquire(&self.vault_home).expect("lock");
        let store = open_authorized_store(&self.vault_home, &self.identity).expect("store");
        let parsed: DeviceId = peer_device_id.parse().expect("parse device id");
        store
            .get_device(parsed)
            .expect("get device")
            .is_some_and(|d| d.revoked_at.is_some())
    }

    fn parked_ids(&self) -> BTreeSet<String> {
        let _lock = crate::vault::store_lock::acquire(&self.vault_home).expect("lock");
        let store = open_authorized_store(&self.vault_home, &self.identity).expect("store");
        parked_item_ids(&store).expect("parked ids")
    }

    fn sync_context(&self) -> SyncContext {
        self.sync_context_with_server(Arc::clone(&self.server))
    }

    fn sync_context_with_server(&self, server: Arc<dyn SyncServer>) -> SyncContext {
        let shared: Arc<dyn SharedSyncBackend> = Arc::new(VaultAwareSharedBackend::new(
            self.registry.sync_backend(),
            Arc::clone(&self.mailbox),
        ));
        SyncContext {
            data_dir: self.data_dir.clone(),
            library: Arc::clone(self.sync.library()),
            server,
            broker: Arc::new(StoreBackedKeyBroker {
                vault_home: self.vault_home.clone(),
                identity: Arc::clone(&self.identity),
            }),
            key_slot: Arc::clone(&self.key_slot) as Arc<dyn KeySlot>,
            shared: Some(shared),
        }
    }

    async fn enable_sync(&self) -> Value {
        self.sync
            .handle_sync_op(BrowserSyncOp::Enable {
                device_name: self.name.clone(),
                show_secret: true,
                adopt_different_account: false,
            })
            .await
            .expect("enable browser sync")
    }

    async fn sync_now(&self) -> Option<SyncReport> {
        self.sync.sync_now().await.expect("sync_now")
    }

    fn current_sync_key(&self, account_id: &str) -> Option<SyncKey> {
        self.key_slot.load(account_id).expect("load key")
    }
}

fn enroll_mutual(nodes: &[&MachineNode]) {
    for left in nodes {
        for right in nodes {
            if left.device_id() != right.device_id() {
                left.enroll_peer(right);
            }
        }
    }
}

fn make_login_item(id: ItemId, title: &str, username: &str, secret: &str, origin: &str) -> Item {
    Item {
        id,
        kind: ItemKind::Login,
        title: title.to_owned(),
        username: Some(SecretString::new(username.to_owned())),
        secret: SecretString::new(secret.to_owned()),
        origin: Some(origin.to_owned()),
        fields: BTreeMap::new(),
        tags: vec!["ops".to_owned()],
        totp: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_exchange_a_syncs_and_stops_b_starts_later_and_receives_item() {
    let server = TestAccountServer::start().await;
    let token = server.session("offline-user");

    let node_a = MachineNode::new("machine-a", &server.url, &token);
    let node_b = MachineNode::new("machine-b", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b]);

    let item_id = ItemId::new();
    let item = make_login_item(
        item_id.clone(),
        "Offline Exchange Key",
        "alice@example.test",
        "offline-delivery-secret-42",
        "https://offline.example.test",
    );
    node_a.add_item(&item);

    // A enables sync, uploads the vault item and sealed key for B, then stops completely!
    let enabled = node_a.enable_sync().await;
    assert_eq!(enabled["outcome"], "created");
    let report_a = node_a.sync_now().await.expect("A synced");
    assert!(report_a.uploaded >= 2, "{report_a:?}");
    assert_eq!(report_a.keys_shared, 1, "A must seal sync key to B");

    // Completely shut down and drop A before B ever contacts the server.
    node_a.sync.shutdown().await;
    drop(node_a);

    // B starts later, auto-joins via its sealed sync key, pulls from the account mailbox, and
    // decrypts the exact item A uploaded while A is offline.
    let report_b = node_b.sync_now().await.expect("B auto-joined and synced");
    assert!(report_b.vault_changed, "{report_b:?}");
    assert_eq!(node_b.get_item(&item_id).expect("B decrypts item"), item);
}

#[tokio::test(flavor = "multi_thread")]
async fn server_dump_contains_no_item_id_title_or_secret_bytes() {
    let server = TestAccountServer::start().await;
    let token = server.session("privacy-user");

    let node_a = MachineNode::new("priv-a", &server.url, &token);
    let node_b = MachineNode::new("priv-b", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b]);

    let item_id = ItemId::new();
    let item_id_str = item_id.to_string();
    let title = "SuperSecretProdAPITokenTitle";
    let username = "canary-ops-admin@corp.test";
    let secret = "CANARY_VAULT_SECRET_9988776655";
    let origin = "https://canary-internal-vault.test";
    node_a.add_item(&make_login_item(
        item_id.clone(),
        title,
        username,
        secret,
        origin,
    ));

    node_a.enable_sync().await;
    node_a.sync_now().await.expect("A synced");

    let vault_rows = server.vault_rows();
    assert!(
        vault_rows.len() >= 2,
        "expected device intro + item in vault collection, got {}",
        vault_rows.len()
    );

    let forbidden: Vec<&[u8]> = vec![
        item_id_str.as_bytes(),
        title.as_bytes(),
        username.as_bytes(),
        secret.as_bytes(),
        origin.as_bytes(),
        b"audit.jsonl",
        b"AGE-SECRET-KEY",
    ];

    // Check every SQLite row (record_id + ciphertext) across ALL collections.
    for (_col, record_id, _ver, blob) in server.stored_rows() {
        for needle in &forbidden {
            assert!(
                !record_id
                    .as_bytes()
                    .windows(needle.len())
                    .any(|w| w == *needle),
                "server record_id leaked forbidden bytes: {:?}",
                String::from_utf8_lossy(needle)
            );
            assert!(
                !blob.windows(needle.len()).any(|w| w == *needle),
                "server ciphertext leaked forbidden bytes: {:?}",
                String::from_utf8_lossy(needle)
            );
        }
    }

    // Also inspect the raw SQLite database file bytes on disk to be 100% certain no clear column
    // or WAL page contains the item id, title, username, or secret.
    for entry in std::fs::read_dir(server.dir.path()).expect("read server dir") {
        let path = entry.expect("entry").path();
        if path.is_file() {
            let raw = std::fs::read(&path).expect("read server file");
            for needle in &forbidden {
                assert!(
                    !raw.windows(needle.len()).any(|w| w == *needle),
                    "server file {} leaked forbidden bytes: {:?}",
                    path.display(),
                    String::from_utf8_lossy(needle)
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn removed_device_cannot_decrypt_subsequent_items_and_replayed_old_record_is_noop() {
    let server = TestAccountServer::start().await;
    let token = server.session("remove-user");

    let node_a = MachineNode::new("rm-a", &server.url, &token);
    let node_b = MachineNode::new("rm-b", &server.url, &token);
    let node_c = MachineNode::new("rm-c", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b, &node_c]);

    let item_id = ItemId::new();
    let v1_item = make_login_item(
        item_id.clone(),
        "Shared v1",
        "user",
        "secret-v1",
        "https://shared.test",
    );
    node_a.add_item(&v1_item);

    node_a.enable_sync().await;
    node_a.sync_now().await.expect("A initial sync");
    node_b.sync_now().await.expect("B initial sync");
    node_c.sync_now().await.expect("C initial sync");
    assert_eq!(node_b.get_item(&item_id).unwrap(), v1_item);
    assert_eq!(node_c.get_item(&item_id).unwrap(), v1_item);

    // Capture the raw decrypted v1 `VaultMailboxEnvelope` before A edits it, to test replay later.
    let key_v1 = node_a.current_sync_key("remove-user").expect("key v1");
    let v1_record_id = vault_item_record_id(&key_v1, &item_id.to_string());
    let server_a = Arc::clone(&node_a.server);
    let v1_record_id_clone = v1_record_id.clone();
    let v1_change = tokio::task::spawn_blocking(move || {
        server_a
            .record(VAULT_COLLECTION, &v1_record_id_clone)
            .unwrap()
            .expect("v1 on server")
    })
    .await
    .unwrap();
    let v1_raw_blob = BASE64.decode(v1_change.ciphertext.as_bytes()).unwrap();
    let v1_envelope_bytes = open_record(
        &key_v1,
        VAULT_COLLECTION,
        &v1_record_id,
        v1_change.version,
        &v1_raw_blob,
    )
    .expect("open v1")
    .to_vec();

    // A edits the item to v2 and syncs to B.
    let v2_item = make_login_item(
        item_id.clone(),
        "Shared v2",
        "user",
        "secret-v2-newer",
        "https://shared.test",
    );
    node_a.update_item(&v2_item);
    node_a.sync_now().await.expect("A sync v2");
    node_b.sync_now().await.expect("B sync v2");
    assert_eq!(node_b.get_item(&item_id).unwrap(), v2_item);

    // A removes C via the unified 5-step removal & rotation workflow.
    let outcome = node_a
        .sync
        .remove_machine(&node_c.device_id(), true)
        .await
        .expect("remove C");
    assert!(outcome.locally_revoked);
    assert!(!outcome.rotation_pending);
    assert!(outcome.recovery_secret_changed);
    assert!(outcome.new_recovery_secret.is_some());
    assert!(
        outcome.confirm_text.contains("not uploaded will be lost"),
        "confirm text must warn about un-uploaded edits: {}",
        outcome.confirm_text
    );
    assert!(node_a.is_device_revoked(&node_c.device_id()));

    // A writes a brand-new post-removal item and syncs under the rotated key.
    let post_id = ItemId::new();
    let post_item = make_login_item(
        post_id.clone(),
        "After Removal",
        "admin",
        "secret-after-c-removed",
        "https://post.test",
    );
    node_a.add_item(&post_item);
    node_a.sync_now().await.expect("A sync post item");

    // B follows the rotated key (via keys/{B}), pulls A's intro (revoking C on B!) and reads post_item.
    node_b.sync_now().await.expect("B follows rotated key");
    assert!(
        node_b.is_device_revoked(&node_c.device_id()),
        "B must apply A's revocation of C"
    );
    assert_eq!(
        node_b.get_item(&post_id).expect("B reads post item"),
        post_item
    );

    // C CANNOT obtain the new sync key or decrypt post_item from the server.
    let server_c = Arc::clone(&node_c.server);
    let c_id = node_c.device_id();
    let c_key_copy = tokio::task::spawn_blocking(move || server_c.record("keys", &c_id).unwrap())
        .await
        .unwrap();
    assert!(
        c_key_copy.is_none(),
        "server must not hold a sealed copy of the rotated key for removed device C"
    );
    let c_sync_res = node_c.sync.sync_now().await;
    assert!(
        c_sync_res.is_err() || c_sync_res.unwrap().is_none(),
        "removed device C must not sync under rotated key"
    );
    assert!(node_c.get_item(&post_id).is_err());

    // Even if an attacker hands C the raw inner `VaultMailboxEnvelope::Item` for `post_item`, C
    // cannot decrypt its age ciphertext!
    let key_v2 = node_a.current_sync_key("remove-user").expect("key v2");
    assert_ne!(key_v1.key_id(), key_v2.key_id());
    let post_record_id = vault_item_record_id(&key_v2, &post_id.to_string());
    let server_a2 = Arc::clone(&node_a.server);
    let post_record_id_clone = post_record_id.clone();
    let post_change = tokio::task::spawn_blocking(move || {
        server_a2
            .record(VAULT_COLLECTION, &post_record_id_clone)
            .unwrap()
            .expect("post item on server")
    })
    .await
    .unwrap();
    let post_blob = BASE64.decode(post_change.ciphertext.as_bytes()).unwrap();
    let post_env_bytes = open_record(
        &key_v2,
        VAULT_COLLECTION,
        &post_record_id,
        post_change.version,
        &post_blob,
    )
    .unwrap()
    .to_vec();
    let mailbox_c = Arc::clone(&node_c.mailbox);
    let server_c2 = Arc::clone(&node_c.server);
    let key_v2_for_c = key_v2.clone();
    tokio::task::spawn_blocking(move || {
        let _ = mailbox_c.apply_pulled_records(
            &[(
                VAULT_COLLECTION.to_string(),
                post_record_id,
                post_change.version,
                post_env_bytes,
            )],
            &key_v2_for_c,
            server_c2.as_ref(),
        );
    })
    .await
    .unwrap();
    assert!(
        node_c.get_item(&post_id).is_err(),
        "removed device C must never decrypt post-removal item"
    );

    // Replaying the old pre-edit v1 record back into B (even with a newer outer version and no
    // version filter!) must be a complete no-op thanks to Todo 1's causal ancestors.
    let v1_env: VaultMailboxEnvelope = serde_json::from_slice(&v1_envelope_bytes).unwrap();
    let replayed_bytes = serde_json::to_vec(&v1_env).unwrap();
    let v1_under_new_key_id = vault_item_record_id(&key_v2, &item_id.to_string());
    let mailbox_b = Arc::clone(&node_b.mailbox);
    let server_b = Arc::clone(&node_b.server);
    let key_v2_for_b = key_v2.clone();
    let replayed_changed = tokio::task::spawn_blocking(move || {
        mailbox_b
            .apply_pulled_records(
                &[(
                    VAULT_COLLECTION.to_string(),
                    v1_under_new_key_id,
                    99,
                    replayed_bytes,
                )],
                &key_v2_for_b,
                server_b.as_ref(),
            )
            .expect("replay must not fail")
    })
    .await
    .unwrap();
    assert!(!replayed_changed, "replayed old record must be a no-op");
    assert_eq!(node_b.get_item(&item_id).unwrap(), v2_item);
    assert_eq!(node_b.item_versions(&item_id).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn rotation_interrupted_at_each_step_resumes_cleanly() {
    let steps = [
        RemovalRotationStep::PullAndMerge,
        RemovalRotationStep::RevokeLocally,
        RemovalRotationStep::VaultRekey,
        RemovalRotationStep::RotateSyncKey,
        RemovalRotationStep::ReuploadAll,
    ];

    for stop_step in steps {
        let server = TestAccountServer::start().await;
        let user = format!("resume-{stop_step:?}");
        let token = server.session(&user);

        let node_a = MachineNode::new("res-a", &server.url, &token);
        let node_b = MachineNode::new("res-b", &server.url, &token);
        let node_c = MachineNode::new("res-c", &server.url, &token);
        enroll_mutual(&[&node_a, &node_b, &node_c]);

        let item_id = ItemId::new();
        let item = make_login_item(
            item_id.clone(),
            "Survives Resume",
            "ops",
            "resume-secret",
            "https://resume.test",
        );
        node_a.add_item(&item);
        node_a.enable_sync().await;
        node_a.sync_now().await.expect("A sync");
        node_b.sync_now().await.expect("B sync");
        node_c.sync_now().await.expect("C sync");

        let old_key_id = node_a.current_sync_key(&user).unwrap().key_id();

        // Interrupt deterministically right BEFORE `stop_step`.
        let ctx_a = node_a.sync_context();
        let mailbox_a = Arc::clone(&node_a.mailbox);
        let target_c = node_c.device_id();
        let paused = tokio::task::spawn_blocking(move || {
            mailbox_a.remove_machine_with_stop_before(&ctx_a, &target_c, true, Some(stop_step))
        })
        .await
        .unwrap()
        .expect("paused at stop_step");

        assert_eq!(
            paused.step, stop_step,
            "expected pause before {stop_step:?}"
        );
        assert!(
            paused.rotation_pending,
            "rotationPending must be true while paused at {stop_step:?}"
        );
        assert!(
            node_a.mailbox.has_pending_removal(),
            "persisted state must report pending removal at {stop_step:?}"
        );
        let status_while_paused = node_a.sync.status().await.expect("status");
        assert!(
            status_while_paused.vault_rotation_pending,
            "DaemonBrowserSyncStatus must surface vaultRotationPending at {stop_step:?}"
        );

        // Resume to completion through `DaemonBrowserSyncService::sync_now()` (same path as the
        // background daemon retry loop!).
        node_a.sync_now().await.expect("auto-resume via sync_now");
        assert!(
            !node_a.mailbox.has_pending_removal(),
            "persisted state must clear after resuming from {stop_step:?}"
        );
        assert!(load_removal_state(&node_a.vault_home).is_none());
        assert!(node_a.is_device_revoked(&node_c.device_id()));
        let new_key_id = node_a.current_sync_key(&user).unwrap().key_id();
        assert_ne!(
            new_key_id, old_key_id,
            "sync key must have rotated after resuming from {stop_step:?}"
        );

        // Active peer B follows the rotated key and sees both the item and C's revocation.
        node_b.sync_now().await.expect("B catches up");
        assert_eq!(node_b.get_item(&item_id).unwrap(), item);
        assert!(node_b.is_device_revoked(&node_c.device_id()));
    }

    // Also test a real server outage during `remove_machine`: local revocation & vault rekey
    // finish AT ONCE, `rotationPending` is surfaced, and recovery runs once server returns.
    let server = TestAccountServer::start().await;
    let token = server.session("outage-user");
    let node_a = MachineNode::new("out-a", &server.url, &token);
    let node_b = MachineNode::new("out-b", &server.url, &token);
    let node_c = MachineNode::new("out-c", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b, &node_c]);
    node_a.enable_sync().await;
    node_a.sync_now().await.expect("initial sync");

    // Take the account server offline BEFORE removing C.
    node_a.offline.store(true, Ordering::Release);
    let outcome = node_a
        .sync
        .remove_machine(&node_c.device_id(), false)
        .await
        .expect("local revocation succeeds while server is down");
    assert!(outcome.locally_revoked, "C must be revoked locally at once");
    assert!(
        outcome.rotation_pending,
        "rotationPending must be true while server is offline"
    );
    assert_eq!(outcome.step, RemovalRotationStep::RotateSyncKey);
    assert!(node_a.is_device_revoked(&node_c.device_id()));
    assert!(node_a.sync.status().await.unwrap().vault_rotation_pending);

    // Server comes back online -> next sync tick completes rotation & re-upload automatically!
    node_a.offline.store(false, Ordering::Release);
    node_a
        .sync_now()
        .await
        .expect("resumed after server returned");
    assert!(!node_a.sync.status().await.unwrap().vault_rotation_pending);
    assert!(!node_a.mailbox.has_pending_removal());
}

#[tokio::test(flavor = "multi_thread")]
async fn machine_that_missed_revocation_cannot_seal_new_key_to_removed_device() {
    let server = TestAccountServer::start().await;
    let token = server.session("fence-user");

    let node_a = MachineNode::new("fence-a", &server.url, &token);
    let node_b = MachineNode::new("fence-b", &server.url, &token);
    let node_c = MachineNode::new("fence-c", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b, &node_c]);

    node_a.enable_sync().await;
    node_a.sync_now().await.expect("A sync");
    node_b.sync_now().await.expect("B sync");
    node_c.sync_now().await.expect("C sync");

    // A revokes C locally and uploads A's signed `VaultDeviceIntroV1` (marking C revoked) to the
    // account mailbox WITHOUT rotating yet, while B has NOT pulled that revocation yet.
    {
        let mut store = open_authorized_store(&node_a.vault_home, &node_a.identity).unwrap();
        let guard = WriterLock::acquire(&node_a.vault_home).unwrap();
        let audit = Audit::open(
            &node_a.vault_home,
            &node_a.identity,
            NonZeroU64::new(1_048_576).unwrap(),
        )
        .unwrap();
        let presence = ScriptedPresence::new([Ok(PresenceMethod::Scripted)]);
        let vctx = VaultSyncContext {
            home: &node_a.vault_home,
            identity: &node_a.identity,
            presence: &presence,
            presence_timeout: Duration::from_secs(1),
        };
        crate::vault::device_sync::remove_device(
            &mut store,
            &audit,
            &guard,
            &vctx,
            &node_c.device_id(),
        )
        .expect("A revokes C locally");
    }
    node_a.sync_now().await.expect("A uploads revocation intro");

    // Confirm B has NOT pulled yet — B's local vault still believes C is active!
    assert!(!node_b.is_device_revoked(&node_c.device_id()));

    // Now B prepares to seal a new rotated sync key. The pre-seal revocation fence MUST pull and
    // apply A's revocation from the mailbox BEFORE sealing, blocking C from receiving the key!
    let current_key = node_b
        .current_sync_key("fence-user")
        .expect("B current key");
    let candidate_new_key = SyncKey::generate();
    let mailbox_b = Arc::clone(&node_b.mailbox);
    let server_b = Arc::clone(&node_b.server);
    let sealed = tokio::task::spawn_blocking(move || {
        mailbox_b.seal_sync_key_with_revocation_fence(
            "fence-user",
            &candidate_new_key,
            Some(server_b.as_ref()),
            Some(&current_key),
            &[],
        )
    })
    .await
    .unwrap()
    .expect("fence seal");

    assert!(
        node_b.is_device_revoked(&node_c.device_id()),
        "fence must have revoked C locally on B before sealing"
    );
    assert!(
        sealed
            .iter()
            .all(|copy| copy.recipient_device_id != node_c.device_id()),
        "revoked device C must NEVER be a recipient of the new sync key: {sealed:?}"
    );
    assert!(
        sealed
            .iter()
            .any(|copy| copy.recipient_device_id == node_a.device_id()),
        "still-active device A must receive the sealed key"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn new_device_enrolled_while_writer_sleeps_gets_item_after_peer_reseals() {
    let server = TestAccountServer::start().await;
    let token = server.session("sleep-user");

    let node_a = MachineNode::new("sleep-a", &server.url, &token);
    let node_b = MachineNode::new("sleep-b", &server.url, &token);
    let node_c = MachineNode::new("sleep-c", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b]);

    // A writes an item sealed ONLY to [A, B] and uploads it to the account mailbox.
    let item_id = ItemId::new();
    let item = make_login_item(
        item_id.clone(),
        "Written Before C Enrolled",
        "writer-a",
        "from-sleeping-writer",
        "https://sleepy.test",
    );
    node_a.add_item(&item);
    node_a.enable_sync().await;
    node_a.sync_now().await.expect("A uploads item");

    // A goes completely to sleep (never runs again!).
    node_a.sync.shutdown().await;
    drop(node_a);

    // Before B has even pulled A's item, C enrolls with B through real SAS enrollment!
    let join_c = VaultDeviceJoinV1 {
        device_id: node_c.device_id(),
        x25519_recipient: node_c.identity.recipient().to_string(),
        ed25519_pub_b64: BASE64.encode(node_c.identity.verifying_key().to_bytes()),
        name: node_c.name.clone(),
        session_nonce_b64: BASE64.encode([42u8; 32]),
    };
    {
        let mut store_b = open_authorized_store(&node_b.vault_home, &node_b.identity).unwrap();
        let sas = request_device_join(
            &node_b.vault_home,
            &mut store_b,
            join_c.clone(),
            &node_b.pubkeys(),
        )
        .expect("request join");
        let guard = WriterLock::acquire(&node_b.vault_home).unwrap();
        let audit = Audit::open(
            &node_b.vault_home,
            &node_b.identity,
            NonZeroU64::new(1_048_576).unwrap(),
        )
        .unwrap();
        let presence = ScriptedPresence::new([Ok(PresenceMethod::Scripted)]);
        let vctx = VaultSyncContext {
            home: &node_b.vault_home,
            identity: &node_b.identity,
            presence: &presence,
            presence_timeout: Duration::from_secs(1),
        };
        approve_device_join(&mut store_b, &audit, &guard, &vctx, &join_c.device_id, &sas)
            .expect("B approves C");
    }
    node_c.enroll_peer(&node_b);

    // B syncs: auto-joins via A's sealed key, pulls A's item (`recipientDeviceIds = [A, B]`),
    // detects C is missing from the recipient list, re-seals to [A, B, C], uploads the refreshed
    // envelope + B's device intro + sealed sync key for C!
    node_b.sync_now().await.expect("B pulls, reseals, uploads");
    assert_eq!(node_b.get_item(&item_id).unwrap(), item);

    // C syncs while A is still asleep: C unseals the sync key from B, pulls the re-sealed item,
    // and decrypts it cleanly!
    node_c.sync_now().await.expect("C pulls re-sealed item");
    assert_eq!(
        node_c
            .get_item(&item_id)
            .expect("C decrypts re-sealed item"),
        item
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn item_over_64kib_splits_into_sealed_chunks_with_manifest_and_reassembles() {
    let server = TestAccountServer::start().await;
    let token = server.session("chunk-user");

    let node_a = MachineNode::new("chunk-a", &server.url, &token);
    let node_b = MachineNode::new("chunk-b", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b]);

    // 120 KiB secret — far above the 64 KiB single-record cap on the account server.
    let big_secret: String = (0..(120 * 1024))
        .map(|i| (b'A' + (i % 26) as u8) as char)
        .collect();
    let item_id = ItemId::new();
    let big_item = make_login_item(
        item_id.clone(),
        "Large Certificate Bundle",
        "cert-admin",
        &big_secret,
        "https://certs.example.test",
    );
    node_a.add_item(&big_item);

    node_a.enable_sync().await;
    let report_a = node_a.sync_now().await.expect("A uploads chunked item");
    assert!(
        report_a.uploaded >= 5,
        "expected chunks + manifest + intro: {report_a:?}"
    );

    // Every single stored server ciphertext must respect the 64 KiB cap and hold multiple chunks.
    let vault_rows = server.vault_rows();
    assert!(
        vault_rows.len() >= 5,
        "expected >= 4 chunks + 1 manifest + 1 device intro, got {}",
        vault_rows.len()
    );
    for (_, _, blob) in &vault_rows {
        assert!(
            blob.len() <= MAX_RECORD_BYTES,
            "stored ciphertext {} bytes exceeded MAX_RECORD_BYTES",
            blob.len()
        );
    }

    // B pulls chunks + manifest, verifies SHA-256, reassembles, and decrypts the exact 120 KiB item.
    let report_b = node_b.sync_now().await.expect("B pulls chunked item");
    assert!(report_b.vault_changed, "{report_b:?}");
    let decrypted = node_b.get_item(&item_id).expect("B decrypts 120 KiB item");
    assert_eq!(decrypted, big_item);
    assert_eq!(decrypted.secret.expose_secret().len(), 120 * 1024);
}

#[tokio::test(flavor = "multi_thread")]
async fn write_conflict_pulls_merges_and_retries_without_losing_edits() {
    let server = TestAccountServer::start().await;
    let token = server.session("conflict-user");

    let node_a = MachineNode::new("conf-a", &server.url, &token);
    let node_b = MachineNode::new("conf-b", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b]);

    let item_id = ItemId::new();
    let base = make_login_item(
        item_id.clone(),
        "Shared Base",
        "shared",
        "base-secret",
        "https://conflict.test",
    );
    node_a.add_item(&base);
    node_a.enable_sync().await;
    node_a.sync_now().await.expect("A seed sync");
    node_b.sync_now().await.expect("B seed sync");
    assert_eq!(node_b.get_item(&item_id).unwrap(), base);

    // Both A and B edit the same vault item concurrently offline.
    let edit_a = make_login_item(
        item_id.clone(),
        "Edit From A",
        "shared",
        "secret-from-a",
        "https://conflict.test",
    );
    let edit_b = make_login_item(
        item_id.clone(),
        "Edit From B",
        "shared",
        "secret-from-b",
        "https://conflict.test",
    );
    node_a.update_item(&edit_a);
    node_b.update_item(&edit_b);

    // Provoke a deterministic 409 SYNC_CONFLICT: right before B's upload writes, A uploads its edit!
    let ctx_a = node_a.sync_context();
    let racing_server: Arc<dyn SyncServer> = Arc::new(RaceServer {
        inner: Arc::clone(&node_b.server),
        before_write: Mutex::new(Some(Box::new(move || {
            sync_once(&ctx_a).expect("A races ahead and writes first");
        }))),
    });
    let racing_ctx_b = node_b.sync_context_with_server(racing_server);
    let report_b = tokio::task::spawn_blocking(move || sync_once(&racing_ctx_b))
        .await
        .unwrap()
        .expect("B resolves conflict via pull+merge+retry");
    assert_eq!(
        report_b.conflicts_retried, 1,
        "B must hit and retry exactly one 409 conflict: {report_b:?}"
    );

    // A syncs again so both machines converge on the exact merged multi-value state.
    node_a.sync_now().await.expect("A pulls merged item");

    for (label, node) in [("A", &node_a), ("B", &node_b)] {
        let versions = node.item_versions(&item_id);
        assert_eq!(
            versions.len(),
            2,
            "{label} must preserve BOTH concurrent edits: {versions:?}"
        );
        let titles: BTreeSet<_> = versions.iter().filter_map(|v| v.title.as_deref()).collect();
        assert_eq!(
            titles,
            BTreeSet::from(["Edit From A", "Edit From B"]),
            "{label} lost an edit"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn account_sync_off_switch_deletes_vault_collection_on_server() {
    let server = TestAccountServer::start().await;
    let token = server.session("offswitch-user");

    let node_a = MachineNode::new("off-a", &server.url, &token);
    node_a.enable_sync().await;

    // Default: `vault.accountSync` is ON whenever browser sync is enabled.
    let status_on = node_a.sync.status().await.expect("status");
    assert!(status_on.vault_account_sync_enabled);

    // Add both a browser bookmark AND a vault item, then sync.
    node_a
        .sync
        .library()
        .with_bookmarks(|store| {
            store.add_bookmark("Keep Me", "https://keep.example/", BAR_ROOT)?;
            store.save()
        })
        .expect("add bookmark");
    let item_id = ItemId::new();
    node_a.add_item(&make_login_item(
        item_id.clone(),
        "Vault Secret",
        "ops",
        "vault-only-secret",
        "https://vault.test",
    ));
    node_a.sync_now().await.expect("sync both collections");

    assert!(
        !server.vault_rows().is_empty(),
        "vault rows must exist on server before off switch"
    );
    let bookmark_rows_before = server
        .stored_rows()
        .into_iter()
        .filter(|(c, ..)| c == "bookmarks")
        .count();
    assert!(bookmark_rows_before >= 1);

    // Flip `vault.accountSync` OFF -> deletes server `vault` collection & clears local mirror!
    let reply = node_a
        .sync
        .handle_sync_op(BrowserSyncOp::SetVaultAccountSync { enabled: false })
        .await
        .expect("disable vault.accountSync");
    assert_eq!(reply["accountSyncEnabled"], false);
    assert!(reply["deletedRecords"].as_u64().unwrap() >= 2);
    assert!(
        server.vault_rows().is_empty(),
        "DELETE /api/account/v1/sync/collections/vault must remove every vault row on server"
    );
    let bookmark_rows_after = server
        .stored_rows()
        .into_iter()
        .filter(|(c, ..)| c == "bookmarks")
        .count();
    assert_eq!(
        bookmark_rows_after, bookmark_rows_before,
        "browser sync collections must remain untouched"
    );
    assert!(
        !node_a
            .sync
            .status()
            .await
            .unwrap()
            .vault_account_sync_enabled
    );

    // Subsequent sync cycles must NOT re-upload vault rows while off.
    node_a.sync_now().await.expect("sync while vault off");
    assert!(server.vault_rows().is_empty());

    // Turning `vault.accountSync` back ON uploads vault items again cleanly.
    node_a
        .sync
        .handle_sync_op(BrowserSyncOp::SetVaultAccountSync { enabled: true })
        .await
        .expect("re-enable vault.accountSync");
    node_a.sync_now().await.expect("sync after re-enable");
    assert!(server.vault_rows().len() >= 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn vault_status_reports_per_device_last_sync_route_and_pending_count() {
    let server = TestAccountServer::start().await;
    let token = server.session("status-user");

    let node_a = MachineNode::new("stat-a", &server.url, &token);
    let node_b = MachineNode::new("stat-b", &server.url, &token);
    let node_d = MachineNode::new("stat-d", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b, &node_d]);

    node_a.enable_sync().await;
    let key = node_a.current_sync_key("status-user").expect("key");
    let shared = node_a.registry.sync_backend();

    // Add 2 items locally before syncing -> pendingCount must be 2, route None for account-only B.
    node_a.add_item(&make_login_item(
        ItemId::new(),
        "Item 1",
        "u1",
        "s1",
        "https://1.test",
    ));
    node_a.add_item(&make_login_item(
        ItemId::new(),
        "Item 2",
        "u2",
        "s2",
        "https://2.test",
    ));
    let before = {
        let mailbox = Arc::clone(&node_a.mailbox);
        let key_c = key.clone();
        let shared_c = Arc::clone(&shared);
        tokio::task::spawn_blocking(move || {
            mailbox
                .status_report(true, Some(&key_c), Some(shared_c.as_ref()), &[])
                .expect("status before sync")
        })
        .await
        .unwrap()
    };
    assert!(before.account_sync_enabled);
    assert!(!before.rotation_pending);
    assert_eq!(before.account_pending_count, 2);
    let b_before = before
        .devices
        .iter()
        .find(|d| d.device_id == node_b.device_id())
        .expect("device B row");
    assert_eq!(b_before.route, VaultSyncRoute::None);
    assert_eq!(b_before.last_sync, None);
    assert_eq!(b_before.pending_count, 2);

    // Sync via account mailbox -> B reports route=Account, lastSync=Some, pendingCount=0.
    node_a.sync_now().await.expect("A syncs to account");
    let after = {
        let mailbox = Arc::clone(&node_a.mailbox);
        let key_c = key.clone();
        let shared_c = Arc::clone(&shared);
        let d_id = node_d.device_id();
        tokio::task::spawn_blocking(move || {
            mailbox
                .status_report(
                    true,
                    Some(&key_c),
                    Some(shared_c.as_ref()),
                    &[DirectDeviceStatus {
                        host_id: "host-d".into(),
                        display_label: "Direct Box D".into(),
                        device_id: Some(d_id),
                        online: true,
                        last_sync_at_ms: Some(1_700_000_000_000),
                        pending_count: 0,
                        last_error: None,
                    }],
                )
                .expect("status after sync")
        })
        .await
        .unwrap()
    };
    let b_after = after
        .devices
        .iter()
        .find(|d| d.device_id == node_b.device_id())
        .expect("device B row");
    assert_eq!(b_after.route, VaultSyncRoute::Account);
    assert!(b_after.last_sync.is_some());
    assert_eq!(b_after.pending_count, 0);

    // Device D has BOTH direct and account sync active -> route=Both.
    let d_after = after
        .devices
        .iter()
        .find(|d| d.device_id == node_d.device_id())
        .expect("device D row");
    assert_eq!(d_after.route, VaultSyncRoute::Both);
    assert!(d_after.last_sync.is_some());
    assert_eq!(d_after.pending_count, 0);

    // Add 1 more local item without syncing -> account pending count increments to 1!
    node_a.add_item(&make_login_item(
        ItemId::new(),
        "Item 3",
        "u3",
        "s3",
        "https://3.test",
    ));
    let pending_one = node_a
        .sync
        .vault_account_sync_status()
        .await
        .expect("daemon vault_account_sync_status");
    assert_eq!(pending_one.account_pending_count, 1);
    let b_pending = pending_one
        .devices
        .iter()
        .find(|d| d.device_id == node_b.device_id())
        .expect("device B row");
    assert_eq!(b_pending.route, VaultSyncRoute::Account);
    assert_eq!(b_pending.pending_count, 1);

    // With accountSync OFF and direct link on D -> D reports route=Direct!
    node_a
        .sync
        .set_vault_account_sync(false)
        .await
        .expect("turn account sync off");
    let direct_only = {
        let mailbox = Arc::clone(&node_a.mailbox);
        let key_c = key.clone();
        let shared_c = Arc::clone(&shared);
        let d_id = node_d.device_id();
        tokio::task::spawn_blocking(move || {
            mailbox
                .status_report(
                    true,
                    Some(&key_c),
                    Some(shared_c.as_ref()),
                    &[DirectDeviceStatus {
                        host_id: "host-d".into(),
                        display_label: "Direct Box D".into(),
                        device_id: Some(d_id),
                        online: true,
                        last_sync_at_ms: Some(1_700_000_000_500),
                        pending_count: 3,
                        last_error: None,
                    }],
                )
                .expect("direct only status")
        })
        .await
        .unwrap()
    };
    assert!(!direct_only.account_sync_enabled);
    let d_direct = direct_only
        .devices
        .iter()
        .find(|d| d.device_id == node_d.device_id())
        .expect("device D row");
    assert_eq!(d_direct.route, VaultSyncRoute::Direct);
    assert_eq!(d_direct.last_sync, Some(1_700_000_000_500));
    assert_eq!(d_direct.pending_count, 3);
}

#[test]
fn blind_hmac_record_ids_are_deterministic_domain_separated_and_rotate_with_key() {
    let key1 = SyncKey::generate();
    let key2 = SyncKey::generate();
    let sample = "6f1a3b2c-0000-4000-8000-000000000001";

    let item_id = vault_item_record_id(&key1, sample);
    let dev_id = vault_device_record_id(&key1, sample);
    let chunk_id = vault_chunk_record_id(&key1, sample, "abcd", 0);
    let policy_id = vault_policy_record_id(&key1);

    assert_eq!(item_id.len(), 64);
    assert_eq!(dev_id.len(), 64);
    assert_eq!(chunk_id.len(), 64);
    assert_eq!(policy_id.len(), 64);
    assert_eq!(item_id, vault_item_record_id(&key1, sample));
    assert_ne!(item_id, dev_id);
    assert_ne!(item_id, chunk_id);
    assert_ne!(item_id, policy_id);
    assert_ne!(dev_id, policy_id);
    assert_ne!(item_id, vault_item_record_id(&key2, sample));
    assert!(!item_id.contains("6f1a3b2c"));
    assert!(REMOVE_MACHINE_CONFIRM_TEXT.contains("not uploaded will be lost"));
}

#[tokio::test(flavor = "multi_thread")]
async fn parked_undecryptable_record_is_never_overwritten_on_server() {
    let server = TestAccountServer::start().await;
    let token = server.session("park-user");

    let node_a = MachineNode::new("park-a", &server.url, &token);
    let node_b = MachineNode::new("park-b", &server.url, &token);
    // B trusts A (so A's signature verifies on B), while A does NOT have B enrolled yet (so A
    // seals ONLY to A!).
    node_b.enroll_peer(&node_a);

    let item_id = ItemId::new();
    let secret_item = make_login_item(
        item_id.clone(),
        "A Only For Now",
        "a",
        "only-a-can-open",
        "https://parked.test",
    );
    node_a.add_item(&secret_item);

    // Share the account sync key via recovery secret so B can pull the outer `vault` record even
    // though B is NOT an age recipient of the inner `SyncItemRecord`.
    let enabled = node_a.enable_sync().await;
    let recovery = enabled["recoverySecret"]
        .as_str()
        .expect("recovery secret")
        .to_string();
    node_a.sync_now().await.expect("A sync");

    let key = node_a.current_sync_key("park-user").unwrap();
    let blind_id = vault_item_record_id(&key, &item_id.to_string());
    let server_a = Arc::clone(&node_a.server);
    let blind_id_1 = blind_id.clone();
    let before = tokio::task::spawn_blocking(move || {
        server_a
            .record(VAULT_COLLECTION, &blind_id_1)
            .unwrap()
            .expect("server has A's record")
    })
    .await
    .unwrap();

    node_b
        .sync
        .handle_sync_op(BrowserSyncOp::Recover { secret: recovery })
        .await
        .expect("B recovers sync key");
    node_b.sync_now().await.expect("B pulls and parks record");

    // B parked the undecryptable record and MUST NOT have overwritten A's server record!
    assert!(node_b.parked_ids().contains(&item_id.to_string()));
    let server_a2 = Arc::clone(&node_a.server);
    let after = tokio::task::spawn_blocking(move || {
        server_a2
            .record(VAULT_COLLECTION, &blind_id)
            .unwrap()
            .expect("server still has record")
    })
    .await
    .unwrap();
    assert_eq!(
        after.version, before.version,
        "B must never overwrite a parked undecryptable server record"
    );
    assert_eq!(after.ciphertext, before.ciphertext);
}

struct RecordingPolicyHook {
    outbound: Mutex<Option<SealedVaultPolicyRecord>>,
    received: Mutex<Vec<SealedVaultPolicyRecord>>,
}

impl VaultPolicyHook for RecordingPolicyHook {
    fn export_sealed_policy(
        &self,
        _home: &Path,
        _store: &Store<'_>,
        _identity: &Identity,
    ) -> Result<Option<SealedVaultPolicyRecord>, String> {
        Ok(self.outbound.lock().unwrap().clone())
    }

    fn apply_sealed_policy(
        &self,
        _home: &Path,
        _store: &mut Store<'_>,
        _identity: &Identity,
        policy: &SealedVaultPolicyRecord,
    ) -> Result<bool, String> {
        self.received.lock().unwrap().push(policy.clone());
        Ok(true)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn policy_hook_syncs_sealed_policy_without_plaintext_leak() {
    let server = TestAccountServer::start().await;
    let token = server.session("policy-user");

    let node_a = MachineNode::new("pol-a", &server.url, &token);
    let node_b = MachineNode::new("pol-b", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b]);

    let sealed_policy = SealedVaultPolicyRecord {
        recipient_device_ids: vec![node_a.device_id(), node_b.device_id()],
        signer_device_id: node_a.device_id(),
        payload_b64: BASE64.encode(b"opaque-age-sealed-policy-bytes"),
        signature_b64: BASE64.encode([7u8; 64]),
    };
    let hook_a = Arc::new(RecordingPolicyHook {
        outbound: Mutex::new(Some(sealed_policy.clone())),
        received: Mutex::new(Vec::new()),
    });
    let hook_b = Arc::new(RecordingPolicyHook {
        outbound: Mutex::new(None),
        received: Mutex::new(Vec::new()),
    });
    node_a.mailbox.set_policy_hook(Some(hook_a));
    node_b
        .mailbox
        .set_policy_hook(Some(Arc::clone(&hook_b) as Arc<dyn VaultPolicyHook>));

    node_a.enable_sync().await;
    node_a.sync_now().await.expect("A uploads sealed policy");
    node_b.sync_now().await.expect("B pulls sealed policy");

    let received = hook_b.received.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].payload_b64, sealed_policy.payload_b64);
    assert_eq!(received[0].signer_device_id, node_a.device_id());
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_between_rotate_sync_key_and_reupload_all_never_seals_to_revoked_device() {
    let server = TestAccountServer::start().await;
    let token = server.session("crash-window-user");

    let node_a = MachineNode::new("cw-a", &server.url, &token);
    let node_b = MachineNode::new("cw-b", &server.url, &token);
    let node_c = MachineNode::new("cw-c", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b, &node_c]);

    node_a.enable_sync().await;
    node_a.sync_now().await.expect("A sync");
    node_b.sync_now().await.expect("B sync");
    node_c.sync_now().await.expect("C sync");

    // A removes C, pausing right BEFORE `ReuploadAll` (simulating a crash right after
    // `RotateSyncKey` uploaded `keys/{B}`).
    let paused = {
        let mailbox_a = Arc::clone(&node_a.mailbox);
        let ctx_a = node_a.sync_context();
        let c_id = node_c.device_id();
        tokio::task::spawn_blocking(move || {
            mailbox_a.remove_machine_with_stop_before(
                &ctx_a,
                &c_id,
                false,
                Some(RemovalRotationStep::ReuploadAll),
            )
        })
        .await
        .unwrap()
        .expect("pause before ReuploadAll")
    };
    assert!(paused.rotation_pending);
    assert_eq!(paused.step, RemovalRotationStep::ReuploadAll);

    // Before A finishes `ReuploadAll`, B runs a full real `sync_once` (adopting K2 and calling
    // `engine::share_key`). Because A published its signed `Device` revocation intro under K2
    // BEFORE uploading `keys/{B}`, B MUST apply C's revocation and MUST NEVER upload `keys/{C}`.
    node_b
        .sync_now()
        .await
        .expect("B syncs during crash window");
    assert!(
        node_b.is_device_revoked(&node_c.device_id()),
        "B must learn C is revoked from A's intro published under K2 before keys/{{B}}"
    );
    let server_check = Arc::clone(&node_b.server);
    let c_id = node_c.device_id();
    let sealed_for_c = tokio::task::spawn_blocking(move || server_check.record("keys", &c_id))
        .await
        .unwrap()
        .expect("server record lookup");
    assert!(
        sealed_for_c.is_none(),
        "B must NEVER seal or upload K2 to revoked device C during RotateSyncKey->ReuploadAll window"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn peer_with_vault_account_sync_disabled_never_seals_new_key_to_revoked_device() {
    let server = TestAccountServer::start().await;
    let token = server.session("vault-off-user");

    let node_a = MachineNode::new("vo-a", &server.url, &token);
    let node_b = MachineNode::new("vo-b", &server.url, &token);
    let node_c = MachineNode::new("vo-c", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b, &node_c]);

    // Turn vault.accountSync OFF on B while browser sync stays enabled on B.
    node_b
        .mailbox
        .set_account_sync_enabled(None, None, false)
        .expect("B disables vault account sync");

    node_a.enable_sync().await;
    node_a.sync_now().await.expect("A sync");
    node_b.sync_now().await.expect("B sync");
    node_c.sync_now().await.expect("C sync");

    // A removes C and completes unified rotation.
    node_a
        .sync
        .remove_machine(&node_c.device_id(), false)
        .await
        .expect("A removes C");

    // B (with vault.accountSync = false!) adopts K2 and runs real `sync_once` -> `share_key`.
    // The revocation fence inside `share_key` MUST still pull & apply A's revocation intro and
    // NEVER upload `keys/{C}`.
    node_b
        .sync_now()
        .await
        .expect("B syncs with vault.accountSync=false");
    assert!(
        node_b.is_device_revoked(&node_c.device_id()),
        "B must apply revocation even when vault.accountSync is disabled"
    );
    let server_check = Arc::clone(&node_b.server);
    let c_id = node_c.device_id();
    let sealed_for_c = tokio::task::spawn_blocking(move || server_check.record("keys", &c_id))
        .await
        .unwrap()
        .expect("server record lookup");
    assert!(
        sealed_for_c.is_none(),
        "peer with vault.accountSync=false must NEVER seal K2 to revoked device C"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reset_key_pulls_revocations_before_rotating_and_never_seals_to_revoked_device() {
    let server = TestAccountServer::start().await;
    let token = server.session("reset-fence-user");

    let node_a = MachineNode::new("rf-a", &server.url, &token);
    let node_b = MachineNode::new("rf-b", &server.url, &token);
    let node_c = MachineNode::new("rf-c", &server.url, &token);
    enroll_mutual(&[&node_a, &node_b, &node_c]);

    node_a.enable_sync().await;
    node_a.sync_now().await.expect("A sync");
    node_b.sync_now().await.expect("B sync");
    node_c.sync_now().await.expect("C sync");

    // A revokes C locally and pushes its revocation intro under K1; B has NOT pulled yet.
    {
        let mut store = open_authorized_store(&node_a.vault_home, &node_a.identity).unwrap();
        let guard = WriterLock::acquire(&node_a.vault_home).unwrap();
        let audit = Audit::open(
            &node_a.vault_home,
            &node_a.identity,
            NonZeroU64::new(1_048_576).unwrap(),
        )
        .unwrap();
        let presence = ScriptedPresence::new([Ok(PresenceMethod::Scripted)]);
        let vctx = VaultSyncContext {
            home: &node_a.vault_home,
            identity: &node_a.identity,
            presence: &presence,
            presence_timeout: Duration::from_secs(1),
        };
        crate::vault::device_sync::remove_device(
            &mut store,
            &audit,
            &guard,
            &vctx,
            &node_c.device_id(),
        )
        .expect("A revokes C locally");
    }
    node_a
        .sync_now()
        .await
        .expect("A pushes revocation under K1");
    assert!(!node_b.is_device_revoked(&node_c.device_id()));

    // B triggers `BrowserSyncOp::ResetKey` (`keys::reset_key`) followed by `sync_now`.
    // `reset_key` MUST pull and apply A's revocation BEFORE `put_key` wipes K1 records,
    // and `sync_now` MUST NEVER upload `keys/{C}` under the new key!
    node_b
        .sync
        .handle_sync_op(BrowserSyncOp::ResetKey)
        .await
        .expect("B resets sync key");
    assert!(
        node_b.is_device_revoked(&node_c.device_id()),
        "reset_key must pull & apply peer revocations BEFORE put_key wipes the server"
    );

    node_b.sync_now().await.expect("B syncs after reset_key");
    let server_check = Arc::clone(&node_b.server);
    let c_id = node_c.device_id();
    let sealed_for_c = tokio::task::spawn_blocking(move || server_check.record("keys", &c_id))
        .await
        .unwrap()
        .expect("server record lookup");
    assert!(
        sealed_for_c.is_none(),
        "reset_key + sync_once must NEVER seal the replacement key to revoked device C"
    );
}
