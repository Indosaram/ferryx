use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use keyferryx_core::identity::{DeviceId, IdentityError, IdentityStore, MemoryStore, Secret};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::{
    agent, Broker, BrokerConfig, BrowserFillFuture, BrowserFillHandler, BrowserFillOutcome,
    BrowserFillRequest,
};
use keyferryx_core::store::{ItemId, ItemKind};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::eval_blocks_vault_for_origin;

const ORIGIN: &str = "https://example.test";
const SECRET: &str = "KFX-browser-fill-canary";

#[derive(Default)]
struct SyncMemoryStore(Mutex<MemoryStore>);

impl IdentityStore for SyncMemoryStore {
    fn load(&self, device: DeviceId) -> Result<Option<Secret>, IdentityError> {
        self.0.lock().expect("store lock").load(device)
    }
    fn store(&self, device: DeviceId, secret: &Secret) -> Result<(), IdentityError> {
        self.0.lock().expect("store lock").store(device, secret)
    }
    fn delete(&self, device: DeviceId) -> Result<(), IdentityError> {
        self.0.lock().expect("store lock").delete(device)
    }
}

#[derive(Default)]
struct RecordingHandler {
    fills: Mutex<Vec<(String, String, String)>>,
    secrets_seen: AtomicUsize,
    resolve_origin: String,
    fail_execute: bool,
}

impl RecordingHandler {
    fn with_origin(origin: &str) -> Arc<Self> {
        Arc::new(Self {
            resolve_origin: origin.to_owned(),
            ..Self::default()
        })
    }
}

impl BrowserFillHandler for RecordingHandler {
    fn resolve_tab_origin<'a>(&'a self, _tab: &'a str) -> BrowserFillFuture<'a, String> {
        Box::pin(async move { Ok(self.resolve_origin.clone()) })
    }

    fn execute_fill<'a>(
        &'a self,
        request: BrowserFillRequest,
    ) -> BrowserFillFuture<'a, BrowserFillOutcome> {
        Box::pin(async move {
            if self.fail_execute {
                return Err(keyferryx_core::service::BrokerError::Transport(
                    "scripted fill failure".to_owned(),
                ));
            }
            if !request.secret.is_empty() {
                self.secrets_seen.fetch_add(1, Ordering::SeqCst);
            }
            self.fills.lock().expect("fills").push((
                request.tab,
                request.origin,
                request.principal,
            ));
            Ok(BrowserFillOutcome { filled: true })
        })
    }
}

async fn call(broker: &Arc<Broker>, principal: &str, method: &str, params: Value) -> Value {
    let capability = broker
        .owner_mint_session_capability(principal)
        .expect("mint capability");
    let mut principal = keyferryx_core::service::Principal::Agent {
        name: principal.to_owned(),
        capability,
    };
    let request = keyferryx_core::service::Envelope {
        id: "1".to_owned(),
        method: method.to_owned(),
        params,
    };
    match agent::dispatch(broker, &mut principal, &request, None).await {
        Ok(result) => json!({ "id": "1", "result": result }),
        Err(error) => json!({
            "id": "1",
            "error": {
                "code": keyferryx_core::service::error_code(&error),
                "message": error.to_string(),
            },
        }),
    }
}

async fn approve_next(broker: &Arc<Broker>) {
    let mut approvals = broker.subscribe_approvals();
    loop {
        let pending = broker.owner_approvals_list().expect("pending");
        if let Some(first) = pending.first() {
            broker
                .owner_decide(first.id, true, None, false)
                .await
                .expect("approve");
            return;
        }
        tokio::time::timeout(Duration::from_secs(10), approvals.changed())
            .await
            .expect("approval notification within bound")
            .expect("approval watch alive");
    }
}

