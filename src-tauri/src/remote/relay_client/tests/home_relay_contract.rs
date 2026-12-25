use super::*;
use serde_json::{json, Value};

pub(super) const WAIT: Duration = Duration::from_secs(20);
const NODE_ORIGIN: &str = "https://node-1.relay.test";

pub(super) type RelaySocket = tokio_tungstenite::WebSocketStream<TcpStream>;

/// What this test process logs on its own thread.
#[derive(Clone, Default)]
pub(super) struct Log(Arc<parking_lot::Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    pub(super) fn capture(&self) -> tracing::subscriber::DefaultGuard {
        let log = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || log.clone())
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    pub(super) fn take(&self) -> String {
        String::from_utf8(std::mem::take(&mut *self.0.lock())).unwrap()
    }
}

/// The relay side of one control connection, with the capabilities the daemon advertised.
pub(super) struct Relay {
    pub(super) socket: RelaySocket,
    pub(super) advertised: Option<String>,
}

impl Relay {
    pub(super) async fn accept(listener: &tokio::net::TcpListener, offered: &[&str]) -> Self {
        let (tcp, _) = tokio::time::timeout(WAIT, listener.accept())
            .await
            .unwrap()
            .unwrap();
        let advertised = Arc::new(parking_lot::Mutex::new(None));
        let seen = Arc::clone(&advertised);
        let inspect = crate::remote::InspectHandshake(
            move |request: &tokio_tungstenite::tungstenite::handshake::server::Request| {
                *seen.lock() = request
                    .headers()
                    .get(DAEMON_CAPABILITIES_HEADER)
                    .map(|value| value.to_str().unwrap().to_owned());
            },
        );
        let mut socket = tokio_tungstenite::accept_hdr_async(tcp, inspect)
            .await
            .unwrap();
        let challenge = json!({
            "nonce": "n", "timestamp": 1, "audience": "relay.test", "capabilities": offered,
        });
        socket
            .send(Message::Text(challenge.to_string().into()))
            .await
            .unwrap();
        let mut relay = Self {
            socket,
            advertised: advertised.lock().take(),
        };
        assert_eq!(relay.next_json().await["machineId"], "test-machine");
        relay.send(&json!({ "success": true, "error": null })).await;
        relay
    }

    pub(super) async fn send(&mut self, frame: &Value) {
        self.socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
    }

