use std::sync::Arc;

use super::super::control::tests::{caller, key, serve, Control, PROMPT, QUIET, WAIT};
use super::super::control::{router, StreamTiming};
use super::super::recovery::Recovery;
use super::*;
use crate::relay_server::{relay_node_router, relay_router_with_account, IncomingSessionNotice};
use axum::response::IntoResponse as _;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_account::billing::entitlement::GRACE_SECS;
use ferryx_account::relay_routes::{
    drain_node_in, get_route_in, list_nodes_in, list_routes_in, revoke_node_in, NodeLoad,
    DRAIN_REPORT_AFTER_SECS,
};
use ferryx_account::store::SessionRecord;
use ferryx_foundation::util::now_secs;
use ferryx_remote_core::auth::{sign_control_challenge, MachineIdentity};
use ferryx_remote_core::origin::DeploymentMode;
use ferryx_remote_core::relay_protocol::{
    ControlAuth, ControlAuthResponse, ControlChallenge, ROUTE_EPOCH_HEADER,
};
use serde_json::{json, Value};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// An account session of `u1`, in the shape of a real one.
const LOGIN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// How control looks from the node.
#[derive(Clone, Copy, PartialEq)]
enum Line {
    Up,
    /// Requests get no answer; the open event stream goes on.
    OnlyStream,
    Down,
    /// Another contract version answers.
    Version2,
    /// Requests whose path starts like this are taken and never answered.
    Hangs(&'static str),
    /// Control admits a daemon, but the node hears of it only once the line is up again.
    HoldsAdmission,
}

/// The way to control's node API, which a test can cut. Counts what the node asked.
#[derive(Clone)]
struct Way {
    line: Arc<Mutex<Line>>,
    asked: Arc<Mutex<HashMap<String, usize>>>,
}

impl Way {
    fn set(&self, line: Line) {
        *self.line.lock() = line;
    }

    fn asked(&self, path: &str) -> usize {
        self.asked.lock().get(path).copied().unwrap_or_default()
    }
}

struct Node {
    control: Control,
    way: Way,
    gateway: Arc<RemoteAccountGateway>,
    relay: RelayState,
    base: String,
    servers: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Node {
    fn drop(&mut self) {
        for server in &self.servers {
            server.abort();
        }
    }
}

fn gateway(control_origin: &str, token: &str) -> Arc<RemoteAccountGateway> {
    let settings = NodeSettings {
        control_origin: control_origin.into(),
        node_id: "node-1".into(),
        token: token.into(),
        audience: "node-1.relay.test".into(),
    };
    Arc::new(RemoteAccountGateway::new(settings).unwrap())
}

/// Lets time pass without waiting for it. The clock runs again afterwards, for the real sockets.
async fn pass(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
}

/// Lets `seconds` pass for a daemon that keeps its channel open, as real ones do with pings.
async fn pass_with(daemon: &mut Socket, seconds: u64) {
    for step in (0..seconds).step_by(30) {
        pass(Duration::from_secs(30.min(seconds - step))).await;
        alive(daemon).await;
    }
}

impl Node {
    async fn start(mode: DeploymentMode, timing: StreamTiming) -> Self {
        let control = Control::start(mode, timing).await;
        let token = control.token.clone();
        Self::with_token(control, timing, &token).await
    }

