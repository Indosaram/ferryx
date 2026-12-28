//! Daemon-context browser sync & library tests (NO `AppHandle` anywhere).
//!
//! Exercises:
//! * Two isolated daemon instances syncing over a real in-process `ferryx-account` HTTP server
//!   with `"longPoll"` enabled (tab opened on daemon A arrives on daemon B via long-poll).
//! * Old app + new daemon: attached app without `browserSyncV1` and `appSeen: old` with running
//!   app both pause daemon sync, close `BrowserLibrary`, release `<data>/browser/sync.lock`,
//!   preserve a bookmark pulled right before the app saves, and reload from disk + pull the
//!   daemon-only cursor before pushing once the app leaves.
//! * Unknown collection on the feed advances the cursor (no tight long-poll loop), records
//!   `first_unseen_seq`, and replays from `first_unseen_seq - 1` when a newer build knows it.
//! * Tab record skipped by an old app (which advanced `state.sqlite` cursor past it) is STILL
//!   applied via the daemon-only cursor in `registry.sqlite` and merges with concurrent local edits.
//! * Explicit `disable` persists `sync_opt_out` across daemon restarts (never auto-rejoins).
//! * `keyId` change clears daemon cursor + `sync_mirror` and re-uploads local records that no
//!   other device had pulled.
//! * Auto-join rules: auto-joins when all 4 conditions hold, refuses a different account
//!   (`accountMismatch`), stays `needsKey` when unapproved or no key exists, and works locally
//!   when signed out (`signedOut`) or server down (`offline`).
//! * `browserSyncV1` capability negotiation (separate from `browserRegistryV1`), app sync loop
//!   suppression when daemon advertises `browserSyncV1`, all 15 daemon `BrowserLibrary` ops, and
//!   `ferryx-cli browser sync <status|enable|recover|now|disable>` secret redaction rules.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use ferryx_browser::browser::library::bookmarks::{BookmarkStore, BAR_ROOT};
use ferryx_browser::browser::sync::model::{
    SharedBrowserState, SharedSyncBatch, SharedTabSection, SHARED_TABS,
};
use ferryx_browser::browser::sync::shared_merge::ProjectedBrowserView;
use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use keyferryx_core::store::{Device, UnixSeconds};
use tokio::sync::broadcast;

use crate::account::browser_sync::{
    SyncChange, SyncChanges, SyncMeta, SyncWriteBatch, SyncWriteResult,
};
use crate::browser::sync::crypto::{seal_record, SyncKey, KEY_LEN};
use crate::browser::sync::lock::SyncLockFile;
use crate::browser::sync::state::{SyncConfig, SyncState};
use crate::browser::sync::transport::{
    HttpSyncServer, KeyBroker, KeySlot, SyncServer, WriteFailure,
};
use crate::browser::sync::{DaemonSyncMeta, DaemonSyncMirrorEntry, SharedSyncBackend, SyncError};
use crate::daemon::browser_registry::BrowserRegistryService;
use crate::daemon::browser_sync::{
    DaemonBookmarksView, DaemonBrowserSyncService, LoopTimings, SyncProviders,
};
use crate::daemon::protocol::{
    AppSeenState, BrowserLibraryOp, BrowserRegistryOp, BrowserRegistryTabSection,
    BrowserSyncLifecycleState, BrowserSyncOp, DaemonRemoteEvent, OptionalPatch,
    BROWSER_SYNC_PAUSED_OLD_APP_CODE, DAEMON_EVENT_BROWSER_REGISTRY_CHANGED,
};
use crate::ipc::error::IpcErrorCode;
use crate::vault::browser_sync_keys::{seal_for_devices, unseal, SealedSyncKey};
use ferryx_account::mailer::FileMailer;
use ferryx_account::service::{router, AccountState};
use ferryx_account::store::{now_secs, random_token, token_hash, SessionRecord, UserRecord};

#[derive(Default)]
struct TestVault {
    members: Mutex<Vec<Arc<Identity>>>,
}

impl TestVault {
    fn devices(&self) -> Vec<Device> {
        self.members
            .lock()
            .unwrap()
            .iter()
            .map(|identity| Device {
                device_id: identity.device_id(),
                x25519_recipient: identity.recipient(),
                ed25519_pub: identity.verifying_key().to_bytes(),
                name: "device".into(),
                added_at: UnixSeconds::new(1),
                revoked_at: None,
            })
            .collect()
    }
}

struct TestBroker {
    identity: Arc<Identity>,
    vault: Arc<TestVault>,
}

impl KeyBroker for TestBroker {
    fn device_id(&self) -> Result<String, SyncError> {
        Ok(self.identity.device_id().to_string())
    }

    fn seal(&self, account_id: &str, key: &SyncKey) -> Result<Vec<SealedSyncKey>, SyncError> {
        seal_for_devices(
            &self.identity,
            &self.vault.devices(),
            account_id,
            &key.key_id(),
            key.bytes(),
        )
        .map_err(|error| SyncError::Vault(error.to_string()))
    }

    fn unseal(&self, account_id: &str, sealed: &SealedSyncKey) -> Result<SyncKey, SyncError> {
        let key = unseal(&self.identity, &self.vault.devices(), account_id, sealed)
            .map_err(|error| SyncError::Vault(error.to_string()))?;
        Ok(SyncKey::from_bytes(*key))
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

struct TestAccountServer {
    _dir: tempfile::TempDir,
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
        let dir = tempfile::tempdir().unwrap();
        let mailer = Arc::new(FileMailer::with_dir(dir.path().join("mail")));
        let state = Arc::new(AccountState::new(dir.path(), "https://relay.test", mailer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = router(state.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            _dir: dir,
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
            .unwrap();
        token
    }
}

struct DaemonSyncNode {
    _dir: tempfile::TempDir,
    data_dir: std::path::PathBuf,
    registry: Arc<BrowserRegistryService>,
    sync: Arc<DaemonBrowserSyncService>,
    events_tx: broadcast::Sender<DaemonRemoteEvent>,
    key_slot: Arc<MemoryKeySlot>,
    identity: Arc<Identity>,
}

impl DaemonSyncNode {
    fn new(
        server_url: String,
        token: String,
        vault: &Arc<TestVault>,
        in_vault: bool,
        timings: LoopTimings,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let identity = Arc::new(load_for_broker(&MemoryStore::default(), DeviceId::new()).unwrap());
        if in_vault {
            vault.members.lock().unwrap().push(Arc::clone(&identity));
        }
        let key_slot = Arc::new(MemoryKeySlot::default());
        let (registry, sync, events_tx) = Self::build_at(
            data_dir.clone(),
            server_url,
            token,
            Arc::clone(&identity),
            Arc::clone(vault),
            Arc::clone(&key_slot),
            timings,
        );
        Self {
            _dir: dir,
            data_dir,
            registry,
            sync,
            events_tx,
            key_slot,
            identity,
        }
    }

    fn build_at(
        data_dir: std::path::PathBuf,
        server_url: String,
        token: String,
        identity: Arc<Identity>,
        vault: Arc<TestVault>,
        key_slot: Arc<MemoryKeySlot>,
        timings: LoopTimings,
    ) -> (
        Arc<BrowserRegistryService>,
        Arc<DaemonBrowserSyncService>,
        broadcast::Sender<DaemonRemoteEvent>,
    ) {
        let (events_tx, _) = broadcast::channel::<DaemonRemoteEvent>(128);
        let device_id = identity.device_id().to_string();
        let registry = Arc::new(BrowserRegistryService::with_broadcast(
            data_dir.clone(),
            Some(device_id),
            events_tx.clone(),
        ));
        let server: Arc<dyn SyncServer> =
            Arc::new(HttpSyncServer::new(&server_url, &token).unwrap());
        let broker: Arc<dyn KeyBroker> = Arc::new(TestBroker { identity, vault });
        let providers = SyncProviders {
            server_factory: Arc::new(move || Ok((Arc::clone(&server), server_url.clone()))),
            broker_factory: Arc::new(move || Arc::clone(&broker)),
            key_slot_factory: Arc::new(move |_| Arc::clone(&key_slot) as Arc<dyn KeySlot>),
            signed_in_probe: Arc::new(|| true),
            old_app_running_probe: Arc::new(|| false),
            shared_override: None,
            timings,
        };
        let sync = Arc::new(DaemonBrowserSyncService::with_providers(
            data_dir,
            Arc::clone(&registry),
            events_tx.clone(),
            providers,
        ));
        (registry, sync, events_tx)
    }

    fn subscribe(&self) -> broadcast::Receiver<DaemonRemoteEvent> {
        self.events_tx.subscribe()
    }

    async fn projected(&self) -> ProjectedBrowserView {
        self.registry.read_projected().await.unwrap().1
    }
}

fn fast_timings() -> LoopTimings {
    LoopTimings {
        long_poll_wait_ms: 5_000,
        local_push_debounce: Duration::from_millis(20),
        poll_fallback_interval: Duration::from_millis(200),
        first_backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(400),
        lock_retry_interval: Duration::from_millis(20),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_daemons_sync_tabs_over_long_poll_without_app_handle() {
    let server = TestAccountServer::start().await;
    let token = server.session("alice");
    let vault = Arc::new(TestVault::default());

    let daemon_a = DaemonSyncNode::new(
        server.url.clone(),
        token.clone(),
        &vault,
        true,
        fast_timings(),
    );
    let daemon_b = DaemonSyncNode::new(
        server.url.clone(),
        token.clone(),
        &vault,
        true,
        fast_timings(),
    );

    // Daemon A enables sync (creating the account key) and shares the sealed key to Daemon B.
    let enable_reply = daemon_a
        .sync
        .handle_sync_op(BrowserSyncOp::Enable {
            device_name: "DaemonA".into(),
            show_secret: false,
            adopt_different_account: false,
        })
        .await
        .unwrap();
    assert_eq!(enable_reply["outcome"], "created");
    assert!(
        enable_reply.get("recoverySecret").is_none(),
        "recovery secret must not be returned when show_secret is false"
    );
    daemon_a.sync.sync_now().await.unwrap();

    // Daemon B has never enabled explicitly, but meets all 4 auto-join conditions:
    // (1) account has key, (2) approved vault device can unseal, (3) not opted out, (4) fresh account.
    // Starting both background loops auto-joins B and keeps B parked on a long-poll!
    let mut events_b = daemon_b.subscribe();
    daemon_a.sync.start_background_loop();
    daemon_b.sync.start_background_loop();

    // Wait for Daemon B to auto-join and reach Synced with longPoll active.
    let joined = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = daemon_b.sync.status().await.unwrap();
            if status.state == BrowserSyncLifecycleState::Synced && status.long_poll_supported {
                return status;
            }
            let _ = tokio::time::timeout(Duration::from_millis(50), events_b.recv()).await;
        }
    })
    .await
    .expect("daemon B should auto-join and enter long-poll Synced state");
    assert!(joined.enabled && joined.has_key && joined.long_poll_supported);

    // Open a shared tab on Daemon A via `registry.apply` (NO AppHandle anywhere!).
    daemon_a
        .registry
        .apply(
            vec![BrowserRegistryOp::OpenTab {
                tab_id: Some("tab-live-1".into()),
                space_id: None,
                profile_id: None,
                section: BrowserRegistryTabSection::Pinned,
                folder_id: None,
                rank: None,
                url: "https://longpoll.example/hello".into(),
                title: "Hello Long Poll".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            }],
            None,
        )
        .await
        .unwrap();

    // Daemon A pushes after debounce; Daemon B wakes from parked long-poll and emits
    // `browserRegistryChanged`, converging its registry to contain `tab-live-1`.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let proj = daemon_b.projected().await;
            if proj.tabs.iter().any(|tab| tab.tab_id == "tab-live-1") {
                return;
            }
            if let Ok(Ok(ev)) =
                tokio::time::timeout(Duration::from_millis(100), events_b.recv()).await
            {
                if ev.event == DAEMON_EVENT_BROWSER_REGISTRY_CHANGED {
                    let proj = daemon_b.projected().await;
                    if proj.tabs.iter().any(|tab| tab.tab_id == "tab-live-1") {
                        return;
                    }
                }
            }
        }
    })
    .await
    .expect("tab opened on daemon A must arrive on daemon B via long-poll");

