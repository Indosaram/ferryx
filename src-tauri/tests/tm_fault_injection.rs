//! Fault-injection matrix for the team-machine reliability contracts (Wave 8, todo 41).
//!
//! Every test drives real `ferryx_lib` code through its public API only, with injected clocks,
//! barriers and channels instead of timing waits:
//!
//! 1. Companion persistence: populated round-trip, corrupt / unknown-version / unknown-field
//!    files refused without a rewrite, and the frozen step-55 journal record shape.
//! 2. Terminal input ACKs: replay over a new socket generation, graceful handover, crash
//!    mid-write and altered payload bytes.
//! 3. Concurrent inbox responders and the blocking-CLI versus idle-mailbox channel race.
//! 4. Human draft versus injected input under the per-pane step and the send-queue worker.
//! 5. Schema major gate and workload-window serialization.
//! 6. Multi-device triage, `mutation.failed`, send-queue CAS and receipted git writes.
#[allow(unused_imports)]
use crate::support::hermetic_home;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use ferryx_lib::agent_control::events::{
    AgentEventBus, ObservationDraft, TriageChange, TriageRefusal,
};
use ferryx_lib::agent_control::inbox::{
    AnswerPayload, Claim, DeliveryChannel, InboxError, InboxKind, InboxStatus, InboxStore,
    OpenAskRequest,
};
use ferryx_lib::agent_control::outcome::SentReceipt;
use ferryx_lib::agent_control::send_queue::{
    DispatchOutcome, QueueReason, QueuedSend, SendDispatcher, SendKind, SendQueueError,
    SendQueueStore, SendQueueWorker, SendStatus, SESSION_EXITED,
};
use ferryx_lib::agent_control::{
    AgentControlState, AgentStateSource, AgentTier, ScheduledSendPayload, SendMode, TeamMachineOp,
    TriageState,
};
use ferryx_lib::daemon::workload_window::{WindowKind, WindowRefusal, WorkloadWindowManager};
use ferryx_lib::remote::companion_state::{
    AttributionRecord, CompanionState, CompanionStateError, CompanionStateStore, CustodyRecord,
    FileEditStamp, GitWriteReceiptRecord, InboxRecord, InputDedupSnapshot, PendingSendRecord,
    ReplaySafeEntry, RetirementReceiptRecord, SessionTriageMark, RETENTION_MS, SCHEMA_STEP,
};
use ferryx_lib::remote::input_ack::{
    route_remote_write, InputAckAuthority, InputDecision, InputLifecycleError, InputRejectReason,
    InputResetReason, InputStreamKey, RemoteWriteRoute, WriteCompletion,
};
use ferryx_lib::remote::machine_operation_journal::{classify_replay_kind, Record, ReplayClass};
use ferryx_lib::remote::machine_protocol::{
    classify_schema_compatibility, GitWriteOp, GitWriteStatus, MutationFailedEvent, Operation,
    SchemaCompatibility, SchemaGate, SCHEMA_MAJOR,
};
use ferryx_lib::remote::protocol::ClientControlMessage;
use ferryx_lib::remote::reference_chat::human_draft::{DraftDisposition, DraftUnknownReason};
use ferryx_lib::remote::reference_chat::input::{
    DraftEdgeCallback, ReferenceInputClock, ReferenceInputOutcome, ReferenceInputQueue,
    ReferenceInputWriter, ReferenceSubmitRequest, RefusalCode,
};
use ferryx_lib::remote::reference_chat::{
    ReferenceSubmitOrigin, ReferenceSubmitPayload, ReferenceTargetRef,
};
use ferryx_lib::scoped_contracts::{Epoch, ScopeError, TargetRef};
use ferryx_lib::worktree::changes::{
    git_commit_with_receipt, git_push_with_receipt, CommitOptions, GitChangeError, GitWriteLedger,
    PushOptions,
};
use ferryx_lib::worktree::run_git;
use futures_util::future::BoxFuture;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// Generous bound for async steps that complete as soon as their signal lands.
const SIGNAL_BOUND: Duration = Duration::from_secs(20);

fn sha_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn companion_path(dir: &TempDir) -> PathBuf {
    dir.path().join("data").join("team-machine-state.v1.json")
}

fn open_store(path: &Path) -> Arc<CompanionStateStore> {
    Arc::new(CompanionStateStore::open(path.to_path_buf()).expect("open companion store"))
}

// -------------------------------------------------------------------------------------------
// (1) Companion persistence and the step-55 journal record shape
// -------------------------------------------------------------------------------------------

/// Fills every map of `team-machine-state.v1.json` with one row whose timestamps sit inside the
/// retention horizon, so pruning on write keeps them all.
fn populate_every_map(state: &mut CompanionState, now_ms: u64) {
    state.reconcile_epoch = 7;
    state.inbox_items.insert(
        "inbox-a".into(),
        InboxRecord {
            session_id: "sess-1".into(),
            question: "Ship it?".into(),
            opened_at_ms: now_ms - 10,
            resolved_at_ms: Some(now_ms - 5),
            answer: Some("yes".into()),
            outcome_unknown: false,
            revision: 2,
        },
    );
    state.pending_sends.insert(
        "slot-send".into(),
        PendingSendRecord {
            device_id: "device-a".into(),
            request_id: "req-send".into(),
            digest: sha_hex(b"send"),
            session_id: "sess-1".into(),
            input: "hello".into(),
            issued_at_ms: now_ms - 9,
            awaiting_dispatch: true,
            dispatch_started_at_ms: None,
            completed_at_ms: None,
            outcome_unknown: false,
            revision: 1,
        },
    );
    state.session_triage.insert(
        "sess-1".into(),
        SessionTriageMark {
            episode: "prompt:p1".into(),
            settled_at_ms: Some(now_ms - 4),
            snooze_until_ms: None,
            revision: 3,
        },
    );
    state.replay_queue.insert(
        "slot-replay".into(),
        ReplaySafeEntry {
            device_id: "device-a".into(),
            request_id: "req-settle".into(),
            kind: "settleSession".into(),
            digest: sha_hex(b"settle"),
            resource: "sess-1".into(),
            issued_at_ms: now_ms - 8,
            journal_revision: 11,
        },
    );
    state.attribution_tokens.insert(
        "tok-1".into(),
        AttributionRecord {
            session_id: "sess-1".into(),
            actor_id: "actor-1".into(),
            issued_at_ms: now_ms - 7,
            expires_at_ms: Some(now_ms + 1_000),
        },
    );
    state.session_file_edits.insert(
        "sess-1".into(),
        vec![FileEditStamp {
            path: "src/lib.rs".into(),
            attribution_token: "tok-1".into(),
            edited_at_ms: now_ms - 6,
        }],
    );
    state.git_write_receipts.insert(
        "req-git".into(),
        GitWriteReceiptRecord {
            request_id: "req-git".into(),
            worktree_id: "{\"opaque\":true}".into(),
            completed_at_ms: None,
            outcome_unknown: true,
            revision: 4,
        },
    );
    state.worktree_custody.insert(
        "wt-1".into(),
        CustodyRecord {
            session_id: "sess-1".into(),
            acquired_at_ms: now_ms - 3,
            released_at_ms: None,
            revision: 1,
        },
    );
    state.retirement_receipts.insert(
        "sess-old".into(),
        RetirementReceiptRecord {
            session_id: "sess-old".into(),
            retired_at_ms: now_ms - 2,
            purged_at_ms: None,
            revision: 1,
        },
    );
    state.input_dedup.insert(
        "foreign-row".into(),
        InputDedupSnapshot {
            session_id: "sess-1".into(),
            request_ids: BTreeMap::from([("req-x".to_string(), 3u64)]),
            active: true,
            revision: 3,
        },
    );
}

#[test]
fn populated_companion_state_round_trips_across_independent_handles() {
    let dir = TempDir::new().expect("tempdir");
    let path = companion_path(&dir);
    let now_ms = 1_000_000;
    let writer = open_store(&path);
    writer
        .update(now_ms, |state| {
            populate_every_map(state, now_ms);
            Ok(())
        })
        .expect("populate companion state");

    let mut expected = CompanionState::default();
    populate_every_map(&mut expected, now_ms);

    // A second daemon handle (a successor after handover) reads exactly what was written.
    let reader = open_store(&path);
    let snapshot = reader.snapshot().expect("snapshot");
    assert_eq!(snapshot, expected, "every populated map survives a reopen");
    assert_eq!(snapshot.version, 1);
    assert_eq!(snapshot.schema_step, SCHEMA_STEP);

    // An update from the second handle does not lose the first handle's rows.
    reader
        .update(now_ms + 1, |state| {
            state.reconcile_epoch += 1;
            Ok(())
        })
        .expect("second handle update");
    let after = writer.snapshot().expect("snapshot after foreign update");
    assert_eq!(after.reconcile_epoch, 8);
    assert_eq!(after.inbox_items, expected.inbox_items);
    assert_eq!(after.git_write_receipts, expected.git_write_receipts);

    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&path)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "the companion file is private");

    // An outcome-unknown git receipt is never pruned by retention.
    writer
        .prune(now_ms + RETENTION_MS * 3)
        .expect("prune far in the future");
    let pruned = writer.snapshot().expect("snapshot after prune");
    assert!(pruned.git_write_receipts.contains_key("req-git"));
    assert!(
        pruned.inbox_items.is_empty(),
        "a resolved answer past retention is pruned"
    );
    assert!(pruned.expired_before_ms > 0);
    assert_eq!(
        pruned.check_request_id_freshness("req-old", 0),
        Err("REQUEST_ID_EXPIRED".to_string())
    );
}

