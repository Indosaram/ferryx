use super::*;

#[test]
fn owned_pty_receipt_requires_exact_spawn_identity() {
    let incomplete = owned_pty_creation_payload("pty-a", Some(42), Some("inc-a"), None);
    assert_eq!(incomplete["pid"], json!(42));
    assert_eq!(incomplete["incarnation"], json!("inc-a"));
    assert_eq!(incomplete["ownershipComplete"], json!(false));
    assert_eq!(incomplete["executable"], Value::Null);
    assert_eq!(incomplete["processStart"], Value::Null);
    let complete = owned_pty_creation_payload(
        "pty-a",
        Some(42),
        Some("inc-a"),
        Some(("/owned/shell", "start-42")),
    );
    assert_eq!(complete["ownershipComplete"], json!(true));
    for (pid, incarnation, identity) in [
        (None, Some("inc-a"), Some(("/owned/shell", "start-42"))),
        (Some(0), Some("inc-a"), Some(("/owned/shell", "start-42"))),
        (Some(42), None, Some(("/owned/shell", "start-42"))),
        (Some(42), Some("inc-a"), Some(("", "start-42"))),
        (Some(42), Some("inc-a"), Some(("/owned/shell", ""))),
    ] {
        assert_eq!(
            owned_pty_creation_payload("pty-a", pid, incarnation, identity)["ownershipComplete"],
            json!(false)
        );
    }
}

fn observation(session_id: &str, sequence: u64) -> MarkerObservation {
    MarkerObservation {
        session_id: session_id.to_string(),
        sequence,
        output: format!("prompt$ printf '{MARKER_TEXT}\\n'\r\n{MARKER_TEXT}\r\n"),
        output_byte_count: 64,
    }
}

#[test]
fn marker_is_detected_across_chunk_boundaries_exactly_once() {
    let mut tracker = MarkerTracker::default();
    assert!(tracker
        .observe_output("pty-a", 7, b"prompt$ printf 'FERRYX_SPLIT_")
        .is_none());
    let occurrence = tracker
        .observe_output("pty-a", 8, b"READY\\n'\r\n")
        .expect("occurrence completes in the second chunk");
    assert_eq!(occurrence.session_id, "pty-a");
    assert_eq!(occurrence.sequence, 8);
    assert!(occurrence.output.contains(MARKER_TEXT));
    assert!(tracker
        .observe_output("pty-a", 9, b"more output\r\n")
        .is_none());
    let second = tracker
        .observe_output("pty-a", 10, format!("{MARKER_TEXT}\r\n").as_bytes())
        .expect("second occurrence");
    assert_eq!(second.sequence, 10);
}

#[test]
fn marker_is_tracked_per_session() {
    let mut tracker = MarkerTracker::default();
    assert!(tracker
        .observe_output("pty-a", 1, b"nothing here")
        .is_none());
    assert!(tracker
        .observe_output("pty-b", 2, format!("{MARKER_TEXT}\n").as_bytes())
        .is_some());
    assert!(tracker
        .observe_output("pty-a", 3, b"still nothing")
        .is_none());
}

#[test]
fn frame_evidence_must_cover_the_occurrence() {
    let mut tracker = MarkerTracker::default();
    tracker.note_frame("pty-a", 5);
    assert!(!tracker.submitted_covering("pty-a", 6));
    assert!(tracker.submitted_covering("pty-a", 5));
    assert!(!tracker.submitted_covering("pty-b", 5));
    tracker.note_frame("pty-a", 9);
    assert_eq!(tracker.submitted_sequence("pty-a"), Some(9));
    assert_eq!(tracker.submitted_sequence("pty-b"), None);
}

#[test]
fn frame_sidecar_reader_honors_only_correlated_records() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    let record = |run_id: &str, operation_id: &str, session_id: &str, covered: u64| {
        format!(
            "{}\n",
            json!({
                "runId": run_id,
                "operationId": operation_id,
                "sessionId": session_id,
                "coveredSequence": covered,
                "producerComponent": "surface-host-gpu-render",
            })
        )
    };
    std::fs::write(
        dir.join(FRAME_SUBMITTED_FILE),
        [
            record("run-a", "op-a", "pty-a", 12),
            record("run-OTHER", "op-a", "pty-a", 99),
            record("run-a", "op-OTHER", "pty-a", 98),
            record("run-a", "op-a", "pty-b", 97),
            record("run-a", "op-a", "pty-a", 13),
            "not json".to_string(),
        ]
        .concat(),
    )
    .unwrap();
    assert_eq!(
        read_frame_submission_in(&dir, "pty-a", "run-a", "op-a"),
        Some(13)
    );
    assert_eq!(
        read_frame_submission_in(&dir, "pty-b", "run-a", "op-a"),
        Some(97)
    );
    assert_eq!(
        read_frame_submission_in(&dir, "pty-c", "run-a", "op-a"),
        None
    );
    assert_eq!(
        read_frame_submission_in(&dir, "pty-a", "run-b", "op-a"),
        None
    );
    assert_eq!(
        read_frame_submission_in(&dir, "pty-a", "run-a", "op-b"),
        None
    );
}

