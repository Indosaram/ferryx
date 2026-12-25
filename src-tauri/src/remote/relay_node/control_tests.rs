use super::*;
use crate::account::billing::entitlement::{FREE_HOSTS, GRACE_SECS};
use crate::account::mailer::FileMailer;
use crate::account::origin::DeploymentMode;
use crate::account::relay_routes::{
    assign_machine_in, list_nodes_in, list_routes_in, register_node_in, revoke_node_in,
    set_node_state_in,
};
use crate::account::service::{revoke_machine, AccountState};
use crate::account::store::store_sqlite::{STANDBY_MARKER_FILENAME, STORE_SQLITE_FILENAME};
use crate::account::store::{
    BillingStateRecord, MachineRecord, SessionRecord, SubscriptionRecord, UserRecord,
};
use crate::remote::protocol::ControlAuth;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::Message as ClientMessage;

pub(in crate::remote::relay_node) const WAIT: Duration = Duration::from_secs(20);
/// Refreshes and frames on their own clock are out of the way unless a test asks for them.
pub(in crate::remote::relay_node) const QUIET: StreamTiming = StreamTiming {
    refresh: Duration::from_secs(3600),
    alive: Duration::from_secs(3600),
    idle: Duration::from_secs(3600),
};
pub(in crate::remote::relay_node) const PROMPT: StreamTiming = StreamTiming {
    refresh: Duration::from_millis(20),
    ..QUIET
};

type Stream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(in crate::remote::relay_node) fn key(seed: u8) -> String {
    let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
    STANDARD.encode(key.verifying_key().to_bytes())
}

/// A control relay with the account `u1` (session `session-1`), its machine `m1` (key 1) routed to
/// `node-1`, and a second node.
pub(in crate::remote::relay_node) struct Control {
    pub(in crate::remote::relay_node) base: String,
    pub(in crate::remote::relay_node) relay: RelayState,
    pub(in crate::remote::relay_node) gateway: Arc<LocalAccountGateway>,
    pub(in crate::remote::relay_node) account: Arc<AccountState>,
    pub(in crate::remote::relay_node) token: String,
    pub(in crate::remote::relay_node) other_token: String,
    pub(in crate::remote::relay_node) epoch: u64,
    pub(in crate::remote::relay_node) client: reqwest::Client,
    pub(in crate::remote::relay_node) server: tokio::task::JoinHandle<()>,
    pub(in crate::remote::relay_node) _dir: tempfile::TempDir,
}

impl Drop for Control {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Control {
    pub(in crate::remote::relay_node) async fn start(
        mode: DeploymentMode,
        timing: StreamTiming,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mailer = Arc::new(FileMailer::with_dir(dir.path().join("mail")));
        let account = Arc::new(
            AccountState::new(dir.path().join("account"), "https://relay.test", mailer)
                .with_deployment_mode(mode),
        );
        let now = now_secs();
        account
            .mutate(|store| {
                for user_id in ["u1", "u2"] {
                    store.users.insert(
                        user_id.into(),
                        UserRecord {
                            user_id: user_id.into(),
                            email: format!("{user_id}@example.com"),
                            created_at: now,
                        },
                    );
                }
                store.sessions.insert(
                    token_hash("session-1"),
                    SessionRecord {
                        user_id: "u1".into(),
                        expires_at: now + 3600,
                    },
                );
                Ok(())
            })
            .unwrap();
        let store_dir = account.data_dir.clone();
        let token = register_node_in(&store_dir, "node-1", "https://node-1.relay.test")
            .unwrap()
            .token;
        let other_token = register_node_in(&store_dir, "node-2", "https://node-2.relay.test")
            .unwrap()
            .token;

        let key_store = dir.path().join("machine_keys.json");
        let keys = json!({ "m1": key(1), "guest": key(9) });
        std::fs::write(&key_store, keys.to_string()).unwrap();
        let relay = RelayState::new_with_key_store(vec!["operator".into()], &key_store).unwrap();
        let gateway = Arc::new(LocalAccountGateway::new(account.clone()));
        relay.set_account_gateway(gateway.clone());
        relay.set_home_route_store(store_dir.clone(), account.relay_origin.clone());
        let router = router(relay.clone(), gateway.clone(), store_dir, timing);
        let (base, server) = serve(router).await;
        let mut control = Self {
            base,
            relay,
            gateway,
            account,
            token,
            other_token,
            epoch: 0,
            client: reqwest::Client::new(),
            server,
            _dir: dir,
        };
        control.enroll("u1", "m1", &key(1));
        control.epoch = control.assign("m1", "node-1");
        control
    }

    pub(in crate::remote::relay_node) fn dir(&self) -> &std::path::Path {
        &self.account.data_dir
    }

    pub(in crate::remote::relay_node) fn enroll(
        &self,
        user_id: &str,
        machine_id: &str,
        public_key: &str,
    ) {
        let record = MachineRecord {
            machine_record_id: format!("rec-{machine_id}"),
            owner_user_id: user_id.into(),
            machine_id: machine_id.into(),
            display_name: machine_id.into(),
            public_key: public_key.into(),
            attach_public_key: format!("attach-{machine_id}"),
            relay_origin: "https://relay.test".into(),
            platform: "linux".into(),
            enrollment_epoch: 1,
            enrolled_at: 1,
            last_seen_at: 1,
            device_key: None,
        };
        self.account
            .mutate(|store| {
                store
                    .machines
                    .insert(record.machine_record_id.clone(), record);
                Ok(())
            })
            .unwrap();
    }

    pub(in crate::remote::relay_node) fn unenroll(&self, machine_id: &str) {
        self.account
            .mutate(|store| {
                store.machines.remove(&format!("rec-{machine_id}"));
                Ok(())
            })
            .unwrap();
    }

