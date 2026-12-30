use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use serde_json::{json, Value};

use super::*;

/// Long enough for a turn of the largest size on a loaded machine.
const LIMIT: Duration = Duration::from_secs(120);
const PEER_CHAT: &str = "/api/v1/supervisor/peer/chat";

struct Gateway {
    _root: tempfile::TempDir,
    daemon: crate::daemon::server::DaemonServer,
    addr: SocketAddr,
    tasks: tokio::task::JoinSet<()>,
}

impl Gateway {
    /// A holder with agent control off: only the same-account machine rule admits a peer.
    async fn start() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let daemon = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("data/config")),
            Some(root.path().join("data/auth")),
        );
        daemon
            .remote_state()
            .agent_control_policy
            .set_enabled(false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let router = create_remote_router(daemon.remote_state().clone());
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move { axum::serve(listener, router).await.expect("serve") });
        Self {
            _root: root,
            daemon,
            addr,
            tasks,
        }
    }

    fn state(&self) -> &Arc<RemoteGatewayState> {
        self.daemon.remote_state()
    }

    /// A device from an account grant the account vouched `machine_id` requested.
    fn machine_peer_token(&self, machine_id: &str) -> String {
        let auth = &self.state().auth_manager;
        let pairing = format!("peer-grant-{machine_id}");
        auth.register_account_machine_capability(
            &pairing,
            DevicePermission::Control,
            DeviceAccessScope::Machine,
            None,
            Some(machine_id.to_owned()),
        )
        .expect("machine peer grant");
        auth.exchange_pairing_code_with_installation(&pairing, "standby", Some(machine_id))
            .expect("token")
            .0
    }

    /// A phone: the same machine Control grant without the account's machine mark.
    fn phone_token(&self, installation_id: &str) -> String {
        let auth = &self.state().auth_manager;
        let pairing = format!("phone-grant-{installation_id}");
        auth.register_scoped_pairing_capability_with_attach(
            &pairing,
            DevicePermission::Control,
            DeviceAccessScope::Machine,
            None,
        )
        .expect("phone grant");
        auth.exchange_pairing_code_with_installation(&pairing, "phone", Some(installation_id))
            .expect("token")
            .0
    }

    async fn post(&self, token: &str, body: &str) -> (u16, Option<String>, Value) {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(LIMIT)
            .build()
            .expect("client");
        let response = tokio::time::timeout(
            LIMIT,
            client
                .post(format!("http://{}{PEER_CHAT}", self.addr))
                .bearer_auth(token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_owned())
                .send(),
        )
        .await
        .expect("bounded")
        .expect("response");
        let status = response.status().as_u16();
        let cache = response
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response.json().await.unwrap_or(Value::Null);
        (status, cache, body)
    }

    async fn stop(mut self) {
        self.tasks.shutdown().await;
    }
}

async fn serve_test_hub() {
    let pool = ferryx_hub::storage::memory().await.expect("hub db");
    let memory = ferryx_hub::sync::MemoryStore::in_memory()
        .await
        .expect("memory");
    crate::hub_runtime::chat_dispatch::use_test_stores(Some((pool, memory)));
}

#[tokio::test]
async fn the_peer_chat_route_is_end_to_end_only() {
    let state = ferryx_relay::relay_server::RelayState::new(vec![]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, ferryx_relay::relay_server::relay_router(state)).await;
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("http://{addr}/host/m1/api/v1/supervisor/peer/chat"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UPGRADE_REQUIRED);
    server.abort();
}