#[test]
fn marker_payload_carries_runner_required_fields() {
    let observation = observation("pty-a", 12);
    let submitted = marker_output_payload(&observation, Some(12), 1, 3);
    assert_eq!(submitted["ptyCreatedCount"], json!(1));
    assert_eq!(submitted["ptyCreatedTotal"], json!(3));
    assert_eq!(submitted["frameSubmitted"], json!(true));
    assert_eq!(submitted["outputSequence"], json!(12));
    assert!(submitted["output"]
        .as_str()
        .is_some_and(|output| output.contains(MARKER_TEXT)));

    let unproven = marker_output_payload(&observation, None, 1, 3);
    assert_eq!(unproven["frameSubmitted"], json!(false));
    assert_eq!(unproven["frameCoveredSequence"], Value::Null);
}

#[test]
fn owned_pty_accounting_counts_creations_per_session() {
    let accounting = OwnedPtyAccounting::default();
    assert_eq!(accounting.creations_for("pty-a"), 0);
    assert_eq!(accounting.record_creation("pty-a"), 1);
    assert_eq!(accounting.record_creation("pty-a"), 2);
    assert_eq!(accounting.record_creation("pty-b"), 1);
    assert_eq!(accounting.created_total(), 3);
    assert_eq!(accounting.creations_for("pty-a"), 2);
}

#[test]
fn suspension_payload_carries_runner_invariants() {
    let owned = OwnedStopOutcome {
        session_id: "pty-owned".into(),
        suspend_pid: 4242,
        resume_pid: 4242,
        incarnation: "inc-1".into(),
        actuated_at_unix_ms: 1_000,
        resumed: true,
        resume_probe_state: "running",
        resume_identity_matches: true,
        verified_actuation_receipt: true,
    };
    let external = ExternalStopOutcome {
        session_id: Some("pty-external".into()),
        pid: Some(777),
        incarnation: Some("inc-ext".into()),
        source: "external",
        probe_state: "stopped",
        auto_resumed: false,
        reason: None,
    };
    let payload = suspension_receipt_payload(&owned, &external);
    assert_eq!(payload["ownedSuspendPid"], payload["ownedResumePid"]);
    assert_eq!(payload["ownedResumed"], json!(true));
    assert_eq!(payload["verifiedActuationReceipt"], json!(true));
    assert_eq!(payload["externallyStoppedProbeState"], json!("stopped"));
    assert_eq!(payload["externallyStoppedAutoResumed"], json!(false));
    assert_eq!(payload["externallyStoppedSource"], json!("external"));
    assert_eq!(
        payload["ownershipClassification"]["owned"],
        json!("ferryx-owned")
    );
    assert_eq!(
        payload["ownershipClassification"]["external"],
        json!("external")
    );
}

#[test]
fn probe_states_map_real_classifications() {
    assert_eq!(
        probe_state_for(Some(SuspensionSource::FerryxOwned)),
        "owned"
    );
    assert_eq!(probe_state_for(Some(SuspensionSource::External)), "stopped");
    assert_eq!(probe_state_for(Some(SuspensionSource::Unknown)), "running");
    assert_eq!(probe_state_for(None), "unobserved");
}

const EOF_TEST_RUN_ID: &str = "qa-run-eof";
const EOF_TEST_OPERATION_ID: &str = "qa-op-eof";

/// The channel's operation nonce comes from an armed barrier, exactly as it
/// does in the runner's own pre-arm/ack sequence.
fn armed_channel(dir: &Path) -> QaBarrierChannel {
    std::fs::write(
        dir.join(format!(
            "{}.arm.json",
            ferryx_foundation::qa_barrier::WRITE_BARRIER
        )),
        serde_json::to_string_pretty(&json!({
            "name": ferryx_foundation::qa_barrier::WRITE_BARRIER,
            "runId": EOF_TEST_RUN_ID,
            "operationId": EOF_TEST_OPERATION_ID,
            "deadlineMs": 5_000,
        }))
        .unwrap(),
    )
    .unwrap();
    let channel = QaBarrierChannel::new(dir.to_path_buf(), EOF_TEST_RUN_ID.to_string());
    channel.scan_and_ack_arms();
    channel
}