    /// Revokes a machine of `u1` through the account API.
    pub(in crate::remote::relay_node) async fn revoke(&self, machine_id: &str) {
        let bearer = HeaderValue::from_static("Bearer session-1");
        let revoked = revoke_machine(
            State(self.account.clone()),
            axum::extract::Path(format!("rec-{machine_id}")),
            HeaderMap::from_iter([(axum::http::header::AUTHORIZATION, bearer)]),
        );
        assert_eq!(revoked.await.unwrap(), StatusCode::NO_CONTENT);
    }

    pub(in crate::remote::relay_node) fn sign_out(&self, bearer: &str) {
        self.account
            .mutate(|store| {
                store.sessions.remove(&token_hash(bearer));
                Ok(())
            })
            .unwrap();
    }

    pub(in crate::remote::relay_node) fn assign(&self, machine_id: &str, node_id: &str) -> u64 {
        assign_machine_in(self.dir(), machine_id, node_id, now_secs())
            .unwrap()
            .route_epoch
    }

    /// Puts `u1` one machine over the Free limit, in a grace period that began `ago` seconds ago.
    pub(in crate::remote::relay_node) fn start_grace(&self, ago: u64) {
        for index in 0..FREE_HOSTS {
            self.enroll("u1", &format!("filler-{index}"), &format!("key-{index}"));
        }
        self.account
            .mutate(|store| {
                store.billing_states.insert(
                    "u1".into(),
                    BillingStateRecord {
                        owner_key: "u1".into(),
                        grace_started_at: Some(now_secs() - ago),
                        stopped_at: None,
                        last_notice: None,
                    },
                );
                Ok(())
            })
            .unwrap();
    }

    pub(in crate::remote::relay_node) fn upgrade(&self) {
        self.account
            .mutate(|store| {
                store.subscriptions.insert(
                    "sub-1".into(),
                    SubscriptionRecord {
                        subscription_id: "sub-1".into(),
                        owner_user_id: "u1".into(),
                        org_id: None,
                        plan_key: "pro_monthly".into(),
                        seats: 0,
                        host_packs: 0,
                        kind: crate::account::billing::routes::KIND_BASE.into(),
                        status: "active".into(),
                        ends_at: None,
                        ls_customer_id: None,
                        ls_updated_at: now_secs(),
                        manage_url: None,
                    },
                );
                Ok(())
            })
            .unwrap();
    }

    pub(in crate::remote::relay_node) fn request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}/internal/node/v1/{path}", self.base))
    }

    pub(in crate::remote::relay_node) async fn post_as(
        &self,
        node: (&str, &str),
        path: &str,
        body: Value,
    ) -> (u16, Value) {
        let response = self
            .request(reqwest::Method::POST, path)
            .header(NODE_ID_HEADER, node.0)
            .header(NODE_CONTRACT_HEADER, "1")
            .bearer_auth(node.1)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers()[NODE_CONTRACT_HEADER], "1");
        (
            response.status().as_u16(),
            response.json().await.unwrap_or(Value::Null),
        )
    }

    pub(in crate::remote::relay_node) async fn post(
        &self,
        path: &str,
        body: Value,
    ) -> (u16, Value) {
        self.post_as(("node-1", &self.token), path, body).await
    }

    /// The value of an `ok` answer.
    pub(in crate::remote::relay_node) async fn ok<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: Value,
    ) -> T {
        let (status, answer) = self.post(path, body).await;
        assert_eq!((status, &answer["result"]), (200, &json!("ok")), "{answer}");
        serde_json::from_value(answer["value"].clone()).unwrap()
    }

    pub(in crate::remote::relay_node) async fn refusal(
        &self,
        path: &str,
        body: Value,
    ) -> AccountRefusal {
        let (status, answer) = self.post(path, body).await;
        assert_eq!(
            (status, &answer["result"]),
            (200, &json!("refused")),
            "{answer}"
        );
        serde_json::from_value(answer["value"].clone()).unwrap()
    }

    pub(in crate::remote::relay_node) fn admit_body(&self, generation: u64) -> Value {
        json!({
            "machineId": "m1", "publicKey": key(1),
            "routeEpoch": self.epoch, "channelGeneration": generation,
        })
    }

    pub(in crate::remote::relay_node) async fn admit(&self, generation: u64) -> AdmitAnswer {
        self.ok("admit", self.admit_body(generation)).await
    }

    /// A snapshot of a node that holds `m1` under `enrollment_id` and one account session.
    pub(in crate::remote::relay_node) async fn snapshot(
        &self,
        enrollment_id: Option<&str>,
    ) -> SnapshotAnswer {
        let body = SnapshotRequest {
            machines: vec![HeldMachine {
                machine_id: "m1".into(),
                enrollment_id: enrollment_id.map(str::to_owned),
                route_epoch: self.epoch,
                channel_generation: Some(1),
            }],
            sessions: vec![token_hash("session-1")],
            settled: None,
        };
        self.ok("snapshot", serde_json::to_value(body).unwrap())
            .await
    }

    /// Opens the event stream and reads its hello.
    pub(in crate::remote::relay_node) async fn stream(&self) -> Stream {
        let url = format!(
            "{}/internal/node/v1/events",
            self.base.replacen("http", "ws", 1)
        );
        let mut request = url.into_client_request().unwrap();
        let headers = request.headers_mut();
        headers.insert(NODE_ID_HEADER, HeaderValue::from_static("node-1"));
        headers.insert(NODE_CONTRACT_HEADER, HeaderValue::from_static("1"));
        headers.insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {}", self.token)).unwrap(),
        );
        let (mut stream, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let hello = next_event(&mut stream).await;
        assert!(matches!(hello, NodeEvent::Hello { .. }), "{hello:?}");
        stream
    }
}

