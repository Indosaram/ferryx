use std::sync::Mutex;

use ferryx_hub::sync::MemoryExchangeResponse;
use serde_json::{json, Value};

use super::*;
use crate::remote::auth::{DeviceAccessScope, DevicePermission};

const ROUTE: &str = "supervisor/peer/memory-sync";

/// Answers every round with `answer` and keeps the requests it was given.
struct FakeBackend {
    seen: Mutex<Vec<MemoryExchangeRequest>>,
    answer: MemoryExchangeResponse,
}

impl FakeBackend {
    fn answering(applied: usize) -> Self {
        Self {
            seen: Mutex::default(),
            answer: MemoryExchangeResponse {
                applied,
                skipped: 0,
                rejected_secrets: 0,
                rows: Vec::new(),
                rows_through: 9,
                more: false,
                supervisor_id: None,
                agent_memory: None,
            },
        }
    }

    fn seen(&self) -> Vec<MemoryExchangeRequest> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl MemoryBackend for FakeBackend {
    async fn run(
        &self,
        op: ferryx_hub::supervisor_chat::ops::ChatOp,
    ) -> Result<Value, RequestFailure> {
        panic!("the exchange route ran a memory op: {}", op.name());
    }

    async fn apply_exchange(
        &self,
        request: MemoryExchangeRequest,
    ) -> Result<MemoryExchangeResponse, RequestFailure> {
        self.seen.lock().unwrap().push(request);
        Ok(self.answer.clone())
    }
}

fn daemon() -> (tempfile::TempDir, crate::daemon::server::DaemonServer) {
    let root = tempfile::tempdir().unwrap();
    let daemon = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("data/config")),
        Some(root.path().join("data/auth")),
    );
    (root, daemon)
}

/// A device issued from an account grant the account vouched was requested by `machine_id`.
fn machine_peer_token(state: &RemoteGatewayState, machine_id: &str) -> String {
    let pairing = format!("peer-grant-{machine_id}");
    state
        .auth_manager
        .register_account_machine_capability(
            &pairing,
            DevicePermission::Control,
            DeviceAccessScope::Machine,
            None,
            Some(machine_id.to_owned()),
        )
        .unwrap();
    state
        .auth_manager
        .exchange_pairing_code_with_installation(&pairing, "standby", Some(machine_id))
        .unwrap()
        .0
}

/// A phone: a machine Control grant without the account's machine claim.
fn phone_token(state: &RemoteGatewayState, installation_id: &str) -> String {
    let pairing = format!("phone-grant-{installation_id}");
    state
        .auth_manager
        .register_scoped_pairing_capability_with_attach(
            &pairing,
            DevicePermission::Control,
            DeviceAccessScope::Machine,
            None,
        )
        .unwrap();
    state
        .auth_manager
        .exchange_pairing_code_with_installation(&pairing, "phone", Some(installation_id))
        .unwrap()
        .0
}

fn bearer(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
    headers
}

async fn json_body(response: Response) -> (u16, Value) {
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn exchange(from: &str, pull_since: i64) -> Vec<u8> {
    json!({"fromMachineId": from, "pushed": [], "pullSince": pull_since})
        .to_string()
        .into_bytes()
}

#[tokio::test]
async fn the_route_is_end_to_end_only() {
    let state = crate::remote::relay_server::RelayState::new(vec![]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, crate::remote::relay_server::relay_router(state)).await;
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("http://{addr}/host/m1/api/v1/{ROUTE}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UPGRADE_REQUIRED);
    server.abort();
}

#[tokio::test]
async fn a_standby_serves_one_round_recorded_under_the_admitted_machine() {
    let (_root, daemon) = daemon();
    let state = daemon.remote_state();
    state.agent_control_policy.set_enabled(false);
    let token = machine_peer_token(state, "mach-standby");
    let backend = FakeBackend::answering(2);

    crate::hub_runtime::stand_by_for_test(Some(("mach-holder", "Laptop H")));
    assert!(
        crate::hub_runtime::standby_refusal().is_some(),
        "on standby"
    );
    let response = serve_peer_memory_sync(
        state,
        &bearer(&token),
        &exchange("mach-spoofed", 4),
        &backend,
    )
    .await;
    crate::hub_runtime::stand_by_for_test(None);

    let (status, body) = json_body(response).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["applied"], 2);
    assert_eq!(body["rowsThrough"], 9);
    assert_eq!(body["more"], false);
    let seen = backend.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].from_machine_id, "mach-standby",
        "the round is the admitted machine's, not the one the body names"
    );
    assert_eq!(seen[0].pull_since, 4);
}

#[tokio::test]
async fn a_device_that_is_not_a_machine_of_this_account_is_refused() {
    let (_root, daemon) = daemon();
    let state = daemon.remote_state();
    state.agent_control_policy.set_enabled(false);
    let token = phone_token(state, "mach-standby");
    let backend = FakeBackend::answering(1);

    let response = serve_peer_memory_sync(
        state,
        &bearer(&token),
        &exchange("mach-standby", 0),
        &backend,
    )
    .await;
    let (status, body) = json_body(response).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");

    let response = serve_peer_memory_sync(
        state,
        &HeaderMap::new(),
        &exchange("mach-standby", 0),
        &backend,
    )
    .await;
    assert_eq!(response.status().as_u16(), 401);
    assert!(backend.seen().is_empty(), "nothing was exchanged");
}

