use std::collections::BTreeMap;
use ferryx_daemon::daemon::handover_transaction::*;

fn sample_transaction(client_id: &str, fingerprint: &str) -> HandoverTransaction {
    let pty_session = SessionInventoryEntry::pty("pty-sess-1");
    let ssh_session = SessionInventoryEntry::direct_ssh("ssh-sess-2");
    let paired_session = SessionInventoryEntry::paired_daemon("paired-sess-3");

    let expected_roles = vec![
        FdRole::canonical_listener(),
        FdRole::legacy_daemon_lock(),
        FdRole::persistent_daemon_lock(),
        FdRole::pty_master("pty-sess-1"),
        FdRole::ssh_control_stdin("ssh-sess-2"),
        FdRole::ssh_control_stdout("ssh-sess-2"),
        FdRole::ssh_control_stderr("ssh-sess-2"),
        FdRole::ssh_reader_stdin("ssh-sess-2"),
        FdRole::ssh_reader_stdout("ssh-sess-2"),
        FdRole::ssh_reader_stderr("ssh-sess-2"),
    ];

    HandoverTransaction::new(
        "transfer-alpha-001",
        client_id,
        1001,
        1726700000000,
        2002,
        1726700005000,
        HandoverInventories {
            sessions: vec![pty_session, ssh_session, paired_session],
            fd_roles: expected_roles,
            fingerprint: fingerprint.into(),
        },
    )
}

fn sample_frame(seq: u64, roles: Vec<FdRole>, digest: &str) -> FrameId {
    FrameId::new("transfer-alpha-001", seq, Some(0), roles, digest)
}

fn record_all_expected_fd_roles(tx: &mut HandoverTransaction) {
    let f0 = sample_frame(
        0,
        vec![
            FdRole::canonical_listener(),
            FdRole::legacy_daemon_lock(),
            FdRole::persistent_daemon_lock(),
        ],
        "digest-f0",
    );
    tx.record_frame(f0).expect("frame 0 should succeed");

    let f1 = sample_frame(1, vec![FdRole::pty_master("pty-sess-1")], "digest-f1");
    tx.record_frame(f1).expect("frame 1 should succeed");

    let f2 = sample_frame(
        2,
        vec![
            FdRole::ssh_control_stdin("ssh-sess-2"),
            FdRole::ssh_control_stdout("ssh-sess-2"),
            FdRole::ssh_control_stderr("ssh-sess-2"),
            FdRole::ssh_reader_stdin("ssh-sess-2"),
            FdRole::ssh_reader_stdout("ssh-sess-2"),
            FdRole::ssh_reader_stderr("ssh-sess-2"),
        ],
        "digest-f2",
    );
    tx.record_frame(f2).expect("frame 2 should succeed");
    assert!(tx.are_all_expected_roles_received());
}

