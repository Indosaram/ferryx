use super::*;
use crate::relay_node::control::tests::{Control, QUIET};
use crate::relay_node::{HeartbeatAnswer, NODE_CONTRACT_HEADER, NODE_ID_HEADER};
use ferryx_account::relay_routes::{
    drain_node_in, get_route_in, list_nodes_in, register_node_in, revoke_node_in,
    set_node_state_in, DRAIN_REPORT_AFTER_SECS,
};
use ferryx_account::store::store_sqlite::{STANDBY_MARKER_FILENAME, STORE_SQLITE_FILENAME};
use ferryx_remote_core::origin::DeploymentMode;
use serde_json::json;

/// Lets time pass without waiting for it. The clock runs again afterwards, for the real sockets.
async fn pass(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
}

async fn start() -> (Control, Recovery) {
    let control = Control::start(DeploymentMode::SelfHost, QUIET).await;
    let recovery = Recovery::new(control.relay.clone(), control.dir().to_path_buf());
    (control, recovery)
}

fn home(control: &Control, machine_id: &str) -> (String, u64) {
    let route = get_route_in(control.dir(), machine_id).unwrap().unwrap();
    (route.node_id, route.route_epoch)
}

fn state(control: &Control, node_id: &str) -> NodeState {
    let nodes = list_nodes_in(control.dir()).unwrap();
    nodes.iter().find(|n| n.node_id == node_id).unwrap().state
}

async fn beat(control: &Control) -> HeartbeatAnswer {
    control.ok("heartbeat", json!({})).await
}

/// Checks every 5 s, as the task does, for `time`.
async fn watch(recovery: &mut Recovery, time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        recovery.check().await;
        pass(CHECK_INTERVAL).await;
    }
    recovery.check().await;
}

#[tokio::test]
async fn a_silent_node_loses_its_machines_and_returns_without_them() {
    let (control, mut recovery) = start().await;
    beat(&control).await;
    watch(&mut recovery, Duration::from_secs(35)).await;
    let before = home(&control, "m1");
    assert_eq!(before, ("node-1".into(), control.epoch));

    beat(&control).await;
    watch(&mut recovery, Duration::from_secs(35)).await;
    assert_eq!(
        home(&control, "m1"),
        before,
        "a heartbeat starts the 45 s again"
    );
    watch(&mut recovery, Duration::from_secs(15)).await;
    let moved = home(&control, "m1");
    assert_eq!(moved.0, "node-0");
    assert!(moved.1 > before.1, "a move has a new epoch");
    assert_eq!(state(&control, "node-1"), NodeState::Down);

    assert_eq!(beat(&control).await.state, NodeState::Active);
    recovery.check().await;
    assert_eq!(state(&control, "node-1"), NodeState::Active);
    assert_eq!(
        home(&control, "m1"),
        moved,
        "a returning node takes nothing back"
    );
}

#[tokio::test]
async fn a_control_outage_moves_no_machine_of_a_node_that_resumes() {
    let (control, mut recovery) = start().await;
    beat(&control).await;
    recovery.check().await;
    let before = home(&control, "m1");

    // The process stood still for five minutes.
    pass(Duration::from_secs(300)).await;
    watch(&mut recovery, Duration::from_secs(35)).await;
    beat(&control).await;
    watch(&mut recovery, Duration::from_secs(35)).await;
    assert_eq!(home(&control, "m1"), before);

    // It was down for five minutes and starts again: nothing is remembered.
    pass(Duration::from_secs(300)).await;
    let restarted = RelayState::new(Vec::new());
    let mut recovery = Recovery::new(restarted, control.dir().to_path_buf());
    watch(&mut recovery, Duration::from_secs(140)).await;
    assert_eq!(home(&control, "m1"), before);
    watch(&mut recovery, Duration::from_secs(15)).await;
    assert_eq!(
        home(&control, "m1").0,
        "node-0",
        "it never resumed its heartbeat"
    );
}