fn eof_observation(session_id: &str) -> EofObservation {
    EofObservation {
        session_id: session_id.to_string(),
        stream_closed: true,
        reader_finished: true,
        hub_session_removed: true,
        session_removed_from_registry: true,
        pty_created_for_session_before: 1,
        pty_created_for_session_after: 1,
        pty_created_total_before: 7,
        pty_created_total_after: 7,
        live_sessions_before: 2,
        live_sessions_after: 1,
        eof_latency_ms: 42,
    }
}

// The runner's own field names, verbatim, each carrying the real
// observation it rests on.
#[test]
fn eof_handled_payload_carries_the_runner_fields() {
    let payload = eof_handled_payload(&eof_observation("pty-eof"));
    assert_eq!(payload["eofObserved"], json!(true));
    assert_eq!(payload["newPtyCreated"], json!(false));
    assert_eq!(payload["streamClosed"], json!(true));
    assert_eq!(
        payload["streamClosedReason"],
        json!("hub-subscription-closed")
    );
    assert_eq!(payload["readerFinished"], json!(true));
    assert_eq!(payload["hubSessionRemoved"], json!(true));
    assert_eq!(payload["sessionRemovedFromRegistry"], json!(true));
    assert_eq!(payload["sessionId"], json!("pty-eof"));
    assert_eq!(payload["backendSessionId"], json!("pty-eof"));
    assert_eq!(payload["action"], json!(EOF_ACTION_END_OUTPUT_STREAM));
    assert_eq!(payload["ptyCreatedCount"], json!(1));
    assert_eq!(payload["ptyCreatedTotalBefore"], json!(7));
    assert_eq!(payload["ptyCreatedTotalAfter"], json!(7));
    assert_eq!(payload["liveSessionsBefore"], json!(2));
    assert_eq!(payload["liveSessionsAfter"], json!(1));
    assert_eq!(payload["eofLatencyMs"], json!(42));
    assert_eq!(payload["stage"], json!(EOF_HANDLED_RECEIPT));
    assert_eq!(payload["producerComponent"], json!(EOF_PRODUCER));
    assert!(payload["ptyCreationBaseline"]
        .as_str()
        .is_some_and(|basis| !basis.is_empty()));
}

// An unobserved EOF is never claimed, in either direction.
#[test]
fn eof_handled_payload_never_claims_an_unobserved_eof() {
    let mut stream_open = eof_observation("pty-eof");
    stream_open.stream_closed = false;
    let payload = eof_handled_payload(&stream_open);
    assert_eq!(payload["eofObserved"], json!(false));
    assert_eq!(payload["streamClosedReason"], Value::Null);

    let mut reader_open = eof_observation("pty-eof");
    reader_open.reader_finished = false;
    assert_eq!(
        eof_handled_payload(&reader_open)["eofObserved"],
        json!(false)
    );
}

// `newPtyCreated` is a measurement, not a constant: a replacement under the
// ended session's own id and any other new local PTY both report the truth.
#[test]
fn eof_handled_payload_reports_a_measured_new_pty() {
    let mut replacement = eof_observation("pty-eof");
    replacement.pty_created_for_session_after = 2;
    replacement.pty_created_total_after = 8;
    assert_eq!(
        eof_handled_payload(&replacement)["newPtyCreated"],
        json!(true)
    );

    let mut new_pty = eof_observation("pty-eof");
    new_pty.live_sessions_after = 3;
    assert_eq!(eof_handled_payload(&new_pty)["newPtyCreated"], json!(true));

    let unchanged = eof_handled_payload(&eof_observation("pty-eof"));
    assert_eq!(unchanged["newPtyCreated"], json!(false));
}

