use std::collections::{BTreeMap, BTreeSet, VecDeque};

use ferryx_core::framing::{
    decode_terminal_output_frame, encode_terminal_output_frame, TerminalReplayGapFields,
    TERMINAL_OUTPUT_FRAME_VERSION, TERMINAL_OUTPUT_FRAME_VERSION_V2,
};
use ferryx_core::handover::{
    FdRole, FrameAckStatus, FrameId, FrameReceiptOutcome, HandoverError, HandoverState,
    HandoverTransaction, SessionInventoryEntry,
};
use ferryx_core::protocol_kernels::{
    resolve_agent_state, sanitize_activity_state, AgentActivity, AgentBlockedKind, AgentOutcome,
    AgentStateEffect, AgentStateInput, AgentStateOrigin, AgentStateWord, DeviceGrantKernel,
    ProgramReport, ProgramReportState, SessionLifecycleRegistryKernel, SessionProcessState,
};
use ferryx_core::ring_buffer::{
    chunk_byte_offset, plan_ring_eviction, validate_chunk_sequence, ReplayGap,
};
use ferryx_core::worktree_jail::{ensure_within_root, is_within_root, JailError};
use proptest::prelude::*;

// ---------------------------------------------------------------------------
// 1. HandoverTransaction stateful sequence verification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum HandoverOp {
    Prepare,
    Freeze {
        digest: Option<u8>,
    },
    StartTransfer,
    RecordFrame {
        seq_offset: i64,
        digest_tag: u8,
        role_idx: u8,
    },
    MarkCommitReady {
        valid_nonce: bool,
    },
    Commit {
        use_matching_nonce: bool,
    },
    Rollback,
    TransitionTo(HandoverState),
}

fn arb_handover_state() -> impl Strategy<Value = HandoverState> {
    prop_oneof![
        Just(HandoverState::Active),
        Just(HandoverState::Preparing),
        Just(HandoverState::Frozen),
        Just(HandoverState::Transferring),
        Just(HandoverState::CommitReady),
        Just(HandoverState::Retired),
    ]
}

fn arb_handover_op() -> impl Strategy<Value = HandoverOp> {
    prop_oneof![
        Just(HandoverOp::Prepare),
        any::<Option<u8>>().prop_map(|digest| HandoverOp::Freeze { digest }),
        Just(HandoverOp::StartTransfer),
        (-2i64..=3i64, 0u8..4u8, 0u8..3u8).prop_map(|(seq_offset, digest_tag, role_idx)| {
            HandoverOp::RecordFrame {
                seq_offset,
                digest_tag,
                role_idx,
            }
        }),
        any::<bool>().prop_map(|valid_nonce| HandoverOp::MarkCommitReady { valid_nonce }),
        any::<bool>().prop_map(|use_matching_nonce| HandoverOp::Commit { use_matching_nonce }),
        Just(HandoverOp::Rollback),
        arb_handover_state().prop_map(HandoverOp::TransitionTo),
    ]
}

fn role_for_idx(idx: u8) -> FdRole {
    match idx % 3 {
        0 => FdRole::canonical_listener(),
        1 => FdRole::pty_master("pty-1"),
        _ => FdRole::persistent_daemon_lock(),
    }
}

