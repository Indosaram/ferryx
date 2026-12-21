//! Kani bounded model checking proof harnesses for `ferryx-core`.
//!
//! Run via `bun scripts/run-kani.mjs` or:
//! `cargo kani --manifest-path crates/ferryx-core/Cargo.toml --no-default-features`

use crate::framing::{
    decode_terminal_output_frame, encode_terminal_output_frame, TerminalReplayGapFields,
    TERMINAL_OUTPUT_FRAME_FIXED_BYTES, TERMINAL_OUTPUT_FRAME_HAS_DAEMON_EPOCH,
    TERMINAL_OUTPUT_FRAME_HAS_GAP, TERMINAL_OUTPUT_FRAME_HAS_SEQUENCE,
    TERMINAL_OUTPUT_FRAME_VERSION, TERMINAL_OUTPUT_FRAME_VERSION_V2,
};
use crate::handover::{
    FrameId, FrameReceiptDecision, FrameReceiptLedger, HandoverError, HandoverState,
    HandoverTransaction,
};
use crate::ring_buffer::{
    chunk_byte_offset, plan_ring_eviction, validate_chunk_sequence, ReplayGap,
};
use crate::worktree_jail::is_within_root;

fn any_handover_state() -> HandoverState {
    let idx: u8 = kani::any();
    kani::assume(idx < 6);
    match idx {
        0 => HandoverState::Active,
        1 => HandoverState::Preparing,
        2 => HandoverState::Frozen,
        3 => HandoverState::Transferring,
        4 => HandoverState::CommitReady,
        _ => HandoverState::Retired,
    }
}

// ============================================================================
// Handover State Machine & Idempotency Ledger
// ============================================================================

#[kani::proof]
fn handover_retired_is_irreversible() {
    let target = any_handover_state();
    assert!(!HandoverState::Retired.can_transition_to(target));
    assert!(HandoverState::Retired.is_terminal());
    assert!(!HandoverState::Retired.is_pre_commit());

    // Verify rollback from Retired is unconditionally rejected without mutating state.
    let mut tx = HandoverTransaction::new_simple("t-kani", "r-kani", 1, 10, 2, 20, "fp-kani");
    tx.state = HandoverState::Retired;
    assert_eq!(tx.rollback("attempt"), Err(HandoverError::AlreadyCommitted));
    assert_eq!(tx.state(), HandoverState::Retired);
}

#[kani::proof]
fn handover_no_illegal_state_jump() {
    let from = any_handover_state();
    let to = any_handover_state();

    let expected_legal = matches!(
        (from, to),
        (HandoverState::Active, HandoverState::Preparing)
            | (HandoverState::Preparing, HandoverState::Frozen)
            | (HandoverState::Frozen, HandoverState::Transferring)
            | (HandoverState::Transferring, HandoverState::CommitReady)
            | (HandoverState::CommitReady, HandoverState::Retired)
            | (HandoverState::Preparing, HandoverState::Active)
            | (HandoverState::Frozen, HandoverState::Active)
            | (HandoverState::Transferring, HandoverState::Active)
            | (HandoverState::CommitReady, HandoverState::Active)
    );

    assert_eq!(from.can_transition_to(to), expected_legal);
    assert_eq!(from.is_terminal(), from == HandoverState::Retired);
    assert_eq!(
        from.is_pre_commit(),
        from != HandoverState::Active && from != HandoverState::Retired
    );
}

#[kani::proof]
#[kani::unwind(4)]
fn handover_frame_ledger_no_conflicting_ack() {
    let same_digest: bool = kani::any();
    let same_ordinal: bool = kani::any();

    let first = FrameId::new("t1", 0, Some(0), Vec::new(), "d0");
    let first_decision = FrameReceiptLedger::decide_frame_receipt("t1", false, 0, None, &first);
    assert_eq!(
        first_decision,
        FrameReceiptDecision::Accept { next_sequence: 1 }
    );

    let second = FrameId::new(
        "t1",
        0,
        if same_ordinal { Some(0) } else { Some(1) },
        Vec::new(),
        if same_digest { "d0" } else { "d1" },
    );
    let second_decision =
        FrameReceiptLedger::decide_frame_receipt("t1", true, 1, Some(&first), &second);
    if same_digest && same_ordinal {
        assert_eq!(second_decision, FrameReceiptDecision::DuplicateReplay);
    } else {
        assert_eq!(second_decision, FrameReceiptDecision::FrameConflict);
    }

    // Sequence overflow boundary: u64::MAX must be rejected before state mutation.
    let overflow_frame = FrameId::new("t1", u64::MAX, Some(0), Vec::new(), "d0");
    assert_eq!(
        FrameReceiptLedger::decide_frame_receipt("t1", true, u64::MAX, None, &overflow_frame),
        FrameReceiptDecision::SequenceOverflow
    );
}