    async fn with_token(control: Control, timing: StreamTiming, token: &str) -> Self {
        control
            .account
            .mutate(|store| {
                let session = SessionRecord {
                    user_id: "u1".into(),
                    expires_at: now_secs() + 86_400,
                };
                store.sessions.insert(token_hash(LOGIN), session);
                Ok(())
            })
            .unwrap();
        let way = Way {
            line: Arc::new(Mutex::new(Line::Up)),
            asked: Arc::default(),
        };
        let front = way.clone();
        let api = router(
            control.relay.clone(),
            control.gateway.clone(),
            control.dir().to_path_buf(),
            timing,
        )
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let front = front.clone();
                async move {
                    let path = request.uri().path().rsplit('/').next().unwrap().to_string();
                    *front.asked.lock().entry(path.clone()).or_default() += 1;
                    let line = *front.line.lock();
                    match line {
                        Line::HoldsAdmission if path == "admit" => {
                            let answer = next.run(request).await;
                            *front.asked.lock().entry("held".into()).or_default() += 1;
                            until(|| matches!(*front.line.lock(), Line::Up)).await;
                            answer
                        }
                        Line::Hangs(start) if path.starts_with(start) => {
                            std::future::pending().await
                        }
                        Line::Up | Line::Hangs(_) | Line::HoldsAdmission => next.run(request).await,
                        Line::OnlyStream | Line::Down => StatusCode::BAD_GATEWAY.into_response(),
                        Line::Version2 => (
                            StatusCode::CONFLICT,
                            [(NODE_CONTRACT_HEADER, "2")],
                            r#"{"code":"NODE_CONTRACT_UNSUPPORTED","message":"no"}"#,
                        )
                            .into_response(),
                    }
                }
            },
        ));
        let (origin, api_server) = serve(api).await;
        let gateway = gateway(&origin, token);
        let relay = RelayState::new_data_node("node-1.relay.test");
        let (base, server) = serve(relay_node_router(relay.clone(), gateway.clone())).await;
        Self {
            control,
            way,
            gateway,
            relay,
            base,
            servers: vec![api_server, server],
        }
    }

    /// Follows control in the background, and returns once the stream is open and a snapshot was
    /// taken.
    async fn follow(&mut self) {
        let (gateway, relay) = (self.gateway.clone(), self.relay.clone());
        self.servers.push(tokio::spawn(async move {
            let reason = gateway.run(relay).await;
            panic!("the node gave up: {reason}");
        }));
        let gateway = self.gateway.clone();
        until(move || gateway.memory.lock().stream_open).await;
        let way = self.way.clone();
        until(move || way.asked("snapshot") > 0).await;
    }

    async fn dial(&self, epoch: Option<&str>) -> Result<Socket, u16> {
        let url = format!("{}/tunnel/control", self.base.replacen("http", "ws", 1));
        let mut request = url.into_client_request().unwrap();
        if let Some(epoch) = epoch {
            let epoch = HeaderValue::from_str(epoch).unwrap();
            request.headers_mut().insert(ROUTE_EPOCH_HEADER, epoch);
        }
        match tokio_tungstenite::connect_async(request).await {
            Ok((socket, _)) => Ok(socket),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                Err(response.status().as_u16())
            }
            Err(other) => panic!("the node is not there: {other}"),
        }
    }

    /// Takes m1's channel away and tells control, as the heartbeat does.
    async fn lose(&self, daemon: Socket) {
        until(|| self.relay.has_control_channel("m1")).await;
        assert!(self.gateway.lost_channels(&self.relay).is_empty());
        drop(daemon);
        until(|| !self.relay.has_control_channel("m1")).await;
        let lost = self.gateway.lost_channels(&self.relay);
        assert_eq!(lost.len(), 1);
        self.gateway.heartbeat(lost, 0).await.unwrap();
    }

    /// Signs in as m1's daemon. The error is what the node told the daemon.
    async fn daemon_as(&self, seed: u8, epoch: u64) -> Result<Socket, String> {
        let mut socket = self.dial(Some(&epoch.to_string())).await.unwrap();
        let challenge: ControlChallenge = read(&mut socket).await;
        assert_eq!(challenge.audience.as_deref(), Some("node-1.relay.test"));
        assert!(
            challenge.capabilities.is_empty(),
            "leases stay with control"
        );
        let identity = MachineIdentity {
            machine_id: "m1".into(),
            display_name: "m1".into(),
            public_key: key(seed),
            private_key: STANDARD.encode([seed; 32]),
        };
        let signature = sign_control_challenge(
            &identity,
            "node-1.relay.test",
            &challenge.nonce,
            challenge.timestamp,
        );
        let auth = ControlAuth {
            enrollment_token: None,
            machine_id: identity.machine_id,
            display_name: identity.display_name,
            public_key: identity.public_key,
            signature: signature.unwrap(),
            timestamp: challenge.timestamp,
            device_key: None,
        };
        let auth = serde_json::to_string(&auth).unwrap();
        socket.send(Message::Text(auth.into())).await.unwrap();
        let response: ControlAuthResponse = read(&mut socket).await;
        match response.success {
            true => {
                // Answered by the registered control loop.
                alive(&mut socket).await;
                Ok(socket)
            }
            false => Err(response.error.unwrap()),
        }
    }

    async fn daemon(&self) -> Result<Socket, String> {
        self.daemon_as(1, self.control.epoch).await
    }

    async fn attach(&self, bearer: &str) -> (u16, Value) {
        let response = reqwest::Client::new()
            .post(format!("{}/api/v1/attach/session", self.base))
            .bearer_auth(bearer)
            .json(&json!({ "machineId": "m1" }))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap())
    }

    /// Opens a session of m1 as the account session [`LOGIN`]: the client's and the daemon's end.
    async fn session(&self, daemon: &mut Socket) -> (Socket, Socket) {
        let (status, body) = self.attach(LOGIN).await;
        assert_eq!(status, 200, "{body}");
        let id = body["sessionId"].as_str().unwrap();
        let notice: IncomingSessionNotice = read(daemon).await;
        assert_eq!(notice.session_id, id);
        let ws = self.base.replacen("http", "ws", 1);
        let mut client = tokio_tungstenite::connect_async(format!("{ws}/tunnel/opaque/{id}"))
            .await
            .unwrap()
            .0;
        let mut data = tokio_tungstenite::connect_async(format!("{ws}/tunnel/data/{id}"))
            .await
            .unwrap()
            .0;
        exchange(&mut client, &mut data).await;
        (client, data)
    }

    /// A paired device asks for a session. m1's daemon confirms the device token, as always.
    async fn attach_device(&self, daemon: &mut Socket, token: &str) -> (u16, Value) {
        let asked = reqwest::Client::new()
            .post(format!("{}/api/v1/attach/session?e2e=1", self.base))
            .bearer_auth(token)
            .json(&json!({ "machineId": "m1" }))
            .send();
        let confirmed = async {
            let notice: IncomingSessionNotice = read(daemon).await;
            let ws = self.base.replacen("http", "ws", 1);
            let url = format!("{ws}/tunnel/data/{}", notice.session_id);
            let mut data = tokio_tungstenite::connect_async(url).await.unwrap().0;
            let request = next(&mut data).await.into_data();
            let request = String::from_utf8_lossy(&request);
            assert!(request.starts_with("GET /api/v1/devices "), "{request}");
            assert!(request.contains(token), "{request}");
            let answer = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]";
            let answer = Message::Binary(answer.as_bytes().to_vec().into());
            data.send(answer).await.unwrap();
            data
        };
        let (response, _data) = tokio::join!(asked, confirmed);
        let response = response.unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap())
    }

    /// What the gateway says once a machine confirmed a paired device's token.
    async fn paired_device(&self) -> Result<(), AccountGatewayError> {
        let caller = self
            .gateway
            .authorize_caller_for_machine(AuthorizeCallerRequest {
                bearer: Some("a-device-token".into()),
                machine_id: "m1".into(),
            })
            .await?;
        assert!(matches!(caller, CallerAuthorization::NotASession(ref r) if r.status == 401));
        self.gateway
            .check_machine_entitlement(MachineEntitlementRequest {
                machine_id: "m1".into(),
                account_enrolled: true,
            })
            .await
    }

    async fn login(&self) -> Result<CallerAuthorization, AccountGatewayError> {
        self.gateway
            .authorize_caller_for_machine(AuthorizeCallerRequest {
                bearer: Some(LOGIN.into()),
                machine_id: "m1".into(),
            })
            .await
    }
}

