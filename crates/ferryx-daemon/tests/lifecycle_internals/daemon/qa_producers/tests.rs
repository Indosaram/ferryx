use super::*;
use ferryx_foundation::qa_barrier::{PRODUCER_ID, WRITE_BARRIER};

const TEST_RUN_ID: &str = "qa-run-daemon";
const TEST_OPERATION_ID: &str = "qa-op-daemon";

#[test]
fn kill_adopted_fault_is_honored_only_with_the_qa_marker_env() {
    let wanted = QA_FAULT_KILL_ADOPTED;
    assert!(qa_fault_selected(
        Some("kill-adopted"),
        Some("run-1"),
        wanted
    ));
    assert!(qa_fault_selected(
        Some(" kill-adopted\n"),
        Some("run-1"),
        wanted
    ));
    assert!(
        !qa_fault_selected(Some("kill-adopted"), None, wanted),
        "no QA marker, no fault"
    );
    assert!(
        !qa_fault_selected(Some("kill-adopted"), Some("  "), wanted),
        "blank QA marker, no fault"
    );
    assert!(!qa_fault_selected(None, Some("run-1"), wanted));
    assert!(!qa_fault_selected(
        Some("abort-after-adopt"),
        Some("run-1"),
        wanted
    ));
    assert_eq!(QA_FAULT_ENV, "FERRYX_QA_FAULT");
}

/// todo 8's three predecessor-side transfer failure variants: each armed fault, applied to a
/// real authority and sent over a real socketpair, is refused by the candidate's own
/// validation, and the predecessor's locks stay held and its public socket stays bound.
#[cfg(unix)]
#[test]
fn armed_transfer_faults_are_refused_by_candidate_validation_and_keep_the_authority() {
    use crate::daemon::handover_socket::{
        dup_for_authority, lock_is_held_elsewhere, request_authority, serve_authority_request,
        validate_authority, AuthoritySources, ExpectedAuthority,
    };
    use std::os::fd::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let canonical = UnixListener::bind(path("daemon.sock")).unwrap();
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path("daemon.lock"))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let expected = ExpectedAuthority {
        canonical_socket: path("daemon.sock"),
        legacy_lock: path("daemon.lock"),
        persistent_lock: None,
        control_socket: None,
        agent_state_socket: None,
    };
    for name in [
        TRANSFER_FAULT_MISSING_FD_KIND,
        TRANSFER_FAULT_GETSOCKNAME_MISMATCH,
        TRANSFER_FAULT_LOCK_NOT_LOCKED,
    ] {
        let fault = transfer_fault_named(Some(name)).expect(name);
        let mut sources = AuthoritySources {
            canonical_listener: Some(dup_for_authority(canonical.as_raw_fd()).unwrap()),
            legacy_lock: dup_for_authority(lock_file.as_raw_fd()).unwrap(),
            persistent_lock: None,
            control_listener: None,
            agent_state_listener: None,
        };
        let stray = apply_transfer_fault(
            fault,
            &mut sources,
            &path("daemon.lock"),
            &path("stray.sock"),
        )
        .unwrap();
        let (candidate, predecessor) = UnixStream::pair().unwrap();
        let serving = std::thread::spawn(move || serve_authority_request(&predecessor, sources));
        let refused = request_authority(&candidate, &uuid::Uuid::new_v4().to_string())
            .and_then(|authority| validate_authority(&authority, &expected));
        // Closing the candidate end first means a failed request can never strand the server.
        drop(candidate);
        serving
            .join()
            .unwrap()
            .expect("the predecessor answered the authority request");
        assert!(
            refused.is_err(),
            "{name}: the corrupted authority was accepted"
        );
        drop(stray);
        assert!(
            lock_is_held_elsewhere(&path("daemon.lock")).unwrap(),
            "{name}: the lock was released"
        );
        assert!(
            UnixStream::connect(path("daemon.sock")).is_ok(),
            "{name}: the public socket stopped accepting"
        );
    }
    assert_eq!(
        transfer_fault_named(Some(TRANSFER_FAULT_REQUEST_EXPIRED)),
        None,
        "expiry is candidate-side"
    );
    assert_eq!(
        commit_fault_named(Some(TRANSFER_FAULT_REQUEST_EXPIRED)),
        None
    );
    for name in [
        TRANSFER_FAULT_MISSING_FD_KIND,
        TRANSFER_FAULT_GETSOCKNAME_MISMATCH,
        TRANSFER_FAULT_LOCK_NOT_LOCKED,
    ] {
        assert_eq!(
            commit_fault_named(Some(name)),
            None,
            "{name} is not a commit fault"
        );
    }
}

