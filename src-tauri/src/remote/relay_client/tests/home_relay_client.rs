//! The daemon follows its home relay. Both relays are scripted peers: the test decides when each
//! one answers, so every order below is an order of events. A node peer keeps the node side of the
//! contract: it takes no upgrade without a route epoch and names its own host as audience.

use super::home_relay_contract::{announcement, client, listener, route, Relay, RelaySocket, WAIT};
use super::*;
use futures_util::FutureExt as _;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::http::HeaderMap;

const NODE_AUDIENCE: &str = "127.0.0.1";

/// One WebSocket the daemon opened, before the peer said anything on it.
struct Upgrade {
    path: String,
    headers: HeaderMap,
    socket: RelaySocket,
}

impl Upgrade {
    async fn accept(listener: &TcpListener) -> Self {
        let (tcp, _) = tokio::time::timeout(WAIT, listener.accept())
            .await
            .expect("the daemon did not connect")
            .unwrap();
        Self::handshake(tcp).await
    }

    async fn handshake(tcp: TcpStream) -> Self {
        let (seen, request) = std::sync::mpsc::channel();
        let inspect = crate::remote::InspectHandshake(
            move |request: &tokio_tungstenite::tungstenite::handshake::server::Request| {
                seen.send((request.uri().path().to_owned(), request.headers().clone()))
                    .unwrap();
            },
        );
        let socket = tokio_tungstenite::accept_hdr_async(tcp, inspect)
            .await
            .unwrap();
        let (path, headers) = request.try_recv().unwrap();
        Self {
            path,
            headers,
            socket,
        }
    }

    /// A control upgrade to a node, checked against the contract. The peer has not challenged it.
    async fn node_control(listener: &TcpListener, route_epoch: u64) -> Self {
        Self::accept(listener)
            .await
            .assert_node_control(route_epoch)
    }

    fn assert_node_control(self, route_epoch: u64) -> Self {
        assert_eq!(self.path, "/tunnel/control");
        assert_eq!(
            self.headers[ROUTE_EPOCH_HEADER],
            route_epoch.to_string().as_str()
        );
        assert_eq!(
            self.headers[DAEMON_CAPABILITIES_HEADER], DAEMON_WS_BRIDGE_CAPABILITIES,
            "the home relay frames are not offered to a node"
        );
        self
    }

    /// Sends a challenge for `audience`. `None` means that the daemon hung up without an answer.
    async fn challenge(&mut self, audience: Option<&str>, capabilities: &[&str]) -> Option<Value> {
        let mut challenge = json!({
            "nonce": "nonce-1", "timestamp": 1, "capabilities": capabilities,
        });
        if let Some(audience) = audience {
            challenge["audience"] = json!(audience);
        }
        self.socket
            .send(Message::Text(challenge.to_string().into()))
            .await
            .unwrap();
        let answer = tokio::time::timeout(WAIT, self.socket.next())
            .await
            .unwrap();
        match answer {
            Some(Ok(Message::Text(text))) => Some(serde_json::from_str(&text).unwrap()),
            _ => None,
        }
    }

    /// Admits the machine after checking its credentials.
    async fn admit(mut self, capabilities: &[&str]) -> Relay {
        let auth = self
            .challenge(Some(NODE_AUDIENCE), capabilities)
            .await
            .expect("the daemon refused the node");
        let identity = test_identity();
        assert_eq!(auth["machineId"], "test-machine");
        assert!(crate::remote::auth::verify_control_challenge(
            &identity.public_key,
            "test-machine",
            NODE_AUDIENCE,
            "nonce-1",
            1,
            auth["signature"].as_str().unwrap(),
        ));
        for secret in ["enrollmentToken", "deviceKey"] {
            assert!(
                auth.get(secret).is_none_or(Value::is_null),
                "{secret} was sent to a node"
            );
        }
        let mut node = Relay {
            socket: self.socket,
            advertised: None,
        };
        node.send(&json!({ "success": true, "error": null })).await;
        // The daemon answers from its channel loop, so it has taken the admission.
        node.quiet_barrier().await;
        node
    }
}

async fn node(listener: &TcpListener, route_epoch: u64) -> Relay {
    Upgrade::node_control(listener, route_epoch)
        .await
        .admit(&[])
        .await
}

