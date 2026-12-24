use super::home_relay_world::{next_text, quiet_barrier, send_text, World};
use super::*;
use crate::account::relay_routes::{
    assign_machine_in, get_route_in, register_node_in, revoke_node_in, set_node_state_in, NodeState,
};
use crate::account::store::store_sqlite::{lease_read, lease_transaction};
use crate::remote::protocol::{
    HomeRelayFrame, HomeRelayState, HomeRoute, PairingPinClaimed, DAEMON_WS_BRIDGE_CAPABILITIES,
};
use serde_json::{json, Value};

const NODE_ORIGIN: &str = "https://node-1.relay.test";
const OTHER_ORIGIN: &str = "https://node-2.relay.test";
pub(super) const CAPABLE: &str = "wsBridgeV1, wsBridgeV2, homeRelayV1";

/// A data node of a [`World`], as control sees it.
pub(super) struct Node<'a> {
    world: &'a World,
    node_id: &'static str,
    token: String,
}

impl<'a> Node<'a> {
    fn register(world: &'a World) -> Self {
        Self::register_as(world, "node-1", NODE_ORIGIN)
    }

    pub(super) fn register_as(world: &'a World, node_id: &'static str, origin: &str) -> Self {
        let token = register_node_in(&world.account.data_dir, node_id, origin)
            .unwrap()
            .token;
        Self {
            world,
            node_id,
            token,
        }
    }

    async fn call(&self, path: &str, body: Value) -> Value {
        let url = format!("{}/internal/node/v1/{path}", self.world.origin);
        let response = reqwest::Client::new()
            .post(url)
            .bearer_auth(&self.token)
            .header("x-ferryx-node-id", self.node_id)
            .header("x-ferryx-node-contract", "1")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.json().await.unwrap()
    }

    pub(super) async fn admit(&self, epoch: u64) {
        let answer = self
            .call(
                "admit",
                json!({
                    "machineId": "m1", "publicKey": identity(1, "m1").public_key,
                    "routeEpoch": epoch, "channelGeneration": epoch,
                }),
            )
            .await;
        assert_eq!(answer["result"], "ok", "{answer}");
    }

    async fn lose(&self, epoch: u64) {
        let lost = json!({ "machineId": "m1", "routeEpoch": epoch, "channelGeneration": epoch });
        self.call("heartbeat", json!({ "lost": [lost] })).await;
    }
}

pub(super) fn assign(world: &World, machine_id: &str, node_id: &str) -> u64 {
    assign_machine_in(&world.account.data_dir, machine_id, node_id, 1)
        .unwrap()
        .route_epoch
}

pub(super) fn stored(world: &World) -> (String, u64) {
    let route = get_route_in(&world.account.data_dir, "m1")
        .unwrap()
        .unwrap();
    (route.node_id, route.route_epoch)
}

pub(super) async fn send_frame(control: &mut TestSocket, frame: &HomeRelayFrame) {
    send_text(control, serde_json::to_string(frame).unwrap()).await;
}

pub(super) async fn announced(control: &mut TestSocket) -> HomeRoute {
    let text = next_text(control).await;
    match HomeRelayFrame::parse(&text) {
        Some(Ok(HomeRelayFrame::Announce(route))) => route,
        other => panic!("expected an announcement, got {other:?} from {text}"),
    }
}

pub(super) fn saved(node_id: &str, route_epoch: u64) -> HomeRelayFrame {
    HomeRelayFrame::SavedRoute {
        route: Some(HomeRoute {
            node_id: node_id.into(),
            origin: NODE_ORIGIN.into(),
            route_epoch,
        }),
    }
}

async fn report(control: &mut TestSocket, route_epoch: u64, state: HomeRelayState) {
    send_frame(control, &HomeRelayFrame::State { route_epoch, state }).await;
    quiet_barrier(control).await;
}

pub(super) fn listed_home(list: &str) -> (Value, Value) {
    let list: Value = serde_json::from_str(list).unwrap();
    (list[0]["homeOrigin"].clone(), list[0]["routeEpoch"].clone())
}