#[test]
fn handover_fault_request_is_read_only_for_this_run_and_maps_to_commit_faults() {
    use crate::daemon::handover::CommitFault;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    assert_eq!(read_handover_fault_request(dir, TEST_RUN_ID), None);
    let request = |run: &str, fault: &str| {
        std::fs::write(
            dir.join(HANDOVER_FAULT_REQUEST),
            json!({ "runId": run, "operationId": "op-1", "fault": fault }).to_string(),
        )
        .unwrap();
    };
    request("qa-run-OTHER", "decision-write-failure");
    assert_eq!(
        read_handover_fault_request(dir, TEST_RUN_ID),
        None,
        "another run's request is ignored"
    );
    request(TEST_RUN_ID, "");
    assert_eq!(read_handover_fault_request(dir, TEST_RUN_ID), None);
    for (name, fault) in [
        ("decision-write-failure", Some(CommitFault::DecisionWrite)),
        (
            "drop-commit-ok-before-record",
            Some(CommitFault::DropReplyBeforeRecord),
        ),
        (
            "drop-commit-ok-after-record",
            Some(CommitFault::DropReplyAfterRecord),
        ),
        (HANDOVER_FAULT_ABORT_AFTER_ADOPT, None),
    ] {
        request(TEST_RUN_ID, name);
        let read = read_handover_fault_request(dir, TEST_RUN_ID);
        assert_eq!(read.as_deref(), Some(name));
        assert_eq!(commit_fault_named(read.as_deref()), fault, "{name}");
    }
}

#[test]
fn write_ack_hold_is_armed_and_released_only_by_this_runs_controls() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let hold = qa_barrier::QaWriteAckHold::new();
    let mut state = WriteAckHoldState::default();
    let control = |suffix: &str, run: &str, op: &str| {
        std::fs::write(
            dir.join(format!("{WRITE_ACK_HOLD_ARM}.{suffix}")),
            json!({ "runId": run, "operationId": op, "sessionId": "ssh-1" }).to_string(),
        )
        .unwrap();
    };
    assert!(poll_write_ack_hold(dir, TEST_RUN_ID, &hold, &mut state).is_empty());
    control("request.json", "qa-run-OTHER", "op-1");
    assert!(
        poll_write_ack_hold(dir, TEST_RUN_ID, &hold, &mut state).is_empty(),
        "another run's arm is ignored"
    );
    assert!(hold.applied("ssh-1").is_none());

    control("request.json", TEST_RUN_ID, "op-1");
    let changes = poll_write_ack_hold(dir, TEST_RUN_ID, &hold, &mut state);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].0, "armed");
    assert_eq!(changes[0].1.session_id, "ssh-1");
    assert!(
        poll_write_ack_hold(dir, TEST_RUN_ID, &hold, &mut state).is_empty(),
        "one request arms once"
    );
    let parked = hold.applied("ssh-1").expect("armed: the WriteOk parks");

    control("release.json", TEST_RUN_ID, "op-OTHER");
    assert!(
        poll_write_ack_hold(dir, TEST_RUN_ID, &hold, &mut state).is_empty(),
        "a wrong-operation release is ignored"
    );
    control("release.json", TEST_RUN_ID, "op-1");
    let changes = poll_write_ack_hold(dir, TEST_RUN_ID, &hold, &mut state);
    assert_eq!(
        changes.iter().map(|c| c.0).collect::<Vec<_>>(),
        ["released"]
    );
    assert!(hold.applied("ssh-1").is_none(), "released: disarmed");
    drop(parked);
    assert!(
        poll_write_ack_hold(dir, TEST_RUN_ID, &hold, &mut state).is_empty(),
        "release applies once"
    );
}

fn arm(dir: &Path, name: &str, run_id: &str, operation_id: &str) {
    std::fs::write(
        dir.join(format!("{name}.arm.json")),
        serde_json::to_string_pretty(&json!({
            "name": name,
            "runId": run_id,
            "operationId": operation_id,
            "deadlineMs": 2_000,
        }))
        .unwrap(),
    )
    .unwrap();
}

fn receipt_lines(dir: &Path, name: &str) -> Vec<Value> {
    std::fs::read_to_string(dir.join(format!("{name}.receipt.jsonl")))
        .map(|text| {
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        })
        .unwrap_or_default()
}