#[tokio::test]
async fn a_store_outage_is_not_the_silence_of_a_node() {
    let (control, mut recovery) = start().await;
    beat(&control).await;
    recovery.check().await;
    let before = home(&control, "m1");
    let (store, away) = (
        control.dir().join(STORE_SQLITE_FILENAME),
        control.dir().join("away"),
    );
    // A directory in its place cannot be opened, and nothing creates a new store there.
    std::fs::rename(&store, &away).unwrap();
    std::fs::create_dir(&store).unwrap();
    watch(&mut recovery, Duration::from_secs(60)).await;
    std::fs::remove_dir(&store).unwrap();
    std::fs::rename(&away, &store).unwrap();
    watch(&mut recovery, Duration::from_secs(35)).await;
    assert_eq!(home(&control, "m1"), before);
    watch(&mut recovery, Duration::from_secs(15)).await;
    assert_eq!(home(&control, "m1").0, "node-0");
}

#[tokio::test]
async fn a_standby_moves_nothing_and_a_promotion_starts_the_wait() {
    let (control, mut recovery) = start().await;
    let before = home(&control, "m1");
    let marker = control.dir().join(STANDBY_MARKER_FILENAME);
    std::fs::write(&marker, b"").unwrap();
    watch(&mut recovery, Duration::from_secs(120)).await;
    assert_eq!(home(&control, "m1"), before);
    std::fs::remove_file(&marker).unwrap();
    watch(&mut recovery, Duration::from_secs(140)).await;
    assert_eq!(
        home(&control, "m1"),
        before,
        "DNS can still lead the node to the old host"
    );
    watch(&mut recovery, Duration::from_secs(15)).await;
    assert_eq!(home(&control, "m1").0, "node-0");
}

#[tokio::test]
async fn a_node_that_arrives_after_a_restart_has_the_short_limit_from_then_on() {
    let (control, mut recovery) = start().await;
    let before = home(&control, "m1");
    watch(&mut recovery, Duration::from_secs(120)).await;
    beat(&control).await;
    watch(&mut recovery, Duration::from_secs(40)).await;
    assert_eq!(home(&control, "m1"), before);
    watch(&mut recovery, Duration::from_secs(10)).await;
    assert_eq!(home(&control, "m1").0, "node-0");
}

#[tokio::test]
async fn an_error_on_one_node_does_not_hold_up_the_others() {
    let (control, mut recovery) = start().await;
    register_node_in(control.dir(), "node-3", "https://node-3.relay.test").unwrap();
    control.assign("m2", "node-2");
    control.assign("m3", "node-3");
    revoke_node_in(control.dir(), "node-1").unwrap();
    lease_read(control.dir(), |conn| {
        conn.execute_batch(
            "CREATE TRIGGER broken BEFORE UPDATE ON machine_routes WHEN OLD.node_id = 'node-1' \
             BEGIN SELECT RAISE(ABORT, 'broken'); END;",
        )
        .map_err(|error| RouteError::Store(error.to_string()))
    })
    .unwrap();
    drain_node_in(control.dir(), "node-2", "node-0", now_secs()).unwrap();

    recovery.check().await;
    assert_eq!(home(&control, "m1").0, "node-1", "its failover fails");
    assert_eq!(home(&control, "m2").0, "node-0", "node-2 still drains");
    watch(&mut recovery, Duration::from_secs(155)).await;
    assert_eq!(home(&control, "m1").0, "node-1", "its failover still fails");
    assert_eq!(
        home(&control, "m3").0,
        "node-0",
        "node-3 is still found silent"
    );
}

#[tokio::test]
async fn a_node_on_an_unsupported_contract_ages_out() {
    let (control, mut recovery) = start().await;
    beat(&control).await;
    for _ in 0..5 {
        recovery.check().await;
        let refused = control
            .request(reqwest::Method::POST, "heartbeat")
            .header(NODE_ID_HEADER, "node-1")
            .header(NODE_CONTRACT_HEADER, "2")
            .bearer_auth(&control.token)
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status().as_u16(), 409);
        pass(Duration::from_secs(10)).await;
    }
    recovery.check().await;
    assert_eq!(state(&control, "node-1"), NodeState::Down);
    assert_eq!(home(&control, "m1").0, "node-0");
}

