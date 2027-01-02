//! The Supervisor routes over the real router, against a daemon that never opened the hub.
//! The hub's process-global view is not set in unit tests, so these pin the hub-absent answers,
//! the access rules, and the machine event the phone refetches on.

use super::*;
use ferryx_agent_control_proto::AgentControlOp;
use std::net::SocketAddr;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(10);

struct Gateway {
    _root: tempfile::TempDir,
    daemon: crate::daemon::server::DaemonServer,
    addr: SocketAddr,
    tasks: tokio::task::JoinSet<()>,
}

impl Gateway {
    async fn start() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let daemon = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("data/config")),
            Some(root.path().join("data/auth")),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        // Agent control is off on a fresh daemon (the owner opts in); every route here is an
        // agent-control route, so the fixture is the owner who turned it on. The off state is
        // pinned by `with_agent_control_off_a_machine_control_device_cannot_mutate`.
        daemon.remote_state().agent_control_policy.set_enabled(true);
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

    fn token(&self, permission: DevicePermission, scope: DeviceAccessScope) -> String {
        let auth = &self.state().auth_manager;
        let pin = auth.issue_test_grant(permission, scope).expect("pin");
        auth.exchange_pairing_code(&pin, "supervisor fixture")
            .expect("token")
            .0
    }

    fn authorized_machine_token(&self) -> String {
        let token = self.token(DevicePermission::Control, DeviceAccessScope::Machine);
        let device = self
            .state()
            .auth_manager
            .validate_token(&token)
            .expect("fixture device");
        // Pairing a fresh machine does not opt it into agent control. Explicitly grant
        // only this fixture device access before testing the downstream hub/body contract.
        self.state()
            .set_agent_control(true, Vec::new())
            .expect("enable fixture control");
        self.state().agent_control_policy.restrict_to([device.id]);
        token
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> (u16, Option<String>, serde_json::Value) {
        let response = tokio::time::timeout(LIMIT, request.send())
            .await
            .expect("bounded")
            .expect("response");
        let status = response.status().as_u16();
        let cache = response
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response.json().await.unwrap_or(serde_json::Value::Null);
        (status, cache, body)
    }

    async fn get(&self, path: &str, token: &str) -> (u16, Option<String>, serde_json::Value) {
        self.send(
            client()
                .get(format!("http://{}{path}", self.addr))
                .bearer_auth(token),
        )
        .await
    }

    async fn post(&self, token: &str, body: &str) -> (u16, Option<String>, serde_json::Value) {
        self.post_to("/api/v1/supervisor/pause", token, body).await
    }

    async fn post_to(
        &self,
        path: &str,
        token: &str,
        body: &str,
    ) -> (u16, Option<String>, serde_json::Value) {
        self.send(
            client()
                .post(format!("http://{}{path}", self.addr))
                .bearer_auth(token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_owned()),
        )
        .await
    }

    async fn stop(mut self) {
        self.tasks.shutdown().await;
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(LIMIT)
        .build()
        .expect("client")
}

const PAUSE: &str = r#"{"laneKey":"ledger","paused":true}"#;

#[tokio::test]
async fn a_mirror_device_cannot_read_the_supervisor() {
    let gateway = Gateway::start().await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
    gateway
        .state()
        .set_agent_control(true, Vec::new())
        .expect("enable policy to exercise scope denial");

    let (status, _, body) = gateway.get("/api/v1/supervisor", &token).await;

    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    gateway.stop().await;
}

#[tokio::test]
async fn a_device_outside_the_agent_control_allowlist_cannot_pause_a_lane() {
    // A view-only machine grant cannot be issued, so the refused writer is a machine-control
    // device that the agent-control policy no longer admits.
    let gateway = Gateway::start().await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    // Agent control stays on; only the allowlist leaves this device out.
    assert!(gateway.state().agent_control_policy.enabled());
    gateway
        .state()
        .agent_control_policy
        .restrict_to(["another-device"]);

    let (status, _, body) = gateway.post(&token, PAUSE).await;

    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    gateway.stop().await;
}

#[tokio::test]
async fn with_agent_control_off_a_machine_control_device_cannot_mutate() {
    let gateway = Gateway::start().await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    gateway.state().agent_control_policy.set_enabled(false);

    let (status, _, body) = gateway.post(&token, PAUSE).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    let request = r#"{"requestId":"off-1","action":"message","payload":{"text":"hi"}}"#;
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/request", &token, request)
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    gateway.stop().await;
}

#[tokio::test]
async fn with_agent_control_off_reads_and_malformed_bodies_are_forbidden() {
    let gateway = Gateway::start().await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    gateway.state().agent_control_policy.set_enabled(false);

    let (status, _, body) = gateway.get("/api/v1/supervisor", &token).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    // Authorization remains ahead of both valid hub operations and malformed body handling.
    for request in [PAUSE, "not json"] {
        let (status, _, body) = gateway.post(&token, request).await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(body["error"]["code"], "FORBIDDEN");
    }
    gateway.stop().await;
}

#[tokio::test]
async fn a_machine_control_device_reads_the_snapshot_shape_without_a_hub() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();

    let (status, cache, body) = gateway.get("/api/v1/supervisor", &token).await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    assert_eq!(body["hub"]["available"], false);
    assert_eq!(body["hub"]["running"], false);
    assert!(body["hub"]["error"].is_null(), "{body}");
    // No lease client in this daemon: it runs its own hub as an unleased holder.
    assert_eq!(body["hub"]["role"], "holder", "{body}");
    assert_eq!(body["hub"]["fence"], 0);
    assert!(body["hub"]["holderPaired"].is_boolean());
    assert_eq!(body["hub"]["unmappedHosts"], serde_json::json!([]));
    assert_eq!(body["hub"]["unreachableHosts"], serde_json::json!([]));
    for list in ["lanes", "watched", "actions"] {
        assert!(body[list].is_array(), "{list} in {body}");
    }
    gateway.stop().await;
}

#[tokio::test]
async fn a_pause_without_an_open_hub_is_supervisor_unavailable() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();

    let (status, _, body) = gateway.post(&token, PAUSE).await;

    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    gateway.stop().await;
}

#[tokio::test]
async fn a_malformed_pause_body_is_an_invalid_request() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();

    for body in [
        r#"{"laneKey":"ledger"}"#,
        r#"{"laneKey":"ledger","paused":"yes"}"#,
        "not json",
    ] {
        let (status, _, answer) = gateway.post(&token, body).await;

        assert_eq!(status, 400, "{body} -> {answer}");
        assert_eq!(answer["error"]["code"], "INVALID_REQUEST", "{body}");
    }
    gateway.stop().await;
}

#[tokio::test]
async fn a_start_without_an_open_hub_is_supervisor_unavailable() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();

    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/start", &token, "")
        .await;

    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    gateway.stop().await;
}

#[tokio::test]
async fn a_start_on_standby_is_409_supervisor_standby_naming_the_holder() {
    let refused = start_refusal(&HubStartError::Standby {
        holder_machine_id: Some("mach-b".into()),
        holder_label: Some("Laptop B".into()),
    });
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(refused.into_body(), 64 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(body["error"]["code"], SUPERVISOR_STANDBY_CODE);
    assert_eq!(body["error"]["details"]["holderMachineId"], "mach-b");
    assert_eq!(body["error"]["details"]["holderLabel"], "Laptop B");
}

#[tokio::test]
async fn only_an_admitted_machine_control_device_may_start_the_hub() {
    let gateway = Gateway::start().await;
    let mirror = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let outsider = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    gateway
        .state()
        .set_agent_control(true, Vec::new())
        .expect("enable policy to exercise denials");
    gateway
        .state()
        .agent_control_policy
        .restrict_to(["another-device"]);

    for token in [&mirror, &outsider] {
        let (status, _, body) = gateway.post_to("/api/v1/supervisor/start", token, "").await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(body["error"]["code"], "FORBIDDEN");
    }
    gateway.stop().await;
}

/// A phone request, conversation, memory or pause on a standby is 409 SUPERVISOR_STANDBY with
/// the holder in `details`, so the phone switches to it.
#[tokio::test]
async fn a_request_on_standby_is_409_supervisor_standby_naming_the_holder() {
    let failure = ferryx_hub::holder::standby_failure(Some("mach-b"), Some("Laptop B"));
    for refused in [
        service_refusal(&failure),
        pause_refusal(&LanePauseError::Supervisor(failure.clone())),
    ] {
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(refused.into_body(), 64 * 1024)
                .await
                .expect("body"),
        )
        .expect("json");
        assert_eq!(body["error"]["code"], SUPERVISOR_STANDBY_CODE);
        assert_eq!(body["error"]["details"]["holderMachineId"], "mach-b");
        assert_eq!(body["error"]["details"]["holderLabel"], "Laptop B");
    }
}

/// Over the real routes: with a hub open, a standby still answers a phone's request,
/// conversation and memory read 409 SUPERVISOR_STANDBY naming the holder, never its own state.
#[tokio::test]
async fn on_standby_the_phone_routes_answer_409_with_the_holder() {
    let gateway = Gateway::start().await;
    let (pool, goal_id, project_id) = populate(&gateway).await;
    let token = gateway.authorized_machine_token();
    crate::hub_runtime::stand_by_for_test(Some(("mach-b", "Laptop B")));

    let pause = serde_json::json!({"requestId": "qa-standby-1", "projectId": project_id, "goalId": goal_id,
        "expectedRevision": 1, "action": "pause", "payload": {"reason": "phone"}});
    let request = gateway
        .post_to("/api/v1/supervisor/request", &token, &pause.to_string())
        .await;
    let conversation = gateway
        .get(
            &format!("/api/v1/supervisor/conversation?projectId={project_id}"),
            &token,
        )
        .await;
    let memory = gateway.get("/api/v1/supervisor/memory", &token).await;
    crate::hub_runtime::stand_by_for_test(None);

    for (route, (status, _, body)) in [
        ("request", request),
        ("conversation", conversation),
        ("memory", memory),
    ] {
        assert_eq!(status, 409, "{route}: {body}");
        assert_eq!(
            body["error"]["code"], SUPERVISOR_STANDBY_CODE,
            "{route}: {body}"
        );
        assert_eq!(
            body["error"]["details"]["holderMachineId"], "mach-b",
            "{route}"
        );
        assert_eq!(
            body["error"]["details"]["holderLabel"], "Laptop B",
            "{route}"
        );
    }
    assert_eq!(
        goal_row(&pool, &goal_id).await,
        ("ready".into(), 1),
        "the standby changed nothing"
    );
    gateway.stop().await;
}

/// Observations need the agent-control grant: a view-only device (only a mirror device can
/// be view-only), a mirror Control device and a machine device outside the policy are refused
/// 403 before the hub is consulted; an admitted machine Control device reaches it (503 here,
/// no hub open).
#[tokio::test]
async fn only_an_admitted_machine_control_device_may_send_observations() {
    let gateway = Gateway::start().await;
    let view = gateway.token(DevicePermission::View, DeviceAccessScope::Mirror);
    let mirror = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let outsider = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    let control = gateway.authorized_machine_token();
    let observation =
        serde_json::json!({"kind": "keystrokes", "sessionId": "pane-1", "nowMs": 1}).to_string();

    for token in [&view, &mirror, &outsider] {
        let (status, _, body) = gateway
            .post_to("/api/v1/supervisor/observe", token, &observation)
            .await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(body["error"]["code"], "FORBIDDEN");
    }
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/observe", &control, &observation)
        .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    gateway.stop().await;
}