/// The fixture is the output of `World::unrouted_answers` on the revision before this contract.
#[tokio::test]
async fn unrouted_answers_are_byte_identical_to_the_base_revision() {
    let world = World::start().await;
    let answers = world.unrouted_answers().await;
    assert_eq!(
        answers,
        include_str!("home_relay_base_answers.txt"),
        "actual:\n{answers}"
    );
}

#[tokio::test]
async fn answers_publish_the_home_only_while_its_node_serves_the_machine() {
    let world = World::start().await;
    let node = Node::register(&world);
    let (mut control, _) = world.connect("m1", 1, CAPABLE).await;
    let mut steps = serde_json::Map::new();
    let mut step = |name: &str, answer: &str| {
        let answer: Value = serde_json::from_str(answer).unwrap();
        steps.insert(name.into(), answer);
    };
    let absent = (Value::Null, Value::Null);

    let before = world.list().await;
    assert_eq!(listed_home(&before), absent);
    step("beforeAssignment", &before);

    let epoch = assign(&world, "m1", "node-1");
    let assigned = world.list().await;
    assert_eq!(
        listed_home(&assigned),
        absent,
        "the machine has not arrived"
    );
    step("assignedNotArrived", &assigned);

    node.admit(epoch).await;
    let home = (json!(NODE_ORIGIN), json!(epoch));
    let admitted = world.list().await;
    assert_eq!(listed_home(&admitted), home);
    step("homed", &admitted);
    for (name, answer) in [
        ("homedGrant", world.grant(&mut control).await),
        ("homedPairExchange", world.exchange(&mut control).await),
        ("homedAttachSession", world.attach(&mut control).await),
    ] {
        let value: Value = serde_json::from_str(&answer).unwrap();
        let sent = (value["homeOrigin"].clone(), value["routeEpoch"].clone());
        assert_eq!(sent, home, "{name}");
        step(name, &answer);
    }
    let homed: Value = serde_json::from_str(&admitted).unwrap();
    assert_eq!(homed[0]["relayOrigin"], world.origin);

    report(&mut control, epoch, HomeRelayState::Fallback).await;
    let fallback = world.list().await;
    assert_eq!(listed_home(&fallback), absent);
    step("daemonFellBack", &fallback);
    report(&mut control, epoch, HomeRelayState::Home).await;
    assert_eq!(listed_home(&world.list().await), home);
    report(&mut control, epoch + 1, HomeRelayState::Home).await;
    assert_eq!(listed_home(&world.list().await), absent, "another epoch");
    report(&mut control, epoch, HomeRelayState::Home).await;

    node.lose(epoch).await;
    let lost = world.list().await;
    assert_eq!(listed_home(&lost), absent);
    step("nodeLostTheMachine", &lost);
    node.admit(epoch).await;
    assert_eq!(listed_home(&world.list().await), home);

    // Another assignment to the same node is a new epoch. The node has to admit the machine under
    // it, and the daemon has to report it.
    let next = assign(&world, "m1", "node-1");
    assert_eq!(listed_home(&world.list().await), absent);
    report(&mut control, next, HomeRelayState::Home).await;
    assert_eq!(listed_home(&world.list().await), absent);
    node.admit(next).await;
    assert_eq!(listed_home(&world.list().await), (home.0, json!(next)));

    assign(&world, "m1", "node-0");
    let returned = world.list().await;
    assert_eq!(listed_home(&returned), absent);
    step("returnedToNode0", &returned);
    println!("CONTRACT_JSON {}", Value::Object(steps));
}

#[tokio::test]
async fn only_the_node_that_holds_the_machine_is_published() {
    let world = World::start().await;
    let first = Node::register(&world);
    let second = Node::register_as(&world, "node-2", OTHER_ORIGIN);
    let absent = (Value::Null, Value::Null);
    let before = assign(&world, "m1", "node-1");
    first.admit(before).await;
    assert_eq!(listed_home(&world.list().await).0, NODE_ORIGIN);

    // The route moves while the first node still holds the machine: without a directory channel,
    // and with one whose daemon has not reported yet.
    let moved = assign(&world, "m1", "node-2");
    assert_eq!(listed_home(&world.list().await), absent);
    let (mut control, _) = world.connect("m1", 1, CAPABLE).await;
    assert_eq!(listed_home(&world.list().await), absent);
    report(&mut control, moved, HomeRelayState::Home).await;
    assert_eq!(listed_home(&world.list().await), absent);

    second.admit(moved).await;
    let home = (json!(OTHER_ORIGIN), json!(moved));
    assert_eq!(listed_home(&world.list().await), home);
    first.lose(before).await;
    assert_eq!(listed_home(&world.list().await), home);

    second.lose(moved).await;
    assert_eq!(listed_home(&world.list().await), absent);
}