proptest! {
    #[test]
    fn proptest_handover_transaction_stateful_sequences(
        ops in prop::collection::vec(arb_handover_op(), 1..80)
    ) {
        let mut tx = HandoverTransaction::new(
            "xfer-prop-1",
            "req-prop-1",
            100,
            1,
            200,
            2,
            vec![SessionInventoryEntry::pty("pty-1")],
            vec![FdRole::canonical_listener(), FdRole::pty_master("pty-1")],
            "fp-prop-1",
        );

        let mut model_state = HandoverState::Active;
        let mut model_nonce: Option<String> = None;
        let mut model_frames: BTreeMap<u64, FrameId> = BTreeMap::new();
        let mut next_seq = 0u64;
        let mut retired_seen = false;

        for op in ops {
            let prev_state = tx.state();
            prop_assert_eq!(prev_state, model_state);

            if retired_seen {
                prop_assert_eq!(prev_state, HandoverState::Retired);
            }

            match op {
                HandoverOp::Prepare => {
                    let res = tx.prepare();
                    if model_state.can_transition_to(HandoverState::Preparing) {
                        prop_assert!(res.is_ok());
                        model_state = HandoverState::Preparing;
                    } else {
                        prop_assert!(res.is_err());
                    }
                }
                HandoverOp::Freeze { digest } => {
                    let d = digest.map(|b| format!("sha256-{b:02x}"));
                    let res = tx.freeze(d.clone());
                    if model_state.can_transition_to(HandoverState::Frozen) {
                        prop_assert!(res.is_ok());
                        prop_assert_eq!(tx.manifest_digest(), d.as_deref());
                        model_state = HandoverState::Frozen;
                    } else {
                        prop_assert!(res.is_err());
                    }
                }
                HandoverOp::StartTransfer => {
                    let res = tx.start_transfer();
                    if model_state.can_transition_to(HandoverState::Transferring) {
                        prop_assert!(res.is_ok());
                        model_state = HandoverState::Transferring;
                    } else {
                        prop_assert!(res.is_err());
                    }
                }
                HandoverOp::RecordFrame { seq_offset, digest_tag, role_idx } => {
                    let seq = if seq_offset < 0 {
                        next_seq.saturating_sub(seq_offset.unsigned_abs())
                    } else {
                        next_seq.saturating_add(seq_offset as u64)
                    };
                    let frame = FrameId::new(
                        "xfer-prop-1",
                        seq,
                        Some(0),
                        vec![role_for_idx(role_idx)],
                        format!("digest-{digest_tag}"),
                    );
                    let res = tx.record_frame(frame.clone());
                    if model_state != HandoverState::Transferring {
                        prop_assert!(matches!(res, Err(HandoverError::InvalidState { .. })), "expected InvalidState, got {:?}", res);
                    } else if let Some(existing) = model_frames.get(&seq) {
                        if existing == &frame {
                            let outcome = res.expect("duplicate frame should replay ACK");
                            prop_assert!(matches!(outcome, FrameReceiptOutcome::DuplicateReplayAck(_)));
                            prop_assert_eq!(outcome.ack().status, FrameAckStatus::DuplicateReplayed);
                            prop_assert_eq!(outcome.ack().frame_sequence, seq);
                        } else {
                            prop_assert!(matches!(res, Err(HandoverError::FrameConflict { .. })), "expected FrameConflict, got {:?}", res);
                        }
                    } else if model_frames.is_empty() && next_seq == 0 && (seq == 0 || seq == 1) {
                        let outcome = res.expect("initial frame 0 or 1 should be accepted");
                        prop_assert!(!outcome.is_duplicate());
                        prop_assert_eq!(outcome.ack().status, FrameAckStatus::Accepted);
                        model_frames.insert(seq, frame);
                        next_seq = seq + 1;
                    } else if seq == next_seq {
                        let outcome = res.expect("in-order frame should be accepted");
                        prop_assert!(!outcome.is_duplicate());
                        prop_assert_eq!(outcome.ack().status, FrameAckStatus::Accepted);
                        model_frames.insert(seq, frame);
                        next_seq = seq + 1;
                    } else {
                        prop_assert!(matches!(res, Err(HandoverError::FrameOutOfOrder { .. })), "expected FrameOutOfOrder, got {:?}", res);
                    }
                }
                HandoverOp::MarkCommitReady { valid_nonce } => {
                    let nonce = if valid_nonce {
                        format!("nonce-{}", model_frames.len())
                    } else {
                        "   ".to_string()
                    };
                    let expected_roles = [
                        FdRole::canonical_listener(),
                        FdRole::pty_master("pty-1"),
                    ];
                    let all_roles_received = expected_roles.iter().all(|role| {
                        model_frames.values().any(|f| f.fd_roles.contains(role))
                    });
                    let res = tx.mark_commit_ready(nonce.clone());
                    if !model_state.can_transition_to(HandoverState::CommitReady) {
                        prop_assert!(res.is_err());
                    } else if !valid_nonce {
                        prop_assert!(matches!(res, Err(HandoverError::EmptyCommitNonce)));
                    } else if !all_roles_received {
                        prop_assert!(
                            matches!(res, Err(HandoverError::MissingExpectedFdRoles { .. })),
                            "expected MissingExpectedFdRoles, got {:?}",
                            res
                        );
                    } else {
                        prop_assert!(res.is_ok());
                        model_nonce = Some(nonce);
                        model_state = HandoverState::CommitReady;
                    }
                }
                HandoverOp::Commit { use_matching_nonce } => {
                    let candidate = match (&model_nonce, use_matching_nonce) {
                        (Some(n), true) => n.as_str(),
                        _ => "wrong-nonce",
                    };
                    let expected_roles = [
                        FdRole::canonical_listener(),
                        FdRole::pty_master("pty-1"),
                    ];
                    let all_roles_received = expected_roles.iter().all(|role| {
                        model_frames.values().any(|f| f.fd_roles.contains(role))
                    });
                    let res = tx.commit(candidate);
                    if !model_state.can_transition_to(HandoverState::Retired) {
                        prop_assert!(res.is_err());
                    } else if !all_roles_received {
                        prop_assert!(
                            matches!(res, Err(HandoverError::MissingExpectedFdRoles { .. })),
                            "expected MissingExpectedFdRoles, got {:?}",
                            res
                        );
                    } else if model_nonce.as_deref() == Some(candidate) {
                        let committed = res.expect("matching nonce should commit");
                        prop_assert_eq!(committed.state, HandoverState::Retired);
                        prop_assert_eq!(committed.frames_received, model_frames.len());
                        model_state = HandoverState::Retired;
                        retired_seen = true;
                    } else {
                        prop_assert!(res.is_err());
                    }
                }
                HandoverOp::Rollback => {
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
                HandoverOp::TransitionTo(target) => {
                    let allowed =
                        target != HandoverState::Retired && model_state.can_transition_to(target);
                    let res = tx.transition_to(target);
                    if allowed {
                        prop_assert!(res.is_ok());
                        model_state = target;
                    } else {
                        prop_assert!(res.is_err());
                    }
                }
            }

            // Retired is irreversibly terminal
            if retired_seen {
                prop_assert_eq!(tx.state(), HandoverState::Retired);
            }
            // Frame ledger size and expected sequence match model exactly
            prop_assert_eq!(tx.frame_receipt_ledger().len(), model_frames.len());
            prop_assert_eq!(tx.frame_receipt_ledger().next_expected_sequence(), next_seq);
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Ring-buffer publish / evict / ReplayGap & byte-exact reconstruction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum RingOp {
    Publish(Vec<u8>),
    SnapshotAfter(u64),
}

fn arb_ring_op() -> impl Strategy<Value = RingOp> {
    prop_oneof![
        prop::collection::vec(any::<u8>(), 1..32).prop_map(RingOp::Publish),
        (0u64..80u64).prop_map(RingOp::SnapshotAfter),
    ]
}

proptest! {
    #[test]
    fn proptest_ring_buffer_eviction_and_replay_gap(
        capacity in 1usize..96usize,
        ops in prop::collection::vec(arb_ring_op(), 1..80)
    ) {
        let mut ring: VecDeque<(u64, Vec<u8>)> = VecDeque::new();
        let mut full_history: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut next_sequence = 1u64;

        for op in ops {
            match op {
                RingOp::Publish(bytes) => {
                    let seq = next_sequence;
                    next_sequence += 1;
                    ring.push_back((seq, bytes.clone()));
                    full_history.push((seq, bytes));

                    let lens: Vec<usize> = ring.iter().map(|(_, b)| b.len()).collect();
                    let (evict_count, remaining_bytes) = plan_ring_eviction(&lens, capacity);
                    for _ in 0..evict_count {
                        ring.pop_front();
                    }

                    let actual_bytes: usize = ring.iter().map(|(_, b)| b.len()).sum();
                    prop_assert_eq!(actual_bytes, remaining_bytes);
                    prop_assert!(actual_bytes <= capacity);

                    // Validate sequence monotonicity and contiguous byte offsets
                    let retained_lens: Vec<usize> = ring.iter().map(|(_, b)| b.len()).collect();
                    let mut prev = 0u64;
                    let mut running = 0usize;
                    for (i, (s, b)) in ring.iter().enumerate() {
                        prop_assert_eq!(validate_chunk_sequence(*s, prev, next_sequence), Ok(()));
                        prop_assert_eq!(
                            chunk_byte_offset(&retained_lens, i),
                            Some((running, running + b.len()))
                        );
                        prev = *s;
                        running += b.len();
                    }
                    prop_assert_eq!(running, actual_bytes);
                }
                RingOp::SnapshotAfter(requested_after) => {
                    if let Some(&(available_from, _)) = ring.front() {
                        let gap = ReplayGap::compute(requested_after, available_from);
                        let expected_evicted = requested_after < available_from.saturating_sub(1);
                        prop_assert_eq!(gap.is_some(), expected_evicted);

                        if let Some(ref g) = gap {
                            prop_assert_eq!(g.validate(next_sequence), Ok(()));
                        } else {
                            // No gap means reconstructing bytes strictly after requested_after
                            // from the retained ring matches the ground-truth full history byte-for-byte.
                            let reconstructed: Vec<u8> = ring
                                .iter()
                                .filter(|(s, _)| *s > requested_after)
                                .flat_map(|(_, b)| b.iter().copied())
                                .collect();
                            let expected: Vec<u8> = full_history
                                .iter()
                                .filter(|(s, _)| *s > requested_after)
                                .flat_map(|(_, b)| b.iter().copied())
                                .collect();
                            prop_assert_eq!(reconstructed, expected);
                        }
                    } else if next_sequence > 1 {
                        // Ring is empty only when every pushed chunk exceeded capacity
                        let last_pushed = next_sequence - 1;
                        prop_assert!(full_history.last().unwrap().1.len() > capacity);
                        let gap = ReplayGap::compute(requested_after, next_sequence);
                        if requested_after < last_pushed {
                            prop_assert!(gap.is_some());
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Framing v1/v2 round-trip and arbitrary-byte fuzzing (no panics)
// ---------------------------------------------------------------------------

fn arb_gap_fields() -> impl Strategy<Value = TerminalReplayGapFields> {
    (any::<u64>(), any::<u64>(), any::<u64>(), any::<u64>()).prop_map(
        |(requested_after_sequence, available_from_sequence, start_sequence, end_sequence)| {
            TerminalReplayGapFields {
                requested_after_sequence,
                available_from_sequence,
                start_sequence,
                end_sequence,
            }
        },
    )
}

proptest! {
    #[test]
    fn proptest_framing_v1_v2_roundtrip(
        session_id in "[-_a-zA-Z0-9]{0,64}",
        data in prop::collection::vec(any::<u8>(), 0..256),
        sequence in any::<Option<u64>>(),
        daemon_epoch in any::<Option<u64>>(),
        gap in prop::option::of(arb_gap_fields()),
    ) {
        let encoded = encode_terminal_output_frame(&session_id, &data, sequence, daemon_epoch, gap)
            .expect("valid session_id length should encode");
        let decoded = decode_terminal_output_frame(&encoded)
            .expect("freshly encoded frame should decode");

        let expected_version = if gap.is_some() {
            TERMINAL_OUTPUT_FRAME_VERSION_V2
        } else {
            TERMINAL_OUTPUT_FRAME_VERSION
        };
        prop_assert_eq!(decoded.version, expected_version);
        prop_assert_eq!(decoded.session_id, session_id.as_str());
        prop_assert_eq!(decoded.sequence, sequence);
        prop_assert_eq!(decoded.daemon_epoch, daemon_epoch);
        prop_assert_eq!(decoded.gap, gap);
        prop_assert_eq!(decoded.data, data.as_slice());

        // Truncating any encoded frame before its payload must return Err (never panic)
        let header_and_meta_len = encoded.len() - data.len();
        if header_and_meta_len > 0 {
            let cut = header_and_meta_len - 1;
            prop_assert!(decode_terminal_output_frame(&encoded[..cut]).is_err());
        }
    }

    #[test]
    fn proptest_framing_arbitrary_bytes_no_panic(
        raw in prop::collection::vec(any::<u8>(), 0..192)
    ) {
        if let Ok(decoded) = decode_terminal_output_frame(&raw) {
            prop_assert!(
                decoded.version == TERMINAL_OUTPUT_FRAME_VERSION
                    || decoded.version == TERMINAL_OUTPUT_FRAME_VERSION_V2
            );
            let reencoded = encode_terminal_output_frame(
                decoded.session_id,
                decoded.data,
                decoded.sequence,
                decoded.daemon_epoch,
                decoded.gap,
            )
            .expect("decoded frame must re-encode cleanly");
            let redecoded = decode_terminal_output_frame(&reencoded)
                .expect("re-encoded frame must re-decode cleanly");
            prop_assert_eq!(redecoded, decoded);
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Worktree root-jail containment
// ---------------------------------------------------------------------------

fn arb_segment() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("a"),
        Just("sub"),
        Just("dir"),
        Just("."),
        Just(".."),
        Just(""),
        Just("-rf"),
        Just("bad\nname"),
        Just("repo-evil"),
    ]
}

proptest! {
    #[test]
    fn proptest_worktree_jail_containment(
        segments in prop::collection::vec(arb_segment(), 0..8),
        use_root_prefix in any::<bool>(),
    ) {
        let root = "/repo";
        let joined = segments.join("/");
        let candidate = if use_root_prefix {
            format!("{root}/{joined}")
        } else {
            format!("/{joined}")
        };

        let has_parent_traversal = segments.contains(&"..");
        let has_control = segments.iter().any(|s| s.chars().any(char::is_control));
        let last_non_dot = segments.iter().rev().find(|s| !s.is_empty() && **s != ".");
        let has_leading_dash_leaf = last_non_dot.is_some_and(|s| s.starts_with('-'));

        match ensure_within_root(root, &candidate) {
            Ok(norm) => {
                prop_assert!(!has_parent_traversal);
                prop_assert!(!has_control);
                prop_assert!(!has_leading_dash_leaf);
                prop_assert!(norm == root || norm.starts_with("/repo/"));
                prop_assert!(!norm.split('/').any(|seg| seg == ".."));
                prop_assert_eq!(is_within_root(root, &norm), Ok(true));
            }
            Err(JailError::EmptyPath) => {
                prop_assert!(candidate.is_empty());
            }
            Err(JailError::NotAbsolute) => {
                prop_assert!(!candidate.starts_with('/'));
            }
            Err(JailError::ParentTraversal) => {
                prop_assert!(has_parent_traversal);
            }
            Err(JailError::LeadingDashComponent) => {
                prop_assert!(has_leading_dash_leaf);
            }
            Err(JailError::ControlCharacter) => {
                prop_assert!(has_control);
            }
            Err(JailError::OutsideRoot) => {
                prop_assert!(!use_root_prefix);
                prop_assert!(!has_parent_traversal);
                prop_assert!(!has_control);
                prop_assert!(!has_leading_dash_leaf);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 5. SessionLifecycleRegistryKernel, AgentState kernel, DeviceGrantKernel
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum LifecycleOp {
    InsertStandby(u8),
    MarkRunning(u8),
    MarkHibernated(u8),
    MarkSuspended(u8),
    SetActive(u8, bool),
    MarkIdleAt(u8, u64),
    MarkBusy(u8),
    Remove(u8),
    QueryCandidates { now: u64, timeout: u64 },
}

fn arb_lifecycle_op() -> impl Strategy<Value = LifecycleOp> {
    prop_oneof![
        (0u8..5).prop_map(LifecycleOp::InsertStandby),
        (0u8..5).prop_map(LifecycleOp::MarkRunning),
        (0u8..5).prop_map(LifecycleOp::MarkHibernated),
        (0u8..5).prop_map(LifecycleOp::MarkSuspended),
        (0u8..5, any::<bool>()).prop_map(|(id, active)| LifecycleOp::SetActive(id, active)),
        (0u8..5, 0u64..1000).prop_map(|(id, ts)| LifecycleOp::MarkIdleAt(id, ts)),
        (0u8..5).prop_map(LifecycleOp::MarkBusy),
        (0u8..5).prop_map(LifecycleOp::Remove),
        (0u64..1000, 0u64..500)
            .prop_map(|(now, timeout)| LifecycleOp::QueryCandidates { now, timeout }),
    ]
}

fn arb_origin() -> impl Strategy<Value = AgentStateOrigin> {
    prop_oneof![
        Just(AgentStateOrigin::Agent),
        Just(AgentStateOrigin::ProcessReleased),
        Just(AgentStateOrigin::ProcessObserved),
        Just(AgentStateOrigin::ProcessDiscovered),
        Just(AgentStateOrigin::ManualReset),
        Just(AgentStateOrigin::Protocol),
    ]
}

fn arb_kind() -> impl Strategy<Value = Option<AgentBlockedKind>> {
    prop_oneof![
        Just(None),
        Just(Some(AgentBlockedKind::Permission)),
        Just(Some(AgentBlockedKind::Question)),
        Just(Some(AgentBlockedKind::Auth)),
    ]
}

/// A frame another well-formed producer could publish: an outcome only on `idle`, a kind only on
/// `blocked`, and a release or manual reset always `idle`.
fn arb_frame() -> impl Strategy<Value = AgentActivity> {
    (
        arb_origin(),
        prop_oneof![
            Just(AgentStateWord::Working),
            Just(AgentStateWord::Blocked),
            Just(AgentStateWord::Idle)
        ],
        prop_oneof![
            Just(None),
            Just(Some(AgentOutcome::Done)),
            Just(Some(AgentOutcome::Error))
        ],
        arb_kind(),
    )
        .prop_map(|(origin, word, outcome, kind)| {
            let word = if matches!(
                origin,
                AgentStateOrigin::ProcessReleased | AgentStateOrigin::ManualReset
            ) {
                AgentStateWord::Idle
            } else {
                word
            };
            AgentActivity {
                word: word.as_str().to_string(),
                origin,
                outcome: outcome.filter(|_| word == AgentStateWord::Idle),
                kind: kind.filter(|_| word == AgentStateWord::Blocked),
            }
        })
}

fn arb_agent_state_step() -> impl Strategy<Value = (AgentStateInput, AgentActivity)> {
    let report_state = prop_oneof![
        Just(ProgramReportState::Working),
        Just(ProgramReportState::Blocked),
        Just(ProgramReportState::Done),
        Just(ProgramReportState::Error),
        Just(ProgramReportState::Idle),
    ];
    let input = prop_oneof![
        Just(AgentStateInput::Report),
        (any::<bool>(), any::<bool>()).prop_map(|(is_snapshot, unchanged)| {
            AgentStateInput::Legacy {
                is_snapshot,
                unchanged,
            }
        }),
        prop::option::of((report_state, arb_kind())).prop_map(|report| AgentStateInput::Protocol(
            report.map(|(state, kind)| ProgramReport { state, kind })
        )),
        Just(AgentStateInput::ManualReset),
        Just(AgentStateInput::RemoteRelease),
        Just(AgentStateInput::ForegroundRelease),
        (any::<bool>(), any::<bool>(), any::<bool>()).prop_map(
            |(sighted, other_agent, replaced)| AgentStateInput::ForegroundObserved {
                sighted,
                other_agent: sighted && other_agent,
                replaced: sighted && other_agent && replaced,
            }
        ),
        any::<bool>().prop_map(|holds_live_provider| AgentStateInput::Discovered {
            holds_live_provider
        }),
    ];
    (input, arb_frame())
}

fn well_formed(activity: &AgentActivity) -> bool {
    let word = AgentStateWord::admit(&activity.word);
    word.is_some()
        && (activity.outcome.is_none() || word == Some(AgentStateWord::Idle))
        && (activity.kind.is_none() || word == Some(AgentStateWord::Blocked))
        && (!matches!(
            activity.origin,
            AgentStateOrigin::ProcessReleased | AgentStateOrigin::ManualReset
        ) || word == Some(AgentStateWord::Idle))
}

#[derive(Debug, Clone)]
enum GrantOp {
    Grant { ws: Vec<u8>, sess: Option<Vec<u8>> },
    Revoke,
    Attach { ws: u8, sess: Option<u8> },
    Detach,
    Select { ws: u8, sess: Option<u8> },
    Input,
}

fn arb_grant_op() -> impl Strategy<Value = GrantOp> {
    prop_oneof![
        (
            prop::collection::vec(0u8..3, 0..3),
            prop::option::of(prop::collection::vec(0u8..3, 0..3))
        )
            .prop_map(|(ws, sess)| GrantOp::Grant { ws, sess }),
        Just(GrantOp::Revoke),
        (0u8..3, prop::option::of(0u8..3)).prop_map(|(ws, sess)| GrantOp::Attach { ws, sess }),
        Just(GrantOp::Detach),
        (0u8..3, prop::option::of(0u8..3)).prop_map(|(ws, sess)| GrantOp::Select { ws, sess }),
        Just(GrantOp::Input),
    ]
}

fn ws_name(id: u8) -> String {
    format!("w{id}")
}

fn sess_name(id: u8) -> String {
    format!("s{id}")
}

proptest! {
    #[test]
    fn proptest_session_lifecycle_kernel_sequences(
        ops in prop::collection::vec(arb_lifecycle_op(), 1..80)
    ) {
        let mut reg = SessionLifecycleRegistryKernel::default();
        let mut active_set: BTreeSet<String> = BTreeSet::new();
        let mut state_map: BTreeMap<String, SessionProcessState> = BTreeMap::new();
        let mut idle_map: BTreeMap<String, Option<u64>> = BTreeMap::new();

        for op in ops {
            match op {
                LifecycleOp::InsertStandby(id) => {
                    let s = format!("sess-{id}");
                    reg.insert_standby(&s);
                    state_map.insert(s.clone(), SessionProcessState::Standby);
                    active_set.remove(&s);
                    idle_map.insert(s, None);
                }
                LifecycleOp::MarkRunning(id) => {
                    let s = format!("sess-{id}");
                    reg.mark_running(&s);
                    state_map.insert(s.clone(), SessionProcessState::Running);
                    idle_map.insert(s, None);
                }
                LifecycleOp::MarkHibernated(id) => {
                    let s = format!("sess-{id}");
                    reg.mark_hibernated(&s);
                    state_map.insert(s.clone(), SessionProcessState::Hibernated);
                    idle_map.insert(s, None);
                }
                LifecycleOp::MarkSuspended(id) => {
                    let s = format!("sess-{id}");
                    reg.mark_suspended(&s);
                    state_map.insert(s.clone(), SessionProcessState::Suspended);
                    idle_map.insert(s, None);
                }
                LifecycleOp::SetActive(id, active) => {
                    let s = format!("sess-{id}");
                    reg.set_active(&s, active);
                    state_map.entry(s.clone()).or_insert(SessionProcessState::Standby);
                    if active {
                        active_set.insert(s);
                    } else {
                        active_set.remove(&s);
                    }
                }
                LifecycleOp::MarkIdleAt(id, now) => {
                    let s = format!("sess-{id}");
                    reg.mark_idle_at(&s, now);
                    let st = *state_map.entry(s.clone()).or_insert(SessionProcessState::Standby);
                    let idle = idle_map.entry(s).or_insert(None);
                    if st == SessionProcessState::Running && idle.is_none() {
                        *idle = Some(now);
                    }
                }
                LifecycleOp::MarkBusy(id) => {
                    let s = format!("sess-{id}");
                    reg.mark_busy(&s);
                    if let Some(idle) = idle_map.get_mut(&s) {
                        *idle = None;
                    }
                }
                LifecycleOp::Remove(id) => {
                    let s = format!("sess-{id}");
                    reg.remove(&s);
                    state_map.remove(&s);
                    active_set.remove(&s);
                    idle_map.remove(&s);
                }
                LifecycleOp::QueryCandidates { now, timeout } => {
                    let candidates = reg.hibernation_candidates_at(now, timeout);
                    for c in &candidates {
                        prop_assert!(!active_set.contains(c));
                        prop_assert_eq!(state_map.get(c), Some(&SessionProcessState::Running));
                        let idle_since = idle_map.get(c).copied().flatten().expect("must have idle_since");
                        prop_assert!(now.saturating_sub(idle_since) >= timeout);
                    }
                    // Every eligible session must appear in candidates
                    for (s, st) in &state_map {
                        let eligible = *st == SessionProcessState::Running
                            && !active_set.contains(s)
                            && idle_map
                                .get(s)
                                .copied()
                                .flatten()
                                .is_some_and(|t| now.saturating_sub(t) >= timeout);
                        prop_assert_eq!(candidates.contains(s), eligible);
                    }
                }
            }
        }
    }

    #[test]
    fn proptest_agent_state_precedence(
        steps in prop::collection::vec(arb_agent_state_step(), 1..60),
        raw in "[ A-Za-z]{0,10}"
    ) {
        let mut retained: Option<AgentActivity> = None;
        for (input, frame) in steps {
            // The calling contracts the daemon keeps: an unchanged legacy frame equals the
            // retained one, a replacing sighting follows a release, a live provider needs a state.
            let input = match input {
                AgentStateInput::Legacy { is_snapshot, unchanged } => AgentStateInput::Legacy {
                    is_snapshot,
                    unchanged: unchanged && retained.as_ref() == Some(&frame),
                },
                AgentStateInput::ForegroundObserved { sighted, other_agent, replaced } => {
                    AgentStateInput::ForegroundObserved {
                        sighted,
                        other_agent,
                        replaced: replaced
                            && retained.as_ref().is_some_and(|previous| {
                                previous.origin == AgentStateOrigin::ProcessReleased
                            }),
                    }
                }
                AgentStateInput::Discovered { holds_live_provider } => AgentStateInput::Discovered {
                    holds_live_provider: holds_live_provider && retained.is_some(),
                },
                other => other,
            };
            let incoming = match input {
                AgentStateInput::Discovered { .. } => AgentActivity {
                    word: "idle".to_string(),
                    origin: AgentStateOrigin::ProcessDiscovered,
                    outcome: None,
                    kind: None,
                },
                _ => frame,
            };
            let previous = retained.clone();
            let effect = resolve_agent_state(previous.as_ref(), input);
            let next = effect.apply(previous.as_ref(), Some(&incoming));
            if effect == AgentStateEffect::Ignore {
                prop_assert_eq!(&next, &previous);
            }
            if let Some(after) = next.as_ref() {
                prop_assert!(well_formed(after), "{after:?} after {input:?}");
            }
            let authoritative = previous.as_ref().is_some_and(|previous| {
                matches!(previous.origin, AgentStateOrigin::Agent | AgentStateOrigin::ManualReset)
            });
            match input {
                AgentStateInput::Protocol(_)
                    if previous.as_ref().is_some_and(|p| p.origin == AgentStateOrigin::Agent) =>
                {
                    prop_assert_eq!(&next, &previous);
                }
                AgentStateInput::ForegroundObserved { other_agent: false, .. } if authoritative => {
                    prop_assert_eq!(&next, &previous);
                }
                AgentStateInput::Discovered { .. } => {
                    let after = next.as_ref().expect("discovery leaves a state");
                    prop_assert!(after.origin == incoming.origin
                        || previous.as_ref().is_some_and(|p| p.origin == after.origin)
                        || !after.origin.claims_activity());
                    if let Some(previous) = previous.as_ref() {
                        prop_assert_eq!(&after.word, &previous.word);
                        prop_assert_eq!(after.outcome, previous.outcome);
                        prop_assert_eq!(after.kind, previous.kind);
                        if authoritative {
                            prop_assert_eq!(after.origin, previous.origin);
                        }
                    }
                }
                _ => {}
            }
            let became_working = next.as_ref().is_some_and(|after| after.word == "working")
                && !previous.as_ref().is_some_and(|before| before.word == "working");
            let reported = matches!(
                input,
                AgentStateInput::Report
                    | AgentStateInput::Legacy { .. }
                    | AgentStateInput::Protocol(_)
            );
            prop_assert!(!became_working || reported, "{input:?} made the session run");
            retained = next;
        }
        if let Some(presented) = sanitize_activity_state(&raw) {
            prop_assert!(["working", "waiting", "done"].contains(&presented));
        }
    }

    #[test]
    fn proptest_device_grant_admission(
        ops in prop::collection::vec(arb_grant_op(), 1..80)
    ) {
        let mut k = DeviceGrantKernel::new();
        // Reference model of the kernel's externally visible state.
        let mut model_ws: Vec<String> = Vec::new();
        let mut model_sess: Option<Vec<String>> = None;
        let mut model_attached: Option<(String, Option<String>)> = None;
        let mut model_epoch: u64 = 0;

        let sel_in_grant = |ws: &[String],
                            sess: &Option<Vec<String>>,
                            w: &str,
                            s: Option<&str>| {
            !ws.is_empty()
                && ws.iter().any(|x| x == w)
                && match (sess, s) {
                    (Some(list), Some(s)) => list.iter().any(|x| x == s),
                    (None, _) => true,
                    (Some(_), None) => true,
                }
        };

        for op in ops {
            match op {
                GrantOp::Grant { ws, sess } => {
                    let ws: Vec<String> = ws.iter().map(|i| ws_name(*i)).collect();
                    let sess = sess.map(|v| v.iter().map(|i| sess_name(*i)).collect::<Vec<_>>());
                    k.grant(ws.clone(), sess.clone());
                    model_ws = ws;
                    model_sess = sess;
                    model_epoch += 1;
                }
                GrantOp::Revoke => {
                    k.revoke();
                    model_ws = Vec::new();
                    model_sess = None;
                    model_epoch += 1;
                }
                GrantOp::Attach { ws, sess } => {
                    let w = ws_name(ws);
                    let s = sess.map(sess_name);
                    let res = k.attach(&w, s.as_deref());
                    let admissible = sel_in_grant(&model_ws, &model_sess, &w, s.as_deref());
                    if admissible {
                        prop_assert_eq!(res, Ok(()));
                        model_attached = Some((w, s));
                    } else {
                        prop_assert!(res.is_err());
                        prop_assert_eq!(&k.attached().cloned(), &model_attached);
                    }
                }
                GrantOp::Detach => {
                    k.detach();
                    model_attached = None;
                }
                GrantOp::Select { ws, sess } => {
                    let w = ws_name(ws);
                    let s = sess.map(sess_name);
                    let res = k.select(&w, s.as_deref());
                    let admissible = model_attached.is_some()
                        && sel_in_grant(&model_ws, &model_sess, &w, s.as_deref());
                    if admissible {
                        prop_assert_eq!(res, Ok(()));
                        model_attached = Some((w, s));
                    } else {
                        prop_assert!(res.is_err());
                    }
                }
                GrantOp::Input => {
                    let res = k.input();
                    let admissible = match &model_attached {
                        Some((w, s)) => sel_in_grant(&model_ws, &model_sess, w, s.as_deref()),
                        None => false,
                    };
                    if admissible {
                        prop_assert_eq!(res, Ok(()));
                    } else {
                        prop_assert!(res.is_err());
                    }
                }
            }

            // Invariants mirror the TLA spec. The kernel deliberately keeps a
            // stale attach bound across a revoke/narrow (that is what lets a
            // narrowed grant fence input with `SessionNotGranted`), so
            // `attached => SelInGrant` does NOT hold as a bare state invariant.
            // The real safety properties are the admission fences:
            // NoUngrantedAttach: an attach is admitted only while a grant exists
            // and the selection lies inside it (asserted at the Attach arm).
            // NoInputAfterRevoke: input is admitted only when the bound
            // selection still lies inside the device's current grant. The Input
            // arm asserts the refusal; here we assert the admitted direction.
            if k.input().is_ok() {
                let Some((w, s)) = k.attached() else {
                    panic!("input admitted without an attach");
                };
                prop_assert!(sel_in_grant(
                    &k.granted_workspaces,
                    &k.granted_sessions,
                    w,
                    s.as_deref()
                ));
            }
            prop_assert_eq!(k.epoch(), model_epoch);
        }
    }
}
