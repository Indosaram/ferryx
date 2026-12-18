use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use serde_json::{json, Value};

use super::*;

const LIMIT: Duration = Duration::from_secs(10);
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

#[test]
fn the_peer_chat_route_is_end_to_end_only() {
    use crate::remote::relay_server::{allowed_http_route, E2E_ONLY_ROUTES};
    assert!(E2E_ONLY_ROUTES
        .iter()
        .any(|(method, parts)| *method == "POST" && parts.join("/") == "supervisor/peer/chat"));
    assert!(!allowed_http_route(
        &axum::http::Method::POST,
        "supervisor/peer/chat"
    ));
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
async fn a_malformed_body_or_a_per_machine_op_is_400() {
    let gateway = Gateway::start().await;
    serve_test_hub().await;
    let token = gateway.machine_peer_token("mach-standby");

    let mut answers = Vec::new();
    for body in [
        "not json",
        r#"{"op":"explode"}"#,
        r#"{"op":"queryMemories"}"#,
        r#"{"op":"forgetMemory","memoryId":"m-1"}"#,
        r#"{"op":"outboxList"}"#,
    ] {
        answers.push((body, gateway.post(&token, body).await));
    }
    crate::hub_runtime::chat_dispatch::use_test_stores(None);

    for (body, (status, _, answer)) in answers {
        assert_eq!(status, 400, "{body}: {answer}");
        assert_eq!(answer["error"]["code"], "INVALID_REQUEST", "{body}");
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
async fn the_holder_runs_a_peer_op_as_the_calling_machine() {
    let backend = Recording::default();
    let op: ChatOp = serde_json::from_value(json!({
        "op": "sendTurn",
        "threadId": "thr-1",
        "input": {"prompt": "hi", "requestId": "r-1"},
    }))
    .expect("op");
    let response = run_for_peer(&backend, "mach-standby".into(), op).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        *backend.0.lock().unwrap(),
        vec![(
            "sendTurn".to_owned(),
            ChatCaller::PeerMachine("mach-standby".into())
        )]
    );
}
