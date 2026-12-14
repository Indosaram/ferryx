//! Test-only in-process broker behind the owner surface, so browser vault tests exercise the
//! same `item.*` / `items.list` / `reveal` / `import` dispatch the daemon runs. Production code
//! never builds one: the GUI only reaches the daemon's broker (`owner_client::DaemonOwner`).

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::identity::{DeviceId, MemoryStore};
use keyferryx_core::presence::{Presence, PresenceError, PresenceMethod, ScriptedPresence};
use keyferryx_core::service::{Broker, BrokerConfig, Envelope};
use serde_json::Value;

use super::owner_client::{wire_error, OwnerTransport};
use super::store::{VaultError, VaultStore};

/// Presence outcomes the fixture approves before its script runs out (and then fails closed).
const APPROVALS: usize = 256;

pub(crate) struct TestBroker {
    broker: Arc<Broker>,
    presence_calls: Arc<AtomicUsize>,
}

struct CountedPresence {
    script: ScriptedPresence,
    calls: Arc<AtomicUsize>,
}

impl Presence for CountedPresence {
    fn confirm(&self, reason: &str, timeout: Duration) -> Result<PresenceMethod, PresenceError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.script.confirm(reason, timeout)
    }
}

struct BlockingPresence {
    entered: parking_lot::Mutex<std::sync::mpsc::Sender<()>>,
    release: parking_lot::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Presence for BlockingPresence {
    fn confirm(&self, _reason: &str, _timeout: Duration) -> Result<PresenceMethod, PresenceError> {
        let _ = self.entered.lock().send(());
        self.release
            .lock()
            .recv_timeout(Duration::from_secs(10))
            .map(|()| PresenceMethod::Scripted)
            .map_err(|_| PresenceError::Timeout)
    }
}

impl TestBroker {
    /// A broker over `home` whose presence check approves every owner operation.
    pub(crate) fn start(home: &Path) -> Arc<Self> {
        Self::start_with(home, vec![Ok(PresenceMethod::Scripted); APPROVALS])
    }

    /// A broker whose presence check answers with `outcomes`, in order.
    pub(crate) fn start_with(
        home: &Path,
        outcomes: Vec<Result<PresenceMethod, PresenceError>>,
    ) -> Arc<Self> {
        let config = BrokerConfig::new(
            home.to_path_buf(),
            DeviceId::new(),
            Arc::new(MemoryStore::default()),
        );
        let presence_calls = Arc::new(AtomicUsize::new(0));
        let presence = CountedPresence {
            script: ScriptedPresence::new(outcomes),
            calls: Arc::clone(&presence_calls),
        };
        let broker = Broker::start(config, Arc::new(presence)).expect("test broker starts");
        Arc::new(Self {
            broker,
            presence_calls,
        })
    }