#[tokio::test]
async fn a_node_that_is_down_or_revoked_is_not_published() {
    let world = World::start().await;
    let node = Node::register(&world);
    let dir = &world.account.data_dir;
    let epoch = assign(&world, "m1", "node-1");
    node.admit(epoch).await;
    let home = (json!(NODE_ORIGIN), json!(epoch));
    let absent = (Value::Null, Value::Null);
    for (state, expected) in [
        (NodeState::Active, &home),
        (NodeState::Draining, &home),
        (NodeState::Down, &absent),
        (NodeState::Active, &home),
    ] {
        set_node_state_in(dir, "node-1", state).unwrap();
        assert_eq!(&listed_home(&world.list().await), expected, "{state:?}");
    }
    revoke_node_in(dir, "node-1").unwrap();
    assert_eq!(listed_home(&world.list().await), absent);
}

#[tokio::test]
async fn a_report_ends_with_the_channel_that_made_it() {
    let world = World::start().await;
    let node = Node::register(&world);
    let epoch = assign(&world, "m1", "node-1");
    node.admit(epoch).await;
    let (mut first, _) = world.connect("m1", 1, CAPABLE).await;
    report(&mut first, epoch, HomeRelayState::Fallback).await;
    assert_eq!(listed_home(&world.list().await).0, Value::Null);

    // The second channel has not reported yet, so the node's word stands again.
    let (_second, _) = world.connect("m1", 1, CAPABLE).await;
    assert_eq!(listed_home(&world.list().await).0, NODE_ORIGIN);
}

#[tokio::test]
async fn only_a_capable_daemon_hears_about_its_home() {
    let world = World::start().await;
    world
        .relay
        .set_home_route_refresh(Duration::from_millis(10));
    Node::register(&world);
    for (machine_id, seed) in [("old", 2), ("silent", 3)] {
        world.enroll(machine_id, seed);
    }
    let offers = |challenge: &str| {
        let challenge: ControlChallenge = serde_json::from_str(challenge).unwrap();
        challenge
            .capabilities
            .iter()
            .any(|item| item == HOME_RELAY_CAPABILITY)
    };
    let (mut old, challenge) = world.connect("old", 2, DAEMON_WS_BRIDGE_CAPABILITIES).await;
    assert!(!offers(&challenge));
    let (mut silent, challenge) = world.connect("silent", 3, CAPABLE).await;
    assert!(offers(&challenge));
    let (mut capable, _) = world.connect("m1", 1, CAPABLE).await;
    send_frame(&mut capable, &HomeRelayFrame::SavedRoute { route: None }).await;
    // An older daemon never sends one; if it did, nothing would answer.
    send_frame(&mut old, &HomeRelayFrame::SavedRoute { route: None }).await;
    // An assignment before this report is handled would count as a difference.
    quiet_barrier(&mut capable).await;

    for machine_id in ["old", "silent"] {
        assign(&world, machine_id, "node-1");
    }
    // Every announcement to the capable daemon takes one refresh period, which the others had too.
    for _ in 0..5 {
        let epoch = assign(&world, "m1", "node-1");
        let route = announced(&mut capable).await;
        assert_eq!(
            (
                route.node_id.as_str(),
                route.origin.as_str(),
                route.route_epoch
            ),
            ("node-1", NODE_ORIGIN, epoch)
        );
    }
    quiet_barrier(&mut old).await;
    quiet_barrier(&mut silent).await;
    quiet_barrier(&mut capable).await;

    // A return to `node-0` names the canonical relay.
    let epoch = assign(&world, "m1", "node-0");
    let route = announced(&mut capable).await;
    assert_eq!(
        (route.node_id.as_str(), route.origin, route.route_epoch),
        ("node-0", world.origin.clone(), epoch)
    );
}