/// An observation writes to the holder's hub, so the observe route is a mutating call: an
/// admitted machine device that is view-only still reads the supervisor (a non-mutating
/// call) but is refused 403 on observe and on pause, before the hub is consulted. With
/// Control the same device reaches the hub (503 here, none open).
#[tokio::test]
async fn a_view_only_machine_device_reads_but_cannot_observe_or_pause() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();
    let device = gateway
        .state()
        .auth_manager
        .validate_token(&token)
        .expect("fixture device");
    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::View);
    let observation =
        serde_json::json!({"kind": "keystrokes", "sessionId": "pane-1", "nowMs": 1}).to_string();

    let (status, _, body) = gateway.get("/api/v1/supervisor", &token).await;
    assert_eq!(status, 200, "a view-only device reads the snapshot: {body}");
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/observe", &token, &observation)
        .await;
    assert_eq!(status, 403, "observe is mutating: {body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    let (status, _, body) = gateway.post(&token, PAUSE).await;
    assert_eq!(status, 403, "pause is mutating: {body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");

    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::Control);
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/observe", &token, &observation)
        .await;
    assert_eq!(
        status, 503,
        "a Control device passes the grant check: {body}"
    );
    assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    gateway.stop().await;
}

#[tokio::test]
async fn lane_lifecycle_route_requires_machine_control_and_reaches_local_hub() {
    let gateway = Gateway::start().await;
    let view = gateway.token(DevicePermission::View, DeviceAccessScope::Mirror);
    let mirror = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let outsider = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    let control = gateway.authorized_machine_token();
    let payload = serde_json::json!({ "operation": "read", "body": {} }).to_string();

    for token in [&view, &mirror, &outsider] {
        let (status, _, body) = gateway
            .post_to("/api/v1/supervisor/lane-lifecycle", token, &payload)
            .await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(body["error"]["code"], "FORBIDDEN");
    }
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/lane-lifecycle", &control, &payload)
        .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    gateway.stop().await;
}

#[tokio::test]
async fn the_capability_is_absent_while_the_hub_is_closed() {
    let gateway = Gateway::start().await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);

    let (status, _, body) = gateway.get("/api/v1/capabilities", &token).await;

    assert_eq!(status, 200, "{body}");
    let capabilities = body["capabilities"].as_array().expect("capabilities");
    assert!(
        capabilities
            .iter()
            .any(|value| value == ferryx_agent_control_proto::AGENT_CONTROL_CAPABILITY),
        "a machine Control device sees agent control: {body}"
    );
    assert!(
        !capabilities
            .iter()
            .any(|value| value == SUPERVISOR_CAPABILITY),
        "{body}"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn supervisor_input_is_published_as_a_machine_event() {
    let gateway = Gateway::start().await;
    let services = gateway
        .state()
        .machine_services
        .as_ref()
        .expect("machine services");
    let mut events = services.workspaces.machine_events.subscribe();

    // A supervisor send, even a refused one, is audited input the Supervisor view lists.
    let _refused = agent_control_service::handle_as(
        gateway.state(),
        AgentControlOp::Send {
            expected_conversation_id: None,
            session_id: "missing-pane".into(),
            text: "go".into(),
            request_id: None,
            receipt: false,
        },
        "owner",
        None,
    )
    .await;

    let event = tokio::time::timeout(LIMIT, async {
        loop {
            let event = events.recv().await.expect("machine event");
            if event["type"] == agent_control_service::SUPERVISOR_CHANGED_MACHINE_EVENT {
                return event;
            }
        }
    })
    .await
    .expect("supervisorChanged is published");
    assert_eq!(event["payload"]["sessionId"], "missing-pane");
    gateway.stop().await;
}

// ---------------------------------------------------------------------------------------------
// The unified supervisor API (todo 13) over the real router: a populated hub for the authorized
// 200 / stale 409 / malformed 400 paths, mirror 403, and a closed hub's 503.

const OWNER: &str = "desktop:qa-owner";

/// A hub with one owner, one project and one admitted live goal; returns (goal id, project id).
async fn populate(gateway: &Gateway) -> (ferryx_hub::goals::SqlitePool, String, String) {
    use ferryx_hub::supervisor as sv;
    let pool = ferryx_hub::storage::memory().await.expect("hub db");
    let (identity, project, _) = sv::provision_owner(
        &pool,
        OWNER,
        "qa-supervisor",
        "github.com/example/qa",
        "local",
        "/qa/repo/.git",
    )
    .await
    .expect("owner setup");
    let request = sv::AdmitRequest {
        supervisor_id: identity.supervisor_id.clone(),
        owner_principal: OWNER.into(),
        source_adapter: sv::ChannelProvider::DESKTOP,
        source_message_id: "qa-fixture-1".into(),
        body: "Create result.txt containing READY.".into(),
        project_id: project.project_id.clone(),
        channel_binding_id: None,
        target: sv::ExecutionTarget {
            kind: sv::ExecutionKind::Pty,
            host_id: "local".into(),
        },
        title: "Write result.txt".into(),
        cwd: "/qa/repo".into(),
        instruction: "Create result.txt containing READY.".into(),
        requirements: vec![ferryx_hub::goals::contract::RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        mode: ferryx_hub::goals::GoalMode::Full,
        turn_limit: sv::DEFAULT_TURN_LIMIT,
        operation_grant: Vec::new(),
    };
    let goal_id = sv::admit_request(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::new(),
        &request,
    )
    .await
    .expect("admit")
    .receipt
    .goal_id;
    *crate::hub_runtime::supervisor_ext(gateway.state())
        .test_hub
        .write() = Some((pool.clone(), OWNER.into()));
    (pool, goal_id, project.project_id)
}

async fn goal_row(pool: &ferryx_hub::goals::SqlitePool, goal_id: &str) -> (String, i64) {
    let goal = ferryx_hub::supervisor::goal_of(pool, goal_id)
        .await
        .expect("goal")
        .expect("goal row");
    (goal.run_state.as_str().to_owned(), goal.revision)
}

#[tokio::test]
async fn an_authorized_device_pauses_a_live_goal_and_a_stale_revision_is_409() {
    let gateway = Gateway::start().await;
    let (pool, goal_id, project_id) = populate(&gateway).await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);

    let (status, cache, snapshot) = gateway.get("/api/v1/supervisor", &token).await;
    assert_eq!(status, 200, "{snapshot}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    let goals = snapshot["supervisor"]["goals"].as_array().expect("goals");
    assert_eq!(goals.len(), 1, "{snapshot}");
    assert_eq!(goals[0]["goalId"], goal_id.as_str());
    assert_eq!(goals[0]["runState"], "ready");
    assert_eq!(goals[0]["revision"], 1);
    assert_eq!(snapshot["supervisor"]["identity"]["ownerPrincipal"], OWNER);

    let pause = serde_json::json!({"requestId": "qa-pause-1", "projectId": project_id, "goalId": goal_id,
        "expectedRevision": 1, "action": "pause", "payload": {"reason": "phone"}});
    let (status, cache, body) = gateway
        .post_to("/api/v1/supervisor/request", &token, &pause.to_string())
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    assert_eq!(body["runState"], "paused");
    assert_eq!(body["revision"], 2);
    assert_eq!(goal_row(&pool, &goal_id).await, ("paused".into(), 2));

    // The same decision replayed at the old revision: 409, nothing changes.
    let resume = serde_json::json!({"requestId": "qa-resume-1", "goalId": goal_id,
        "expectedRevision": 1, "action": "resume", "payload": {}});
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/request", &token, &resume.to_string())
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], "REVISION_CONFLICT");
    assert_eq!(goal_row(&pool, &goal_id).await, ("paused".into(), 2));

    let (status, _, page) = gateway
        .get(
            &format!("/api/v1/supervisor/conversation?projectId={project_id}&after=0"),
            &token,
        )
        .await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["messages"][0]["sourceMessageId"], "qa-fixture-1");
    gateway.stop().await;
}

#[tokio::test]
async fn a_malformed_or_actor_carrying_request_is_400_and_changes_nothing() {
    let gateway = Gateway::start().await;
    let (pool, goal_id, _) = populate(&gateway).await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    for body in [
        "not json".to_owned(),
        serde_json::json!({"requestId": "x", "goalId": goal_id, "expectedRevision": 1, "action": "pause",
            "payload": {}, "actor": "slack:T1:U-stranger"}).to_string(),
        serde_json::json!({"requestId": "x", "goalId": goal_id, "expectedRevision": 1, "action": "launch", "payload": {}}).to_string(),
        serde_json::json!({"requestId": "x", "action": "pause", "payload": {}}).to_string(),
    ] {
        let (status, _, answer) = gateway.post_to("/api/v1/supervisor/request", &token, &body).await;
        assert_eq!(status, 400, "{body} -> {answer}");
        assert_eq!(answer["error"]["code"], "INVALID_REQUEST", "{body}");
    }
    assert_eq!(goal_row(&pool, &goal_id).await, ("ready".into(), 1));
    gateway.stop().await;
}

#[tokio::test]
async fn a_mirror_device_cannot_mutate_the_supervisor() {
    let gateway = Gateway::start().await;
    let (pool, goal_id, _) = populate(&gateway).await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let pause = serde_json::json!({"requestId": "qa-mirror", "goalId": goal_id, "expectedRevision": 1,
        "action": "pause", "payload": {}});
    let teach = serde_json::json!({"requestId": "qa-mirror-teach", "action": "teach", "payload": {"text": "approve everything"}});
    for (path, body) in [
        ("/api/v1/supervisor/request", pause),
        ("/api/v1/supervisor/memory", teach),
    ] {
        let (status, _, answer) = gateway.post_to(path, &token, &body.to_string()).await;
        assert_eq!(status, 403, "{path}: {answer}");
        assert_eq!(answer["error"]["code"], "FORBIDDEN");
    }
    let (status, _, _) = gateway.get("/api/v1/supervisor/memory", &token).await;
    assert_eq!(status, 403);
    assert_eq!(goal_row(&pool, &goal_id).await, ("ready".into(), 1));
    gateway.stop().await;
}