/// Takes a control upgrade and refuses it before the challenge, as a node does with `409`.
async fn refuse(listener: &TcpListener) {
    let (mut tcp, _) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("the daemon did not connect")
        .unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(tcp.read_u8().await.unwrap());
    }
    assert!(head.starts_with(b"GET /tunnel/control "));
    tcp.write_all(b"HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    tcp.shutdown().await.unwrap();
}

/// The directory channel of a running client, after the daemon reported `saved`.
async fn directory(listener: &TcpListener, saved: Option<&HomeRoute>) -> Relay {
    let mut directory = Relay::accept(listener, &[HOME_RELAY_CAPABILITY]).await;
    let mut report = json!({ "type": "homeRelayRouteV1" });
    if let Some(saved) = saved {
        report["route"] = serde_json::to_value(saved).unwrap();
    }
    assert_eq!(directory.next_json().await, report);
    directory
}

fn state(route_epoch: u64, state: &str) -> Value {
    json!({ "type": "homeRelayStateV1", "routeEpoch": route_epoch, "state": state })
}

fn run(client: &RelayClient) -> tokio::task::JoinSet<()> {
    let client = client.clone();
    let mut running = tokio::task::JoinSet::new();
    running.spawn(async move { client.run().await });
    running
}

/// A local gateway that sends back what it receives.
async fn echo_gateway() -> (String, tokio::task::JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let mut gateway = tokio::task::JoinSet::new();
    gateway.spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok((mut tcp, _)) = listener.accept().await {
            connections.spawn(async move {
                let (mut read, mut write) = tcp.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    (address, gateway)
}

/// A session a peer announced, over the data half the daemon opened at that very peer.
struct Session(RelaySocket);

impl Session {
    async fn open(control: &mut Relay, listener: &TcpListener, id: &str) -> Self {
        control.send(&json!({ "session_id": id })).await;
        let upgrade = Upgrade::accept(listener).await;
        assert_eq!(upgrade.path, format!("/tunnel/data/{id}"));
        let mut session = Self(upgrade.socket);
        session.assert_carries_traffic().await;
        session
    }

    async fn assert_carries_traffic(&mut self) {
        let mark = uuid::Uuid::new_v4().into_bytes().to_vec();
        self.0
            .send(Message::Binary(mark.clone().into()))
            .await
            .unwrap();
        let mut echoed = Vec::new();
        while echoed.len() < mark.len() {
            let frame = tokio::time::timeout(WAIT, self.0.next()).await.unwrap();
            if let Message::Binary(bytes) = frame.expect("the session ended").unwrap() {
                echoed.extend_from_slice(&bytes);
            }
        }
        assert_eq!(echoed, mark);
    }

    async fn end(mut self) {
        self.0.close(None).await.unwrap();
    }
}

/// Waits until the daemon closes `control`; any other frame on it is a failure.
async fn closed_by_daemon(mut control: Relay) {
    loop {
        match tokio::time::timeout(WAIT, control.socket.next())
            .await
            .unwrap()
        {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Close(_))) => return,
            other => panic!("expected a close frame, got {other:?}"),
        }
    }
}

fn assert_nobody_connects(listener: &TcpListener) {
    assert!(listener.accept().now_or_never().is_none());
}

#[tokio::test]
async fn a_move_admits_the_new_home_before_the_old_one_stops() {
    let (gateway, _gateway) = echo_gateway().await;
    let (canonical, origin) = listener().await;
    let (a, a_origin) = listener().await;
    let (b, b_origin) = listener().await;
    let client =
        RelayClient::with_identity(&origin, test_identity(), gateway).with_home_relay(None);
    let _running = run(&client);
    let mut directory = directory(&canonical, None).await;

    // Without a route the canonical relay serves everything.
    let mut on_directory = Session::open(&mut directory, &canonical, "c1").await;
    assert_eq!(
        client.control_health().relay_home_node,
        None,
        "health names no home without a route"
    );

    directory.send(&announcement("node-a", &a_origin, 1)).await;
    let mut on_a = node(&a, 1).await;
    assert_eq!(directory.next_json().await, state(1, "home"));
    let mut first = Session::open(&mut on_a, &a, "a1").await;

    // B holds its answer back. Until it admits the machine, A takes new sessions.
    directory.send(&announcement("node-b", &b_origin, 2)).await;
    let pending = Upgrade::node_control(&b, 2).await;
    let mut second = Session::open(&mut on_a, &a, "a2").await;
    let health = serde_json::to_value(client.control_health()).unwrap();
    assert_eq!(health["relayHomeNode"], "node-b");
    assert_eq!(health["relayRouteEpoch"], 2);
    assert_eq!(health.get("relayHomeState"), None);
    directory.quiet_barrier().await;

    let mut on_b = pending.admit(&[]).await;
    assert_eq!(directory.next_json().await, state(2, "home"));
    let health = serde_json::to_value(client.control_health()).unwrap();
    assert_eq!(health["relayHomeState"], "home");
    let mut third = Session::open(&mut on_b, &b, "b1").await;

    // The sessions of A go on there, next to those of B, and A still opens one it had announced.
    let mut late = Session::open(&mut on_a, &a, "a3").await;
    for session in [
        &mut first,
        &mut second,
        &mut late,
        &mut third,
        &mut on_directory,
    ] {
        session.assert_carries_traffic().await;
    }
    first.end().await;
    late.end().await;
    second.assert_carries_traffic().await;
    on_a.quiet_barrier().await;

    // A is closed only once its last session ended.
    second.end().await;
    closed_by_daemon(on_a).await;
    third.assert_carries_traffic().await;
    on_directory.assert_carries_traffic().await;
    directory.quiet_barrier().await;
    for peer in [&canonical, &a, &b] {
        assert_nobody_connects(peer);
    }
}

#[tokio::test]
async fn an_idle_old_home_stays_until_the_new_one_admits() {
    let (canonical, origin) = listener().await;
    let (a, a_origin) = listener().await;
    let (b, b_origin) = listener().await;
    let client = client(&origin).with_home_relay(None);
    let _running = run(&client);
    let mut directory = directory(&canonical, None).await;
    directory.send(&announcement("node-a", &a_origin, 1)).await;
    let mut on_a = node(&a, 1).await;
    assert_eq!(directory.next_json().await, state(1, "home"));

    directory.send(&announcement("node-b", &b_origin, 2)).await;
    let pending = Upgrade::node_control(&b, 2).await;
    on_a.quiet_barrier().await;
    let _on_b = pending.admit(&[]).await;
    closed_by_daemon(on_a).await;
}

#[tokio::test]
async fn control_traffic_never_goes_to_a_node() {
    use crate::remote::protocol::{SupervisorLeaseQuery, SupervisorTokenClaim};
    let log = home_relay_contract::Log::default();
    let _guard = log.capture();
    let (canonical, origin) = listener().await;
    let (a, a_origin) = listener().await;
    let client = client(&origin).with_home_relay(None);
    let _running = run(&client);
    let offered = [
        HOME_RELAY_CAPABILITY,
        SUPERVISOR_LEASE_CAPABILITY,
        SUPERVISOR_LEASE_V2_CAPABILITY,
    ];
    let mut directory = Relay::accept(&canonical, &offered).await;
    assert_eq!(directory.next_json().await["type"], "homeRelayRouteV1");
    directory.send(&announcement("node-a", &a_origin, 1)).await;
    // This node claims to lease supervisors. The daemon does not listen.
    let mut on_a = Upgrade::node_control(&a, 1).await.admit(&offered).await;
    assert_eq!(directory.next_json().await, state(1, "home"));

    let lease = SupervisorLeaseRequest::SupervisorLeaseQuery(SupervisorLeaseQuery {
        request_id: "lease-1".into(),
        supervisor_id: None,
        no_holder_reported: false,
    });
    let claim = SupervisorBotRequest::SupervisorTokenClaim(SupervisorTokenClaim {
        request_id: "claim-1".into(),
        supervisor_id: "bot-1".into(),
        fingerprints: Vec::new(),
        replace: false,
        release_before_revision: None,
    });
    let pairing = client.pairing_coordinator();
    let mut requests = tokio::task::JoinSet::new();
    {
        let (client, lease) = (client.clone(), lease.clone());
        requests.spawn(async move {
            let _ = client.supervisor_lease_request(lease, WAIT).await;
        });
    }
    assert_eq!(directory.next_json().await["type"], "SupervisorLeaseQuery");
    {
        let client = client.clone();
        requests.spawn(async move {
            let _ = client.supervisor_bot_request(claim, WAIT).await;
        });
    }
    assert_eq!(directory.next_json().await["type"], "SupervisorTokenClaim");
    {
        let client = client.clone();
        requests.spawn(async move {
            let _ = client.allocate_opaque_session().await;
        });
    }
    assert_eq!(directory.next_json().await["type"], "AllocateSession");
    requests.spawn(async move {
        let _ = pairing.generate_pairing(WAIT).await;
    });
    let registration = directory.next_json().await;
    let pin = registration["pin"].as_str().unwrap();

    // The node gets none of it, and what only the canonical relay may send means nothing here.
    on_a.quiet_barrier().await;
    log.take();
    let pairing = client.pairing_coordinator();
    let before = pairing.state();
    let claimed = json!({ "pin": pin, "machineId": "test-machine", "claimedAt": 1 });
    let acknowledged = json!({ "pin": pin, "machineId": "test-machine", "status": "ready",
        "generation": registration["generation"] });
    let answered = json!({ "type": "SupervisorLeaseAck", "requestId": "lease-1" });
    let foreign = [
        claimed,
        acknowledged,
        answered,
        announcement("node-b", "http://127.0.0.1:9", 9),
    ];
    for frame in &foreign {
        on_a.send(frame).await;
    }
    on_a.quiet_barrier().await;
    assert_eq!(
        log.take()
            .matches("ignored a frame that a relay node does not send")
            .count(),
        foreign.len()
    );
    assert_eq!(pairing.state(), before);
    assert_eq!(client.control_health().relay_route_epoch, Some(1));

    // The node channel does not stand in for a directory channel that is gone.
    let mut capability = client.subscribe_lease_capability();
    assert_eq!(client.lease_capability(), Some(true));
    drop((directory, canonical));
    tokio::time::timeout(WAIT, capability.wait_for(Option::is_none))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        client.supervisor_lease_request(lease, WAIT).await,
        Err(LeaseCallError::NotConnected)
    );
    assert!(client.allocate_opaque_session().await.is_err());
    assert!(!client.control_channel_accepted());
    on_a.quiet_barrier().await;
}

