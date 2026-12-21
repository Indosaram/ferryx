//! Zero-FFI integration test exporting NDJSON execution traces from `ferryx_core::handover`
//! for validation against `specs/DaemonHandoverTrace.tla`.
//!
//! Writes traces into `FERRYX_TRACE_OUT_DIR` if set, otherwise a temp directory.

use ferryx_core::handover::{
    FdRole, FrameAckStatus, FrameId, FrameReceiptOutcome, HandoverError, HandoverIdempotencyLedger,
    HandoverState, HandoverTransaction, IdempotentResult, SessionInventoryEntry,
};
use std::fs;
use std::path::PathBuf;

fn state_str(s: HandoverState) -> &'static str {
    match s {
        HandoverState::Active => "active",
        HandoverState::Preparing => "preparing",
        HandoverState::Frozen => "frozen",
        HandoverState::Transferring => "transferring",
        HandoverState::CommitReady => "commit_ready",
        HandoverState::Retired => "retired",
    }
}

fn owner_str(s: HandoverState) -> &'static str {
    if s == HandoverState::Retired {
        "succ"
    } else {
        "pred"
    }
}

fn trace_out_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("FERRYX_TRACE_OUT_DIR") {
        let p = PathBuf::from(dir);
        fs::create_dir_all(&p).expect("create FERRYX_TRACE_OUT_DIR");
        p
    } else {
        let p = std::env::temp_dir().join("ferryx-handover-traces");
        fs::create_dir_all(&p).expect("create temp trace dir");
        p
    }
}

struct TraceWriter {
    step: u64,
    lines: Vec<String>,
}