    pub(super) async fn next_json(&mut self) -> Value {
        loop {
            let frame = tokio::time::timeout(WAIT, self.socket.next())
                .await
                .unwrap();
            match frame.unwrap().unwrap() {
                Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                Message::Ping(_) | Message::Pong(_) => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }

    /// Returns once the daemon has read everything sent before, and proves that it sent no text
    /// frame meanwhile.
    pub(super) async fn quiet_barrier(&mut self) {
        let mark = uuid::Uuid::new_v4().to_string();
        let ping = Message::Ping(mark.clone().into_bytes().into());
        self.socket.send(ping).await.unwrap();
        loop {
            let frame = tokio::time::timeout(WAIT, self.socket.next())
                .await
                .unwrap();
            match frame.unwrap().unwrap() {
                Message::Pong(payload) if payload.as_ref() == mark.as_bytes() => return,
                Message::Ping(_) | Message::Pong(_) => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }
}

pub(super) fn route(node_id: &str, origin: &str, route_epoch: u64) -> HomeRoute {
    HomeRoute {
        node_id: node_id.into(),
        origin: origin.into(),
        route_epoch,
    }
}

pub(super) fn announcement(node_id: &str, origin: &str, route_epoch: u64) -> Value {
    json!({
        "type": "homeRelayV1", "nodeId": node_id, "origin": origin, "routeEpoch": route_epoch,
    })
}

pub(super) async fn listener() -> (tokio::net::TcpListener, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    (listener, origin)
}

/// Runs one control session of `client` for as long as the guard lives.
fn serve(client: &RelayClient) -> tokio::task::JoinSet<()> {
    let client = client.clone();
    let mut session = tokio::task::JoinSet::new();
    session.spawn(async move {
        let mut sessions = tokio::task::JoinSet::new();
        let _ = client.run_control_session(&mut sessions).await;
    });
    session
}

pub(super) fn client(relay_url: &str) -> RelayClient {
    RelayClient::with_identity(relay_url, test_identity(), LOCAL_GATEWAY_ADDR)
}

#[tokio::test]
async fn a_client_that_follows_no_route_does_not_advertise_the_home_relay() {
    let (listener, origin) = listener().await;
    let _session = serve(&client(&origin));
    let mut relay = Relay::accept(&listener, &[HOME_RELAY_CAPABILITY]).await;
    assert_eq!(
        relay.advertised.as_deref(),
        Some(DAEMON_WS_BRIDGE_CAPABILITIES)
    );
    relay.quiet_barrier().await;

    // A client with a machine token gets no challenge, so it offers nothing either.
    let request = RelayClient::with_gateway("https://relay.test", "token", LOCAL_GATEWAY_ADDR)
        .with_home_relay(None)
        .control_upgrade_request(true)
        .unwrap();
    assert_eq!(
        request.headers()[DAEMON_CAPABILITIES_HEADER],
        DAEMON_WS_BRIDGE_CAPABILITIES
    );
}

#[tokio::test]
async fn a_relay_that_does_not_offer_it_gets_no_home_frame() {
    let log = Log::default();
    let _guard = log.capture();
    let (listener, origin) = listener().await;
    let saved = route("node-1", NODE_ORIGIN, 7);
    let client = client(&origin).with_home_relay(Some(saved.clone()));
    let _session = serve(&client);
    let mut relay = Relay::accept(&listener, &["supervisorLeaseV1"]).await;
    assert_eq!(
        relay.advertised.as_deref(),
        Some("wsBridgeV1, wsBridgeV2, homeRelayV1")
    );
    client.report_home_relay_state(7, HomeRelayState::Home);
    relay.send(&announcement("node-1", NODE_ORIGIN, 8)).await;
    relay.quiet_barrier().await;
    assert_eq!(*client.home_route().unwrap().borrow(), Some(saved));
    assert!(log.take().contains("ignored a home relay announcement"));
}

#[tokio::test]
async fn the_client_reports_its_saved_route_and_state_and_takes_a_newer_route() {
    let (listener, origin) = listener().await;
    let saved = route("node-1", NODE_ORIGIN, 7);
    let client = client(&origin).with_home_relay(Some(saved.clone()));
    client.report_home_relay_state(7, HomeRelayState::Home);
    let session = serve(&client);
    let mut relay = Relay::accept(&listener, &[HOME_RELAY_CAPABILITY]).await;
    let mut wire = serde_json::to_value(&saved).unwrap();
    assert_eq!(
        relay.next_json().await,
        json!({ "type": "homeRelayRouteV1", "route": wire })
    );
    let state = |route_epoch: u64, state: &str| json!({ "type": "homeRelayStateV1", "routeEpoch": route_epoch, "state": state });
    assert_eq!(relay.next_json().await, state(7, "home"));
    client.report_home_relay_state(7, HomeRelayState::Fallback);
    assert_eq!(relay.next_json().await, state(7, "fallback"));

    let epoch = (5u64 << 32) | 9;
    let mut accepted = client.home_route().unwrap();
    accepted.mark_unchanged();
    relay
        .send(&announcement("node-2", "https://Node-2.relay.test/", epoch))
        .await;
    tokio::time::timeout(WAIT, accepted.changed())
        .await
        .unwrap()
        .unwrap();
    let moved = route("node-2", "https://node-2.relay.test", epoch);
    assert_eq!(*accepted.borrow_and_update(), Some(moved.clone()));

    // The next connection reports the new route.
    drop((session, relay));
    let _session = serve(&client);
    let mut relay = Relay::accept(&listener, &[HOME_RELAY_CAPABILITY]).await;
    wire = serde_json::to_value(&moved).unwrap();
    assert_eq!(relay.next_json().await["route"], wire);
    assert_eq!(relay.next_json().await, state(7, "fallback"));

    // `node-0` is the configured relay, not a second origin to dial.
    relay
        .send(&announcement("node-0", "https://elsewhere.test", epoch + 1))
        .await;
    tokio::time::timeout(WAIT, accepted.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        *accepted.borrow(),
        Some(route("node-0", &origin, epoch + 1))
    );
}

#[tokio::test]
async fn invalid_and_old_announcements_are_ignored_and_logged() {
    let log = Log::default();
    let _guard = log.capture();
    // The announcing relay is a loopback listener; the client is configured with https, reached
    // through its fallback list, so a loopback http node is as wrong as any other http node.
    let (listener, origin) = listener().await;
    let current = route("node-1", NODE_ORIGIN, 7);
    let client = client("https://relay.test")
        .with_fallback_urls([origin])
        .with_home_relay(Some(current.clone()));
    client.advance_endpoint();
    let _session = serve(&client);
    let mut relay = Relay::accept(&listener, &[HOME_RELAY_CAPABILITY]).await;
    assert_eq!(relay.next_json().await["type"], "homeRelayRouteV1");
    log.take();

    let next = NODE_ORIGIN;
    let bad_origins = [
        "http://node-1.relay.test",
        "http://192.168.0.4:8787",
        "http://127.0.0.1:8787",
        "https://node-1.relay.test/tunnel",
        "https://node-1.relay.test?x=1",
        "https://node-1.relay.test#x",
        "https://user:pw@node-1.relay.test",
        "wss://node-1.relay.test",
        "https://relay.test",
    ];
    let bad_epochs = [
        (next, 7, "HOME_RELAY_EPOCH_STALE"),
        (next, 6, "HOME_RELAY_EPOCH_STALE"),
        (next, 0, "HOME_RELAY_EPOCH_INVALID"),
        (next, 1 << 53, "HOME_RELAY_EPOCH_INVALID"),
    ];
    let bad_origins = bad_origins.map(|origin| (origin, 8, "HOME_RELAY_ORIGIN_INVALID"));
    let mut cases: Vec<(Value, &str)> = bad_origins
        .into_iter()
        .chain(bad_epochs)
        .map(|(origin, epoch, code)| (announcement("node-1", origin, epoch), code))
        .collect();
    cases.push((announcement("Node 1", next, 8), "HOME_RELAY_NODE_INVALID"));
    cases.push((
        json!({ "type": "homeRelayV1", "origin": next }),
        "missing field",
    ));
    cases.push((json!({ "type": "homeRelayRouteV1" }), "unexpected frame"));
    for (frame, code) in cases {
        relay.send(&frame).await;
        relay.quiet_barrier().await;
        let logged = log.take();
        assert!(
            logged.contains("ignored a home relay announcement") && logged.contains(code),
            "{frame} logged {logged:?}"
        );
        assert_eq!(
            *client.home_route().unwrap().borrow(),
            Some(current.clone())
        );
        print!("REJECT {frame}\nREJECT -> {logged}");
    }

    relay.send(&announcement("node-1", next, 8)).await;
    relay.quiet_barrier().await;
    let accepted = client.home_route().unwrap().borrow().clone();
    assert_eq!(accepted, Some(route("node-1", next, 8)));
}

#[test]
fn a_loopback_http_home_needs_a_loopback_canonical_relay() {
    let home = HomeRelay {
        home_origin: "http://localhost:9001".into(),
        route_epoch: 1,
    };
    assert_eq!(
        check_home_relay("http://127.0.0.1:9000", &home).as_ref(),
        Ok(&home)
    );
    for canonical in ["https://relay.test", "http://127.0.0.1:9001"] {
        assert!(matches!(
            check_home_relay(canonical, &home),
            Err(HomeRouteRefusal::Origin(_))
        ));
    }
}

/// The web client runs the same table against `homeRelayOf` (ui/src/remote/homeRelay.test.ts).
#[test]
fn a_home_is_judged_as_the_web_client_judges_it() {
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        canonical: String,
        origin: String,
        epoch: u64,
        home: Option<String>,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../../../../../ui/src/lib/__fixtures__/homeRelay.cases.json"
    ))
    .unwrap();
    for case in cases {
        let published = HomeRelay {
            home_origin: case.origin,
            route_epoch: case.epoch,
        };
        let accepted = check_home_relay(&case.canonical, &published).ok();
        let expected = case.home.map(|home_origin| HomeRelay {
            home_origin,
            route_epoch: case.epoch,
        });
        assert_eq!(accepted, expected, "{}", case.name);
    }
}

#[test]
fn home_frames_are_no_session_requests_and_the_reverse() {
    for text in [
        announcement("node-1", NODE_ORIGIN, 1).to_string(),
        json!({ "type": "homeRelayRouteV1" }).to_string(),
        json!({ "type": "homeRelayStateV1", "routeEpoch": 1, "state": "home" }).to_string(),
    ] {
        assert!(HomeRelayFrame::parse(&text).is_some());
        assert!(serde_json::from_str::<SessionRequest>(&text).is_err());
    }
    let request = json!({ "session_id": "s", "origin": NODE_ORIGIN, "routeEpoch": 1 });
    assert!(HomeRelayFrame::parse(&request.to_string()).is_none());
}