#[tokio::test]
async fn a_node_with_the_wrong_audience_gets_no_signature() {
    let (gateway, _gateway) = echo_gateway().await;
    let (canonical, origin) = listener().await;
    let (a, a_origin) = listener().await;
    let client =
        RelayClient::with_identity(&origin, test_identity(), gateway).with_home_relay(None);
    let _running = run(&client);
    let mut directory = directory(&canonical, None).await;
    let mut epoch = 0;
    // The last pair shows that the check, and nothing else, refused the others.
    for (first, second) in [
        (Some("relay.test"), None),
        (Some("localhost"), Some("127.0.0.1:1")),
        (
            Some(crate::remote::relay_server::LEGACY_CONTROL_AUDIENCE),
            Some(""),
        ),
    ] {
        epoch += 1;
        directory
            .send(&announcement("node-a", &a_origin, epoch))
            .await;
        for audience in [first, second] {
            let mut upgrade = Upgrade::node_control(&a, epoch).await;
            assert_eq!(upgrade.challenge(audience, &[]).await, None, "{audience:?}");
        }
        assert_eq!(directory.next_json().await, state(epoch, "fallback"));
        Session::open(&mut directory, &canonical, &format!("c{epoch}"))
            .await
            .end()
            .await;
    }
    epoch += 1;
    directory
        .send(&announcement("node-a", &a_origin, epoch))
        .await;
    let _on_a = node(&a, epoch).await;
    assert_eq!(directory.next_json().await, state(epoch, "home"));
}

