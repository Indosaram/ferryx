use super::*;
use serde_json::{json, Value};

fn wire<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

fn route() -> MachineRouteRecord {
    MachineRouteRecord {
        machine_id: "m1".into(),
        node_id: "node-1".into(),
        route_epoch: 7,
        updated_at: 1,
        node_origin: Some("https://node-1.relay.test".into()),
    }
}

fn change(revision: u64) -> NodeEvent {
    NodeEvent::NodeState {
        revision,
        state: NodeState::Draining,
    }
}

fn snapshot_at(feed_id: &str, revision: u64) -> SnapshotAnswer {
    SnapshotAnswer {
        feed_id: feed_id.into(),
        revision,
        state: NodeState::Active,
        machines: Vec::new(),
        revoked_sessions: Vec::new(),
    }
}

#[test]
fn a_revision_gap_or_another_feed_asks_for_a_snapshot() {
    let mut cursor = FeedCursor::at(&snapshot_at("feed-a", 4));
    assert_eq!(cursor.step(&change(4)), FeedStep::Covered);
    assert_eq!(cursor.step(&change(5)), FeedStep::Apply);
    assert_eq!(
        cursor.step(&NodeEvent::Alive { revision: 5 }),
        FeedStep::Covered
    );

    // Revision 6 was lost. The cursor stays behind until a snapshot, whatever comes next.
    assert_eq!(
        cursor.step(&NodeEvent::Alive { revision: 6 }),
        FeedStep::Gap
    );
    assert_eq!(cursor.step(&change(7)), FeedStep::Gap);
    assert_eq!(cursor.step(&change(8)), FeedStep::Gap);

    let mut cursor = FeedCursor::at(&snapshot_at("feed-a", 8));
    assert_eq!(cursor.step(&change(9)), FeedStep::Apply);
    let hello = |feed_id: &str, revision| NodeEvent::Hello {
        feed_id: feed_id.into(),
        revision,
    };
    assert_eq!(cursor.step(&hello("feed-a", 9)), FeedStep::Covered);
    assert_eq!(cursor.step(&hello("feed-a", 10)), FeedStep::Gap);
    // Control restarted: its counter starts again below the cursor.
    assert_eq!(cursor.step(&hello("feed-b", 0)), FeedStep::Gap);
}

#[test]
fn the_wire_form_is_the_documented_one() {
    let refusal = AccountRefusal {
        status: 402,
        code: "REMOTE_SUSPENDED".into(),
        message: "stopped".into(),
        details: Some(Box::new(json!({ "plan": "free" }))),
    };
    let request: AuthorizeRequest = serde_json::from_value(json!({
        "kind": "caller", "bearer": "session-token", "machineId": "m1"
    }))
    .unwrap();
    assert!(matches!(request, AuthorizeRequest::Caller(ref caller) if caller.machine_id == "m1"));
    assert_eq!(
        wire(&NodeAnswer::Ok(AuthorizeAnswer::Session {
            user_id: "u1".into(),
            ends_in_secs: Some(60),
        })),
        json!({ "result": "ok", "value": { "kind": "session", "userId": "u1", "endsInSecs": 60 } })
    );
    let refused: NodeAnswer<AuthorizeAnswer> = NodeAnswer::Refused(refusal.clone());
    let refused_wire = json!({ "result": "refused", "value": {
        "status": 402, "code": "REMOTE_SUSPENDED", "message": "stopped", "details": { "plan": "free" }
    } });
    assert_eq!(wire(&refused), refused_wire);
    assert_eq!(
        serde_json::from_value::<NodeAnswer<AuthorizeAnswer>>(refused_wire).unwrap(),
        refused
    );
    assert_eq!(
        wire(&NodeAnswer::Ok(())),
        json!({ "result": "ok", "value": null })
    );

    let event = NodeEvent::Machine {
        revision: 13,
        standing: MachineStanding {
            machine_id: "m1".into(),
            enrollment_id: Some("e1".into()),
            access: MachineAccess::Suspended(refusal),
            route: Some(route()),
        },
    };
    let event_wire = json!({ "type": "machine", "revision": 13, "standing": {
        "machineId": "m1",
        "enrollmentId": "e1",
        "access": {
            "state": "suspended", "status": 402, "code": "REMOTE_SUSPENDED",
            "message": "stopped", "details": { "plan": "free" }
        },
        "route": {
            "machineId": "m1", "nodeId": "node-1", "routeEpoch": 7, "updatedAt": 1,
            "nodeOrigin": "https://node-1.relay.test"
        }
    } });
    assert_eq!(wire(&event), event_wire);
    assert_eq!(
        serde_json::from_value::<NodeEvent>(event_wire).unwrap(),
        event
    );
    assert_eq!(
        wire(&NodeEvent::NodeState {
            revision: 15,
            state: NodeState::Draining
        }),
        json!({ "type": "nodeState", "revision": 15, "state": "draining" })
    );
}

#[test]
fn a_heartbeat_from_before_the_session_count_is_understood() {
    let request: HeartbeatRequest = serde_json::from_value(json!({ "lost": [] })).unwrap();
    assert_eq!(request, HeartbeatRequest::default());
    assert_eq!(wire(&request), json!({ "lost": [] }));
    let counted = HeartbeatRequest {
        open_sessions: Some(3),
        ..request
    };
    assert_eq!(wire(&counted), json!({ "lost": [], "openSessions": 3 }));
}

#[test]
fn a_logged_request_never_shows_the_bearer() {
    let request = AuthorizeRequest::Caller(AuthorizeCallerRequest {
        bearer: Some("super-secret-session".into()),
        machine_id: "m1".into(),
    });
    let logged = format!("{request:?}");
    assert!(!logged.contains("super-secret-session"), "{logged}");
    assert!(
        logged.contains("[REDACTED]") && logged.contains("m1"),
        "{logged}"
    );
    assert_eq!(wire(&request)["bearer"], "super-secret-session");
}