#[tokio::test]
async fn a_malformed_round_is_400_and_exchanges_nothing() {
    let (_root, daemon) = daemon();
    let state = daemon.remote_state();
    let token = machine_peer_token(state, "mach-standby");
    let backend = FakeBackend::answering(1);

    for body in [
        &b"not json"[..],
        br#"{"pushed":[]}"#,
        br#"{"pullSince":"x"}"#,
    ] {
        let response = serve_peer_memory_sync(state, &bearer(&token), body, &backend).await;
        let (status, answer) = json_body(response).await;
        assert_eq!(status, 400, "{answer}");
        assert_eq!(answer["error"]["code"], "INVALID_REQUEST");
    }
    assert!(backend.seen().is_empty());
}

#[tokio::test]
async fn a_malformed_or_foreign_bot_round_is_refused() {
    let (_root, daemon) = daemon();
    let state = daemon.remote_state();
    let token = machine_peer_token(state, "mach-standby");
    let backend = FakeBackend::answering(1);

    let malformed = json!({
        "fromMachineId": "mach-standby",
        "pushed": [],
        "pullSince": 0,
        "supervisorId": "../escape"
    })
    .to_string()
    .into_bytes();
    let response = serve_peer_memory_sync(state, &bearer(&token), &malformed, &backend).await;
    let (status, answer) = json_body(response).await;
    assert_eq!(status, 400, "{answer}");
    assert_eq!(answer["error"]["code"], "INVALID_REQUEST");
    assert!(backend.seen().is_empty());

    struct ForeignBackend;
    #[async_trait::async_trait]
    impl MemoryBackend for ForeignBackend {
        async fn run(
            &self,
            op: ferryx_hub::supervisor_chat::ops::ChatOp,
        ) -> Result<Value, RequestFailure> {
            panic!("unexpected memory op: {}", op.name());
        }
        async fn apply_exchange(
            &self,
            _request: MemoryExchangeRequest,
        ) -> Result<MemoryExchangeResponse, RequestFailure> {
            Err(RequestFailure::new(
                "SUPERVISOR_NOT_HOSTED",
                "not hosted here",
            ))
        }
    }
    let work = json!({
        "fromMachineId": "mach-standby",
        "pushed": [],
        "pullSince": 0,
        "supervisorId": "work"
    })
    .to_string()
    .into_bytes();
    let response = serve_peer_memory_sync(state, &bearer(&token), &work, &ForeignBackend).await;
    let (status, answer) = json_body(response).await;
    assert_eq!(status, 409, "{answer}");
    assert_eq!(answer["error"]["code"], "SUPERVISOR_NOT_HOSTED");

    struct EchoBotBackend(Mutex<Vec<MemoryExchangeRequest>>);
    #[async_trait::async_trait]
    impl MemoryBackend for EchoBotBackend {
        async fn run(
            &self,
            op: ferryx_hub::supervisor_chat::ops::ChatOp,
        ) -> Result<Value, RequestFailure> {
            panic!("unexpected memory op: {}", op.name());
        }
        async fn apply_exchange(
            &self,
            request: MemoryExchangeRequest,
        ) -> Result<MemoryExchangeResponse, RequestFailure> {
            let supervisor_id = Some(request.parse_supervisor_id().unwrap().as_str().to_owned());
            self.0.lock().unwrap().push(request);
            Ok(MemoryExchangeResponse {
                applied: 1,
                skipped: 0,
                rejected_secrets: 0,
                rows: Vec::new(),
                rows_through: 10,
                more: false,
                supervisor_id,
                agent_memory: None,
            })
        }
    }
    let echo = EchoBotBackend(Mutex::default());
    let response = serve_peer_memory_sync(state, &bearer(&token), &work, &echo).await;
    let (status, answer) = json_body(response).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["supervisorId"], "work");
    let seen = echo.0.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].from_machine_id, "mach-standby");
    assert_eq!(seen[0].supervisor_id.as_deref(), Some("work"));

    let overlong = "a".repeat(ferryx_hub::supervisor_home::MAX_SUPERVISOR_ID_LEN + 1);
    for bad in [
        json!(null),
        json!(7),
        json!(false),
        json!(["work"]),
        json!("../escape"),
        json!(overlong),
    ] {
        let payload = json!({
            "fromMachineId": "mach-standby",
            "pushed": [],
            "pullSince": 0,
            "supervisorId": bad,
        })
        .to_string()
        .into_bytes();
        let response = serve_peer_memory_sync(state, &bearer(&token), &payload, &backend).await;
        let (status, answer) = json_body(response).await;
        assert_eq!(status, 400, "bad={bad} answer={answer}");
        assert_eq!(answer["error"]["code"], "INVALID_REQUEST");
    }
    assert!(backend.seen().is_empty());
}