#[tokio::test]
async fn a_relay_without_the_account_service_offers_and_answers_nothing() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    let (base, server) = spawn_test_relay_with_state(test_state(vec!["enrollment".into()])).await;
    let mut request = format!("{base}/tunnel/control")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(DAEMON_CAPABILITIES_HEADER, CAPABLE.parse().unwrap());
    let mut control = tokio_tungstenite::connect_async(request).await.unwrap().0;
    let challenge = next_text(&mut control).await;
    assert!(!challenge.contains("capabilities"), "{challenge}");
    server.abort();
}

#[tokio::test]
async fn a_saved_route_that_differs_is_replaced_by_a_higher_epoch() {
    let world = World::start().await;
    Node::register(&world);

    // Agreement needs no answer: nothing saved and no row.
    let (mut control, _) = world.connect("m1", 1, CAPABLE).await;
    send_frame(&mut control, &HomeRelayFrame::SavedRoute { route: None }).await;
    quiet_barrier(&mut control).await;
    assert!(get_route_in(&world.account.data_dir, "m1")
        .unwrap()
        .is_none());

    // A saved route without a row on control goes back to `node-0`.
    let (mut control, _) = world.connect("m1", 1, CAPABLE).await;
    assign(&world, "filler", "node-0");
    assign(&world, "filler", "node-0");
    send_frame(&mut control, &saved("node-1", 1)).await;
    let route = announced(&mut control).await;
    assert_eq!(route.node_id, "node-0");
    assert!(route.route_epoch > 1);
    assert_eq!(stored(&world), ("node-0".into(), route.route_epoch));
    // Only the first report of a connection counts.
    send_frame(&mut control, &saved("node-1", 1)).await;
    quiet_barrier(&mut control).await;

    let epoch = assign(&world, "m1", "node-1");
    for differing in [
        HomeRelayFrame::SavedRoute { route: None },
        saved("node-0", epoch),
        saved("node-1", epoch - 1),
    ] {
        let (_, before) = stored(&world);
        let (mut control, _) = world.connect("m1", 1, CAPABLE).await;
        send_frame(&mut control, &differing).await;
        let route = announced(&mut control).await;
        assert_eq!(route.node_id, "node-1", "{differing:?}");
        assert!(route.route_epoch > before, "{differing:?}");
        assert_eq!(stored(&world), ("node-1".into(), route.route_epoch));
    }

    // The daemon that saved exactly that route hears nothing.
    let (_, epoch) = stored(&world);
    let (mut control, _) = world.connect("m1", 1, CAPABLE).await;
    send_frame(&mut control, &saved("node-1", epoch)).await;
    quiet_barrier(&mut control).await;
    assert_eq!(stored(&world).1, epoch);

    // A daemon ahead of everything control ever issued cannot be corrected.
    let (mut control, _) = world.connect("m1", 1, CAPABLE).await;
    send_frame(&mut control, &saved("node-1", epoch + 1000)).await;
    quiet_barrier(&mut control).await;
    assert_eq!(stored(&world).1, epoch);
}

#[tokio::test]
async fn a_saved_route_is_compared_again_after_a_store_failure() {
    let world = World::start().await;
    let store = |sql: &str| {
        lease_read(&world.account.data_dir, |conn| {
            conn.execute_batch(sql).map_err(|error| error.to_string())
        })
        .unwrap();
    };
    assign(&world, "filler", "node-0");
    assign(&world, "filler", "node-0");
    let channel = ControlChannel {
        generation: 1,
        tx: mpsc::channel(1).0,
        capabilities: Arc::from([HOME_RELAY_CAPABILITY.to_string()]),
    };
    let mut home = world.relay.open_home_channel("m1", &channel).await;

    store(
        "CREATE TRIGGER broken BEFORE INSERT ON machine_routes \
         BEGIN SELECT RAISE(ABORT, 'broken'); END;",
    );
    let frame = serde_json::to_string(&saved("node-1", 1)).unwrap();
    let answer = world.relay.receive_home_frame(&mut home, &frame).await;
    assert_eq!(answer, Some(None));
    let home = home.as_mut().unwrap();
    assert_eq!(home.changed_route().await, None, "the store still fails");

    store("DROP TRIGGER broken;");
    let Some(HomeRelayFrame::Announce(route)) = home.changed_route().await else {
        panic!("the daemon keeps a route that control does not have");
    };
    assert_eq!((route.node_id, route.route_epoch), stored(&world));
    assert_eq!(stored(&world).0, "node-0");
    assert_eq!(home.changed_route().await, None, "it is settled now");
}

