//! Two devices syncing through a real in-process account service over HTTP.
//!
//! Each device has its own data dir (bookmarks, history, sync state), an in-memory key slot and
//! a vault broker built on real vault identities, so the sealed-key transport, the record AEAD,
//! the server's version checks and the merge all run as in production. Every sync call runs on a
//! blocking thread, as the app runs it through `run_blocking`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use keyferryx_core::store::{Device, UnixSeconds};
use serde_json::{json, Map, Value};

use super::crypto::{SyncKey, KEY_LEN};
use super::engine::sync_once;
use super::keys::{self, EnableOutcome};
use super::model::{TabEntry, TabSpace, TabsRecord};
use super::transport::{HttpSyncServer, KeyBroker, KeySlot, SyncServer, WriteFailure};
use super::{now_ms, SyncContext, SyncError};
use crate::browser::library::bookmarks::BAR_ROOT;
use crate::browser::library::BrowserLibrary;
use ferryx_account::mailer::FileMailer;
use ferryx_account::service::{router, AccountState};
use ferryx_account::store::{random_token, token_hash, SessionRecord, UserRecord};
use ferryx_foundation::util::now_secs;
use ferryx_remote_core::browser_sync::{
    SyncChange, SyncChanges, SyncMeta, SyncWriteBatch, SyncWriteResult,
};
use ferryx_vault::browser_sync_keys::{seal_for_devices, unseal, SealedSyncKey};

/// The vault's approved devices, shared by every fake broker: what SAS enrollment produces.
#[derive(Default)]
struct Vault {
    members: Mutex<Vec<Arc<Identity>>>,
}

impl Vault {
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

struct FakeBroker {
    identity: Arc<Identity>,
    vault: Arc<Vault>,
}

impl KeyBroker for FakeBroker {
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
struct MemorySlot {
    keys: Mutex<HashMap<String, [u8; KEY_LEN]>>,
}

impl KeySlot for MemorySlot {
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

/// Runs `before_write` once, just before the first upload: another device writing between this
/// device's pull and its push, which no test can time from outside a cycle.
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
    ) -> Result<ferryx_remote_core::browser_sync::SyncDeleteCollectionResult, SyncError> {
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
        let hook = self.before_write.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        self.inner.write(key_id, batch)
    }
}

struct Server {
    dir: tempfile::TempDir,
    url: String,
    state: Arc<AccountState>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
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
            .unwrap();
        token
    }

    /// Every stored ciphertext, as the operator of the service would see it.
    fn stored_blobs(&self) -> Vec<Vec<u8>> {
        let conn =
            ferryx_account::store::store_sqlite::open_sqlite_connection(self.dir.path()).unwrap();
        let mut statement = conn.prepare("SELECT ciphertext FROM sync_records").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

struct Client {
    _dir: tempfile::TempDir,
    ctx: SyncContext,
}

impl Client {
    fn new(server: &Server, token: &str, vault: &Arc<Vault>, in_vault: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let identity = Arc::new(load_for_broker(&MemoryStore::default(), DeviceId::new()).unwrap());
        if in_vault {
            vault.members.lock().unwrap().push(Arc::clone(&identity));
        }
        let ctx = SyncContext {
            data_dir: dir.path().to_path_buf(),
            library: Arc::new(BrowserLibrary::new(dir.path())),
            server: Arc::new(HttpSyncServer::new(&server.url, token).unwrap()),
            broker: Arc::new(FakeBroker {
                identity,
                vault: Arc::clone(vault),
            }),
            key_slot: Arc::new(MemorySlot::default()),
            shared: None,
        };
        Self { _dir: dir, ctx }
    }

    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&SyncContext) -> T + Send + 'static,
    ) -> T {
        let ctx = self.ctx.clone();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            tokio::task::spawn_blocking(move || f(&ctx)),
        )
        .await
        .expect("sync call timed out")
        .unwrap()
    }

    async fn enable(&self, name: &'static str, origin: String) -> EnableOutcome {
        self.run(move |ctx| keys::enable(ctx, name, &origin))
            .await
            .unwrap()
    }

    async fn sync(&self) -> super::SyncReport {
        self.run(sync_once).await.unwrap()
    }

    fn titles(&self) -> Vec<String> {
        let mut titles: Vec<String> = self
            .ctx
            .library
            .with_bookmarks(|store| {
                Ok(store
                    .tree()
                    .bookmarks
                    .iter()
                    .map(|b| b.title.clone())
                    .collect())
            })
            .unwrap();
        titles.sort();
        titles
    }

    fn history_urls(&self) -> Vec<String> {
        let mut urls: Vec<String> = self
            .ctx
            .library
            .with_history(|history| history.sync_export(0, 1000))
            .unwrap()
            .into_iter()
            .filter(|state| !state.visits.is_empty())
            .map(|state| state.url)
            .collect();
        urls.sort();
        urls
    }
}