/// Waits for a state that a task of this process reaches. Yields to it; no time is assumed.
async fn until(reached: impl Fn() -> bool) {
    timeout(WAIT, async {
        while !reached() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the state must be reached");
}

async fn next(socket: &mut Socket) -> Message {
    timeout(WAIT, socket.next())
        .await
        .expect("a frame must come")
        .expect("the socket must be open")
        .unwrap()
}

async fn read<T: DeserializeOwned>(socket: &mut Socket) -> T {
    loop {
        match next(socket).await {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("expected a text frame, got {other:?}"),
        }
    }
}

async fn alive(socket: &mut Socket) {
    socket
        .send(Message::Ping(b"alive".to_vec().into()))
        .await
        .unwrap();
    loop {
        match next(socket).await {
            Message::Pong(payload) if payload.as_ref() == b"alive" => return,
            Message::Close(frame) => panic!("closed: {frame:?}"),
            _ => {}
        }
    }
}

async fn exchange(from: &mut Socket, to: &mut Socket) {
    from.send(Message::Binary(b"frame".to_vec().into()))
        .await
        .unwrap();
    loop {
        match next(to).await {
            Message::Binary(frame) => {
                assert_eq!(frame.as_ref(), b"frame");
                return;
            }
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("expected the frame, got {other:?}"),
        }
    }
}

async fn close_reason(socket: &mut Socket) -> String {
    loop {
        match next(socket).await {
            Message::Close(Some(frame)) => return frame.reason.to_string(),
            Message::Close(None) => panic!("closed without a reason"),
            _ => {}
        }
    }
}

fn unavailable<T: std::fmt::Debug>(result: Result<T, AccountGatewayError>) {
    assert!(
        matches!(result, Err(AccountGatewayError::Unavailable { ref code, .. })
            if code == ACCOUNT_UNAVAILABLE_CODE),
        "{result:?}"
    );
}

#[tokio::test]
async fn an_outage_is_bridged_for_ten_minutes_and_no_longer() {
    let node = Node::start(DeploymentMode::Commercial, QUIET).await;
    let mut daemon = node.daemon().await.unwrap();
    // An hour of normal service. The node renews its grants every 30 s.
    for _ in 0..120 {
        pass_with(&mut daemon, SNAPSHOT_INTERVAL.as_secs()).await;
        node.gateway.snapshot(&node.relay).await.unwrap();
    }
    let (mut client, mut data) = node.session(&mut daemon).await;
    assert!(matches!(
        node.login().await,
        Ok(CallerAuthorization::Session(_))
    ));
    assert_eq!(node.way.asked("admit"), 1);

    node.way.set(Line::Down);
    for _ in 0..18 {
        pass_with(&mut daemon, 30).await;
        exchange(&mut client, &mut data).await;
        exchange(&mut data, &mut client).await;
    }
    let (status, body) = node.attach_device(&mut daemon, "phone-9").await;
    assert_eq!(status, 200, "{body}");
    assert!(matches!(
        node.login().await,
        Ok(CallerAuthorization::Session(_))
    ));
    // An account token that is not cached never goes to the machine.
    let (status, body) = node.attach(&"a".repeat(64)).await;
    assert_eq!(
        (status, &body["code"]),
        (503, &json!("ACCOUNT_UNAVAILABLE"))
    );
    exchange(&mut client, &mut data).await;
    let mut daemon = node.daemon().await.expect("a readmission at 9 minutes");
    let (status, body) = node.attach(LOGIN).await;
    assert_eq!(status, 200, "{body}");

    for _ in 0..4 {
        pass_with(&mut daemon, 30).await;
        exchange(&mut client, &mut data).await;
        exchange(&mut data, &mut client).await;
    }
    for (status, body) in [
        node.attach_device(&mut daemon, "phone-11").await,
        node.attach(LOGIN).await,
    ] {
        assert_eq!(
            (status, &body["code"]),
            (503, &json!("ACCOUNT_UNAVAILABLE"))
        );
    }
    let refused = node.daemon().await.unwrap_err();
    assert!(refused.starts_with("ACCOUNT_UNAVAILABLE"), "{refused}");
    exchange(&mut client, &mut data).await;
    alive(&mut daemon).await;
}

#[tokio::test]
async fn a_control_that_never_answers_delays_no_known_caller() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let mut daemon = node.daemon().await.unwrap();
    node.login().await.unwrap();
    node.gateway.snapshot(&node.relay).await.unwrap();
    pass_with(&mut daemon, 61).await;
    drop(daemon);
    until(|| !node.relay.has_control_channel("m1")).await;
    node.way.set(Line::Hangs(""));

    // The daemon itself waits 5 s. This admission is the first to find that control is stuck.
    let started = Instant::now();
    node.daemon().await.expect("the cached admission");
    assert!(started.elapsed() < Duration::from_secs(4));

    // Long after that failure, a known caller still waits for nothing and asks nothing.
    let asked = || (node.way.asked("authorize"), node.way.asked("admit"));
    let before = asked();
    pass(RETRY_AFTER * 2).await;
    tokio::time::pause();
    let started = Instant::now();
    node.login().await.expect("the cached session");
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(
        asked(),
        before,
        "the heartbeat asks whether control is back"
    );
    // A device token is not cached. A desktop gives its whole dial 3 s.
    node.paired_device().await.expect("the cached entitlement");
    assert!(started.elapsed() < Duration::from_millis(2500));
    tokio::time::resume();
    pass(RETRY_AFTER * 2).await;
    node.daemon().await.expect("the cached admission");
    assert_eq!(asked().1, before.1);
}

#[tokio::test]
async fn nobody_waits_for_the_last_seen_time_of_a_machine() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    node.way.set(Line::Hangs("touch"));
    let mut daemon = node.daemon().await.expect("admitted meanwhile");
    until(|| node.way.asked("touch") == 1).await;
    // The channel's own touch comes after two minutes. Control answers everything else.
    pass_with(&mut daemon, 110).await;
    node.gateway.heartbeat(vec![], 0).await.unwrap();
    pass(Duration::from_secs(15)).await;
    until(|| node.way.asked("touch") == 2).await;
    timeout(REQUEST_TIMEOUT / 2, alive(&mut daemon))
        .await
        .expect("the channel goes on");
}