#[tokio::test]
async fn two_failed_attempts_make_the_canonical_relay_serve() {
    let (gateway, _gateway) = echo_gateway().await;
    let (canonical, origin) = listener().await;
    let (a, a_origin) = listener().await;
    let (b, b_origin) = listener().await;
    let client =
        RelayClient::with_identity(&origin, test_identity(), gateway).with_home_relay(None);
    let _running = run(&client);
    let mut directory = directory(&canonical, None).await;

    // A new home that refuses twice.
    directory.send(&announcement("node-a", &a_origin, 1)).await;
    refuse(&a).await;
    directory.quiet_barrier().await;
    refuse(&a).await;
    assert_eq!(directory.next_json().await, state(1, "fallback"));
    assert_eq!(
        client.control_health().relay_home_state,
        Some(HomeRelayState::Fallback)
    );

    // A home that is lost is tried twice more. Its open session does not depend on it.
    directory.send(&announcement("node-b", &b_origin, 2)).await;
    let mut on_b = node(&b, 2).await;
    assert_eq!(directory.next_json().await, state(2, "home"));
    let mut session = Session::open(&mut on_b, &b, "b1").await;
    drop(on_b);
    refuse(&b).await;
    directory.quiet_barrier().await;
    refuse(&b).await;
    assert_eq!(directory.next_json().await, state(2, "fallback"));
    session.assert_carries_traffic().await;
    Session::open(&mut directory, &canonical, "c1").await;
    assert!(client.control_channel_accepted());
}