pub(in crate::remote::relay_node) async fn serve(
    router: Router,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let service = router.into_make_service_with_connect_info::<std::net::SocketAddr>();
    let server = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    (base, server)
}

async fn next_message(stream: &mut Stream) -> ClientMessage {
    timeout(WAIT, stream.next())
        .await
        .expect("control must send a frame")
        .expect("the stream must stay open")
        .expect("the stream must not fail")
}

async fn next_event(stream: &mut Stream) -> NodeEvent {
    match next_message(stream).await {
        ClientMessage::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected an event, got {other:?}"),
    }
}

/// Reads until control closes the stream and returns the reason.
async fn close_reason(stream: &mut Stream) -> String {
    loop {
        if let ClientMessage::Close(frame) = next_message(stream).await {
            let frame = frame.expect("a close carries its reason");
            assert_eq!(u16::from(frame.code), 1008);
            return frame.reason.to_string();
        }
    }
}

pub(in crate::remote::relay_node) fn caller(bearer: &str, machine_id: &str) -> Value {
    json!({ "kind": "caller", "bearer": bearer, "machineId": machine_id })
}

pub(in crate::remote::relay_node) fn machine(machine_id: &str) -> Value {
    json!({ "kind": "machine", "machineId": machine_id })
}

fn last_heartbeat(control: &Control) -> u64 {
    list_nodes_in(control.dir())
        .unwrap()
        .into_iter()
        .find(|node| node.node_id == "node-1")
        .unwrap()
        .last_heartbeat
}

const ENDPOINTS: [(&str, &str); 6] = [
    ("POST", "authorize"),
    ("POST", "admit"),
    ("POST", "touch"),
    ("POST", "heartbeat"),
    ("POST", "snapshot"),
    ("GET", "events"),
];

#[tokio::test]
async fn every_endpoint_refuses_a_missing_wrong_or_revoked_token() {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    let send = async |method: &str, path: &str, node: Option<(&str, &str)>| {
        let mut request = control
            .request(method.parse().unwrap(), path)
            // The token is judged before the version and the body.
            .header(NODE_CONTRACT_HEADER, "99")
            .body("not json");
        if let Some((node_id, token)) = node {
            request = request.header(NODE_ID_HEADER, node_id).bearer_auth(token);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.headers()[NODE_CONTRACT_HEADER], "1", "{path}");
        let status = response.status().as_u16();
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            (status, &body["code"]),
            (401, &json!(NODE_UNAUTHORIZED)),
            "{path}"
        );
        assert_eq!(
            body.get("result"),
            None,
            "a 401 is not an answer about the subject"
        );
    };
    for (method, path) in ENDPOINTS {
        send(method, path, None).await;
        send(method, path, Some(("node-1", "wrong"))).await;
        // Another node's valid token, an unknown node, and control's own id.
        send(method, path, Some(("node-1", &control.other_token))).await;
        send(method, path, Some(("node-9", &control.token))).await;
        send(method, path, Some(("node-0", &control.token))).await;
        send(method, path, Some(("Node 1", &control.token))).await;
    }
    assert_eq!(control.post("heartbeat", json!({})).await.0, 200);
    revoke_node_in(control.dir(), "node-1").unwrap();
    for (method, path) in ENDPOINTS {
        send(method, path, Some(("node-1", &control.token))).await;
    }
}

#[tokio::test]
async fn an_older_or_newer_node_is_refused_and_ages_out() {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    for (method, path) in ENDPOINTS {
        for version in [None, Some("0"), Some("2"), Some("one")] {
            let mut request = control
                .request(method.parse().unwrap(), path)
                .header(NODE_ID_HEADER, "node-1")
                .bearer_auth(&control.token)
                .body("{}");
            if let Some(version) = version {
                request = request.header(NODE_CONTRACT_HEADER, version);
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status().as_u16(), 409, "{path} {version:?}");
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["code"], NODE_CONTRACT_UNSUPPORTED);
            assert_eq!(body["details"]["supported"], json!([1]));
        }
    }
    assert_eq!(
        last_heartbeat(&control),
        0,
        "a refused heartbeat is not stored"
    );
    let _: HeartbeatAnswer = control.ok("heartbeat", json!({})).await;
    assert!(last_heartbeat(&control) > 0);
}

#[test]
fn an_answer_has_the_contract_version_of_the_node() {
    // Control one version ahead. A node accepts only its own version in an answer.
    let served = |sent: &'static str| {
        let headers = HeaderMap::from_iter([(
            NODE_CONTRACT_HEADER.parse().unwrap(),
            HeaderValue::from_static(sent),
        )]);
        served_contract(&headers, &[1, 2])
    };
    assert_eq!(served("1"), Some(1));
    assert_eq!(served("2"), Some(2));
    assert_eq!((served("3"), served("one")), (None, None));
    assert_eq!(served_contract(&HeaderMap::new(), &[1, 2]), None);
}

#[tokio::test]
async fn the_newest_admission_counts_under_the_stored_epoch() {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    let nodes = control.relay.nodes();
    let held = || nodes.link("node-1").view.lock().machines["m1"].channel_generation;
    control.admit(7).await;
    control.admit(6).await;
    assert_eq!(held(), Some(7), "the older admission only ended later");

    // Control went back to an older database than the daemon's route.
    let mut ahead = control.admit_body(8);
    ahead["routeEpoch"] = json!(control.epoch + 5);
    let admitted: AdmitAnswer = control.ok("admit", ahead).await;
    let stored = Some(("node-1".to_string(), control.epoch));
    assert_eq!(nodes.admitted("m1"), stored);
    let held_there = json!([{
        "machineId": "m1", "enrollmentId": admitted.enrollment_id,
        "routeEpoch": control.epoch + 5, "channelGeneration": 8,
    }]);
    let snapshot = json!({ "machines": held_there });
    let _: SnapshotAnswer = control.ok("snapshot", snapshot).await;
    assert_eq!(nodes.admitted("m1"), stored);
}