fn settings(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.clone()))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn two_devices_share_the_key_through_the_vault_and_converge() {
    let server = Server::start().await;
    let token = server.session("alice");
    let vault = Arc::new(Vault::default());
    let laptop = Client::new(&server, &token, &vault, true);
    let desktop = Client::new(&server, &token, &vault, true);

    let EnableOutcome::Created { recovery_secret } =
        laptop.enable("Laptop", server.url.clone()).await
    else {
        panic!("the first device creates the key");
    };
    assert!(recovery_secret.starts_with("FXS1-"));

    // Local data on the laptop: a folder with a bookmark, a visit, a changed setting, tabs.
    laptop
        .ctx
        .library
        .with_bookmarks(|store| {
            let folder = store.create_folder("Work", BAR_ROOT)?;
            store.add_bookmark("Docs", "https://docs.example/", &folder.id)?;
            store.save()
        })
        .unwrap();
    laptop
        .ctx
        .library
        .with_history(|history| {
            history
                .record_visit("https://news.example/", Some("News"), now_ms(), false)
                .map(|_| ())
        })
        .unwrap();
    let laptop_state = laptop.ctx.state().unwrap();
    let defaults = settings(&[("homePage", json!("about:blank"))]);
    assert!(laptop_state
        .publish_settings(
            &settings(&[("homePage", json!("https://home.example/"))]),
            &defaults,
            now_ms()
        )
        .unwrap());
    let laptop_device = laptop_state.config().unwrap().device_id;
    laptop_state
        .publish_own_tabs(&TabsRecord {
            device_id: laptop_device.clone(),
            device_name: "Laptop".into(),
            updated_at: now_ms(),
            spaces: vec![TabSpace {
                id: "space-default".into(),
                name: "Personal".into(),
                color: "#6C8CFF".into(),
                icon: None,
                tabs: vec![TabEntry {
                    url: "https://tab.example/".into(),
                    title: "Tab".into(),
                    section: "today".into(),
                }],
            }],
            deleted: false,
        })
        .unwrap();

    // The desktop joins before the laptop has shared the key: it waits for it.
    assert_eq!(
        desktop.enable("Desktop", server.url.clone()).await,
        EnableOutcome::NeedsKey
    );
    assert_eq!(
        desktop.run(sync_once).await.unwrap_err(),
        SyncError::NeedsKey
    );

    let report = laptop.sync().await;
    assert!(report.uploaded >= 5, "{report:?}");
    assert_eq!(
        report.keys_shared, 1,
        "sealed to the one other vault device: {report:?}"
    );

    assert!(desktop.run(keys::try_sealed_copy).await.unwrap());
    let report = desktop.sync().await;
    assert!(
        report.bookmarks_changed
            && report.history_changed
            && report.settings_changed
            && report.tabs_changed
    );
    assert_eq!(desktop.titles(), vec!["Docs".to_string()]);
    let folder_names: Vec<String> = desktop
        .ctx
        .library
        .with_bookmarks(|store| {
            Ok(store
                .tree()
                .folders
                .iter()
                .map(|f| f.name.clone())
                .collect())
        })
        .unwrap();
    assert_eq!(folder_names, vec!["Work".to_string()]);
    assert_eq!(
        desktop.history_urls(),
        vec!["https://news.example/".to_string()]
    );
    let desktop_state = desktop.ctx.state().unwrap();
    assert_eq!(
        desktop_state.settings_object().unwrap()["homePage"],
        json!("https://home.example/")
    );
    let remote_tabs = desktop_state.remote_tabs().unwrap();
    assert_eq!(remote_tabs.len(), 1);
    assert_eq!(remote_tabs[0].device_id, laptop_device);
    assert_eq!(remote_tabs[0].spaces[0].tabs[0].url, "https://tab.example/");

    // A second cycle with nothing new uploads nothing: the mirror matches.
    assert_eq!(desktop.sync().await.uploaded, 0);
    assert_eq!(laptop.sync().await.uploaded, 0);

    // The server holds ciphertext only.
    let blobs = server.stored_blobs();
    assert!(!blobs.is_empty());
    for blob in &blobs {
        for secret in [
            &b"docs.example"[..],
            b"news.example",
            b"home.example",
            b"tab.example",
            b"Work",
        ] {
            assert!(
                !blob.windows(secret.len()).any(|window| window == secret),
                "plaintext leaked to the server"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_edits_conflict_merge_and_deletes_propagate() {
    let server = Server::start().await;
    let token = server.session("bob");
    let vault = Arc::new(Vault::default());
    let a = Client::new(&server, &token, &vault, true);
    let b = Client::new(&server, &token, &vault, true);
    a.enable("A", server.url.clone()).await;
    let id = a
        .ctx
        .library
        .with_bookmarks(|store| {
            let mark = store.add_bookmark("Original", "https://shared.example/", BAR_ROOT)?;
            store.add_bookmark("Doomed", "https://doomed.example/", BAR_ROOT)?;
            store.save()?;
            Ok(mark.id)
        })
        .unwrap();
    b.enable("B", server.url.clone()).await;
    a.sync().await;
    assert!(b.run(keys::try_sealed_copy).await.unwrap());
    b.sync().await;
    assert_eq!(
        b.titles(),
        vec!["Doomed".to_string(), "Original".to_string()]
    );

    // Both edit the same bookmark.
    let rename = |client: &Client, title: &'static str| {
        let id = id.clone();
        client
            .ctx
            .library
            .with_bookmarks(move |store| {
                store.update(&id, Some(title), None)?;
                store.save()
            })
            .unwrap();
    };
    rename(&a, "From A");
    rename(&b, "From B");
    // A uploads after B pulled and before B pushes, so B's upload names a stale version.
    let a_ctx = a.ctx.clone();
    let racing = SyncContext {
        server: Arc::new(RaceServer {
            inner: Arc::clone(&b.ctx.server),
            before_write: Mutex::new(Some(Box::new(move || {
                sync_once(&a_ctx).unwrap();
            }))),
        }),
        ..b.ctx.clone()
    };
    let report = b.run(move |_| sync_once(&racing)).await.unwrap();
    assert_eq!(report.conflicts_retried, 1, "{report:?}");
    a.sync().await;
    assert_eq!(
        a.titles(),
        b.titles(),
        "both devices converge on the last writer"
    );
    let winner = a
        .titles()
        .into_iter()
        .find(|title| title.starts_with("From "))
        .unwrap();
    assert!(winner == "From A" || winner == "From B");

    // A delete on B reaches A as a tombstone.
    b.ctx
        .library
        .with_bookmarks(|store| {
            let doomed = store
                .tree()
                .bookmarks
                .iter()
                .find(|mark| mark.title == "Doomed")
                .unwrap()
                .id
                .clone();
            store.delete(&doomed)?;
            store.save()
        })
        .unwrap();
    b.sync().await;
    a.sync().await;
    assert_eq!(a.titles(), vec![winner.clone()]);
    assert_eq!(b.titles(), vec![winner]);

    // A history delete on A reaches B and is not resurrected by B's copy of the visit.
    a.ctx
        .library
        .with_history(|history| {
            history
                .record_visit("https://visited.example/", None, now_ms(), false)
                .map(|_| ())
        })
        .unwrap();
    a.sync().await;
    b.sync().await;
    assert_eq!(
        b.history_urls(),
        vec!["https://visited.example/".to_string()]
    );
    a.ctx
        .library
        .with_history(|history| history.delete_url("https://visited.example/").map(|_| ()))
        .unwrap();
    a.sync().await;
    b.sync().await;
    a.sync().await;
    assert!(b.history_urls().is_empty());
    assert!(a.history_urls().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_outside_the_vault_joins_with_the_recovery_secret() {
    let server = Server::start().await;
    let token = server.session("carol");
    let vault = Arc::new(Vault::default());
    let first = Client::new(&server, &token, &vault, true);
    let stranger = Client::new(&server, &token, &vault, false);
    let EnableOutcome::Created { recovery_secret } =
        first.enable("First", server.url.clone()).await
    else {
        panic!("the first device creates the key");
    };
    first
        .ctx
        .library
        .with_bookmarks(|store| {
            store.add_bookmark("Kept", "https://kept.example/", BAR_ROOT)?;
            store.save()
        })
        .unwrap();
    first.sync().await;

    assert_eq!(
        stranger.enable("Stranger", server.url.clone()).await,
        EnableOutcome::NeedsKey
    );
    assert!(
        !stranger.run(keys::try_sealed_copy).await.unwrap(),
        "no copy is sealed to a device outside the vault"
    );
    assert_eq!(
        stranger
            .run(|ctx| keys::recover(ctx, "FXS1-NOT-A-SECRET"))
            .await
            .unwrap_err(),
        SyncError::InvalidRecoverySecret
    );
    let other = SyncKey::generate().recovery_secret();
    assert_eq!(
        stranger
            .run(move |ctx| keys::recover(ctx, &other))
            .await
            .unwrap_err(),
        SyncError::RecoveryMismatch
    );
    stranger
        .run(move |ctx| keys::recover(ctx, &recovery_secret))
        .await
        .unwrap();
    stranger.sync().await;
    assert_eq!(stranger.titles(), vec!["Kept".to_string()]);

    // Resetting the key on the first device locks the stranger out until it gets the new one.
    let fresh = first.run(keys::reset_key).await.unwrap();
    first.sync().await;
    assert_eq!(
        stranger.run(sync_once).await.unwrap_err(),
        SyncError::KeyChanged
    );
    assert!(!stranger.run(keys::follow_key_change).await.unwrap());
    stranger
        .run(move |ctx| keys::recover(ctx, &fresh))
        .await
        .unwrap();
    stranger.sync().await;
    assert_eq!(stranger.titles(), vec!["Kept".to_string()]);
}
