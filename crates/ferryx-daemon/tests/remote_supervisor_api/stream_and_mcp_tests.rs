use super::*;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Mutex;

const LIMIT: Duration = Duration::from_secs(10);

struct Recorder {
    ops: Mutex<Vec<serde_json::Value>>,
}

impl Recorder {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ops: Mutex::new(Vec::new()),
        })
    }

    fn ops(&self) -> Vec<serde_json::Value> {
        self.ops.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl DeviceDispatch for Recorder {
    async fn run(&self, op: ChatOp) -> Result<serde_json::Value, RequestFailure> {
        let name = op.name();
        self.ops
            .lock()
            .unwrap()
            .push(serde_json::to_value(&op).expect("op json"));
        Ok(json!({ "answered": name }))
    }
}

struct TestGateway {
    _root: tempfile::TempDir,
    daemon: crate::daemon::server::DaemonServer,
    addr: SocketAddr,
    tasks: tokio::task::JoinSet<()>,
}

impl TestGateway {
    async fn start(dispatch: Arc<dyn DeviceDispatch>) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let daemon = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("data/config")),
            Some(root.path().join("data/auth")),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let router = create_remote_router(daemon.remote_state().clone());
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move { axum::serve(listener, router).await.expect("serve") });
        dispatch_for_test(Some(dispatch));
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

    fn token(&self, permission: DevicePermission, scope: DeviceAccessScope) -> String {
        let auth = &self.state().auth_manager;
        let pin = auth.issue_test_grant(permission, scope).expect("pin");
        auth.exchange_pairing_code(&pin, "stream/mcp fixture")
            .expect("token")
            .0
    }

    fn owner_token(&self) -> String {
        let token = self.token(DevicePermission::Control, DeviceAccessScope::Machine);
        let device = self
            .state()
            .auth_manager
            .validate_token(&token)
            .expect("fixture device");
        self.state()
            .set_agent_control(true, Vec::new())
            .expect("enable fixture control");
        self.state().agent_control_policy.restrict_to([device.id]);
        token
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        token: &str,
        body: Option<serde_json::Value>,
    ) -> (u16, serde_json::Value) {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(LIMIT)
            .build()
            .expect("client");
        let mut request = client
            .request(method, format!("http://{}{path}", self.addr))
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = tokio::time::timeout(LIMIT, request.send())
            .await
            .expect("bounded")
            .expect("response");
        let status = response.status().as_u16();
        (
            status,
            response.json().await.unwrap_or(serde_json::Value::Null),
        )
    }

    async fn stop(mut self) {
        crate::hub_runtime::stand_by_for_test(None);
        dispatch_for_test(None);
        self.tasks.shutdown().await;
    }
}