/// Holds the paused clock still while sockets are busy: tokio moves it on by itself only when no
/// blocking task runs. The clock then moves with `tokio::time::advance` alone.
struct FrozenClock {
    _release: std::sync::mpsc::Sender<()>,
}

impl FrozenClock {
    fn new() -> Self {
        let (release, released) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let _ = released.recv();
        });
        Self { _release: release }
    }
}

/// Moves the clock on by whole seconds until the daemon opens a control channel at `listener`, and
/// returns how many it took. The directory channel must stay up and silent all the time.
async fn seconds_until_connect(listener: &TcpListener, directory: &mut Relay) -> (u64, Upgrade) {
    for seconds in 0..1_000 {
        if let Some(accepted) = listener.accept().now_or_never() {
            return (seconds, Upgrade::handshake(accepted.unwrap().0).await);
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        directory.quiet_barrier().await;
    }
    panic!("the daemon did not come back");
}

/// The same until the daemon sends a frame on the directory channel.
async fn seconds_until_frame(directory: &mut Relay, node: &mut Relay) -> (u64, Value) {
    for seconds in 0..1_000 {
        let mark = uuid::Uuid::new_v4().into_bytes().to_vec();
        directory
            .socket
            .send(Message::Ping(mark.clone().into()))
            .await
            .unwrap();
        loop {
            match directory.socket.next().await.unwrap().unwrap() {
                Message::Text(text) => return (seconds, serde_json::from_str(&text).unwrap()),
                Message::Pong(payload) if payload.as_ref() == mark => break,
                _ => {}
            }
        }
        node.quiet_barrier().await;
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    panic!("the daemon reported nothing");
}

#[tokio::test(start_paused = true)]
async fn a_node_that_flaps_gets_no_reconnect_storm_and_no_sessions_back() {
    let _frozen = FrozenClock::new();
    let (canonical, origin) = listener().await;
    let (a, a_origin) = listener().await;
    let client = client(&origin).with_home_relay(None);
    let _running = run(&client);
    let mut directory = directory(&canonical, None).await;
    directory.send(&announcement("node-a", &a_origin, 1)).await;

    // The node admits the machine and drops it, again and again. The first loss and two more
    // attempts are quick; then the canonical relay serves.
    drop(node(&a, 1).await);
    assert_eq!(directory.next_json().await, state(1, "home"));
    for _ in 0..2 {
        let (seconds, upgrade) = seconds_until_connect(&a, &mut directory).await;
        assert!(seconds <= 3, "a quick retry took {seconds} s");
        drop(upgrade.assert_node_control(1).admit(&[]).await);
    }
    assert_eq!(directory.next_json().await, state(1, "fallback"));

    // From here on every admission is followed by another drop, and none is reported as home:
    // `seconds_until_connect` fails on any frame.
    let mut waits = Vec::new();
    for _ in 0..6 {
        let (seconds, upgrade) = seconds_until_connect(&a, &mut directory).await;
        waits.push(seconds);
        drop(upgrade.assert_node_control(1).admit(&[]).await);
    }
    println!("seconds between the attempts at a flapping node: {waits:?}");
    for (seconds, longest) in waits.into_iter().zip([60, 120, 240, 480, 600, 600]) {
        // One second is the resolution, and one more may pass before the daemon sees the drop.
        assert!(
            (longest / 2..=longest + 2).contains(&seconds),
            "waited {seconds} s, expected {} to {longest} s",
            longest / 2
        );
    }
    assert_eq!(client.control_health().relay_reconnect_count, 0);
    assert_eq!(
        client.control_health().relay_home_state,
        Some(HomeRelayState::Fallback)
    );
}

#[tokio::test(start_paused = true)]
async fn after_a_fallback_the_home_counts_again_once_it_held_for_30_seconds() {
    let _frozen = FrozenClock::new();
    let (canonical, origin) = listener().await;
    let (a, a_origin) = listener().await;
    let client = client(&origin).with_home_relay(None);
    let _running = run(&client);
    let mut directory = directory(&canonical, None).await;
    directory.send(&announcement("node-a", &a_origin, 1)).await;
    refuse(&a).await;
    let (_, upgrade) = seconds_until_connect(&a, &mut directory).await;
    drop(upgrade);
    assert_eq!(directory.next_json().await, state(1, "fallback"));

    let (_, upgrade) = seconds_until_connect(&a, &mut directory).await;
    let mut on_a = upgrade.assert_node_control(1).admit(&[]).await;
    let (seconds, frame) = seconds_until_frame(&mut directory, &mut on_a).await;
    assert_eq!(frame, state(1, "home"));
    assert!((30..=32).contains(&seconds), "reported after {seconds} s");

    // A home that held is tried twice again when it is lost.
    drop(on_a);
    for _ in 0..2 {
        let (seconds, upgrade) = seconds_until_connect(&a, &mut directory).await;
        assert!(seconds <= 3, "a quick retry took {seconds} s");
        drop(upgrade);
    }
    assert_eq!(directory.next_json().await, state(1, "fallback"));
}

/// Control does this when it holds a `node-0` row for a machine that reported no route.
#[tokio::test]
async fn a_first_route_to_node_0_opens_nothing_and_interrupts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, _gateway) = echo_gateway().await;
    let (canonical, origin) = listener().await;
    let client = RelayClient::with_identity(&origin, test_identity(), gateway)
        .with_home_route_dir(dir.path());
    let _running = run(&client);
    let mut directory = directory(&canonical, None).await;
    let mut open = Session::open(&mut directory, &canonical, "c1").await;
    directory.quiet_barrier().await;

    directory.send(&announcement("node-0", &origin, 9)).await;
    assert_eq!(directory.next_json().await, state(9, "home"));
    open.assert_carries_traffic().await;
    let mut newer = Session::open(&mut directory, &canonical, "c2").await;
    newer.assert_carries_traffic().await;
    open.assert_carries_traffic().await;
    directory.quiet_barrier().await;
    assert_nobody_connects(&canonical);
    let health = client.control_health();
    assert_eq!(health.relay_reconnect_count, 0);
    assert_eq!(health.relay_home_node.as_deref(), Some("node-0"));
    assert_eq!(health.relay_home_state, Some(HomeRelayState::Home));
}