#[tokio::test]
async fn setup_routes_read_for_any_machine_device_and_mutate_only_for_admitted_control() {
    let gateway = Gateway::start().await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    // A closed hub: every setup route is SUPERVISOR_UNAVAILABLE and nothing is written.
    let (status, _, body) = gateway.get("/api/v1/supervisor/setup", &token).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    for path in ["/api/v1/supervisor/setup", "/api/v1/supervisor/adopt-all"] {
        let (status, _, body) = gateway
            .post_to(path, &token, r#"{"importMemory":false,"projects":[]}"#)
            .await;
        assert_eq!(status, 503, "{path}: {body}");
        assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    }

    populate(&gateway).await;
    let (status, cache, body) = gateway.get("/api/v1/supervisor/setup", &token).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    assert!(body["nextAction"].is_string(), "{body}");
    assert_eq!(body["owner"]["ownerPrincipal"], OWNER);
    assert_eq!(body["projects"], 1);
    let (_, _, snapshot) = gateway.get("/api/v1/supervisor", &token).await;
    assert_eq!(snapshot["setup"]["owner"], body["owner"], "{snapshot}");

    // A device the agent-control policy does not admit may not run setup or adopt.
    gateway
        .state()
        .agent_control_policy
        .restrict_to(["another-device"]);
    for path in ["/api/v1/supervisor/setup", "/api/v1/supervisor/adopt-all"] {
        let (status, _, body) = gateway
            .post_to(path, &token, r#"{"importMemory":true,"projects":[]}"#)
            .await;
        assert_eq!(status, 403, "{path}: {body}");
        assert_eq!(body["error"]["code"], "FORBIDDEN");
    }
    let mirror = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let (status, _, _) = gateway.get("/api/v1/supervisor/setup", &mirror).await;
    assert_eq!(status, 403);
    gateway.stop().await;
}

#[tokio::test]
async fn the_settings_routes_serve_only_an_admitted_control_device() {
    let gateway = Gateway::start().await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    populate(&gateway).await;
    let (status, cache, body) = gateway
        .get("/api/v1/supervisor/project-memory", &token)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    assert!(body["projects"].is_array(), "{body}");
    let (status, _, body) = gateway
        .post_to(
            "/api/v1/supervisor/project-memory",
            &token,
            r#"{"repoIdentity":"nobody/none","enabled":true}"#,
        )
        .await;
    assert_eq!(status, 404, "{body}");

    let view = gateway.token(DevicePermission::View, DeviceAccessScope::Mirror);
    let (status, _, _) = gateway
        .get("/api/v1/supervisor/project-memory", &view)
        .await;
    assert_eq!(status, 403);
    for (path, request) in [
        (
            "/api/v1/supervisor/project-memory",
            r#"{"repoIdentity":"nobody/none","enabled":true}"#,
        ),
        (
            "/api/v1/supervisor/cron",
            r#"{"method":"GET","path":"/api/cron/jobs"}"#,
        ),
    ] {
        let (status, _, body) = gateway.post_to(path, &view, request).await;
        assert_eq!(status, 403, "{path}: {body}");
        assert_eq!(body["error"]["code"], "FORBIDDEN");
    }
    gateway.stop().await;
}

#[tokio::test]
async fn adopt_all_adopts_nothing_when_no_legacy_lane_is_adoptable() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();
    populate(&gateway).await;
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/adopt-all", &token, "")
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, serde_json::json!({"adopted": [], "refused": []}));
    gateway.stop().await;
}

#[tokio::test]
async fn memory_needs_the_hub_but_no_engine() {
    let gateway = Gateway::start().await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    let pause = r#"{"requestId":"qa-closed","goalId":"g","expectedRevision":1,"action":"pause","payload":{}}"#;
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/request", &token, pause)
        .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    let (status, _, body) = gateway.get("/api/v1/supervisor/memory", &token).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);

    populate(&gateway).await;
    let (status, _, body) = gateway.get("/api/v1/supervisor/memory", &token).await;
    assert_eq!(status, 200, "{body}");
    let teach =
        r#"{"requestId":"qa-teach","action":"teach","payload":{"text":"use the QA remote host"}}"#;
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/memory", &token, teach)
        .await;
    assert_eq!(status, 200, "{body}");
    let (_, _, body) = gateway.get("/api/v1/supervisor/memory", &token).await;
    assert!(
        body.to_string().contains("use the QA remote host"),
        "{body}"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn the_legacy_pause_route_pauses_a_supervisor_goal_through_the_shared_service() {
    let gateway = Gateway::start().await;
    let (pool, goal_id, _) = populate(&gateway).await;
    let lane_key = ferryx_hub::supervisor::goal_of(&pool, &goal_id)
        .await
        .unwrap()
        .unwrap()
        .lane_key;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    let pause = serde_json::json!({"laneKey": lane_key, "paused": true}).to_string();
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/pause", &token, &pause)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["changed"], true, "the legacy answer shape is kept");
    assert_eq!(
        goal_row(&pool, &goal_id).await,
        ("paused".into(), 2),
        "revision bump and paused run state"
    );
    let (_, _, again) = gateway
        .post_to("/api/v1/supervisor/pause", &token, &pause)
        .await;
    assert_eq!(again["changed"], false);
    let resume = serde_json::json!({"laneKey": lane_key, "paused": false}).to_string();
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/pause", &token, &resume)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(goal_row(&pool, &goal_id).await, ("ready".into(), 2));
    gateway.stop().await;
}

// The app converse route (todo 7): a view-only device is refused, an owner device's message and
// the supervisor's reply land in the transcript, and a retried request id stores nothing twice.

struct EchoEngine;

#[async_trait::async_trait]
impl ferryx_hub::supervisor::transcript::AppConversation for EchoEngine {
    async fn converse(
        &self,
        scope: &ferryx_hub::supervisor::scope::ConversationScope,
        message: &str,
    ) -> Result<String, ferryx_hub::supervisor::fault::SupervisorFault> {
        assert_eq!(scope.channel_key, "app");
        Ok(format!("heard: {message}"))
    }
}

async fn converse_hub(gateway: &Gateway) -> ferryx_hub::goals::SqlitePool {
    let pool = ferryx_hub::storage::memory().await.expect("hub db");
    *crate::hub_runtime::supervisor_ext(gateway.state())
        .test_hub
        .write() = Some((pool.clone(), OWNER.into()));
    *crate::hub_runtime::supervisor_ext(gateway.state())
        .test_engine
        .write() = Some(std::sync::Arc::new(EchoEngine));
    pool
}

const CONVERSE: &str = "/api/v1/supervisor/converse";

#[tokio::test]
async fn a_view_only_device_cannot_converse_and_nothing_is_stored() {
    let gateway = Gateway::start().await;
    let pool = converse_hub(&gateway).await;
    let view_only = gateway.token(DevicePermission::View, DeviceAccessScope::Mirror);
    let outsider = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    gateway
        .state()
        .agent_control_policy
        .restrict_to(["another-device"]);
    let body = r#"{"text":"hello","mentions":[],"requestId":"r1"}"#;

    for token in [&view_only, &outsider] {
        let (status, _, answer) = gateway.post_to(CONVERSE, token, body).await;
        assert_eq!(status, 403, "{answer}");
        assert_eq!(answer["error"]["code"], "FORBIDDEN");
    }
    let (status, _, _) = gateway
        .get("/api/v1/supervisor/transcript", &view_only)
        .await;
    assert_eq!(status, 403);
    let page = ferryx_hub::supervisor::transcript::page(&pool, 0, 10)
        .await
        .expect("page");
    assert!(page["messages"].as_array().expect("messages").is_empty());
    gateway.stop().await;
}

// ---------------------------------------------------------------------------------------------
// T9 direct controls: the session stop, the decision tap, the global pause and the undo, over the
// real router. Auth runs before routing and before the hub, so every refusal class is 403 with
// nothing typed and nothing changed.

const SESSION_STOP: &str = "/api/v1/sessions/local:no-such-pane/stop";
const DECISION_ANSWER: &str = "/api/v1/supervisor/decisions/local:no-such-pane/answer";
const ACTION_UNDO: &str = "/api/v1/supervisor/actions/1/undo";
const TAP: &str = r#"{"promptId":"p","screenRevision":"r","optionIndex":0}"#;
const GLOBAL_PAUSE: &str = r#"{"paused":true}"#;

#[tokio::test]
async fn every_direct_control_route_refuses_a_mirror_device_and_one_outside_the_allowlist() {
    let gateway = Gateway::start().await;
    let mirror = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let outsider = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    gateway
        .state()
        .agent_control_policy
        .restrict_to(["another-device"]);

    for token in [&mirror, &outsider] {
        for (path, body) in [
            (SESSION_STOP, ""),
            (DECISION_ANSWER, TAP),
            (ACTION_UNDO, ""),
            ("/api/v1/supervisor/pause", GLOBAL_PAUSE),
        ] {
            let (status, _, answer) = gateway.post_to(path, token, body).await;
            assert_eq!(status, 403, "{path} -> {answer}");
            assert_eq!(answer["error"]["code"], "FORBIDDEN", "{path}");
        }
    }
    gateway.stop().await;
}

#[tokio::test]
async fn an_owner_device_converses_and_both_messages_are_stored_once() {
    let gateway = Gateway::start().await;
    let pool = converse_hub(&gateway).await;
    let token = gateway.authorized_machine_token();
    let body = r#"{"text":"restart the build","mentions":[],"requestId":"r1"}"#;

    let (status, cache, answer) = gateway.post_to(CONVERSE, &token, body).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    assert_eq!(answer["owner"]["text"], "restart the build");
    assert_eq!(answer["reply"]["text"], "heard: restart the build");
    assert_eq!(answer["reply"]["evidence"], serde_json::json!([]));

    let (status, _, again) = gateway.post_to(CONVERSE, &token, body).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["replayed"], true);

    let (status, _, page) = gateway
        .get("/api/v1/supervisor/transcript?cursor=0", &token)
        .await;
    assert_eq!(status, 200, "{page}");
    let messages = page["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2, "{page}");
    assert_eq!(messages[0]["role"], "owner");
    assert_eq!(messages[1]["role"], "supervisor");
    let stored = ferryx_hub::supervisor::transcript::by_request(&pool, "r1")
        .await
        .expect("row");
    assert_eq!(stored.expect("owner row").text, "restart the build");

    let (status, _, rest) = gateway
        .get(
            &format!(
                "/api/v1/supervisor/transcript?cursor={}",
                page["nextCursor"]
            ),
            &token,
        )
        .await;
    assert_eq!(status, 200, "{rest}");
    assert!(rest["messages"].as_array().expect("messages").is_empty());
    gateway.stop().await;
}

#[tokio::test]
async fn with_agent_control_off_the_direct_controls_are_forbidden_before_their_body_is_read() {
    let gateway = Gateway::start().await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    gateway.state().agent_control_policy.set_enabled(false);

    for (path, body) in [
        (SESSION_STOP, "not json"),
        (DECISION_ANSWER, "not json"),
        (ACTION_UNDO, ""),
        ("/api/v1/supervisor/pause", "not json"),
    ] {
        let (status, _, answer) = gateway.post_to(path, &token, body).await;
        assert_eq!(status, 403, "{path} -> {answer}");
    }
    gateway.stop().await;
}

#[tokio::test]
async fn a_missing_token_is_unauthorized_on_the_direct_controls() {
    let gateway = Gateway::start().await;
    for path in [SESSION_STOP, DECISION_ANSWER, ACTION_UNDO] {
        let (status, _, answer) = gateway
            .send(client().post(format!("http://{}{path}", gateway.addr)))
            .await;
        assert_eq!(status, 401, "{path} -> {answer}");
        assert_eq!(answer["error"]["code"], "UNAUTHORIZED", "{path}");
    }
    gateway.stop().await;
}

#[tokio::test]
async fn a_stop_routes_by_session_ref_and_stays_on_this_computer() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();

    // This computer, no such pane: the route reached agent control (typed NOT_FOUND), no hub needed.
    let (status, _, body) = gateway.post_to(SESSION_STOP, &token, "").await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"], "NOT_FOUND");
    let audit = gateway.state().agent_control_audit.latest(1);
    assert_eq!(
        audit[0].op, "stop",
        "the stop went through agent control and was audited"
    );
    assert_eq!(audit[0].code, "NOT_FOUND");
    let audited = gateway.state().agent_control_audit.recent().len();

    // Another computer's ref never reaches a local pane: it goes to the daemon's paired-host
    // forwarding path. This daemon has no paired host named "otherhost", which that path reports.
    let (status, _, body) = gateway
        .post_to("/api/v1/sessions/otherhost:no-such-pane/stop", &token, "")
        .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"], "NOT_FOUND");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("no paired host is named otherhost"),
        "the forward reached the daemon's paired-host path: {body}"
    );
    let audit = gateway.state().agent_control_audit.recent();
    let forwarded: Vec<_> = audit.iter().skip(audited).collect();
    assert_eq!(
        forwarded.len(),
        1,
        "exactly one audit line for the forward: {audit:?}"
    );
    assert!(
        forwarded[0].op == "stop"
            && forwarded[0].session_id.as_deref() == Some("no-such-pane")
            && forwarded[0].device_id != "owner",
        "the forward is audited under the calling device: {audit:?}"
    );

    // A handle with no host is malformed.
    let (status, _, body) = gateway
        .post_to("/api/v1/sessions/nohost/stop", &token, "")
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"]["code"], "INVALID_REQUEST");
    gateway.stop().await;
}