// ============================================================================
// Ring Buffer Sequence Numbers, Eviction & ReplayGap
// ============================================================================

#[kani::proof]
fn ring_buffer_sequence_monotonic_no_wrap() {
    let prev_seq: u64 = kani::any();
    let seq: u64 = kani::any();
    let next_seq: u64 = kani::any();

    if validate_chunk_sequence(seq, prev_seq, next_seq).is_ok() {
        assert!(next_seq > 0);
        assert!(seq > 0);
        assert!(seq > prev_seq);
        assert!(seq < next_seq);
        // Advancing from `seq` cannot wrap u64 because `seq < next_seq <= u64::MAX`.
        assert!(seq.checked_add(1).is_some());
    }
}

#[kani::proof]
#[kani::unwind(6)]
fn ring_buffer_eviction_and_contiguous_offsets() {
    let lens: [usize; 4] = [kani::any(), kani::any(), kani::any(), kani::any()];
    let capacity: usize = kani::any();
    kani::assume(lens[0] <= 1024);
    kani::assume(lens[1] <= 1024);
    kani::assume(lens[2] <= 1024);
    kani::assume(lens[3] <= 1024);
    kani::assume(capacity <= 4096);

    let (evict, remaining) = plan_ring_eviction(&lens, capacity);
    assert!(evict <= lens.len());

    let mut expected_remaining = 0usize;
    for i in evict..lens.len() {
        expected_remaining += lens[i];
    }
    assert_eq!(remaining, expected_remaining);
    if evict < lens.len() {
        assert!(remaining <= capacity);
    } else {
        assert_eq!(remaining, 0);
    }

    let idx: usize = kani::any();
    kani::assume(idx < lens.len());
    let (start, end) = chunk_byte_offset(&lens, idx).expect("bounded offsets cannot overflow");
    assert_eq!(end - start, lens[idx]);
    if idx + 1 < lens.len() {
        let (next_start, _) =
            chunk_byte_offset(&lens, idx + 1).expect("bounded next offset cannot overflow");
        assert_eq!(end, next_start);
    }
}

#[kani::proof]
fn ring_buffer_replay_gap_iff_evicted() {
    let requested_after: u64 = kani::any();
    let available_from: u64 = kani::any();
    let next_seq: u64 = kani::any();

    let gap = ReplayGap::compute(requested_after, available_from);
    let evicted = available_from >= 2 && requested_after < available_from - 1;
    assert_eq!(gap.is_some(), evicted);

    if let Some(g) = gap {
        assert_eq!(g.requested_after_sequence, requested_after);
        assert_eq!(g.available_from_sequence, available_from);
        if available_from <= next_seq {
            assert_eq!(g.validate(next_seq), Ok(()));
        } else {
            assert!(g.validate(next_seq).is_err());
        }
    }
}

// ============================================================================
// Framing v1 / v2 Round-Trip & Panic Freedom
// ============================================================================

#[kani::proof]
#[kani::unwind(6)]
fn framing_roundtrip_v1_header() {
    let session_id = "s1";
    let data: [u8; 4] = kani::any();

    let has_seq: bool = kani::any();
    let has_epoch: bool = kani::any();
    let sequence = if has_seq { Some(kani::any()) } else { None };
    let daemon_epoch = if has_epoch { Some(kani::any()) } else { None };

    let encoded = encode_terminal_output_frame(session_id, &data, sequence, daemon_epoch, None)
        .expect("v1 encode succeeds");
    let decoded = decode_terminal_output_frame(&encoded).expect("v1 decode must succeed");

    assert_eq!(decoded.version, TERMINAL_OUTPUT_FRAME_VERSION);
    assert_eq!((decoded.flags & TERMINAL_OUTPUT_FRAME_HAS_GAP) != 0, false);
    assert_eq!(
        (decoded.flags & TERMINAL_OUTPUT_FRAME_HAS_SEQUENCE) != 0,
        has_seq
    );
    assert_eq!(
        (decoded.flags & TERMINAL_OUTPUT_FRAME_HAS_DAEMON_EPOCH) != 0,
        has_epoch
    );
    assert_eq!(decoded.session_id, session_id);
    assert_eq!(decoded.sequence, sequence);
    assert_eq!(decoded.daemon_epoch, daemon_epoch);
    assert_eq!(decoded.gap, None);
    assert_eq!(decoded.data, &data);
}