#[tokio::test]
async fn a_revoked_node_loses_its_machines_at_the_next_check() {
    let (control, mut recovery) = start().await;
    beat(&control).await;
    recovery.check().await;
    assert_eq!(home(&control, "m1").0, "node-1");
    revoke_node_in(control.dir(), "node-1").unwrap();
    recovery.check().await;
    assert_eq!(home(&control, "m1").0, "node-0");
}

#[tokio::test]
async fn a_draining_node_gives_up_one_machine_at_a_time() {
    let (control, mut recovery) = start().await;
    control.assign("m2", "node-1");
    control.assign("m3", "node-1");
    control.admit(1).await;
    beat(&control).await;
    set_node_state_in(control.dir(), "node-1", NodeState::Draining).unwrap();
    let left = || ["m1", "m2", "m3"].map(|machine_id| home(&control, machine_id).0 == "node-1");
    recovery.check().await;
    assert_eq!(left(), [false, true, true]);
    recovery.check().await;
    assert_eq!(left(), [false, true, true], "m1 is still on the node");
    let _: HeartbeatAnswer = control
        .ok(
            "heartbeat",
            json!({ "lost": [{ "machineId": "m1", "routeEpoch": 1, "channelGeneration": 1 }] }),
        )
        .await;
    recovery.check().await;
    assert_eq!(left(), [false, false, true]);
    recovery.check().await;
    assert_eq!(left(), [false, false, false], "m2 was never connected");
    assert_eq!(state(&control, "node-1"), NodeState::Draining);

    assert!(!recovery.drains["node-1"].reported);
    let ten_minutes_ago = now_secs() - DRAIN_REPORT_AFTER_SECS;
    drain_node_in(control.dir(), "node-1", "node-0", ten_minutes_ago).unwrap();
    recovery.check().await;
    assert!(recovery.drains["node-1"].reported);
    // A new node is unaffected.
    register_node_in(control.dir(), "node-3", "https://node-3.relay.test").unwrap();
    control.assign("m2", "node-3");
    recovery.check().await;
    assert_eq!(home(&control, "m2").0, "node-3");
}

#[tokio::test]
async fn a_drain_goes_on_once_the_daemon_uses_its_new_route() {
    let (control, mut recovery) = start().await;
    control.assign("m2", "node-1");
    control.admit(1).await;
    beat(&control).await;
    drain_node_in(control.dir(), "node-1", "node-0", now_secs()).unwrap();
    recovery.check().await;
    let (new_home, route_epoch) = home(&control, "m1");
    assert_eq!(new_home, "node-0");

    // An open session keeps m1's channel on node-1.
    control.relay.report_home("m1", route_epoch - 1);
    recovery.check().await;
    assert_eq!(
        home(&control, "m2").0,
        "node-1",
        "m1 is on its former route"
    );
    control.relay.report_home("m1", route_epoch);
    recovery.check().await;
    assert_eq!(home(&control, "m2").0, "node-0");
}

#[tokio::test]
async fn a_drain_moves_machines_to_the_named_node_while_that_takes_them() {
    let (control, mut recovery) = start().await;
    control.assign("m2", "node-1");
    let last = control.assign("m3", "node-1");
    drain_node_in(control.dir(), "node-1", "node-2", now_secs()).unwrap();
    recovery.check().await;
    assert_eq!(home(&control, "m1"), ("node-2".into(), last + 1));
    assert_eq!(home(&control, "m2").0, "node-1", "one at a time");

    set_node_state_in(control.dir(), "node-2", NodeState::Down).unwrap();
    recovery.check().await;
    assert_eq!(home(&control, "m2"), ("node-0".into(), last + 2));
    assert_eq!(home(&control, "m1"), ("node-2".into(), last + 1));

    set_node_state_in(control.dir(), "node-1", NodeState::Active).unwrap();
    recovery.check().await;
    assert_eq!(home(&control, "m3"), ("node-1".into(), last));
    assert!(recovery.drains.is_empty());
}