    /// A broker whose presence check announces itself on `entered`, then waits for `release`
    /// (like a user looking at the OS sheet) and approves.
    pub(crate) fn start_blocking(
        home: &Path,
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    ) -> Arc<Self> {
        let config = BrokerConfig::new(
            home.to_path_buf(),
            DeviceId::new(),
            Arc::new(MemoryStore::default()),
        );
        let presence = BlockingPresence {
            entered: parking_lot::Mutex::new(entered),
            release: parking_lot::Mutex::new(release),
        };
        let broker = Broker::start(config, Arc::new(presence)).expect("test broker starts");
        Arc::new(Self {
            broker,
            presence_calls: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// A browser vault store backed by this broker.
    pub(crate) fn store(self: &Arc<Self>) -> VaultStore {
        VaultStore::connect(Box::new(Arc::clone(self))).expect("broker store opens")
    }

    pub(crate) fn presence_calls(&self) -> usize {
        self.presence_calls.load(Ordering::SeqCst)
    }
}

#[test]
fn leased_fill_consumes_once_without_extra_presence_and_manual_reveal_still_prompts() {
    let home = tempfile::tempdir().expect("home");
    let broker = TestBroker::start_with(
        home.path(),
        vec![
            Ok(PresenceMethod::Scripted), // save
            Ok(PresenceMethod::Scripted), // approve one fill lease
            Err(PresenceError::Denied),   // manual reveal must ask again
        ],
    );
    let store = broker.store();
    let item = store
        .save("https://example.test", "alice", "lease-secret")
        .expect("save");
    let lease = store
        .request_fill_lease(&item.id, &item.origin, "agent")
        .expect("approve");
    let approved_calls = broker.presence_calls();
    assert_eq!(approved_calls, 2);
    assert!(store
        .leased_credential(&item.id, &lease, "https://wrong.test")
        .is_err());
    let wrong_item = uuid::Uuid::new_v4().to_string();
    assert!(
        super::owner_client::redeem_browser_fill(&broker, &lease, &wrong_item, &item.origin,)
            .is_err()
    );
    let credential = store
        .leased_credential(&item.id, &lease, &item.origin)
        .expect("redeem");
    let script =
        super::fill_for_page(&credential, "https://example.test/login").expect("fill script");
    assert!(!script.is_empty());
    assert_eq!(
        broker.presence_calls(),
        approved_calls,
        "fill and refusals never prompt"
    );
    assert!(store
        .leased_credential(&item.id, &lease, &item.origin)
        .is_err());
    assert_eq!(broker.presence_calls(), approved_calls);
    assert!(matches!(
        store.credential(&item.id),
        Err(VaultError::PresenceRefused(_))
    ));
    assert_eq!(broker.presence_calls(), approved_calls + 1);
}

#[test]
fn an_import_skips_a_login_a_save_stored_after_it_was_classified() {
    use super::origin::canonicalize_origin;
    use super::store::NewLogin;

    let home = tempfile::tempdir().expect("home");
    let broker = TestBroker::start(home.path());
    let store = broker.store();
    let origin = canonicalize_origin("https://example.test").expect("origin");
    // The import classified alice as new; a Save stores her before the import writes.
    store
        .write_login(origin.as_str(), "alice", "saved-pw")
        .expect("save");
    let calls = broker.presence_calls();
    let stale = [NewLogin {
        origin: &origin,
        username: "alice",
        password: "imported-pw",
    }];
    let counts = store.save_new_logins(&stale).expect("import");
    assert_eq!((counts.imported, counts.skipped_duplicates), (0, 1));
    assert_eq!(
        broker.presence_calls(),
        calls,
        "nothing left to import asks for no presence"
    );
    assert_eq!(store.list(None).len(), 1);
}

/// The broker of [`an_update_does_not_write_back_a_password_a_save_stored_meanwhile`]: the
/// update's first `reveal` (reading the password it keeps) answers, then a Save of a new
/// password starts on another thread. A Save the update's write lock does not hold off finishes
/// before the update writes, which then rewrites the item with the old password it read.
struct SaveDuringReveal {
    broker: Arc<TestBroker>,
    store: std::sync::OnceLock<std::sync::Weak<super::unified::UnifiedStore>>,
    raced: std::sync::atomic::AtomicBool,
    saver: parking_lot::Mutex<Option<std::thread::JoinHandle<Result<String, VaultError>>>>,
}

impl OwnerTransport for Arc<SaveDuringReveal> {
    fn call(&self, method: &str, params: Value) -> Result<Value, VaultError> {
        let reply = self.broker.call(method, params);
        if method == "reveal" && !self.raced.swap(true, Ordering::SeqCst) {
            let store = self
                .store
                .get()
                .and_then(std::sync::Weak::upgrade)
                .expect("store");
            let writing = store.is_writing();
            let saver = std::thread::spawn(move || {
                store.write_login("https://example.test", "alice", "new-pw")
            });
            if writing {
                // Held off by the update: it runs once the update is done.
                *self.saver.lock() = Some(saver);
            } else {
                saver.join().expect("saver").expect("save");
            }
        }
        reply
    }
}

#[test]
fn an_update_does_not_write_back_a_password_a_save_stored_meanwhile() {
    let home = tempfile::tempdir().expect("home");
    let racing = Arc::new(SaveDuringReveal {
        broker: TestBroker::start(home.path()),
        store: std::sync::OnceLock::new(),
        raced: std::sync::atomic::AtomicBool::new(true),
        saver: parking_lot::Mutex::new(None),
    });
    let store = Arc::new(
        super::unified::UnifiedStore::connect(Box::new(Arc::clone(&racing))).expect("store"),
    );
    racing
        .store
        .set(Arc::downgrade(&store))
        .expect("store set once");
    let id = store
        .write_login("https://example.test", "alice", "old-pw")
        .expect("save");
    racing.raced.store(false, Ordering::SeqCst);
    // A rename that keeps the password reads it, then rewrites the whole item.
    store.update(&id, "alice", None).expect("update");
    if let Some(saver) = racing.saver.lock().take() {
        saver.join().expect("saver").expect("save");
    }
    assert!(
        racing.raced.load(Ordering::SeqCst),
        "the update revealed the kept password"
    );
    let password = store.credential(&id).expect("credential").password;
    assert_eq!(
        password.as_str(),
        "new-pw",
        "the newer save survives the update"
    );
}

impl OwnerTransport for Arc<TestBroker> {
    fn call(&self, method: &str, params: Value) -> Result<Value, VaultError> {
        let request = Envelope {
            id: "test".into(),
            method: method.into(),
            params,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime
            .block_on(keyferryx_core::service::owner::dispatch_owner(
                &self.broker,
                &request,
            ))
            .map_err(|error| {
                wire_error(
                    keyferryx_core::service::error_code(&error),
                    error.to_string(),
                )
            })
    }
}