#[tokio::test]
async fn a_machine_that_lost_its_channel_keeps_its_answers_for_ten_minutes() {
    for minutes in [9, 11] {
        let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
        let daemon = node.daemon().await.unwrap();
        node.lose(daemon).await;
        for _ in 0..minutes {
            node.gateway.snapshot(&node.relay).await.unwrap();
            pass(Duration::from_secs(60)).await;
        }
        let nodes = node.control.relay.nodes();
        assert_eq!(nodes.admitted("m1"), None, "control does not send clients");
        assert_eq!(nodes.held_machines().is_empty(), minutes > 10);
        node.way.set(Line::Down);
        assert_eq!(node.daemon().await.is_ok(), minutes < 10, "{minutes}");
    }
}

#[tokio::test]
async fn a_machine_without_a_channel_is_still_watched() {
    for is_moved in [false, true] {
        let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
        let daemon = node.daemon().await.unwrap();
        node.lose(daemon).await;
        node.gateway.snapshot(&node.relay).await.unwrap();
        assert!(holds_grants(&node));
        if is_moved {
            node.control.assign("m1", "node-2");
        } else {
            node.control.unenroll("m1");
        }
        node.gateway.snapshot(&node.relay).await.unwrap();
        assert!(!holds_grants(&node));
        node.gateway.snapshot(&node.relay).await.unwrap();
        assert!(node.control.relay.nodes().held_machines().is_empty());
        node.way.set(Line::Down);
        assert!(node.daemon().await.is_err());
    }
}

#[tokio::test]
async fn control_keeps_a_daemon_it_admitted_while_the_node_made_its_list() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let known = || node.control.relay.nodes().admitted("m1").is_some();
    node.way.set(Line::HoldsAdmission);
    let crossed = async {
        until(|| node.way.asked("held") == 1).await;
        // The node has no answer for m1 yet, so its list does not name it.
        node.gateway.snapshot(&node.relay).await.unwrap();
        assert!(known(), "a client can come right after the admission");
        node.way.set(Line::Up);
    };
    let (daemon, ()) = tokio::join!(node.daemon(), crossed);
    let _daemon = daemon.unwrap();
    node.gateway.snapshot(&node.relay).await.unwrap();
    assert!(known());

    // The admission has ended, so now a list without m1 means that it is gone.
    node.gateway.memory.lock().machines.clear();
    node.gateway.snapshot(&node.relay).await.unwrap();
    assert!(!known());
}

#[tokio::test]
async fn an_admission_that_ends_late_does_not_replace_a_newer_one() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let _daemon = node.daemon().await.unwrap();
    let held = || node.gateway.memory.lock().machines["m1"].channel_generation;
    let newer = {
        let mut memory = node.gateway.memory.lock();
        let newer = memory.admissions + 5;
        let admitted = memory.machines.get_mut("m1").unwrap();
        admitted.channel_generation = Some(newer);
        newer
    };
    let admission = || {
        node.gateway
            .authorize_control_admission(ControlAdmissionRequest {
                machine_id: "m1".into(),
                public_key: key(1),
                route_epoch: Some(node.control.epoch),
            })
    };
    admission().await.unwrap();
    assert_eq!(held(), Some(newer));
    node.gateway.memory.lock().admissions = newer;
    admission().await.unwrap();
    assert_eq!(held(), Some(newer + 1));
    // A restarted node goes on above the generations of its former process.
    let restarted = gateway("http://127.0.0.1:1", "token");
    let first = restarted.memory.lock().admissions;
    assert!(first > 1_700_000_000_000, "{first}");
}

#[tokio::test]
async fn grants_are_reused_for_a_minute_and_never_past_their_end() {
    let node = Node::start(DeploymentMode::Commercial, QUIET).await;
    let mut daemon = node.daemon().await.unwrap();
    node.login().await.unwrap();
    node.paired_device().await.unwrap();
    let asked = node.way.asked("authorize");
    pass_with(&mut daemon, 59).await;
    node.login().await.unwrap();
    assert_eq!(node.way.asked("authorize"), asked, "fresh for 60 s");
    pass_with(&mut daemon, 2).await;
    node.login().await.unwrap();
    assert_eq!(node.way.asked("authorize"), asked + 1);

    // The owner's grace period ends in three minutes: that is earlier than any limit.
    node.control.start_grace(GRACE_SECS - 180);
    node.gateway.snapshot(&node.relay).await.unwrap();
    node.way.set(Line::Down);
    pass_with(&mut daemon, 120).await;
    node.paired_device().await.unwrap();
    pass_with(&mut daemon, 61).await;
    unavailable(node.paired_device().await);
    let refused = node.daemon().await.unwrap_err();
    assert!(refused.starts_with("ACCOUNT_UNAVAILABLE"), "{refused}");
}

#[tokio::test]
async fn a_stale_grant_does_not_count_while_the_stream_is_up() {
    let mut node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let _daemon = node.daemon().await.unwrap();
    node.follow().await;
    node.login().await.unwrap();
    node.way.set(Line::OnlyStream);
    let age = |by: Duration| {
        for grant in node.gateway.memory.lock().grants.values_mut() {
            grant.asked_at -= by;
        }
    };
    age(Duration::from_secs(55));
    node.login().await.expect("still fresh");
    age(Duration::from_secs(6));
    assert!(node.gateway.memory.lock().stream_open);
    unavailable(node.login().await);
    // The same grant counts once the stream is gone as well.
    node.gateway.memory.lock().stream_open = false;
    node.login().await.unwrap();
}

#[tokio::test]
async fn another_contract_version_is_no_outage_and_admits_nobody() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let mut daemon = node.daemon().await.unwrap();
    let (mut client, mut data) = node.session(&mut daemon).await;
    node.gateway.snapshot(&node.relay).await.unwrap();
    pass(Duration::from_secs(50)).await;
    alive(&mut daemon).await;
    pass(Duration::from_secs(15)).await;
    node.way.set(Line::Version2);
    unavailable(node.login().await);
    unavailable(node.paired_device().await);
    assert!(node.daemon().await.is_err());
    exchange(&mut client, &mut data).await;
}