#[test]
fn test_happy_lifecycle_through_every_state() {
    // Initial state: Active
    let mut tx = sample_transaction("req-lifecycle-01", "fp-valid-01");
    assert_eq!(tx.state(), HandoverState::Active);
    assert!(!tx.state().is_pre_commit());
    assert!(!tx.state().is_terminal());

    // 1. Active -> Preparing
    tx.prepare().expect("prepare should succeed");
    assert_eq!(tx.state(), HandoverState::Preparing);
    assert!(tx.state().is_pre_commit());

    // 2. Preparing -> Frozen
    let digest = Some("manifest-sha256-abcdef".to_string());
    tx.freeze(digest.clone()).expect("freeze should succeed");
    assert_eq!(tx.state(), HandoverState::Frozen);
    assert_eq!(tx.manifest_digest(), digest.as_deref());
    assert!(tx.state().is_pre_commit());

    // 3. Frozen -> Transferring
    tx.start_transfer().expect("start_transfer should succeed");
    assert_eq!(tx.state(), HandoverState::Transferring);
    assert!(tx.state().is_pre_commit());

    // Send frames during Transferring covering all expected FD roles
    let f0 = sample_frame(
        0,
        vec![
            FdRole::canonical_listener(),
            FdRole::legacy_daemon_lock(),
            FdRole::persistent_daemon_lock(),
        ],
        "digest-f0",
    );
    let out0 = tx.record_frame(f0).expect("frame 0 should succeed");
    assert!(!out0.is_duplicate());
    assert_eq!(out0.ack().frame_sequence, 0);
    assert_eq!(out0.ack().status, FrameAckStatus::Accepted);

    let f1 = sample_frame(1, vec![FdRole::pty_master("pty-sess-1")], "digest-f1");
    let out1 = tx.record_frame(f1).expect("frame 1 should succeed");
    assert!(!out1.is_duplicate());
    assert_eq!(out1.ack().frame_sequence, 1);

    let f2 = sample_frame(
        2,
        vec![
            FdRole::ssh_control_stdin("ssh-sess-2"),
            FdRole::ssh_control_stdout("ssh-sess-2"),
            FdRole::ssh_control_stderr("ssh-sess-2"),
            FdRole::ssh_reader_stdin("ssh-sess-2"),
            FdRole::ssh_reader_stdout("ssh-sess-2"),
            FdRole::ssh_reader_stderr("ssh-sess-2"),
        ],
        "digest-f2",
    );
    let out2 = tx.record_frame(f2).expect("frame 2 should succeed");
    assert!(!out2.is_duplicate());
    assert_eq!(out2.ack().frame_sequence, 2);

    // 4. Transferring -> CommitReady
    let nonce = "commit-nonce-xyz-777";
    tx.mark_commit_ready(nonce)
        .expect("mark_commit_ready should succeed");
    assert_eq!(tx.state(), HandoverState::CommitReady);
    assert_eq!(tx.commit_nonce(), Some(nonce));
    assert!(tx.state().is_pre_commit());

    // 5. CommitReady -> Retired (irreversible commit)
    let result = tx.commit(nonce).expect("commit should succeed");
    assert_eq!(tx.state(), HandoverState::Retired);
    assert_eq!(result.state, HandoverState::Retired);
    assert_eq!(result.frames_received, 3);
    assert_eq!(result.sessions_count, 3);
    assert_eq!(result.manifest_digest, digest);
    assert_eq!(result.commit_nonce, Some(nonce.to_string()));
    assert!(tx.state().is_terminal());
    assert!(!tx.state().is_pre_commit());
}

#[test]
fn test_every_invalid_transition_rejected() {
    let all_states = [
        HandoverState::Active,
        HandoverState::Preparing,
        HandoverState::Frozen,
        HandoverState::Transferring,
        HandoverState::CommitReady,
        HandoverState::Retired,
    ];

    for &from in &all_states {
        for &to in &all_states {
            // Direct transition_to(Retired) is intentionally forbidden; callers must use commit(nonce).
            let allowed = match (from, to) {
                (HandoverState::Active, HandoverState::Preparing) => true,
                (HandoverState::Preparing, HandoverState::Frozen) => true,
                (HandoverState::Frozen, HandoverState::Transferring) => true,
                (HandoverState::Transferring, HandoverState::CommitReady) => true,
                // The commit (DaemonHandover.tla CommitRetire).
                (HandoverState::CommitReady, HandoverState::Retired) => true,
                // Rollbacks
                (HandoverState::Preparing, HandoverState::Active) => true,
                (HandoverState::Frozen, HandoverState::Active) => true,
                (HandoverState::Transferring, HandoverState::Active) => true,
                (HandoverState::CommitReady, HandoverState::Active) => true,
                _ => false,
            };

            let mut tx = sample_transaction("req-matrix", "fp-matrix");
            tx.state = from;
            if from == HandoverState::CommitReady {
                tx.commit_nonce = Some("test-nonce".to_string());
            }

            let res = tx.transition_to(to);
            if allowed {
                assert!(
                    res.is_ok(),
                    "expected transition {from:?} -> {to:?} to be OK, got {res:?}"
                );
                assert_eq!(tx.state(), to);
            } else {
                assert!(
                    res.is_err(),
                    "expected transition {from:?} -> {to:?} to be REJECTED"
                );
            }
        }
    }
}