#[test]
fn corrupt_unknown_version_and_unknown_field_files_are_refused_without_rewrite() {
    let dir = TempDir::new().expect("tempdir");
    let path = companion_path(&dir);
    let valid = serde_json::to_value(CompanionState::default()).expect("serialize default");

    let mut future_version = valid.clone();
    future_version["version"] = serde_json::json!(2);
    let mut future_step = valid.clone();
    future_step["schema_step"] = serde_json::json!(SCHEMA_STEP + 1);
    let mut unknown_field = valid.clone();
    unknown_field["future_map"] = serde_json::json!({});

    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "truncated mid-write",
            b"{\"version\":1,\"schema_st".to_vec(),
        ),
        (
            "future version",
            serde_json::to_vec(&future_version).unwrap(),
        ),
        (
            "future schema step",
            serde_json::to_vec(&future_step).unwrap(),
        ),
        ("unknown field", serde_json::to_vec(&unknown_field).unwrap()),
    ];
    for (label, bytes) in cases {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let opened = CompanionStateStore::open(path.clone());
        assert!(
            matches!(opened, Err(CompanionStateError::Corrupt)),
            "{label}: open must refuse with COMPANION_STATE_CORRUPT"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "{label}: bytes are never rewritten"
        );
    }

    // A live handle whose file is corrupted underneath it refuses to publish over it.
    std::fs::remove_file(&path).unwrap();
    let store = open_store(&path);
    store
        .update(1, |state| {
            state.reconcile_epoch = 1;
            Ok(())
        })
        .expect("initial write");
    let torn = b"{\"version\":1".to_vec();
    std::fs::write(&path, &torn).unwrap();
    let refused = store.update(2, |state| {
        state.reconcile_epoch = 99;
        Ok(())
    });
    assert!(matches!(refused, Err(CompanionStateError::Corrupt)));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        torn,
        "a refused update publishes nothing"
    );

    // A rejected closure never publishes a replacement either.
    std::fs::remove_file(&path).unwrap();
    store
        .update(3, |state| {
            state.reconcile_epoch = 5;
            Ok(())
        })
        .expect("rewrite after removal");
    let before = std::fs::read(&path).unwrap();
    let rejected: Result<(), _> = store.update(4, |state| {
        state.reconcile_epoch = 6;
        Err(CompanionStateError::CapacityExceeded)
    });
    assert!(matches!(
        rejected,
        Err(CompanionStateError::CapacityExceeded)
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// A frozen literal of one `machine-operations.v1.json` record as a step-55 daemon writes it.
const LEGACY_STEP55_RECORD: &str = r#"{
    "deviceId": "device-legacy",
    "requestId": "7b0d4f3e-2a7c-4c1e-9f61-5a2a8d0c4b11",
    "kind": "settleSession",
    "digest": "4a5b",
    "resource": "sess-legacy",
    "createdAt": 1700000000,
    "completedAt": null,
    "status": 202,
    "operation": { "state": "pending", "requestId": "7b0d4f3e-2a7c-4c1e-9f61-5a2a8d0c4b11" }
}"#;

#[test]
fn legacy_step55_record_parses_and_unknown_companion_fields_are_refused() {
    let record: Record = serde_json::from_str(LEGACY_STEP55_RECORD).expect("legacy record parses");
    assert_eq!(record.kind, "settleSession");
    assert!(
        record.outcome_summary.is_none(),
        "an absent optional field defaults"
    );
    assert!(matches!(record.operation, Operation::Pending { .. }));

    // The step-55 reader refuses unknown fields: companion data must never be written into it.
    let mut leaked: serde_json::Value = serde_json::from_str(LEGACY_STEP55_RECORD).unwrap();
    leaked["replayQueue"] = serde_json::json!({});
    assert!(serde_json::from_value::<Record>(leaked).is_err());

    // The record round-trips through the current writer and back through the frozen shape.
    let rewritten = serde_json::to_value(&record).expect("serialize record");
    let reread: Record = serde_json::from_value(rewritten).expect("rewritten record parses");
    assert_eq!(reread.request_id, record.request_id);

    // Only the closed allowlist is replayable; everything else is unsafe after a crash.
    for kind in ["settleSession", "snoozeSession", "markSessionSeen"] {
        assert_eq!(
            classify_replay_kind(kind),
            ReplayClass::PureStateMutation,
            "{kind}"
        );
    }
    assert_eq!(
        classify_replay_kind("queueSend"),
        ReplayClass::QueuedInputIntent
    );
    for kind in ["sendInput", "answerInput"] {
        assert_eq!(
            classify_replay_kind(kind),
            ReplayClass::DispatchedInput,
            "{kind}"
        );
    }
    for kind in ["gitCommit", "gitPush", "createSession", ""] {
        assert_eq!(
            classify_replay_kind(kind),
            ReplayClass::ExternalSideEffect,
            "{kind:?}"
        );
    }
}

// -------------------------------------------------------------------------------------------
// (2) Terminal InputAck: reconnect, handover, crash mid-write, altered payload
// -------------------------------------------------------------------------------------------

const INCARNATION: &str = "pty-inc-1";
const SESSION: &str = "backend-sess-1";

fn frame(seq: u64) -> Vec<u8> {
    format!("frame-{seq};").into_bytes()
}

fn stream_key(epoch: u64) -> InputStreamKey {
    InputStreamKey {
        client_instance_id: "client-1".into(),
        backend_session_id: SESSION.into(),
        pty_incarnation: INCARNATION.into(),
        input_epoch: epoch,
    }
}

/// One pane: the authority plus the bytes that actually reached the simulated PTY.
#[derive(Default)]
struct SimPane {
    authority: InputAckAuthority,
    pty: Vec<Vec<u8>>,
}

impl SimPane {
    /// Admits a frame and, when admitted, writes it to the PTY fully and commits it.
    fn send(&mut self, key: &InputStreamKey, seq: u64, payload: &[u8]) -> InputDecision {
        let decision = self
            .authority
            .admit(key, seq, payload, &sha_hex(payload), INCARNATION);
        if matches!(decision, InputDecision::Admit { .. }) {
            self.write(key, seq, payload);
        }
        decision
    }

    fn write(&mut self, key: &InputStreamKey, seq: u64, payload: &[u8]) {
        self.authority
            .mark_write_started(key, seq)
            .expect("write starts in order");
        self.pty.push(payload.to_vec());
        let completion = self
            .authority
            .mark_write_committed(key, seq, payload.len())
            .expect("commit");
        assert!(matches!(completion, WriteCompletion::Committed(_)));
    }

    fn count(&self, payload: &[u8]) -> usize {
        self.pty
            .iter()
            .filter(|written| written.as_slice() == payload)
            .count()
    }
}

fn remote_write(generation: &str, seq: u64, payload: &[u8], sha: String) -> ClientControlMessage {
    ClientControlMessage::RemoteWrite {
        generation: generation.into(),
        data: String::from_utf8(payload.to_vec()).unwrap(),
        client_instance_id: Some("client-1".into()),
        pty_incarnation: Some(INCARNATION.into()),
        input_epoch: Some(1),
        input_seq: Some(seq),
        payload_sha256: Some(sha),
    }
}

/// Routes a wire message the way the gateway does and applies it to the pane.
fn deliver_wire(pane: &mut SimPane, message: &ClientControlMessage) -> InputDecision {
    let Some(Ok(RemoteWriteRoute::Sequenced {
        data,
        key,
        seq,
        payload_sha256,
        ..
    })) = route_remote_write(message, SESSION)
    else {
        panic!("a sequenced RemoteWrite routes as sequenced");
    };
    let decision = pane
        .authority
        .admit(&key, seq, data.as_bytes(), payload_sha256, INCARNATION);
    if matches!(decision, InputDecision::Admit { .. }) {
        pane.write(&key, seq, data.as_bytes());
    }
    decision
}

#[test]
fn replay_over_new_socket_generation_writes_each_frame_exactly_once() {
    let mut pane = SimPane::default();
    for seq in 1..=5 {
        let payload = frame(seq);
        let decision = deliver_wire(
            &mut pane,
            &remote_write("relay-gen-1", seq, &payload, sha_hex(&payload)),
        );
        assert!(
            matches!(decision, InputDecision::Admit { .. }),
            "frame {seq} admitted"
        );
    }
    // ACKs for 4 and 5 were lost; the client swaps relay -> LAN direct (new generation) and
    // resends both verbatim. The stream key ignores the generation, so both dedupe.
    for seq in [4, 5] {
        let payload = frame(seq);
        let decision = deliver_wire(
            &mut pane,
            &remote_write("lan-gen-2", seq, &payload, sha_hex(&payload)),
        );
        assert_eq!(
            decision,
            InputDecision::DuplicateAlreadyCommitted {
                accepted_seq: 5,
                committed_seq: 5
            }
        );
        assert!(
            decision.to_server_control(&stream_key(1)).is_some(),
            "the ACK is re-sent"
        );
    }
    for seq in 1..=5 {
        assert_eq!(
            pane.count(&frame(seq)),
            1,
            "frame {seq} reached the PTY exactly once"
        );
    }
    assert_eq!(pane.pty.len(), 5);

    // A frame admitted but not yet written dedupes as in-flight and is not queued twice.
    let key = stream_key(1);
    let six = frame(6);
    assert!(matches!(
        pane.authority
            .admit(&key, 6, &six, &sha_hex(&six), INCARNATION),
        InputDecision::Admit { .. }
    ));
    assert_eq!(
        pane.authority
            .admit(&key, 6, &six, &sha_hex(&six), INCARNATION),
        InputDecision::DuplicateInFlight {
            accepted_seq: 6,
            committed_seq: 5
        }
    );
    assert_eq!(pane.authority.stream(&key).unwrap().pending_frames, 1);
}

#[test]
fn graceful_handover_keeps_frames_strictly_once_and_releases_unstarted_frames() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store(&companion_path(&dir));
    let key = stream_key(1);
    let mut old = SimPane::default();
    for seq in 1..=5 {
        old.send(&key, seq, &frame(seq));
    }
    // 6 and 7 are admitted (ACKed as accepted) but the writer never started them.
    for seq in [6, 7] {
        let payload = frame(seq);
        assert!(matches!(
            old.authority
                .admit(&key, seq, &payload, &sha_hex(&payload), INCARNATION),
            InputDecision::Admit { .. }
        ));
    }
    assert_eq!(
        old.authority
            .export_handover_snapshots(&store, 10)
            .expect("export"),
        1
    );

    let live = HashMap::from([(SESSION.to_string(), INCARNATION.to_string())]);
    let mut successor = SimPane {
        authority: InputAckAuthority::new(),
        pty: old.pty.clone(),
    };
    assert_eq!(
        successor
            .authority
            .import_handover_snapshots(&store, 11, &live)
            .expect("import"),
        1
    );
    let state = successor.authority.stream(&key).expect("stream imported");
    assert_eq!(
        (state.accepted_seq, state.committed_seq),
        (5, 5),
        "unstarted frames are released"
    );
    assert!(!state.ambiguous);

    for seq in 4..=7 {
        successor.send(&key, seq, &frame(seq));
    }
    for seq in 1..=7 {
        assert_eq!(
            successor.count(&frame(seq)),
            1,
            "frame {seq} reached the PTY exactly once"
        );
    }
    // The import consumed the rows: a second successor finds nothing stale to replay.
    let mut third = InputAckAuthority::new();
    assert_eq!(
        third
            .import_handover_snapshots(&store, 12, &live)
            .expect("re-import"),
        0
    );
    assert!(store
        .snapshot()
        .unwrap()
        .input_dedup
        .keys()
        .all(|k| !k.starts_with("inputAckV1:")));

    // A snapshot for a PTY whose incarnation changed is never loaded; the client is reset.
    successor
        .authority
        .export_handover_snapshots(&store, 13)
        .expect("export again");
    let respawned = HashMap::from([(SESSION.to_string(), "pty-inc-2".to_string())]);
    let mut fresh = InputAckAuthority::new();
    assert_eq!(
        fresh
            .import_handover_snapshots(&store, 14, &respawned)
            .expect("import"),
        0
    );
    let eight = frame(8);
    let InputDecision::Reset(reset) = fresh.admit(&key, 8, &eight, &sha_hex(&eight), "pty-inc-2")
    else {
        panic!("an old incarnation must be reset");
    };
    assert_eq!(reset.reason, InputResetReason::IncarnationChanged);
    assert_eq!(reset.pty_incarnation, "pty-inc-2");
}