#[tokio::test]
async fn returning_a_machine_does_not_undo_an_assignment_made_meanwhile() {
    let world = World::start().await;
    Node::register(&world);
    let give_back = || {
        lease_transaction(&world.account.data_dir, |tx| {
            home_routes::return_machine(tx, "m1")
        })
        .unwrap()
    };
    assign(&world, "m1", "node-1");
    // An operator was faster than the channel that found the machine on node-1.
    let assigned = assign(&world, "m1", "node-0");
    assert_eq!(give_back(), None);
    assert_eq!(stored(&world), ("node-0".into(), assigned));

    assign(&world, "m1", "node-1");
    let returned = give_back().unwrap();
    assert_eq!(stored(&world), ("node-0".into(), returned.route_epoch));
}

#[tokio::test]
async fn a_machine_whose_node_takes_no_assignments_keeps_or_loses_its_home() {
    let world = World::start().await;
    Node::register(&world);
    let dir = &world.account.data_dir;
    let epoch = assign(&world, "m1", "node-1");

    set_node_state_in(dir, "node-1", NodeState::Draining).unwrap();
    let (mut control, _) = world.connect("m1", 1, CAPABLE).await;
    send_frame(&mut control, &HomeRelayFrame::SavedRoute { route: None }).await;
    let route = announced(&mut control).await;
    assert_eq!(
        (route.node_id.as_str(), route.route_epoch),
        ("node-1", epoch)
    );

    set_node_state_in(dir, "node-1", NodeState::Down).unwrap();
    let (mut control, _) = world.connect("m1", 1, CAPABLE).await;
    send_frame(&mut control, &HomeRelayFrame::SavedRoute { route: None }).await;
    let route = announced(&mut control).await;
    assert_eq!(route.node_id, "node-0");
    assert!(route.route_epoch > epoch);
}

#[tokio::test]
async fn a_daemon_without_the_capability_returns_its_machine_to_node_0() {
    let world = World::start().await;
    let node = Node::register(&world);
    let epoch = assign(&world, "m1", "node-1");
    node.admit(epoch).await;
    let (mut control, _) = world.connect("m1", 1, DAEMON_WS_BRIDGE_CAPABILITIES).await;
    quiet_barrier(&mut control).await;
    let (node_id, returned) = stored(&world);
    assert_eq!(node_id, "node-0");
    assert!(returned > epoch);
    assert_eq!(listed_home(&world.list().await).0, Value::Null);

    // It is on `node-0` now, so the next connection changes nothing.
    let (_control, _) = world.connect("m1", 1, DAEMON_WS_BRIDGE_CAPABILITIES).await;
    assert_eq!(stored(&world), ("node-0".into(), returned));
}