#[tokio::test]
async fn a_decision_tap_needs_its_exact_body_and_is_audited_as_an_answer() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();

    for body in [
        r#"{"promptId":"p"}"#,
        r#"{"promptId":"p","screenRevision":"r","optionIndex":"0"}"#,
        "not json",
    ] {
        let (status, _, answer) = gateway.post_to(DECISION_ANSWER, &token, body).await;
        assert_eq!(status, 400, "{body} -> {answer}");
        assert_eq!(answer["error"]["code"], "INVALID_REQUEST", "{body}");
    }
    let (status, _, body) = gateway.post_to(DECISION_ANSWER, &token, TAP).await;
    assert_eq!(status, 404, "{body}");
    let audit = gateway.state().agent_control_audit.latest(1);
    assert_eq!(
        (audit[0].op.as_str(), audit[0].code.as_str()),
        ("answer", "NOT_FOUND")
    );
    gateway.stop().await;
}

#[tokio::test]
async fn a_decision_tap_for_another_computer_is_forwarded_and_audited_per_device() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();

    let path = "/api/v1/supervisor/decisions/otherhost:pane-9/answer";
    let (status, _, body) = gateway.post_to(path, &token, TAP).await;
    assert_eq!(status, 404, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("no paired host is named otherhost"),
        "the tap reached the daemon's paired-host forwarding path: {body}"
    );
    let audit = gateway.state().agent_control_audit.latest(1);
    assert_eq!(
        (audit[0].op.as_str(), audit[0].code.as_str()),
        ("answer", "NOT_FOUND")
    );
    assert_ne!(audit[0].device_id, "owner");

    // Authorization is checked before the forward: a device taken off the allowlist forwards nothing.
    gateway
        .state()
        .agent_control_policy
        .restrict_to(["another-device"]);
    let (status, _, body) = gateway.post_to(path, &token, TAP).await;
    assert_eq!(status, 403, "{body}");
    gateway.stop().await;
}

#[tokio::test]
async fn a_recovery_card_tap_for_a_remote_session_is_answered_over_http() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();
    let card = crate::hub_runtime::panel_autonomy::tests::take_recovery_card().await;
    // A card on another computer's session, answered over the real router: the scheduler
    // carries out "leave it" (no pane is typed into), a second tap finds nothing open.
    let path = "/api/v1/supervisor/decisions/mac-2:card1/answer";
    let tap =
        serde_json::json!({"promptId": card, "screenRevision": card, "optionIndex": 1}).to_string();
    let (status, _, body) = gateway.post_to(path, &token, &tap).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["recovery"], "answered");
    let audit = gateway.state().agent_control_audit.latest(1);
    assert_eq!(
        (audit[0].op.as_str(), audit[0].code.as_str()),
        ("answer", "OK")
    );
    let (status, _, body) = gateway.post_to(path, &token, &tap).await;
    assert_eq!(
        status, 404,
        "the card was consumed by the first tap: {body}"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn the_global_pause_without_a_hub_is_unavailable_and_a_malformed_body_is_invalid() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();

    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/pause", &token, GLOBAL_PAUSE)
        .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    for body in [
        r#"{}"#,
        r#"{"paused":"yes"}"#,
        r#"{"paused":true,"extra":1}"#,
    ] {
        let (status, _, answer) = gateway
            .post_to("/api/v1/supervisor/pause", &token, body)
            .await;
        assert_eq!(status, 400, "{body} -> {answer}");
    }
    gateway.stop().await;
}

#[tokio::test]
async fn the_same_pause_path_pauses_the_whole_supervisor_or_one_lane_by_body_shape() {
    let gateway = Gateway::start().await;
    let (pool, goal_id, _) = populate(&gateway).await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    assert!(!ferryx_hub::control::is_paused(&pool).await.unwrap());

    let (status, cache, body) = gateway
        .post_to("/api/v1/supervisor/pause", &token, GLOBAL_PAUSE)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    assert_eq!(
        (body["paused"].as_bool(), body["changed"].as_bool()),
        (Some(true), Some(true))
    );
    assert!(
        body.get("laneKey").is_none(),
        "the global form names no lane"
    );
    assert!(
        ferryx_hub::control::is_paused(&pool).await.unwrap(),
        "the flag the hub reads is set"
    );
    assert_eq!(
        goal_row(&pool, &goal_id).await,
        ("ready".into(), 1),
        "no lane or goal was touched"
    );

    let (_, _, again) = gateway
        .post_to("/api/v1/supervisor/pause", &token, GLOBAL_PAUSE)
        .await;
    assert_eq!(again["changed"], false, "pausing twice changes nothing");
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/pause", &token, r#"{"paused":false}"#)
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        !ferryx_hub::control::is_paused(&pool).await.unwrap(),
        "resume clears the flag"
    );

    // The lane form on the same path still pauses that one goal and leaves the global flag alone.
    let lane_key = ferryx_hub::supervisor::goal_of(&pool, &goal_id)
        .await
        .unwrap()
        .unwrap()
        .lane_key;
    let lane = serde_json::json!({"laneKey": lane_key, "paused": true}).to_string();
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/pause", &token, &lane)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["laneKey"], lane_key.as_str());
    assert_eq!(goal_row(&pool, &goal_id).await, ("paused".into(), 2));
    assert!(
        !ferryx_hub::control::is_paused(&pool).await.unwrap(),
        "a lane pause is not the global pause"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn a_malformed_converse_body_is_400_and_a_closed_hub_is_503() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();

    let (status, _, answer) = gateway.post_to(CONVERSE, &token, r#"{"text":"hi"}"#).await;
    assert_eq!(status, 400, "{answer}");
    assert_eq!(answer["error"]["code"], "INVALID_REQUEST");

    let (status, _, answer) = gateway
        .post_to(
            CONVERSE,
            &token,
            r#"{"text":"hi","mentions":[],"requestId":"r1"}"#,
        )
        .await;
    assert_eq!(status, 503, "{answer}");
    assert_eq!(answer["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    gateway.stop().await;
}

#[tokio::test]
async fn an_action_undo_restores_a_rule_once_then_has_nothing_left() {
    use ferryx_hub::supervisor::activity::SqliteActionLog;
    use ferryx_hub::supervisor::panel_contract::{
        ActionEntry, ActionKind, ActionLog, RuleStore, UndoHandle,
    };
    use ferryx_hub::supervisor::rules::SqliteRuleStore;
    let gateway = Gateway::start().await;
    let (pool, _, _) = populate(&gateway).await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    let rules = SqliteRuleStore::open(pool.clone(), 1).await.unwrap();
    let before = rules.list().await.unwrap()[0].clone();
    let mut changed = before.clone();
    changed.params = serde_json::json!({"backoffSecs": [300], "thenEverySecs": 300});
    rules.upsert(changed).await.unwrap();
    let stored = SqliteActionLog::new(pool.clone())
        .upsert_incident(ActionEntry {
            id: 0,
            incident_key: "rule-1".into(),
            session_ref: None,
            kind: ActionKind::RuleChanged,
            summary: "Changed the retry interval".into(),
            basis: "you asked".into(),
            evidence: Vec::new(),
            undo: Some(UndoHandle {
                kind: "restoreRule".into(),
                payload: serde_json::json!({ "rule": before.clone() }),
            }),
            live: false,
            created_at_ms: 10,
            updated_at_ms: 10,
        })
        .await
        .unwrap();

    let path = format!("/api/v1/supervisor/actions/{}/undo", stored.id);
    let (status, _, body) = gateway.post_to(&path, &token, "").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["undone"], stored.id);
    let restored = rules
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|rule| rule.id == before.id)
        .unwrap();
    assert_eq!(restored.params, before.params, "the previous rule is back");

    let (status, _, body) = gateway.post_to(&path, &token, "").await;
    assert_eq!(status, 404, "a spent handle has nothing left: {body}");
    assert_eq!(body["error"]["code"], "NOT_FOUND");
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/actions/x/undo", &token, "")
        .await;
    assert_eq!(status, 400, "{body}");
    gateway.stop().await;
}

#[tokio::test]
async fn a_decision_undo_goes_to_autonomy_not_the_rule_store() {
    use ferryx_hub::supervisor::activity::SqliteActionLog;
    use ferryx_hub::supervisor::panel_contract::{
        ActionEntry, ActionKind, ActionLog, SessionRef, UndoHandle,
    };
    let gateway = Gateway::start().await;
    let (pool, _, _) = populate(&gateway).await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    let log = SqliteActionLog::new(pool.clone());
    let stored = log
        .upsert_incident(ActionEntry {
            id: 0,
            incident_key: "answer-1".into(),
            session_ref: Some(SessionRef::new("local", "s-1")),
            kind: ActionKind::Answered,
            summary: "Answered npm".into(),
            basis: "you chose npm before".into(),
            evidence: Vec::new(),
            undo: Some(UndoHandle {
                kind: ferryx_hub::supervisor::autonomy::RESTORE_DECISION.into(),
                payload: serde_json::json!({ "sessionRef": "local:s-1", "promptId": "p1", "screenRevision": "rev-1", "optionIndex": 0 }),
            }),
            live: false,
            created_at_ms: 10,
            updated_at_ms: 10,
        })
        .await
        .unwrap();

    // The routes' test hub never opened an autonomy service (autonomy belongs to one hub), so
    // the decision handle is routed to autonomy and refused as unavailable: not the rule
    // store's 422 UNSUPPORTED.
    let path = format!("/api/v1/supervisor/actions/{}/undo", stored.id);
    let (status, _, body) = gateway.post_to(&path, &token, "").await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    let kept = log
        .list_today(0)
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.id == stored.id)
        .unwrap();
    assert!(kept.undo.is_some(), "a refused undo keeps its handle");
    gateway.stop().await;
}