#[test]
fn crash_mid_write_loads_ambiguous_and_never_replays_the_frame() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store(&companion_path(&dir));
    let key = stream_key(1);
    let mut old = SimPane::default();
    for seq in 1..=5 {
        old.send(&key, seq, &frame(seq));
    }
    // Frame 6 was handed to the PTY and the daemon died before the write returned.
    let six = frame(6);
    assert!(matches!(
        old.authority
            .admit(&key, 6, &six, &sha_hex(&six), INCARNATION),
        InputDecision::Admit { .. }
    ));
    old.authority
        .mark_write_started(&key, 6)
        .expect("write starts");
    old.pty.push(six.clone());
    old.authority
        .export_handover_snapshots(&store, 20)
        .expect("snapshot with a write in flight");

    let live = HashMap::from([(SESSION.to_string(), INCARNATION.to_string())]);
    let mut next = SimPane {
        authority: InputAckAuthority::new(),
        pty: old.pty.clone(),
    };
    assert_eq!(
        next.authority
            .import_handover_snapshots(&store, 21, &live)
            .expect("import"),
        1
    );
    assert!(
        next.authority.stream(&key).unwrap().ambiguous,
        "an in-flight write loads ambiguous"
    );

    for seq in [6, 7] {
        let InputDecision::Reset(reset) = next.send(&key, seq, &frame(seq)) else {
            panic!("frame {seq} on an ambiguous epoch must reset");
        };
        assert_eq!(reset.reason, InputResetReason::WriteOutcomeUnknown);
        assert_eq!(reset.reason.as_str(), "writeOutcomeUnknown");
        assert_eq!(reset.next_epoch, 2);
    }
    assert_eq!(next.count(&six), 1, "frame 6 is never replayed");
    assert_eq!(next.count(&frame(7)), 0);
    assert_eq!(
        next.authority.mark_write_started(&key, 7),
        Err(InputLifecycleError::Ambiguous)
    );

    // The client moves to the next epoch and starts again at sequence 1.
    let next_key = stream_key(2);
    assert!(matches!(
        next.send(&next_key, 1, &frame(7)),
        InputDecision::Admit { .. }
    ));
    assert_eq!(next.count(&frame(7)), 1);
    // The superseded epoch is fenced as stale.
    let InputDecision::Reset(stale) = next.send(&key, 1, &frame(1)) else {
        panic!("an older epoch must be reset");
    };
    assert_eq!(stale.reason, InputResetReason::StaleEpoch);
}

#[test]
fn partial_pty_write_makes_the_epoch_ambiguous() {
    let mut authority = InputAckAuthority::new();
    let key = stream_key(1);
    let (one, two) = (frame(1), frame(2));
    assert!(matches!(
        authority.admit(&key, 1, &one, &sha_hex(&one), INCARNATION),
        InputDecision::Admit { .. }
    ));
    assert!(matches!(
        authority.admit(&key, 2, &two, &sha_hex(&two), INCARNATION),
        InputDecision::Admit { .. }
    ));
    authority.mark_write_started(&key, 1).unwrap();
    let completion = authority
        .mark_write_committed(&key, 1, one.len() - 1)
        .unwrap();
    let WriteCompletion::Ambiguous(reset) = completion else {
        panic!("a short write must not commit");
    };
    assert_eq!(reset.reason, InputResetReason::WriteOutcomeUnknown);
    let state = authority.stream(&key).unwrap();
    assert_eq!(
        state.committed_seq, 0,
        "nothing committed on a partial write"
    );
    assert_eq!(
        (state.pending_frames, state.pending_bytes),
        (0, 0),
        "queued frame 2 is dropped"
    );
    assert_eq!(
        authority.mark_write_started(&key, 2),
        Err(InputLifecycleError::Ambiguous)
    );
}