// The consumer's whole path against the REAL product: a QA-owned local PTY
// spawned through the production service, a real hub subscription opened
// before the stream ends, the stream really ending, and the receipt the
// runner awaits settled from those observations. The control directory is
// injected, so this mutates no process env and cannot race a neighbour.
#[test]
fn exercise_eof_consumer_settles_from_the_real_stream_end() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    let channel = Arc::new(armed_channel(&dir));
    let mut receipts = channel.subscribe_receipts();
    let service = TerminalService::default();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let command = json!({
        "name": EXERCISE_EOF_COMMAND,
        "runId": EOF_TEST_RUN_ID,
        "operationId": EOF_TEST_OPERATION_ID,
        "issuedAt": "2026-10-04T00:00:00.000Z",
        "action": EOF_ACTION_END_OUTPUT_STREAM,
    });

    let settled = runtime.block_on(async {
        let watcher = tokio::spawn(exercise_eof_watch_in(
            dir.clone(),
            service.clone(),
            Arc::clone(&channel),
        ));
        std::fs::write(
            dir.join(format!("{EXERCISE_EOF_COMMAND}.request.json")),
            serde_json::to_vec(&command).unwrap(),
        )
        .unwrap();
        let settled = tokio::time::timeout(
            Duration::from_secs(30),
            QaBarrierChannel::await_receipt_event(&mut receipts, EOF_HANDLED_RECEIPT, 1),
        )
        .await;
        watcher.abort();
        settled
    });

    let payload = settled.expect("the consumer must settle from the real stream end");
    // The runner's correlation gate (`correlateReceipt`) and its two
    // assertions.
    assert_eq!(payload["runId"], json!(EOF_TEST_RUN_ID));
    assert_eq!(payload["operationId"], json!(EOF_TEST_OPERATION_ID));
    assert_eq!(
        payload["producer"],
        json!(ferryx_foundation::qa_barrier::PRODUCER_ID)
    );
    assert_eq!(payload["eofObserved"], json!(true), "{payload}");
    assert_eq!(payload["newPtyCreated"], json!(false), "{payload}");
    // ... and the observations they rest on, all of them real.
    assert_eq!(payload["streamClosed"], json!(true), "{payload}");
    assert_eq!(payload["readerFinished"], json!(true), "{payload}");
    assert_eq!(payload["hubSessionRemoved"], json!(true), "{payload}");
    assert_eq!(
        payload["sessionRemovedFromRegistry"],
        json!(true),
        "{payload}"
    );
    assert_eq!(payload["ptyCreatedCount"], json!(1), "{payload}");
    assert_eq!(payload["liveSessionsBefore"], json!(1), "{payload}");
    assert_eq!(payload["liveSessionsAfter"], json!(0), "{payload}");
    assert!(payload["eofLatencyMs"].as_u64().is_some(), "{payload}");

    // The ended stream belonged to this lane's own session, and that
    // session is really gone from the daemon afterwards.
    let session_id = payload["sessionId"]
        .as_str()
        .expect("the receipt names the session whose stream it ended");
    assert!(!session_id.is_empty());
    assert!(service.get_session(session_id).is_none());
    assert!(!service.output_hub().has_session(session_id));
}

// A control that does not echo this run's nonces, this operation's nonce or
// this command's own name is never honored.
#[test]
fn eof_control_must_echo_this_run_and_operation() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    let channel = armed_channel(&dir);
    let path = dir.join(format!("{EXERCISE_EOF_COMMAND}.request.json"));
    let write = |run_id: &str, operation_id: &str| {
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "name": EXERCISE_EOF_COMMAND,
                "runId": run_id,
                "operationId": operation_id,
                "action": EOF_ACTION_END_OUTPUT_STREAM,
            }))
            .unwrap(),
        )
        .unwrap();
    };

    write("qa-run-OTHER", EOF_TEST_OPERATION_ID);
    assert!(read_correlated_command(&dir, EXERCISE_EOF_COMMAND, &channel).is_none());
    write(EOF_TEST_RUN_ID, "qa-op-OTHER");
    assert!(read_correlated_command(&dir, EXERCISE_EOF_COMMAND, &channel).is_none());
    std::fs::write(
        dir.join(format!("{SUSPENSION_CHECK_COMMAND}.request.json")),
        serde_json::to_vec(&json!({
            "name": SUSPENSION_CHECK_COMMAND,
            "runId": EOF_TEST_RUN_ID,
            "operationId": EOF_TEST_OPERATION_ID,
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(read_correlated_command(&dir, EXERCISE_EOF_COMMAND, &channel).is_none());
    write(EOF_TEST_RUN_ID, EOF_TEST_OPERATION_ID);
    let correlated = read_correlated_command(&dir, EXERCISE_EOF_COMMAND, &channel)
        .expect("a fully correlated control is honored");
    assert_eq!(correlated["action"], json!(EOF_ACTION_END_OUTPUT_STREAM));
}
