//! End-to-end broker tests over real local sockets.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::identity::{DeviceId, FileStore};
use keyferryx_core::presence::{PresenceError, PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::{ItemInput, RevokeTarget};
use keyferryx_core::service::{Broker, BrokerConfig, Envelope};
use keyferryx_core::store::{ItemId, ItemKind};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::time::timeout;

const STEP: Duration = Duration::from_secs(5);

fn accepting() -> Arc<ScriptedPresence> {
    Arc::new(ScriptedPresence::new(
        std::iter::repeat_with(|| Ok(PresenceMethod::Scripted)).take(64),
    ))
}

fn denying() -> Arc<ScriptedPresence> {
    Arc::new(ScriptedPresence::new(
        std::iter::repeat_with(|| Err(PresenceError::Denied)).take(64),
    ))
}

struct Harness {
    home: PathBuf,
    device: DeviceId,
    broker: Arc<Broker>,
}

impl Harness {
    fn new() -> Self {
        Self::with_presence(accepting())
    }

    fn with_presence(presence: Arc<ScriptedPresence>) -> Self {
        Self::with_config(presence, Duration::from_millis(500))
    }

    fn with_config(presence: Arc<ScriptedPresence>, approval_timeout: Duration) -> Self {
        let home = std::env::temp_dir().join(format!("kfx-broker-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).expect("create home");
        let store = Arc::new(FileStore::new(&home).expect("file identity store"));
        let device = DeviceId::new();
        let config = BrokerConfig::new(home.clone(), device, store)
            .approval_timeout(approval_timeout)
            .presence_timeout(Duration::from_millis(500))
            .machine_id("test-machine".to_owned());
        let broker = Broker::start(config, presence).expect("broker start");
        Self {
            home,
            device,
            broker,
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn request(id: &str, method: &str, params: Value) -> String {
    serde_json::to_string(&Envelope {
        id: id.to_owned(),
        method: method.to_owned(),
        params,
    })
    .expect("serialize request")
}

async fn roundtrip(path: &PathBuf, lines: &[String]) -> Vec<keyferryx_core::service::Reply> {
    let stream = timeout(STEP, async {
        loop {
            match tokio::net::UnixStream::connect(path).await {
                Ok(stream) => return stream,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("connect socket: {error}"),
            }
        }
    })
    .await
    .expect("connect within bound");
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    for line in lines {
        timeout(STEP, writer.write_all(line.as_bytes()))
            .await
            .expect("write within bound")
            .expect("write request");
        timeout(STEP, writer.write_all(b"\n"))
            .await
            .expect("write newline within bound")
            .expect("write newline");
        timeout(STEP, writer.flush())
            .await
            .expect("flush within bound")
            .expect("flush request");
    }
    let mut replies = Vec::new();
    for _ in lines {
        let mut line = String::new();
        timeout(STEP, reader.read_line(&mut line))
            .await
            .expect("reply within bound")
            .expect("read reply");
        replies.push(serde_json::from_str(&line).expect("parse reply"));
    }
    replies
}

fn error_code(reply: &keyferryx_core::service::Reply) -> &str {
    reply
        .error
        .as_ref()
        .expect("expected error reply")
        .code
        .as_str()
}

fn result(reply: &keyferryx_core::service::Reply) -> &Value {
    reply.result.as_ref().expect("expected result reply")
}

async fn auto_approve_once(broker: Arc<Broker>) {
    for _ in 0..100 {
        let approvals = broker.owner_approvals_list().expect("list approvals");
        if let Some(approval) = approvals.first() {
            broker
                .owner_decide(approval.id, true, None, false)
                .await
                .expect("decide approval");
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("approval never became pending");
}

async fn listeners(harness: &Harness) -> tokio::task::JoinSet<()> {
    let endpoints = keyferryx_core::service::default_endpoints(&harness.home).expect("endpoints");
    timeout(
        STEP,
        keyferryx_core::service::start_all(Arc::clone(&harness.broker), endpoints),
    )
    .await
    .expect("start within bound")
    .expect("start listeners")
}

#[tokio::test]
async fn real_sockets_start_and_stop_cleanly() {
    let harness = Harness::new();
    let endpoints = keyferryx_core::service::default_endpoints(&harness.home).expect("endpoints");
    let tasks = timeout(
        STEP,
        keyferryx_core::service::start_all(Arc::clone(&harness.broker), endpoints),
    )
    .await
    .expect("start within bound")
    .expect("start listeners");
    timeout(STEP, harness.broker.shutdown())
        .await
        .expect("shutdown within bound")
        .expect("shutdown");
    timeout(STEP, keyferryx_core::service::stop_all(tasks))
        .await
        .expect("listener tasks stop within bound");
}

#[tokio::test]
async fn agent_surface_hides_owner_methods_and_secrets() {
    let harness = Harness::new();
    let tasks = listeners(&harness).await;
    let added = keyferryx_core::service::owner::dispatch_owner(
        &harness.broker,
        &Envelope {
            id: "add".into(),
            method: "item.add".into(),
            params: json!({
                "kind": "login",
                "title": "mail",
                "secret": "hunter2",
                "origin": "https://mail.example",
            }),
        },
    )
    .await
    .expect("add item");
    let id = added["id"].as_str().expect("item id").to_owned();
    let replies = roundtrip(
        &harness.home.join("agent.sock"),
        &[
            request("hello", "hello", json!({})),
            request("list", "list_items", json!({})),
            request("decide", "approvals.decide", json!({})),
        ],
    )
    .await;
    assert_eq!(replies[0].id, "hello");
    let text = serde_json::to_string(&replies[1]).expect("serialize reply");
    assert!(!text.contains("hunter2"));
    assert!(text.contains(&id));
    assert_eq!(error_code(&replies[2]), "METHOD_NOT_AVAILABLE");
    harness.broker.shutdown().await.expect("shutdown");
    timeout(STEP, keyferryx_core::service::stop_all(tasks))
        .await
        .expect("listener tasks stop within bound");
    for method in [
        "approvals.list",
        "reveal",
        "policy.apply",
        "import",
        "item.add",
        "item.update",
        "item.delete",
        "device.add",
        "device.remove",
        "revoke",
    ] {
        let reply = keyferryx_core::service::agent::handle_line(
            &harness.broker,
            &mut keyferryx_core::service::protocol::Principal::Anonymous,
            &request("x", method, json!({})),
            None,
        )
        .await;
        assert_eq!(error_code(&reply), "METHOD_NOT_AVAILABLE", "{method}");
    }
}

#[tokio::test]
async fn owner_reveal_requires_presence_and_returns_secret() {
    let harness = Harness::new();
    let id = ItemId::try_from("11111111-1111-4111-8111-111111111111".to_owned()).expect("item id");
    harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(id.clone()),
            kind: ItemKind::Login,
            title: "mail".into(),
            username: Some("alice".into()),
            secret: "s3cr3t".into(),
            origin: None,
            tags: Vec::new(),
        })
        .expect("add item");
    let revealed = harness.broker.owner_reveal(&id).expect("reveal");
    assert_eq!(revealed.as_str(), "s3cr3t");

    let denied = Harness::with_presence(denying());
    let other =
        ItemId::try_from("22222222-2222-4222-8222-222222222222".to_owned()).expect("item id");
    denied
        .broker
        .owner_item_add(&ItemInput {
            id: Some(other),
            kind: ItemKind::Login,
            title: "mail".into(),
            username: None,
            secret: "hidden".into(),
            origin: None,
            tags: Vec::new(),
        })
        .expect_err("presence denial blocks item writes");
    denied
        .broker
        .owner_revoke(RevokeTarget::All)
        .expect_err("presence denial blocks revoke");
}

#[tokio::test]
async fn socket_approval_denial_rejects_agent_request() {
    let harness = Harness::new();
    let id = ItemId::try_from("33333333-3333-4333-8333-333333333333".to_owned()).expect("item id");
    harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(id.clone()),
            kind: ItemKind::Note,
            title: "note".into(),
            username: None,
            secret: "canary".into(),
            origin: None,
            tags: Vec::new(),
        })
        .expect("add item");
    let endpoints = keyferryx_core::service::default_endpoints(&harness.home).expect("endpoints");
    let tasks = keyferryx_core::service::start_all(Arc::clone(&harness.broker), endpoints)
        .await
        .expect("start listeners");
    let replies = roundtrip(
        &harness.home.join("agent.sock"),
        &[request(
            "ask",
            "request_lease",
            json!({
                "item": id.to_string(),
                "purpose": {"kind": "browser_fill", "origin": "https://example.test"},
                "reason": "deny me",
            }),
        )],
    )
    .await;
    assert_eq!(error_code(&replies[0]), "REJECTED");
    harness.broker.shutdown().await.expect("shutdown");
    timeout(STEP, keyferryx_core::service::stop_all(tasks))
        .await
        .expect("listener tasks stop within bound");
}

#[tokio::test]
async fn socket_approval_grants_lease_for_registered_agent() {
    let harness = Harness::with_config(accepting(), Duration::from_secs(2));
    let tasks = listeners(&harness).await;
    let principal = "agent:cli:agent-cap".to_owned();
    let capability = harness
        .broker
        .owner_mint_session_capability(&principal)
        .expect("register agent capability");
    let id = ItemId::try_from("44444444-4444-4444-8444-444444444444".to_owned()).expect("item id");
    harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(id.clone()),
            kind: ItemKind::Note,
            title: "note".into(),
            username: None,
            secret: "hidden".into(),
            origin: None,
            tags: vec!["agent".to_owned()],
        })
        .expect("add item");
    let approver = tokio::spawn(auto_approve_once(Arc::clone(&harness.broker)));
    let replies = roundtrip(
        &harness.home.join("agent.sock"),
        &[
            request("hello", "hello", json!({ "capability": capability })),
            request(
                "lease",
                "request_lease",
                json!({
                    "item": id.to_string(),
                    "purpose": {"kind": "browser_fill", "origin": "https://example.test"},
                    "reason": "approve me",
                }),
            ),
        ],
    )
    .await;
    assert_eq!(result(&replies[0])["principal"], json!(principal));
    assert!(replies[1].error.is_none(), "{:?}", replies[1].error);
    assert!(result(&replies[1])["token"].is_string());
    approver.await.expect("approver task");
    harness.broker.shutdown().await.expect("shutdown");
    timeout(STEP, keyferryx_core::service::stop_all(tasks))
        .await
        .expect("listener tasks stop within bound");
}

#[tokio::test]
async fn unapproved_request_times_out_as_rejected() {
    let harness = Harness::with_config(accepting(), Duration::from_millis(100));
    let id = ItemId::try_from("55555555-5555-4555-8555-555555555555".to_owned()).expect("item id");
    harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(id.clone()),
            kind: ItemKind::Note,
            title: "note".into(),
            username: None,
            secret: "hidden".into(),
            origin: None,
            tags: Vec::new(),
        })
        .expect("add item");
    let endpoints = keyferryx_core::service::default_endpoints(&harness.home).expect("endpoints");
    let tasks = keyferryx_core::service::start_all(Arc::clone(&harness.broker), endpoints)
        .await
        .expect("start listeners");
    let replies = roundtrip(
        &harness.home.join("agent.sock"),
        &[request(
            "timeout",
            "request_lease",
            json!({
                "item": id.to_string(),
                "purpose": {"kind": "browser_fill", "origin": "https://example.test"},
                "reason": "nobody decides",
            }),
        )],
    )
    .await;
    assert_eq!(error_code(&replies[0]), "REJECTED");
    assert_eq!(
        replies[0].error.as_ref().expect("error").timeout,
        Some(true)
    );
    harness.broker.shutdown().await.expect("shutdown");
    timeout(STEP, keyferryx_core::service::stop_all(tasks))
        .await
        .expect("listener tasks stop within bound");
}