    let proj_b = daemon_b.projected().await;
    let tab = proj_b
        .tabs
        .iter()
        .find(|t| t.tab_id == "tab-live-1")
        .unwrap();
    assert_eq!(tab.url, "https://longpoll.example/hello");
    assert_eq!(tab.title, "Hello Long Poll");
    assert_eq!(tab.section, SharedTabSection::Pinned);

    // Also verify Daemon A wrote the legacy per-device `tabs` record for one release.
    let remote_tabs_val = daemon_b
        .sync
        .handle_sync_op(BrowserSyncOp::RemoteTabs)
        .await
        .unwrap();
    let remote_tabs = remote_tabs_val.as_array().unwrap();
    assert!(
        remote_tabs.iter().any(|device| {
            device["spaces"].as_array().is_some_and(|spaces| {
                spaces.iter().any(|space| {
                    space["tabs"].as_array().is_some_and(|tabs| {
                        tabs.iter()
                            .any(|t| t["url"] == "https://longpoll.example/hello")
                    })
                })
            })
        }),
        "legacy per-device tabs record must still be written for one release: {remote_tabs_val}"
    );

    daemon_a.sync.shutdown().await;
    daemon_b.sync.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_steady_stream_of_local_wakes_does_not_hold_a_push_back() {
    let server = TestAccountServer::start().await;
    let token = server.session("alice");
    let vault = Arc::new(TestVault::default());
    // The long poll outlives the test, so only the debounce can end A's wait.
    let timings = LoopTimings {
        long_poll_wait_ms: 25_000,
        local_push_debounce: Duration::from_millis(200),
        ..fast_timings()
    };
    let node = || DaemonSyncNode::new(server.url.clone(), token.clone(), &vault, true, timings);
    let (daemon_a, daemon_b) = (node(), node());
    daemon_a
        .sync
        .handle_sync_op(BrowserSyncOp::Enable {
            device_name: "DaemonA".into(),
            show_secret: false,
            adopt_different_account: false,
        })
        .await
        .unwrap();
    daemon_a.sync.sync_now().await.unwrap();

    let mut events_b = daemon_b.subscribe();
    daemon_a.sync.start_background_loop();
    daemon_b.sync.start_background_loop();
    let waker = Arc::clone(&daemon_a.sync);
    let wakes = tokio::spawn(async move {
        loop {
            waker.notify_local_change();
            tokio::task::yield_now().await;
        }
    });

    // Each tab opens once the one before has arrived, so A is waiting on its long poll again.
    for tab_id in ["tab-1", "tab-2", "tab-3"] {
        daemon_a
            .registry
            .apply(
                vec![BrowserRegistryOp::OpenTab {
                    tab_id: Some(tab_id.into()),
                    space_id: None,
                    profile_id: None,
                    section: BrowserRegistryTabSection::Today,
                    folder_id: None,
                    rank: None,
                    url: "https://wakes.example/".into(),
                    title: tab_id.into(),
                    favicon_url: None,
                    engine_hint: None,
                    origin_machine_id: None,
                    origin_workspace_key: None,
                    page_state: None,
                    is_private: false,
                }],
                None,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !daemon_b
                .projected()
                .await
                .tabs
                .iter()
                .any(|tab| tab.tab_id == tab_id)
            {
                let _ = events_b.recv().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{tab_id} must reach daemon B while A keeps being woken"));
    }
    wakes.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn old_app_pauses_daemon_closes_library_releases_lock_and_reloads_on_exit() {
    let server = TestAccountServer::start().await;
    let token = server.session("old-app-user");
    let vault = Arc::new(TestVault::default());

    let daemon_remote = DaemonSyncNode::new(
        server.url.clone(),
        token.clone(),
        &vault,
        true,
        fast_timings(),
    );
    let daemon_local = DaemonSyncNode::new(
        server.url.clone(),
        token.clone(),
        &vault,
        true,
        fast_timings(),
    );

    // Remote enables sync and adds a bookmark that local pulls before the old app runs.
    daemon_remote
        .sync
        .handle_sync_op(BrowserSyncOp::Enable {
            device_name: "Remote".into(),
            show_secret: false,
            adopt_different_account: false,
        })
        .await
        .unwrap();
    daemon_remote
        .sync
        .handle_library_op(BrowserLibraryOp::BookmarkAdd {
            title: "PulledBeforeOldApp".into(),
            url: "https://pulled-before.example/".into(),
            parent_id: None,
        })
        .await
        .unwrap();
    daemon_remote.sync.sync_now().await.unwrap();

    // Local starts loop, auto-joins, pulls `PulledBeforeOldApp`, and holds `sync.lock` + open library.
    let mut events_local = daemon_local.subscribe();
    daemon_local.sync.start_background_loop();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = daemon_local.sync.status().await.unwrap();
            if status.state == BrowserSyncLifecycleState::Synced && status.lock_held {
                let bm = daemon_local
                    .sync
                    .handle_library_op(BrowserLibraryOp::BookmarksGet)
                    .await
                    .unwrap();
                let view: DaemonBookmarksView = serde_json::from_value(bm).unwrap();
                if view
                    .tree
                    .bookmarks
                    .iter()
                    .any(|b| b.title == "PulledBeforeOldApp")
                {
                    return;
                }
            }
            let _ = tokio::time::timeout(Duration::from_millis(100), events_local.recv()).await;
        }
    })
    .await
    .expect("daemon_local should pull bookmark and hold sync.lock");
    assert!(daemon_local.sync.library().is_open());

    // 1. An older desktop app WITHOUT `browserSyncV1` attaches.
    let old_app_guard = daemon_local.sync.on_desktop_attached(false).await;
    assert!(daemon_local.sync.is_paused());
    assert!(
        !daemon_local.sync.library().is_open(),
        "daemon must close BrowserLibrary while old app is attached"
    );
    assert!(
        !daemon_local.sync.holds_sync_lock(),
        "daemon must release sync.lock while old app is attached"
    );
    let status = daemon_local.sync.status().await.unwrap();
    assert_eq!(status.state, BrowserSyncLifecycleState::PausedOldApp);
    assert!(status.paused_by_old_app);

    // Verify the old app process can now take `<data>/browser/sync.lock` and write a bookmark
    // directly to `bookmarks.json`, keeping `PulledBeforeOldApp` intact!
    let old_app_lock = SyncLockFile::try_acquire(&daemon_local.data_dir)
        .unwrap()
        .expect("old app must be able to acquire sync.lock while daemon is paused");
    {
        let (mut store, _) =
            BookmarkStore::open(BookmarkStore::default_path(&daemon_local.data_dir));
        assert!(
            store
                .tree()
                .bookmarks
                .iter()
                .any(|b| b.title == "PulledBeforeOldApp"),
            "bookmark pulled before old app attached must be on disk"
        );
        store
            .add_bookmark("AddedByOldApp", "https://old-app.example/", BAR_ROOT)
            .unwrap();
        store.save().unwrap();
    }

    // While paused, daemon library ops refuse cleanly rather than racing the old app.
    let paused_err = daemon_local
        .sync
        .handle_library_op(BrowserLibraryOp::BookmarksGet)
        .await
        .unwrap_err();
    assert_eq!(
        paused_err.code,
        IpcErrorCode::Custom(BROWSER_SYNC_PAUSED_OLD_APP_CODE.into())
    );

    // While the old app runs, remote also writes a new shared tab to the server.
    daemon_remote
        .registry
        .apply(
            vec![BrowserRegistryOp::OpenTab {
                tab_id: Some("tab-while-old-app".into()),
                space_id: None,
                profile_id: None,
                section: BrowserRegistryTabSection::Today,
                folder_id: None,
                rank: None,
                url: "https://remote-during-old-app.example/".into(),
                title: "Remote During Old App".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            }],
            None,
        )
        .await
        .unwrap();
    daemon_remote.sync.sync_now().await.unwrap();

    // Old app releases `sync.lock` and disconnects!
    drop(old_app_lock);
    old_app_guard.detach().await;
    assert!(!daemon_local.sync.is_paused());

    // After old app leaves: daemon reloads `BrowserLibrary` from disk (keeping BOTH bookmarks!),
    // reacquires `sync.lock`, pulls `tab-while-old-app` via daemon cursor, and pushes `AddedByOldApp`.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let proj = daemon_local.projected().await;
            let status = daemon_local.sync.status().await.unwrap();
            if status.lock_held && proj.tabs.iter().any(|t| t.tab_id == "tab-while-old-app") {
                return;
            }
            let _ = tokio::time::timeout(Duration::from_millis(100), events_local.recv()).await;
        }
    })
    .await
    .expect("daemon should reload, reacquire lock, and pull daemon cursor after old app leaves");

    let reloaded: DaemonBookmarksView = serde_json::from_value(
        daemon_local
            .sync
            .handle_library_op(BrowserLibraryOp::BookmarksGet)
            .await
            .unwrap(),
    )
    .unwrap();
    let titles: Vec<&str> = reloaded
        .tree
        .bookmarks
        .iter()
        .map(|b| b.title.as_str())
        .collect();
    assert!(titles.contains(&"PulledBeforeOldApp"), "{titles:?}");
    assert!(titles.contains(&"AddedByOldApp"), "{titles:?}");

    // 2. Also verify `appSeen: old` with that app running pauses daemon sync & closes library.
    daemon_local
        .registry
        .set_app_seen(AppSeenState::Old)
        .await
        .unwrap();
    daemon_local.sync.set_old_app_process_running(true).await;
    assert!(daemon_local.sync.is_paused());
    assert!(!daemon_local.sync.library().is_open());
    assert!(!daemon_local.sync.holds_sync_lock());

    daemon_local.sync.set_old_app_process_running(false).await;
    assert!(!daemon_local.sync.is_paused());

    daemon_local.sync.shutdown().await;
    daemon_remote.sync.shutdown().await;
}