#[test]
fn altered_payload_for_a_known_sequence_is_a_digest_mismatch() {
    let mut pane = SimPane::default();
    let key = stream_key(1);
    for seq in 1..=5 {
        pane.send(&key, seq, &frame(seq));
    }
    let altered = b"frame-4;rm -rf".to_vec();
    assert_eq!(
        pane.send(&key, 4, &altered),
        InputDecision::Reject(InputRejectReason::InputSeqDigestMismatch)
    );
    assert_eq!(
        InputRejectReason::InputSeqDigestMismatch.as_str(),
        "inputSeqDigestMismatch"
    );
    // A digest that does not match its own payload is refused before anything else.
    assert_eq!(
        pane.authority
            .admit(&key, 6, &frame(6), &sha_hex(b"other"), INCARNATION),
        InputDecision::Reject(InputRejectReason::InvalidDigest)
    );
    // Over the wire, the altered bytes on a new generation are refused the same way.
    let wire = remote_write("lan-gen-3", 4, &altered, sha_hex(&altered));
    assert_eq!(
        deliver_wire(&mut pane, &wire),
        InputDecision::Reject(InputRejectReason::InputSeqDigestMismatch)
    );
    assert_eq!(pane.count(&altered), 0);
    assert_eq!(pane.pty.len(), 5);
}

// -------------------------------------------------------------------------------------------
// (3) Concurrent inbox responders and the delivery-channel race
// -------------------------------------------------------------------------------------------

fn question(request_id: &str, session_id: &str, blocking: bool) -> OpenAskRequest {
    OpenAskRequest {
        request_id: request_id.into(),
        session_id: session_id.into(),
        kind: InboxKind::Question,
        question: format!("Question for {request_id}?"),
        options: vec!["yes".into(), "no".into()],
        blocking,
        replace_key: None,
    }
}

fn answer(text: &str) -> AnswerPayload {
    AnswerPayload {
        answer: Some(text.into()),
        sealed_payload: None,
    }
}