async fn start_broker(
    handler: Option<Arc<dyn BrowserFillHandler>>,
) -> (Arc<Broker>, TempDir, ItemId) {
    let root = TempDir::new().expect("tempdir");
    let home = root.path().join("vault");
    std::fs::create_dir_all(&home).expect("home");
    let mut config = BrokerConfig::new(home, DeviceId::new(), Arc::new(SyncMemoryStore::default()))
        .approval_timeout(Duration::from_secs(2))
        .presence_timeout(Duration::from_secs(2))
        .machine_id("browser-fill-test".to_owned());
    if let Some(handler) = handler {
        config = config.with_browser_fill_handler(handler);
    }
    let broker = Broker::start(
        config,
        Arc::new(ScriptedPresence::new(vec![
            Ok(PresenceMethod::Scripted),
            Ok(PresenceMethod::Scripted),
            Ok(PresenceMethod::Scripted),
        ])),
    )
    .expect("broker");
    let item = broker
        .owner_item_add(&ItemInput {
            id: None,
            kind: ItemKind::Login,
            title: "example".to_owned(),
            username: Some("alice".to_owned()),
            secret: SECRET.to_owned(),
            origin: Some(ORIGIN.to_owned()),
            tags: vec!["browser-vault".to_owned()],
        })
        .expect("add item");
    (broker, root, item)
}

#[tokio::test]
async fn hello_advertises_browser_fill_when_handler_installed() {
    let (broker, _root, _item) = start_broker(Some(RecordingHandler::with_origin(ORIGIN))).await;
    let reply = call(&broker, "agent-a", "hello", json!({})).await;
    let caps = reply["result"]["capabilities"].as_array().expect("caps");
    assert!(caps.iter().any(|cap| cap == "browserFill"), "{reply}");
    broker.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn hello_hides_browser_fill_without_handler() {
    let (broker, _root, _item) = start_broker(None).await;
    let reply = call(&broker, "agent-a", "hello", json!({})).await;
    let caps = reply["result"]["capabilities"].as_array().expect("caps");
    assert!(!caps.iter().any(|cap| cap == "browserFill"), "{reply}");
    broker.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn browser_fill_succeeds_for_exact_origin_and_returns_no_secret() {
    let handler = RecordingHandler::with_origin(ORIGIN);
    let (broker, _root, item) = start_broker(Some(handler.clone())).await;
    let pending = tokio::spawn({
        let broker = Arc::clone(&broker);
        let item = item.to_string();
        async move {
            call(
                &broker,
                "agent-a",
                "browser_fill",
                json!({"item": item, "tab": "tab-1", "reason": "fill"}),
            )
            .await
        }
    });
    approve_next(&broker).await;
    let reply = pending.await.expect("reply");
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(reply["result"]["ok"], true);
    assert_eq!(reply["result"]["filled"], true);
    assert_eq!(reply["result"]["origin"], ORIGIN);
    assert!(!reply.to_string().contains(SECRET), "{reply}");
    assert_eq!(handler.secrets_seen.load(Ordering::SeqCst), 1);
    broker.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn browser_fill_denies_origin_mismatch() {
    let handler = RecordingHandler::with_origin("https://evil.test");
    let (broker, _root, item) = start_broker(Some(handler.clone())).await;
    let pending = tokio::spawn({
        let broker = Arc::clone(&broker);
        let item = item.to_string();
        async move {
            call(
                &broker,
                "agent-a",
                "browser_fill",
                json!({"item": item, "tab": "tab-1", "reason": "fill"}),
            )
            .await
        }
    });
    // The broker compares the live tab origin with the item before it asks the owner, so a
    // mismatch is refused without a prompt: there is no approval to answer.
    let reply = pending.await.expect("reply");
    assert_eq!(reply["error"]["code"], "DENIED", "{reply}");
    assert!(
        broker.owner_approvals_list().expect("pending").is_empty(),
        "an origin mismatch must never reach the owner as an approval"
    );
    assert_eq!(handler.secrets_seen.load(Ordering::SeqCst), 0);
    broker.shutdown().await.expect("shutdown");
}

#[test]
fn eval_block_helper_is_fail_closed_on_parse_error() {
    assert!(eval_blocks_vault_for_origin("not an origin"));
}

#[test]
fn eval_block_helper_allows_origin_without_eval_grant() {
    // No grants are loaded in this process-local authority state for this synthetic origin.
    // The function must only block on eval grants / parse failure, not on absence of tab context.
    assert!(!eval_blocks_vault_for_origin(ORIGIN));
}