/// Custom SyncServer returning an encrypted record in an unknown collection (`"futureVault"`),
/// counting how many times `changes()` is invoked to prove there is NO tight loop!
struct UnknownCollectionServer {
    account_id: String,
    key_id: String,
    changes: Vec<SyncChange>,
    cursor: i64,
    changes_calls: AtomicUsize,
}

impl SyncServer for UnknownCollectionServer {
    fn meta(&self) -> Result<SyncMeta, SyncError> {
        Ok(SyncMeta {
            account_id: self.account_id.clone(),
            key_id: Some(self.key_id.clone()),
            cursor: self.cursor,
            used_bytes: 0,
            record_count: self.changes.len() as u64,
            quota_bytes: 1_000_000,
            quota_records: 1_000,
            devices: Vec::new(),
            features: vec!["longPoll".into()],
        })
    }

    fn put_key(&self, _: Option<&str>, _: &str) -> Result<SyncMeta, SyncError> {
        unreachable!()
    }

    fn put_device(&self, _: &str, _: &str) -> Result<(), SyncError> {
        Ok(())
    }

    fn delete_device(&self, _: &str) -> Result<(), SyncError> {
        Ok(())
    }

    fn delete_all(&self) -> Result<(), SyncError> {
        Ok(())
    }

    fn changes(&self, since: i64, _limit: usize) -> Result<SyncChanges, SyncError> {
        self.changes_calls.fetch_add(1, Ordering::AcqRel);
        let matching: Vec<SyncChange> = self
            .changes
            .iter()
            .filter(|c| c.seq > since)
            .cloned()
            .collect();
        Ok(SyncChanges {
            changes: matching,
            cursor: self.cursor.max(since),
            more: false,
        })
    }

    fn record(&self, _: &str, _: &str) -> Result<Option<SyncChange>, SyncError> {
        Ok(None)
    }

    fn write(&self, _: &str, _: &SyncWriteBatch) -> Result<SyncWriteResult, WriteFailure> {
        Ok(SyncWriteResult {
            cursor: self.cursor,
            written: Vec::new(),
        })
    }
}

/// Wraps `BrowserRegistryService` to simulate a newer build that recognizes `"futureVault"`.
struct FutureBuildBackend {
    inner: Arc<BrowserRegistryService>,
    extra_collection: String,
    applied: Arc<Mutex<Vec<(String, String, i64, Vec<u8>)>>>,
}