#[test]
fn sixteen_concurrent_inbox_answers_have_exactly_one_winner() {
    let dir = TempDir::new().expect("tempdir");
    let path = companion_path(&dir);
    // Two independent store handles stand in for two daemon handles on the same file.
    let handles = [
        InboxStore::new(open_store(&path)),
        InboxStore::new(open_store(&path)),
    ];
    let item = handles[0]
        .open_ask(question("ask-1", "sess-1", false), 1_000)
        .expect("open ask");

    let barrier = Arc::new(Barrier::new(16));
    let outcomes: Vec<(usize, &'static str)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..16)
            .map(|n| {
                let inbox = handles[n % 2].clone();
                let barrier = Arc::clone(&barrier);
                let item_id = item.item_id.clone();
                scope.spawn(move || {
                    barrier.wait();
                    let claim = inbox
                        .answer_ask(
                            &item_id,
                            &format!("answer-{n}"),
                            answer(&format!("text-{n}")),
                            2_000 + n as u64,
                        )
                        .expect("answer does not error");
                    let label = match claim {
                        Claim::Won(_) => "won",
                        Claim::Replayed(_) => "replayed",
                        Claim::AlreadyAnswered => "alreadyAnswered",
                        Claim::InFlight => "inFlight",
                    };
                    (n, label)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("worker"))
            .collect()
    });
    let winners: Vec<usize> = outcomes
        .iter()
        .filter(|(_, l)| *l == "won")
        .map(|(n, _)| *n)
        .collect();
    assert_eq!(winners.len(), 1, "exactly one responder wins: {outcomes:?}");
    assert_eq!(
        outcomes
            .iter()
            .filter(|(_, l)| *l == "alreadyAnswered")
            .count(),
        15
    );

    let winner = winners[0];
    let stored = handles[1].get(&item.item_id).expect("item");
    assert_eq!(stored.status, InboxStatus::Answered);
    let record = stored.answer_record.expect("answer record");
    assert_eq!(
        record.answer.as_deref(),
        Some(format!("text-{winner}").as_str())
    );
    assert_eq!(record.request_id, format!("answer-{winner}"));

    // The winner's exact retry replays; the same request id with other text does not.
    let replay = handles[0]
        .answer_ask(
            &item.item_id,
            &format!("answer-{winner}"),
            answer(&format!("text-{winner}")),
            9_000,
        )
        .unwrap();
    assert!(matches!(replay, Claim::Replayed(_)));
    let mutated = handles[0]
        .answer_ask(
            &item.item_id,
            &format!("answer-{winner}"),
            answer("other"),
            9_001,
        )
        .unwrap();
    assert!(matches!(mutated, Claim::AlreadyAnswered));
    assert!(matches!(
        handles[0].cancel_ask(&item.item_id, "cancel-1", 9_002),
        Err(InboxError::AlreadyAnswered)
    ));
}

#[test]
fn blocking_stdout_and_idle_mailbox_race_has_exactly_one_delivery_channel() {
    let dir = TempDir::new().expect("tempdir");
    let path = companion_path(&dir);
    let store = open_store(&path);
    let inbox = InboxStore::new(Arc::clone(&store));
    let queue = SendQueueStore::new(Arc::clone(&store));

    for iteration in 0..50u64 {
        let session = format!("sess-race-{iteration}");
        let item = inbox
            .open_ask(
                question(&format!("ask-race-{iteration}"), &session, true),
                10_000 + iteration,
            )
            .expect("open blocking ask");
        let won = inbox
            .answer_ask(
                &item.item_id,
                &format!("answer-race-{iteration}"),
                answer("ok"),
                20_000 + iteration,
            )
            .expect("answer");
        assert!(matches!(won, Claim::Won(_)));
        assert_eq!(
            inbox.get(&item.item_id).unwrap().delivery_channel,
            None,
            "attached caller"
        );

        let barrier = Barrier::new(2);
        let (stdout_won, mailbox_won) = std::thread::scope(|scope| {
            let stdout = scope.spawn(|| {
                barrier.wait();
                inbox.claim_delivery_channel(&item.item_id, DeliveryChannel::BlockingCliStdout)
            });
            let mailbox = scope.spawn(|| {
                barrier.wait();
                inbox
                    .mark_caller_detached(&item.item_id, 30_000 + iteration)
                    .expect("detach");
                queue
                    .enqueue_inbox_mail(&inbox, &item.item_id, 30_000 + iteration)
                    .expect("mail drain")
            });
            let stdout = stdout.join().expect("stdout worker");
            let mailbox = mailbox.join().expect("mailbox worker");
            match &stdout {
                Ok(channel) => assert_eq!(*channel, DeliveryChannel::BlockingCliStdout),
                Err(error) => assert!(
                    matches!(error, InboxError::DeliveryChannelClaimed),
                    "{error}"
                ),
            }
            (stdout.is_ok(), mailbox.is_some())
        });
        assert!(
            stdout_won ^ mailbox_won,
            "iteration {iteration}: exactly one channel delivers"
        );

        // A second mailbox drain never mails the same answer twice.
        let again = queue
            .enqueue_inbox_mail(&inbox, &item.item_id, 40_000 + iteration)
            .expect("drain again");
        let rows: Vec<QueuedSend> = queue
            .rows()
            .unwrap()
            .into_iter()
            .filter(|row| row.session_id == session)
            .collect();
        assert_eq!(rows.len(), usize::from(mailbox_won));
        assert_eq!(again.is_some(), mailbox_won);
        let expected = if stdout_won {
            DeliveryChannel::BlockingCliStdout
        } else {
            DeliveryChannel::IdleMailbox
        };
        assert_eq!(
            inbox.get(&item.item_id).unwrap().delivery_channel,
            Some(expected)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocking_caller_wakes_on_the_answer_without_polling() {
    let dir = TempDir::new().expect("tempdir");
    let inbox = InboxStore::new(open_store(&companion_path(&dir)));
    let item = inbox
        .open_ask(question("ask-wait", "sess-wait", true), 1)
        .expect("open ask");
    let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    let waiter = {
        let inbox = inbox.clone();
        let item_id = item.item_id.clone();
        tokio::spawn(async move { inbox.await_answer(&item_id, cancel_rx, SIGNAL_BOUND).await })
    };
    let answering = inbox.clone();
    let item_id = item.item_id.clone();
    tokio::task::spawn_blocking(move || {
        answering.answer_ask(&item_id, "answer-wait", answer("go"), 2)
    })
    .await
    .expect("answer task")
    .expect("answer");
    let record = tokio::time::timeout(SIGNAL_BOUND, waiter)
        .await
        .expect("the waiter wakes")
        .expect("waiter task")
        .expect("answer delivered");
    assert_eq!(record.answer.as_deref(), Some("go"));
    assert_eq!(
        inbox
            .claim_delivery_channel(&item.item_id, DeliveryChannel::BlockingCliStdout)
            .unwrap(),
        DeliveryChannel::BlockingCliStdout
    );
}

// -------------------------------------------------------------------------------------------
// (4) Human draft versus injected input
// -------------------------------------------------------------------------------------------

fn target(session: &str) -> ReferenceTargetRef {
    ReferenceTargetRef::without_provider_session(TargetRef {
        host_id: "host-1".into(),
        owner_id: "owner-1".into(),
        epoch: Epoch(1),
        backend_session_id: session.into(),
    })
}

/// Records every byte the lane writes and the draft disposition at the moment of the write.
struct RecordingWriter {
    queue: Arc<ReferenceInputQueue>,
    writes: Mutex<Vec<(Vec<u8>, DraftDisposition)>>,
}

impl RecordingWriter {
    fn new(queue: &Arc<ReferenceInputQueue>) -> Self {
        Self {
            queue: Arc::clone(queue),
            writes: Mutex::new(Vec::new()),
        }
    }

    fn enters(&self) -> usize {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .filter(|(bytes, _)| bytes.as_slice() == b"\r")
            .count()
    }

    fn enters_over_a_draft(&self) -> usize {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .filter(|(bytes, at)| bytes.as_slice() == b"\r" && *at != DraftDisposition::Empty)
            .count()
    }
}

impl ReferenceInputWriter for RecordingWriter {
    fn write<'a>(
        &'a self,
        session_id: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        let at = self.queue.draft_disposition(session_id);
        self.writes.lock().unwrap().push((data.to_vec(), at));
        Box::pin(std::future::ready(Ok(())))
    }
}

/// A manual clock. A wait advances it instantly and may inject human keystrokes at that point,
/// which is exactly the gap between a paste and its Enter.
struct ManualClock {
    now: AtomicU64,
    inject: Mutex<Option<(Arc<ReferenceInputQueue>, String, Vec<u8>)>>,
}

impl ManualClock {
    fn new() -> Self {
        Self {
            now: AtomicU64::new(1_000_000),
            inject: Mutex::new(None),
        }
    }
}

impl ReferenceInputClock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }

    fn sleep_ms(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.now.fetch_add(ms, Ordering::SeqCst);
        if let Some((queue, session, bytes)) = self.inject.lock().unwrap().take() {
            queue.observe_human_input(&session, &bytes);
        }
        Box::pin(std::future::ready(()))
    }
}

fn refusal_code(outcome: &ReferenceInputOutcome) -> Option<String> {
    match outcome {
        ReferenceInputOutcome::NotTyped { error } => error
            .details
            .get("refusalCode")
            .and_then(|code| code.as_str())
            .map(str::to_string),
        _ => None,
    }
}

async fn submit(
    queue: &ReferenceInputQueue,
    target: &ReferenceTargetRef,
    request_id: &str,
    text: &str,
    writer: &RecordingWriter,
    clock: &ManualClock,
) -> ReferenceInputOutcome {
    let payload = ReferenceSubmitPayload {
        text: text.into(),
        attachment_ids: Vec::new(),
        origin: ReferenceSubmitOrigin::Chat,
    };
    let bracketed = || false;
    let authorize = || -> Result<(), ScopeError> { Ok(()) };
    let request = ReferenceSubmitRequest {
        target,
        request_id,
        payload: &payload,
        bracketed_paste: &bracketed,
        blocked_prompt: None,
        arrived_at_ms: clock.now_ms(),
        last_typed_at_ms: None,
        authorize: &authorize,
    };
    queue.submit(&request, writer, clock).await
}

#[tokio::test]
async fn human_draft_holds_submits_and_override_releases_exactly_once() {
    let queue = Arc::new(ReferenceInputQueue::new());
    let session = "sess-draft";
    let target = target(session);
    let writer = RecordingWriter::new(&queue);
    let clock = ManualClock::new();
    let edges: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&edges);
    let callback: Arc<DraftEdgeCallback> = Arc::new(move |session: &str, held: bool| {
        sink.lock().unwrap().push((session.to_string(), held));
    });
    queue.set_draft_edge_callback(Some(callback));

    queue.observe_human_input(session, b"half a thought");
    assert!(matches!(
        queue.draft_disposition(session),
        DraftDisposition::HasDraft { .. }
    ));
    let held = submit(
        &queue,
        &target,
        "req-chat-1",
        "scheduled hello",
        &writer,
        &clock,
    )
    .await;
    assert_eq!(
        refusal_code(&held).as_deref(),
        Some(RefusalCode::HumanDraftPresent.wire_code())
    );
    assert!(
        writer.writes.lock().unwrap().is_empty(),
        "nothing is typed over a draft"
    );

    // History recall makes the draft unknown; it stays held for that reason.
    queue.observe_human_input(session, b"\x1b[A");
    assert_eq!(
        queue.draft_disposition(session),
        DraftDisposition::Unknown {
            reason: DraftUnknownReason::HistoryRecall
        }
    );
    let unknown = submit(
        &queue,
        &target,
        "req-chat-1",
        "scheduled hello",
        &writer,
        &clock,
    )
    .await;
    assert_eq!(
        refusal_code(&unknown).as_deref(),
        Some(RefusalCode::HumanDraftUnknown.wire_code())
    );
    assert!(writer.writes.lock().unwrap().is_empty());

    // An explicit Escape key clears the draft: one release edge, then the same request id types once.
    queue.observe_human_key_frame(session, b"\x1b");
    assert_eq!(queue.draft_disposition(session), DraftDisposition::Empty);
    assert_eq!(
        *edges.lock().unwrap(),
        vec![(session.to_string(), true), (session.to_string(), false)],
        "one hold edge and one release edge"
    );
    let typed = submit(
        &queue,
        &target,
        "req-chat-1",
        "scheduled hello",
        &writer,
        &clock,
    )
    .await;
    assert!(typed.is_typed(), "{typed:?}");
    let replay = submit(
        &queue,
        &target,
        "req-chat-1",
        "scheduled hello",
        &writer,
        &clock,
    )
    .await;
    assert!(
        replay.is_typed(),
        "a duplicate returns the recorded outcome"
    );
    assert_eq!(
        writer.enters(),
        1,
        "the released send is typed exactly once"
    );
    assert_eq!(writer.enters_over_a_draft(), 0);
}

#[tokio::test]
async fn keystroke_between_paste_and_enter_withholds_the_enter() {
    let queue = Arc::new(ReferenceInputQueue::new());
    let session = "sess-gap";
    let target = target(session);
    let writer = RecordingWriter::new(&queue);
    let clock = ManualClock::new();
    *clock.inject.lock().unwrap() = Some((Arc::clone(&queue), session.to_string(), b"x".to_vec()));

    let outcome = submit(
        &queue,
        &target,
        "req-gap",
        "voice transcript",
        &writer,
        &clock,
    )
    .await;
    assert!(
        outcome.is_outcome_unknown(),
        "the text went out but its Enter did not: {outcome:?}"
    );
    assert_eq!(
        outcome.wire_message(),
        Some(RefusalCode::HumanDraftPresent.wire_code())
    );
    assert_eq!(
        writer.enters(),
        0,
        "no Enter lands on top of the person's keystroke"
    );
    assert_eq!(
        writer.writes.lock().unwrap().len(),
        1,
        "only the paste body was written"
    );
}

#[tokio::test]
async fn injected_enters_under_the_pane_step_never_land_on_a_draft() {
    let queue = Arc::new(ReferenceInputQueue::new());
    let session = "sess-step";
    let target = target(session);
    let pty: Arc<Mutex<Vec<(Vec<u8>, DraftDisposition)>>> = Arc::new(Mutex::new(Vec::new()));

    // Human keystrokes interleaved with broadcast, voice and mailbox injections.
    let script: [(&str, &[u8]); 10] = [
        ("human", b"ls -"),
        ("broadcast", b"\r"),
        ("human", b"\x7f\x7f\x7f\x7f"),
        ("voice", b"\r"),
        ("human", b"\x1b[B"),
        ("mailbox", b"\r"),
        ("override", b""),
        ("broadcast", b"\r"),
        ("human", b"y"),
        ("mailbox", b"\r"),
    ];
    let mut ran = Vec::new();
    for (actor, bytes) in script {
        match actor {
            "human" => queue.observe_human_input(session, bytes),
            "override" => queue.observe_human_key_frame(session, b"\x1b"),
            _ => {
                let sink = Arc::clone(&pty);
                let observer = Arc::clone(&queue);
                let write = bytes.to_vec();
                let executed = Arc::new(AtomicBool::new(false));
                let flag = Arc::clone(&executed);
                queue
                    .run_under_step(&target, async move {
                        let at = observer.draft_disposition(session);
                        sink.lock().unwrap().push((write, at));
                        flag.store(true, Ordering::SeqCst);
                    })
                    .await;
                ran.push((actor, executed.load(Ordering::SeqCst)));
            }
        }
    }
    // Backspaces empty the draft, so the voice Enter types; history recall makes it unknown.
    assert_eq!(
        ran,
        vec![
            ("broadcast", false),
            ("voice", true),
            ("mailbox", false),
            ("broadcast", true),
            ("mailbox", false)
        ]
    );
    let writes = pty.lock().unwrap();
    assert_eq!(writes.len(), 2);
    assert!(
        writes.iter().all(|(_, at)| *at == DraftDisposition::Empty),
        "no Enter over a draft"
    );
}

/// A dispatcher over the real per-pane draft gate that records what it typed.
struct DraftGatedDispatcher {
    queue: Arc<ReferenceInputQueue>,
    alive: AtomicBool,
    delivered: Mutex<Vec<(String, DraftDisposition)>>,
    failed: Mutex<Vec<MutationFailedEvent>>,
}

impl DraftGatedDispatcher {
    fn new(queue: &Arc<ReferenceInputQueue>) -> Arc<Self> {
        Arc::new(Self {
            queue: Arc::clone(queue),
            alive: AtomicBool::new(true),
            delivered: Mutex::new(Vec::new()),
            failed: Mutex::new(Vec::new()),
        })
    }

    fn delivered_ids(&self) -> Vec<String> {
        self.delivered
            .lock()
            .unwrap()
            .iter()
            .map(|(id, _)| id.clone())
            .collect()
    }
}

impl SendDispatcher for DraftGatedDispatcher {
    fn deliver(&self, row: QueuedSend) -> BoxFuture<'static, DispatchOutcome> {
        let at = self.queue.draft_disposition(&row.session_id);
        self.delivered
            .lock()
            .unwrap()
            .push((row.request_id.clone(), at));
        let receipt = SentReceipt {
            request_id: row.request_id.clone(),
            session_id: Some(row.session_id.clone()),
            run_id: None,
        };
        Box::pin(std::future::ready(DispatchOutcome::Delivered(receipt)))
    }

    fn interrupt(
        &self,
        _session_id: String,
        _request_id: String,
    ) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn draft_hold(&self, session_id: &str) -> Option<QueueReason> {
        match self.queue.check_human_draft_before_write(session_id) {
            Ok(()) => None,
            Err(RefusalCode::HumanDraftPresent) => Some(QueueReason::HumanDraftPresent),
            Err(RefusalCode::HumanDraftUnknown) => Some(QueueReason::HumanDraftUnknown),
        }
    }

    fn alive(&self, _session_id: String) -> BoxFuture<'static, bool> {
        let alive = self.alive.load(Ordering::SeqCst);
        Box::pin(std::future::ready(alive))
    }

    fn occupant(
        &self,
        _session_id: &str,
        _named_registry: Option<&str>,
    ) -> ferryx_agent_control::delivery::PaneOccupant {
        ferryx_agent_control::delivery::PaneOccupant::Agent {
            registry: "claude".into(),
            reported: true,
        }
    }

    fn mutation_failed(&self, event: MutationFailedEvent) {
        self.failed.lock().unwrap().push(event);
    }
}