#[test]
fn test_pre_commit_rollback_to_active_from_every_pre_commit_state() {
    // Rollback from Preparing
    let mut tx_prep = sample_transaction("req-rb-1", "fp-rb-1");
    tx_prep.prepare().expect("prepare");
    assert_eq!(tx_prep.state(), HandoverState::Preparing);
    tx_prep
        .rollback("failure during handshake")
        .expect("rollback");
    assert_eq!(tx_prep.state(), HandoverState::Active);
    assert_eq!(tx_prep.rollback_reason(), Some("failure during handshake"));

    // Rollback from Frozen
    let mut tx_frozen = sample_transaction("req-rb-2", "fp-rb-2");
    tx_frozen.prepare().expect("prepare");
    tx_frozen.freeze(None).expect("freeze");
    assert_eq!(tx_frozen.state(), HandoverState::Frozen);
    tx_frozen
        .rollback("freeze timeout reached")
        .expect("rollback");
    assert_eq!(tx_frozen.state(), HandoverState::Active);
    assert_eq!(tx_frozen.rollback_reason(), Some("freeze timeout reached"));

    // Rollback from Transferring
    let mut tx_xfer = sample_transaction("req-rb-3", "fp-rb-3");
    tx_xfer.prepare().expect("prepare");
    tx_xfer.freeze(None).expect("freeze");
    tx_xfer.start_transfer().expect("transfer");
    assert_eq!(tx_xfer.state(), HandoverState::Transferring);
    tx_xfer
        .rollback("socket disconnected mid-transfer")
        .expect("rollback");
    assert_eq!(tx_xfer.state(), HandoverState::Active);
    assert_eq!(
        tx_xfer.rollback_reason(),
        Some("socket disconnected mid-transfer")
    );

    // Rollback from CommitReady
    let mut tx_ready = sample_transaction("req-rb-4", "fp-rb-4");
    tx_ready.prepare().expect("prepare");
    tx_ready.freeze(None).expect("freeze");
    tx_ready.start_transfer().expect("transfer");
    record_all_expected_fd_roles(&mut tx_ready);
    tx_ready.mark_commit_ready("nonce-1").expect("ready");
    assert_eq!(tx_ready.state(), HandoverState::CommitReady);
    tx_ready
        .rollback("staging verification rejected")
        .expect("rollback");
    assert_eq!(tx_ready.state(), HandoverState::Active);
    assert_eq!(
        tx_ready.rollback_reason(),
        Some("staging verification rejected")
    );
}

#[test]
fn test_rollback_from_retired_rejected() {
    let mut tx = sample_transaction("req-term-rb", "fp-term");
    tx.prepare().unwrap();
    tx.freeze(None).unwrap();
    tx.start_transfer().unwrap();
    record_all_expected_fd_roles(&mut tx);
    tx.mark_commit_ready("nonce-term").unwrap();
    tx.commit("nonce-term").unwrap();
    assert_eq!(tx.state(), HandoverState::Retired);

    let err = tx
        .rollback("attempt post-commit rollback")
        .expect_err("post-commit rollback must fail");
    assert_eq!(err, HandoverError::AlreadyCommitted);
}

#[test]
fn test_rollback_from_active_rejected() {
    let mut tx = sample_transaction("req-active-rb", "fp-active");
    assert_eq!(tx.state(), HandoverState::Active);

    let err = tx
        .rollback("rollback while active")
        .expect_err("rollback while active must fail");
    assert!(matches!(
        err,
        HandoverError::InvalidTransition {
            from: HandoverState::Active,
            to: HandoverState::Active,
            ..
        }
    ));
}