#[kani::proof]
#[kani::unwind(6)]
fn framing_roundtrip_v2_gap_header() {
    let session_id = "s2";
    let data: [u8; 4] = kani::any();

    let has_seq: bool = kani::any();
    let has_epoch: bool = kani::any();
    let sequence = if has_seq { Some(kani::any()) } else { None };
    let daemon_epoch = if has_epoch { Some(kani::any()) } else { None };
    let gap = TerminalReplayGapFields {
        requested_after_sequence: kani::any(),
        available_from_sequence: kani::any(),
        start_sequence: kani::any(),
        end_sequence: kani::any(),
    };

    let encoded =
        encode_terminal_output_frame(session_id, &data, sequence, daemon_epoch, Some(gap))
            .expect("v2 encode succeeds");
    let decoded = decode_terminal_output_frame(&encoded).expect("v2 decode must succeed");

    assert_eq!(decoded.version, TERMINAL_OUTPUT_FRAME_VERSION_V2);
    assert_eq!((decoded.flags & TERMINAL_OUTPUT_FRAME_HAS_GAP) != 0, true);
    assert_eq!(
        (decoded.flags & TERMINAL_OUTPUT_FRAME_HAS_SEQUENCE) != 0,
        has_seq
    );
    assert_eq!(
        (decoded.flags & TERMINAL_OUTPUT_FRAME_HAS_DAEMON_EPOCH) != 0,
        has_epoch
    );
    assert_eq!(decoded.session_id, session_id);
    assert_eq!(decoded.sequence, sequence);
    assert_eq!(decoded.daemon_epoch, daemon_epoch);
    assert_eq!(decoded.gap, Some(gap));
    assert_eq!(decoded.data, &data);
}

#[kani::proof]
#[kani::unwind(10)]
fn framing_decode_arbitrary_bytes_never_panics() {
    let buf: [u8; 64] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= 64);

    // Keep std::str::from_utf8 bounded for CBMC while covering every protocol branch:
    // truncation, version/flag mismatch, session-id overflow (> 64), and v2 gap-field
    // boundaries (20 fixed + 4 sid + 32 gap = 56 <= 64, covering truncated/exact/payload).
    if len >= TERMINAL_OUTPUT_FRAME_FIXED_BYTES {
        let sid_len = u16::from_le_bytes([buf[2], buf[3]]) as usize;
        kani::assume(sid_len <= 4 || sid_len > 64);
    }

    let _ = decode_terminal_output_frame(&buf[..len]);
}

// ============================================================================
// Worktree Path Jail Containment
// ============================================================================

fn assume_bounded_path_bytes(bytes: &[u8]) {
    for &b in bytes {
        kani::assume(matches!(
            b,
            b'/' | b'\\' | b'.' | b'-' | b'\0' | b'a' | b'b'
        ));
    }
}

#[kani::proof]
#[kani::unwind(8)]
fn worktree_jail_never_accepts_outside_root() {
    let buf: [u8; 6] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= 6);
    assume_bounded_path_bytes(&buf[..len]);

    // SAFETY: `assume_bounded_path_bytes` constrains every byte in `buf[..len]` to ASCII.
    let candidate = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
    if is_within_root("/a", candidate) == Ok(true) {
        // Must be absolute POSIX path with no control chars or parent traversal.
        assert!(buf[0] == b'/');
        assert!(!buf[..len].contains(&b'\0'));
        // Must contain component "a" (not just "/" or "/b").
        assert!(buf[..len].contains(&b'a'));
        // Must not be a sibling prefix like "/ab" or "/a-b".
        if len >= 3 && buf[1] == b'a' {
            assert!(buf[2] == b'/' || buf[2] == b'\\');
        }
    }
}

#[kani::proof]
#[kani::unwind(8)]
fn worktree_jail_rejects_sibling_prefix_confusion() {
    let mut buf: [u8; 6] = kani::any();
    let len: usize = kani::any();
    kani::assume((3..=6).contains(&len));

    // Fix the "/a" root prefix and keep suffix bytes symbolic across the path alphabet.
    buf[0] = b'/';
    buf[1] = b'a';
    assume_bounded_path_bytes(&buf[2..len]);
    // Any non-separator byte immediately after "/a" creates a sibling prefix.
    kani::assume(buf[2] != b'/' && buf[2] != b'\\');

    // SAFETY: `buf[..2]` is ASCII "/a" and `assume_bounded_path_bytes` constrains the suffix to ASCII.
    let candidate = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
    assert_ne!(is_within_root("/a", candidate), Ok(true));
}
