use super::*;

fn audit() -> LocalOwnerAudit {
    LocalOwnerAudit {
        audit_id: "audit-1".into(),
        owner_id: "terminal-local-pty:run-1:41".into(),
        owner: json!({"ownerId":"terminal-local-pty:run-1:41", "pid":41,
                "executable":"/ferryx", "processStart":"41:000001", "component":LOCAL_OWNER_COMPONENT}),
        baseline_seq: 0,
        next_seq: 0,
        requests: Vec::new(),
        deliveries: Vec::new(),
        pending: BTreeMap::new(),
        closed: false,
        consumed_controls: HashSet::new(),
        control_acks: HashMap::new(),
        next_command_seq: 1,
    }
}

#[test]
fn packet_preserves_owner_identity_bounds_and_ordered_requests_deliveries() {
    let mut audit = audit();
    audit.record(
        "request",
        "write",
        Some(json!("mutation-1")),
        json!({"bytes":[65]}),
    );
    audit.record(
        "delivery",
        "write",
        Some(json!("mutation-1")),
        json!({"accepted":true}),
    );
    let packet = audit.packet(true, "run-1", "operation-1");
    assert_eq!(packet["auditId"], "audit-1");
    assert_eq!(packet["owner"]["ownerId"], "terminal-local-pty:run-1:41");
    assert_eq!(packet["owner"]["processStart"], "41:000001");
    assert_eq!(packet["baselineSeq"], 0);
    assert_eq!(packet["endSeq"], 2);
    assert_eq!(packet["requests"][0]["seq"], 1);
    assert_eq!(packet["requests"][0]["mutationId"], "mutation-1");
    assert_eq!(packet["requests"][0]["payload"]["bytes"], json!([65]));
    assert_eq!(packet["deliveries"][0]["seq"], 2);
    assert_eq!(packet["runId"], "run-1");
    assert_eq!(packet["operationId"], "operation-1");
}

#[test]
fn open_baseline_excludes_open_handshake_from_owner_interval() {
    let mut audit = audit();
    audit.record("request", "close", None, json!({}));
    let packet = audit.packet(true, "run-1", "operation-1");
    assert_eq!(packet["baselineSeq"], 0);
    assert_eq!(packet["endSeq"], 1);
    assert_eq!(packet["requests"][0]["seq"], 1);
}

#[test]
fn consumed_control_id_is_idempotent_and_does_not_reset_sequence() {
    let mut audit = audit();
    assert!(audit.accept_control("open-1", 1));
    audit.record(
        "request",
        "write",
        Some(json!("mutation-1")),
        json!({"bytes":[65]}),
    );
    let end = audit.next_seq;
    assert!(!audit.accept_control("open-1", 1));
    assert!(!audit.accept_control("stale-0", 1));
    assert!(audit.accept_control("read-2", 2));
    assert_eq!(audit.next_seq, end);
    assert_eq!(audit.audit_id, "audit-1");
}

#[test]
fn control_sequence_rejects_out_of_order_command() {
    let mut audit = audit();
    assert!(audit.accept_control("open-1", 1));
    assert!(!audit.accept_control("close-3", 3));
    assert!(audit.accept_control("read-2", 2));
    assert!(audit.accept_control("close-3", 3));
}

#[test]
fn completed_close_is_immutable_and_repeated_close_cannot_advance_sequence() {
    let mut audit = audit();
    assert!(audit.accept_control("open", 1));
    audit.record("request", "write", Some(json!("m1")), json!({}));
    audit.record("delivery", "write", Some(json!("m1")), json!({}));
    audit.closed = true;
    let completed = audit.packet(true, "run-1", "operation-1");
    assert!(!audit.accept_control("close-retry", 2));
    assert_eq!(audit.packet(true, "run-1", "operation-1"), completed);
}