#[tokio::test]
async fn targeted_route_queries_match_full_list_routes_and_preserve_drain_order() {
    use super::super::control::read_routes_for_machines;
    use ferryx_account::relay_routes::list_routes;
    use std::collections::HashSet;

    let (control, _recovery) = start().await;
    register_node_in(control.dir(), "node-3", "https://node-3.relay.test").unwrap();
    control.assign("m2", "node-1");
    control.assign("m3", "node-2");
    control.assign("m4", "node-1");
    control.assign("m5", "node-3");

    lease_read(control.dir(), |conn| {
        let all = list_routes(conn)?;
        // 1. Targeted PK lookup matches full list_routes filtered to any subset.
        let wanted: HashSet<String> = ["m1", "m3", "m4", "missing"]
            .into_iter()
            .map(String::from)
            .collect();
        let targeted = read_routes_for_machines(conn, &wanted)?;
        let expected: HashMap<String, _> = all
            .iter()
            .filter(|r| wanted.contains(&r.machine_id))
            .map(|r| (r.machine_id.clone(), r.clone()))
            .collect();
        assert_eq!(targeted, expected);
        assert!(read_routes_for_machines(conn, &HashSet::new())?.is_empty());

        // 2. Recovery helpers match exact node membership, counts, and earliest-epoch drain order.
        assert!(has_routes_for_node(conn, "node-1")?);
        assert_eq!(count_routes_for_node(conn, "node-1")?, 3);
        assert_eq!(first_route_for_node(conn, "node-1")?.as_deref(), Some("m1"));
        assert_eq!(count_routes_for_node(conn, "node-2")?, 1);
        assert_eq!(first_route_for_node(conn, "node-2")?.as_deref(), Some("m3"));
        assert!(!has_routes_for_node(conn, "node-99")?);
        assert_eq!(count_routes_for_node(conn, "node-99")?, 0);
        assert_eq!(first_route_for_node(conn, "node-99")?, None);
        Ok::<_, RouteError>(())
    })
    .unwrap();
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_targeted_route_queries_10k_cluster() {
    use super::super::control::read_routes_for_machines;
    use ferryx_account::relay_routes::list_routes;
    use std::collections::HashSet;

    const NODES: usize = 10;
    const MACHINES: usize = 10_000;
    let (control, _recovery) = start().await;
    for n in 3..=NODES {
        register_node_in(
            control.dir(),
            &format!("node-{n}"),
            &format!("https://node-{n}.relay.test"),
        )
        .unwrap();
    }
    let mut node1_ids = HashSet::new();
    lease_transaction(control.dir(), |tx| {
        for i in 0..MACHINES {
            let machine_id = format!("bench-m-{i:05}");
            let node_id = format!("node-{}", (i % NODES) + 1);
            if node_id == "node-1" {
                node1_ids.insert(machine_id.clone());
            }
            tx.execute(
                "INSERT INTO machine_routes (machine_id, node_id, route_epoch, updated_at) \
                 VALUES (?1, ?2, ?3, 1)",
                params![machine_id, node_id, (i + 100) as i64],
            )
            .map_err(|e| RouteError::Store(e.to_string()))?;
        }
        Ok::<_, RouteError>(())
    })
    .unwrap();

    lease_read(control.dir(), |conn| {
        let t0 = Instant::now();
        let baseline: HashMap<String, _> = list_routes(conn)?
            .into_iter()
            .filter(|r| node1_ids.contains(&r.machine_id))
            .map(|r| (r.machine_id.clone(), r))
            .collect();
        let base_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let targeted = read_routes_for_machines(conn, &node1_ids)?;
        let targeted_ms = t1.elapsed().as_secs_f64() * 1000.0;

        let t2 = Instant::now();
        let first = first_route_for_node(conn, "node-1")?;
        let first_ms = t2.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(targeted.len(), baseline.len());
        assert!(first.is_some());
        println!(
            "10WH_BENCH control_read_routes_10k machines={} node_machines={} baseline_ms={:.3} targeted_ms={:.3} first_route_ms={:.3}",
            MACHINES,
            node1_ids.len(),
            base_ms,
            targeted_ms,
            first_ms
        );
        Ok::<_, RouteError>(())
    })
    .unwrap();
}
