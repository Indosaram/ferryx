use super::*;
use crate::daemon::protocol::DaemonSessionDetailsParams;

fn identity() -> SplitIdentity {
    SplitIdentity {
        request_id: "req-1".into(),
        origin_epoch: "4".into(),
        expires_at_unix_ms: 1_700_000_000_000,
    }
}

fn prepared() -> PreparedLocalSplit {
    PreparedLocalSplit {
        identity: identity(),
        workspace_id: "ws-1".into(),
        worktree: None,
        cwd: "/repo".into(),
        shell: None,
        cols: 80,
        rows: 24,
    }
}

fn session_details() -> DaemonSessionDetails {
    let mut details = DaemonSessionDetails::new(DaemonSessionDetailsParams {
        session_id: "session-1".into(),
        workspace_id: Some("ws-1".into()),
        worktree: None,
        cwd: Some("/repo".into()),
        cols: 80,
        rows: 24,
        running: true,
        start_sequence: None,
        end_sequence: None,
        last_output_age_ms: None,
        suspended: false,
    });
    details.incarnation = Some("inc-1".into());
    details
}

fn binding() -> PaneAttachTuple {
    PaneAttachTuple {
        backend_session_id: "session-1".into(),
        incarnation: Some("inc-1".into()),
        daemon_epoch: "7".into(),
        frontend_session_id: "front-1".into(),
        pane_identity: "pane-1".into(),
        binding_key: "session-1:7:0:".into(),
        attempt_generation: 2,
    }
}

fn attempt() -> SplitAttachAttempt {
    SplitAttachAttempt {
        identity: identity(),
        frontend_session_id: "front-1".into(),
        generation: 2,
        remaining_ms: 3_500,
    }
}

#[test]
fn split_create_payload_carries_the_authoritative_identity() {
    let recorded = RecordedSplit {
        identity: identity(),
        workspace_id: "ws-1".into(),
        source_backend_session_id: Some("session-source".into()),
        prepared_at_ms: 1_700_000_000_100,
        owned_session_id: Some("session-1".into()),
        created_at_ms: Some(1_700_000_000_200),
    };
    let payload = split_create_payload(
        &prepared(),
        "session-1",
        7,
        &session_details(),
        Some(&recorded),
    );
    assert_eq!(payload["stage"], json!(SPLIT_CREATE));
    assert_eq!(payload["backendSessionId"], json!("session-1"));
    assert_eq!(payload["incarnation"], json!("inc-1"));
    assert_eq!(payload["daemonEpoch"], json!("7"));
    assert_eq!(payload["requestId"], json!("req-1"));
    assert_eq!(payload["originEpoch"], json!("4"));
    assert_eq!(payload["sourceBackendSessionId"], json!("session-source"));
}

#[test]
fn attach_hold_failure_is_actionable_and_keeps_the_same_id() {
    let payload = attach_hold_payload(
        "session-1",
        &binding(),
        &attempt(),
        STAGE_ATTACH_OR_LISTENER_MAX_MS,
        true,
        ReleaseOutcome::DeadlineExceeded.as_str(),
        Some(true),
    );
    assert_eq!(payload["actionable"], json!(true));
    assert_eq!(payload["retryMustReuseId"], json!(true));
    assert_eq!(payload["backendSessionId"], json!("session-1"));
    assert_eq!(payload["incarnation"], json!("inc-1"));
    assert_eq!(payload["attemptGeneration"], json!(2));
    assert_eq!(payload["releaseOutcome"], json!("deadline-exceeded"));
    assert_eq!(payload["backendSessionStillAlive"], json!(true));
}

#[test]
fn attach_hold_release_is_not_reported_as_a_failure() {
    let payload = attach_hold_payload(
        "session-1",
        &binding(),
        &attempt(),
        STAGE_ATTACH_OR_LISTENER_MAX_MS,
        false,
        ReleaseOutcome::Released.as_str(),
        None,
    );
    assert_eq!(payload["actionable"], json!(false));
    assert_eq!(payload["releaseOutcome"], json!("released"));
}