#[test]
fn home_frames_and_existing_control_frames_never_parse_as_each_other() {
    let route = json!({
        "nodeId": "node-1", "origin": NODE_ORIGIN, "routeEpoch": (1u64 << 53) - 1,
    });
    let mut announce = route.clone();
    announce["type"] = "homeRelayV1".into();
    let home_frames = [
        announce,
        json!({ "type": "homeRelayRouteV1", "route": route }),
        json!({ "type": "homeRelayRouteV1" }),
        json!({ "type": "homeRelayStateV1", "routeEpoch": 7, "state": "home" }),
        json!({ "type": "homeRelayStateV1", "routeEpoch": 7, "state": "fallback" }),
    ];
    for wire in &home_frames {
        let text = wire.to_string();
        let frame = HomeRelayFrame::parse(&text).unwrap().unwrap();
        assert_eq!(&serde_json::to_value(&frame).unwrap(), wire);
        // What a relay and a daemon from before the contract try on an unknown frame.
        assert!(serde_json::from_str::<ControlRequest>(&text).is_err());
        assert!(serde_json::from_str::<RegisterPairingPin>(&text).is_err());
        assert!(serde_json::from_str::<AccountGrantOfferDelivered>(&text).is_err());
        assert!(serde_json::from_str::<ControlAuth>(&text).is_err());
        assert!(serde_json::from_str::<ControlAuthResponse>(&text).is_err());
        assert!(serde_json::from_str::<ControlChallenge>(&text).is_err());
        assert!(serde_json::from_str::<SupervisorLeaseAck>(&text).is_err());
        assert!(serde_json::from_str::<SupervisorBotAck>(&text).is_err());
        assert!(serde_json::from_str::<RegisterPairingPinAck>(&text).is_err());
        assert!(serde_json::from_str::<PairingPinClaimed>(&text).is_err());
        assert!(serde_json::from_str::<AccountGrantOfferDelivery>(&text).is_err());
        assert!(serde_json::from_str::<IncomingSessionNotice>(&text).is_err());
    }

    let existing = [
        json!({ "nonce": "n", "timestamp": 1, "audience": "relay", "capabilities": ["homeRelayV1"] }),
        json!({ "machineId": "m", "displayName": "m", "publicKey": "k", "signature": "s", "timestamp": 1 }),
        json!({ "success": true }),
        json!({ "type": "AllocateSession", "opaque": true }),
        json!({ "type": "AllocateSessionRejected", "reason": "busy" }),
        json!({ "pin": "123456", "pairingToken": "t", "machineId": "m", "expiresAt": 1 }),
        json!({ "generation": 1, "pin": "123456", "machineId": "m", "status": "ready" }),
        json!({ "machineId": "m", "pin": "123456" }),
        json!({ "session_id": "s", "opaque": false }),
        json!({ "machineId": "m", "envelope": { "machineId": "m", "enrollmentEpoch": "1", "sealed": "x" } }),
        json!({ "grantId": "g", "status": "ready" }),
        json!({ "type": "SupervisorLeaseAcquire", "requestId": "r" }),
        json!({ "type": "SupervisorLeaseRenew", "requestId": "r" }),
        json!({ "type": "SupervisorLeaseRelease", "requestId": "r" }),
        json!({ "type": "SupervisorLeaseQuery", "requestId": "r" }),
        json!({ "type": "SupervisorLeaseAck", "requestId": "r" }),
        json!({ "type": "SupervisorBotList", "requestId": "r" }),
        json!({ "type": "SupervisorBotCreate", "requestId": "r" }),
        json!({ "type": "SupervisorBotRename", "requestId": "r" }),
        json!({ "type": "SupervisorBotDelete", "requestId": "r" }),
        json!({ "type": "SupervisorHolderLookup", "requestId": "r" }),
        json!({ "type": "SupervisorTokenClaim", "requestId": "r" }),
        json!({ "type": "SupervisorBotAck", "requestId": "r" }),
    ];
    for frame in &existing {
        // Extra home fields do not turn an existing frame into a home frame either.
        let mut widened = frame.clone();
        for (name, value) in [
            ("nodeId", json!("node-1")),
            ("origin", json!(NODE_ORIGIN)),
            ("routeEpoch", json!(7)),
            ("route", Value::Null),
            ("state", json!("home")),
        ] {
            widened[name] = value;
        }
        for text in [frame.to_string(), widened.to_string()] {
            assert!(HomeRelayFrame::parse(&text).is_none(), "{text}");
        }
    }

    // A malformed home frame is consumed, not offered to the older shapes.
    for text in [
        r#"{"type":"homeRelayV1","session_id":"s"}"#,
        r#"{"type":"homeRelayStateV1","routeEpoch":-1,"state":"home"}"#,
        r#"{"type":"homeRelayStateV1","routeEpoch":1,"state":"lost"}"#,
    ] {
        assert!(
            matches!(HomeRelayFrame::parse(text), Some(Err(_))),
            "{text}"
        );
    }
}