#[tokio::test]
async fn a_wrong_or_revoked_token_admits_nobody_and_ends_nothing() {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    let node = Node::with_token(control, QUIET, "wrong").await;
    unavailable(node.login().await);
    unavailable(node.paired_device().await);
    let refused = node.daemon().await.unwrap_err();
    assert!(refused.starts_with("ACCOUNT_UNAVAILABLE"), "{refused}");
    drop(node);

    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let mut daemon = node.daemon().await.unwrap();
    let (mut client, mut data) = node.session(&mut daemon).await;
    node.gateway.snapshot(&node.relay).await.unwrap();
    revoke_node_in(node.control.dir(), "node-1").unwrap();
    pass(Duration::from_secs(50)).await;
    alive(&mut daemon).await;
    pass(Duration::from_secs(15)).await;
    unavailable(node.login().await);
    unavailable(node.paired_device().await);
    assert!(node.daemon().await.is_err());
    exchange(&mut client, &mut data).await;
}

#[tokio::test]
async fn a_restart_with_control_down_admits_nobody() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let _daemon = node.daemon().await.unwrap();
    node.login().await.unwrap();
    // The new process: nothing in memory, and nothing listens at control's address.
    let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", free.local_addr().unwrap());
    drop(free);
    let restarted = gateway(&origin, &node.control.token);
    let relay = RelayState::new_data_node("node-1.relay.test");
    let (base, server) = serve(relay_node_router(relay.clone(), restarted.clone())).await;
    let node = Node {
        control: Control::start(DeploymentMode::SelfHost, QUIET).await,
        way: node.way.clone(),
        gateway: restarted,
        relay,
        base,
        servers: vec![server],
    };
    unavailable(node.login().await);
    unavailable(node.paired_device().await);
    let refused = node.daemon().await.unwrap_err();
    assert!(refused.starts_with("ACCOUNT_UNAVAILABLE"), "{refused}");
    let (status, body) = node.attach(LOGIN).await;
    assert_eq!(
        (status, &body["code"]),
        (503, &json!("ACCOUNT_UNAVAILABLE"))
    );
    assert!(node.relay.machines_in_use().is_empty());
}

fn holds_grants(node: &Node) -> bool {
    !node.gateway.memory.lock().grants.is_empty()
}

#[tokio::test]
async fn a_removed_machine_loses_its_grants_and_connections() {
    // Once told by the event stream, once found only by a snapshot.
    for by_event in [true, false] {
        let timing = if by_event { PROMPT } else { QUIET };
        let mut node = Node::start(DeploymentMode::SelfHost, timing).await;
        let mut daemon = node.daemon().await.unwrap();
        let (mut client, _data) = node.session(&mut daemon).await;
        node.paired_device().await.unwrap();
        assert!(holds_grants(&node));
        if by_event {
            node.follow().await;
        }
        node.control.unenroll("m1");
        if !by_event {
            node.gateway.snapshot(&node.relay).await.unwrap();
        }
        assert_eq!(close_reason(&mut client).await, MACHINE_REVOKED_REASON);
        assert_eq!(close_reason(&mut daemon).await, MACHINE_REVOKED_REASON);
        assert!(!holds_grants(&node));
        node.way.set(Line::Down);
        node.gateway.memory.lock().stream_open = false;
        unavailable(node.paired_device().await);
        assert!(node.daemon().await.is_err());
    }
}

/// As its owner does it in the account. No comparison and no snapshot is due.
#[tokio::test]
async fn a_machine_revoked_in_the_account_ends_on_its_node_at_once_and_stays_out() {
    // Told by the event stream, or, without one, found when a paired device asks for the machine.
    for by_event in [true, false] {
        let mut node = Node::start(DeploymentMode::SelfHost, QUIET).await;
        let mut daemon = node.daemon().await.unwrap();
        let (mut client, _data) = node.session(&mut daemon).await;
        if by_event {
            node.follow().await;
        }
        node.control.revoke("m1").await;
        if !by_event {
            let (status, body) = node.attach_device(&mut daemon, "a-phone").await;
            assert_eq!(
                (status, &body["code"]),
                (403, &json!(MACHINE_REVOKED_REASON))
            );
        }
        assert_eq!(close_reason(&mut client).await, MACHINE_REVOKED_REASON);
        assert_eq!(close_reason(&mut daemon).await, MACHINE_REVOKED_REASON);
        assert!(!holds_grants(&node));
        assert_eq!(node.daemon().await.unwrap_err(), MACHINE_KEY_UNBOUND);
    }
}

#[tokio::test]
async fn a_channel_that_outran_its_revocation_ends_with_the_next_snapshot() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let mut daemon = node.daemon().await.unwrap();
    // The revocation came between control's admission and the registration of the channel.
    node.gateway.memory.lock().machines.remove("m1");
    node.gateway.snapshot(&node.relay).await.unwrap();
    assert_eq!(close_reason(&mut daemon).await, MACHINE_REVOKED_REASON);
}

#[tokio::test]
async fn a_signed_out_account_session_ends_what_it_opened() {
    for by_event in [true, false] {
        let timing = if by_event { PROMPT } else { QUIET };
        let mut node = Node::start(DeploymentMode::SelfHost, timing).await;
        let mut daemon = node.daemon().await.unwrap();
        let (mut client, _data) = node.session(&mut daemon).await;
        if by_event {
            node.follow().await;
        }
        node.control.sign_out(LOGIN);
        if !by_event {
            node.gateway.snapshot(&node.relay).await.unwrap();
        }
        assert_eq!(close_reason(&mut client).await, SESSION_REVOKED);
        alive(&mut daemon).await;
        node.way.set(Line::Down);
        node.gateway.memory.lock().stream_open = false;
        unavailable(node.login().await);
        node.paired_device()
            .await
            .expect("the machine itself is still allowed");
    }
}

