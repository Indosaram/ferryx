//! The supervisor chat device routes over the real router, with a recording fake in place of
//! `chat_dispatch::handle` so each route's op, its standby answer and its access rule are pinned
//! without a hub.

use super::*;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Mutex;
use tokio::sync::Notify;

const LIMIT: Duration = Duration::from_secs(10);

/// Records every op as JSON and answers it with `answer`.
struct Recorder {
    ops: Mutex<Vec<serde_json::Value>>,
    answer: Box<dyn Fn(&ChatOp) -> Result<serde_json::Value, RequestFailure> + Send + Sync>,
}

impl Recorder {
    fn new(
        answer: impl Fn(&ChatOp) -> Result<serde_json::Value, RequestFailure> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            ops: Mutex::new(Vec::new()),
            answer: Box::new(answer),
        })
    }

    fn echo() -> Arc<Self> {
        Self::new(|op| Ok(json!({ "answered": op.name() })))
    }

    fn ops(&self) -> Vec<serde_json::Value> {
        self.ops.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl DeviceDispatch for Recorder {
    async fn run(&self, op: ChatOp) -> Result<serde_json::Value, RequestFailure> {
        self.ops
            .lock()
            .unwrap()
            .push(serde_json::to_value(&op).expect("op json"));
        (self.answer)(&op)
    }
}

struct Gateway {
    _root: tempfile::TempDir,
    daemon: crate::daemon::server::DaemonServer,
    addr: SocketAddr,
    tasks: tokio::task::JoinSet<()>,
}

impl Gateway {
    async fn start(dispatch: Arc<dyn DeviceDispatch>, turn_wait: Duration) -> Self {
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
        dispatch_for_test(Some((dispatch, turn_wait)));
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
        let pin = auth
            .create_scoped_pairing_code(permission, scope)
            .expect("pin");
        auth.exchange_pairing_code(&pin, "supervisor chat fixture")
            .expect("token")
            .0
    }

    /// A machine Control device the owner admitted to agent control.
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
        let mut request = client()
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

    async fn get(&self, path: &str, token: &str) -> (u16, serde_json::Value) {
        self.call(reqwest::Method::GET, path, token, None).await
    }

    async fn post(
        &self,
        path: &str,
        token: &str,
        body: serde_json::Value,
    ) -> (u16, serde_json::Value) {
        self.call(reqwest::Method::POST, path, token, Some(body))
            .await
    }

    async fn delete(&self, path: &str, token: &str) -> (u16, serde_json::Value) {
        self.call(reqwest::Method::DELETE, path, token, None).await
    }

    async fn stop(mut self) {
        crate::hub_runtime::stand_by_for_test(None);
        dispatch_for_test(None);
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

const THREADS: &str = "/api/v1/supervisor/chat/threads";
const TURNS: &str = "/api/v1/supervisor/chat/threads/thr-1/turns";

fn turn(request_id: &str) -> serde_json::Value {
    json!({ "prompt": "status?", "requestId": request_id })
}

fn assert_standby(route: &str, status: u16, body: &serde_json::Value) {
    assert_eq!(status, 409, "{route}: {body}");
    assert_eq!(
        body["error"]["code"],
        ferryx_hub::holder::SUPERVISOR_STANDBY,
        "{route}"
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

/// Every route reaches the dispatcher with exactly its op and fields; none is a harness write.
#[tokio::test]
async fn every_route_maps_to_its_op() {
    let recorder = Recorder::new(|op| match op {
        ChatOp::SendTurn { input, .. } => Ok(json!({
            "status": "completed",
            "requestId": input.request_id,
            "replayed": false,
        })),
        _ => Ok(json!({ "answered": op.name() })),
    });
    let gateway = Gateway::start(recorder.clone(), LIMIT).await;
    let token = gateway.owner_token();
    let get = reqwest::Method::GET;
    let post = reqwest::Method::POST;
    let delete = reqwest::Method::DELETE;

    let routes: Vec<(
        reqwest::Method,
        String,
        Option<serde_json::Value>,
        serde_json::Value,
    )> = vec![
        (
            get.clone(),
            format!("{THREADS}?topLevelOnly=true&limit=5&projectBinding=p-1"),
            None,
            json!({"op": "listThreads", "query": {"projectBinding": "p-1", "parentThreadId": null, "topLevelOnly": true, "limit": 5}}),
        ),
        (
            post.clone(),
            THREADS.into(),
            Some(json!({"title": "Release"})),
            json!({"op": "createThread", "input": {"threadId": null, "parentThreadId": null, "title": "Release", "projectBinding": null, "workspacePath": null, "hostId": null, "harnessId": null, "modelOverride": null, "permissionMode": null}}),
        ),
        (
            get.clone(),
            format!("{THREADS}/thr-1"),
            None,
            json!({"op": "threadDetail", "threadId": "thr-1"}),
        ),
        (
            post.clone(),
            format!("{THREADS}/thr-1/children"),
            Some(json!({"title": "Child"})),
            json!({"op": "createChildThread", "parentThreadId": "thr-1", "input": {"threadId": null, "parentThreadId": null, "title": "Child", "projectBinding": null, "workspacePath": null, "hostId": null, "harnessId": null, "modelOverride": null, "permissionMode": null}}),
        ),
        (
            get.clone(),
            format!("{THREADS}/thr-1/events?sinceRevision=7&limit=3"),
            None,
            json!({"op": "threadEvents", "threadId": "thr-1", "sinceRevision": 7, "limit": 3}),
        ),
        (
            post.clone(),
            TURNS.into(),
            Some(turn("req-1")),
            json!({"op": "sendTurn", "threadId": "thr-1"}),
        ),
        (
            get.clone(),
            "/api/v1/supervisor/harnesses".into(),
            None,
            json!({"op": "listHarnesses"}),
        ),
        (
            get.clone(),
            "/api/v1/supervisor/harnesses/discover".into(),
            None,
            json!({"op": "discoverHarnesses"}),
        ),
        (
            get.clone(),
            "/api/v1/supervisor/runtime-stamps?threadId=thr-1&limit=2".into(),
            None,
            json!({"op": "runtimeStamps", "threadId": "thr-1", "limit": 2}),
        ),
        (
            get.clone(),
            "/api/v1/supervisor/memories?q=release&limit=4".into(),
            None,
            json!({"op": "queryMemories", "query": {"scope": null, "projectBinding": null, "threadId": null, "q": "release", "sinceRevision": null, "includeDeleted": false, "limit": 4}}),
        ),
        (
            post.clone(),
            "/api/v1/supervisor/memories".into(),
            Some(json!({"scope": "all_projects", "content": "ship on fridays"})),
            json!({"op": "putMemory", "input": {"scope": "all_projects", "content": "ship on fridays", "editedByUser": true}}),
        ),
        (
            delete.clone(),
            "/api/v1/supervisor/memories/mem-1".into(),
            None,
            json!({"op": "forgetMemory", "memoryId": "mem-1"}),
        ),
        (
            get.clone(),
            "/api/v1/supervisor/chat/outbox".into(),
            None,
            json!({"op": "outboxList"}),
        ),
        (
            delete.clone(),
            "/api/v1/supervisor/chat/outbox/req-9".into(),
            None,
            json!({"op": "outboxDiscard", "requestId": "req-9"}),
        ),
    ];

    for (method, path, body, _) in &routes {
        let (status, answer) = gateway
            .call(method.clone(), path, &token, body.clone())
            .await;
        assert_eq!(status, 200, "{method} {path}: {answer}");
    }
    let ops = recorder.ops();
    assert_eq!(ops.len(), routes.len(), "{ops:?}");
    for ((method, path, _, expected), op) in routes.iter().zip(&ops) {
        if expected["op"] == "sendTurn" {
            assert_eq!(op["op"], "sendTurn");
            assert_eq!(op["threadId"], "thr-1");
            assert_eq!(op["input"]["prompt"], "status?");
            assert_eq!(
                op["input"]["requestId"], "req-1",
                "the route never mints its own id"
            );
        } else {
            assert_eq!(op, expected, "{method} {path}");
        }
        assert!(
            !matches!(op["op"].as_str(), Some("upsertHarness" | "deleteHarness")),
            "{method} {path} wrote a harness"
        );
    }
    gateway.stop().await;
}

/// On a standby the holder-only routes answer 409 SUPERVISOR_STANDBY naming the holder and
/// never reach the dispatcher.
#[tokio::test]
async fn a_standby_refuses_holder_routes_naming_the_holder() {
    let recorder = Recorder::echo();
    let gateway = Gateway::start(recorder.clone(), LIMIT).await;
    let token = gateway.owner_token();
    crate::hub_runtime::stand_by_for_test(Some(("mach-b", "Laptop B")));

    for path in [
        THREADS.to_owned(),
        format!("{THREADS}/thr-1"),
        format!("{THREADS}/thr-1/events"),
        "/api/v1/supervisor/harnesses".into(),
        "/api/v1/supervisor/harnesses/discover".into(),
        "/api/v1/supervisor/runtime-stamps".into(),
    ] {
        let (status, body) = gateway.get(&path, &token).await;
        assert_standby(&path, status, &body);
    }
    for path in [THREADS.to_owned(), format!("{THREADS}/thr-1/children")] {
        let (status, body) = gateway.post(&path, &token, json!({"title": "t"})).await;
        assert_standby(&path, status, &body);
    }
    assert!(recorder.ops().is_empty(), "{:?}", recorder.ops());
    gateway.stop().await;
}

/// On a standby memory and the outbox are answered by this daemon, never refused.
#[tokio::test]
async fn a_standby_serves_memory_and_the_outbox_locally() {
    let recorder = Recorder::echo();
    let gateway = Gateway::start(recorder.clone(), LIMIT).await;
    let token = gateway.owner_token();
    crate::hub_runtime::stand_by_for_test(Some(("mach-b", "Laptop B")));

    let answers = [
        gateway.get("/api/v1/supervisor/memories", &token).await,
        gateway
            .post(
                "/api/v1/supervisor/memories",
                &token,
                json!({"scope": "project", "projectBinding": "p-1", "content": "use the qa host"}),
            )
            .await,
        gateway
            .delete("/api/v1/supervisor/memories/mem-1", &token)
            .await,
        gateway.get("/api/v1/supervisor/chat/outbox", &token).await,
        gateway
            .delete("/api/v1/supervisor/chat/outbox/req-1", &token)
            .await,
    ];
    for (status, body) in &answers {
        assert_eq!(*status, 200, "{body}");
    }
    let names: Vec<_> = recorder
        .ops()
        .iter()
        .map(|op| op["op"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        names,
        [
            "queryMemories",
            "putMemory",
            "forgetMemory",
            "outboxList",
            "outboxDiscard"
        ]
    );
    gateway.stop().await;
}

/// On a standby a send goes to the dispatcher (forward or queue); a queued send is 202.
#[tokio::test]
async fn a_standby_send_is_accepted_202_when_queued() {
    let recorder = Recorder::new(|op| {
        Ok(serde_json::to_value(DeferredTurn::Queued {
            request_id: op.request_id().unwrap_or_default().to_owned(),
            holder_machine_id: Some("mach-b".into()),
            reason: "holder unreachable".into(),
        })
        .unwrap())
    });
    let gateway = Gateway::start(recorder.clone(), LIMIT).await;
    let token = gateway.owner_token();
    crate::hub_runtime::stand_by_for_test(Some(("mach-b", "Laptop B")));

    let (status, body) = gateway.post(TURNS, &token, turn("req-q")).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["status"], "queued");
    assert_eq!(body["requestId"], "req-q");
    assert_eq!(recorder.ops().len(), 1);
    gateway.stop().await;
}

/// A send without a `requestId` is 400 and runs nothing.
#[tokio::test]
async fn a_send_without_a_request_id_is_refused() {
    let recorder = Recorder::echo();
    let gateway = Gateway::start(recorder.clone(), LIMIT).await;
    let token = gateway.owner_token();

    for body in [
        json!({"prompt": "hi"}),
        json!({"prompt": "hi", "requestId": "  "}),
        json!({"requestId": "req-1"}),
    ] {
        let (status, answer) = gateway.post(TURNS, &token, body.clone()).await;
        assert_eq!(status, 400, "{body}: {answer}");
        assert_eq!(answer["error"]["code"], "INVALID_REQUEST", "{body}");
    }
    assert!(recorder.ops().is_empty());
    gateway.stop().await;
}

/// A send still running after the bounded wait is `202 {status: "running", requestId}`, and the
/// turn finishes once anyway; a resend of the same `requestId` carries that id unchanged, and
/// the holder's replay answer comes back as is.
#[tokio::test]
async fn a_long_send_answers_running_and_finishes_once() {
    struct Slow {
        release: Notify,
        finished: Notify,
        runs: Mutex<Vec<String>>,
    }
    #[async_trait::async_trait]
    impl DeviceDispatch for Slow {
        async fn run(&self, op: ChatOp) -> Result<serde_json::Value, RequestFailure> {
            let request_id = op.request_id().unwrap_or_default().to_owned();
            let first = {
                let mut runs = self.runs.lock().unwrap();
                runs.push(request_id.clone());
                runs.len() == 1
            };
            if !first {
                return Ok(
                    json!({"status": "completed", "requestId": request_id, "replayed": true}),
                );
            }
            self.release.notified().await;
            self.finished.notify_one();
            Ok(json!({"status": "completed", "requestId": request_id, "replayed": false}))
        }
    }
    let slow = Arc::new(Slow {
        release: Notify::new(),
        finished: Notify::new(),
        runs: Mutex::new(Vec::new()),
    });
    let gateway = Gateway::start(slow.clone(), Duration::ZERO).await;
    let token = gateway.owner_token();

    let (status, body) = gateway.post(TURNS, &token, turn("req-long")).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body, json!({"status": "running", "requestId": "req-long"}));

    let finished = slow.finished.notified();
    slow.release.notify_one();
    tokio::time::timeout(LIMIT, finished)
        .await
        .expect("the turn outlives the request and finishes");

    dispatch_for_test(Some((slow.clone() as Arc<dyn DeviceDispatch>, LIMIT)));
    let (status, body) = gateway.post(TURNS, &token, turn("req-long")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["replayed"], true);
    assert_eq!(*slow.runs.lock().unwrap(), ["req-long", "req-long"]);
    gateway.stop().await;
}

/// The device surface has no harness write route: registering or removing a harness is not
/// routed at all, and nothing reaches the dispatcher.
#[tokio::test]
async fn no_route_writes_a_harness() {
    let recorder = Recorder::echo();
    let gateway = Gateway::start(recorder.clone(), LIMIT).await;
    let token = gateway.owner_token();
    let attempts = [
        (
            reqwest::Method::POST,
            "/api/v1/supervisor/harnesses",
            Some(json!({"harnessId": "h", "command": "sh"})),
        ),
        (
            reqwest::Method::PUT,
            "/api/v1/supervisor/harnesses",
            Some(json!({})),
        ),
        (
            reqwest::Method::DELETE,
            "/api/v1/supervisor/harnesses/h-1",
            None,
        ),
        (
            reqwest::Method::PUT,
            "/api/v1/supervisor/harnesses/h-1",
            Some(json!({})),
        ),
        (
            reqwest::Method::POST,
            "/api/v1/supervisor/harnesses/discover",
            Some(json!({})),
        ),
    ];
    for (method, path, body) in attempts {
        let (status, answer) = gateway.call(method.clone(), path, &token, body).await;
        assert!(
            matches!(status, 404 | 405),
            "{method} {path} is routed: {status} {answer}"
        );
    }
    assert!(recorder.ops().is_empty());
    gateway.stop().await;
}

/// A view-only device reads but cannot send, create, write or forget memory, or discard; a
/// mirror device and a device outside agent control cannot even read.
#[tokio::test]
async fn a_view_only_device_reads_but_cannot_mutate() {
    let recorder = Recorder::echo();
    let gateway = Gateway::start(recorder.clone(), LIMIT).await;
    let token = gateway.owner_token();
    let device = gateway
        .state()
        .auth_manager
        .validate_token(&token)
        .expect("fixture device");
    gateway
        .state()
        .auth_manager
        .force_device_permission(&device.id, DevicePermission::View);

    for path in [
        THREADS,
        "/api/v1/supervisor/memories",
        "/api/v1/supervisor/chat/outbox",
    ] {
        let (status, body) = gateway.get(path, &token).await;
        assert_eq!(status, 200, "a view-only device reads {path}: {body}");
    }
    let reads = recorder.ops().len();
    let refused = [
        gateway.post(TURNS, &token, turn("req-v")).await,
        gateway.post(THREADS, &token, json!({"title": "t"})).await,
        gateway
            .post(&format!("{THREADS}/thr-1/children"), &token, json!({}))
            .await,
        gateway
            .post(
                "/api/v1/supervisor/memories",
                &token,
                json!({"scope": "all_projects", "content": "x"}),
            )
            .await,
        gateway
            .delete("/api/v1/supervisor/memories/mem-1", &token)
            .await,
        gateway
            .delete("/api/v1/supervisor/chat/outbox/req-1", &token)
            .await,
    ];
    for (status, body) in &refused {
        assert_eq!(*status, 403, "{body}");
        assert_eq!(body["error"]["code"], "FORBIDDEN", "{body}");
    }
    assert_eq!(
        recorder.ops().len(),
        reads,
        "no mutation reached the dispatcher"
    );

    let mirror = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let outsider = gateway.token(DevicePermission::Control, DeviceAccessScope::Machine);
    for other in [&mirror, &outsider] {
        let (status, body) = gateway.get(THREADS, other).await;
        assert_eq!(status, 403, "{body}");
    }
    assert_eq!(recorder.ops().len(), reads);
    gateway.stop().await;
}

/// A malformed body or query is 400 after the device is admitted, and runs nothing.
#[tokio::test]
async fn a_malformed_request_is_400_and_runs_nothing() {
    let recorder = Recorder::echo();
    let gateway = Gateway::start(recorder.clone(), LIMIT).await;
    let token = gateway.owner_token();

    let (status, body) = gateway
        .post(
            "/api/v1/supervisor/memories",
            &token,
            json!({"content": "no scope"}),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = gateway
        .get(&format!("{THREADS}/thr-1/events?sinceRevision=x"), &token)
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(recorder.ops().is_empty());
    gateway.stop().await;
}

/// The bounded wait ends well inside the relay's budget for a forwarded send.
#[test]
fn the_turn_wait_ends_inside_the_relay_budget() {
    let relay_budget =
        Duration::from_millis(crate::remote::reference_chat::input::REFERENCE_SUBMIT_DEADLINE_MS)
            + Duration::from_secs(15);
    assert!(TURN_WAIT + Duration::from_secs(15) < relay_budget);
    assert!(TURN_WAIT < Duration::from_secs(600));
}

#[tokio::test]
async fn supervisor_chat_routes_enforce_hosted_bot_and_never_touch_dispatcher_or_outbox() {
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
            fence: 4,
            expires_in_secs: 60,
        }),
    );

    let recorder = Recorder::echo();
    let gateway = Gateway::start(recorder.clone(), LIMIT).await;
    let token = gateway.owner_token();

    for path in [
        "/api/v1/supervisor/chat/threads?supervisorId=ops",
        "/api/v1/supervisor/chat/threads/thr-1?supervisorId=ops",
        "/api/v1/supervisor/chat/threads/thr-1/events?sinceRevision=0&supervisorId=ops",
        "/api/v1/supervisor/runtime-stamps?supervisorId=ops",
        "/api/v1/supervisor/memories?supervisorId=ops",
        "/api/v1/supervisor/chat/outbox?supervisorId=default",
    ] {
        let (status, body) = gateway.get(path, &token).await;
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

    for (path, payload) in [
        (THREADS, json!({"title": "t", "supervisorId": "ops"})),
        (
            TURNS,
            json!({"prompt": "hi", "requestId": "req-ops", "supervisorId": "ops"}),
        ),
        (
            "/api/v1/supervisor/memories",
            json!({"scope": "global", "content": "note", "supervisorId": "default"}),
        ),
    ] {
        let (status, body) = gateway.post(path, &token, payload).await;
        assert_eq!(status, 409, "{path}: {body}");
        assert_eq!(
            body["error"]["code"],
            crate::hub_runtime::SUPERVISOR_NOT_HOSTED,
            "{path}"
        );
    }

    let (status, body) = gateway
        .delete("/api/v1/supervisor/memories/mem-1?supervisorId=ops", &token)
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        body["error"]["code"],
        crate::hub_runtime::SUPERVISOR_NOT_HOSTED
    );

    assert!(
        recorder.ops().is_empty(),
        "foreign supervisorId must never reach dispatcher/outbox: {:?}",
        recorder.ops()
    );

    // Omitted supervisorId and explicit hosted bot (`work`) both succeed.
    let (status, _) = gateway.get(THREADS, &token).await;
    assert_eq!(status, 200);
    let (status, _) = gateway
        .get("/api/v1/supervisor/chat/threads?supervisorId=work", &token)
        .await;
    assert_eq!(status, 200);
    assert_eq!(recorder.ops().len(), 2);

    crate::hub_runtime::HOLDER_LOOKUP.cache_holder_for_test(&ops, None);
    crate::hub_runtime::set_hosted_state_for_test(prev);
    gateway.stop().await;
}

#[tokio::test]
async fn a_spawned_send_keeps_the_bot_its_request_was_admitted_for() {
    use crate::hub_runtime::{AbsentBot, HostedBot, SUPERVISOR_NOT_HOSTED};

    /// Re-admits with no id, as `chat_dispatch::handle` does, after a switch.
    struct SwitchThenAdmit;
    #[async_trait::async_trait]
    impl DeviceDispatch for SwitchThenAdmit {
        async fn run(&self, _op: ChatOp) -> Result<serde_json::Value, RequestFailure> {
            crate::hub_runtime::set_hosted_state(HostedBot::Bot(
                ferryx_hub::supervisor_home::SupervisorId::parse("ops").unwrap(),
            ));
            crate::hub_runtime::require_hosted_bot_async(None, None, AbsentBot::Hosted).await?;
            Ok(json!({ "reachedTheNewBot": true }))
        }
    }
    let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
    let prev = crate::hub_runtime::set_hosted_state_for_test(Some(HostedBot::Bot(
        ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap(),
    )));

    let response = crate::hub_runtime::with_admission(async {
        crate::hub_runtime::require_hosted_bot_async(None, Some("work"), AbsentBot::Hosted)
            .await
            .expect("admitted");
        send_turn(
            Arc::new(SwitchThenAdmit),
            ChatOp::QueryMemories {
                query: Default::default(),
            },
            Duration::from_secs(5),
        )
        .await
    })
    .await;

    assert_eq!(response.status().as_u16(), 409);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], SUPERVISOR_NOT_HOSTED);
    crate::hub_runtime::set_hosted_state_for_test(prev);
}