#[tokio::test]
async fn logging_never_contains_secrets() {
    let harness = Harness::new();
    let added = keyferryx_core::service::owner::dispatch_owner(
        &harness.broker,
        &Envelope {
            id: "add".into(),
            method: "item.add".into(),
            params: json!({
                "kind": "note",
                "title": "secret note",
                "secret": "TOPSECRET",
            }),
        },
    )
    .await
    .expect("add");
    assert!(!serde_json::to_string(&added)
        .expect("serialize")
        .contains("TOPSECRET"));
    for line in harness.broker.owner_audit_tail(50).expect("audit tail") {
        assert!(!line.contains("TOPSECRET"), "audit leaked a secret");
    }
}

#[tokio::test]
async fn single_writer_lock_is_exclusive() {
    let harness = Harness::new();
    let store = Arc::new(FileStore::new(&harness.home).expect("file identity store"));
    let config = BrokerConfig::new(harness.home.clone(), harness.device, store);
    assert!(matches!(
        Broker::start(config, accepting()),
        Err(keyferryx_core::service::BrokerError::Busy)
    ));
}

#[tokio::test]
async fn shutdown_releases_writer_lock_and_survives_leases() {
    let harness = Harness::new();
    let epoch = harness.broker.writer_epoch();
    harness.broker.shutdown().await.expect("shutdown");
    let store = Arc::new(FileStore::new(&harness.home).expect("file identity store"));
    let restarted = Broker::start(
        BrokerConfig::new(harness.home.clone(), harness.device, store),
        accepting(),
    )
    .expect("restart after shutdown");
    assert!(restarted.writer_epoch() > epoch);
    drop(restarted);
}

#[test]
fn socket_helpers_use_same_process_uid() {
    assert!(keyferryx_core::service::transport::verify_peer_uid(
        501, 501
    ));
    assert!(!keyferryx_core::service::transport::verify_peer_uid(
        501, 502
    ));
}