impl SharedSyncBackend for FutureBuildBackend {
    fn load_daemon_sync_meta(&self) -> Result<DaemonSyncMeta, SyncError> {
        SharedSyncBackend::load_daemon_sync_meta(self.inner.as_ref())
    }
    fn sync_key_id_or_reset(&self, key_id: &str) -> Result<bool, SyncError> {
        SharedSyncBackend::sync_key_id_or_reset(self.inner.as_ref(), key_id)
    }
    fn get_mirror(
        &self,
        collection: &str,
        record_id: &str,
    ) -> Result<Option<(i64, String)>, SyncError> {
        SharedSyncBackend::get_mirror(self.inner.as_ref(), collection, record_id)
    }
    fn set_mirror(
        &self,
        collection: &str,
        record_id: &str,
        version: i64,
        hash: &str,
        updated_at: i64,
    ) -> Result<(), SyncError> {
        SharedSyncBackend::set_mirror(
            self.inner.as_ref(),
            collection,
            record_id,
            version,
            hash,
            updated_at,
        )
    }
    fn commit_daemon_pull(
        &self,
        mirrors: &[DaemonSyncMirrorEntry],
        new_cursor: i64,
        newly_unseen: &BTreeMap<String, i64>,
        replayed_collections: &[String],
    ) -> Result<(), SyncError> {
        SharedSyncBackend::commit_daemon_pull(
            self.inner.as_ref(),
            mirrors,
            new_cursor,
            newly_unseen,
            replayed_collections,
        )
    }
    fn record_daemon_sync_time(&self, synced_at_ms: i64) -> Result<(), SyncError> {
        SharedSyncBackend::record_daemon_sync_time(self.inner.as_ref(), synced_at_ms)
    }
    fn read_shared_state(&self) -> Result<SharedBrowserState, SyncError> {
        SharedSyncBackend::read_shared_state(self.inner.as_ref())
    }
    fn merge_remote_batch(&self, batch: &SharedSyncBatch, now: i64) -> Result<bool, SyncError> {
        SharedSyncBackend::merge_remote_batch(self.inner.as_ref(), batch, now)
    }
    fn reconcile_stale_offline_pull(
        &self,
        remote: &SharedBrowserState,
        last_sync_at: i64,
        now: i64,
    ) -> Result<(bool, SharedSyncBatch), SyncError> {
        SharedSyncBackend::reconcile_stale_offline_pull(
            self.inner.as_ref(),
            remote,
            last_sync_at,
            now,
        )
    }
    fn prune_expired_tombstones(&self, now: i64) -> Result<usize, SyncError> {
        SharedSyncBackend::prune_expired_tombstones(self.inner.as_ref(), now)
    }
    fn extra_known_collections(&self) -> Vec<String> {
        vec![self.extra_collection.clone()]
    }
    fn apply_extra_record(
        &self,
        collection: &str,
        id: &str,
        version: i64,
        plaintext: &[u8],
    ) -> Result<bool, SyncError> {
        self.applied.lock().unwrap().push((
            collection.to_string(),
            id.to_string(),
            version,
            plaintext.to_vec(),
        ));
        Ok(true)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_collection_advances_cursor_without_looping_and_replays_when_known() {
    let dir = tempfile::tempdir().unwrap();
    let key = SyncKey::generate();
    let key_id = key.key_id();
    let account_id = "acct-unknown".to_string();

    let payload = br#"{"secretItem":"v1"}"#.to_vec();
    let ciphertext = BASE64.encode(seal_record(&key, "futureVault", "item-1", 1, &payload));
    let server = Arc::new(UnknownCollectionServer {
        account_id: account_id.clone(),
        key_id: key_id.clone(),
        changes: vec![SyncChange {
            collection: "futureVault".into(),
            id: "item-1".into(),
            version: 1,
            seq: 12,
            ciphertext,
        }],
        cursor: 12,
        changes_calls: AtomicUsize::new(0),
    });

    let state = SyncState::open(&SyncState::default_path(dir.path())).unwrap();
    state
        .set_config(&SyncConfig {
            enabled: true,
            account_id: account_id.clone(),
            account_origin: "https://account.test".into(),
            key_id: key_id.clone(),
            cursor: 0,
            device_id: "dev-1".into(),
            device_name: "Dev1".into(),
            last_sync_at: None,
        })
        .unwrap();

    let key_slot = Arc::new(MemoryKeySlot::default());
    key_slot.store(&account_id, &key).unwrap();
    let vault = Arc::new(TestVault::default());
    let identity = Arc::new(load_for_broker(&MemoryStore::default(), DeviceId::new()).unwrap());
    let broker: Arc<dyn KeyBroker> = Arc::new(TestBroker {
        identity,
        vault: Arc::clone(&vault),
    });

    let (events_tx, _) = broadcast::channel(32);
    let registry = Arc::new(BrowserRegistryService::with_broadcast(
        dir.path().to_path_buf(),
        Some("dev-1".into()),
        events_tx.clone(),
    ));
    let server_dyn: Arc<dyn SyncServer> = server.clone();
    let slot_for_build1 = Arc::clone(&key_slot);
    let broker_for_build1 = Arc::clone(&broker);
    let build1 = DaemonBrowserSyncService::with_providers(
        dir.path().to_path_buf(),
        Arc::clone(&registry),
        events_tx.clone(),
        SyncProviders {
            server_factory: Arc::new(move || {
                Ok((Arc::clone(&server_dyn), "https://account.test".into()))
            }),
            broker_factory: Arc::new(move || Arc::clone(&broker_for_build1)),
            key_slot_factory: Arc::new(move |_| Arc::clone(&slot_for_build1) as Arc<dyn KeySlot>),
            signed_in_probe: Arc::new(|| true),
            old_app_running_probe: Arc::new(|| false),
            shared_override: None,
            timings: fast_timings(),
        },
    );

    // Build 1 does NOT know `"futureVault"`: cursor STILL advances to 12 and records first_unseen_seq=12.
    let r1 = build1.sync_now().await.unwrap().unwrap();
    assert_eq!(r1.undecryptable, 0);
    let meta1 = registry.daemon_sync_meta().await.unwrap();
    assert_eq!(meta1.daemon_cursor, 12);
    assert_eq!(meta1.unseen_collection_seq.get("futureVault"), Some(&12));
    assert_eq!(state.config().unwrap().cursor, 12);
    assert_eq!(server.changes_calls.load(Ordering::Acquire), 1);

    // A second cycle queries since=12 and gets 0 changes (NO tight loop!).
    let r2 = build1.sync_now().await.unwrap().unwrap();
    assert_eq!(r2.pulled, 0);
    assert_eq!(server.changes_calls.load(Ordering::Acquire), 2);
    assert_eq!(
        registry
            .daemon_sync_meta()
            .await
            .unwrap()
            .unseen_collection_seq
            .get("futureVault"),
        Some(&12)
    );

    // Now Build 2 knows `"futureVault"`: it replays from seq 11 (`12 - 1`), applies item-1,
    // writes its mirror entry, and clears `"futureVault"` from `unseen_collection_seq`.
    let applied = Arc::new(Mutex::new(Vec::new()));
    let future_backend: Arc<dyn SharedSyncBackend> = Arc::new(FutureBuildBackend {
        inner: Arc::clone(&registry),
        extra_collection: "futureVault".into(),
        applied: Arc::clone(&applied),
    });
    let server_dyn2: Arc<dyn SyncServer> = server.clone();
    let build2 = DaemonBrowserSyncService::with_providers(
        dir.path().to_path_buf(),
        Arc::clone(&registry),
        events_tx,
        SyncProviders {
            server_factory: Arc::new(move || {
                Ok((Arc::clone(&server_dyn2), "https://account.test".into()))
            }),
            broker_factory: Arc::new(move || Arc::clone(&broker)),
            key_slot_factory: Arc::new(move |_| Arc::clone(&key_slot) as Arc<dyn KeySlot>),
            signed_in_probe: Arc::new(|| true),
            old_app_running_probe: Arc::new(|| false),
            shared_override: Some(future_backend),
            timings: fast_timings(),
        },
    );

    let r3 = build2.sync_now().await.unwrap().unwrap();
    assert_eq!(r3.pulled, 1);
    let applied_rows = applied.lock().unwrap();
    assert_eq!(applied_rows.len(), 1);
    assert_eq!(applied_rows[0].0, "futureVault");
    assert_eq!(applied_rows[0].1, "item-1");
    assert_eq!(applied_rows[0].2, 1);
    assert_eq!(applied_rows[0].3, payload);
    drop(applied_rows);

    let meta2 = registry.daemon_sync_meta().await.unwrap();
    assert_eq!(meta2.daemon_cursor, 12);
    assert!(
        !meta2.unseen_collection_seq.contains_key("futureVault"),
        "replayed collection must be cleared from unseen_collection_seq"
    );
    assert!(registry
        .get_sync_mirror("futureVault", "item-1")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn tab_skipped_by_old_app_still_applies_via_daemon_cursor_and_merges_concurrent_edit() {
    let server = TestAccountServer::start().await;
    let token = server.session("merge-user");
    let vault = Arc::new(TestVault::default());

    let daemon_a = DaemonSyncNode::new(
        server.url.clone(),
        token.clone(),
        &vault,
        true,
        fast_timings(),
    );
    let daemon_b = DaemonSyncNode::new(
        server.url.clone(),
        token.clone(),
        &vault,
        true,
        fast_timings(),
    );

    // Enable both and converge on an initial shared tab `tab-1` in `space-default`.
    daemon_a
        .sync
        .handle_sync_op(BrowserSyncOp::Enable {
            device_name: "A".into(),
            show_secret: false,
            adopt_different_account: false,
        })
        .await
        .unwrap();
    daemon_a
        .registry
        .apply(
            vec![
                BrowserRegistryOp::CreateSpace {
                    space_id: Some("space-work".into()),
                    name: "Work".into(),
                    color: "#224466".into(),
                    icon: None,
                    profile_id: None,
                    rank: None,
                },
                BrowserRegistryOp::OpenTab {
                    tab_id: Some("tab-1".into()),
                    space_id: Some("space-default".into()),
                    profile_id: None,
                    section: BrowserRegistryTabSection::Today,
                    folder_id: None,
                    rank: None,
                    url: "https://start.example/".into(),
                    title: "Start".into(),
                    favicon_url: None,
                    engine_hint: None,
                    origin_machine_id: None,
                    origin_workspace_key: None,
                    page_state: None,
                    is_private: false,
                },
            ],
            None,
        )
        .await
        .unwrap();
    daemon_a.sync.sync_now().await.unwrap();
    daemon_b.sync.sync_now().await.unwrap();
    assert_eq!(daemon_b.projected().await.tabs.len(), 1);

    // Daemon B moves `tab-1` to `space-work` (placement edit) and uploads it!
    daemon_b
        .registry
        .apply(
            vec![BrowserRegistryOp::MoveTab {
                tab_id: "tab-1".into(),
                space_id: Some("space-work".into()),
                profile_id: None,
                section: Some(BrowserRegistryTabSection::Pinned),
                folder_id: OptionalPatch::Keep,
                rank: None,
            }],
            None,
        )
        .await
        .unwrap();
    daemon_b.sync.sync_now().await.unwrap();
    let server_cursor_after_b = daemon_b
        .registry
        .daemon_sync_meta()
        .await
        .unwrap()
        .daemon_cursor;

    // Simulate an OLD app on machine A advancing `state.sqlite`'s `config.cursor` PAST B's
    // `sharedTabs` record (skipping `sharedTabs` because old builds don't know it!), while
    // `registry.sqlite`'s `daemon_cursor` stayed behind!
    {
        let state_a = SyncState::open(&SyncState::default_path(&daemon_a.data_dir)).unwrap();
        let mut cfg = state_a.config().unwrap();
        assert!(cfg.cursor < server_cursor_after_b);
        cfg.cursor = server_cursor_after_b;
        state_a.set_config(&cfg).unwrap();
    }
    let daemon_cursor_before = daemon_a
        .registry
        .daemon_sync_meta()
        .await
        .unwrap()
        .daemon_cursor;
    assert!(
        daemon_cursor_before < server_cursor_after_b,
        "registry.sqlite daemon_cursor must still be behind server cursor"
    );

    // Machine A also makes a concurrent local CONTENT edit on `tab-1` (navigating URL).
    daemon_a
        .registry
        .apply(
            vec![BrowserRegistryOp::NavigateTab {
                tab_id: "tab-1".into(),
                url: "https://navigated-on-a.example/".into(),
                title: Some("Navigated On A".into()),
                favicon_url: OptionalPatch::Keep,
                page_state: OptionalPatch::Keep,
                engine_hint: OptionalPatch::Keep,
            }],
            None,
        )
        .await
        .unwrap();

    // Daemon A runs `sync_now`: pulls from `daemon_cursor` (NOT `state.sqlite` cursor!) BEFORE
    // pushing, so B's move to `space-work`/Pinned AND A's navigation BOTH survive!
    daemon_a.sync.sync_now().await.unwrap();
    daemon_b.sync.sync_now().await.unwrap();

    let proj_a = daemon_a.projected().await;
    let proj_b = daemon_b.projected().await;
    let tab_a = proj_a.tabs.iter().find(|t| t.tab_id == "tab-1").unwrap();
    let tab_b = proj_b.tabs.iter().find(|t| t.tab_id == "tab-1").unwrap();
    assert_eq!(tab_a.space_id, "space-work");
    assert_eq!(tab_a.section, SharedTabSection::Pinned);
    assert_eq!(tab_a.url, "https://navigated-on-a.example/");
    assert_eq!(tab_b.space_id, "space-work");
    assert_eq!(tab_b.section, SharedTabSection::Pinned);
    assert_eq!(tab_b.url, "https://navigated-on-a.example/");
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_disable_persists_opt_out_across_daemon_restart() {
    let server = TestAccountServer::start().await;
    let token = server.session("optout-user");
    let vault = Arc::new(TestVault::default());

    let daemon_other = DaemonSyncNode::new(
        server.url.clone(),
        token.clone(),
        &vault,
        true,
        fast_timings(),
    );
    let daemon_a = DaemonSyncNode::new(
        server.url.clone(),
        token.clone(),
        &vault,
        true,
        fast_timings(),
    );

    // Other device enables sync and shares key so auto-join WOULD normally trigger on daemon_a.
    daemon_other
        .sync
        .handle_sync_op(BrowserSyncOp::Enable {
            device_name: "Other".into(),
            show_secret: false,
            adopt_different_account: false,
        })
        .await
        .unwrap();
    daemon_other.sync.sync_now().await.unwrap();

    // Daemon A auto-joins cleanly first.
    daemon_a.sync.sync_now().await.unwrap();
    assert_eq!(
        daemon_a.sync.status().await.unwrap().state,
        BrowserSyncLifecycleState::Synced
    );

    // Owner explicitly disables sync on Daemon A.
    daemon_a
        .sync
        .handle_sync_op(BrowserSyncOp::Disable {
            delete_server_data: false,
        })
        .await
        .unwrap();
    let status_disabled = daemon_a.sync.status().await.unwrap();
    assert_eq!(status_disabled.state, BrowserSyncLifecycleState::Disabled);
    assert!(status_disabled.opted_out);
    assert!(!status_disabled.enabled);

    // Simulate daemon restart: close registry and spin up a fresh DaemonBrowserSyncService on
    // the exact same `data_dir` (even with the approved vault identity and server key still ready!).
    let data_dir = daemon_a.data_dir.clone();
    let identity = Arc::clone(&daemon_a.identity);
    let key_slot = Arc::clone(&daemon_a.key_slot);
    daemon_a.sync.shutdown().await;
    daemon_a.registry.close_for_handover().await;

    let (restarted_registry, restarted_sync, _) = DaemonSyncNode::build_at(
        data_dir,
        server.url.clone(),
        token.clone(),
        identity,
        Arc::clone(&vault),
        key_slot,
        fast_timings(),
    );
    restarted_registry.open_for_serving(false).await.unwrap();

    // Sync cycle on restarted daemon MUST NOT auto-rejoin because `sync_opt_out == true`.
    let report = restarted_sync.sync_now().await.unwrap();
    assert!(report.is_none(), "opted-out daemon must not auto-rejoin");
    let status_after_restart = restarted_sync.status().await.unwrap();
    assert_eq!(
        status_after_restart.state,
        BrowserSyncLifecycleState::Disabled
    );
    assert!(status_after_restart.opted_out);
    assert!(!status_after_restart.enabled);

    daemon_other.sync.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn key_id_change_clears_daemon_cursor_and_mirror_and_reuploads_unpulled_records() {
    let server = TestAccountServer::start().await;
    let token = server.session("rotate-user");
    let vault = Arc::new(TestVault::default());

    let daemon_a = DaemonSyncNode::new(
        server.url.clone(),
        token.clone(),
        &vault,
        true,
        fast_timings(),
    );
    let daemon_b = DaemonSyncNode::new(
        server.url.clone(),
        token.clone(),
        &vault,
        true,
        fast_timings(),
    );

    // Daemon A enables sync and uploads a local shared tab that NO other device pulls!
    daemon_a
        .sync
        .handle_sync_op(BrowserSyncOp::Enable {
            device_name: "A".into(),
            show_secret: false,
            adopt_different_account: false,
        })
        .await
        .unwrap();
    daemon_a
        .registry
        .apply(
            vec![BrowserRegistryOp::OpenTab {
                tab_id: Some("tab-only-on-a".into()),
                space_id: None,
                profile_id: None,
                section: BrowserRegistryTabSection::Favorite,
                folder_id: None,
                rank: None,
                url: "https://unpulled.example/".into(),
                title: "Never Pulled Before Rotation".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            }],
            None,
        )
        .await
        .unwrap();
    daemon_a.sync.sync_now().await.unwrap();
    // Second sync pulls Daemon A's own committed seqs so `daemon_cursor` advances past 0
    // (write_all intentionally does not advance cursor so concurrent peer writes are never skipped).
    daemon_a.sync.sync_now().await.unwrap();
    let meta_before = daemon_a.registry.daemon_sync_meta().await.unwrap();
    assert!(meta_before.daemon_cursor > 0);
    let old_key_id = meta_before.daemon_key_id.clone().unwrap();
    assert!(daemon_a
        .registry
        .get_sync_mirror(SHARED_TABS, "tab-only-on-a")
        .await
        .unwrap()
        .is_some());

    // Reset the account's key on Daemon A (wipes all server blobs and changes `keyId`!).
    let new_secret_val = daemon_a
        .sync
        .handle_sync_op(BrowserSyncOp::ResetKey)
        .await
        .unwrap();
    let new_secret = new_secret_val.as_str().unwrap().to_string();
    assert!(new_secret.starts_with("FXS1-"));

    // Verify `daemon_cursor` reset to 0 and `sync_mirror` cleared on the new `keyId`!
    let meta_after_reset = daemon_a.registry.daemon_sync_meta().await.unwrap();
    assert_eq!(meta_after_reset.daemon_cursor, 0);
    assert_ne!(
        meta_after_reset.daemon_key_id.as_deref(),
        Some(old_key_id.as_str())
    );
    assert!(daemon_a
        .registry
        .get_sync_mirror(SHARED_TABS, "tab-only-on-a")
        .await
        .unwrap()
        .is_none());

    // Sync Daemon A: it re-uploads `tab-only-on-a` under the new key!
    let upload_report = daemon_a.sync.sync_now().await.unwrap().unwrap();
    assert!(upload_report.uploaded >= 1, "{upload_report:?}");

    // Daemon B (which never had `tab-only-on-a` before rotation!) joins under the new key
    // and receives `tab-only-on-a` cleanly!
    daemon_b.sync.sync_now().await.unwrap();
    let proj_b = daemon_b.projected().await;
    assert!(
        proj_b
            .tabs
            .iter()
            .any(|t| t.tab_id == "tab-only-on-a" && t.url == "https://unpulled.example/"),
        "re-uploaded tab must arrive on daemon B under the rotated key"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_join_handles_needs_key_account_mismatch_signed_out_and_offline_locally() {
    let server = TestAccountServer::start().await;
    let token_alice = server.session("alice");
    let token_bob = server.session("bob");
    let vault = Arc::new(TestVault::default());

    // 1. Account has NO sync key yet -> auto-join MUST stay `NeedsKey` (never creates a key silently).
    let no_key_node = DaemonSyncNode::new(
        server.url.clone(),
        token_alice.clone(),
        &vault,
        true,
        fast_timings(),
    );
    assert!(no_key_node.sync.sync_now().await.unwrap().is_none());
    assert_eq!(
        no_key_node.sync.status().await.unwrap().state,
        BrowserSyncLifecycleState::NeedsKey
    );

    // Alice enables on `no_key_node` so the account now has a sync key.
    no_key_node
        .sync
        .handle_sync_op(BrowserSyncOp::Enable {
            device_name: "AliceFirst".into(),
            show_secret: false,
            adopt_different_account: false,
        })
        .await
        .unwrap();
    no_key_node.sync.sync_now().await.unwrap();

    // 2. Unapproved device (NOT in vault) -> stays `NeedsKey`!
    let unapproved = DaemonSyncNode::new(
        server.url.clone(),
        token_alice.clone(),
        &vault,
        false,
        fast_timings(),
    );
    assert!(unapproved.sync.sync_now().await.unwrap().is_none());
    assert_eq!(
        unapproved.sync.status().await.unwrap().state,
        BrowserSyncLifecycleState::NeedsKey
    );

    // 3. Different account (`bob` signing into data dir owned by `alice`) -> refuses with `AccountMismatch`!
    let bob_server: Arc<dyn SyncServer> =
        Arc::new(HttpSyncServer::new(&server.url, &token_bob).unwrap());
    let bob_url = server.url.clone();
    let bob_identity = Arc::clone(&no_key_node.identity);
    let bob_vault = Arc::clone(&vault);
    let bob_slot = Arc::clone(&no_key_node.key_slot);
    let bob_view = DaemonBrowserSyncService::with_providers(
        no_key_node.data_dir.clone(),
        Arc::clone(&no_key_node.registry),
        no_key_node.events_tx.clone(),
        SyncProviders {
            server_factory: Arc::new(move || Ok((Arc::clone(&bob_server), bob_url.clone()))),
            broker_factory: Arc::new(move || {
                Arc::new(TestBroker {
                    identity: Arc::clone(&bob_identity),
                    vault: Arc::clone(&bob_vault),
                }) as Arc<dyn KeyBroker>
            }),
            key_slot_factory: Arc::new(move |_| Arc::clone(&bob_slot) as Arc<dyn KeySlot>),
            signed_in_probe: Arc::new(|| true),
            old_app_running_probe: Arc::new(|| false),
            shared_override: None,
            timings: fast_timings(),
        },
    );
    assert!(bob_view.sync_now().await.unwrap().is_none());
    let mismatch_status = bob_view.status().await.unwrap();
    assert_eq!(
        mismatch_status.state,
        BrowserSyncLifecycleState::AccountMismatch
    );
    assert_eq!(
        mismatch_status.previous_account_id.as_deref(),
        Some("alice")
    );
    // Explicit Enable without `adopt_different_account` refuses and asks first!
    let err = bob_view
        .handle_sync_op(BrowserSyncOp::Enable {
            device_name: "BobBox".into(),
            show_secret: false,
            adopt_different_account: false,
        })
        .await
        .unwrap_err();
    assert_eq!(
        err.code,
        IpcErrorCode::Custom(SyncError::AccountChanged.code().into())
    );
    // Explicit Enable WITH `adopt_different_account: true` switches cleanly!
    let adopted = bob_view
        .handle_sync_op(BrowserSyncOp::Enable {
            device_name: "BobBox".into(),
            show_secret: false,
            adopt_different_account: true,
        })
        .await
        .unwrap();
    assert_eq!(adopted["outcome"], "created");
    assert_eq!(bob_view.status().await.unwrap().account_id, "bob");

    // 4. Signed out -> state `SignedOut`, local bookmarks/history/registry still work!
    let signed_out_dir = tempfile::tempdir().unwrap();
    let (tx_out, _) = broadcast::channel(16);
    let reg_out = Arc::new(BrowserRegistryService::with_broadcast(
        signed_out_dir.path().to_path_buf(),
        Some("dev-out".into()),
        tx_out.clone(),
    ));
    let signed_out = DaemonBrowserSyncService::with_providers(
        signed_out_dir.path().to_path_buf(),
        Arc::clone(&reg_out),
        tx_out,
        SyncProviders {
            server_factory: Arc::new(|| Err(SyncError::NotSignedIn)),
            broker_factory: Arc::new({
                let vault = Arc::clone(&vault);
                let id = Arc::clone(&no_key_node.identity);
                move || {
                    Arc::new(TestBroker {
                        identity: Arc::clone(&id),
                        vault: Arc::clone(&vault),
                    }) as Arc<dyn KeyBroker>
                }
            }),
            key_slot_factory: Arc::new(|_| Arc::new(MemoryKeySlot::default()) as Arc<dyn KeySlot>),
            signed_in_probe: Arc::new(|| false),
            old_app_running_probe: Arc::new(|| false),
            shared_override: None,
            timings: fast_timings(),
        },
    );
    assert!(signed_out.sync_now().await.unwrap().is_none());
    assert_eq!(
        signed_out.status().await.unwrap().state,
        BrowserSyncLifecycleState::SignedOut
    );
    signed_out
        .handle_library_op(BrowserLibraryOp::BookmarkAdd {
            title: "Works Signed Out".into(),
            url: "https://local-signed-out.example/".into(),
            parent_id: None,
        })
        .await
        .unwrap();

    // 5. Server down (network failure) -> state `Offline`, local bookmarks/history/registry still work!
    let offline_dir = tempfile::tempdir().unwrap();
    let (tx_off, _) = broadcast::channel(16);
    let reg_off = Arc::new(BrowserRegistryService::with_broadcast(
        offline_dir.path().to_path_buf(),
        Some("dev-off".into()),
        tx_off.clone(),
    ));
    let offline = DaemonBrowserSyncService::with_providers(
        offline_dir.path().to_path_buf(),
        Arc::clone(&reg_off),
        tx_off,
        SyncProviders {
            server_factory: Arc::new(|| Err(SyncError::Network("connection refused".into()))),
            broker_factory: Arc::new({
                let vault = Arc::clone(&vault);
                let id = Arc::clone(&no_key_node.identity);
                move || {
                    Arc::new(TestBroker {
                        identity: Arc::clone(&id),
                        vault: Arc::clone(&vault),
                    }) as Arc<dyn KeyBroker>
                }
            }),
            key_slot_factory: Arc::new(|_| Arc::new(MemoryKeySlot::default()) as Arc<dyn KeySlot>),
            signed_in_probe: Arc::new(|| true),
            old_app_running_probe: Arc::new(|| false),
            shared_override: None,
            timings: fast_timings(),
        },
    );
    assert!(offline.sync_now().await.is_err());
    assert_eq!(
        offline.status().await.unwrap().state,
        BrowserSyncLifecycleState::Offline
    );
    offline
        .handle_library_op(BrowserLibraryOp::BookmarkAdd {
            title: "Works Offline".into(),
            url: "https://local-offline.example/".into(),
            parent_id: None,
        })
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn daemon_wire_browser_sync_v1_capability_all_library_ops_and_cli_secret_rules() {
    use std::os::unix::fs::PermissionsExt;

    use ferryx_browser::browser::library::bookmarks::ImportedBookmark;
    use ferryx_browser::browser::library::history::{HistoryEntry, ImportedVisit};
    use serde_json::{json, Map};

    use crate::browser::sync::now_ms;
    use crate::cli::browser_sync::{execute_browser_sync_cli, BrowserSyncCliCommand};
    use crate::daemon::browser_sync::{DaemonBrowserSyncStatus, DaemonLegacyMigration};
    use crate::daemon::client::DaemonClient;
    use crate::daemon::protocol::{BROWSER_REGISTRY_CAPABILITY, BROWSER_SYNC_CAPABILITY};
    use crate::daemon::server::DaemonServer;

    let account = TestAccountServer::start().await;
    let token = account.session("cli-user");
    let vault = Arc::new(TestVault::default());
    let identity = Arc::new(load_for_broker(&MemoryStore::default(), DeviceId::new()).unwrap());
    vault.members.lock().unwrap().push(Arc::clone(&identity));
    let key_slot = Arc::new(MemoryKeySlot::default());

    let root = tempfile::Builder::new()
        .prefix("fx-bsync")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let data_dir = root.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let socket = root.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();

    let mut server = DaemonServer::new_with_paths(
        Some(data_dir.join("config.json")),
        Some(data_dir.join("auth.json")),
    );
    let registry = Arc::clone(server.browser_registry());
    let server_http: Arc<dyn SyncServer> =
        Arc::new(HttpSyncServer::new(&account.url, &token).unwrap());
    let account_url = account.url.clone();
    let broker: Arc<dyn KeyBroker> = Arc::new(TestBroker {
        identity: Arc::clone(&identity),
        vault: Arc::clone(&vault),
    });
    let (ev_tx, _) = broadcast::channel::<DaemonRemoteEvent>(64);
    let custom_sync = Arc::new(DaemonBrowserSyncService::with_providers(
        data_dir.clone(),
        registry,
        ev_tx,
        SyncProviders {
            server_factory: Arc::new(move || Ok((Arc::clone(&server_http), account_url.clone()))),
            broker_factory: Arc::new(move || Arc::clone(&broker)),
            key_slot_factory: Arc::new(move |_| Arc::clone(&key_slot) as Arc<dyn KeySlot>),
            signed_in_probe: Arc::new(|| true),
            old_app_running_probe: Arc::new(|| false),
            shared_override: None,
            timings: fast_timings(),
        },
    ));
    server.set_browser_sync_for_test(Arc::clone(&custom_sync));
    let server = Arc::new(server);

    let serving = Arc::clone(&server);
    let accept_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let serving = Arc::clone(&serving);
            tokio::spawn(async move { serving.handle_client(stream).await });
        }
    });

    let client = DaemonClient::new_with_socket(socket.clone());

    // 1. Daemon advertises BOTH `browserRegistryV1` and `browserSyncV1` separately.
    assert!(client
        .supports_capability(BROWSER_REGISTRY_CAPABILITY)
        .await
        .unwrap());
    assert!(client.has_browser_sync().await.unwrap());

    // 2. Desktop app attaching WITH `browserSyncV1` does NOT pause daemon sync!
    let (_events, daemon_caps) = client
        .subscribe_remote_events_with_capabilities(vec![BROWSER_SYNC_CAPABILITY.to_string()])
        .await
        .unwrap();
    assert!(daemon_caps.iter().any(|c| c == BROWSER_SYNC_CAPABILITY));
    assert!(!custom_sync.is_paused());

    // 3. CLI `enable` WITHOUT `--show-secret` MUST NOT print the recovery secret!
    let enable_hidden = execute_browser_sync_cli(
        &client,
        BrowserSyncCliCommand::Enable {
            device_name: Some("CliBox".into()),
            show_secret: false,
            replace_account: false,
            json: false,
        },
    )
    .await
    .unwrap();
    assert!(
        !enable_hidden.contains("FXS1-"),
        "enable without --show-secret must NEVER print recovery secret: {enable_hidden}"
    );

    // CLI `enable --show-secret` DOES print the recovery secret!
    let enable_shown = execute_browser_sync_cli(
        &client,
        BrowserSyncCliCommand::Enable {
            device_name: Some("CliBox".into()),
            show_secret: true,
            replace_account: false,
            json: false,
        },
    )
    .await
    .unwrap();
    assert!(
        enable_shown.contains("FXS1-"),
        "enable --show-secret must print recovery secret: {enable_shown}"
    );
    let recovery_secret = enable_shown
        .lines()
        .find_map(|line| line.strip_prefix("recoverySecret: "))
        .expect("recoverySecret line present with --show-secret")
        .trim()
        .to_string();

    // CLI `status`, `now`, `disable`.
    let status_text =
        execute_browser_sync_cli(&client, BrowserSyncCliCommand::Status { json: false })
            .await
            .unwrap();
    assert!(status_text.contains("enabled: true"), "{status_text}");

    let now_text = execute_browser_sync_cli(&client, BrowserSyncCliCommand::Now { json: false })
        .await
        .unwrap();
    assert!(now_text.contains("Browser sync complete"), "{now_text}");

    // 4. Exercise daemon-owned BrowserLibrary commands over the daemon wire.
    let added = client
        .browser_library_call(BrowserLibraryOp::BookmarkAdd {
            title: "Daemon Bookmark".into(),
            url: "https://daemon-lib.example/".into(),
            parent_id: None,
        })
        .await
        .unwrap();
    let bm_id = added["id"].as_str().unwrap().to_string();

    let folder = client
        .browser_library_call(BrowserLibraryOp::BookmarkFolderCreate {
            name: "Folder1".into(),
            parent_id: None,
        })
        .await
        .unwrap();
    let folder_id = folder["id"].as_str().unwrap().to_string();

    let updated: DaemonBookmarksView = serde_json::from_value(
        client
            .browser_library_call(BrowserLibraryOp::BookmarkUpdate {
                id: bm_id.clone(),
                title: Some("Renamed Bookmark".into()),
                url: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(updated.tree.bookmarks[0].title, "Renamed Bookmark");

    let moved: DaemonBookmarksView = serde_json::from_value(
        client
            .browser_library_call(BrowserLibraryOp::BookmarkMove {
                id: bm_id.clone(),
                parent_id: folder_id.clone(),
                index: Some(0),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(moved.tree.bookmarks[0].parent_id, folder_id);

    let imported_bm: usize = serde_json::from_value(
        client
            .browser_library_call(BrowserLibraryOp::BookmarksImport {
                root: "other".into(),
                entries: serde_json::to_value(vec![ImportedBookmark {
                    title: "Imported".into(),
                    url: "https://imported.example/".into(),
                    folder_path: Vec::new(),
                }])
                .unwrap(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(imported_bm, 1);

    let after_del: DaemonBookmarksView = serde_json::from_value(
        client
            .browser_library_call(BrowserLibraryOp::BookmarkDelete { id: bm_id })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(after_del.tree.bookmarks.len(), 1);

    // History ops: enable, record visit, update title, list, suggest, import, migrate_legacy, delete, clear.
    client
        .browser_library_call(BrowserLibraryOp::HistorySetEnabled { enabled: true })
        .await
        .unwrap();
    client
        .browser_library_call(BrowserLibraryOp::HistoryRecordVisit {
            url: "https://history.example/".into(),
            title: Some("Hist".into()),
            visited_at: now_ms(),
        })
        .await
        .unwrap();
    client
        .browser_library_call(BrowserLibraryOp::HistoryUpdateTitle {
            url: "https://history.example/".into(),
            title: "Hist Updated".into(),
        })
        .await
        .unwrap();
    let listed: Vec<HistoryEntry> = serde_json::from_value(
        client
            .browser_library_call(BrowserLibraryOp::HistoryList {
                query: Some("Hist".into()),
                before: None,
                limit: Some(10),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title.as_deref(), Some("Hist Updated"));

    let suggested: Vec<HistoryEntry> = serde_json::from_value(
        client
            .browser_library_call(BrowserLibraryOp::HistorySuggest {
                query: "history".into(),
                limit: Some(5),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(suggested.len(), 1);

    let imported_hist: usize = serde_json::from_value(
        client
            .browser_library_call(BrowserLibraryOp::HistoryImport {
                visits: serde_json::to_value(vec![ImportedVisit {
                    url: "https://imported-visit.example/".into(),
                    title: Some("Imp".into()),
                    visited_at: now_ms(),
                    visit_count: 1,
                }])
                .unwrap(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(imported_hist, 1);

    let migrated: DaemonLegacyMigration = serde_json::from_value(
        client
            .browser_library_call(BrowserLibraryOp::HistoryMigrateLegacy {
                visits: serde_json::to_value(vec![ImportedVisit {
                    url: "https://legacy-visit.example/".into(),
                    title: Some("Leg".into()),
                    visited_at: now_ms(),
                    visit_count: 1,
                }])
                .unwrap(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(migrated.imported, 1);
    assert!(!migrated.already_migrated);

    let deleted: bool = serde_json::from_value(
        client
            .browser_library_call(BrowserLibraryOp::HistoryDelete {
                url: "https://history.example/".into(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(deleted);

    client
        .browser_library_call(BrowserLibraryOp::HistoryClear {
            from: None,
            to: None,
        })
        .await
        .unwrap();

    // Settings clocks owned by daemon.
    let mut values = Map::new();
    values.insert("homePage".into(), json!("https://daemon-home.example/"));
    let mut defaults = Map::new();
    defaults.insert("homePage".into(), json!("about:blank"));
    let synced_settings = client
        .browser_sync_call(BrowserSyncOp::PublishSettings { values, defaults })
        .await
        .unwrap();
    assert_eq!(synced_settings["homePage"], "https://daemon-home.example/");

    // CLI disable persists opt-out.
    let disabled_text = execute_browser_sync_cli(
        &client,
        BrowserSyncCliCommand::Disable {
            delete_server_data: false,
            json: false,
        },
    )
    .await
    .unwrap();
    assert!(disabled_text.contains("disabled"));

    let disabled_status: DaemonBrowserSyncStatus = serde_json::from_value(
        client
            .browser_sync_call(BrowserSyncOp::Status)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(disabled_status.opted_out);
    assert_eq!(disabled_status.state, BrowserSyncLifecycleState::Disabled);

    // CLI recover re-enables with the saved recovery secret.
    let recovered_text = execute_browser_sync_cli(
        &client,
        BrowserSyncCliCommand::Recover {
            secret: recovery_secret,
            json: false,
        },
    )
    .await
    .unwrap();
    assert!(recovered_text.contains("recovered"), "{recovered_text}");
    let recovered_status: DaemonBrowserSyncStatus = serde_json::from_value(
        client
            .browser_sync_call(BrowserSyncOp::Status)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(recovered_status.enabled && recovered_status.has_key);
    assert!(!recovered_status.opted_out);

    accept_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_without_browser_sync_v1_triggers_upgrade_required_and_app_loop_fallback() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;

    use crate::daemon::client::DaemonClient;
    use crate::daemon::protocol::{
        DaemonRequest, DaemonResponse, BROWSER_REGISTRY_CAPABILITY, BROWSER_SYNC_CAPABILITY,
        DAEMON_PROTOCOL_VERSION, HANDSHAKE_FULL_CAPABILITIES_V1,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let dir = tempfile::Builder::new()
        .prefix("fx-bold")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("old-daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let saw_browser_sync_request = Arc::new(AtomicBool::new(false));
    let saw_flag = Arc::clone(&saw_browser_sync_request);

    // Mock an older daemon that advertises `browserRegistryV1` but NOT `browserSyncV1`.
    let mock_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let saw_flag = Arc::clone(&saw_flag);
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let req: DaemonRequest = serde_json::from_str(line.trim()).unwrap();
                    line.clear();
                    let resp = match req {
                        DaemonRequest::Handshake { .. } => DaemonResponse::HandshakeOk {
                            version: DAEMON_PROTOCOL_VERSION,
                            pid: std::process::id(),
                            epoch: 1,
                            binary_path: None,
                            binary_mtime_ms: None,
                            daemon_version: Some("old".into()),
                            capabilities: vec![
                                BROWSER_REGISTRY_CAPABILITY.into(),
                                HANDSHAKE_FULL_CAPABILITIES_V1.into(),
                            ],
                            admission_time_unix_ms: None,
                        },
                        DaemonRequest::SubscribeRemoteEvents {
                            client_capabilities,
                        } => {
                            // New app talking to old daemon MUST omit clientCapabilities!
                            assert!(
                                client_capabilities.is_empty(),
                                "client must not send clientCapabilities to a daemon without browserSyncV1"
                            );
                            let mut out =
                                serde_json::to_string(&DaemonResponse::SubscribeRemoteEventsOk)
                                    .unwrap();
                            out.push('\n');
                            let _ = write_half.write_all(out.as_bytes()).await;
                            let _ = write_half.flush().await;
                            break;
                        }
                        DaemonRequest::BrowserSyncCall { .. }
                        | DaemonRequest::BrowserLibraryCall { .. } => {
                            saw_flag.store(true, Ordering::Release);
                            DaemonResponse::Error {
                                message: "Malformed request".into(),
                                code: None,
                                details: None,
                            }
                        }
                        _ => DaemonResponse::Pong,
                    };
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    let _ = write_half.write_all(out.as_bytes()).await;
                    let _ = write_half.flush().await;
                }
            });
        }
    });

    let client = DaemonClient::new_with_socket(socket);
    // Old daemon lacks `browserSyncV1`, so app MUST run its own loop!
    assert!(!client.has_browser_sync().await.unwrap());
    let (_rx, caps) = client
        .subscribe_remote_events_with_capabilities(vec![BROWSER_SYNC_CAPABILITY.to_string()])
        .await
        .unwrap();
    assert!(!caps.iter().any(|c| c == BROWSER_SYNC_CAPABILITY));

    // Client refuses locally with `DaemonUpgradeRequired` without sending `BrowserSyncCall` on wire!
    let err = client
        .browser_sync_call(BrowserSyncOp::Status)
        .await
        .unwrap_err();
    assert_eq!(err.code, IpcErrorCode::DaemonUpgradeRequired);
    let lib_err = client
        .browser_library_call(BrowserLibraryOp::BookmarksGet)
        .await
        .unwrap_err();
    assert_eq!(lib_err.code, IpcErrorCode::DaemonUpgradeRequired);
    assert!(
        !saw_browser_sync_request.load(Ordering::Acquire),
        "client must negotiate browserSyncV1 before sending requests to an older daemon"
    );

    mock_task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_now_wakes_background_loop_from_30s_backoff_and_idle_for_long_poll() {
    use std::sync::atomic::AtomicBool;

    let server = TestAccountServer::start().await;
    let token = server.session("alice-wakeup");
    let vault = Arc::new(TestVault::default());

    let timings = LoopTimings {
        long_poll_wait_ms: 5_000,
        local_push_debounce: Duration::from_millis(40),
        poll_fallback_interval: Duration::from_secs(30),
        first_backoff: Duration::from_secs(30),
        max_backoff: Duration::from_secs(60),
        lock_retry_interval: Duration::from_millis(50),
    };

    let signed_in_a = Arc::new(AtomicBool::new(false));
    let signed_in_b = Arc::new(AtomicBool::new(false));
    let fail_once_b = Arc::new(AtomicBool::new(false));

    let make_node = |signed_in: Arc<AtomicBool>, fail_once: Arc<AtomicBool>| {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let identity = Arc::new(load_for_broker(&MemoryStore::default(), DeviceId::new()).unwrap());
        vault.members.lock().unwrap().push(Arc::clone(&identity));
        let key_slot = Arc::new(MemoryKeySlot::default());
        let (events_tx, _) = broadcast::channel::<DaemonRemoteEvent>(128);
        let registry = Arc::new(BrowserRegistryService::with_broadcast(
            data_dir.clone(),
            Some(identity.device_id().to_string()),
            events_tx.clone(),
        ));
        let server_url = server.url.clone();
        let tok = token.clone();
        let signed_for_factory = Arc::clone(&signed_in);
        let signed_for_probe = Arc::clone(&signed_in);
        let fail_flag = Arc::clone(&fail_once);
        let vault_ref = Arc::clone(&vault);
        let id_ref = Arc::clone(&identity);
        let slot_ref = Arc::clone(&key_slot);
        let sync = Arc::new(DaemonBrowserSyncService::with_providers(
            data_dir.clone(),
            Arc::clone(&registry),
            events_tx.clone(),
            SyncProviders {
                server_factory: Arc::new(move || {
                    if !signed_for_factory.load(Ordering::Acquire) {
                        return Err(SyncError::NotSignedIn);
                    }
                    if fail_flag.swap(false, Ordering::AcqRel) {
                        return Err(SyncError::Network("injected startup transient".into()));
                    }
                    let http: Arc<dyn SyncServer> =
                        Arc::new(HttpSyncServer::new(&server_url, &tok)?);
                    Ok((http, server_url.clone()))
                }),
                broker_factory: Arc::new(move || {
                    Arc::new(TestBroker {
                        identity: Arc::clone(&id_ref),
                        vault: Arc::clone(&vault_ref),
                    }) as Arc<dyn KeyBroker>
                }),
                key_slot_factory: Arc::new(move |_| Arc::clone(&slot_ref) as Arc<dyn KeySlot>),
                signed_in_probe: Arc::new(move || signed_for_probe.load(Ordering::Acquire)),
                old_app_running_probe: Arc::new(|| false),
                shared_override: None,
                timings,
            },
        ));
        DaemonSyncNode {
            _dir: dir,
            data_dir,
            registry,
            sync,
            events_tx,
            key_slot,
            identity,
        }
    };

    let daemon_a = make_node(Arc::clone(&signed_in_a), Arc::new(AtomicBool::new(false)));
    let daemon_b = make_node(Arc::clone(&signed_in_b), Arc::clone(&fail_once_b));

    // Start both loops while signed out so both immediately enter `IdleWait(30s)`.
    let mut events_a = daemon_a.subscribe();
    let mut events_b = daemon_b.subscribe();
    daemon_a.sync.start_background_loop();
    daemon_b.sync.start_background_loop();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let st_a = daemon_a.sync.status().await.unwrap();
            let st_b = daemon_b.sync.status().await.unwrap();
            if st_a.lock_held
                && st_a.state == BrowserSyncLifecycleState::SignedOut
                && st_b.lock_held
                && st_b.state == BrowserSyncLifecycleState::SignedOut
            {
                return;
            }
            let _ = tokio::time::timeout(Duration::from_millis(20), events_a.recv()).await;
        }
    })
    .await
    .expect("both daemons should acquire sync.lock and settle in SignedOut IdleWait(30s)");

    // Sign in both nodes, enable A, and recover B.
    signed_in_a.store(true, Ordering::Release);
    signed_in_b.store(true, Ordering::Release);
    let enable_a = daemon_a
        .sync
        .handle_sync_op(BrowserSyncOp::Enable {
            device_name: "A".into(),
            show_secret: true,
            adopt_different_account: false,
        })
        .await
        .unwrap();
    let secret = enable_a["recoverySecret"].as_str().unwrap().to_string();
    daemon_b
        .sync
        .handle_sync_op(BrowserSyncOp::Recover { secret })
        .await
        .unwrap();
    daemon_a.sync.sync_now().await.unwrap();
    daemon_b.sync.sync_now().await.unwrap();

    // Force B's background loop to hit a transient error and enter `Backoff(30s)`.
    fail_once_b.store(true, Ordering::Release);
    daemon_b.sync.notify_account_changed();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if daemon_b.sync.status().await.unwrap().state == BrowserSyncLifecycleState::Offline {
                return;
            }
            let _ = tokio::time::timeout(Duration::from_millis(25), events_b.recv()).await;
        }
    })
    .await
    .expect("daemon B should enter Offline Backoff(30s) on transient error");

    // Calling ONLY `sync_now()` on B must succeed AND wake B's background loop out of
    // `Backoff(30s)` so it immediately parks its long-poll rather than sleeping 30s!
    daemon_b.sync.sync_now().await.unwrap();

    daemon_a
        .registry
        .apply(
            vec![BrowserRegistryOp::OpenTab {
                tab_id: Some("tab-wakeup-fast".into()),
                space_id: None,
                profile_id: None,
                section: BrowserRegistryTabSection::Pinned,
                folder_id: None,
                rank: None,
                url: "https://wakeup.example/fast".into(),
                title: "Fast Wakeup".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            }],
            None,
        )
        .await
        .unwrap();

    // Must converge on B well under 2 s (not 30 s!).
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let proj = daemon_b.projected().await;
            if proj.tabs.iter().any(|t| t.tab_id == "tab-wakeup-fast") {
                return;
            }
            let _ = tokio::time::timeout(Duration::from_millis(40), events_b.recv()).await;
        }
    })
    .await
    .expect("tab opened on A must converge on B via long-poll within 2s after sync_now()");

    daemon_a.sync.shutdown().await;
    daemon_b.sync.shutdown().await;
}