#[test]
fn test_idempotent_retry_replays_result() {
    let mut ledger = HandoverIdempotencyLedger::new();
    let tx = sample_transaction("req-idemp-1", "fp-shared-1234");

    // First registration: New
    let reg = ledger
        .register_or_reuse(tx.clone())
        .expect("first registration succeeds");
    assert_eq!(reg, IdempotentResult::New);

    // Advance transaction to CommitReady
    let stored_tx = ledger.get_mut("req-idemp-1").expect("stored");
    stored_tx.prepare().unwrap();
    stored_tx
        .freeze(Some("digest-manifest".to_string()))
        .unwrap();
    stored_tx.start_transfer().unwrap();
    record_all_expected_fd_roles(stored_tx);
    stored_tx.mark_commit_ready("nonce-idemp").unwrap();
    let expected_result = stored_tx.commit("nonce-idemp").unwrap();

    // Idempotent retry with same client_request_id + same fingerprint
    let retry_tx = sample_transaction("req-idemp-1", "fp-shared-1234");
    let retry_outcome = ledger
        .register_or_reuse(retry_tx)
        .expect("idempotent retry succeeds");

    match retry_outcome {
        IdempotentResult::Reused(replayed_result) => {
            assert_eq!(replayed_result, expected_result);
            assert_eq!(replayed_result.state, HandoverState::Retired);
            assert_eq!(
                replayed_result.commit_nonce,
                Some("nonce-idemp".to_string())
            );
        }
        IdempotentResult::New => panic!("expected Reused, got New"),
    }

    // Also test check_idempotency helper
    let checked = ledger
        .check_idempotency("req-idemp-1", "fp-shared-1234")
        .expect("idempotency check succeeds");
    assert_eq!(checked, Some(expected_result));
}

#[test]
fn test_fingerprint_conflict_rejected() {
    let mut ledger = HandoverIdempotencyLedger::new();
    let tx1 = sample_transaction("req-conflict-1", "fp-original-hash");
    ledger
        .register_or_reuse(tx1)
        .expect("registration succeeds");

    // Retry with same client_request_id but DIFFERENT fingerprint
    let tx_conflicting = sample_transaction("req-conflict-1", "fp-DIFFERENT-hash");
    let err = ledger
        .register_or_reuse(tx_conflicting)
        .expect_err("fingerprint mismatch must be rejected");

    match err {
        HandoverError::FingerprintConflict {
            client_request_id,
            recorded_fingerprint,
            incoming_fingerprint,
        } => {
            assert_eq!(client_request_id, "req-conflict-1");
            assert_eq!(recorded_fingerprint, "fp-original-hash");
            assert_eq!(incoming_fingerprint, "fp-DIFFERENT-hash");
        }
        other => panic!("expected FingerprintConflict, got {other:?}"),
    }

    // check_idempotency helper also rejects conflicting fingerprint
    let check_err = ledger
        .check_idempotency("req-conflict-1", "fp-DIFFERENT-hash")
        .expect_err("check_idempotency must fail on conflicting fingerprint");
    assert!(matches!(
        check_err,
        HandoverError::FingerprintConflict { .. }
    ));
}

#[test]
fn test_duplicate_frame_detected_and_prior_ack_replayed() {
    let mut tx = sample_transaction("req-frame-dup", "fp-frame");
    tx.prepare().unwrap();
    tx.freeze(None).unwrap();
    tx.start_transfer().unwrap();

    let frame = sample_frame(0, vec![FdRole::canonical_listener()], "payload-digest-0");

    // First delivery: Accepted
    let outcome1 = tx
        .record_frame(frame.clone())
        .expect("first delivery succeeds");
    assert!(!outcome1.is_duplicate());
    let ack1 = outcome1.ack();
    assert_eq!(ack1.frame_sequence, 0);
    assert_eq!(ack1.status, FrameAckStatus::Accepted);
    assert_eq!(ack1.fd_roles_accepted, vec![FdRole::canonical_listener()]);

    // Duplicate delivery with IDENTICAL content: DuplicateReplayAck
    let outcome2 = tx
        .record_frame(frame.clone())
        .expect("duplicate delivery succeeds");
    assert!(outcome2.is_duplicate());
    let ack2 = outcome2.ack();
    assert_eq!(ack2.frame_sequence, 0);
    assert_eq!(ack2.status, FrameAckStatus::DuplicateReplayed);
    assert_eq!(ack2.fd_roles_accepted, ack1.fd_roles_accepted);

    // Ensure ledger length did not increase on duplicate
    assert_eq!(tx.frame_receipt_ledger().len(), 1);
}