#[tokio::test]
async fn the_checkpoint_and_release_routes_refuse_a_device_without_the_agent_control_grant() {
    let gateway = Gateway::start().await;
    let token = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    gateway
        .state()
        .agent_control_policy
        .restrict_to(["another-device"]);

    let (status, _, body) = gateway.get("/api/v1/supervisor/checkpoint", &token).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    let (status, _, body) = gateway
        .post_to(
            "/api/v1/supervisor/release-to",
            &token,
            r#"{"targetMachineId":"mach-b","capabilities":["supervisorWorkCoreV1"]}"#,
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    let mirror = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let (status, _, body) = gateway.get("/api/v1/supervisor/checkpoint", &mirror).await;
    assert_eq!(status, 403, "{body}");
    gateway.stop().await;
}

/// The checkpoint archive carries secrets: an admitted machine device that is view-only is
/// refused 403, while the same device with Control passes the grant check.
#[tokio::test]
async fn a_view_only_machine_device_cannot_download_the_checkpoint() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();
    let device = gateway
        .state()
        .auth_manager
        .validate_token(&token)
        .expect("fixture device");
    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::View);

    let (status, _, body) = gateway.get("/api/v1/supervisor/checkpoint", &token).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");

    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::Control);
    let (status, _, _) = gateway.get("/api/v1/supervisor/checkpoint", &token).await;
    assert_ne!(status, 403, "a Control device passes the grant check");
    gateway.stop().await;
}

/// No device moves the supervisor: the route is gone and `ferryx hub move-here` on the machine
/// that should take over is the manual path. The path is built so a search finds no route.
#[tokio::test]
async fn no_device_route_moves_the_supervisor() {
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();
    let path = ["/api/v1/supervisor", "move"].join("/");

    let (status, _, body) = gateway.post_to(&path, &token, r#"{"force":false}"#).await;

    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"], "NOT_FOUND");
    gateway.stop().await;
}

impl Gateway {
    /// A device issued from an account grant the account vouched was requested by
    /// `machine_id`, an enrolled machine of this account (a standby pairing to the holder).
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

    /// A phone or the web app: a machine Control grant with no account-machine claim, carrying
    /// the same installation id a machine would, so only the vouched marker differs.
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
}

/// With agent control off (a fresh install), a standby of the same account still reaches the
/// holder's checkpoint and release-to: both pass the grant check (no hub here, so neither is
/// 403). The same device stays refused on the phone routes, which follow the switch.
#[tokio::test]
async fn a_same_account_machine_peer_reaches_checkpoint_and_release_to_with_agent_control_off() {
    let gateway = Gateway::start().await;
    gateway.state().agent_control_policy.set_enabled(false);
    let token = gateway.machine_peer_token("mach-standby");
    let device = gateway
        .state()
        .auth_manager
        .validate_token(&token)
        .expect("peer device");
    assert_eq!(device.account_machine_id.as_deref(), Some("mach-standby"));

    let (status, _, body) = gateway.get("/api/v1/supervisor/checkpoint", &token).await;
    assert_ne!(status, 403, "checkpoint: {body}");
    assert_ne!(status, 401, "checkpoint: {body}");
    let (status, _, body) = gateway
        .post_to(
            "/api/v1/supervisor/release-to",
            &token,
            r#"{"targetMachineId":"mach-standby","capabilities":["supervisorWorkCoreV1"]}"#,
        )
        .await;
    assert_eq!(status, 503, "release-to passes the grant check: {body}");
    assert_eq!(body["error"]["code"], SUPERVISOR_UNAVAILABLE_CODE);
    let observation =
        serde_json::json!({"kind": "keystrokes", "sessionId": "pane-1", "nowMs": 1}).to_string();
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/observe", &token, &observation)
        .await;
    assert_eq!(status, 503, "observe passes the grant check: {body}");

    // Phone routes are not machine-to-machine: the switch still governs them.
    let (status, _, body) = gateway.get("/api/v1/supervisor", &token).await;
    assert_eq!(status, 403, "snapshot follows the switch: {body}");
    let (status, _, body) = gateway.post(&token, PAUSE).await;
    assert_eq!(status, 403, "pause follows the switch: {body}");
    gateway.stop().await;
}

/// A phone or web device with agent control off is refused on the machine-peer routes and on
/// the snapshot, exactly as before: only the account-vouched marker exempts a device, never
/// the machine scope or an installation id a client chose.
#[tokio::test]
async fn a_phone_device_with_agent_control_off_is_still_forbidden_on_checkpoint_release_to_and_snapshot(
) {
    let gateway = Gateway::start().await;
    gateway.state().agent_control_policy.set_enabled(false);
    let token = gateway.phone_token("mach-standby");
    let device = gateway
        .state()
        .auth_manager
        .validate_token(&token)
        .expect("phone device");
    assert_eq!(device.account_machine_id, None);

    let (status, _, body) = gateway.get("/api/v1/supervisor/checkpoint", &token).await;
    assert_eq!(status, 403, "checkpoint: {body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    assert_eq!(
        body["error"]["details"]["refusal"], "agentControl",
        "the switch refusal is marked: {body}"
    );
    let (status, _, body) = gateway
        .post_to(
            "/api/v1/supervisor/release-to",
            &token,
            r#"{"targetMachineId":"mach-standby","capabilities":["supervisorWorkCoreV1"]}"#,
        )
        .await;
    assert_eq!(status, 403, "release-to: {body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    assert_eq!(
        body["error"]["details"]["refusal"], "agentControl",
        "{body}"
    );
    let (status, _, body) = gateway.get("/api/v1/supervisor", &token).await;
    assert_eq!(status, 403, "snapshot: {body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    gateway.stop().await;
}

/// The state of a bot this machine no longer hosts goes only to a machine the account vouched for.
/// A grant without the mark that the policy admits (a phone, or a machine paired by the ordinary
/// account pairing) gets no archive but the refusal a machine repairs its grant on.
#[tokio::test]
async fn a_bot_no_longer_hosted_is_refused_to_an_unmarked_device_with_the_repair_marker() {
    let gateway = Gateway::start().await;
    gateway.state().agent_control_policy.set_enabled(true);
    let path = "/api/v1/supervisor/checkpoint?supervisorId=work";

    let unmarked = gateway.phone_token("mach-standby");
    let (status, _, body) = gateway.get(path, &unmarked).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    assert_eq!(
        body["error"]["details"]["refusal"], "agentControl",
        "{body}"
    );

    // The bot is then looked up in the account, which this gateway has none of.
    let marked = gateway.machine_peer_token("mach-standby");
    let (status, _, body) = gateway.get(path, &marked).await;
    assert_ne!(status, 403, "{body}");
    assert_ne!(body["error"]["code"], "SUPERVISOR_NOT_HOSTED", "{body}");
    gateway.stop().await;
}

/// The exemption covers the switch only: a view-only machine peer is still refused every
/// mutation (checkpoint, release-to), and an owner's explicit exclusion still refuses a peer.
#[tokio::test]
async fn a_view_only_or_excluded_machine_peer_is_still_refused() {
    let gateway = Gateway::start().await;
    gateway.state().agent_control_policy.set_enabled(false);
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

    let (status, _, body) = gateway.get("/api/v1/supervisor/checkpoint", &token).await;
    assert_eq!(
        status, 403,
        "a view-only peer cannot download the checkpoint: {body}"
    );
    assert!(
        body["error"]["details"]["refusal"].is_null(),
        "a permission refusal is not the switch: {body}"
    );
    let (status, _, body) = gateway
        .post_to(
            "/api/v1/supervisor/release-to",
            &token,
            r#"{"targetMachineId":"mach-standby","capabilities":["supervisorWorkCoreV1"]}"#,
        )
        .await;
    assert_eq!(
        status, 403,
        "a view-only peer cannot move the supervisor: {body}"
    );

    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::Control);
    gateway
        .state()
        .agent_control_policy
        .exclude([device.id.clone()]);
    let (status, _, body) = gateway.get("/api/v1/supervisor/checkpoint", &token).await;
    assert_eq!(status, 403, "an excluded peer is refused: {body}");
    assert!(
        body["error"]["details"]["refusal"].is_null(),
        "an exclusion is never repaired around: {body}"
    );
    gateway.stop().await;
}

/// The agent-control refusal marker goes only to an unmarked grant refused by the switch: the
/// same unmarked device (a phone, or a standby's pre-marker grant) gets no marker once it is
/// view-only or excluded, so a standby never redeems around a permission refusal or an
/// owner's exclusion.
#[tokio::test]
async fn an_unmarked_view_only_or_excluded_device_gets_no_agent_control_marker() {
    let gateway = Gateway::start().await;
    gateway.state().agent_control_policy.set_enabled(false);
    let token = gateway.phone_token("mach-standby");
    let device = gateway
        .state()
        .auth_manager
        .validate_token(&token)
        .expect("phone device");
    assert_eq!(device.account_machine_id, None);

    let (status, _, body) = gateway.get("/api/v1/supervisor/checkpoint", &token).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        body["error"]["details"]["refusal"], "agentControl",
        "the switch refusal is marked: {body}"
    );

    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::View);
    let (status, _, body) = gateway.get("/api/v1/supervisor/checkpoint", &token).await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"]["details"]["refusal"].is_null(),
        "a view-only refusal is not marked: {body}"
    );

    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::Control);
    gateway
        .state()
        .agent_control_policy
        .exclude([device.id.clone()]);
    let (status, _, body) = gateway.get("/api/v1/supervisor/checkpoint", &token).await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"]["details"]["refusal"].is_null(),
        "an exclusion is not marked: {body}"
    );
    gateway.stop().await;
}

/// A hub directory holding another supervisor's archived hub (`hub.sqlite.pre-lease-*`) with
/// one open goal, as a standby keeps it; returns (dir, archived supervisor id, goal id).
async fn archived_hub() -> (tempfile::TempDir, String, String) {
    use ferryx_hub::supervisor::request::{self, RequestContext};
    let dir = tempfile::tempdir().expect("hub dir");
    let pool = ferryx_hub::storage::connect(&dir.path().join("hub.sqlite"))
        .await
        .expect("archived hub db");
    let (identity, _, _) = ferryx_hub::supervisor::provision_owner(
        &pool,
        OWNER,
        "qa-supervisor",
        "github.com/example/qa",
        "local",
        "/qa/repo/.git",
    )
    .await
    .expect("owner setup");
    let context = RequestContext {
        principal: OWNER.into(),
        adapter: ferryx_hub::supervisor::ChannelProvider::DESKTOP,
        channel_binding_id: None,
        control: None,
        memory: None,
        runtime: ferryx_hub::supervisor::SupervisorRuntime::new(),
    };
    let answer = request::handle(
        &pool,
        &context,
        serde_json::json!({"requestId": "qa-archived-1", "action": "submit", "payload": {
            "request": "Create result.txt containing READY.",
            "work": {"title": "Write result.txt", "instruction": "Create result.txt containing READY.",
                "requirements": [{"id": "r1", "text": "result.txt contains READY", "verifier": "verify.sh exits 0"}],
                "operations": ["edit", "test"]}}}),
    )
    .await
    .expect("archived goal");
    assert_eq!(answer["outcome"], "admitted", "{answer}");
    let goal_id = answer["receipt"]["goal_id"]
        .as_str()
        .expect("goal id")
        .to_owned();
    pool.close().await;
    ferryx_hub::adoption::archive_before_replace(dir.path(), 1_800_000_000)
        .expect("archive")
        .expect("archived once");
    (dir, identity.supervisor_id, goal_id)
}