fn idle_reading(session: &str) -> ObservationDraft {
    ObservationDraft {
        session_id: session.into(),
        state: AgentControlState::Idle,
        state_source: AgentStateSource::Provider,
        tier: AgentTier::Native,
        prompt_id: None,
        kind: None,
        screen_revision: Some("rev-idle".into()),
        workspace_id: None,
        outcome: None,
        interrupted: false,
        lease_expires_at_ms: None,
    }
}

fn blocked_reading(session: &str, prompt: &str) -> ObservationDraft {
    ObservationDraft {
        state: AgentControlState::Blocked,
        prompt_id: Some(prompt.into()),
        screen_revision: Some(format!("rev-{prompt}")),
        ..idle_reading(session)
    }
}

fn fixed_clock(now: u64) -> Arc<dyn Fn() -> u64 + Send + Sync> {
    Arc::new(move || now)
}

fn status_reason(row: &QueuedSend) -> Option<QueueReason> {
    match row.status {
        SendStatus::Queued { reason } => Some(reason),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_queue_holds_scheduled_send_and_inbox_mail_behind_a_draft() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store(&companion_path(&dir));
    let inbox = InboxStore::new(Arc::clone(&store));
    let queue = Arc::new(ReferenceInputQueue::new());
    let dispatcher = DraftGatedDispatcher::new(&queue);
    let bus = Arc::new(AgentEventBus::new(64));
    let session = "sess-queue";
    bus.publish(idle_reading(session));
    let now = Arc::new(AtomicU64::new(5_000_000));
    let worker = SendQueueWorker::new(
        SendQueueStore::new(Arc::clone(&store)),
        Some(inbox.clone()),
        Arc::clone(&bus),
        dispatcher.clone(),
        manual_clock(&now),
    );

    queue.observe_human_input(session, b"typing...");
    let row = worker
        .submit(
            ScheduledSendPayload {
                request_id: "req-scheduled".into(),
                session_id: session.into(),
                text: "deploy when idle".into(),
                mode: SendMode::AfterTurn,
                expected_conversation_id: None,
            },
            None,
        )
        .await
        .expect("submit");
    assert_eq!(status_reason(&row), Some(QueueReason::HumanDraftPresent));

    let item = inbox
        .open_ask(question("ask-mail", session, false), 5_000_000)
        .expect("open ask");
    let won = inbox
        .answer_ask(&item.item_id, "answer-mail", answer("approved"), 5_000_001)
        .unwrap();
    assert!(matches!(won, Claim::Won(_)));
    now.store(5_000_010, Ordering::SeqCst);
    let mail = worker
        .mail(&item.item_id)
        .await
        .expect("mail")
        .expect("mail row");
    assert!(matches!(mail.kind, SendKind::InboxMail { .. }));

    queue.observe_human_input(session, b"\x1b[A");
    worker
        .drain_sessions(HashSet::from([session.to_string()]))
        .await;
    let held = worker.store().get("req-scheduled").unwrap().expect("row");
    assert_eq!(status_reason(&held), Some(QueueReason::HumanDraftUnknown));
    assert!(
        dispatcher.delivered_ids().is_empty(),
        "nothing is typed while the draft is held"
    );

    queue.observe_human_key_frame(session, b"\x1b");
    worker.note_draft_edge(session, false);
    for _ in 0..4 {
        worker
            .drain_sessions(HashSet::from([session.to_string()]))
            .await;
    }
    let mail_id = format!("inbox-mail:{}", item.item_id);
    assert_eq!(
        dispatcher.delivered_ids(),
        vec!["req-scheduled".to_string(), mail_id.clone()]
    );
    assert!(dispatcher
        .delivered
        .lock()
        .unwrap()
        .iter()
        .all(|(_, at)| *at == DraftDisposition::Empty));
    for request_id in ["req-scheduled", mail_id.as_str()] {
        let row = worker.store().get(request_id).unwrap().expect("row");
        assert!(
            matches!(row.status, SendStatus::Sent { .. }),
            "{request_id}"
        );
        assert_eq!(row.attempts, 1, "{request_id} dispatched once");
    }
}

// -------------------------------------------------------------------------------------------
// (5) Schema gate and workload windows
// -------------------------------------------------------------------------------------------

#[test]
fn schema_major_mismatch_is_rejected_and_compatible_skew_is_allowed() {
    let local = SchemaGate::current();
    assert_eq!(local.schema_major, Some(SCHEMA_MAJOR));
    assert_eq!(
        classify_schema_compatibility(&local, &local),
        SchemaCompatibility::Exact
    );

    let next_major = SchemaGate {
        schema_major: Some(SCHEMA_MAJOR + 1),
        ..local.clone()
    };
    assert_eq!(
        classify_schema_compatibility(&local, &next_major),
        SchemaCompatibility::Incompatible
    );
    assert_eq!(
        classify_schema_compatibility(&next_major, &local),
        SchemaCompatibility::Incompatible
    );

    let skewed = SchemaGate {
        schema_major: Some(SCHEMA_MAJOR),
        schema_fingerprint: Some("sha256:additive-optional-fields".into()),
    };
    assert_eq!(
        classify_schema_compatibility(&local, &skewed),
        SchemaCompatibility::CompatibleSkew
    );
    // A peer that predates the gate is classified, never rejected.
    assert_eq!(
        classify_schema_compatibility(&local, &SchemaGate::default()),
        SchemaCompatibility::CompatibleSkew
    );
    let wire: SchemaGate = serde_json::from_str(r#"{"schemaMajor":2}"#).expect("peer gate parses");
    assert_eq!(
        classify_schema_compatibility(&local, &wire),
        SchemaCompatibility::Incompatible
    );
}

fn manual_clock(now: &Arc<AtomicU64>) -> Arc<dyn Fn() -> u64 + Send + Sync> {
    let now = Arc::clone(now);
    Arc::new(move || now.load(Ordering::SeqCst))
}

#[test]
fn concurrent_heavy_requests_get_exactly_one_window_and_ttl_expiry_frees_it() {
    let now = Arc::new(AtomicU64::new(1_000));
    let manager = WorkloadWindowManager::with_limits(1, 4, manual_clock(&now));
    let barrier = Barrier::new(16);
    let grants: Vec<Result<_, _>> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..16)
            .map(|n| {
                let (manager, barrier) = (&manager, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    manager.try_acquire(WindowKind::Heavy, &format!("build-{n}"), 1, 1_000)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("worker"))
            .collect()
    });
    let granted: Vec<_> = grants
        .iter()
        .filter_map(|grant| grant.as_ref().ok())
        .collect();
    assert_eq!(granted.len(), 1, "heavy concurrency is one");
    assert!(grants
        .iter()
        .filter_map(|grant| grant.as_ref().err())
        .all(|refusal| matches!(
            refusal,
            WindowRefusal::Busy {
                retry_after_ms: 1_000,
                ..
            }
        )));
    let holder = granted[0].window_id.clone();
    assert!(manager.quiet_paused());
    assert!(matches!(
        manager.try_acquire(WindowKind::Quiet, "lint", 1, 1_000),
        Err(WindowRefusal::Busy { .. })
    ));

    // A heartbeat renews the lease; without one it expires on the injected clock.
    now.store(1_999, Ordering::SeqCst);
    assert_eq!(manager.heartbeat(&holder), Some(2_999));
    now.store(2_998, Ordering::SeqCst);
    assert_eq!(manager.active(WindowKind::Heavy), 1);
    now.store(2_999, Ordering::SeqCst);
    assert_eq!(
        manager.active(WindowKind::Heavy),
        0,
        "an unrenewed lease expires"
    );
    assert_eq!(manager.heartbeat(&holder), None);
    assert!(!manager.quiet_paused());
    let next = manager
        .try_acquire(WindowKind::Heavy, "build-next", 1, 1_000)
        .expect("freed window");
    assert_ne!(next.window_id, holder);
    assert!(
        !manager.release(&holder),
        "the expired window cannot be released again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_heavy_guard_wakes_the_waiting_holder() {
    let now = Arc::new(AtomicU64::new(10_000));
    let manager = Arc::new(WorkloadWindowManager::with_limits(1, 4, manual_clock(&now)));
    let first = manager
        .acquire(WindowKind::Heavy, 1, 600_000, Duration::ZERO)
        .await
        .expect("first heavy window");
    assert_eq!(first.kind(), WindowKind::Heavy);
    assert_eq!(manager.active(WindowKind::Heavy), 1);

    let waiter = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move {
            manager
                .acquire(WindowKind::Heavy, 1, 600_000, SIGNAL_BOUND)
                .await
        })
    };
    assert!(matches!(
        manager.try_acquire(WindowKind::Heavy, "probe", 1, 1_000),
        Err(WindowRefusal::Busy { .. })
    ));
    drop(first);
    let second = tokio::time::timeout(SIGNAL_BOUND, waiter)
        .await
        .expect("the waiter is woken by the release")
        .expect("waiter task")
        .expect("second heavy window");
    assert_eq!(
        manager.active(WindowKind::Heavy),
        1,
        "still serialized: one heavy holder"
    );
    drop(second);
    assert_eq!(
        manager.active(WindowKind::Heavy),
        0,
        "drop releases the lease"
    );
}