impl TraceWriter {
    fn new() -> Self {
        Self {
            step: 0,
            lines: Vec::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        event: &str,
        from: HandoverState,
        to: HandoverState,
        ok: bool,
        next_seq: u64,
        frame_seq: i64,
        digest: &str,
        transfer_id: &str,
        client_req_id: &str,
        fingerprint: &str,
    ) {
        self.step += 1;
        let line = format!(
            "{{\"step\":{},\"event\":\"{}\",\"from\":\"{}\",\"to\":\"{}\",\"ok\":{},\"owner\":\"{}\",\"nextSeq\":{},\"frameSeq\":{},\"digest\":\"{}\",\"transferId\":\"{}\",\"clientReqId\":\"{}\",\"fingerprint\":\"{}\"}}",
            self.step,
            event,
            state_str(from),
            state_str(to),
            ok,
            owner_str(to),
            next_seq,
            frame_seq,
            digest,
            transfer_id,
            client_req_id,
            fingerprint
        );
        self.lines.push(line);
    }

    #[allow(clippy::too_many_arguments)]
    fn push_illegal(
        &mut self,
        from: HandoverState,
        to: HandoverState,
        target: HandoverState,
        next_seq: u64,
        transfer_id: &str,
        client_req_id: &str,
        fingerprint: &str,
    ) {
        self.step += 1;
        let line = format!(
            "{{\"step\":{},\"event\":\"illegal_transition\",\"from\":\"{}\",\"to\":\"{}\",\"target\":\"{}\",\"ok\":false,\"owner\":\"{}\",\"nextSeq\":{},\"frameSeq\":-1,\"digest\":\"\",\"transferId\":\"{}\",\"clientReqId\":\"{}\",\"fingerprint\":\"{}\"}}",
            self.step,
            state_str(from),
            state_str(to),
            state_str(target),
            owner_str(to),
            next_seq,
            transfer_id,
            client_req_id,
            fingerprint
        );
        self.lines.push(line);
    }

    fn write_to(&self, path: &PathBuf) {
        let mut content = self.lines.join("\n");
        content.push('\n');
        fs::write(path, content).expect("write NDJSON trace");
    }
}

fn make_tx(transfer_id: &str, client_req_id: &str, fp: &str) -> HandoverTransaction {
    HandoverTransaction::new(
        transfer_id,
        client_req_id,
        100,
        1,
        200,
        2,
        vec![SessionInventoryEntry::pty("pty-0")],
        vec![FdRole::canonical_listener(), FdRole::pty_master("pty-0")],
        fp,
    )
}

#[test]
fn trace_export_handover() {
    let out_dir = trace_out_dir();

    // -------------------------------------------------------------------------
    // 1. Happy path + duplicate replay + frame/request conflicts + commit
    // -------------------------------------------------------------------------
    let mut ledger = HandoverIdempotencyLedger::new();
    let mut tw = TraceWriter::new();

    let tid = "t-happy";
    let rid = "r-happy";
    let fp = "fp-1";

    let reg1 = ledger
        .register_or_reuse(make_tx(tid, rid, fp))
        .expect("register new tx");
    assert!(matches!(reg1, IdempotentResult::New));
    tw.push(
        "request_register",
        HandoverState::Active,
        HandoverState::Active,
        true,
        0,
        -1,
        "",
        tid,
        rid,
        fp,
    );

    let reg2 = ledger
        .register_or_reuse(make_tx(tid, rid, fp))
        .expect("reuse identical tx");
    assert!(matches!(reg2, IdempotentResult::Reused(_)));
    tw.push(
        "request_register",
        HandoverState::Active,
        HandoverState::Active,
        true,
        0,
        -1,
        "",
        tid,
        rid,
        fp,
    );

    let conflict_reg = ledger.register_or_reuse(make_tx(tid, rid, "fp-conflict"));
    assert!(matches!(
        conflict_reg,
        Err(HandoverError::FingerprintConflict { .. })
    ));
    tw.push(
        "request_conflict",
        HandoverState::Active,
        HandoverState::Active,
        false,
        0,
        -1,
        "",
        tid,
        rid,
        "fp-conflict",
    );

    // Illegal Active -> Retired jump must be rejected by real code
    {
        let tx = ledger.get_mut_by_transfer_id(tid).unwrap();
        let from = tx.state();
        let res = tx.transition_to(HandoverState::Retired);
        assert!(matches!(
            res,
            Err(HandoverError::InvalidTransition {
                from: HandoverState::Active,
                to: HandoverState::Retired,
                ..
            })
        ));
        tw.push_illegal(
            from,
            tx.state(),
            HandoverState::Retired,
            tx.frame_receipt_ledger().next_expected_sequence(),
            tid,
            rid,
            fp,
        );
    }

    // Active -> Preparing
    {
        let tx = ledger.get_mut_by_transfer_id(tid).unwrap();
        let from = tx.state();
        tx.prepare().expect("prepare");
        tw.push(
            "prepare",
            from,
            tx.state(),
            true,
            tx.frame_receipt_ledger().next_expected_sequence(),
            -1,
            "",
            tid,
            rid,
            fp,
        );
    }

    // Preparing -> Frozen
    {
        let tx = ledger.get_mut_by_transfer_id(tid).unwrap();
        let from = tx.state();
        tx.freeze(Some("manifest-sha256".into())).expect("freeze");
        tw.push(
            "freeze",
            from,
            tx.state(),
            true,
            tx.frame_receipt_ledger().next_expected_sequence(),
            -1,
            "",
            tid,
            rid,
            fp,
        );
    }

    // Frozen -> Transferring
    {
        let tx = ledger.get_mut_by_transfer_id(tid).unwrap();
        let from = tx.state();
        tx.start_transfer().expect("start_transfer");
        tw.push(
            "start_transfer",
            from,
            tx.state(),
            true,
            tx.frame_receipt_ledger().next_expected_sequence(),
            -1,
            "",
            tid,
            rid,
            fp,
        );
    }

    // Frame 0 accepted
    let f0 = FrameId::new(tid, 0, Some(0), vec![FdRole::canonical_listener()], "d0");
    let out0 = ledger.record_frame(f0.clone()).expect("accept frame 0");
    assert!(matches!(out0, FrameReceiptOutcome::Accepted(_)));
    {
        let tx = ledger.get_by_transfer_id(tid).unwrap();
        tw.push(
            "record_frame",
            tx.state(),
            tx.state(),
            true,
            tx.frame_receipt_ledger().next_expected_sequence(),
            0,
            "d0",
            tid,
            rid,
            fp,
        );
    }

    // Duplicate frame 0 replayed
    let dup0 = ledger.record_frame(f0).expect("duplicate replay frame 0");
    assert!(dup0.is_duplicate());
    assert_eq!(dup0.ack().status, FrameAckStatus::DuplicateReplayed);
    {
        let tx = ledger.get_by_transfer_id(tid).unwrap();
        tw.push(
            "frame_duplicate",
            tx.state(),
            tx.state(),
            true,
            tx.frame_receipt_ledger().next_expected_sequence(),
            0,
            "d0",
            tid,
            rid,
            fp,
        );
    }

    // Conflicting frame 0 rejected
    let f0_bad = FrameId::new(tid, 0, Some(0), vec![FdRole::canonical_listener()], "d-bad");
    let conf0 = ledger.record_frame(f0_bad);
    assert!(matches!(conf0, Err(HandoverError::FrameConflict { sequence: 0, .. })));
    {
        let tx = ledger.get_by_transfer_id(tid).unwrap();
        tw.push(
            "frame_conflict",
            tx.state(),
            tx.state(),
            false,
            tx.frame_receipt_ledger().next_expected_sequence(),
            0,
            "d-bad",
            tid,
            rid,
            fp,
        );
    }

    // Frame 1 accepted
    let f1 = FrameId::new(tid, 1, Some(1), vec![FdRole::pty_master("pty-0")], "d1");
    let out1 = ledger.record_frame(f1).expect("accept frame 1");
    assert!(matches!(out1, FrameReceiptOutcome::Accepted(_)));
    {
        let tx = ledger.get_by_transfer_id(tid).unwrap();
        assert!(tx.are_all_expected_roles_received());
        tw.push(
            "record_frame",
            tx.state(),
            tx.state(),
            true,
            tx.frame_receipt_ledger().next_expected_sequence(),
            1,
            "d1",
            tid,
            rid,
            fp,
        );
    }

    // Transferring -> CommitReady
    {
        let tx = ledger.get_mut_by_transfer_id(tid).unwrap();
        let from = tx.state();
        tx.mark_commit_ready("nonce-42").expect("mark_commit_ready");
        tw.push(
            "mark_commit_ready",
            from,
            tx.state(),
            true,
            tx.frame_receipt_ledger().next_expected_sequence(),
            -1,
            "",
            tid,
            rid,
            fp,
        );
    }

    // CommitReady -> Retired
    {
        let tx = ledger.get_mut_by_transfer_id(tid).unwrap();
        let from = tx.state();
        let res = tx.commit("nonce-42").expect("commit");
        assert_eq!(res.state, HandoverState::Retired);
        tw.push(
            "commit",
            from,
            tx.state(),
            true,
            tx.frame_receipt_ledger().next_expected_sequence(),
            -1,
            "",
            tid,
            rid,
            fp,
        );
    }

    // Rollback after Retired is rejected
    {
        let tx = ledger.get_mut_by_transfer_id(tid).unwrap();
        let from = tx.state();
        assert_eq!(tx.rollback("post-commit"), Err(HandoverError::AlreadyCommitted));
        tw.push_illegal(
            from,
            tx.state(),
            HandoverState::Active,
            tx.frame_receipt_ledger().next_expected_sequence(),
            tid,
            rid,
            fp,
        );
    }

    let happy_path = out_dir.join("handover_happy_commit.ndjson");
    tw.write_to(&happy_path);

    // -------------------------------------------------------------------------
    // 2. Rollback from every pre-commit state (Preparing, Frozen, Transferring, CommitReady)
    // -------------------------------------------------------------------------
    let mut rtw = TraceWriter::new();
    let rb_tid = "t-rollback";
    let rb_rid = "r-rollback";
    let rb_fp = "fp-rb";

    for stage in 0..4 {
        let mut tx = make_tx(rb_tid, rb_rid, rb_fp);

        // Active -> Preparing
        let from = tx.state();
        tx.prepare().expect("prepare");
        rtw.push(
            "prepare",
            from,
            tx.state(),
            true,
            tx.frame_receipt_ledger().next_expected_sequence(),
            -1,
            "",
            rb_tid,
            rb_rid,
            rb_fp,
        );

        if stage >= 1 {
            let from = tx.state();
            tx.freeze(Some("m".into())).expect("freeze");
            rtw.push(
                "freeze",
                from,
                tx.state(),
                true,
                tx.frame_receipt_ledger().next_expected_sequence(),
                -1,
                "",
                rb_tid,
                rb_rid,
                rb_fp,
            );
        }
        if stage >= 2 {
            let from = tx.state();
            tx.start_transfer().expect("start_transfer");
            rtw.push(
                "start_transfer",
                from,
                tx.state(),
                true,
                tx.frame_receipt_ledger().next_expected_sequence(),
                -1,
                "",
                rb_tid,
                rb_rid,
                rb_fp,
            );
            let frame = FrameId::new(rb_tid, 0, Some(0), vec![FdRole::canonical_listener()], "d0");
            tx.record_frame(frame).expect("record frame 0");
            rtw.push(
                "record_frame",
                tx.state(),
                tx.state(),
                true,
                tx.frame_receipt_ledger().next_expected_sequence(),
                0,
                "d0",
                rb_tid,
                rb_rid,
                rb_fp,
            );
        }
        if stage >= 3 {
            let frame1 = FrameId::new(
                rb_tid,
                1,
                Some(1),
                vec![FdRole::pty_master("pty-0")],
                "d1",
            );
            tx.record_frame(frame1).expect("record frame 1");
            rtw.push(
                "record_frame",
                tx.state(),
                tx.state(),
                true,
                tx.frame_receipt_ledger().next_expected_sequence(),
                1,
                "d1",
                rb_tid,
                rb_rid,
                rb_fp,
            );
            let from = tx.state();
            tx.mark_commit_ready("nonce-rb").expect("mark_commit_ready");
            rtw.push(
                "mark_commit_ready",
                from,
                tx.state(),
                true,
                tx.frame_receipt_ledger().next_expected_sequence(),
                -1,
                "",
                rb_tid,
                rb_rid,
                rb_fp,
            );
        }

        let from = tx.state();
        tx.rollback("simulated crash").expect("rollback");
        assert_eq!(tx.state(), HandoverState::Active);
        rtw.push(
            "rollback",
            from,
            tx.state(),
            true,
            tx.frame_receipt_ledger().next_expected_sequence(),
            -1,
            "",
            rb_tid,
            rb_rid,
            rb_fp,
        );
    }

    let rollback_path = out_dir.join("handover_rollback.ndjson");
    rtw.write_to(&rollback_path);

    // -------------------------------------------------------------------------
    // 3. Negative mutated trace: illegal Active -> Retired jump (must fail TLC!)
    // -------------------------------------------------------------------------
    let mut ntw = TraceWriter::new();
    ntw.push(
        "commit",
        HandoverState::Active,
        HandoverState::Retired,
        true,
        0,
        -1,
        "",
        "t-neg",
        "r-neg",
        "fp-neg",
    );
    let negative_path = out_dir.join("invalid_active_to_retired.ndjson");
    ntw.write_to(&negative_path);

    assert!(happy_path.exists());
    assert!(rollback_path.exists());
    assert!(negative_path.exists());
}