#[tokio::test]
async fn back_on_node_0_the_directory_channel_is_the_only_one() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, _gateway) = echo_gateway().await;
    let (canonical, origin) = listener().await;
    let (a, a_origin) = listener().await;
    let client = RelayClient::with_identity(&origin, test_identity(), gateway)
        .with_home_route_dir(dir.path());
    let _running = run(&client);
    let mut directory = directory(&canonical, None).await;
    directory.send(&announcement("node-a", &a_origin, 1)).await;
    let mut on_a = node(&a, 1).await;
    assert_eq!(directory.next_json().await, state(1, "home"));
    let mut open = Session::open(&mut on_a, &a, "a1").await;

    directory
        .send(&announcement("node-0", "https://elsewhere.test", 2))
        .await;
    assert_eq!(directory.next_json().await, state(2, "home"));
    on_a.quiet_barrier().await;
    open.assert_carries_traffic().await;
    let mut on_directory = Session::open(&mut directory, &canonical, "c1").await;
    open.end().await;
    closed_by_daemon(on_a).await;

    on_directory.assert_carries_traffic().await;
    directory.quiet_barrier().await;
    for peer in [&canonical, &a] {
        assert_nobody_connects(peer);
    }
    let health = client.control_health();
    assert_eq!(health.relay_reconnect_count, 0);
    assert_eq!(health.relay_home_node.as_deref(), Some("node-0"));
    assert_eq!(health.relay_route_epoch, Some(2));
    assert_eq!(health.relay_home_state, Some(HomeRelayState::Home));
    assert_eq!(
        home_route_file::load(&dir.path().join(home_route_file::FILE_NAME), &origin),
        Some(route("node-0", &origin, 2))
    );
}