fn test_channel(dir: &Path) -> QaBarrierChannel {
    let channel = QaBarrierChannel::new(dir.to_path_buf(), TEST_RUN_ID.to_string());
    channel.scan_and_ack_arms();
    channel
}

fn record(id: &str, incarnation: &str, live: bool, released: bool) -> HandoverSessionRecord {
    HandoverSessionRecord {
        backend_session_id: id.to_string(),
        original_incarnation: Some(incarnation.to_string()),
        adopted_incarnation: Some(incarnation.to_string()),
        adopted_readers_installed: 1,
        adopted_reader_live: live,
        reader_released: released,
    }
}

#[test]
fn handover_transfer_reports_observed_incarnation_and_single_reader() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    arm(&dir, WRITE_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
    let channel = test_channel(&dir);
    let legacy = dir.join("legacy-4242-1700000000000.sock");
    let records = vec![
        record("session-b", "inc-b", true, false),
        record("session-a", "inc-a", true, false),
    ];
    assert!(emit_handover_transfer(
        &channel,
        "transfer-1",
        &legacy,
        7,
        HandoverAccounting {
            offered: 2,
            accepted: 2,
            restorable: 0
        },
        120,
        &records,
    ));
    let lines = receipt_lines(&dir, HANDOVER_TRANSFER);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["runId"], json!(TEST_RUN_ID));
    assert_eq!(lines[0]["operationId"], json!(TEST_OPERATION_ID));
    assert_eq!(lines[0]["producer"], json!(PRODUCER_ID));
    assert_eq!(lines[0]["predecessorPid"], json!(4242));
    assert_eq!(lines[0]["originalBackendSessionId"], json!("session-a"));
    assert_eq!(lines[0]["adoptedBackendSessionId"], json!("session-a"));
    assert_eq!(lines[0]["originalIncarnation"], json!("inc-a"));
    assert_eq!(lines[0]["adoptedIncarnation"], json!("inc-a"));
    assert_eq!(lines[0]["readerCount"], json!(1));
    assert_eq!(lines[0]["sessions"].as_array().unwrap().len(), 2);
}

#[test]
fn handover_transfer_does_not_claim_a_dead_reader() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    arm(&dir, WRITE_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
    let channel = test_channel(&dir);
    let legacy = dir.join("legacy-7-1.sock");
    let records = vec![record("session-a", "inc-a", false, false)];
    assert!(emit_handover_transfer(
        &channel,
        "transfer-2",
        &legacy,
        3,
        HandoverAccounting {
            offered: 1,
            accepted: 1,
            restorable: 0
        },
        10,
        &records,
    ));
    let lines = receipt_lines(&dir, HANDOVER_TRANSFER);
    assert_eq!(lines[0]["readerCount"], json!(0));
}

#[test]
fn rollback_relinquishment_reports_released_readers_and_ordering() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    arm(&dir, WRITE_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
    let channel = test_channel(&dir);
    let legacy = dir.join("legacy-99-5.sock");
    let records = vec![record("session-a", "inc-a", false, true)];
    assert!(emit_rollback_relinquishment(
        &channel,
        "transfer-3",
        &legacy,
        4,
        &records,
        true,
        "injected abort after adopt",
    ));
    let lines = receipt_lines(&dir, ROLLBACK_RELINQUISHMENT);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["relinquishmentReceiptReceived"], json!(true));
    assert_eq!(lines[0]["successorReaderReleased"], json!(true));
    assert_eq!(lines[0]["readersReleased"], json!(1));
    assert_eq!(lines[0]["readerCount"], json!(1));
    assert_eq!(lines[0]["readersAfterRelinquishment"], json!(0));
    assert_eq!(lines[0]["dualReadObserved"], json!(false));
    assert_eq!(lines[0]["predecessorResumeConfirmed"], json!(true));
    assert_eq!(lines[0]["predecessorPid"], json!(99));
}

#[test]
fn rollback_relinquishment_refuses_to_claim_an_incomplete_release() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    arm(&dir, WRITE_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
    let channel = test_channel(&dir);
    let legacy = dir.join("legacy-1-1.sock");
    let records = vec![
        record("session-a", "inc-a", false, true),
        record("session-b", "inc-b", true, false),
    ];
    assert!(emit_rollback_relinquishment(
        &channel,
        "transfer-4",
        &legacy,
        4,
        &records,
        false,
        "relinquish failed",
    ));
    let lines = receipt_lines(&dir, ROLLBACK_RELINQUISHMENT);
    assert_eq!(lines[0]["relinquishmentReceiptReceived"], json!(false));
    assert_eq!(lines[0]["successorReaderReleased"], json!(false));
    assert_eq!(lines[0]["predecessorResumeConfirmed"], json!(false));
}