#[test]
fn test_frame_conflict_different_content_rejected() {
    let mut tx = sample_transaction("req-frame-conf", "fp-conf");
    tx.prepare().unwrap();
    tx.freeze(None).unwrap();
    tx.start_transfer().unwrap();

    let original_frame = sample_frame(
        0,
        vec![FdRole::canonical_listener()],
        "payload-digest-ORIGINAL",
    );
    tx.record_frame(original_frame.clone()).unwrap();

    // Conflict 1: Same sequence (0), but different payload digest
    let tampered_digest = sample_frame(
        0,
        vec![FdRole::canonical_listener()],
        "payload-digest-TAMPERED",
    );
    let err1 = tx
        .record_frame(tampered_digest)
        .expect_err("tampered payload digest must be rejected");
    assert!(matches!(
        err1,
        HandoverError::FrameConflict { sequence: 0, .. }
    ));

    // Conflict 2: Same sequence (0), but different FD roles
    let tampered_roles = sample_frame(
        0,
        vec![FdRole::pty_master("pty-sess-1")],
        "payload-digest-ORIGINAL",
    );
    let err2 = tx
        .record_frame(tampered_roles)
        .expect_err("differing FD roles must be rejected");
    assert!(matches!(
        err2,
        HandoverError::FrameConflict { sequence: 0, .. }
    ));
}

#[test]
fn test_frame_out_of_order_rejected() {
    let mut tx = sample_transaction("req-order", "fp-order");
    tx.prepare().unwrap();
    tx.freeze(None).unwrap();
    tx.start_transfer().unwrap();

    // First frame seq 0
    let f0 = sample_frame(0, vec![FdRole::canonical_listener()], "d0");
    tx.record_frame(f0).unwrap();

    // Frame seq 5 received when seq 1 was expected
    let f5 = sample_frame(5, vec![FdRole::pty_master("p1")], "d5");
    let err = tx
        .record_frame(f5)
        .expect_err("out of order sequence must be rejected");

    match err {
        HandoverError::FrameOutOfOrder { expected, actual } => {
            assert_eq!(expected, 1);
            assert_eq!(actual, 5);
        }
        other => panic!("expected FrameOutOfOrder, got {other:?}"),
    }
}

#[test]
fn test_frame_transfer_id_mismatch_rejected() {
    let mut tx = sample_transaction("req-txid", "fp-txid");
    tx.prepare().unwrap();
    tx.freeze(None).unwrap();
    tx.start_transfer().unwrap();

    let foreign_frame = FrameId::new("transfer-FOREIGN", 0, None, vec![], "d");
    let err = tx
        .record_frame(foreign_frame)
        .expect_err("foreign transfer_id must be rejected");

    assert!(matches!(err, HandoverError::TransferIdMismatch { .. }));
}

#[test]
fn test_frame_rejected_when_not_in_transferring_state() {
    let mut tx = sample_transaction("req-pre-xfer", "fp-pre");
    let frame = sample_frame(0, vec![], "d");

    // Active state
    assert!(matches!(
        tx.record_frame(frame.clone()),
        Err(HandoverError::InvalidState {
            current: HandoverState::Active,
            expected: HandoverState::Transferring
        })
    ));

    // Preparing state
    tx.prepare().unwrap();
    assert!(matches!(
        tx.record_frame(frame.clone()),
        Err(HandoverError::InvalidState {
            current: HandoverState::Preparing,
            expected: HandoverState::Transferring
        })
    ));

    // Frozen state
    tx.freeze(None).unwrap();
    assert!(matches!(
        tx.record_frame(frame.clone()),
        Err(HandoverError::InvalidState {
            current: HandoverState::Frozen,
            expected: HandoverState::Transferring
        })
    ));
}