#[tokio::test]
async fn a_relay_failover_concerns_the_directory_channel_alone() {
    let (gateway, _gateway) = echo_gateway().await;
    let (canonical, origin) = listener().await;
    let (standby, standby_origin) = listener().await;
    let (a, a_origin) = listener().await;
    let client = RelayClient::with_identity(&origin, test_identity(), gateway)
        .with_fallback_urls([standby_origin])
        .with_home_relay(None);
    let _running = run(&client);
    let mut primary = directory(&canonical, None).await;
    primary.send(&announcement("node-a", &a_origin, 1)).await;
    let mut on_a = node(&a, 1).await;
    assert_eq!(primary.next_json().await, state(1, "home"));
    let mut sessions = vec![
        Session::open(&mut primary, &canonical, "c1").await,
        Session::open(&mut on_a, &a, "a1").await,
    ];

    drop(primary);
    let home = route("node-a", &a_origin, 1);
    let mut secondary = directory(&standby, Some(&home)).await;
    assert_eq!(secondary.next_json().await, state(1, "home"));
    sessions.push(Session::open(&mut secondary, &standby, "s1").await);
    sessions.push(Session::open(&mut on_a, &a, "a2").await);
    for session in &mut sessions {
        session.assert_carries_traffic().await;
    }
    for peer in [&canonical, &a] {
        assert_nobody_connects(peer);
    }
}

#[tokio::test]
async fn a_restart_reaches_the_saved_home_while_the_canonical_relay_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, _gateway) = echo_gateway().await;
    let (canonical, origin) = listener().await;
    let (a, a_origin) = listener().await;
    let start = || {
        RelayClient::with_identity(&origin, test_identity(), gateway.clone())
            .with_home_route_dir(dir.path())
    };
    {
        let _running = run(&start());
        let mut directory = directory(&canonical, None).await;
        directory.send(&announcement("node-a", &a_origin, 7)).await;
        // The route is on disk before its node is dialed.
        let _on_a = Upgrade::node_control(&a, 7).await;
    }
    let home = route("node-a", &a_origin, 7);

    // The canonical relay takes connections and never answers.
    {
        let client = start();
        let _running = run(&client);
        let mut on_a = node(&a, 7).await;
        Session::open(&mut on_a, &a, "a1").await.end().await;
        assert!(!client.control_channel_accepted());
        assert_eq!(
            client.control_health().relay_home_node.as_deref(),
            Some("node-a")
        );
        // Once it answers, it learns where the machine is.
        let mut directory = directory(&canonical, Some(&home)).await;
        assert_eq!(directory.next_json().await, state(7, "home"));
    }

    // The canonical relay refuses connections.
    drop(canonical);
    let client = start();
    let _running = run(&client);
    let mut on_a = node(&a, 7).await;
    Session::open(&mut on_a, &a, "a2").await;
    assert!(!client.control_channel_accepted());
}

#[test]
fn a_missing_damaged_or_foreign_route_file_means_no_route() {
    const CANONICAL: &str = "https://relay.test";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(home_route_file::FILE_NAME);
    assert_eq!(home_route_file::load(&path, CANONICAL), None);
    let valid = json!({
        "relayOrigin": CANONICAL,
        "route": { "nodeId": "node-1", "origin": "https://node-1.relay.test", "routeEpoch": 5 },
    });
    let with = |pointer: &str, value: Value| {
        let mut file = valid.clone();
        *file.pointer_mut(pointer).unwrap() = value;
        file.to_string()
    };
    let valid_text = valid.to_string();
    let unusable = [
        String::new(),
        "\0\0\0\0".into(),
        "null".into(),
        valid_text[..valid_text.len() / 2].into(),
        json!({ "version": 0, "origin": "https://node-1.relay.test" }).to_string(),
        with("/relayOrigin", json!("https://other.test")),
        with("/route", Value::Null),
        with("/route/nodeId", json!("Node 1")),
        with("/route/routeEpoch", json!(0)),
        with("/route/routeEpoch", json!(1u64 << 53)),
        with("/route/routeEpoch", json!("5")),
        with("/route/origin", json!("http://node-1.relay.test")),
        with("/route/origin", json!("https://node-1.relay.test/tunnel")),
        with("/route/origin", json!(CANONICAL)),
    ];
    let next = route("node-2", "https://node-2.relay.test", 6);
    for text in unusable {
        std::fs::write(&path, &text).unwrap();
        assert_eq!(home_route_file::load(&path, CANONICAL), None, "{text}");
        // It does not stand in the way of the next route either.
        home_route_file::save(&path, CANONICAL, &next).unwrap();
        assert_eq!(
            home_route_file::load(&path, CANONICAL),
            Some(next.clone()),
            "{text}"
        );
    }
    std::fs::write(&path, &valid_text).unwrap();
    assert_eq!(
        home_route_file::load(&path, CANONICAL),
        Some(route("node-1", "https://node-1.relay.test", 5))
    );
}