#[tokio::test]
async fn a_same_account_peer_runs_chat_ops_on_the_holder_with_agent_control_off() {
    let gateway = Gateway::start().await;
    serve_test_hub().await;
    let token = gateway.machine_peer_token("mach-standby");

    let (status, cache, body) = gateway.post(&token, r#"{"op":"listThreads"}"#).await;
    crate::hub_runtime::chat_dispatch::use_test_stores(None);

    assert_eq!(status, 200, "{body}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    assert_eq!(body, json!({"threads": []}));
    gateway.stop().await;
}

/// A forwarded send with images is far past the generic 64 KiB body bound: the peer route takes
/// up to the hub's send-turn bound.
#[tokio::test]
async fn a_peer_op_larger_than_64_kib_reaches_the_holder() {
    let gateway = Gateway::start().await;
    serve_test_hub().await;
    let token = gateway.machine_peer_token("mach-standby");
    let binding = "x".repeat(256 * 1024);
    let body = json!({"op": "listThreads", "query": {"projectBinding": binding}});

    let (status, _, answer) = gateway.post(&token, &body.to_string()).await;
    crate::hub_runtime::chat_dispatch::use_test_stores(None);

    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer, json!({"threads": []}));
    gateway.stop().await;
}

/// The peer route takes a body of exactly the send-turn limit and not one byte more.
#[tokio::test]
async fn a_peer_op_is_taken_up_to_the_send_turn_limit() {
    let gateway = Gateway::start().await;
    serve_test_hub().await;
    let token = gateway.machine_peer_token("mach-standby");
    let limit = ferryx_hub::supervisor_chat::SEND_TURN_BODY_MAX;
    let of_size = |size: usize| {
        let op = |binding: &str| {
            json!({"op": "listThreads", "query": {"projectBinding": binding}}).to_string()
        };
        op(&"x".repeat(size - op("").len()))
    };

    let (status, _, answer) = gateway.post(&token, &of_size(limit)).await;
    let (over, _, _) = gateway.post(&token, &of_size(limit + 1)).await;
    crate::hub_runtime::chat_dispatch::use_test_stores(None);

    assert_eq!(status, 200, "{answer}");
    assert_eq!(over, 413);
    gateway.stop().await;
}

#[tokio::test]
async fn a_device_without_the_account_machine_mark_is_refused() {
    let gateway = Gateway::start().await;
    serve_test_hub().await;
    let token = gateway.phone_token("mach-standby");

    let (status, _, body) = gateway.post(&token, r#"{"op":"listThreads"}"#).await;
    crate::hub_runtime::chat_dispatch::use_test_stores(None);

    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    assert_eq!(
        body["error"]["details"]["refusal"], "agentControl",
        "{body}"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn a_view_only_peer_reads_but_cannot_send() {
    let gateway = Gateway::start().await;
    serve_test_hub().await;
    let token = gateway.machine_peer_token("mach-standby");
    let device = gateway
        .state()
        .auth_manager
        .validate_token(&token)
        .expect("peer device");
    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::View);

    let (read, _, listed) = gateway.post(&token, r#"{"op":"listThreads"}"#).await;
    let send = r#"{"op":"sendTurn","threadId":"thr-1","input":{"prompt":"hi","requestId":"r-1"}}"#;
    let (write, _, refused) = gateway.post(&token, send).await;
    crate::hub_runtime::chat_dispatch::use_test_stores(None);

    assert_eq!(read, 200, "{listed}");
    assert_eq!(write, 403, "{refused}");
    assert_eq!(refused["error"]["code"], "FORBIDDEN");
    gateway.stop().await;
}

#[tokio::test]
async fn a_standby_answers_supervisor_standby_naming_its_holder() {
    let gateway = Gateway::start().await;
    serve_test_hub().await;
    let token = gateway.machine_peer_token("mach-standby");

    crate::hub_runtime::stand_by_for_test(Some(("mach-b", "Laptop B")));
    let (status, _, body) = gateway.post(&token, r#"{"op":"listThreads"}"#).await;
    crate::hub_runtime::stand_by_for_test(None);
    crate::hub_runtime::chat_dispatch::use_test_stores(None);

    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], "SUPERVISOR_STANDBY");
    assert_eq!(body["error"]["details"]["holderMachineId"], "mach-b");
    gateway.stop().await;
}

#[tokio::test]
async fn a_malformed_body_is_400_and_an_outbox_op_finds_no_outbox() {
    let gateway = Gateway::start().await;
    serve_test_hub().await;
    let token = gateway.machine_peer_token("mach-standby");

    let mut answers = Vec::new();
    for (body, want) in [
        ("not json", (400, "INVALID_REQUEST")),
        (r#"{"op":"explode"}"#, (400, "INVALID_REQUEST")),
        (r#"{"op":"outboxList"}"#, (404, "NOT_FOUND")),
        (
            r#"{"op":"outboxDiscard","requestId":"req-1"}"#,
            (404, "NOT_FOUND"),
        ),
    ] {
        answers.push((body, want, gateway.post(&token, body).await));
    }
    crate::hub_runtime::chat_dispatch::use_test_stores(None);

    for (body, (want_status, want_code), (status, _, answer)) in answers {
        assert_eq!(status, want_status, "{body}: {answer}");
        assert_eq!(answer["error"]["code"], want_code, "{body}");
    }
    gateway.stop().await;
}

/// Records who each op ran as.
#[derive(Default)]
struct Recording(Mutex<Vec<(String, ChatCaller)>>);

#[async_trait]
impl ChatBackend for Recording {
    async fn run(&self, op: ChatOp, caller: ChatCaller) -> Result<Value, RequestFailure> {
        self.0.lock().unwrap().push((op.name().to_owned(), caller));
        Ok(json!({ "ran": op.name() }))
    }
}

#[tokio::test]
async fn peer_chat_accepts_memory_ops_for_hosted_bot_and_refuses_foreign_bot_409() {
    let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
    let work = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
    let ops = ferryx_hub::supervisor_home::SupervisorId::parse("ops").unwrap();
    let prev = crate::hub_runtime::set_hosted_state_for_test(Some(
        crate::hub_runtime::HostedBot::Bot(work),
    ));
    crate::hub_runtime::HOLDER_LOOKUP.cache_holder_for_test(
        &ops,
        Some(crate::remote::protocol::SupervisorBotHolder {
            machine_id: "mach-ops".into(),
            label: Some("Ops Box".into()),
            fence: 5,
            expires_in_secs: 60,
        }),
    );

    let gateway = Gateway::start().await;
    serve_test_hub().await;
    let token = gateway.machine_peer_token("mach-standby");

    // Memory ops for the addressed hosted bot (`work`) run through `/peer/chat` (D18).
    let (status, _, listed) = gateway
        .post(&token, r#"{"op":"queryMemories","supervisorId":"work"}"#)
        .await;
    assert_eq!(status, 200, "{listed}");
    let (status, _, stored) = gateway
        .post(
            &token,
            r#"{"op":"putMemory","supervisorId":"work","input":{"scope":"all_projects","content":"remember this"}}"#,
        )
        .await;
    assert_eq!(status, 200, "{stored}");
    let memory_id = stored["memory"]["memoryId"].as_str().unwrap().to_owned();
    let (status, _, forgotten) = gateway
        .post(
            &token,
            &json!({"op":"forgetMemory","supervisorId":"work","memoryId":memory_id}).to_string(),
        )
        .await;
    assert_eq!(status, 200, "{forgotten}");

    // An outbox op finds no outbox on `/peer/chat` for the hosted bot too.
    let (status, _, outbox_refusal) = gateway
        .post(&token, r#"{"op":"outboxList","supervisorId":"work"}"#)
        .await;
    assert_eq!(status, 404, "{outbox_refusal}");
    assert_eq!(outbox_refusal["error"]["code"], "NOT_FOUND");

    // Omitted `supervisorId` on peer routes addresses `"default"` -> refused 409 SUPERVISOR_NOT_HOSTED
    // when machine hosts `work`.
    let (status, _, default_omitted) = gateway.post(&token, r#"{"op":"queryMemories"}"#).await;
    assert_eq!(status, 409, "{default_omitted}");
    assert_eq!(
        default_omitted["error"]["code"],
        crate::hub_runtime::SUPERVISOR_NOT_HOSTED
    );

    // Foreign bot (`ops`) returns 409 SUPERVISOR_NOT_HOSTED with preserved holder details.
    let (status, _, foreign) = gateway
        .post(&token, r#"{"op":"queryMemories","supervisorId":"ops"}"#)
        .await;
    assert_eq!(status, 409, "{foreign}");
    assert_eq!(
        foreign["error"]["code"],
        crate::hub_runtime::SUPERVISOR_NOT_HOSTED
    );
    assert_eq!(foreign["error"]["details"]["holderMachineId"], "mach-ops");
    assert_eq!(foreign["error"]["details"]["holderLabel"], "Ops Box");

    // On a host running `default`, `/peer/chat` with `supervisorId:"work"` is refused 409.
    crate::hub_runtime::set_hosted_state_for_test(Some(crate::hub_runtime::HostedBot::Bot(
        ferryx_hub::supervisor_home::SupervisorId::default(),
    )));
    let (status, _, wrong_work) = gateway
        .post(&token, r#"{"op":"queryMemories","supervisorId":"work"}"#)
        .await;
    assert_eq!(status, 409, "{wrong_work}");
    assert_eq!(
        wrong_work["error"]["code"],
        crate::hub_runtime::SUPERVISOR_NOT_HOSTED
    );

    crate::hub_runtime::chat_dispatch::use_test_stores(None);
    crate::hub_runtime::HOLDER_LOOKUP.cache_holder_for_test(&ops, None);
    crate::hub_runtime::set_hosted_state_for_test(prev);
    gateway.stop().await;
}

#[tokio::test]
async fn the_holder_runs_a_peer_op_as_the_calling_machine() {
    let backend = Recording::default();
    let op: ChatOp = serde_json::from_value(json!({"op": "listThreads"})).expect("op");
    let response = run_for_peer(&backend, "mach-standby".into(), op).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        *backend.0.lock().unwrap(),
        vec![(
            "listThreads".to_owned(),
            ChatCaller::PeerMachine("mach-standby".into())
        )]
    );
}

/// An older standby's chat turn, stop, stream and outbox ops are refused and never reach the
/// holder's hub: a send as not sent, a stop or stream as retired, the outbox as absent. Each is a
/// 4xx, which an older standby's outbox driver takes as a definite refusal, never a retry.
#[tokio::test]
async fn an_older_standbys_turn_ops_are_refused_as_retired() {
    let retired = ferryx_hub::supervisor_chat::ops::CHAT_TURN_RETIRED;
    let backend = Recording::default();
    for (raw, status, code) in [
        (
            json!({"op": "sendTurn", "threadId": "thr-1", "input": {"prompt": "hi", "requestId": "r-1"}}),
            StatusCode::GONE,
            "INVALID_REQUEST",
        ),
        (
            json!({"op": "cancelTurn", "threadId": "thr-1", "requestId": "r-1"}),
            StatusCode::GONE,
            retired,
        ),
        (
            json!({"op": "resumeStream", "threadId": "thr-1"}),
            StatusCode::GONE,
            retired,
        ),
        (
            json!({"op": "outboxList"}),
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
        ),
        (
            json!({"op": "outboxDiscard", "requestId": "r-1"}),
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
        ),
    ] {
        let op: ChatOp = serde_json::from_value(raw.clone()).expect("op");
        let response = run_for_peer(&backend, "mach-standby".into(), op).await;
        assert_eq!(response.status(), status, "{raw}");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["error"]["code"], code, "{value}");
    }
    assert!(backend.0.lock().unwrap().is_empty());
}