#[tokio::test]
async fn a_stopped_owner_is_closed_with_the_suspension_reason() {
    let mut node = Node::start(DeploymentMode::Commercial, QUIET).await;
    let mut daemon = node.daemon().await.unwrap();
    let (mut client, _data) = node.session(&mut daemon).await;
    node.follow().await;
    node.control.start_grace(GRACE_SECS + 30);
    node.control
        .relay
        .sweep_suspended_owners(now_secs())
        .await
        .unwrap();
    assert_eq!(close_reason(&mut client).await, SUSPENSION_REASON);
    assert_eq!(close_reason(&mut daemon).await, SUSPENSION_REASON);
    assert_eq!(node.daemon().await.unwrap_err(), SUSPENSION_REASON);
    let refused = node.paired_device().await.unwrap_err();
    assert_eq!(refused.code(), SUSPENSION_REASON);

    node.control.upgrade();
    node.daemon().await.expect("paid again");
}

#[tokio::test]
async fn a_moved_machine_gets_the_new_home_and_keeps_its_sessions() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let mut daemon = node.daemon().await.unwrap();
    let (mut client, mut data) = node.session(&mut daemon).await;
    node.control.assign("m1", "node-2");
    node.gateway.snapshot(&node.relay).await.unwrap();
    // Control's own refusal reaches the caller as it is.
    let expected = node.control.refusal("authorize", caller(LOGIN, "m1")).await;
    let (status, body) = node.attach(LOGIN).await;
    assert_eq!((status, &body["code"]), (409, &json!(expected.code)));
    assert_eq!(body["details"], *expected.details.unwrap());
    // A bearer that control does not know hears only that the machine is not here.
    let (status, body) = node.attach("a-device-token").await;
    assert_eq!((status, &body["code"]), (409, &json!(HOME_RELAY_MOVED)));
    assert!(body.get("details").is_none(), "{body}");
    assert!(!body.to_string().contains("node-2"), "{body}");
    // In an outage the node says it itself, and cannot tell who asks.
    node.way.set(Line::Down);
    let (status, body) = node.attach(LOGIN).await;
    assert_eq!((status, &body["code"]), (409, &json!(HOME_RELAY_MOVED)));
    assert!(body.get("details").is_none(), "{body}");
    exchange(&mut client, &mut data).await;
    alive(&mut daemon).await;
}

#[tokio::test]
async fn an_overdue_drain_reports_the_open_session_and_leaves_it_alone() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let mut daemon = node.daemon().await.unwrap();
    let (mut client, mut data) = node.session(&mut daemon).await;
    let dir = node.control.dir();
    let ten_minutes_ago = now_secs() - DRAIN_REPORT_AFTER_SECS;
    drain_node_in(dir, "node-1", "node-2", ten_minutes_ago).unwrap();
    let mut recovery = Recovery::new(node.control.relay.clone(), dir.to_path_buf());
    for _ in 0..3 {
        let sessions = node.relay.open_sessions();
        node.gateway.heartbeat(vec![], sessions).await.unwrap();
        recovery.check().await;
    }
    let route = get_route_in(dir, "m1").unwrap().unwrap();
    assert_eq!(route.node_id, "node-2");
    assert_eq!(route.route_epoch, node.control.epoch + 1, "one move");
    let routes = list_routes_in(dir).unwrap();
    let loads = node.control.relay.node_loads(&routes);
    let remaining = NodeLoad {
        machines: 1,
        sessions: Some(1),
    };
    assert_eq!(loads["node-1"], remaining);

    // Until the node hears of the move, it answers this caller from its cache.
    node.gateway.snapshot(&node.relay).await.unwrap();
    let (status, body) = node.attach(LOGIN).await;
    assert_eq!((status, &body["code"]), (409, &json!(HOME_RELAY_MOVED)));
    exchange(&mut client, &mut data).await;
    alive(&mut daemon).await;
    drop((client, data));
    until(|| node.relay.open_sessions() == 0).await;
}

#[tokio::test]
async fn a_lost_channel_is_reported_to_control() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let daemon = node.daemon().await.unwrap();
    let nodes = node.control.relay.nodes();
    assert_eq!(
        nodes.admitted("m1"),
        Some(("node-1".into(), node.control.epoch))
    );
    assert!(node.gateway.lost_channels(&node.relay).is_empty());
    node.lose(daemon).await;
    assert_eq!(nodes.admitted("m1"), None);
    assert!(node.gateway.lost_channels(&node.relay).is_empty());
    let _daemon = node.daemon().await.unwrap();
    assert!(nodes.admitted("m1").is_some());
}

#[tokio::test]
async fn only_the_key_and_epoch_control_knows_are_admitted() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    for epoch in [
        None,
        Some(""),
        Some("0"),
        Some("-1"),
        Some("1.5"),
        Some("9007199254740992"),
    ] {
        assert_eq!(node.dial(epoch).await.err(), Some(400), "{epoch:?}");
    }
    assert_eq!(
        node.daemon_as(2, node.control.epoch).await.unwrap_err(),
        "MACHINE_ID_CLAIMED"
    );
    let old = node.control.epoch;
    node.control.assign("m1", "node-1");
    assert_eq!(
        node.daemon_as(1, old).await.unwrap_err(),
        "ROUTE_STALE_EPOCH"
    );
    node.daemon_as(1, old + 1).await.unwrap();
}

