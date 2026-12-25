//! The canonical relay passes sessions of a homed machine on to its data node. A real node serves
//! the machine here; the tests play its daemon on both relays and a client that knows only control.

use super::super::relay_forward::{accept_forwarded_peer, FORWARD_HEADER};
use super::home_relay_contract::{
    announced, assign, listed_home, saved, send_frame, stored, Node, CAPABLE,
};
use super::home_relay_world::{connect_at, next_text, quiet_barrier, World, WAIT};
use super::*;
use crate::account::billing::entitlement::{FREE_HOSTS, GRACE_SECS};
use crate::account::origin::DeploymentMode;
use crate::account::relay_routes::register_node_in;
use crate::account::store::BillingStateRecord;
use crate::remote::relay_node::node::{NodeSettings, RemoteAccountGateway};
use serde_json::{json, Value};
use std::sync::atomic::AtomicUsize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const DEVICE_TOKEN: &str = "a-device-token";
const SPOOFED: &str = "9.9.9.9";
const CHUNK: usize = 32 * 1024;
const BODY: usize = 8 * 1024 * 1024;

/// The data node `node-1`, a relay of its own that asks control.
struct DataNode {
    origin: String,
    relay: RelayState,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for DataNode {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl DataNode {
    async fn start(world: &World) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let token = register_node_in(&world.account.data_dir, "node-1", &origin)
            .unwrap()
            .token;
        let settings = NodeSettings {
            control_origin: world.origin.clone(),
            node_id: "node-1".into(),
            token,
            audience: "127.0.0.1".into(),
        };
        let gateway = Arc::new(RemoteAccountGateway::new(settings).unwrap());
        let relay = RelayState::new_data_node("127.0.0.1");
        let router = relay_node_router(relay.clone(), gateway);
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Self {
            origin,
            relay,
            server,
        }
    }

    /// The addresses this node counts requests of.
    fn clients(&self) -> Vec<IpAddr> {
        self.relay.inner.admission.lock().keys().copied().collect()
    }
}

/// `m1` at home on a running node, with its daemon connected to both relays.
struct Homed {
    world: World,
    node: DataNode,
    epoch: u64,
    directory: TestSocket,
    daemon: TestSocket,
}

impl Homed {
    async fn start(mode: DeploymentMode) -> Self {
        let world = World::start_in(mode).await;
        let node = DataNode::start(&world).await;
        let (directory, _) = world.connect("m1", 1, CAPABLE).await;
        let epoch = assign(&world, "m1", "node-1");
        let (daemon, _) = connect_at(&node.origin, "m1", 1, CAPABLE, Some(epoch)).await;
        Self {
            world,
            node,
            epoch,
            directory,
            daemon,
        }
    }