#[tokio::test]
async fn account_refusals_reach_the_node_unchanged() {
    let control = Control::start(DeploymentMode::Commercial, QUIET).await;
    control.enroll("u2", "m2", &key(2));
    control.assign("m2", "node-1");
    let local = async |bearer: &str, machine_id: &str| {
        control
            .gateway
            .authorize_caller_for_machine(AuthorizeCallerRequest {
                bearer: Some(bearer.into()),
                machine_id: machine_id.into(),
            })
            .await
    };

    let unknown: AuthorizeAnswer = control.ok("authorize", caller("nobody", "m1")).await;
    let Ok(CallerAuthorization::NotASession(expected)) = local("nobody", "m1").await else {
        panic!("the bearer is not a session");
    };
    assert_eq!(expected.status, 401);
    assert_eq!(unknown, AuthorizeAnswer::NotASession(expected));

    let foreign = control
        .refusal("authorize", caller("session-1", "m2"))
        .await;
    assert_eq!(
        (foreign.status, foreign.code.as_str()),
        (404, "MACHINE_NOT_FOUND")
    );
    assert_eq!(
        local("session-1", "m2").await,
        Err(AccountGatewayError::Refused(foreign))
    );

    control.start_grace(GRACE_SECS + 30);
    let stopped = control
        .refusal("authorize", caller("session-1", "m1"))
        .await;
    assert_eq!(
        (stopped.status, stopped.code.as_str()),
        (402, "REMOTE_SUSPENDED")
    );
    assert!(stopped.details.as_ref().unwrap()["graceEndsAt"].is_u64());
    assert_eq!(control.refusal("authorize", machine("m1")).await, stopped);
    assert_eq!(
        local("session-1", "m1").await,
        Err(AccountGatewayError::Refused(stopped))
    );
    let admission = control.refusal("admit", control.admit_body(1)).await;
    assert_eq!(
        control
            .gateway
            .authorize_control_admission(ControlAdmissionRequest {
                machine_id: "m1".into(),
                public_key: key(1),
                route_epoch: None,
            })
            .await,
        Err(AccountGatewayError::Refused(admission.clone()))
    );
    assert_eq!(
        (admission.status, admission.code.as_str()),
        (403, "REMOTE_SUSPENDED")
    );
    assert!(control.relay.nodes().admitted("m1").is_none());
}

#[tokio::test]
async fn a_node_acts_only_for_machines_routed_to_it() {
    let mut control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    control.enroll("u1", "m-home", &key(3));
    control.enroll("u1", "m-other", &key(4));
    let other_epoch = control.assign("m-other", "node-2");
    let bodies = |machine_id: &str, seed: u8| {
        [
            ("authorize", caller("session-1", machine_id)),
            ("authorize", machine(machine_id)),
            (
                "admit",
                json!({
                    "machineId": machine_id, "publicKey": key(seed),
                    "routeEpoch": u32::MAX, "channelGeneration": 1,
                }),
            ),
            ("touch", json!({ "machineId": machine_id })),
        ]
    };
    for (path, body) in bodies("m-other", 4) {
        let refusal = control.refusal(path, body).await;
        assert_eq!(
            (refusal.status, refusal.code.as_str()),
            (409, "HOME_RELAY_MOVED")
        );
        let details = refusal.details.unwrap();
        assert_eq!(details["expectedNodeId"], "node-2");
        assert_eq!(details["presentedNodeId"], "node-1");
        assert_eq!(details["homeOrigin"], "https://node-2.relay.test");
        assert_eq!(details["routeEpoch"], other_epoch);
        assert!(details.get("route").is_none(), "{details}");
    }
    // A machine without a route is on control's own relay.
    for (path, body) in bodies("m-home", 3) {
        let refusal = control.refusal(path, body).await;
        assert_eq!(refusal.code, "HOME_RELAY_MOVED");
        let details = refusal.details.unwrap();
        assert_eq!(details["expectedNodeId"], "node-0");
        assert_eq!(details["homeOrigin"], control.account.relay_origin);
        assert!(details.get("routeEpoch").is_none());
    }
    // A caller who may not use the machine is refused as such and does not learn its home.
    let stranger = control
        .refusal("authorize", caller("nobody", "m-other"))
        .await;
    assert_eq!(stranger.code, "HOME_RELAY_MOVED");
    assert_eq!(stranger.details, None);
    assert!(!stranger.message.contains("node-"), "{}", stranger.message);
    control.enroll("u2", "m-foreign", &key(5));
    control.assign("m-foreign", "node-2");
    let foreign = control
        .refusal("authorize", caller("session-1", "m-foreign"))
        .await;
    assert_eq!(foreign.code, "MACHINE_NOT_FOUND");
    let mut wrong_key = bodies("m-other", 4)[2].1.clone();
    wrong_key["publicKey"] = json!(key(5));
    let claimed = control.refusal("admit", wrong_key).await;
    assert_ne!(claimed.code, "HOME_RELAY_MOVED");
    assert_eq!(claimed.details, None);
    let [_, machine_check, _, touch] = bodies("../etc", 3);
    for (path, body) in [machine_check, touch] {
        assert_eq!(control.refusal(path, body).await.code, "INVALID_MACHINE_ID");
    }
    let seen = |machine_id: &str| {
        crate::account::service::enrolled_machine_by_id(&control.account, machine_id)
            .unwrap()
            .last_seen_at
    };
    assert_eq!((seen("m-other"), seen("m-home")), (1, 1));
    let _: () = control.ok("touch", json!({ "machineId": "m1" })).await;
    assert!(seen("m1") > 1);

    let stale = control.admit_body(1);
    control.epoch = control.assign("m1", "node-1");
    let refusal = control.refusal("admit", stale.clone()).await;
    assert_eq!(
        (refusal.status, refusal.code.as_str()),
        (409, "ROUTE_STALE_EPOCH")
    );
    let details = refusal.details.unwrap();
    assert_eq!(details["expectedEpoch"], control.epoch);
    assert_eq!(details["presentedEpoch"], stale["routeEpoch"]);
    assert!(control.relay.nodes().admitted("m1").is_none());
}

