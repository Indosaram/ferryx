//! Test-only in-process broker behind the owner surface, so browser vault tests exercise the
//! same `item.*` / `items.list` / `reveal` / `import` dispatch the daemon runs. Production code
//! never builds one: the GUI only reaches the daemon's broker (`owner_client::DaemonOwner`).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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
        let config =
            BrokerConfig::new(home.to_path_buf(), DeviceId::new(), Arc::new(MemoryStore::default()));
        let presence_calls = Arc::new(AtomicUsize::new(0));
        let presence = CountedPresence {
            script: ScriptedPresence::new(outcomes), calls: Arc::clone(&presence_calls),
        };
        let broker = Broker::start(config, Arc::new(presence))
            .expect("test broker starts");
        Arc::new(Self { broker, presence_calls })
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
    let broker = TestBroker::start_with(home.path(), vec![
        Ok(PresenceMethod::Scripted), // save
        Ok(PresenceMethod::Scripted), // approve one fill lease
        Err(PresenceError::Denied), // manual reveal must ask again
    ]);
    let mut store = broker.store();
    let item = store.save("https://example.test", "alice", "lease-secret").expect("save");
    let lease = store.request_fill_lease(&item.id, &item.origin, "agent").expect("approve");
    let approved_calls = broker.presence_calls();
    assert_eq!(approved_calls, 2);
    assert!(store.leased_credential(&item.id, &lease, "https://wrong.test").is_err());
    let wrong_item = uuid::Uuid::new_v4().to_string();
    assert!(super::owner_client::redeem_browser_fill(
        &broker, &lease, &wrong_item, &item.origin,
    ).is_err());
    let credential = store.leased_credential(&item.id, &lease, &item.origin).expect("redeem");
    let script = super::fill_for_page(&credential, "https://example.test/login").expect("fill script");
    assert!(!script.is_empty());
    assert_eq!(broker.presence_calls(), approved_calls, "fill and refusals never prompt");
    assert!(store.leased_credential(&item.id, &lease, &item.origin).is_err());
    assert_eq!(broker.presence_calls(), approved_calls);
    assert!(matches!(store.credential(&item.id), Err(VaultError::PresenceRefused(_))));
    assert_eq!(broker.presence_calls(), approved_calls + 1);
}

impl OwnerTransport for Arc<TestBroker> {
    fn call(&self, method: &str, params: Value) -> Result<Value, VaultError> {
        let request = Envelope { id: "test".into(), method: method.into(), params };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime
            .block_on(keyferryx_core::service::owner::dispatch_owner(&self.broker, &request))
            .map_err(|error| {
                wire_error(keyferryx_core::service::error_code(&error), error.to_string())
            })
    }
}