    /// A session that the client asked control for: the client's end, which is at control, and the
    /// daemon's end, which is at the node.
    async fn session(&mut self) -> (TestSocket, TestSocket) {
        let answer = self.world.attach(&mut self.daemon).await;
        quiet_barrier(&mut self.directory).await;
        let answer: Value = serde_json::from_str(&answer).unwrap();
        let id = answer["sessionId"].as_str().unwrap();
        let client = dial(&self.world.origin, &format!("/tunnel/opaque/{id}"))
            .await
            .unwrap();
        let data = dial(&self.node.origin, &format!("/tunnel/data/{id}"))
            .await
            .unwrap();
        (client, data)
    }
}

async fn dial(origin: &str, path: &str) -> Result<TestSocket, StatusCode> {
    let url = format!("{}{path}", origin.replacen("http", "ws", 1));
    match tokio_tungstenite::connect_async(url).await {
        Ok((socket, _)) => Ok(socket),
        Err(tokio_tungstenite::tungstenite::Error::Http(refusal)) => Err(refusal.status()),
        Err(error) => panic!("no relay at {origin}: {error}"),
    }
}

/// The next frame that is not a ping or a pong; `None` when the socket ended.
async fn next_frame(socket: &mut TestSocket) -> Option<TMessage> {
    loop {
        match timeout(WAIT, socket.next()).await.expect("a frame in time") {
            Some(Ok(TMessage::Ping(_) | TMessage::Pong(_))) => {}
            Some(Ok(frame)) => return Some(frame),
            Some(Err(_)) | None => return None,
        }
    }
}

async fn carries(from: &mut TestSocket, to: &mut TestSocket, frame: TMessage) {
    from.send(frame.clone()).await.unwrap();
    assert_eq!(next_frame(to).await, Some(frame));
}

#[tokio::test]
async fn an_old_client_reaches_a_homed_machine_through_control() {
    let mut homed = Homed::start(DeploymentMode::SelfHost).await;
    let answer = homed.world.attach(&mut homed.daemon).await;
    // The directory channel heard of no session: the node issued it.
    quiet_barrier(&mut homed.directory).await;
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["machineId"], "m1");
    assert_eq!(answer["opaque"], true);
    // A client that knows homes learns this one, as from any canonical answer.
    assert_eq!(answer["homeOrigin"], homed.node.origin);
    assert_eq!(answer["routeEpoch"], homed.epoch);

    let tunnel = format!("/tunnel/opaque/{}", answer["sessionId"].as_str().unwrap());
    let mut client = dial(&homed.world.origin, &tunnel).await.unwrap();
    assert_eq!(
        dial(&homed.world.origin, &tunnel).await.err(),
        Some(StatusCode::CONFLICT),
        "a session has one client"
    );
    let data = tunnel.replace("opaque", "data");
    assert_eq!(
        dial(&homed.world.origin, &data).await.err(),
        Some(StatusCode::NOT_FOUND),
        "the daemon's end is at the node"
    );
    let mut data = dial(&homed.node.origin, &data).await.unwrap();
    for frame in [
        TMessage::Text("typed text".into()),
        TMessage::Binary(vec![0, 159, 146, 150].into()),
        TMessage::Binary(vec![7; MAX_MESSAGE_SIZE].into()),
    ] {
        carries(&mut client, &mut data, frame.clone()).await;
        carries(&mut data, &mut client, frame).await;
    }

    // The close arrives with its code and reason, and the session is over.
    let close = TMessage::Close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
        code: 4321.into(),
        reason: "the shell ended".into(),
    }));
    carries(&mut data, &mut client, close).await;
    timeout(WAIT, async {
        while !homed.world.relay.inner.forwards.machines().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("control must forget the session");
    assert_eq!(
        dial(&homed.world.origin, &tunnel).await.err(),
        Some(StatusCode::NOT_FOUND)
    );
}

#[tokio::test]
async fn a_streamed_body_of_eight_mebibytes_passes_both_ways_without_being_collected() {
    let mut homed = Homed::start(DeploymentMode::SelfHost).await;
    let (mut client, mut data) = homed.session().await;
    stream_body(&mut data, &mut client).await;
    stream_body(&mut client, &mut data).await;
}

async fn stream_body(from: &mut TestSocket, to: &mut TestSocket) {
    let piece = |index: usize| {
        let bytes: Vec<u8> = (0..CHUNK)
            .map(|at| ((index * 31 + at) % 251) as u8)
            .collect();
        TMessage::Binary(bytes.into())
    };
    // The first piece arrives although the rest was not even sent.
    carries(from, to, piece(0)).await;
    let send = async {
        for index in 1..BODY / CHUNK {
            let sent = timeout(WAIT, from.send(piece(index))).await;
            sent.expect("room for a piece").unwrap();
        }
    };
    let receive = async {
        for index in 1..BODY / CHUNK {
            assert!(next_frame(to).await == Some(piece(index)), "piece {index}");
        }
    };
    tokio::join!(send, receive);
}

#[tokio::test]
async fn a_paired_device_is_judged_by_the_machine_over_its_node() {
    let mut homed = Homed::start(DeploymentMode::SelfHost).await;
    let request = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/attach/session?e2e=1",
            homed.world.origin
        ))
        .bearer_auth(DEVICE_TOKEN)
        .json(&json!({ "machineId": "m1" }))
        .send();
    let origin = homed.node.origin.clone();
    let machine = async {
        let notice: IncomingSessionNotice =
            serde_json::from_str(&next_text(&mut homed.daemon).await).unwrap();
        assert!(!notice.opaque, "the node asks about the token first");
        let path = format!("/tunnel/data/{}", notice.session_id);
        let mut data = dial(&origin, &path).await.unwrap();
        let asked = next_frame(&mut data).await.unwrap().into_data();
        let asked = String::from_utf8_lossy(&asked);
        assert!(asked.starts_with("GET /api/v1/devices "), "{asked}");
        assert!(asked.contains(DEVICE_TOKEN), "{asked}");
        assert!(!asked.contains(FORWARD_HEADER), "{asked}");
        let answer = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]";
        let answer = TMessage::Binary(answer.as_bytes().to_vec().into());
        data.send(answer).await.unwrap();
        data
    };
    let (response, _data) = tokio::join!(request, machine);
    let response = response.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[RELAY_E2E_HEADER], "1");
    let answer: Value = response.json().await.unwrap();
    assert_eq!(answer["homeOrigin"], homed.node.origin);
    quiet_barrier(&mut homed.directory).await;
}