#[test]
fn test_commit_nonce_validation() {
    let mut tx = sample_transaction("req-nonce", "fp-nonce");
    tx.prepare().unwrap();
    tx.freeze(None).unwrap();
    tx.start_transfer().unwrap();
    record_all_expected_fd_roles(&mut tx);

    // Empty nonce rejected
    let empty_err = tx
        .mark_commit_ready("   ")
        .expect_err("empty commit nonce must be rejected");
    assert_eq!(empty_err, HandoverError::EmptyCommitNonce);

    // Valid nonce
    tx.mark_commit_ready("secret-nonce-12345").unwrap();

    // Nonce mismatch on commit
    let mismatch_err = tx
        .commit("wrong-nonce")
        .expect_err("wrong nonce must be rejected");
    assert!(matches!(
        mismatch_err,
        HandoverError::CommitNonceMismatch { .. }
    ));

    // Matching nonce succeeds
    let res = tx.commit("secret-nonce-12345").expect("commit succeeds");
    assert_eq!(res.state, HandoverState::Retired);
}

#[test]
fn test_expected_fd_roles_tracking() {
    let mut tx = sample_transaction("req-roles", "fp-roles");
    assert!(!tx.are_all_expected_roles_received());

    tx.prepare().unwrap();
    tx.freeze(None).unwrap();
    tx.start_transfer().unwrap();

    // Expected roles in sample_transaction:
    // canonical_listener, legacy_daemon_lock, persistent_daemon_lock,
    // pty_master(pty-sess-1), and 6 SSH stdio roles for ssh-sess-2
    let f0 = sample_frame(
        0,
        vec![
            FdRole::canonical_listener(),
            FdRole::legacy_daemon_lock(),
            FdRole::persistent_daemon_lock(),
        ],
        "d0",
    );
    tx.record_frame(f0).unwrap();
    assert!(!tx.are_all_expected_roles_received());

    let f1 = sample_frame(1, vec![FdRole::pty_master("pty-sess-1")], "d1");
    tx.record_frame(f1).unwrap();
    assert!(!tx.are_all_expected_roles_received());

    let f2 = sample_frame(
        2,
        vec![
            FdRole::ssh_control_stdin("ssh-sess-2"),
            FdRole::ssh_control_stdout("ssh-sess-2"),
            FdRole::ssh_control_stderr("ssh-sess-2"),
            FdRole::ssh_reader_stdin("ssh-sess-2"),
            FdRole::ssh_reader_stdout("ssh-sess-2"),
            FdRole::ssh_reader_stderr("ssh-sess-2"),
        ],
        "d2",
    );
    tx.record_frame(f2).unwrap();

    // All 10 expected roles are now satisfied
    assert!(tx.are_all_expected_roles_received());
}

#[test]
fn test_serde_json_roundtrip() {
    let mut tx = sample_transaction("req-serde", "fp-serde");
    tx.prepare().unwrap();
    tx.freeze(Some("digest-123".to_string())).unwrap();
    tx.start_transfer().unwrap();
    tx.record_frame(sample_frame(0, vec![FdRole::canonical_listener()], "d0"))
        .unwrap();

    let json = serde_json::to_string_pretty(&tx).expect("serialize transaction");
    let deserialized: HandoverTransaction =
        serde_json::from_str(&json).expect("deserialize transaction");

    assert_eq!(tx, deserialized);
    assert_eq!(deserialized.state(), HandoverState::Transferring);
    assert_eq!(deserialized.frame_receipt_ledger().len(), 1);
    assert_eq!(deserialized.manifest_digest(), Some("digest-123"));
}