#[test]
fn close_is_incomplete_until_every_request_has_successful_delivery() {
    let mut audit = audit();
    audit.pending.insert(
        "session:inc:write".into(),
        OwnedProcessIdentity {
            pid: 41,
            incarnation: "inc".into(),
            executable: "/shell".into(),
            process_start: "41:1".into(),
        },
    );
    let close = audit.packet(audit.pending.is_empty(), "run-1", "operation-1");
    assert_eq!(close["complete"], false);
    audit.pending.clear();
    assert_eq!(
        audit.packet(audit.pending.is_empty(), "run-1", "operation-1")["complete"],
        true
    );
}

#[test]
fn lifecycle_record_retains_child_process_identity_fields() {
    let identity = OwnedProcessIdentity {
        pid: 41,
        incarnation: "inc-2".into(),
        executable: "/bin/sh".into(),
        process_start: "41:000002".into(),
    };
    assert_eq!(identity.pid, 41);
    assert_eq!(identity.executable, "/bin/sh");
    assert_eq!(identity.process_start, "41:000002");
    assert_eq!(identity.incarnation, "inc-2");
}

#[test]
fn concurrent_same_session_mutations_have_distinct_owner_sequences() {
    let mut audit = audit();
    let identity = OwnedProcessIdentity {
        pid: 41,
        incarnation: "inc".into(),
        executable: "/shell".into(),
        process_start: "41:1".into(),
    };
    let id1 = format!("session:inc:write:{:020}", audit.next_seq + 1);
    audit.pending.insert(id1.clone(), identity.clone());
    audit.record(
        "request",
        "write",
        Some(json!(id1)),
        json!({"sessionId":"session","incarnation":"inc"}),
    );
    let id2 = format!("session:inc:write:{:020}", audit.next_seq + 1);
    audit.pending.insert(id2.clone(), identity);
    audit.record(
        "request",
        "write",
        Some(json!(id2)),
        json!({"sessionId":"session","incarnation":"inc"}),
    );
    assert_eq!(audit.pending.len(), 2);
    assert_eq!(audit.requests[0]["seq"], 1);
    assert_eq!(audit.requests[1]["seq"], 2);
}

#[test]
fn delivery_correlation_is_not_guessed_when_multiple_mutations_are_pending() {
    let mut audit = audit();
    for seq in [1, 2] {
        audit.pending.insert(
            format!("session:inc:write:{seq:020}"),
            OwnedProcessIdentity {
                pid: 41,
                incarnation: "inc".into(),
                executable: "/shell".into(),
                process_start: "41:1".into(),
            },
        );
    }
    assert_eq!(audit.pending_mutation_for("session", "inc", "write"), None);
    audit
        .pending
        .remove("session:inc:write:00000000000000000001");
    assert_eq!(
        audit
            .pending_mutation_for("session", "inc", "write")
            .as_deref(),
        Some("session:inc:write:00000000000000000002")
    );
}

#[test]
fn operation_event_carries_exact_identity_at_top_level() {
    let mut audit = audit();
    audit.record("request", "signal", None, json!({"sessionId":"s-1", "incarnation":"inc-1",
            "pid":41, "executable":"/bin/sh", "processStart":"41:1", "runId":"run-1", "operationId":"op-1"}));
    let row = &audit.requests[0];
    assert_eq!(row["sessionId"], "s-1");
    assert_eq!(row["incarnation"], "inc-1");
    assert_eq!(row["pid"], 41);
    assert_eq!(row["runId"], "run-1");
    assert_eq!(row["operationId"], "op-1");
}