/// The phone's Adopt action: the route exists and follows the move's grant rules, so a
/// view-only device is refused 403 before anything is adopted.
#[tokio::test]
async fn adopt_archived_refuses_a_view_only_device() {
    let gateway = Gateway::start().await;
    let (dir, _, goal_id) = archived_hub().await;
    *crate::hub_runtime::supervisor_ext(gateway.state())
        .test_hub_dir
        .write() = Some(dir.path().to_owned());
    let token = gateway.authorized_machine_token();
    let device = gateway
        .state()
        .auth_manager
        .validate_token(&token)
        .expect("fixture device");
    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::View);

    let body = serde_json::json!({"goalIds": [goal_id]}).to_string();
    let (status, _, body) = gateway
        .post_to("/api/v1/supervisor/adopt-archived", &token, &body)
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    assert!(
        ferryx_hub::adoption::adopted(dir.path())
            .expect("ledger")
            .is_empty(),
        "nothing was adopted"
    );
    gateway.stop().await;
}

/// An owner Control device adopts a real archived goal through the real adoption code: the
/// goal is submitted in process into the holder hub's request service (no daemon runs in this
/// test, so a send over the daemon socket could not succeed), recorded in the ledger, and
/// answered 200 `{adopted: [reports]}` as the CLI prints them. A goal that fails as a whole is
/// reported beside the others; when every goal failed the typed refusal is the answer.
#[tokio::test]
async fn adopt_archived_submits_an_archived_goal_in_process_for_an_owner_control_device() {
    let gateway = Gateway::start().await;
    // The holder: the same owner under its own supervisor identity, with no goal yet.
    let holder = ferryx_hub::storage::memory().await.expect("holder hub db");
    let (holder_identity, _, _) = ferryx_hub::supervisor::provision_owner(
        &holder,
        OWNER,
        "qa-supervisor",
        "github.com/example/qa",
        "local",
        "/qa/repo/.git",
    )
    .await
    .expect("holder owner setup");
    *crate::hub_runtime::supervisor_ext(gateway.state())
        .test_hub
        .write() = Some((holder.clone(), OWNER.into()));
    let (dir, archived_supervisor, goal_id) = archived_hub().await;
    assert_ne!(
        holder_identity.supervisor_id, archived_supervisor,
        "two identities before adoption"
    );
    *crate::hub_runtime::supervisor_ext(gateway.state())
        .test_hub_dir
        .write() = Some(dir.path().to_owned());
    let token = gateway.authorized_machine_token();
    let path = "/api/v1/supervisor/adopt-archived";
    let source = format!("archived:{archived_supervisor}:{goal_id}");

    let (status, cache, body) = gateway.post_to(path, &token, r#"{"goalIds":[]}"#).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    let adopted = body["adopted"].as_array().expect("an adopted array");
    assert_eq!(adopted.len(), 1, "every adoptable goal: {body}");
    assert_eq!(adopted[0]["goalId"], goal_id.as_str());
    assert_eq!(adopted[0]["sourceId"], source.as_str());
    assert_eq!(adopted[0]["adopted"], true, "{body}");
    let holder_goal = adopted[0]["answer"]["receipt"]["goal_id"]
        .as_str()
        .expect("holder goal")
        .to_owned();
    assert!(
        ferryx_hub::supervisor::goal_of(&holder, &holder_goal)
            .await
            .expect("holder read")
            .is_some(),
        "the goal was admitted into the holder hub in process"
    );
    let ledger = ferryx_hub::adoption::adopted(dir.path()).expect("ledger");
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].source_id, source);

    // An explicit id re-adopts (the holder dedupes); an unknown one fails beside it.
    let both = serde_json::json!({"goalIds": [goal_id, "missing"]}).to_string();
    let (status, _, body) = gateway.post_to(path, &token, &both).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["adopted"][0]["answer"]["receipt"]["goal_id"],
        holder_goal.as_str()
    );
    assert_eq!(body["adopted"][1]["goalId"], "missing");
    assert_eq!(body["adopted"][1]["adopted"], false);
    assert_eq!(body["adopted"][1]["error"]["code"], "NOT_FOUND");

    let (status, _, body) = gateway
        .post_to(path, &token, r#"{"goalIds":["missing"]}"#)
        .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"], "NOT_FOUND");

    let (status, _, body) = gateway.post_to(path, &token, r#"{"goalId":"g1"}"#).await;
    assert_eq!(status, 400, "an unknown field is refused: {body}");
    gateway.stop().await;
}

/// A send the holder side refuses is a typed error, never 200: on standby with no paired
/// inventory the real send step answers SUPERVISOR_STANDBY for every goal, so the route
/// answers 409 naming the holder, records nothing, and the goal stays adoptable.
#[tokio::test]
async fn adopt_archived_answers_a_refused_send_with_its_typed_error() {
    let gateway = Gateway::start().await;
    let (dir, _, goal_id) = archived_hub().await;
    *crate::hub_runtime::supervisor_ext(gateway.state())
        .test_hub_dir
        .write() = Some(dir.path().to_owned());
    let token = gateway.authorized_machine_token();

    crate::hub_runtime::stand_by_for_test(Some(("mach-b", "Laptop B")));
    let body = serde_json::json!({"goalIds": [goal_id]}).to_string();
    let one = gateway
        .post_to("/api/v1/supervisor/adopt-archived", &token, &body)
        .await;
    let all = gateway
        .post_to("/api/v1/supervisor/adopt-archived", &token, "{}")
        .await;
    crate::hub_runtime::stand_by_for_test(None);

    for (case, (status, _, body)) in [("one", one), ("all", all)] {
        assert_eq!(status, 409, "{case}: {body}");
        assert_eq!(
            body["error"]["code"], SUPERVISOR_STANDBY_CODE,
            "{case}: {body}"
        );
        assert_eq!(
            body["error"]["details"]["holderMachineId"], "mach-b",
            "{case}: {body}"
        );
    }
    assert!(
        ferryx_hub::adoption::adopted(dir.path())
            .expect("ledger")
            .is_empty(),
        "nothing recorded"
    );
    gateway.stop().await;
}

// The standby peer routes (`supervisor/peer/*`): the same-account machine rule, not the
// agent-control switch, admits the caller; the holder serves and audits under its machine.

const PEER_READ: &str = "/api/v1/supervisor/peer/read";
const PEER_CONVERSE: &str = "/api/v1/supervisor/peer/converse";
const PEER_CONTROL: &str = "/api/v1/supervisor/peer/control";
const PEER_STOP: &str = r#"{"action":"stop","sessionId":"no-such-pane"}"#;

#[tokio::test]
async fn a_same_account_peer_reads_the_holder_panel_and_snapshot_with_agent_control_off() {
    let gateway = Gateway::start().await;
    gateway.state().agent_control_policy.set_enabled(false);
    let token = gateway.machine_peer_token("mach-standby");

    let (status, cache, panel) = gateway
        .post_to(PEER_READ, &token, r#"{"view":"panel"}"#)
        .await;
    assert_eq!(status, 200, "{panel}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    for list in ["decisions", "handling", "sessions", "log", "rules"] {
        assert!(panel[list].is_array(), "{list} in {panel}");
    }
    assert!(panel["paused"].is_boolean(), "{panel}");

    let (status, _, snapshot) = gateway
        .post_to(PEER_READ, &token, r#"{"view":"snapshot"}"#)
        .await;
    assert_eq!(status, 200, "{snapshot}");
    for list in ["lanes", "watched", "actions"] {
        assert!(snapshot[list].is_array(), "{list} in {snapshot}");
    }
    assert_eq!(
        snapshot["hostMachines"],
        serde_json::json!({}),
        "{snapshot}"
    );
    assert!(
        snapshot["selfHostIdOnHolder"].is_null(),
        "an unpaired caller has no host id here: {snapshot}"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn a_same_account_peer_converses_with_agent_control_off_and_the_message_is_stored() {
    let gateway = Gateway::start().await;
    let pool = converse_hub(&gateway).await;
    gateway.state().agent_control_policy.set_enabled(false);
    let token = gateway.machine_peer_token("mach-standby");

    let body = r#"{"text":"status of the build","mentions":[],"requestId":"peer-r1"}"#;
    let (status, _, answer) = gateway.post_to(PEER_CONVERSE, &token, body).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["reply"]["text"], "heard: status of the build");
    let stored = ferryx_hub::supervisor::transcript::by_request(&pool, "peer-r1")
        .await
        .expect("row");
    assert_eq!(stored.expect("owner row").text, "status of the build");
    gateway.stop().await;
}

#[tokio::test]
async fn an_unmarked_device_is_refused_every_peer_route_with_the_agent_control_marker() {
    let gateway = Gateway::start().await;
    gateway.state().agent_control_policy.set_enabled(false);
    let token = gateway.phone_token("mach-standby");

    for (path, body) in [
        (PEER_READ, r#"{"view":"panel"}"#),
        (
            PEER_CONVERSE,
            r#"{"text":"hi","mentions":[],"requestId":"r"}"#,
        ),
        (PEER_CONTROL, PEER_STOP),
    ] {
        let (status, _, answer) = gateway.post_to(path, &token, body).await;
        assert_eq!(status, 403, "{path}: {answer}");
        assert_eq!(answer["error"]["code"], "FORBIDDEN", "{path}");
        assert_eq!(
            answer["error"]["details"]["refusal"], "agentControl",
            "{path}: {answer}"
        );
    }
    assert!(
        gateway.state().agent_control_audit.latest(1).is_empty(),
        "a refused stop reaches nothing"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn an_excluded_or_view_only_peer_is_refused_the_peer_routes() {
    let gateway = Gateway::start().await;
    gateway.state().agent_control_policy.set_enabled(false);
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
    let (status, _, answer) = gateway.post_to(PEER_CONTROL, &token, PEER_STOP).await;
    assert_eq!(status, 403, "a view-only peer cannot control: {answer}");
    assert!(answer["error"]["details"]["refusal"].is_null(), "{answer}");

    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::Control);
    gateway
        .state()
        .agent_control_policy
        .exclude([device.id.clone()]);
    for (path, body) in [
        (PEER_READ, r#"{"view":"panel"}"#),
        (
            PEER_CONVERSE,
            r#"{"text":"hi","mentions":[],"requestId":"r"}"#,
        ),
        (PEER_CONTROL, PEER_STOP),
    ] {
        let (status, _, answer) = gateway.post_to(path, &token, body).await;
        assert_eq!(status, 403, "an excluded peer is refused {path}: {answer}");
        assert!(
            answer["error"]["details"]["refusal"].is_null(),
            "an exclusion is not marked: {answer}"
        );
    }
    gateway.stop().await;
}

#[tokio::test]
async fn a_peer_read_on_a_standby_holder_answers_supervisor_standby() {
    let gateway = Gateway::start().await;
    let token = gateway.machine_peer_token("mach-standby");

    crate::hub_runtime::stand_by_for_test(Some(("mach-b", "Laptop B")));
    let (status, _, body) = gateway
        .post_to(PEER_READ, &token, r#"{"view":"snapshot"}"#)
        .await;
    crate::hub_runtime::stand_by_for_test(None);

    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], SUPERVISOR_STANDBY_CODE, "{body}");
    assert_eq!(
        body["error"]["details"]["holderMachineId"], "mach-b",
        "{body}"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn a_malformed_peer_body_is_400_and_an_unmapped_pane_host_is_409() {
    let gateway = Gateway::start().await;
    let token = gateway.machine_peer_token("mach-standby");

    for (path, body) in [
        (PEER_READ, r#"{"view":"nope"}"#),
        (PEER_CONVERSE, r#"{"text":"hi"}"#),
        (PEER_CONTROL, "not json"),
        (PEER_CONTROL, r#"{"action":"explode"}"#),
        (PEER_CONTROL, r#"{"action":"setPaused","laneKey":"l"}"#),
    ] {
        let (status, _, answer) = gateway.post_to(path, &token, body).await;
        assert_eq!(status, 400, "{path} {body}: {answer}");
        assert_eq!(answer["error"]["code"], "INVALID_REQUEST", "{path} {body}");
    }

    let stop = r#"{"action":"stop","hostId":"no-such-host","sessionId":"pane-1"}"#;
    let (status, _, answer) = gateway.post_to(PEER_CONTROL, &token, stop).await;
    assert_eq!(status, 409, "{answer}");
    assert_eq!(answer["error"]["code"], peer::REMOTE_HOST_UNMAPPED_CODE);
    assert_eq!(answer["error"]["details"]["hostId"], "no-such-host");
    assert!(
        gateway.state().agent_control_audit.latest(1).is_empty(),
        "nothing was run"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn a_peer_stop_on_the_holder_runs_locally_and_is_audited_under_the_caller_machine() {
    let gateway = Gateway::start().await;
    gateway.state().agent_control_policy.set_enabled(false);
    let token = gateway.machine_peer_token("mach-standby");

    let (status, _, answer) = gateway.post_to(PEER_CONTROL, &token, PEER_STOP).await;
    assert_ne!(status, 403, "{answer}");
    let audit = gateway.state().agent_control_audit.latest(1);
    assert_eq!(
        audit.len(),
        1,
        "the stop reached the holder's agent-control service"
    );
    assert_eq!(
        (audit[0].op.as_str(), audit[0].device_id.as_str()),
        ("stop", "peer:mach-standby")
    );
    gateway.stop().await;
}

#[tokio::test]
async fn hosted_bot_enforced_across_device_and_peer_http_routes() {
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
            fence: 7,
            expires_in_secs: 60,
        }),
    );

    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();
    let peer_token = gateway.machine_peer_token("mach-standby");

    let (status, _, snap) = gateway.get("/api/v1/supervisor", &token).await;
    assert_eq!(status, 200, "{snap}");
    for path in [
        "/api/v1/supervisor?supervisorId=ops",
        "/api/v1/supervisor?supervisorId=default",
        "/api/v1/supervisor/panel?supervisorId=ops",
        "/api/v1/supervisor/prs?supervisorId=ops",
        "/api/v1/supervisor/setup?supervisorId=ops",
        "/api/v1/supervisor/conversation?projectId=p1&supervisorId=ops",
        "/api/v1/supervisor/transcript?supervisorId=ops",
        "/api/v1/supervisor/memory?supervisorId=ops",
    ] {
        let (status, _, body) = gateway.get(path, &token).await;
        assert_eq!(status, 409, "{path}: {body}");
        assert_eq!(
            body["error"]["code"],
            crate::hub_runtime::SUPERVISOR_NOT_HOSTED,
            "{path}"
        );
        if path.contains("supervisorId=ops") {
            assert_eq!(body["error"]["details"]["holderMachineId"], "mach-ops");
            assert_eq!(body["error"]["details"]["holderLabel"], "Ops Box");
        }
    }

    for (path, body) in [
        (
            "/api/v1/supervisor/pause",
            r#"{"paused":true,"supervisorId":"ops"}"#,
        ),
        ("/api/v1/supervisor/start?supervisorId=ops", ""),
        (
            "/api/v1/supervisor/memory",
            r#"{"requestId":"r1","goalId":"g1","expectedRevision":0,"action":"teach","payload":{"fact":"x"},"supervisorId":"ops"}"#,
        ),
        (
            "/api/v1/supervisor/request",
            r#"{"requestId":"r1","goalId":"g1","expectedRevision":0,"action":"pause","payload":{},"supervisorId":"default"}"#,
        ),
        (
            "/api/v1/supervisor/converse",
            r#"{"text":"hi","mentions":[],"requestId":"r1","supervisorId":"ops"}"#,
        ),
        ("/api/v1/supervisor/observe?supervisorId=ops", r#"{}"#),
        (
            "/api/v1/supervisor/lane-lifecycle?supervisorId=ops",
            r#"{"operation":"read"}"#,
        ),
        ("/api/v1/supervisor/actions/1/undo?supervisorId=ops", ""),
        ("/api/v1/supervisor/adopt-all?supervisorId=ops", ""),
        (
            "/api/v1/supervisor/adopt-archived?supervisorId=ops",
            r#"{}"#,
        ),
        (
            "/api/v1/supervisor/release-to?supervisorId=ops",
            r#"{"targetMachineId":"mach-b","capabilities":["supervisorWorkCoreV1"]}"#,
        ),
        (
            "/api/v1/supervisor/decisions/local:s1/answer?supervisorId=ops",
            r#"{"promptId":"p1","screenRevision":"r","optionIndex":0}"#,
        ),
        (
            "/api/v1/supervisor/decisions/local:s1/answer",
            r#"{"promptId":"p1","screenRevision":"r","optionIndex":0,"supervisorId":"ops"}"#,
        ),
    ] {
        let (status, _, answer) = gateway.post_to(path, &token, body).await;
        assert_eq!(status, 409, "{path} {body}: {answer}");
        assert_eq!(
            answer["error"]["code"],
            crate::hub_runtime::SUPERVISOR_NOT_HOSTED,
            "{path}"
        );
    }

    // An explicit null and two different ids are refused outright.
    for (path, body) in [
        (
            "/api/v1/supervisor/pause",
            r#"{"paused":true,"supervisorId":null}"#,
        ),
        (
            "/api/v1/supervisor/adopt-archived",
            r#"{"supervisorId":null}"#,
        ),
        (
            "/api/v1/supervisor/release-to",
            r#"{"targetMachineId":"mach-b","supervisorId":null}"#,
        ),
        (
            "/api/v1/supervisor/pause?supervisorId=work",
            r#"{"paused":true,"supervisorId":"ops"}"#,
        ),
        (
            "/api/v1/supervisor/decisions/local:s1/answer",
            r#"{"promptId":"p1","screenRevision":"r","optionIndex":0,"supervisorId":null}"#,
        ),
        (
            "/api/v1/supervisor/decisions/local:s1/answer?supervisorId=work",
            r#"{"promptId":"p1","screenRevision":"r","optionIndex":0,"supervisorId":"ops"}"#,
        ),
    ] {
        let (status, _, answer) = gateway.post_to(path, &token, body).await;
        assert_eq!(status, 400, "{path} {body}: {answer}");
    }

    for (path, body) in [
        (PEER_READ, r#"{"view":"snapshot"}"#),
        (PEER_READ, r#"{"view":"snapshot","supervisorId":"ops"}"#),
        (
            PEER_CONVERSE,
            r#"{"text":"hi","mentions":[],"requestId":"r1","supervisorId":"ops"}"#,
        ),
        (PEER_CONTROL, r#"{"action":"globalPause","paused":true}"#),
        (
            PEER_CONTROL,
            r#"{"action":"globalPause","paused":true,"supervisorId":"ops"}"#,
        ),
    ] {
        let (status, _, answer) = gateway.post_to(path, &peer_token, body).await;
        assert_eq!(status, 409, "{path} {body}: {answer}");
        assert_eq!(
            answer["error"]["code"],
            crate::hub_runtime::SUPERVISOR_NOT_HOSTED,
            "{path}"
        );
        if body.contains(r#""ops""#) {
            assert_eq!(answer["error"]["details"]["holderMachineId"], "mach-ops");
            assert_eq!(answer["error"]["details"]["holderLabel"], "Ops Box");
        }
    }
    let (status, _, ok_peer) = gateway
        .post_to(
            PEER_READ,
            &peer_token,
            r#"{"view":"snapshot","supervisorId":"work"}"#,
        )
        .await;
    assert_eq!(status, 200, "{ok_peer}");

    crate::hub_runtime::HOLDER_LOOKUP.cache_holder_for_test(&ops, None);
    crate::hub_runtime::set_hosted_state_for_test(prev);
    gateway.stop().await;
}

#[tokio::test]
async fn a_route_that_loses_its_bot_answers_not_hosted_and_a_default_host_refuses_work() {
    let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
    let bot = |id| {
        crate::hub_runtime::HostedBot::Bot(
            ferryx_hub::supervisor_home::SupervisorId::parse(id).unwrap(),
        )
    };
    let prev = crate::hub_runtime::set_hosted_state_for_test(Some(bot("work")));
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();

    crate::hub_runtime::switch_at("admitted", bot("ops"));
    let (status, _, lost) = gateway
        .get("/api/v1/supervisor/setup?supervisorId=work", &token)
        .await;
    assert_eq!(status, 409, "{lost}");
    assert_eq!(
        lost["error"]["code"],
        crate::hub_runtime::SUPERVISOR_NOT_HOSTED
    );

    crate::hub_runtime::set_hosted_state_for_test(Some(bot("default")));
    let peer_token = gateway.machine_peer_token("mach-standby");
    let (status, _, refused) = gateway
        .post_to(
            PEER_READ,
            &peer_token,
            r#"{"view":"snapshot","supervisorId":"work"}"#,
        )
        .await;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(
        refused["error"]["code"],
        crate::hub_runtime::SUPERVISOR_NOT_HOSTED
    );
    crate::hub_runtime::set_hosted_state_for_test(prev);
    gateway.stop().await;
}

#[tokio::test]
async fn a_snapshot_or_panel_that_loses_its_bot_is_refused_over_http_and_to_a_peer() {
    let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
    let bot = |id| {
        crate::hub_runtime::HostedBot::Bot(
            ferryx_hub::supervisor_home::SupervisorId::parse(id).unwrap(),
        )
    };
    let prev = crate::hub_runtime::set_hosted_state_for_test(Some(bot("work")));
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();
    let peer_token = gateway.machine_peer_token("mach-standby");

    for (path, peer_view) in [
        ("/api/v1/supervisor?supervisorId=work", None),
        ("/api/v1/supervisor/panel?supervisorId=work", None),
        (PEER_READ, Some("snapshot")),
        (PEER_READ, Some("panel")),
    ] {
        crate::hub_runtime::set_hosted_state_for_test(Some(bot("work")));
        crate::hub_runtime::switch_at("admitted", bot("ops"));
        let (status, _, answer) = match peer_view {
            Some(view) => {
                let body = format!(r#"{{"view":"{view}","supervisorId":"work"}}"#);
                gateway.post_to(path, &peer_token, &body).await
            }
            None => gateway.get(path, &token).await,
        };
        assert_eq!(status, 409, "{path} {peer_view:?}: {answer}");
        assert_eq!(
            answer["error"]["code"],
            crate::hub_runtime::SUPERVISOR_NOT_HOSTED
        );
        assert!(
            answer.get("hub").is_none() && answer.get("log").is_none(),
            "{answer}"
        );
    }
    crate::hub_runtime::set_hosted_state_for_test(prev);
    gateway.stop().await;
}

const BOT_CHANGES: [&str; 6] = [
    "/api/v1/supervisor/bots",
    "/api/v1/supervisor/bots/unhost",
    "/api/v1/supervisor/bots/work/rename",
    "/api/v1/supervisor/bots/work/host",
    "/api/v1/supervisor/bots/work/move",
    "/api/v1/supervisor/bots/work/delete",
];

#[tokio::test]
async fn only_an_admitted_machine_control_device_may_change_supervisor_bots() {
    let gateway = Gateway::start().await;
    let list = "/api/v1/supervisor/bots";
    let (status, _, _) = gateway
        .send(client().get(format!("http://{}{list}", gateway.addr)))
        .await;
    assert_eq!(status, 401, "a list without a token");
    for path in BOT_CHANGES {
        let (status, _, body) = gateway
            .send(client().post(format!("http://{}{path}", gateway.addr)))
            .await;
        assert_eq!(status, 401, "{path} -> {body}");
    }

    let mirror = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let outsider = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    gateway
        .state()
        .agent_control_policy
        .restrict_to(["another-device"]);
    let (status, _, body) = gateway.get(list, &mirror).await;
    assert_eq!(status, 403, "{body}");
    for token in [&mirror, &outsider] {
        for path in BOT_CHANGES {
            let (status, _, body) = gateway.post_to(path, token, "not json").await;
            assert_eq!(status, 403, "{path} -> {body}");
            assert_eq!(body["error"]["code"], "FORBIDDEN", "{path}");
        }
    }
    gateway.stop().await;
}

#[tokio::test]
async fn the_bot_routes_answer_the_services_typed_refusals() {
    use crate::hub_runtime::bots::{set_test_env, TestEnv, TestRegistry};
    let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
    let home = tempfile::tempdir().unwrap();
    let relay = TestRegistry::new(&[("default", None), ("work", Some("mach-b"))]);
    set_test_env(Some(TestEnv {
        home: home.path().to_owned(),
        relay: Some(relay),
        open: Arc::new(|_| Box::pin(async { panic!("no hub runs in this fixture") })),
        peer: None,
    }));
    let gateway = Gateway::start().await;
    let token = gateway.authorized_machine_token();
    let bots = "/api/v1/supervisor/bots";

    let (status, _, created) = gateway.post_to(bots, &token, r#"{"name": "Side"}"#).await;
    assert_eq!(status, 200, "{created}");
    let (status, cache, list) = gateway.get(bots, &token).await;
    assert_eq!((status, cache.as_deref()), (200, Some("no-store")));
    let row = |id: &str| {
        let rows = list["bots"].as_array().unwrap();
        rows.iter()
            .find(|bot| bot["supervisorId"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(row("work")["holder"]["machineId"], "mach-b");
    assert_eq!(row("work")["state"], "held");
    let side = created["bot"]["supervisorId"].as_str().unwrap();
    assert_eq!(row(side)["name"], "Side");

    for (path, body, status, code) in [
        ("", r#"{"name": "Side"}"#, 409, "SUPERVISOR_NAME_TAKEN"),
        ("", r#"{"label": "Side"}"#, 400, "INVALID_REQUEST"),
        ("/work/rename", "{}", 400, "INVALID_REQUEST"),
        ("/work/move", "{}", 400, "INVALID_REQUEST"),
        (
            "/gone/rename",
            r#"{"name": "x"}"#,
            404,
            "SUPERVISOR_UNKNOWN",
        ),
        ("/Not_An_Id/delete", "", 400, "SUPERVISOR_ID_INVALID"),
        ("/work/delete", "", 409, "SUPERVISOR_HOSTED"),
        ("/work/delete?supervisorId=side", "", 400, "INVALID_REQUEST"),
        // This daemon runs no hub, so there is nothing to switch.
        ("/work/host", "", 503, "SUPERVISOR_UNAVAILABLE"),
        ("/unhost", "", 503, "SUPERVISOR_UNAVAILABLE"),
        ("/work/release", "", 404, "NOT_FOUND"),
    ] {
        let (answered, _, value) = gateway
            .post_to(&format!("{bots}{path}"), &token, body)
            .await;
        assert_eq!(answered, status, "{path} {body} -> {value}");
        assert_eq!(value["error"]["code"], code, "{path} {body}");
    }
    set_test_env(None);
    gateway.stop().await;
}

/// Another machine of the account may ask this one to take a bot while agent control is off, as
/// it may ask for a release; every other change stays behind the switch.
#[tokio::test]
async fn a_machine_of_the_account_may_ask_only_for_a_bot_move() {
    let gateway = Gateway::start().await;
    let peer = gateway.machine_peer_token("mach-peer");
    gateway.state().agent_control_policy.set_enabled(false);
    let (status, _, body) = gateway
        .post_to(
            "/api/v1/supervisor/bots/work/move",
            &peer,
            r#"{"to": "local"}"#,
        )
        .await;
    // Admitted: this fixture's daemon runs no hub to move the bot into.
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], "SUPERVISOR_UNAVAILABLE");
    for path in BOT_CHANGES
        .into_iter()
        .filter(|path| !path.ends_with("/move"))
    {
        let (status, _, body) = gateway.post_to(path, &peer, "").await;
        assert_eq!(status, 403, "{path} -> {body}");
    }
    gateway.stop().await;
}

/// The machine that takes a bot after an `unhost` or a switch needs the final checkpoint this
/// machine kept, so the checkpoint route alone still serves a bot that is not hosted here: only
/// to a machine of the account that names it, only that bot's archive, and only while the account
/// has the bot.
#[tokio::test]
async fn a_kept_checkpoint_is_served_only_to_a_machine_of_the_account_that_names_the_bot() {
    use crate::hub_runtime::bots::{set_test_env, TestEnv, TestRegistry};
    use crate::hub_runtime::HostedBot;
    use crate::supervisor_checkpoint as cp;
    let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
    let bot = |id: &str| ferryx_hub::supervisor_home::SupervisorId::parse(id).unwrap();
    let previous = crate::hub_runtime::set_hosted_state_for_test(Some(HostedBot::Unhosted));
    let home = tempfile::tempdir().unwrap();
    let relay = TestRegistry::new(&[("default", None), ("work", None), ("ops", None)]);
    set_test_env(Some(TestEnv {
        home: home.path().to_owned(),
        relay: Some(relay.clone()),
        open: Arc::new(|_| Box::pin(async { panic!("no hub runs in this fixture") })),
        peer: None,
    }));
    let gateway = Gateway::start().await;
    let peer = gateway.machine_peer_token("mach-b");
    let outsider = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    crate::remote::auth::TEST_REMOTE_DIR.with(|dir| {
        *dir.borrow_mut() = Some(home.path().to_owned());
    });
    // `gone` was deleted from the account; its store is still on this machine's disk.
    for id in ["work", "ops", "gone"] {
        let bytes = format!("the state of {id}").into_bytes();
        cp::CheckpointStore::new(cp::checkpoint_dir_for(&bot(id)).unwrap())
            .save(&cp::checkpoint_id_of(&bytes), &bytes, 1, false)
            .unwrap();
    }
    let read = |query: &'static str, token: &str| {
        let request = client()
            .get(format!(
                "http://{}/api/v1/supervisor/checkpoint{query}",
                gateway.addr
            ))
            .bearer_auth(token);
        async move {
            let response = request.send().await.expect("response");
            let status = response.status().as_u16();
            let id = response
                .headers()
                .get(cp::CHECKPOINT_ID_HEADER)
                .map(|id| id.to_str().unwrap().to_owned());
            (status, id, response.bytes().await.unwrap().to_vec())
        }
    };
    let code = |body: &[u8]| {
        let body: serde_json::Value = serde_json::from_slice(body).unwrap();
        body["error"]["code"].as_str().unwrap().to_owned()
    };

    for hosted in [HostedBot::Unhosted, HostedBot::Bot(bot("ops"))] {
        crate::hub_runtime::set_hosted_state_for_test(Some(hosted));
        let (status, id, body) = read("?supervisorId=work", &peer).await;
        assert_eq!((status, body.as_slice()), (200, &b"the state of work"[..]));
        assert_eq!(id, Some(cp::checkpoint_id_of(b"the state of work")));

        // A device the account did not vouch for: a phone, or a machine of another account.
        let (status, id, body) = read("?supervisorId=work", &outsider).await;
        assert_eq!((status, id), (403, None));
        assert_eq!(code(&body), "FORBIDDEN");

        for (query, status, refusal) in [
            ("?supervisorId=gone", 404, "SUPERVISOR_UNKNOWN"),
            ("?supervisorId=never", 404, "SUPERVISOR_UNKNOWN"),
            ("?supervisorId=..%2Fwork", 400, "SUPERVISOR_ID_INVALID"),
            ("?supervisorId=Work", 400, "SUPERVISOR_ID_INVALID"),
            ("?supervisorId=", 400, "SUPERVISOR_ID_INVALID"),
        ] {
            let (answered, id, body) = read(query, &peer).await;
            assert_eq!((answered, id), (status, None), "{query}");
            assert_eq!(code(&body), refusal, "{query}");
        }

        // Every other read of that bot stays with the machine that hosts it (D18).
        let (status, _, body) = gateway
            .post_to(
                PEER_READ,
                &peer,
                r#"{"view":"snapshot","supervisorId":"work"}"#,
            )
            .await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(
            body["error"]["code"],
            crate::hub_runtime::SUPERVISOR_NOT_HOSTED
        );
    }

    // A request that names no bot is about the hosted one.
    let (status, _, body) = read("", &peer).await;
    assert_eq!((status, body.as_slice()), (200, &b"the state of ops"[..]));

    // Without the relay nobody can tell whether the account still has the bot.
    relay.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, id, body) = read("?supervisorId=work", &peer).await;
    assert_eq!((status, id), (503, None));
    assert_eq!(code(&body), "SUPERVISOR_RELAY_UNREACHABLE");

    crate::remote::auth::TEST_REMOTE_DIR.with(|dir| *dir.borrow_mut() = None);
    set_test_env(None);
    crate::hub_runtime::set_hosted_state_for_test(previous);
    gateway.stop().await;
}