#[test]
fn handover_fault_is_injected_only_for_the_armed_abort_scenario() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    arm(&dir, WRITE_BARRIER, TEST_RUN_ID, TEST_OPERATION_ID);
    let channel = test_channel(&dir);

    let mut untouched = std::process::Command::new("/bin/true");
    inject_handover_fault(Some(&channel), &mut untouched);
    assert!(untouched.get_envs().next().is_none());

    arm(&dir, ABORT_ARM, TEST_RUN_ID, TEST_OPERATION_ID);
    let channel = test_channel(&dir);
    let mut injected = std::process::Command::new("/bin/true");
    inject_handover_fault(Some(&channel), &mut injected);
    let mut value = None;
    for (key, env_value) in injected.get_envs() {
        if key == std::ffi::OsStr::new(HANDOVER_FAULT_ENV) {
            value = env_value.map(|v| v.to_string_lossy().into_owned());
        }
    }
    assert_eq!(value.as_deref(), Some(HANDOVER_FAULT_ABORT_AFTER_ADOPT));

    let mut unarmed = std::process::Command::new("/bin/true");
    inject_handover_fault(None, &mut unarmed);
    assert!(unarmed.get_envs().next().is_none());
}

#[test]
fn predecessor_pid_comes_from_the_generated_socket_path() {
    assert_eq!(
        predecessor_pid_from_legacy_path(Path::new("/tmp/runtime/legacy-8123-1700.sock")),
        Some(8123)
    );
    assert_eq!(
        predecessor_pid_from_legacy_path(Path::new("/tmp/other.sock")),
        None
    );
}

#[test]
fn remote_rpc_control_must_echo_this_run() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    arm(&dir, HELD_RPC, TEST_RUN_ID, TEST_OPERATION_ID);
    let channel = test_channel(&dir);
    std::fs::write(
        dir.join(format!("{TRIGGER_REMOTE_RPC}.request.json")),
        serde_json::to_vec(&json!({
            "name": TRIGGER_REMOTE_RPC,
            "runId": "qa-run-OTHER",
            "operationId": TEST_OPERATION_ID,
            "rpcKind": HELD_RPC_RPC_KIND,
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(read_command_file(&dir, TRIGGER_REMOTE_RPC, &channel).is_none());
    std::fs::write(
        dir.join(format!("{TRIGGER_REMOTE_RPC}.request.json")),
        serde_json::to_vec(&json!({
            "name": TRIGGER_REMOTE_RPC,
            "runId": TEST_RUN_ID,
            "operationId": TEST_OPERATION_ID,
            "rpcKind": HELD_RPC_RPC_KIND,
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(read_command_file(&dir, TRIGGER_REMOTE_RPC, &channel).is_some());
}

#[test]
fn release_control_requires_matching_identity() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    arm(&dir, HELD_RPC, TEST_RUN_ID, TEST_OPERATION_ID);
    let channel = test_channel(&dir);
    let spec = channel.spec(HELD_RPC).unwrap();
    assert!(!release_present(&dir, &spec));
    std::fs::write(
        dir.join(format!("{HELD_RPC}.release.json")),
        serde_json::to_vec(&json!({
            "name": HELD_RPC,
            "runId": TEST_RUN_ID,
            "operationId": "qa-op-OTHER",
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(!release_present(&dir, &spec));
    std::fs::write(
        dir.join(format!("{HELD_RPC}.release.json")),
        serde_json::to_vec(&json!({
            "name": HELD_RPC,
            "runId": TEST_RUN_ID,
            "operationId": TEST_OPERATION_ID,
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(release_present(&dir, &spec));
}

#[test]
fn split_settlement_probe_reads_the_private_receipt_file() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("barriers");
    std::fs::create_dir_all(&dir).unwrap();
    assert!(!local_split_settled(&dir));
    std::fs::write(dir.join("split-create.receipt.jsonl"), "{\"a\":1}\n").unwrap();
    assert!(local_split_settled(&dir));
}

#[test]
fn http_status_is_read_from_the_real_response_line() {
    assert_eq!(
        parse_http_status(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}"),
        Some(200)
    );
    assert_eq!(
        parse_http_status(b"HTTP/1.1 401 Unauthorized\r\n\r\n"),
        Some(401)
    );
    assert_eq!(parse_http_status(b"nonsense"), None);
    assert_eq!(parse_http_status(b""), None);
}