/// An older app's stream, turn, stop and outbox routes stay routed and are answered on every lease
/// role and for a view-only device, without reaching the dispatcher, as that app reads best
/// (origin/main `SupervisorChatSurface.tsx`): a send `410 INVALID_REQUEST` with a `userMessage`
/// saying it was not sent (one of the refusals it gives back to the composer), the outbox `404`
/// (no outbox there), a stream or stop `410 CHAT_TURN_RETIRED`. A mirror device is still refused
/// first.
#[tokio::test]
async fn an_older_apps_turn_routes_answer_gone() {
    let recorder = Recorder::new();
    let gateway = TestGateway::start(recorder.clone()).await;
    let token = gateway.owner_token();
    let retired = ferryx_hub::supervisor_chat::ops::CHAT_TURN_RETIRED;
    let routes = [
        (
            reqwest::Method::GET,
            "/api/v1/supervisor/chat/threads/thr-1/stream?afterSeq=7",
            None,
            (410, retired),
        ),
        (
            reqwest::Method::POST,
            "/api/v1/supervisor/chat/threads/thr-1/turns",
            Some(json!({"prompt": "hi", "requestId": "req-1"})),
            (410, "INVALID_REQUEST"),
        ),
        (
            reqwest::Method::POST,
            "/api/v1/supervisor/chat/threads/thr-1/turns/req-1/cancel",
            None,
            (410, retired),
        ),
        (
            reqwest::Method::GET,
            "/api/v1/supervisor/chat/outbox",
            None,
            (404, "NOT_FOUND"),
        ),
        (
            reqwest::Method::DELETE,
            "/api/v1/supervisor/chat/outbox/req-1",
            None,
            (404, "NOT_FOUND"),
        ),
    ];
    let assert_gone = |answers: Vec<(u16, serde_json::Value)>| {
        for ((_, path, _, (want_status, want_code)), (status, body)) in routes.iter().zip(answers) {
            assert_eq!(status, *want_status, "{path}: {body}");
            assert_eq!(body["error"]["code"], *want_code, "{path}: {body}");
            // Only the send says it was not sent, in the words an older app shows as they are.
            assert_eq!(
                body["error"]["details"]["userMessage"].is_string(),
                *want_code == "INVALID_REQUEST",
                "{path}: {body}"
            );
        }
    };
    let mut answers = Vec::new();
    for (method, path, body, _) in &routes {
        answers.push(
            gateway
                .call(method.clone(), path, &token, body.clone())
                .await,
        );
    }
    assert_gone(answers);

    crate::hub_runtime::stand_by_for_test(Some(("mach-b", "Laptop B")));
    let mut answers = Vec::new();
    for (method, path, body, _) in &routes {
        answers.push(
            gateway
                .call(method.clone(), path, &token, body.clone())
                .await,
        );
    }
    assert_gone(answers);
    crate::hub_runtime::stand_by_for_test(None);

    let device = gateway
        .state()
        .auth_manager
        .validate_token(&token)
        .expect("fixture device");
    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::View);
    let mut answers = Vec::new();
    for (method, path, body, _) in &routes {
        answers.push(
            gateway
                .call(method.clone(), path, &token, body.clone())
                .await,
        );
    }
    assert_gone(answers);

    let mirror = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
    for (method, path, body, _) in &routes {
        let (status, answer) = gateway
            .call(method.clone(), path, &mirror, body.clone())
            .await;
        assert_eq!(status, 403, "{method} {path}: {answer}");
    }
    assert!(recorder.ops().is_empty(), "{:?}", recorder.ops());
    gateway.stop().await;
}

#[tokio::test]
async fn http_list_mcp_servers_dispatches_read_only_and_mounts_no_write_routes() {
    let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
    let work = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
    let prev = crate::hub_runtime::set_hosted_state_for_test(Some(
        crate::hub_runtime::HostedBot::Bot(work),
    ));

    let recorder = Recorder::new();
    let gateway = TestGateway::start(recorder.clone()).await;
    let token = gateway.owner_token();
    let get = reqwest::Method::GET;

    let (status, body) = gateway
        .call(
            get.clone(),
            "/api/v1/supervisor/mcp-servers?supervisorId=work",
            &token,
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(recorder.ops(), vec![json!({"op": "listMcpServers"})]);

    // Foreign bot is refused with 409 SUPERVISOR_NOT_HOSTED.
    let (status, body) = gateway
        .call(
            get.clone(),
            "/api/v1/supervisor/mcp-servers?supervisorId=ops",
            &token,
            None,
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        body["error"]["code"],
        crate::hub_runtime::SUPERVISOR_NOT_HOSTED
    );

    // No MCP write routes exist on the device API.
    for (method, path, payload) in [
        (
            reqwest::Method::POST,
            "/api/v1/supervisor/mcp-servers",
            Some(json!({"name": "bad", "url": "https://example.com"})),
        ),
        (
            reqwest::Method::PUT,
            "/api/v1/supervisor/mcp-servers",
            Some(json!({})),
        ),
        (
            reqwest::Method::DELETE,
            "/api/v1/supervisor/mcp-servers/s-1",
            None,
        ),
    ] {
        let (status, body) = gateway.call(method.clone(), path, &token, payload).await;
        assert!(
            matches!(status, 404 | 405),
            "{method} {path} must not be routed: {status} {body}"
        );
    }

    // Standby refuses with 409 SUPERVISOR_STANDBY.
    crate::hub_runtime::stand_by_for_test(Some(("mach-b", "Laptop B")));
    let (status, body) = gateway
        .call(get, "/api/v1/supervisor/mcp-servers", &token, None)
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        body["error"]["code"],
        ferryx_hub::holder::SUPERVISOR_STANDBY
    );
    assert_eq!(recorder.ops().len(), 1);

    crate::hub_runtime::set_hosted_state_for_test(prev);
    gateway.stop().await;
}