/// Plan todo 9: `supervisorLease` is optional both ways, so a record of an older peer reads
/// as "no lease handed over" and a record without a lease looks exactly as before.
#[test]
fn the_supervisor_lease_field_is_optional_for_older_peers() {
    let tx = sample_transaction("req-lease", "fp-lease");
    let mut json = serde_json::to_value(&tx).expect("serialize transaction");
    assert!(
        json.get("supervisorLease").is_none(),
        "absent lease is not written"
    );
    let older: HandoverTransaction =
        serde_json::from_value(json.clone()).expect("older record parses");
    assert_eq!(older.supervisor_lease, None);

    json["supervisorLease"] =
        serde_json::json!({"machineId": "rec-a", "fence": 7, "deadlineUnixMs": 42});
    let handed: HandoverTransaction =
        serde_json::from_value(json).expect("record with lease parses");
    assert_eq!(
        handed.supervisor_lease,
        Some(SupervisorLeaseTransfer {
            machine_id: "rec-a".into(),
            fence: 7,
            deadline_unix_ms: 42,
            supervisor_id: "default".into(),
        })
    );
}

mod proptest_handover {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    #[derive(Debug, Clone)]
    enum TxOp {
        Prepare,
        Freeze(Option<u8>),
        StartTransfer,
        RecordFrame {
            seq_offset: i64,
            digest_tag: u8,
            role_idx: u8,
        },
        MarkCommitReady(bool),
        Commit(bool),
        Rollback,
    }

    fn arb_tx_op() -> impl Strategy<Value = TxOp> {
        prop_oneof![
            Just(TxOp::Prepare),
            any::<Option<u8>>().prop_map(TxOp::Freeze),
            Just(TxOp::StartTransfer),
            (-2i64..=3i64, 0u8..4u8, 0u8..3u8).prop_map(
                |(seq_offset, digest_tag, role_idx)| {
                    TxOp::RecordFrame {
                        seq_offset,
                        digest_tag,
                        role_idx,
                    }
                }
            ),
            any::<bool>().prop_map(TxOp::MarkCommitReady),
            any::<bool>().prop_map(TxOp::Commit),
            Just(TxOp::Rollback),
        ]
    }