#[tokio::test]
async fn admission_needs_the_key_control_bound() {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    let mut body = control.admit_body(1);
    body["publicKey"] = json!(key(2));
    let claimed = control.refusal("admit", body).await;
    assert_eq!(
        (claimed.status, claimed.code.as_str()),
        (409, MACHINE_ID_CLAIMED)
    );

    let admitted = control.admit(1).await;
    assert_eq!(admitted.public_key, key(1));
    assert_eq!(
        (admitted.route.node_id.as_str(), admitted.route.route_epoch),
        ("node-1", control.epoch)
    );
    let enrollment_id = admitted.enrollment_id.expect("the account enrolled m1");
    assert_eq!(control.admit(2).await.enrollment_id, Some(enrollment_id));

    // Bound by control's relay but not enrolled with the account; and bound by nobody.
    let unenrolled = |machine_id: &str| {
        json!({
            "machineId": machine_id, "publicKey": key(9),
            "routeEpoch": control.assign(machine_id, "node-1"), "channelGeneration": 1,
        })
    };
    let guest: AdmitAnswer = control.ok("admit", unenrolled("guest")).await;
    assert_eq!(guest.enrollment_id, None);
    let unbound = control.refusal("admit", unenrolled("stranger")).await;
    assert_eq!(
        (unbound.status, unbound.code.as_str()),
        (403, MACHINE_KEY_UNBOUND)
    );
    assert!(control.relay.nodes().admitted("stranger").is_none());

    // The account enrollment is a binding too, before control's relay ever saw the machine.
    control.enroll("u1", "fresh", &key(9));
    let fresh: AdmitAnswer = control.ok("admit", unenrolled("fresh")).await;
    assert!(fresh.enrollment_id.is_some());

    // Control's relay took it without an enrollment token, so its binding ends with the enrollment.
    let auth = ControlAuth {
        enrollment_token: None,
        machine_id: "fresh".into(),
        display_name: "fresh".into(),
        public_key: key(9),
        signature: String::new(),
        timestamp: 0,
        device_key: None,
    };
    assert_eq!(control.relay.bind_machine_key(&auth), Ok(true));
    control.unenroll("fresh");
    let unbound = control.refusal("admit", unenrolled("fresh")).await;
    assert_eq!(unbound.code, MACHINE_KEY_UNBOUND);
}

#[tokio::test]
async fn an_outage_is_unavailable_and_never_an_answer() {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    // Node tokens and routes stay readable while the account tables do not.
    lease_read(control.dir(), |conn| {
        conn.execute_batch("ALTER TABLE users RENAME TO users_gone")
            .map_err(|error| error.to_string())
    })
    .unwrap();
    let request = AuthorizeCallerRequest {
        bearer: Some("session-1".into()),
        machine_id: "m1".into(),
    };
    let own = control.gateway.authorize_caller_for_machine(request).await;
    assert!(
        matches!(own, Ok(CallerAuthorization::NotASession(ref refusal)) if refusal.status == 500),
        "the relay's own wording stays: {own:?}"
    );
    let own = control
        .gateway
        .authorize_control_admission(ControlAdmissionRequest {
            machine_id: "m1".into(),
            public_key: key(1),
            route_epoch: None,
        })
        .await;
    assert!(
        matches!(own, Ok(ref outcome) if !outcome.account_enrolled),
        "{own:?}"
    );

    for (path, body, code) in [
        (
            "authorize",
            caller("session-1", "m1"),
            ACCOUNT_UNAVAILABLE_CODE,
        ),
        (
            "admit",
            control.admit_body(1),
            ACCOUNT_ENTITLEMENT_UNAVAILABLE_CODE,
        ),
    ] {
        let (status, body) = control.post(path, body).await;
        assert_eq!(
            (status, &body["code"]),
            (503, &json!(code)),
            "{path}: {body}"
        );
        assert_eq!(body.get("result"), None);
        assert!(
            !body.to_string().contains("users"),
            "the detail stays here: {body}"
        );
    }
    assert!(control.relay.nodes().admitted("m1").is_none());

    // With the whole store unreadable not even the token can be judged: that is no 401.
    let store = control.dir().join(STORE_SQLITE_FILENAME);
    for sidecar in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{sidecar}", store.display()));
    }
    std::fs::write(store, b"not a sqlite database").unwrap();
    let (status, body) = control.post("heartbeat", json!({})).await;
    assert_eq!(
        (status, &body["code"]),
        (503, &json!(ACCOUNT_UNAVAILABLE_CODE))
    );
}