#[tokio::test]
async fn a_suspension_ends_a_forwarded_session_mid_stream_with_its_reason() {
    let mut homed = Homed::start(DeploymentMode::Commercial).await;
    let (mut client, mut data) = homed.session().await;
    // The owner has more machines than the free plan and the grace period is over. The node does
    // not follow control's events here, so only control can end the session.
    for index in 0..FREE_HOSTS {
        homed
            .world
            .enroll(&format!("filler-{index}"), 100 + index as u8);
    }
    let now = current_time_secs();
    homed
        .world
        .account
        .mutate(|store| {
            store.billing_states.insert(
                "u1".into(),
                BillingStateRecord {
                    owner_key: "u1".into(),
                    grace_started_at: Some(now - GRACE_SECS - 30),
                    stopped_at: None,
                    last_notice: None,
                },
            );
            Ok(())
        })
        .unwrap();

    let stream = async {
        // Ends when the node drops the daemon's end, which follows from control's close.
        while data
            .send(TMessage::Binary(vec![1; CHUNK].into()))
            .await
            .is_ok()
        {}
    };
    let watch = async {
        assert!(matches!(
            next_frame(&mut client).await,
            Some(TMessage::Binary(_))
        ));
        let sweep = homed.world.relay.sweep_suspended_owners(now).await.unwrap();
        assert_eq!(sweep.closed_sessions, 1);
        loop {
            match next_frame(&mut client).await {
                Some(TMessage::Binary(_)) => {}
                Some(TMessage::Close(Some(frame))) => {
                    assert_eq!(frame.reason.as_str(), SUSPENSION_REASON);
                    break;
                }
                other => panic!("expected the suspension, got {other:?}"),
            }
        }
    };
    timeout(WAIT, async { tokio::join!(stream, watch) })
        .await
        .expect("both ends must close");
}