#[tokio::test]
async fn a_node_serves_exactly_its_routes() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let http = reqwest::Client::new();
    let get = async |base: &str, path: &str| {
        let response = http.get(format!("{base}{path}")).send().await.unwrap();
        response.status().as_u16()
    };
    let elsewhere = [
        "/",
        "/index.html",
        "/install.sh",
        "/install.ps1",
        "/download/version",
        "/download/ferryx-cli-linux-amd64",
        "/api/account/v1/me",
        "/api/account/v1/machines",
        "/api/account/v1/billing",
        "/api/account/v1/billing/checkout",
        "/api/v1/pair/exchange",
        "/api/v1/attach/grant",
        "/internal/node/v1/events",
        "/internal/node/v1/snapshot",
        "/internal/admin/v1/nodes",
        "/tunnel",
        "/tunnel/other",
    ];
    for path in elsewhere {
        assert_eq!(get(&node.base, path).await, 404, "GET {path}");
        let posted = http
            .post(format!("{}{path}", node.base))
            .send()
            .await
            .unwrap();
        assert_eq!(posted.status().as_u16(), 404, "POST {path}");
    }
    let health: Value = http
        .get(format!("{}/healthz", node.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health, json!({ "ok": true, "role": "node" }));
    for path in ["/api/v1/attach/session", "/tunnel/control"] {
        assert_ne!(get(&node.base, path).await, 404, "{path}");
    }
    for path in [
        "/host/m1",
        "/host/m1/api/v1/sessions",
        "/host/m1/api/v2/sessions",
    ] {
        assert_eq!(get(&node.base, path).await, 426, "{path}");
    }

    // The canonical relay still serves the installer.
    let account = Some(node.control.account.clone());
    let control = relay_router_with_account(node.control.relay.clone(), None, account);
    let (base, server) = serve(control).await;
    for path in ["/install.sh", "/install.ps1"] {
        assert_eq!(get(&base, path).await, 200, "{path}");
    }
    server.abort();
}

#[tokio::test]
async fn a_revision_gap_makes_the_node_take_a_snapshot() {
    // A scripted control: after the first snapshot it skips a revision.
    let asked = Arc::new(Notify::new());
    let (count, told) = (Arc::new(Mutex::new(0_usize)), asked.clone());
    let snapshots = count.clone();
    let contract = [(NODE_CONTRACT_HEADER, "1")];
    let script = axum::Router::new()
        .route(
            "/internal/node/v1/snapshot",
            axum::routing::post(move || async move {
                *snapshots.lock() += 1;
                told.notify_one();
                let answer = json!({ "result": "ok", "value": {
                    "feedId": "feed", "revision": 0, "state": "active",
                    "machines": [], "revokedSessions": [],
                } });
                (contract, axum::Json(answer))
            }),
        )
        .route(
            "/internal/node/v1/events",
            axum::routing::get(
                move |upgrade: axum::extract::ws::WebSocketUpgrade| async move {
                    let response = upgrade.on_upgrade(move |mut socket| async move {
                        let mut send = async |frame: Value| {
                            let frame = axum::extract::ws::Message::Text(frame.to_string().into());
                            socket.send(frame).await.unwrap();
                        };
                        send(json!({ "type": "hello", "feedId": "feed", "revision": 0 })).await;
                        asked.notified().await;
                        send(json!({ "type": "nodeState", "revision": 2, "state": "draining" }))
                            .await;
                        std::future::pending::<()>().await;
                    });
                    (contract, response)
                },
            ),
        );
    let (origin, server) = serve(script).await;
    let gateway = gateway(&origin, "token");
    let relay = RelayState::new_data_node("node-1.relay.test");
    let task = tokio::spawn(async move { gateway.follow_events(&relay).await });
    until(|| *count.lock() >= 2).await;
    task.abort();
    server.abort();
}

#[tokio::test]
async fn a_node_that_control_knows_under_another_host_stops() {
    let node = Node::start(DeploymentMode::SelfHost, QUIET).await;
    let settings = NodeSettings {
        audience: "elsewhere.relay.test".into(),
        ..node.gateway.settings.clone()
    };
    let gateway = RemoteAccountGateway::new(settings).unwrap();
    let reason = timeout(WAIT, gateway.run(node.relay.clone()))
        .await
        .unwrap();
    assert!(reason.contains("node-1.relay.test"), "{reason}");
    assert!(reason.contains("elsewhere.relay.test"), "{reason}");
    let nodes = list_nodes_in(node.control.dir()).unwrap();
    assert!(nodes
        .iter()
        .any(|n| n.node_id == "node-1" && n.last_heartbeat > 0));
}

#[test]
fn env_duration_secs_accepts_positive_overrides_and_falls_back_on_invalid_input() {
    let default = Duration::from_secs(60);
    assert_eq!(parse_positive_secs(None, default), default);
    assert_eq!(parse_positive_secs(Some(""), default), default);
    assert_eq!(parse_positive_secs(Some("0"), default), default);
    assert_eq!(parse_positive_secs(Some("abc"), default), default);
    assert_eq!(
        parse_positive_secs(Some(" 8 "), default),
        Duration::from_secs(8)
    );
}