#[test]
fn cancel_cleanup_is_authoritative_only_on_real_evidence() {
    assert!(cleanup_is_authoritative(true, Some(true), Some(true)));
    assert!(cleanup_is_authoritative(true, None, Some(true)));
    assert!(cleanup_is_authoritative(true, Some(true), None));
    assert!(!cleanup_is_authoritative(false, Some(true), Some(true)));
    assert!(!cleanup_is_authoritative(true, Some(false), Some(true)));
    assert!(!cleanup_is_authoritative(true, Some(true), Some(false)));
}

#[test]
fn cancel_ack_payload_reports_the_runner_contract_fields() {
    let record = RecordedSplit {
        identity: identity(),
        workspace_id: "ws-1".into(),
        source_backend_session_id: Some("session-source".into()),
        prepared_at_ms: 1_700_000_000_100,
        owned_session_id: Some("session-1".into()),
        created_at_ms: Some(1_700_000_000_200),
    };
    let payload = cancel_ack_payload(
        &record,
        "while-creating",
        false,
        120,
        Some(8),
        "cancelled",
        Some("cancelled"),
        Some(true),
        Some(true),
    );
    assert!(payload["cancelAckMs"].as_u64().is_some());
    assert_eq!(payload["timerDispatchLatencyMs"], json!(8));
    assert_eq!(payload["cleanupReceipt"]["authoritative"], json!(true));
    assert_eq!(payload["createdIdRequired"], json!(false));
    assert_eq!(
        payload["cleanupReceipt"]["ownedCreationRemoved"],
        json!(true)
    );
    assert_eq!(payload["cleanupReceipt"]["sourceStillPresent"], json!(true));
}

#[test]
fn cancel_ack_refuses_authority_without_a_cancelled_operation() {
    let record = RecordedSplit {
        identity: identity(),
        workspace_id: "ws-1".into(),
        source_backend_session_id: None,
        prepared_at_ms: 0,
        owned_session_id: None,
        created_at_ms: None,
    };
    let payload = cancel_ack_payload(
        &record,
        "before-create",
        false,
        90,
        None,
        "created",
        Some("created"),
        None,
        None,
    );
    assert_eq!(payload["cleanupReceipt"]["authoritative"], json!(false));
    assert_eq!(payload["createdIdRequired"], json!(false));
}

#[test]
fn rfc3339_controls_are_parsed_to_milliseconds() {
    assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00.000Z"), Some(0));
    assert_eq!(
        parse_rfc3339_ms("2000-01-01T00:00:00.000Z"),
        Some(946_684_800_000)
    );
    let earlier = parse_rfc3339_ms("2026-10-03T00:00:00.000Z").unwrap();
    let later = parse_rfc3339_ms("2026-10-03T00:00:01.000Z").unwrap();
    assert_eq!(later - earlier, 1_000);
    assert_eq!(parse_rfc3339_ms("not-a-timestamp"), None);
    assert_eq!(parse_rfc3339_ms("2026-13-03T00:00:00.000Z"), None);
}

