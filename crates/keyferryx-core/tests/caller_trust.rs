//! What an unverified caller may do without a capability.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::identity::{DeviceId, MemoryStore};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::agent::dispatch_as;
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::protocol::{ApprovalInfo, ApprovalKind};
use keyferryx_core::service::{
    Broker, BrokerConfig, BrokerError, CallerTrust, Envelope, Principal,
};
use keyferryx_core::store::{ItemId, ItemKind};
use serde_json::{json, Value};
use tokio::time::timeout;

const STEP: Duration = Duration::from_secs(5);

struct Harness {
    home: PathBuf,
    broker: Arc<Broker>,
    item: ItemId,
}

impl Harness {
    fn new(action: &str) -> Self {
        let home = std::env::temp_dir().join(format!("kfx-t-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&home).expect("create home");
        let store = Arc::new(MemoryStore::default());
        let config = BrokerConfig::new(home.clone(), DeviceId::new(), store)
            .approval_timeout(STEP)
            .machine_id("test-machine".to_owned());
        let presence = Arc::new(ScriptedPresence::new(
            std::iter::repeat_with(|| Ok(PresenceMethod::Scripted)).take(16),
        ));
        let broker = Broker::start(config, presence).expect("broker start");
        let item = broker
            .owner_item_add(&ItemInput {
                id: None,
                kind: ItemKind::ApiKey,
                title: "target".into(),
                username: None,
                secret: "hidden".into(),
                origin: None,
                tags: Vec::new(),
            })
            .expect("add item");
        broker
            .owner_policy_apply(&format!(
                "[[rule]]\nmatch = {{ principal = \"*\", machine = \"*\", item = \"*\", purpose = \"*\" }}\naction = \"{action}\"\n"
            ))
            .expect("apply policy");
        Self { home, broker, item }
    }

    fn lease_params(&self) -> Value {
        json!({
            "item": self.item,
            "purpose": { "kind": "browser_fill", "origin": "https://example.com" },
        })
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        trust: CallerTrust,
    ) -> Result<Value, BrokerError> {
        let request = Envelope {
            id: "1".to_owned(),
            method: method.to_owned(),
            params,
        };
        let mut principal = Principal::Anonymous;
        timeout(
            STEP,
            dispatch_as(&self.broker, &mut principal, &request, None, trust),
        )
        .await
        .expect("dispatch within bound")
    }

    /// Runs one unverified request, answers the approval it raises, and returns both.
    async fn answered(
        &self,
        method: &str,
        params: Value,
        approve: bool,
    ) -> (ApprovalInfo, Result<Value, BrokerError>) {
        // Subscribe before the request so its approval cannot be missed.
        let mut changes = self.broker.subscribe_approvals();
        let owner = async {
            timeout(STEP, changes.changed())
                .await
                .expect("approval within bound")
                .expect("broker alive");
            let info = self
                .broker
                .owner_approvals_list()
                .expect("list approvals")
                .remove(0);
            self.broker
                .owner_decide(info.id, approve, None, false)
                .await
                .expect("decide");
            info
        };
        let (result, info) =
            tokio::join!(self.call(method, params, CallerTrust::Unverified), owner);
        (info, result)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[tokio::test]
async fn unverified_caller_is_asked_despite_a_wildcard_allow() {
    let harness = Harness::new("allow");

    let (info, result) = harness
        .answered("request_lease", harness.lease_params(), true)
        .await;

    assert!(matches!(info.kind, ApprovalKind::Lease { .. }));
    assert!(result.expect("approved lease")["token"].is_string());
}

#[tokio::test]
async fn unverified_list_items_needs_approval() {
    let harness = Harness::new("allow");

    let (info, listed) = harness.answered("list_items", json!({}), true).await;
    let (_, rejected) = harness.answered("list_items", json!({}), false).await;

    assert_eq!(info.kind, ApprovalKind::ListItems);
    assert_eq!(listed.expect("approved list")[0]["title"], "target");
    assert!(matches!(
        rejected,
        Err(BrokerError::Rejected { timeout: false })
    ));
}

#[tokio::test]
async fn deny_stays_deny_for_an_unverified_caller() {
    let harness = Harness::new("deny");

    let result = harness
        .call(
            "request_lease",
            harness.lease_params(),
            CallerTrust::Unverified,
        )
        .await;

    assert!(matches!(result, Err(BrokerError::Denied)));
    assert_eq!(harness.broker.pending_approvals().expect("pending"), 0);
}

#[tokio::test]
async fn verified_caller_is_served_without_approval() {
    let harness = Harness::new("allow");

    let lease = harness
        .call(
            "request_lease",
            harness.lease_params(),
            CallerTrust::Verified,
        )
        .await
        .expect("allowed lease");
    let listed = harness
        .call("list_items", json!({}), CallerTrust::Verified)
        .await
        .expect("list");

    assert!(lease["token"].is_string());
    assert_eq!(listed[0]["title"], "target");
    assert_eq!(harness.broker.pending_approvals().expect("pending"), 0);
}