#[tokio::test]
async fn internal_refusals_become_unavailable() {
    let internal = AccountGatewayError::Refused(AccountRefusal::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
        "cannot open /var/lib/ferryx/account.sqlite",
    ));
    let response = NodeError::Account(internal).into_response();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["code"], ACCOUNT_UNAVAILABLE_CODE);
    assert!(!body.to_string().contains("/var/lib"), "{body}");
}

#[tokio::test]
async fn a_standby_answers_reads_and_refuses_the_heartbeat() {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    std::fs::write(control.dir().join(STANDBY_MARKER_FILENAME), b"").unwrap();
    let (status, body) = control.post("heartbeat", json!({})).await;
    assert_eq!((status, &body["code"]), (503, &json!(READ_ONLY_ERROR_CODE)));
    let answer: AuthorizeAnswer = control.ok("authorize", caller("session-1", "m1")).await;
    assert!(matches!(answer, AuthorizeAnswer::Session { .. }));
}

#[tokio::test]
async fn grants_say_when_they_end() {
    let control = Control::start(DeploymentMode::Commercial, QUIET).await;
    let session = async || match control.ok("authorize", caller("session-1", "m1")).await {
        AuthorizeAnswer::Session {
            user_id,
            ends_in_secs: Some(ends),
        } if user_id == "u1" => ends,
        other => panic!("expected a session with an end, got {other:?}"),
    };
    let device = async || match control.ok("authorize", machine("m1")).await {
        AuthorizeAnswer::MachineAllowed { ends_in_secs } => ends_in_secs,
        other => panic!("expected an allowed machine, got {other:?}"),
    };
    let near = |ends: u64, expected: u64| ends <= expected && ends + 60 > expected;

    assert!(
        near(session().await, 3600),
        "the session expires in an hour"
    );
    assert_eq!(device().await, None);
    assert_eq!(control.admit(1).await.ends_in_secs, None);

    control.start_grace(GRACE_SECS - 600);
    assert!(near(session().await, 600), "the grace period ends first");
    assert!(near(device().await.unwrap(), 600));
    let admitted = control.admit(2).await;
    assert!(near(admitted.ends_in_secs.unwrap(), 600));
    let snapshot = control.snapshot(admitted.enrollment_id.as_deref()).await;
    assert!(matches!(
        snapshot.machines[0].access,
        MachineAccess::Allowed { ends_in_secs: Some(ends) } if near(ends, 600)
    ));
}

#[tokio::test]
async fn control_counts_a_node_held_machine_as_live() {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    let record =
        || crate::account::service::enrolled_machine_by_id(&control.account, "m1").unwrap();
    let live = || control.account.is_machine_live_for_takeover(&record());
    let lost = |generation: u64| {
        json!({ "lost": [{
            "machineId": "m1", "routeEpoch": control.epoch, "channelGeneration": generation,
        }] })
    };
    assert!(!live());
    control.admit(7).await;
    assert!(live());
    // The report about the channel before the readmission arrives late.
    let _: HeartbeatAnswer = control.ok("heartbeat", lost(6)).await;
    assert!(live());
    let _: HeartbeatAnswer = control.ok("heartbeat", lost(7)).await;
    assert!(!live());
    assert_eq!(
        control.relay.nodes().held_machines(),
        ["m1"],
        "its sessions may still run"
    );

    control.admit(8).await;
    assert!(live());
    let silent_since = Instant::now().checked_sub(NODE_SILENCE_LIMIT).unwrap();
    let link = control.relay.nodes().link("node-1");
    link.view.lock().last_request = silent_since;
    assert!(!live(), "a silent node holds nothing");
    assert!(control.relay.nodes().held_machines().is_empty());
}

#[tokio::test]
async fn a_snapshot_replaces_what_control_knew() {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    let enrollment_id = control.admit(1).await.enrollment_id;
    let snapshot = control.snapshot(enrollment_id.as_deref()).await;
    assert_eq!((snapshot.revision, snapshot.state), (0, NodeState::Active));
    assert!(snapshot.revoked_sessions.is_empty());
    let standing = &snapshot.machines[0];
    assert_eq!(standing.enrollment_id, enrollment_id);
    assert_eq!(
        standing.access,
        MachineAccess::Allowed { ends_in_secs: None }
    );
    assert_eq!(standing.route.as_ref().unwrap().route_epoch, control.epoch);
    assert!(control.relay.nodes().admitted("m1").is_some());

    // Held as never enrolled: the enrollment is news, not a revocation.
    let standing = control.snapshot(None).await.machines.remove(0);
    assert_eq!(standing.enrollment_id, enrollment_id);
    assert_eq!(
        standing.access,
        MachineAccess::Allowed { ends_in_secs: None }
    );

    // Enrolled again with another key: the enrollment the node holds is gone.
    control.enroll("u1", "m1", &key(5));
    control.sign_out("session-1");
    let snapshot = control.snapshot(enrollment_id.as_deref()).await;
    assert_eq!(snapshot.machines[0].access, MachineAccess::Revoked);
    assert_eq!(snapshot.machines[0].enrollment_id, None);
    assert_eq!(snapshot.revoked_sessions, [token_hash("session-1")]);
    assert!(control.relay.nodes().admitted("m1").is_none());

    let admitted: AdmitAnswer = control.admit(2).await;
    assert_eq!(
        admitted.enrollment_id, None,
        "the bound key is not the enrolled one"
    );
    let empty: SnapshotAnswer = control.ok("snapshot", json!({ "machines": [] })).await;
    assert!(empty.machines.is_empty());
    assert!(control.relay.nodes().held_machines().is_empty());
}