#[test]
fn only_control_names_the_address_of_a_client() {
    let now = 1_000_000;
    let key = ForwardKey::new("node-1".into(), "hash-1".into());
    let peer: IpAddr = "2001:db8::7".parse().unwrap();
    let path = "/api/v1/attach/session";
    let signed = key.sign(&Method::POST, path, peer, now);
    let check = |key: &ForwardKey, value: &HeaderValue, method: Method, path: &str, now: u64| {
        key.verify(value, &method, path, now)
    };
    assert_eq!(check(&key, &signed, Method::POST, path, now), Some(peer));
    assert_eq!(
        check(&key, &signed, Method::POST, path, now + 120),
        Some(peer)
    );
    assert_eq!(check(&key, &signed, Method::POST, path, now + 121), None);
    assert_eq!(check(&key, &signed, Method::GET, path, now), None);
    assert_eq!(
        check(&key, &signed, Method::POST, "/tunnel/opaque/x", now),
        None
    );
    for other in [("node-2", "hash-1"), ("node-1", "hash-2")] {
        let other = ForwardKey::new(other.0.into(), other.1.into());
        assert_eq!(check(&other, &signed, Method::POST, path, now), None);
    }
    let mac = signed.to_str().unwrap().rsplit(';').next().unwrap();
    for forged in [
        format!("{now};{SPOOFED};{mac}"),
        format!("{now};{SPOOFED};"),
        format!("{now};{peer}"),
        SPOOFED.to_string(),
        String::new(),
    ] {
        let forged = HeaderValue::from_str(&forged).unwrap();
        assert_eq!(check(&key, &forged, Method::POST, path, now), None);
    }
}

async fn who(peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>, headers: HeaderMap) -> String {
    format!("{} {}", peer_ip(peer), headers.contains_key(FORWARD_HEADER))
}

#[tokio::test]
async fn a_node_takes_the_forward_header_off_every_request() {
    let key = ForwardKey::new("node-1".into(), "hash-1".into());
    let path = "/who";
    let router = Router::new()
        .route(path, get(who))
        .layer(axum::middleware::from_fn_with_state(
            Some(key.clone()),
            accept_forwarded_peer,
        ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}{path}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let client_of = SPOOFED.parse().unwrap();
    let signed = key.sign(&Method::GET, path, client_of, current_time_secs());
    let unsigned = HeaderValue::from_str(&format!("{};{SPOOFED};AAAA", current_time_secs()));
    for (value, answer) in [
        (signed, format!("{SPOOFED} false")),
        (unsigned.unwrap(), "127.0.0.1 false".into()),
    ] {
        let response = reqwest::Client::new()
            .get(&url)
            .header(FORWARD_HEADER, value)
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), answer);
    }
    server.abort();
}

#[tokio::test]
async fn a_client_cannot_choose_its_address_directly_or_through_control() {
    let mut homed = Homed::start(DeploymentMode::SelfHost).await;
    let spoofed = format!("{};{SPOOFED};AAAA", current_time_secs());
    let through_control = homed
        .world
        .attach_request()
        .header(FORWARD_HEADER, &spoofed);
    let direct = reqwest::Client::new()
        .post(format!("{}/api/v1/attach/session", homed.node.origin))
        .bearer_auth("nobody")
        .header(FORWARD_HEADER, &spoofed)
        .json(&json!({ "machineId": "m1" }));
    assert_eq!(
        through_control.send().await.unwrap().status(),
        StatusCode::OK
    );
    next_text(&mut homed.daemon).await;
    assert_eq!(
        direct.send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    assert_eq!(homed.node.clients(), [loopback]);
}

/// Something in a node's place that reads each allocation completely, counts it, and gives
/// `answer` or hangs up.
async fn stand_in(answer: Option<&'static str>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let taken = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&taken);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = Vec::new();
            while !request.ends_with(br#"{"machineId":"m1"}"#) {
                if socket.read_buf(&mut request).await.unwrap() == 0 {
                    break;
                }
            }
            count.fetch_add(1, Ordering::SeqCst);
            if let Some(answer) = answer {
                socket.write_all(answer.as_bytes()).await.unwrap();
            }
        }
    });
    (origin, taken)
}

/// `m1` homed on whatever is at `origin`, with its daemon on the directory channel.
async fn homed_at(origin: &str) -> (World, TestSocket) {
    let world = World::start().await;
    let (directory, _) = world.connect("m1", 1, CAPABLE).await;
    let node = Node::register_as(&world, "node-1", origin);
    node.admit(assign(&world, "m1", "node-1")).await;
    assert_eq!(listed_home(&world.list().await).0, origin);
    (world, directory)
}