#[test]
fn lifecycle_tokens_pair_out_of_order_success_and_retain_failed_request() {
    let mut audit = audit();
    let identity = OwnedProcessIdentity {
        pid: 41,
        incarnation: "inc".into(),
        executable: "/shell".into(),
        process_start: "41:1".into(),
    };
    let first = audit
        .record_lifecycle(
            "s",
            "inc",
            "write",
            "request",
            json!({"bytes":[1]}),
            Some(identity.clone()),
            Ok(()),
        )
        .unwrap();
    let second = audit
        .record_lifecycle(
            "s",
            "inc",
            "write",
            "request",
            json!({"bytes":[2]}),
            Some(identity.clone()),
            Ok(()),
        )
        .unwrap();
    audit.record_lifecycle(
        "s",
        "inc",
        "write",
        "delivery",
        json!({"mutationId":second}),
        Some(identity.clone()),
        Ok(()),
    );
    assert_eq!(audit.deliveries[0]["mutationId"], second);
    assert_eq!(audit.deliveries[0]["payload"]["pid"], 41);
    assert!(audit.pending.contains_key(&first));
    audit.record_lifecycle(
        "s",
        "inc",
        "write",
        "delivery",
        json!({"mutationId":first}),
        Some(identity),
        Err("write failed".into()),
    );
    assert_eq!(audit.deliveries.len(), 1);
    assert_eq!(audit.packet(true, "run-1", "op")["complete"], false);
}

#[test]
fn owner_serialization_matches_roster_and_packet_keys() {
    let owner = LocalOwnerIdentity {
        owner_id: "terminal-local-pty:run-1:41".into(),
        pid: 41,
        executable: "/ferryx".into(),
        process_start: "41:1".into(),
        component: LOCAL_OWNER_COMPONENT.into(),
    };
    let value = serde_json::to_value(owner).unwrap();
    assert_eq!(value["ownerId"], "terminal-local-pty:run-1:41");
    assert_eq!(value["processStart"], "41:1");
    assert!(value.get("owner_id").is_none());
}

#[test]
fn pre_open_identity_reply_preserves_control_correlation_and_owner() {
    let request =
        json!({"runId":"run-1", "operationId":"op-1", "commandId":"identity-1", "commandSeq":1});
    let owner = LocalOwnerIdentity {
        owner_id: "terminal-local-pty:run-1:41".into(),
        pid: 41,
        executable: "/ferryx".into(),
        process_start: "41:1".into(),
        component: LOCAL_OWNER_COMPONENT.into(),
    };
    let ack = local_owner_identity_ack(&request, Some(owner));
    for key in ["runId", "operationId", "commandId", "commandSeq"] {
        assert_eq!(ack[key], request[key]);
    }
    assert_eq!(ack["accepted"], true);
    assert_eq!(ack["owner"]["pid"], 41);
    assert_eq!(ack["owner"]["processStart"], "41:1");
    assert_eq!(local_owner_identity_ack(&request, None)["accepted"], false);
}

#[test]
fn create_then_signal_and_close_preserve_captured_child_identity() {
    let mut audit = audit();
    let identity = OwnedProcessIdentity {
        pid: 42,
        incarnation: "inc".into(),
        executable: "/shell".into(),
        process_start: "42:2".into(),
    };
    let create = audit.record_create_request("s", "inc").unwrap();
    assert!(audit.requests[0]["payload"]["pid"].is_null());
    assert_eq!(audit.packet(true, "run-1", "op")["complete"], false);
    audit.record_lifecycle(
        "s",
        "inc",
        "create",
        "delivery",
        json!({"mutationId":create}),
        Some(identity.clone()),
        Ok(()),
    );
    for operation in ["signal", "kill", "close"] {
        let token = audit
            .record_lifecycle(
                "s",
                "inc",
                operation,
                "request",
                json!({}),
                Some(identity.clone()),
                Ok(()),
            )
            .unwrap();
        audit.record_lifecycle(
            "s",
            "inc",
            operation,
            "delivery",
            json!({"mutationId":token}),
            None,
            Ok(()),
        );
        let delivery = audit.deliveries.last().unwrap();
        assert_eq!(delivery["pid"], 41);
        assert_eq!(delivery["payload"]["pid"], 42);
        assert_eq!(delivery["payload"]["processStart"], "42:2");
        assert_eq!(delivery["incarnation"], "inc");
    }
    assert_eq!(audit.packet(true, "run-1", "op")["complete"], true);
}