    proptest! {
        #[test]
        fn proptest_handover_transaction_sequences(
            ops in prop::collection::vec(arb_tx_op(), 1..80)
        ) {
            let mut tx = sample_transaction("req-proptest", "fp-proptest");
            let mut model_state = HandoverState::Active;
            let mut model_nonce: Option<String> = None;
            let mut frames: BTreeMap<u64, FrameId> = BTreeMap::new();
            let mut next_seq = 0u64;
            let mut retired = false;

            for op in ops {
                prop_assert_eq!(tx.state(), model_state);
                match op {
                    TxOp::Prepare => {
                        let res = tx.prepare();
                        if model_state.can_transition_to(HandoverState::Preparing) {
                            prop_assert!(res.is_ok());
                            model_state = HandoverState::Preparing;
                        } else {
                            prop_assert!(res.is_err());
                        }
                    }
                    TxOp::Freeze(tag) => {
                        let digest = tag.map(|b| format!("sha-{b:02x}"));
                        let res = tx.freeze(digest.clone());
                        if model_state.can_transition_to(HandoverState::Frozen) {
                            prop_assert!(res.is_ok());
                            prop_assert_eq!(tx.manifest_digest(), digest.as_deref());
                            model_state = HandoverState::Frozen;
                        } else {
                            prop_assert!(res.is_err());
                        }
                    }
                    TxOp::StartTransfer => {
                        let res = tx.start_transfer();
                        if model_state.can_transition_to(HandoverState::Transferring) {
                            prop_assert!(res.is_ok());
                            model_state = HandoverState::Transferring;
                        } else {
                            prop_assert!(res.is_err());
                        }
                    }
                    TxOp::RecordFrame { seq_offset, digest_tag, role_idx } => {
                        let seq = if seq_offset < 0 {
                            next_seq.saturating_sub(seq_offset.unsigned_abs())
                        } else {
                            next_seq.saturating_add(seq_offset as u64)
                        };
                        let roles = match role_idx % 3 {
                            0 => vec![
                                FdRole::canonical_listener(),
                                FdRole::legacy_daemon_lock(),
                                FdRole::persistent_daemon_lock(),
                            ],
                            1 => vec![FdRole::pty_master("pty-sess-1")],
                            _ => vec![
                                FdRole::ssh_control_stdin("ssh-sess-2"),
                                FdRole::ssh_control_stdout("ssh-sess-2"),
                                FdRole::ssh_control_stderr("ssh-sess-2"),
                                FdRole::ssh_reader_stdin("ssh-sess-2"),
                                FdRole::ssh_reader_stdout("ssh-sess-2"),
                                FdRole::ssh_reader_stderr("ssh-sess-2"),
                            ],
                        };
                        let frame = sample_frame(seq, roles, &format!("d-{digest_tag}"));
                        let res = tx.record_frame(frame.clone());
                        if model_state != HandoverState::Transferring {
                            prop_assert!(matches!(res, Err(HandoverError::InvalidState { .. })), "expected InvalidState, got {:?}", res);
                        } else if let Some(existing) = frames.get(&seq) {
                            if existing == &frame {
                                let out = res.expect("duplicate frame should replay ACK");
                                prop_assert!(out.is_duplicate());
                                prop_assert_eq!(out.ack().status, FrameAckStatus::DuplicateReplayed);
                            } else {
                                prop_assert!(matches!(res, Err(HandoverError::FrameConflict { .. })), "expected FrameConflict, got {:?}", res);
                            }
                        } else if frames.is_empty() && next_seq == 0 && (seq == 0 || seq == 1) {
                            let out = res.expect("initial frame 0 or 1 accepted");
                            prop_assert!(!out.is_duplicate());
                            frames.insert(seq, frame);
                            next_seq = seq + 1;
                        } else if seq == next_seq {
                            let out = res.expect("in-order frame accepted");
                            prop_assert!(!out.is_duplicate());
                            frames.insert(seq, frame);
                            next_seq = seq + 1;
                        } else {
                            prop_assert!(matches!(res, Err(HandoverError::FrameOutOfOrder { .. })), "expected FrameOutOfOrder, got {:?}", res);
                        }
                    }
                    TxOp::MarkCommitReady(valid) => {
                        let nonce = if valid {
                            format!("nonce-{}", frames.len())
                        } else {
                            "  ".to_string()
                        };
                        let res = tx.mark_commit_ready(nonce.clone());
                        if !model_state.can_transition_to(HandoverState::CommitReady) {
                            prop_assert!(res.is_err());
                        } else if !valid {
                            prop_assert!(matches!(res, Err(HandoverError::EmptyCommitNonce)));
                        } else {
                            prop_assert!(res.is_ok());
                            model_nonce = Some(nonce);
                            model_state = HandoverState::CommitReady;
                        }
                    }
                    TxOp::Commit(matching) => {
                        let candidate = match (&model_nonce, matching) {
                            (Some(n), true) => n.as_str(),
                            _ => "invalid-nonce",
                        };
                        let res = tx.commit(candidate);
                        if !model_state.can_transition_to(HandoverState::Retired) {
                            prop_assert!(res.is_err());
                        } else if model_nonce.as_deref() == Some(candidate) {
                            let committed = res.expect("matching commit nonce should succeed");
                            prop_assert_eq!(committed.state, HandoverState::Retired);
                            prop_assert_eq!(committed.frames_received, frames.len());
                            model_state = HandoverState::Retired;
                            retired = true;
                        } else {
                            prop_assert!(res.is_err());
                        }
                    }
                    TxOp::Rollback => {
                        let res = tx.rollback("proptest rollback");
                        if model_state == HandoverState::Retired {
                            prop_assert!(matches!(res, Err(HandoverError::AlreadyCommitted)));
                        } else if model_state == HandoverState::Active {
                            prop_assert!(res.is_err());
                        } else {
                            prop_assert!(res.is_ok());
                            model_state = HandoverState::Active;
                        }
                    }
                }

                if retired {
                    prop_assert_eq!(tx.state(), HandoverState::Retired);
                }
                prop_assert_eq!(tx.frame_receipt_ledger().len(), frames.len());
                prop_assert_eq!(tx.frame_receipt_ledger().next_expected_sequence(), next_seq);
            }
        }
    }
}