#[tokio::test]
async fn store_changes_are_pushed_in_revision_order() {
    let control = Control::start(DeploymentMode::SelfHost, PROMPT).await;
    let enrollment_id = control.admit(1).await.enrollment_id;
    let mut stream = control.stream().await;
    let snapshot = control.snapshot(enrollment_id.as_deref()).await;
    let mut cursor = FeedCursor::at(&snapshot);

    let epoch = control.assign("m1", "node-2");
    let event = next_event(&mut stream).await;
    assert_eq!(cursor.step(&event), FeedStep::Apply);
    let NodeEvent::Machine {
        revision: 1,
        standing,
    } = event
    else {
        panic!("expected the new route, got {event:?}");
    };
    let route = standing.route.unwrap();
    assert_eq!(
        (route.node_id.as_str(), route.route_epoch),
        ("node-2", epoch)
    );
    assert_eq!(
        standing.access,
        MachineAccess::Allowed { ends_in_secs: None }
    );

    set_node_state_in(control.dir(), "node-1", NodeState::Draining).unwrap();
    let event = next_event(&mut stream).await;
    assert_eq!(cursor.step(&event), FeedStep::Apply);
    assert_eq!(
        event,
        NodeEvent::NodeState {
            revision: 2,
            state: NodeState::Draining
        }
    );
    let heartbeat: HeartbeatAnswer = control.ok("heartbeat", json!({})).await;
    assert_eq!(heartbeat.state, NodeState::Draining);

    control.sign_out("session-1");
    let event = next_event(&mut stream).await;
    assert_eq!(cursor.step(&event), FeedStep::Apply);
    let session = token_hash("session-1");
    assert_eq!(
        event,
        NodeEvent::SessionRevoked {
            revision: 3,
            session
        }
    );

    control.unenroll("m1");
    let event = next_event(&mut stream).await;
    assert_eq!(cursor.step(&event), FeedStep::Apply);
    assert!(
        matches!(event, NodeEvent::Machine { revision: 4, ref standing }
            if standing.access == MachineAccess::Revoked && standing.machine_id == "m1"),
        "{event:?}"
    );
}

#[tokio::test]
async fn a_machine_counts_once_and_only_on_the_node_that_serves_it() {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    let relay = &control.relay;
    let _directory = relay.register_control_channel("m1".into());
    let _guest = relay.register_control_channel("operator".into());
    assert!(relay.bind_control_alias("operator", "unenrolled".into()));
    let routes = list_routes_in(control.dir()).unwrap();
    let load = |node_id: &str| {
        let load = relay.node_loads(&routes).get(node_id).copied();
        load.map(|load| (load.machines, load.sessions))
    };
    assert_eq!(load("node-0"), Some((1, Some(0))), "m1 lives on node-1");
    assert_eq!(load("node-1"), None, "it has not been heard");

    control.admit(1).await;
    let _: HeartbeatAnswer = control.ok("heartbeat", json!({ "openSessions": 3 })).await;
    assert_eq!(load("node-1"), Some((1, Some(3))));
    let lost = json!([{ "machineId": "m1", "routeEpoch": 1, "channelGeneration": 1 }]);
    let _: HeartbeatAnswer = control.ok("heartbeat", json!({ "lost": lost })).await;
    assert_eq!(load("node-1"), Some((0, None)), "an older release");
}

#[tokio::test]
async fn a_missed_frame_is_a_gap_that_a_snapshot_closes() {
    let control = Control::start(DeploymentMode::SelfHost, PROMPT).await;
    let enrollment_id = control.admit(1).await.enrollment_id;
    let mut stream = control.stream().await;
    let mut cursor = FeedCursor::at(&control.snapshot(enrollment_id.as_deref()).await);

    control.assign("m1", "node-2");
    let missed = next_event(&mut stream).await;
    assert!(
        matches!(missed, NodeEvent::Machine { revision: 1, .. }),
        "{missed:?}"
    );
    set_node_state_in(control.dir(), "node-1", NodeState::Draining).unwrap();
    let event = next_event(&mut stream).await;
    assert_eq!(cursor.step(&event), FeedStep::Gap);

    let snapshot = control.snapshot(enrollment_id.as_deref()).await;
    assert_eq!(
        (snapshot.revision, snapshot.state),
        (2, NodeState::Draining)
    );
    assert_eq!(
        snapshot.machines[0].route.as_ref().unwrap().node_id,
        "node-2"
    );
    let mut cursor = FeedCursor::at(&snapshot);
    assert_eq!(cursor.step(&event), FeedStep::Covered);
}

#[tokio::test]
async fn the_sweep_tells_a_node_about_a_stopped_owner_at_once() {
    let control = Control::start(DeploymentMode::Commercial, QUIET).await;
    let enrollment_id = control.admit(1).await.enrollment_id;
    let mut stream = control.stream().await;
    let snapshot = control.snapshot(enrollment_id.as_deref()).await;
    assert!(matches!(
        snapshot.machines[0].access,
        MachineAccess::Allowed { .. }
    ));

    control.start_grace(GRACE_SECS + 30);
    // No machine is connected to control itself, so only the node-held one can be found.
    let sweep = control
        .relay
        .sweep_suspended_owners(now_secs())
        .await
        .unwrap();
    assert_eq!((sweep.stopped_owners, sweep.closed_controls), (1, 0));
    let event = next_event(&mut stream).await;
    let NodeEvent::Machine {
        revision: 1,
        standing,
    } = event
    else {
        panic!("expected the suspension, got {event:?}");
    };
    let MachineAccess::Suspended(refusal) = standing.access else {
        panic!("expected a suspended machine, got {:?}", standing.access);
    };
    assert_eq!(refusal, control.refusal("authorize", machine("m1")).await);

    control.upgrade();
    let snapshot = control.snapshot(enrollment_id.as_deref()).await;
    assert!(matches!(
        snapshot.machines[0].access,
        MachineAccess::Allowed { .. }
    ));
}