#[test]
fn control_files_are_read_only_for_this_run() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{SPLIT_CANCEL}.arm.json")),
        serde_json::to_vec(&json!({
            "name": SPLIT_CANCEL,
            "runId": "qa-run-gui",
            "operationId": "op-1",
            "deadlineMs": 2_000,
        }))
        .unwrap(),
    )
    .unwrap();
    let channel = QaBarrierChannel::new(dir.clone(), "qa-run-gui".into());
    channel.scan_and_ack_arms();
    std::fs::write(
        dir.join(format!("{SPLIT_CANCEL}.request.json")),
        serde_json::to_vec(&json!({
            "name": SPLIT_CANCEL,
            "runId": "qa-run-OTHER",
            "operationId": "op-1",
            "phase": "while-creating",
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(read_control_in(&dir, SPLIT_CANCEL, &channel).is_none());
    std::fs::write(
        dir.join(format!("{SPLIT_CANCEL}.request.json")),
        serde_json::to_vec(&json!({
            "name": SPLIT_CANCEL,
            "runId": "qa-run-gui",
            "operationId": "op-OTHER",
            "phase": "while-creating",
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(read_control_in(&dir, SPLIT_CANCEL, &channel).is_none());
    std::fs::write(
        dir.join(format!("{SPLIT_CANCEL}.request.json")),
        serde_json::to_vec(&json!({
            "name": SPLIT_CANCEL,
            "runId": "qa-run-gui",
            "operationId": "op-1",
            "phase": "while-creating",
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(read_control_in(&dir, SPLIT_CANCEL, &channel).is_some());
}

fn retry_control() -> Value {
    // Verbatim shape of the runner's `retry` control
    // (`runSplitAttachStallScenario`, split-scenarios.mjs:150-160).
    json!({
        "name": RETRY,
        "runId": "qa-run-gui",
        "operationId": "op-1",
        "issuedAt": "2026-10-04T00:00:00.000Z",
        "backendSessionId": "session-1",
        "incarnation": "inc-1",
        "daemonEpoch": "7",
        "attemptGeneration": 2,
        "clientRequestId": "req-1",
    })
}

fn recorded_split() -> RecordedSplit {
    RecordedSplit {
        identity: identity(),
        workspace_id: "ws-1".into(),
        source_backend_session_id: Some("session-source".into()),
        prepared_at_ms: 1_700_000_000_100,
        owned_session_id: Some("session-1".into()),
        created_at_ms: Some(1_700_000_000_200),
    }
}

fn recorded_attempt() -> RecordedAttempt {
    RecordedAttempt {
        incarnation: Some("inc-1".into()),
        attempt_generation: 1,
    }
}

#[test]
fn retry_command_parses_the_runner_field_names() {
    let command = RetryCommand::parse(&retry_control()).expect("runner control parses");
    assert_eq!(command.backend_session_id, "session-1");
    assert_eq!(command.incarnation.as_deref(), Some("inc-1"));
    assert_eq!(command.daemon_epoch.as_deref(), Some("7"));
    assert_eq!(command.attempt_generation, 2);
    assert_eq!(command.client_request_id.as_deref(), Some("req-1"));

    // The runner sends `null` for the optional identity fields; a null is
    // absent, never an empty string that could match something.
    let mut nulls = retry_control();
    nulls["incarnation"] = Value::Null;
    nulls["daemonEpoch"] = Value::Null;
    nulls["clientRequestId"] = Value::Null;
    let command = RetryCommand::parse(&nulls).expect("nulls are absent fields");
    assert_eq!(command.incarnation, None);
    assert_eq!(command.daemon_epoch, None);
    assert_eq!(command.client_request_id, None);
}

#[test]
fn retry_command_refuses_identity_it_cannot_name() {
    let mut wildcard = retry_control();
    wildcard["backendSessionId"] = json!("*");
    assert!(RetryCommand::parse(&wildcard).is_err());
    let mut missing = retry_control();
    missing["backendSessionId"] = json!("   ");
    assert!(RetryCommand::parse(&missing).is_err());
    let mut unnumbered = retry_control();
    unnumbered["attemptGeneration"] = json!("2");
    assert!(RetryCommand::parse(&unnumbered).is_err());
}

#[test]
fn retry_fence_retains_identity_and_advances_only_the_generation() {
    let record = recorded_split();
    let attempt = recorded_attempt();
    let command = RetryCommand::parse(&retry_control()).unwrap();
    assert!(retry_fence(&command, &record, Some(&attempt)).is_ok());

    // A retry that re-uses the generation the product already bound is not
    // a new attempt.
    let mut stale = command.clone();
    stale.attempt_generation = 1;
    assert!(retry_fence(&stale, &record, Some(&attempt)).is_err());

    // Neither the request identity, the backend session, nor the
    // incarnation may change under the same retry.
    let mut other_request = command.clone();
    other_request.client_request_id = Some("req-2".into());
    assert!(retry_fence(&other_request, &record, Some(&attempt)).is_err());
    let mut other_backend = command.clone();
    other_backend.backend_session_id = "session-2".into();
    assert!(retry_fence(&other_backend, &record, Some(&attempt)).is_err());
    let mut other_incarnation = command.clone();
    other_incarnation.incarnation = Some("inc-2".into());
    assert!(retry_fence(&other_incarnation, &record, Some(&attempt)).is_err());

    // With no recorded attempt yet, the fence cannot invent a previous
    // generation and must not refuse the retry.
    assert!(retry_fence(&command, &record, None).is_ok());
}

#[test]
fn retry_payload_reports_the_real_retry_settlement() {
    let command = RetryCommand::parse(&retry_control()).unwrap();
    let record = recorded_split();
    let attempt = recorded_attempt();
    let details = session_details();
    let payload = retry_payload(
        &command,
        &record,
        Some(&attempt),
        "reattached",
        None,
        Some("created"),
        Some(&details),
        Some(9),
        Some((Some(1), Some(4))),
    );
    assert_eq!(payload["stage"], json!(RETRY));
    assert_eq!(payload["outcome"], json!("reattached"));
    assert_eq!(payload["retryMustReuseId"], json!(true));
    assert_eq!(payload["backendSessionId"], json!("session-1"));
    assert_eq!(payload["incarnation"], json!("inc-1"));
    assert_eq!(payload["daemonEpoch"], json!("7"));
    assert_eq!(payload["attemptGeneration"], json!(2));
    assert_eq!(payload["previousAttemptGeneration"], json!(1));
    assert_eq!(payload["requestId"], json!("req-1"));
    assert_eq!(payload["clientRequestId"], json!("req-1"));
    assert_eq!(payload["originEpoch"], json!("4"));
    assert_eq!(payload["statusOperationState"], json!("created"));
    assert_eq!(payload["attachEpoch"], json!("9"));
    assert_eq!(payload["historyStartSequence"], json!("1"));
    assert_eq!(payload["historyEndSequence"], json!("4"));
    assert_eq!(payload["refusalReason"], Value::Null);

    // A refusal carries the reason and none of the values it cannot prove.
    let refused = retry_payload(
        &command,
        &record,
        Some(&attempt),
        "refused",
        Some("retry must advance attemptGeneration beyond the bound 1, got 1"),
        None,
        None,
        None,
        None,
    );
    assert_eq!(refused["outcome"], json!("refused"));
    assert_eq!(
        refused["refusalReason"],
        json!("retry must advance attemptGeneration beyond the bound 1, got 1")
    );
    assert_eq!(refused["attachEpoch"], Value::Null);
    assert_eq!(refused["historyEndSequence"], Value::Null);
    assert_eq!(refused["statusOperationState"], Value::Null);
}

#[test]
fn concurrent_batch_plan_is_bounded_and_pairs_duplicates_with_conflicts() {
    let plan = batch_plan(16, true, 80, 24);
    // Four ordered waves: two duplicate waves on one identity, then the
    // conflicting identity's base fingerprint, then its conflicting one.
    let sizes: Vec<u64> = plan.iter().map(|wave| wave.requests).collect();
    assert_eq!(sizes, vec![4, 4, 4, 4]);
    assert_eq!(plan.iter().map(|wave| wave.requests).sum::<u64>(), 16);
    let duplicate_waves: Vec<&BatchWave> = plan
        .iter()
        .filter(|wave| wave.kind == BatchRequestKind::Duplicate)
        .collect();
    let conflict_waves: Vec<&BatchWave> = plan
        .iter()
        .filter(|wave| wave.kind == BatchRequestKind::Conflict)
        .collect();
    assert_eq!(duplicate_waves.len(), 2);
    assert_eq!(conflict_waves.len(), 2);
    // One durable identity per kind: the duplicates share the request the
    // record already owns, the conflicts share the other one.
    assert!(duplicate_waves
        .iter()
        .all(|wave| wave.request_id == duplicate_waves[0].request_id));
    assert!(conflict_waves
        .iter()
        .all(|wave| wave.request_id == conflict_waves[0].request_id));
    assert_ne!(duplicate_waves[0].request_id, conflict_waves[0].request_id);
    assert!(duplicate_waves[0]
        .request_id
        .starts_with(BATCH_REQUEST_PREFIX));
    assert!(conflict_waves[0]
        .request_id
        .starts_with(BATCH_REQUEST_PREFIX));
    // The conflicting wave really carries a different fingerprint, and it
    // runs AFTER the base fingerprint of its own identity is durable.
    assert_eq!(conflict_waves[0].cols, 80);
    assert_eq!(conflict_waves[1].cols, 81);
    let base_index = plan
        .iter()
        .position(|wave| wave.kind == BatchRequestKind::Conflict && wave.cols == 80)
        .expect("the base conflict wave exists");
    let conflicting_index = plan
        .iter()
        .position(|wave| wave.kind == BatchRequestKind::Conflict && wave.cols == 81)
        .expect("the conflicting wave exists");
    assert!(
        base_index < conflicting_index,
        "the conflicting fingerprint must be offered after the base one"
    );
    // The control's count is capped, and the widest wave bounds the load.
    let capped = batch_plan(4_000, true, 80, 24);
    assert_eq!(
        capped.iter().map(|wave| wave.requests).sum::<u64>(),
        BATCH_REQUEST_CAP
    );
    assert!(capped.iter().all(|wave| wave.requests <= BATCH_REQUEST_CAP));
    assert_eq!(
        batch_plan(0, true, 80, 24)
            .iter()
            .map(|wave| wave.requests)
            .sum::<u64>(),
        1
    );
    // A count with no conflict pairs stays duplicate-only, and its second
    // wave can only be answered from the first wave's record.
    let duplicates_only = batch_plan(3, false, 80, 24);
    assert!(duplicates_only
        .iter()
        .all(|wave| wave.kind == BatchRequestKind::Duplicate));
    assert_eq!(
        duplicates_only
            .iter()
            .map(|wave| wave.requests)
            .sum::<u64>(),
        3
    );
    assert!(duplicates_only.len() >= 2);
    // Geometry at the type's edge never overflows into a panic.
    let edge = batch_plan(4, true, u16::MAX, 24);
    assert!(edge
        .iter()
        .all(|wave| wave.cols == u16::MAX || wave.cols == u16::MAX - 1));
}

#[test]
fn concurrent_batch_payload_claims_only_evidence_backed_idempotency() {
    let settled =
        |request_id: &str, kind: BatchRequestKind, session_id: Option<&str>| BatchOutcome {
            request_id: request_id.into(),
            kind,
            outcome: "settled",
            session_id: session_id.map(str::to_string),
            error_code: None,
            error_message: None,
        };
    let duplicate_id = format!("{BATCH_REQUEST_PREFIX}-duplicate");
    let conflict_id = format!("{BATCH_REQUEST_PREFIX}-conflict");
    let request_ids = vec![duplicate_id.clone(), conflict_id.clone()];
    let plan = batch_plan(16, true, 80, 24);

    // A single request can never prove that a duplicate was answered from
    // an existing record.
    let single = vec![settled(
        &duplicate_id,
        BatchRequestKind::Duplicate,
        Some("session-1"),
    )];
    let payload = batch_payload(
        16,
        true,
        "ws-1",
        &request_ids,
        &plan,
        &single,
        &["session-1".into()],
        &[],
        Some(true),
        None,
    );
    assert_eq!(payload["stage"], json!(SPLIT_CONCURRENT_BATCH));
    assert_eq!(payload["requestedCount"], json!(16));
    assert_eq!(payload["plannedRequests"], json!(16));
    assert_eq!(payload["boundedRequestCap"], json!(BATCH_REQUEST_CAP));
    assert_eq!(payload["waveCount"], json!(4));
    assert_eq!(payload["boundedConcurrency"], json!(4));
    assert_eq!(payload["duplicateAnsweredFromRecord"], json!(false));
    assert_eq!(payload["conflictRejected"], json!(0));
    assert_eq!(payload["cleanupVerified"], json!(true));

    // Two duplicate requests answered by ONE session id is the evidence.
    let mut outcomes = vec![
        settled(
            &duplicate_id,
            BatchRequestKind::Duplicate,
            Some("session-1"),
        ),
        settled(
            &duplicate_id,
            BatchRequestKind::Duplicate,
            Some("session-1"),
        ),
        BatchOutcome {
            request_id: conflict_id.clone(),
            kind: BatchRequestKind::Conflict,
            outcome: "rejected",
            session_id: None,
            error_code: Some("SpawnRequestConflict".into()),
            error_message: Some(
                "Split request identity was reused with different parameters".into(),
            ),
        },
    ];
    let payload = batch_payload(
        16,
        true,
        "ws-1",
        &request_ids,
        &plan,
        &outcomes,
        &["session-1".into()],
        &["session-1".into()],
        Some(true),
        None,
    );
    assert_eq!(payload["duplicateAnsweredFromRecord"], json!(true));
    assert_eq!(payload["duplicateDistinctSessionIds"], json!(["session-1"]));
    assert_eq!(payload["conflictDistinctSessionIds"], json!([]));
    assert_eq!(payload["conflictRejected"], json!(1));
    assert_eq!(
        payload["conflictRejectionCodes"],
        json!(["SpawnRequestConflict"])
    );
    assert_eq!(payload["closedSessionIds"], json!(["session-1"]));
    assert_eq!(payload["outcomes"][2]["kind"], json!("conflict"));
    assert_eq!(payload["outcomes"][2]["outcome"], json!("rejected"));
    assert_eq!(
        payload["outcomes"][2]["errorCode"],
        json!("SpawnRequestConflict")
    );
    assert_eq!(payload["outcomes"][2]["sessionId"], Value::Null);

    // A second distinct session is a duplicate creation: the payload must
    // report it instead of claiming idempotency.
    outcomes.push(settled(
        &duplicate_id,
        BatchRequestKind::Duplicate,
        Some("session-2"),
    ));
    let payload = batch_payload(
        16,
        true,
        "ws-1",
        &request_ids,
        &plan,
        &outcomes,
        &["session-1".into(), "session-2".into()],
        &[],
        None,
        Some("batch cleanup was not verified"),
    );
    assert_eq!(
        payload["duplicateDistinctSessionIds"],
        json!(["session-1", "session-2"])
    );
    assert_eq!(payload["duplicateAnsweredFromRecord"], json!(false));
    assert_eq!(payload["cleanupVerified"], Value::Null);
    assert_eq!(
        payload["unsettledReason"],
        json!("batch cleanup was not verified")
    );
}

#[test]
fn retry_and_batch_controls_are_read_only_for_this_run() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    let channel = QaBarrierChannel::new(dir.clone(), "qa-run-gui".into());
    // The runner stamps one operation nonce into every arm AND into the
    // private env (`FERRYX_QA_OPERATION_ID`). A channel built by hand has
    // neither, and `read_control` refuses EVERY control while
    // `operation_id()` is `None` - including the correlated control this
    // test expects honored. Establishing the identity from an arm is
    // exactly what the passing sibling
    // `control_files_are_read_only_for_this_run` does.
    std::fs::write(
        dir.join(format!("{RETRY}.arm.json")),
        serde_json::to_vec(&json!({
            "name": RETRY,
            "runId": "qa-run-gui",
            "operationId": "op-1",
            "deadlineMs": 2_000,
        }))
        .unwrap(),
    )
    .unwrap();
    channel.scan_and_ack_arms();
    for name in [RETRY, SPLIT_CONCURRENT_BATCH] {
        std::fs::write(
            dir.join(format!("{name}.request.json")),
            serde_json::to_vec(&json!({
                "name": name,
                "runId": "qa-run-OTHER",
                "operationId": "op-1",
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(read_control_in(&dir, name, &channel).is_none());
        std::fs::write(
            dir.join(format!("{name}.request.json")),
            serde_json::to_vec(&json!({
                "name": name,
                "runId": "qa-run-gui",
                "operationId": "op-1",
                "count": 16,
                "testConflicts": true,
                "backendSessionId": "session-1",
                "attemptGeneration": 2,
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(read_control_in(&dir, name, &channel).is_some());
    }
}