#[test]
fn memory_grant_index_stays_consistent_across_standing_evict_and_retain() {
    let gw = gateway("http://127.0.0.1:1", "tok");
    let now = Instant::now();
    let route_for = |machine_id: &str, node_id: &str, epoch: u64| MachineRouteRecord {
        machine_id: machine_id.to_string(),
        node_id: node_id.to_string(),
        route_epoch: epoch,
        updated_at: 1,
        node_origin: Some(format!("https://{node_id}.relay.test")),
    };

    let mut memory = gw.memory.lock();
    for i in 0..200usize {
        let id = format!("m-{i:04}");
        memory.machines.insert(
            id.clone(),
            Admitted {
                enrollment_id: Some(format!("enr-{i}")),
                route_epoch: 1,
                channel_generation: Some((i + 1) as u64),
                admitted_at: now,
                registered: true,
                lost_at: None,
            },
        );
        memory.insert_grant(
            GrantKey::Machine(id.clone()),
            Grant::new(now, Some(60), None),
        );
        memory.insert_grant(
            GrantKey::Admission {
                machine_id: id.clone(),
                public_key: format!("pk-{i}"),
                route_epoch: 1,
            },
            Grant::new(now, Some(60), Some(format!("enr-{i}"))),
        );
        memory.insert_grant(
            GrantKey::Session {
                session: format!("sess-{i}"),
                machine_id: id,
            },
            Grant::new(now, Some(60), Some("u1".into())),
        );
    }
    memory.assert_grant_index_consistent();

    // 1. Renew standing on m-0000 with same epoch -> keeps admission + renews subject.
    let evictions_before = memory.evictions;
    gw.apply_standing(
        &mut memory,
        MachineStanding {
            machine_id: "m-0000".into(),
            enrollment_id: Some("enr-0-new".into()),
            access: MachineAccess::Allowed {
                ends_in_secs: Some(120),
            },
            route: Some(route_for("m-0000", "node-1", 1)),
        },
        Some(now),
    );
    assert_eq!(memory.evictions, evictions_before);
    assert_eq!(
        memory
            .grants
            .get(&GrantKey::Admission {
                machine_id: "m-0000".into(),
                public_key: "pk-0".into(),
                route_epoch: 1,
            })
            .and_then(|g| g.subject.as_deref()),
        Some("enr-0-new")
    );
    memory.assert_grant_index_consistent();

    // 2. Standing with a newer route_epoch evicts only the stale Admission grant for m-0001.
    gw.apply_standing(
        &mut memory,
        MachineStanding {
            machine_id: "m-0001".into(),
            enrollment_id: Some("enr-1".into()),
            access: MachineAccess::Allowed {
                ends_in_secs: Some(120),
            },
            route: Some(route_for("m-0001", "node-1", 2)),
        },
        Some(now),
    );
    assert!(memory.evictions > evictions_before);
    assert!(!memory.grants.contains_key(&GrantKey::Admission {
        machine_id: "m-0001".into(),
        public_key: "pk-1".into(),
        route_epoch: 1,
    }));
    assert!(memory
        .grants
        .contains_key(&GrantKey::Machine("m-0001".into())));
    assert!(memory.grants.contains_key(&GrantKey::Session {
        session: "sess-1".into(),
        machine_id: "m-0001".into(),
    }));
    memory.assert_grant_index_consistent();

    // 3. Suspended, revoked, and moved machines lose all their grants.
    gw.apply_standing(
        &mut memory,
        MachineStanding {
            machine_id: "m-0002".into(),
            enrollment_id: None,
            access: MachineAccess::Suspended(AccountRefusal::new(
                StatusCode::PAYMENT_REQUIRED,
                SUSPENSION_REASON,
                "suspended",
            )),
            route: Some(route_for("m-0002", "node-1", 1)),
        },
        Some(now),
    );
    gw.apply_standing(
        &mut memory,
        MachineStanding {
            machine_id: "m-0003".into(),
            enrollment_id: None,
            access: MachineAccess::Revoked,
            route: None,
        },
        Some(now),
    );
    gw.apply_standing(
        &mut memory,
        MachineStanding {
            machine_id: "m-0004".into(),
            enrollment_id: Some("enr-4".into()),
            access: MachineAccess::Allowed {
                ends_in_secs: Some(60),
            },
            route: Some(route_for("m-0004", "node-2", 5)),
        },
        Some(now),
    );
    for gone in ["m-0002", "m-0003", "m-0004"] {
        assert!(!memory.grants_by_machine.contains_key(gone));
    }
    memory.assert_grant_index_consistent();

    // 4. Session revocation, partial machine eviction, and retain keep the index exact.
    RemoteAccountGateway::end_session(&mut memory, "sess-5".into());
    assert!(!memory.grants.contains_key(&GrantKey::Session {
        session: "sess-5".into(),
        machine_id: "m-0005".into(),
    }));
    memory.assert_grant_index_consistent();

    for i in 150..200usize {
        memory.evict_machine(&format!("m-{i:04}"));
    }
    memory.assert_grant_index_consistent();

    memory.retain_grants(|key, _| !matches!(key, GrantKey::Session { .. }));
    memory.assert_grant_index_consistent();
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_node_snapshot_apply_standing_and_evict_10k_machines() {
    const MACHINES: usize = 10_000;
    const GONE: usize = 500;
    let gw = gateway("http://127.0.0.1:1", "tok");
    let now = Instant::now();
    let mut standings = Vec::with_capacity(MACHINES);
    {
        let mut memory = gw.memory.lock();
        for i in 0..MACHINES {
            let id = format!("00000000-0000-4000-8000-{i:012}");
            memory.machines.insert(
                id.clone(),
                Admitted {
                    enrollment_id: Some("enr".into()),
                    route_epoch: 1,
                    channel_generation: Some((i + 1) as u64),
                    admitted_at: now,
                    registered: true,
                    lost_at: None,
                },
            );
            memory.insert_grant(
                GrantKey::Machine(id.clone()),
                Grant::new(now, Some(60), None),
            );
            memory.insert_grant(
                GrantKey::Admission {
                    machine_id: id.clone(),
                    public_key: "pk".into(),
                    route_epoch: 1,
                },
                Grant::new(now, Some(60), Some("enr".into())),
            );
            memory.insert_grant(
                GrantKey::Session {
                    session: format!("s-{i}"),
                    machine_id: id.clone(),
                },
                Grant::new(now, Some(60), Some("u1".into())),
            );
            standings.push(MachineStanding {
                machine_id: id.clone(),
                enrollment_id: Some("enr".into()),
                access: MachineAccess::Allowed {
                    ends_in_secs: Some(60),
                },
                route: Some(MachineRouteRecord {
                    machine_id: id,
                    node_id: "node-1".into(),
                    route_epoch: 1,
                    updated_at: 1,
                    node_origin: Some("https://node-1.relay.test".into()),
                }),
            });
        }
    }

    let start = Instant::now();
    {
        let mut memory = gw.memory.lock();
        for standing in standings {
            gw.apply_standing(&mut memory, standing, Some(now));
        }
        for i in 0..GONE {
            let id = format!("00000000-0000-4000-8000-{i:012}");
            memory.evict_machine(&id);
        }
        memory.assert_grant_index_consistent();
    }
    let elapsed = start.elapsed();
    println!(
        "10WH_BENCH node_snapshot_10k_30k machines={} grants={} gone={} elapsed_ms={:.3}",
        MACHINES,
        MACHINES * 3,
        GONE,
        elapsed.as_secs_f64() * 1000.0
    );
}