#[test]
fn the_route_file_is_private_and_never_goes_back() {
    const CANONICAL: &str = "https://relay.test";
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote");
    let path = remote.join(home_route_file::FILE_NAME);
    assert_eq!(home_route_file::FILE_NAME, "home-relay-route.v1.json");
    let saved = |epoch| route("node-1", "https://node-1.relay.test", epoch);
    for (epoch, kept) in [(5, 5), (4, 5), (6, 6)] {
        home_route_file::save(&path, CANONICAL, &saved(epoch)).unwrap();
        assert_eq!(
            home_route_file::load(&path, CANONICAL),
            Some(saved(kept)),
            "after saving {epoch}"
        );
    }
    let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        written,
        json!({
            "relayOrigin": CANONICAL,
            "route": { "nodeId": "node-1", "origin": "https://node-1.relay.test", "routeEpoch": 6 },
        })
    );
    let staged: Vec<_> = std::fs::read_dir(&remote)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains("tmp"))
        .collect();
    assert_eq!(staged, [""; 0], "the staging file was renamed");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode(&path) & 0o777, 0o600);
        assert_eq!(mode(&remote) & 0o777, 0o700);
    }
    #[cfg(windows)]
    {
        let saved = dir.path().join("acl");
        let status = std::process::Command::new("icacls")
            .arg(&path)
            .arg("/save")
            .arg(&saved)
            .status()
            .unwrap();
        assert!(status.success());
        let acl: Vec<u16> = std::fs::read(&saved)
            .unwrap()
            .chunks_exact(2)
            .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
            .collect();
        let acl = String::from_utf16(&acl).unwrap();
        assert!(acl.contains("D:P"), "the file inherits access: {acl}");
        // The system and the administrators can open every file; beside them only the owner may.
        let others: Vec<_> = acl
            .split("(A;")
            .skip(1)
            .map(|entry| entry.split(')').next().unwrap())
            .map(|entry| entry.rsplit(';').next().unwrap())
            .filter(|trustee| !["SY", "BA"].contains(trustee))
            .collect();
        assert_eq!(others.len(), 1, "{acl}");
        // Everyone, users, authenticated users.
        assert!(!["WD", "BU", "AU"].contains(&others[0]), "{acl}");
    }
}

#[tokio::test]
async fn without_a_route_only_the_offer_is_new() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, _gateway) = echo_gateway().await;
    let (canonical, origin) = listener().await;
    let plain = RelayClient::with_identity(&origin, test_identity(), gateway);
    let following = plain.clone().with_home_route_dir(dir.path());
    let headers = |client: &RelayClient| {
        let mut request = client.control_upgrade_request(true).unwrap();
        request.headers_mut().remove("sec-websocket-key");
        let offered = request
            .headers_mut()
            .remove(DAEMON_CAPABILITIES_HEADER)
            .unwrap();
        let (parts, ()) = request.into_parts();
        (parts.uri, parts.headers, offered)
    };
    let (uri, rest, offered) = headers(&following);
    let (plain_uri, plain_rest, plain_offered) = headers(&plain);
    assert_eq!((uri, rest), (plain_uri, plain_rest));
    assert_eq!(plain_offered, DAEMON_WS_BRIDGE_CAPABILITIES);
    assert_eq!(
        offered,
        format!("{DAEMON_WS_BRIDGE_CAPABILITIES}, {HOME_RELAY_CAPABILITY}").as_str()
    );

    let _running = run(&following);
    let mut directory = directory(&canonical, None).await;
    Session::open(&mut directory, &canonical, "c1")
        .await
        .end()
        .await;
    directory.quiet_barrier().await;
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let health = serde_json::to_value(following.control_health()).unwrap();
    let mut keys: Vec<_> = health.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "relayConnectedSince",
            "relayLastDisconnectAt",
            "relayLastError",
            "relayReconnectCount"
        ]
    );
}