#[tokio::test]
async fn an_allocation_is_not_repeated_once_the_node_had_it() {
    let (origin, taken) = stand_in(None).await;
    let (world, mut directory) = homed_at(&origin).await;
    let response = world.attach_request().send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["code"], "HOST_UNAVAILABLE");
    assert_eq!(taken.load(Ordering::SeqCst), 1);
    // Neither did control allocate one itself.
    quiet_barrier(&mut directory).await;
}

#[tokio::test]
async fn control_serves_the_machine_when_its_node_did_not_take_the_request() {
    // Bound without listening, so a connection is refused and nothing else can answer.
    let unreachable = tokio::net::TcpSocket::new_v4().unwrap();
    unreachable.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let nowhere = format!("http://{}", unreachable.local_addr().unwrap());
    let moved = "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\n\
                 Content-Length: 41\r\nConnection: close\r\n\r\n\
                 {\"code\":\"HOME_RELAY_MOVED\",\"message\":\"m\"}";
    let (lost_it, taken) = stand_in(Some(moved)).await;
    for origin in [nowhere, lost_it] {
        let (world, mut directory) = homed_at(&origin).await;
        // `attach` reads the session's notice from the directory channel.
        let answer = world.attach(&mut directory).await;
        let answer: Value = serde_json::from_str(&answer).unwrap();
        let id = answer["sessionId"].as_str().unwrap();
        assert!(world.relay.inner.forwards.machines().is_empty());
        let opaque = format!("/tunnel/opaque/{id}");
        let mut client = dial(&world.origin, &opaque).await.unwrap();
        let data = format!("/tunnel/data/{id}");
        let mut data = dial(&world.origin, &data).await.unwrap();
        carries(&mut client, &mut data, TMessage::Text("here".into())).await;
    }
    assert_eq!(taken.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_kill_switch_returns_every_machine_and_forwards_nothing() {
    let homed = Homed::start(DeploymentMode::SelfHost).await;
    let world = &homed.world;
    assign(world, "m2", "node-1");
    assert_eq!(listed_home(&world.list().await).0, homed.node.origin);

    // What a start with FERRYX_RELAY_HOME_ROUTING=0 does.
    world
        .relay
        .set_home_route_refresh(Duration::from_millis(10));
    world
        .relay
        .open_home_route_store(world.account.data_dir.clone(), world.origin.clone(), false);
    for machine_id in ["m1", "m2"] {
        let route = crate::account::relay_routes::get_route_in(&world.account.data_dir, machine_id);
        assert_eq!(route.unwrap().unwrap().node_id, "node-0");
    }
    let (_, returned) = stored(world);
    assert!(returned > homed.epoch);
    assert_eq!(listed_home(&world.list().await), (Value::Null, Value::Null));
    assert_eq!(
        world.relay.home_relay_status("m1"),
        MachineCapabilityStatus::Unsupported,
        "no new assignment"
    );

    // The homed daemon hears of its return.
    let (mut directory, _) = world.connect("m1", 1, CAPABLE).await;
    send_frame(&mut directory, &saved("node-1", homed.epoch)).await;
    let route = announced(&mut directory).await;
    assert_eq!(route.node_id, "node-0");
    assert_eq!(route.origin, world.origin);
    assert!(route.route_epoch > homed.epoch);
    // The node still holds the machine, but its sessions are allocated here again.
    world.attach(&mut directory).await;
    assert!(world.relay.inner.forwards.machines().is_empty());

    // A route written behind the switch leads back as well.
    let written = assign(world, "m1", "node-1");
    let route = announced(&mut directory).await;
    assert_eq!(route.node_id, "node-0");
    assert!(route.route_epoch > written);
}