#[tokio::test]
async fn a_suspension_reported_during_a_snapshot_is_still_compared() {
    let control = Control::start(DeploymentMode::Commercial, QUIET).await;
    let enrollment_id = control.admit(1).await.enrollment_id;
    let api = NodeApi {
        relay: control.relay.clone(),
        gateway: control.gateway.clone(),
        data_dir: control.dir().to_path_buf(),
        timing: QUIET,
    };
    let node = NodeIdentity {
        node_id: "node-1".into(),
        token: control.token.clone(),
    };
    let request = SnapshotRequest {
        machines: vec![HeldMachine {
            machine_id: "m1".into(),
            enrollment_id,
            route_epoch: control.epoch,
            channel_generation: Some(1),
        }],
        sessions: Vec::new(),
        settled: None,
    };
    let body = Bytes::from(serde_json::to_vec(&request).unwrap());
    let mut taken = Box::pin(snapshot(State(api.clone()), Extension(node.clone()), body));
    // The snapshot now waits for the store.
    assert!(futures_util::poll!(taken.as_mut()).is_pending());
    let stopped = HashSet::from(["m1".to_string()]);
    control.relay.nodes().announce_suspension(&stopped);
    assert!(taken.await.is_ok());

    let access = || {
        let link = api.link(&node);
        let view = link.view.lock();
        view.machines["m1"].standing.access.clone()
    };
    assert!(matches!(access(), MachineAccess::Allowed { .. }));
    control.start_grace(GRACE_SECS + 30);
    assert!(api.refresh(&node).await.is_ok());
    assert!(matches!(access(), MachineAccess::Suspended(_)));
}

#[tokio::test]
async fn a_session_granted_between_snapshots_is_still_revoked() {
    let control = Control::start(DeploymentMode::SelfHost, PROMPT).await;
    let mut stream = control.stream().await;
    let _: AuthorizeAnswer = control.ok("authorize", caller("session-1", "m1")).await;
    // This list was made before the grant arrived.
    let _: SnapshotAnswer = control.ok("snapshot", json!({ "machines": [] })).await;
    control.sign_out("session-1");
    let session = token_hash("session-1");
    assert_eq!(
        next_event(&mut stream).await,
        NodeEvent::SessionRevoked {
            revision: 1,
            session
        }
    );
}

#[tokio::test]
async fn a_stream_ends_when_its_token_is_revoked_or_a_newer_one_opens() {
    let control = Control::start(DeploymentMode::SelfHost, PROMPT).await;
    let mut first = control.stream().await;
    let mut second = control.stream().await;
    assert_eq!(close_reason(&mut first).await, NODE_RESYNC_REQUIRED);
    revoke_node_in(control.dir(), "node-1").unwrap();
    assert_eq!(close_reason(&mut second).await, NODE_UNAUTHORIZED);
}

#[tokio::test]
async fn an_open_stream_says_it_is_alive_until_the_node_goes_silent() {
    let timing = StreamTiming {
        alive: Duration::from_millis(20),
        idle: Duration::from_millis(500),
        ..QUIET
    };
    let control = Control::start(DeploymentMode::SelfHost, timing).await;
    let mut stream = control.stream().await;
    stream
        .send(ClientMessage::Ping(Vec::new().into()))
        .await
        .unwrap();
    loop {
        match next_message(&mut stream).await {
            ClientMessage::Text(text) => {
                let event: NodeEvent = serde_json::from_str(&text).unwrap();
                assert_eq!(event, NodeEvent::Alive { revision: 0 });
                break;
            }
            ClientMessage::Pong(_) => {}
            other => panic!("expected a sign of life, got {other:?}"),
        }
    }
    assert_eq!(close_reason(&mut stream).await, NODE_STREAM_IDLE);
}

#[test]
fn a_stream_too_far_behind_is_dropped() {
    let hub = NodeHub::new();
    let link = hub.link("node-1");
    let mut view = link.view.lock();
    let (stream, mut frames) = mpsc::channel(2);
    view.stream = Some(stream);
    let state = NodeState::Draining;
    for _ in 0..3 {
        view.tell(|revision| NodeEvent::NodeState { revision, state });
    }
    assert!(view.stream.is_none());
    assert_eq!(view.revision, 3, "the lost frame keeps its revision");
    assert_eq!(
        frames.try_recv().unwrap(),
        NodeEvent::NodeState { revision: 1, state }
    );
    assert_eq!(
        frames.try_recv().unwrap(),
        NodeEvent::NodeState { revision: 2, state }
    );
    assert_eq!(
        frames.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected),
        "the stream's task sees the end and asks for a resync"
    );
}

#[tokio::test]
async fn the_relay_serves_the_node_api_without_cors() {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    let router = crate::remote::relay_server::relay_router_with_account(
        control.relay.clone(),
        None,
        Some(control.account.clone()),
    );
    let (base, server) = serve(router).await;
    let cors = "access-control-allow-origin";
    let response = control
        .client
        .post(format!("{base}/internal/node/v1/admit"))
        .header(NODE_ID_HEADER, "node-1")
        .header(NODE_CONTRACT_HEADER, "1")
        .bearer_auth(&control.token)
        .json(&control.admit_body(1))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert!(!response.headers().contains_key(cors));
    let answer: NodeAnswer<AdmitAnswer> = response.json().await.unwrap();
    assert!(matches!(answer, NodeAnswer::Ok(_)));
    assert!(control.relay.nodes().admitted("m1").is_some());
    let health = control
        .client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .unwrap();
    assert!(
        health.headers().contains_key(cors),
        "the relay's own routes keep it"
    );
    server.abort();
}