// -------------------------------------------------------------------------------------------
// (6) Multi-device triage, mutation.failed, send-queue CAS and receipted git writes
// -------------------------------------------------------------------------------------------

fn change(
    state: TriageState,
    episode: Option<String>,
    revision: Option<u64>,
    snooze: Option<u64>,
) -> TriageChange {
    TriageChange {
        state,
        snooze_until_ms: snooze,
        expected_episode: episode,
        expected_revision: revision,
    }
}

#[test]
fn stale_triage_undo_after_episode_advance_leaves_the_new_episode_intact() {
    let bus = Arc::new(AgentEventBus::new(64));
    let session = "sess-triage";
    bus.publish(blocked_reading(session, "p1"));
    let first = bus.episode_id(session).expect("a prompt opens an episode");

    let done = bus.apply_triage(
        session,
        &change(TriageState::Done, Some(first.clone()), Some(0), None),
        100,
    );
    let done = done.expect("device A settles the episode");
    assert_eq!(done.state(), TriageState::Done);
    let snooze = change(
        TriageState::Snoozed,
        Some(first.clone()),
        Some(0),
        Some(10_000),
    );
    assert_eq!(
        bus.apply_triage(session, &snooze, 101),
        Err(TriageRefusal::StaleRevision)
    );

    // The agent asks again: a new episode wakes the settled session.
    bus.publish(blocked_reading(session, "p2"));
    let second = bus.episode_id(session).expect("second episode");
    assert_ne!(first, second);
    let woken = bus.triage(session);
    assert_eq!(woken.state(), TriageState::Open);
    assert_eq!(woken.episode.as_deref(), Some(second.as_str()));
    let woken_revision = woken.revision();
    assert!(woken_revision > done.revision());

    // Device B's undo of the old episode is refused and changes nothing.
    let stale_undo = change(
        TriageState::Open,
        Some(first.clone()),
        Some(done.revision()),
        None,
    );
    assert_eq!(
        bus.apply_triage(session, &stale_undo, 102),
        Err(TriageRefusal::StaleEpisode)
    );
    let undo_without_episode = change(TriageState::Open, None, Some(done.revision()), None);
    assert_eq!(
        bus.apply_triage(session, &undo_without_episode, 103),
        Err(TriageRefusal::StaleRevision)
    );
    assert_eq!(bus.triage(session), woken);

    // Concurrent Done and Snooze on the new episode at the same revision: one wins.
    let barrier = Barrier::new(2);
    let (a, b) = std::thread::scope(|scope| {
        let done = scope.spawn(|| {
            barrier.wait();
            bus.apply_triage(
                session,
                &change(
                    TriageState::Done,
                    Some(second.clone()),
                    Some(woken_revision),
                    None,
                ),
                200,
            )
        });
        let snooze = scope.spawn(|| {
            barrier.wait();
            let request = change(
                TriageState::Snoozed,
                Some(second.clone()),
                Some(woken_revision),
                Some(50_000),
            );
            bus.apply_triage(session, &request, 200)
        });
        (done.join().unwrap(), snooze.join().unwrap())
    });
    assert!(
        a.is_ok() ^ b.is_ok(),
        "exactly one concurrent triage applies"
    );
    let loser = if a.is_ok() { b } else { a };
    assert_eq!(loser, Err(TriageRefusal::StaleRevision));
    let current = bus.triage(session);
    assert_eq!(current.episode.as_deref(), Some(second.as_str()));
    assert_eq!(current.revision(), woken_revision + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_that_fails_for_good_emits_mutation_failed() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store(&companion_path(&dir));
    let queue = Arc::new(ReferenceInputQueue::new());
    let dispatcher = DraftGatedDispatcher::new(&queue);
    let bus = Arc::new(AgentEventBus::new(64));
    let session = "sess-exited";
    bus.publish(idle_reading(session));
    let worker = SendQueueWorker::new(
        SendQueueStore::new(Arc::clone(&store)),
        None,
        Arc::clone(&bus),
        dispatcher.clone(),
        fixed_clock(7_000_000),
    );
    queue.observe_human_input(session, b"hold");
    worker
        .submit(
            ScheduledSendPayload {
                request_id: "req-exit".into(),
                session_id: session.into(),
                text: "after the turn".into(),
                mode: SendMode::AfterTurn,
                expected_conversation_id: None,
            },
            Some("device-b".into()),
        )
        .await
        .expect("submit");
    dispatcher.alive.store(false, Ordering::SeqCst);
    worker.session_exited(session);
    worker
        .drain_sessions(HashSet::from([session.to_string()]))
        .await;

    let failed = dispatcher.failed.lock().unwrap().clone();
    assert_eq!(failed.len(), 1);
    let event = &failed[0];
    assert_eq!(event.request_id, "req-exit");
    assert_eq!(event.kind, TeamMachineOp::ScheduledSend.op_name());
    assert_eq!(event.code, SESSION_EXITED);
    let wire = serde_json::to_value(event).expect("event serializes");
    assert_eq!(wire["requestId"], "req-exit");
    let back: MutationFailedEvent = serde_json::from_value(wire).expect("event parses");
    assert_eq!(&back, event);
    assert!(
        dispatcher.delivered_ids().is_empty(),
        "a failed send typed nothing"
    );
    let row = worker.store().get("req-exit").unwrap().expect("row");
    assert!(matches!(row.status, SendStatus::Failed { .. }));
}

#[test]
fn concurrent_enqueue_and_dispatch_claims_never_double_dispatch() {
    let dir = TempDir::new().expect("tempdir");
    let path = companion_path(&dir);
    let stores = [
        SendQueueStore::new(open_store(&path)),
        SendQueueStore::new(open_store(&path)),
    ];
    let payload = ScheduledSendPayload {
        request_id: "req-cas".into(),
        session_id: "sess-cas".into(),
        text: "only once".into(),
        mode: SendMode::AfterTurn,
        expected_conversation_id: None,
    };
    let barrier = Barrier::new(16);
    let enqueued: Vec<bool> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..16)
            .map(|n| {
                let (queue, barrier, payload) = (&stores[n % 2], &barrier, &payload);
                scope.spawn(move || {
                    barrier.wait();
                    queue.enqueue(payload, None, 0, 1_000 + n as u64).is_ok()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect()
    });
    assert!(
        enqueued.iter().all(|ok| *ok),
        "identical retries all return the one row"
    );
    assert_eq!(stores[0].rows().unwrap().len(), 1);

    let mutated = ScheduledSendPayload {
        text: "something else".into(),
        ..payload.clone()
    };
    assert!(matches!(
        stores[1].enqueue(&mutated, None, 0, 2_000),
        Err(SendQueueError::RequestConflict)
    ));
    let other_sender = stores[1].enqueue(&payload, Some("device-x".into()), 0, 2_001);
    assert!(matches!(other_sender, Err(SendQueueError::RequestConflict)));

    let barrier = Barrier::new(16);
    let claims: Vec<bool> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..16)
            .map(|n| {
                let (queue, barrier) = (&stores[n % 2], &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    queue.begin_dispatch("req-cas", 3_000).unwrap().is_some()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect()
    });
    assert_eq!(
        claims.iter().filter(|won| **won).count(),
        1,
        "exactly one drain dispatches"
    );

    // The daemon dies mid-dispatch: recovery makes the row a terminal unknown, never requeued.
    let promoted = stores[1].recover(4_000).unwrap();
    assert_eq!(promoted.len(), 1);
    let row = stores[0].get("req-cas").unwrap().expect("row");
    assert!(matches!(row.status, SendStatus::Unknown { .. }));
    assert!(row.status.is_terminal());
    assert!(stores[0]
        .begin_dispatch("req-cas", 5_000)
        .unwrap()
        .is_none());
    assert!(
        stores[0].recover(6_000).unwrap().is_empty(),
        "recovery is idempotent"
    );
    let slot = open_store(&path).snapshot().unwrap();
    assert!(slot
        .pending_sends
        .values()
        .any(|send| send.request_id == "req-cas" && send.outcome_unknown));
    let resolved = stores[0]
        .resolve_unknown("req-cas", 7_000)
        .unwrap()
        .expect("row");
    assert!(matches!(resolved.status, SendStatus::Cancelled));
    assert_eq!(resolved.attempts, 1);
}

fn git(dir: &Path, args: &[&str]) -> String {
    run_git(dir, args)
        .unwrap_or_else(|error| panic!("git {args:?}: {error}"))
        .trim()
        .to_string()
}

fn setup_repo() -> TempDir {
    let repo = TempDir::new().expect("repo tempdir");
    git(repo.path(), &["init", "-q"]);
    git(repo.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(repo.path(), &["config", "user.name", "Ferryx Test"]);
    git(repo.path(), &["config", "user.email", "test@ferryx.dev"]);
    git(repo.path(), &["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.path().join("README.md"), "# base\n").unwrap();
    git(repo.path(), &["add", "README.md"]);
    git(repo.path(), &["commit", "-q", "-m", "base"]);
    repo
}

fn stage(repo: &Path, name: &str) {
    std::fs::write(repo.join(name), format!("{name}\n")).unwrap();
    git(repo, &["add", name]);
}

/// Rewrites a completed receipt row into the state a daemon leaves when it dies after the git
/// write was dispatched and before its receipt was recorded.
fn crash_before_receipt(store: &CompanionStateStore, request_id: &str, now_ms: u64) {
    store
        .update(now_ms, |state| {
            let row = state
                .git_write_receipts
                .get_mut(request_id)
                .expect("receipt row");
            let mut payload: serde_json::Value =
                serde_json::from_str(&row.worktree_id).map_err(|_| CompanionStateError::Corrupt)?;
            payload["receipt"] = serde_json::Value::Null;
            row.worktree_id = payload.to_string();
            row.completed_at_ms = None;
            row.outcome_unknown = false;
            Ok(())
        })
        .expect("simulate crash");
}

#[test]
fn receipted_commit_crashed_in_flight_stays_terminal_outcome_unknown() {
    let repo = setup_repo();
    let dir = TempDir::new().expect("tempdir");
    let store = open_store(&companion_path(&dir));
    let ledger = GitWriteLedger {
        store: &store,
        repo_id: "repo-1".into(),
        now_ms: 50_000,
    };
    let base = git(repo.path(), &["rev-parse", "HEAD"]);
    stage(repo.path(), "a.txt");
    let options = CommitOptions {
        request_id: Some("req-commit".into()),
        expected_head: Some(base.clone()),
        expected_branch: Some("main".into()),
        message: "add a".into(),
        ..CommitOptions::default()
    };
    let applied = git_commit_with_receipt(repo.path(), &options, &ledger).expect("commit");
    assert_eq!(applied.status, GitWriteStatus::Applied);
    assert_eq!(applied.op, GitWriteOp::Commit);
    let head = git(repo.path(), &["rev-parse", "HEAD"]);
    assert_eq!(applied.resulting_head.as_deref(), Some(head.as_str()));

    // A replay returns the stored receipt and runs nothing.
    stage(repo.path(), "b.txt");
    assert_eq!(
        git_commit_with_receipt(repo.path(), &options, &ledger).expect("replay"),
        applied
    );
    assert_eq!(git(repo.path(), &["rev-list", "--count", "HEAD"]), "2");
    // The same request id with a mutated intent is a conflict.
    let mutated = CommitOptions {
        message: "add a, differently".into(),
        ..options.clone()
    };
    assert!(matches!(
        git_commit_with_receipt(repo.path(), &mutated, &ledger),
        Err(GitChangeError::RequestConflict { .. })
    ));

    crash_before_receipt(&store, "req-commit", 60_000);
    for attempt in 0..2 {
        let retried = git_commit_with_receipt(repo.path(), &options, &ledger);
        assert!(
            matches!(retried, Err(GitChangeError::OutcomeUnknown { ref request_id }) if request_id == "req-commit"),
            "attempt {attempt}"
        );
    }
    assert_eq!(
        git(repo.path(), &["rev-list", "--count", "HEAD"]),
        "2",
        "never committed again"
    );
    assert_eq!(
        git(repo.path(), &["diff", "--cached", "--name-only"]),
        "b.txt"
    );
    let row = store.snapshot().unwrap().git_write_receipts["req-commit"].clone();
    assert!(row.outcome_unknown, "the unknown outcome is durable");
    store.prune(60_000 + RETENTION_MS * 3).unwrap();
    assert!(store
        .snapshot()
        .unwrap()
        .git_write_receipts
        .contains_key("req-commit"));
}

#[test]
fn receipted_push_crashed_in_flight_stays_terminal_outcome_unknown() {
    let repo = setup_repo();
    let remote = TempDir::new().expect("remote tempdir");
    git(remote.path(), &["init", "-q", "--bare"]);
    let remote_path = remote.path().to_str().expect("utf-8 path").to_string();
    git(repo.path(), &["remote", "add", "origin", &remote_path]);
    let dir = TempDir::new().expect("tempdir");
    let store = open_store(&companion_path(&dir));
    let ledger = GitWriteLedger {
        store: &store,
        repo_id: "repo-push".into(),
        now_ms: 70_000,
    };
    let options = PushOptions {
        request_id: Some("req-push".into()),
        expected_branch: Some("main".into()),
        ..PushOptions::default()
    };
    let pushed = git_push_with_receipt(repo.path(), &options, &ledger).expect("push");
    assert_eq!(pushed.receipt.status, GitWriteStatus::Applied);
    assert!(pushed.set_upstream);
    let pushed_head = git(repo.path(), &["rev-parse", "HEAD"]);
    assert_eq!(
        git(remote.path(), &["rev-parse", "refs/heads/main"]),
        pushed_head
    );

    crash_before_receipt(&store, "req-push", 80_000);
    stage(repo.path(), "c.txt");
    git(repo.path(), &["commit", "-q", "-m", "local only"]);
    for attempt in 0..2 {
        let retried = git_push_with_receipt(repo.path(), &options, &ledger);
        assert!(
            matches!(retried, Err(GitChangeError::OutcomeUnknown { .. })),
            "attempt {attempt}"
        );
    }
    assert_eq!(
        git(remote.path(), &["rev-parse", "refs/heads/main"]),
        pushed_head,
        "the remote never received a second push"
    );
    assert!(store.snapshot().unwrap().git_write_receipts["req-push"].outcome_unknown);
}
