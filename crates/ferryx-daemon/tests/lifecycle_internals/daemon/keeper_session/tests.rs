use super::*;

fn temp_store() -> (tempfile::TempDir, OwnershipStore) {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = OwnershipStore::at(dir.path().join(OWNERSHIP_FILE_NAME));
    (dir, store)
}

fn keeper_record(session_id: &str) -> OwnershipRecord {
    OwnershipRecord {
        session_id: session_id.to_string(),
        owner: SessionOwner::Keeper,
        epoch: 7,
        cols: 80,
        rows: 24,
        pid: 4242,
        process_start_time: Some(1_700_000_000_000),
        generation: Some("1.0.0".into()),
        created_at: 1,
        checkpoint_offset: 128,
        vault_principal: None,
    }
}

#[test]
fn a_keeper_principal_survives_a_generation_change_and_is_revoked_once_on_exit() {
    // The pane outlives the daemon generation that spawned it, so the principal has to cross
    // that boundary on disk. A fresh store over the same path stands in for the successor.
    let (dir, store) = temp_store();
    store.record(keeper_record("durable")).expect("record");
    store
        .record_vault_principal("durable", "ferryx::durable")
        .expect("record principal");

    let successor = OwnershipStore::at(dir.path().join(OWNERSHIP_FILE_NAME));
    assert_eq!(
        successor.vault_principal("durable").as_deref(),
        Some("ferryx::durable"),
        "the successor generation must recover the principal from disk, not from memory"
    );

    let revoked = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let runtime = keeper_runtime_with_revoker(dir.path(), {
        let revoked = Arc::clone(&revoked);
        Arc::new(move |principal: &str| {
            revoked.lock().push(principal.to_string());
            true
        })
    });
    assert!(
        runtime.revoke_vault_capability("durable"),
        "a held principal reports that it revoked"
    );
    assert_eq!(
        revoked.lock().as_slice(),
        ["ferryx::durable".to_string()].as_slice(),
        "the recorded principal is the one revoked"
    );
    assert_eq!(
        runtime.ownership().store().vault_principal("durable"),
        None,
        "a delivered revocation clears the record so it is not replayed"
    );
    assert!(
        !runtime.revoke_vault_capability("durable"),
        "a second exit of the same session revokes nothing"
    );
    assert_eq!(revoked.lock().len(), 1, "and never revokes twice");
}

#[test]
fn a_failed_revocation_keeps_the_principal_for_the_next_attempt() {
    // The broker may be unreachable exactly when a pane dies. Dropping the principal then would
    // strand a live capability with no remaining record of it.
    let (dir, store) = temp_store();
    store.record(keeper_record("retry")).expect("record");
    store
        .record_vault_principal("retry", "ferryx::retry")
        .expect("record principal");
    let runtime = keeper_runtime_with_revoker(dir.path(), Arc::new(|_: &str| false));

    assert!(
        runtime.revoke_vault_capability("retry"),
        "an undelivered revocation still reports that a principal was held"
    );
    assert_eq!(
        runtime
            .ownership()
            .store()
            .vault_principal("retry")
            .as_deref(),
        Some("ferryx::retry"),
        "the principal must stay recorded for a later generation to retry"
    );
}

#[test]
fn a_revocation_the_revoker_will_not_take_stays_queued_so_a_crash_cannot_lose_it() {
    // A revoker that cannot take durable ownership reports `false`. Treating that as delivered
    // is the defect this pins: the caller would drop its durable principal, and a crash before
    // the broker applied the revocation would leave a live capability that nothing names.
    let (dir, store) = temp_store();
    store.record(keeper_record("crash")).expect("record");
    store
        .record_vault_principal("crash", "ferryx::crash")
        .expect("record principal");
    let runtime = keeper_runtime_with_revoker(dir.path(), Arc::new(|_: &str| false));

    assert!(runtime.revoke_vault_capability("crash"));

    let successor = OwnershipStore::at(dir.path().join(OWNERSHIP_FILE_NAME));
    assert_eq!(
        successor.pending_vault_revocations(),
        ["ferryx::crash".to_string()],
        "a revocation the revoker would not take must be on disk, not only in this process"
    );
    assert_eq!(
        successor.vault_principal("crash").as_deref(),
        Some("ferryx::crash"),
        "and the principal record is kept too, so either path can retry it"
    );
}

#[test]
fn a_confirmed_revocation_leaves_nothing_queued() {
    let (dir, store) = temp_store();
    store.record(keeper_record("done")).expect("record");
    store
        .record_vault_principal("done", "ferryx::done")
        .expect("record principal");
    let runtime = keeper_runtime_with_revoker(dir.path(), Arc::new(|_: &str| true));

    assert!(runtime.revoke_vault_capability("done"));

    let successor = OwnershipStore::at(dir.path().join(OWNERSHIP_FILE_NAME));
    assert!(
        successor.pending_vault_revocations().is_empty(),
        "a confirmed revocation must not be replayed by the next generation"
    );
    assert_eq!(successor.vault_principal("done"), None);
}

#[test]
fn replay_drops_only_what_the_revoker_accepted_and_keeps_the_rest() {
    // A generation that dies between queueing and confirmation leaves entries behind. The
    // successor replays them, and must keep the ones it still cannot confirm.
    let (dir, store) = temp_store();
    store
        .enqueue_vault_revocation("ferryx::confirmed")
        .expect("queue");
    store
        .enqueue_vault_revocation("ferryx::stuck")
        .expect("queue");
    let runtime = keeper_runtime_with_revoker(
        dir.path(),
        Arc::new(|principal: &str| principal == "ferryx::confirmed"),
    );

    assert_eq!(
        runtime.replay_pending_vault_revocations(),
        ["ferryx::confirmed".to_string()],
        "only the revocation the revoker took is reported as handed off"
    );

    let successor = OwnershipStore::at(dir.path().join(OWNERSHIP_FILE_NAME));
    assert_eq!(
        successor.pending_vault_revocations(),
        ["ferryx::stuck".to_string()],
        "a revocation the revoker would not take stays queued for the next attempt"
    );
}

#[test]
fn a_readiness_transition_replays_the_keeper_queue_without_waiting_for_a_restart() {
    // start_production replays once, but the broker can become ready again later (reattach/
    // restart-after-abort) while queued revocations are still owed. The readiness hook is that
    // event: firing it replays the queue the same way, with no timer.
    let (dir, store) = temp_store();
    store
        .enqueue_vault_revocation("ferryx::queued")
        .expect("queue");
    let replayed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let replayed_hook = Arc::clone(&replayed);
    let runtime = Arc::new(keeper_runtime_with_revoker(
        dir.path(),
        Arc::new(|_: &str| true),
    ));
    let hook_runtime = Arc::clone(&runtime);
    let on_ready: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let handed_off = hook_runtime.replay_pending_vault_revocations();
        replayed_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(handed_off);
    });

    on_ready();

    assert_eq!(
        *replayed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec!["ferryx::queued".to_string()]
    );
    let successor = OwnershipStore::at(dir.path().join(OWNERSHIP_FILE_NAME));
    assert!(
        successor.pending_vault_revocations().is_empty(),
        "the readiness transition must drain the queue, not defer it to the next daemon generation"
    );
    let _ = runtime;
}

#[test]
fn a_vanished_principal_is_queued_by_the_same_save_that_forgets_it() {
    // The returned `vanished_principals` is memory: a crash right after reconcile would lose a
    // capability named only there. The obligation has to be durable before the caller sees it.
    let (dir, store) = temp_store();
    store.record(keeper_record("gone")).expect("record");
    store
        .record_vault_principal("gone", "ferryx::gone")
        .expect("record principal");

    let discovery = reconcile_startup(&store, Vec::new()).expect("reconcile");
    assert_eq!(discovery.vanished_principals, ["ferryx::gone".to_string()]);

    let successor = OwnershipStore::at(dir.path().join(OWNERSHIP_FILE_NAME));
    assert_eq!(
        successor.pending_vault_revocations(),
        ["ferryx::gone".to_string()],
        "the vanished principal must survive a crash between reconcile and revocation"
    );
}

#[test]
fn discovery_reports_the_principals_of_sessions_that_vanished() {
    // Reconcile forgets a vanished record, so this is the only place the principal can still be
    // named. Losing it would leave the capability live with nothing left to revoke it by.
    let (_dir, store) = temp_store();
    store.record(keeper_record("gone")).expect("record");
    store
        .record_vault_principal("gone", "ferryx::gone")
        .expect("record principal");

    let discovery = reconcile_startup(&store, Vec::new()).expect("reconcile");
    assert_eq!(discovery.vanished, ["gone".to_string()]);
    assert_eq!(
        discovery.vanished_principals,
        ["ferryx::gone".to_string()],
        "the vanished pane's principal must be reported, not dropped with its record"
    );
    assert_eq!(
        store.vault_principal("gone"),
        None,
        "and the record itself is gone"
    );
}

#[test]
fn the_flag_routes_new_sessions_only_and_never_rewrites_an_existing_owner() {
    let (_dir, store) = temp_store();
    store
        .record(OwnershipRecord {
            owner: SessionOwner::Daemon,
            ..keeper_record("direct-1")
        })
        .expect("record direct");
    let table = store.set_keeper_enabled(true).expect("enable");
    assert_eq!(table.new_session_owner(), SessionOwner::Keeper);
    assert_eq!(table.owner_of("direct-1"), Some(SessionOwner::Daemon));

    let table = store.set_keeper_enabled(false).expect("disable");
    assert_eq!(table.new_session_owner(), SessionOwner::Daemon);
    assert_eq!(table.owner_of("direct-1"), Some(SessionOwner::Daemon));
}

#[test]
fn disabling_leaves_keeper_sessions_recorded_and_attachable() {
    let (_dir, store) = temp_store();
    store
        .record(keeper_record("keeper-1"))
        .expect("record keeper");
    let table = store.set_keeper_enabled(false).expect("disable");
    assert_eq!(table.owner_of("keeper-1"), Some(SessionOwner::Keeper));
    assert_eq!(table.keeper_owned_count(), 1);
}

#[test]
fn rollback_is_refused_with_the_exact_count_until_keeper_sessions_end() {
    let (_dir, store) = temp_store();
    store.record(keeper_record("keeper-1")).expect("first");
    store.record(keeper_record("keeper-2")).expect("second");

    match store.refuse_rollback_if_keeper_sessions() {
        Err(OwnershipRefusal::RollbackWithKeeperSessions { count }) => assert_eq!(count, 2),
        other => panic!("rollback must be refused, got {other:?}"),
    }
    assert!(store
        .refuse_rollback_if_keeper_sessions()
        .expect_err("still refused")
        .message()
        .contains("ROLLBACK_REFUSED_KEEPER_SESSIONS: 2 session(s)"));

    store.forget("keeper-1").expect("end first");
    store.forget("keeper-2").expect("end second");
    store
        .refuse_rollback_if_keeper_sessions()
        .expect("rollback allowed once no keeper session lives");
}

#[test]
fn a_missing_store_is_empty_rather_than_an_error() {
    let (_dir, store) = temp_store();
    let table = store.load().expect("missing file is empty");
    assert!(table.sessions.is_empty());
    assert!(!table.keeper_ownership_enabled);
}

#[test]
fn checkpoint_cadence_fires_on_bytes_then_on_the_interval() {
    let start = Instant::now();
    let mut clock = CheckpointClock::new(CheckpointCadence::default(), start);
    assert!(!clock.observe(1024, start));
    assert!(clock.observe(2 * 1024 * 1024, start));

    clock.committed(4096, start);
    assert_eq!(clock.committed_offset(), 4096);
    assert!(!clock.observe(1, start + Duration::from_secs(59)));
    assert!(clock.observe(1, start + Duration::from_secs(60)));
}

#[test]
fn reconcile_reports_sessions_the_keeper_no_longer_holds() {
    let (_dir, store) = temp_store();
    store.record(keeper_record("keeper-gone")).expect("record");
    let discovery = reconcile_startup(
        &store,
        vec![KeeperSessionView {
            session_id: "keeper-live".into(),
            pid: 99,
            epoch: 11,
            sequence_offset: 512,
            cols: 100,
            rows: 40,
            owner: "keeper".into(),
            generation: "1.2.3".into(),
        }],
    )
    .expect("reconcile");

    assert_eq!(discovery.vanished, vec!["keeper-gone".to_string()]);
    assert_eq!(discovery.keeper_session_count(), 1);
    let table = store.load().expect("table");
    assert!(!table.sessions.contains_key("keeper-gone"));
    assert_eq!(table.owner_of("keeper-live"), Some(SessionOwner::Keeper));
}

#[test]
fn an_attached_gap_page_surfaces_both_offsets() {
    // A gap carries no bytes: partial chunks are dropped by the client rather than passed off as
    // a complete history, so the page folds to the gap alone and the parser is reset before any
    // later byte is applied.
    let page = ReplayReply {
        chunks: vec![(4096, String::new())],
        end_sequence: 0,
        more: false,
        gap: Some(crate::daemon::keeper_client::ReplayGap {
            requested_after_sequence: 12,
            available_from_sequence: 4096,
        }),
    };
    assert_eq!(
        replay_events(page),
        vec![AttachedEvent::Gap {
            requested_after_sequence: 12,
            available_from_sequence: 4096,
        }]
    );
}

#[test]
fn an_output_page_carries_each_chunks_offset_and_bytes() {
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine as _;
    // An empty chunk is not an event: queueing it would move nothing forward while looking like
    // progress, so only the chunk that decodes to bytes survives.
    let page = ReplayReply {
        chunks: vec![(60, String::new()), (64, BASE64.encode(b"hi"))],
        end_sequence: 66,
        more: false,
        gap: None,
    };
    assert_eq!(
        replay_events(page),
        vec![AttachedEvent::Output {
            sequence_offset: 64,
            data: b"hi".to_vec(),
        }]
    );
}

/// A recovery reads the tail its hub can hold, not the oldest retained page the keeper offers.
///
/// The keeper's `ATTACH` copies at most one 512 KiB page and its ack names the session **head**,
/// not where that page ends. Starting a recovery at a caller offset near the log's start
/// therefore delivers the oldest page and leaves the ring evicting its own tail as the pump pages
/// forward: the history a client is served is a prefix that stops before the bytes it cares
/// about. This is the no-gap case's arithmetic -- a 720 KiB log, a 512 KiB ring, and `READY:` in
/// the last few hundred bytes -- so the numbers below are that case's, not invented ones.
#[test]
fn a_recovery_reads_the_tail_its_ring_can_hold_not_the_oldest_page() {
    let head = 720_249u64;
    let ring = 512 * 1024u64;

    // The successor daemon's own resume offset is the keeper's committed checkpoint offset,
    // which is 0 when none was ever committed.
    let (start, skipped) = recovery_read_start(0, head, ring);
    assert!(
        skipped,
        "a 720 KiB log does not fit a 512 KiB ring, so a prefix is skipped"
    );
    assert_eq!(
        start,
        head - ring,
        "the read begins at the first byte the ring will keep"
    );
    assert!(
        start > 0 && start + ring == head,
        "the window covers exactly the ring's worth of trailing bytes"
    );
    // The failure this replaces: reading from 0 handed over `[0, 524288)` and left
    // `[524288, 720249)` -- where `READY:` sits, at 720109 -- unread. So the window must begin
    // at or before 524288, or exactly those unread bytes stay unread.
    assert!(
        start < 720_109,
        "READY: falls inside the window that is actually read"
    );
    assert!(
        start <= 524_288,
        "the window covers [524288, head), which the old first page never read"
    );

    // A log that already fits the ring is read whole from the caller's offset: nothing skipped.
    let (start, skipped) = recovery_read_start(0, 4096, ring);
    assert_eq!((start, skipped), (0, false));

    // A caller resuming inside the window keeps its own offset: only the excess before the
    // window is dropped, never bytes it has already applied.
    let (start, skipped) = recovery_read_start(700_000, head, ring);
    assert_eq!((start, skipped), (700_000, false));

    // A head below the ring size must not underflow into a huge start.
    let (start, skipped) = recovery_read_start(0, 10, ring);
    assert_eq!((start, skipped), (0, false));
}

#[test]
fn recovered_session_reports_a_required_parser_reset_only_on_a_gap() {
    let intact = RecoveredSession {
        session_id: "s".into(),
        epoch: 1,
        sequence_offset: 8,
        checkpoint_id: None,
        checkpoint_bytes: None,
        replayed: b"abc".to_vec(),
        replay_gap: None,
        prefix_skipped: false,
    };
    assert!(!intact.requires_parser_reset());
    let gapped = RecoveredSession {
        replay_gap: Some(ReplayGapKind {
            requested_after_sequence: 1,
            available_from_sequence: 9,
        }),
        ..intact
    };
    assert!(gapped.requires_parser_reset());
}

#[test]
fn a_failing_restore_hook_fails_the_pump_before_any_runtime_entry_exists() {
    // R2-F2a-03: the F-R2-02 chain is `RestoreHook -> start_pump -> Err(Incompatible)`. The
    // existing coverage only reached the deserialize and unknown-session refusals in
    // `restore_checkpoint`, so a `start_pump` that swallowed the hook error (`.ok()`, `let _ =`)
    // would still have passed. This drives the hook refusal itself and proves nothing is
    // registered when it fires.
    let (_dir, mut runtime) = runtime_without_a_keeper();
    runtime.set_restore(Arc::new(|_, _| {
        Err("the hub refused the snapshot".to_string())
    }));
    let (tx, _rx) = tokio::sync::mpsc::channel::<KeeperOutput>(8);
    let recovered = RecoveredSession {
        session_id: "refused".into(),
        epoch: 7,
        sequence_offset: 128,
        checkpoint_id: Some("cp-1".into()),
        checkpoint_bytes: Some(b"not a snapshot".to_vec()),
        replayed: Vec::new(),
        replay_gap: None,
        prefix_skipped: false,
    };

    let error = runtime
        .begin_pump("refused", 7, recovered, 4242, None, PumpSink(tx))
        .expect_err("a checkpoint the hook cannot apply must fail the pump");
    assert!(
        matches!(error, KeeperSessionError::Incompatible(ref detail)
                if detail.contains("the hub refused the snapshot")),
        "the hook's own refusal is what fails the pump, got {error:?}"
    );
    assert!(
        runtime.statuses().is_empty(),
        "a refused restore must not register a runtime status"
    );
    assert!(
        !runtime.owns("refused"),
        "a refused restore must not make this runtime claim the session"
    );
}

#[test]
fn epochs_are_strictly_increasing() {
    let source = EpochSource::seeded(41);
    let first = source.acquire();
    let second = source.acquire();
    assert!(second > first);
    assert!(first >= 41);
}

/// A runtime with no keeper socket behind it: enough for every verb test whose answer is decided
/// before a frame is written.
fn runtime_without_a_keeper() -> (tempfile::TempDir, KeeperRuntime) {
    let dir = tempfile::tempdir().expect("runtime dir");
    let store = OwnershipStore::in_runtime_dir(dir.path());
    let ownership = Arc::new(KeeperOwnership::new(store, CheckpointCadence::default()));
    let runtime = KeeperRuntime::new(KeeperSessionHost::new(dir.path()), ownership);
    (dir, runtime)
}

/// A runtime over the store at `dir`, with a scripted vault revoker.
fn keeper_runtime_with_revoker(
    dir: &std::path::Path,
    revoker: KeeperVaultRevoker,
) -> KeeperRuntime {
    let store = OwnershipStore::at(dir.join(OWNERSHIP_FILE_NAME));
    let ownership = Arc::new(KeeperOwnership::new(store, CheckpointCadence::default()));
    let mut runtime = KeeperRuntime::new(KeeperSessionHost::new(dir), ownership);
    runtime.set_vault_revoker(revoker);
    runtime
}

fn server_status(session_id: &str, epoch: u64) -> KeeperSessionStatus {
    KeeperSessionStatus {
        session_id: session_id.to_string(),
        epoch,
        parser_reset_required: false,
        sequence_offset: 0,
        pid: 4242,
        process_start_time: None,
    }
}

#[test]
fn an_ended_session_drops_its_record_only_once_no_pump_serves_it() {
    // The receiver settles a pane when its output ends. A pump that ended for a reason other
    // than the child's exit leaves the runtime entry in place, and that pane may still run.
    let (_dir, runtime) = runtime_without_a_keeper();
    let store = runtime.ownership().store();
    store.record(keeper_record("ended")).expect("record");
    store.record(keeper_record("served")).expect("record");
    runtime.install_status_for_test(server_status("served", 7));

    assert!(
        !runtime.forget_ended_session("served"),
        "a served pane keeps its record"
    );
    assert!(runtime.holds_ownership_of("served"));
    assert!(runtime.forget_ended_session("ended"));
    assert!(!runtime.holds_ownership_of("ended"));
    assert!(
        !runtime.forget_ended_session("ended"),
        "a second end drops nothing"
    );
}

#[test]
fn an_ended_pump_leaves_the_entries_of_a_newer_pump_alone() {
    // A reattach at a higher epoch replaced the pump: the old pump's end must not make the
    // runtime stop serving the session the new pump reads.
    let (_dir, runtime) = runtime_without_a_keeper();
    let (nudge, _woken) = std::sync::mpsc::sync_channel(1);
    let (closed, _peer) = std::os::unix::net::UnixStream::pair().expect("pair");
    runtime.wakes.lock().insert(
        "s-1".into(),
        PumpWake {
            nudge,
            _closed: closed,
        },
    );
    runtime.pump_epochs.lock().insert("s-1".into(), 12);
    runtime.install_status_for_test(server_status("s-1", 12));

    retire_ended_pump(
        &runtime.host,
        &runtime.statuses,
        &runtime.pump_epochs,
        &runtime.wakes,
        "s-1",
        11,
    );

    assert!(runtime.owns("s-1"));
    assert_eq!(runtime.pump_epochs.lock().get("s-1").copied(), Some(12));
    assert!(runtime.wakes.lock().contains_key("s-1"));
}

#[test]
fn an_input_write_presents_the_pumps_epoch_not_the_attach_that_started_it() {
    // The keeper fences the epoch on ATTACH and then refuses anything older, so the pump's
    // epoch is the only one a later write may present. Reading the status record instead is
    // what let a keystroke arrive at the keeper naming an epoch a successor had superseded:
    // the keeper refused it and the input vanished with the echo it would have produced.
    let (_dir, runtime) = runtime_without_a_keeper();
    runtime
        .statuses
        .lock()
        .insert("s-1".into(), server_status("s-1", 7));
    runtime.pump_epochs.lock().insert("s-1".into(), 11);
    assert!(matches!(runtime.current_epoch("s-1"), Ok(11)));

    // With the pump gone the status is all that is left, and the keeper decides whether it
    // still holds; refusing locally would be a guess.
    runtime.pump_epochs.lock().remove("s-1");
    assert!(matches!(runtime.current_epoch("s-1"), Ok(7)));
}

#[test]
fn a_verb_for_a_session_this_runtime_does_not_serve_is_refused_by_name() {
    let (_dir, runtime) = runtime_without_a_keeper();
    match runtime.write_input("s-missing", b"x") {
        Err(KeeperSessionError::NotKeeperOwned { session_id }) => {
            assert_eq!(session_id, "s-missing")
        }
        other => panic!("an unserved session must be refused, got {other:?}"),
    }
}

#[test]
fn a_write_the_keeper_only_partly_accepted_surfaces_as_an_error() {
    assert!(matches!(demand_full_write("s-1", 4, 4), Ok(())));
    let refused = demand_full_write("s-1", 4, 3).expect_err("a short write is not success");
    assert!(
        matches!(
            refused,
            KeeperSessionError::ShortWrite {
                accepted: 3,
                offered: 4,
                ..
            }
        ),
        "{refused:?}"
    );
    assert!(refused.to_string().contains("3 of 4"));
    // Retrying cannot put the missing byte back, so nothing may treat this as transient.
    assert!(!refused.is_transient());
}

struct KeeperAnswer(crate::daemon::crash_supervisor::KeeperStatus);

impl crate::daemon::crash_supervisor::KeeperPresence for KeeperAnswer {
    fn live_keeper(&self) -> crate::daemon::crash_supervisor::KeeperStatus {
        self.0.clone()
    }
}

fn live() -> KeeperAnswer {
    KeeperAnswer(crate::daemon::crash_supervisor::KeeperStatus::Live { pid: Some(7) })
}

fn absent() -> KeeperAnswer {
    KeeperAnswer(crate::daemon::crash_supervisor::KeeperStatus::Absent {
        detail: "no keeper".into(),
    })
}

#[test]
fn activation_is_refused_without_a_proven_keeper_and_never_flips_the_flag() {
    let (_dir, store) = temp_store();
    assert_eq!(
        activate_ownership(&store, &absent()).expect("absent keeper is not an error"),
        ActivationOutcome::NotProven
    );
    assert!(!store.load().expect("table").keeper_ownership_enabled);
    assert_eq!(
        store.load().expect("table").new_session_owner(),
        SessionOwner::Daemon
    );
}

#[test]
fn a_proven_keeper_routes_new_sessions_to_it_and_reports_its_pid() {
    let (_dir, store) = temp_store();
    assert_eq!(
        activate_ownership(&store, &live()).expect("activate"),
        ActivationOutcome::Activated {
            keeper_pid: Some(7)
        }
    );
    let table = store.load().expect("table");
    assert!(table.keeper_ownership_enabled);
    assert_eq!(table.new_session_owner(), SessionOwner::Keeper);
    assert_eq!(
        activate_ownership(&store, &live()).expect("idempotent"),
        ActivationOutcome::AlreadyActive
    );
}

#[test]
fn activation_never_rewrites_an_existing_sessions_owner() {
    let (_dir, store) = temp_store();
    store
        .record(OwnershipRecord {
            owner: SessionOwner::Daemon,
            ..keeper_record("direct-1")
        })
        .expect("record");
    activate_ownership(&store, &live()).expect("activate");
    assert_eq!(
        store.load().expect("table").owner_of("direct-1"),
        Some(SessionOwner::Daemon)
    );
}

#[test]
fn an_isolated_runtime_keeps_its_own_table_and_never_the_production_one() {
    let runtime = tempfile::tempdir().expect("runtime");
    let store = OwnershipStore::in_runtime_dir(runtime.path());
    assert_eq!(store.path(), runtime.path().join(OWNERSHIP_FILE_NAME));
    activate_ownership(&store, &live()).expect("activate");
    assert!(store.load().expect("table").keeper_ownership_enabled);
    assert!(store.path().starts_with(runtime.path()));
}

/// Every clock in these tests is a chosen `Instant`, advanced by arithmetic. Nothing sleeps, so
/// a cadence assertion cannot pass because the machine happened to be slow or fast.
fn at(base: Instant, secs: u64) -> Instant {
    base + Duration::from_secs(secs)
}

#[test]
fn discovery_after_a_disable_still_adopts_keeper_sessions_as_keeper_owned() {
    // The successor daemon after a disable: the flag is off, so new sessions are direct-owned,
    // and it has never seen this session. Discovery is the only thing that can make the session
    // reachable here, and it must record it as keeper-owned -- recording it as daemon-owned (or
    // dropping it) would make `KeeperRuntime::attach` refuse it and strand a live PTY.
    let (_dir, store) = temp_store();
    store.set_keeper_enabled(false).expect("flag off");
    let discovery = reconcile_startup(
        &store,
        vec![KeeperSessionView {
            session_id: "keeper-live".into(),
            pid: 99,
            epoch: 11,
            sequence_offset: 512,
            cols: 100,
            rows: 40,
            owner: "keeper".into(),
            generation: "1.2.3".into(),
        }],
    )
    .expect("reconcile");

    assert_eq!(discovery.keeper_session_count(), 1);
    assert!(discovery.vanished.is_empty());
    let table = store.load().expect("table");
    assert_eq!(
        table.owner_of("keeper-live"),
        Some(SessionOwner::Keeper),
        "discovery must not re-derive ownership from the new-session flag"
    );
    // The flag is untouched by discovery: routing stays disabled for new sessions.
    assert!(!table.keeper_ownership_enabled);
    assert_eq!(table.new_session_owner(), SessionOwner::Daemon);
    assert_eq!(
        table.sessions["keeper-live"].checkpoint_offset, 0,
        "discovery reports a head, not a checkpoint: claiming one over the whole log made the \
             first reattach resume at the head, where the keeper has nothing left to replay"
    );
}

#[test]
fn a_pump_resumes_at_the_keepers_checkpoint_not_a_head_written_by_an_adopter() {
    // The decision the fix turns on, in both directions, with no socket and no timing: when this
    // process holds no hub state for the session, the record's offset is not a resume cursor --
    // a predecessor that adopted the session from discovery may have written the keeper's head
    // there -- so the keeper is asked instead. With no keeper to ask, the answer must be the
    // retained floor (`0`), never the recorded head: replaying too much is recoverable, replaying
    // from a head the hub never saw is the run14b empty history.
    let (_dir, mut runtime) = runtime_without_a_keeper();
    let head = 720_249;
    assert_eq!(
        runtime.resume_offset("nogap", head),
        0,
        "a hub with nothing published for the session must not resume at a recorded head"
    );

    // A hub that already holds the session's bytes keeps the recorded offset: those bytes are
    // already in its scrollback, and replaying them would duplicate them.
    let published = Arc::new(parking_lot::Mutex::new(Some(4096u64)));
    let seen = Arc::clone(&published);
    runtime.set_hub_published(Arc::new(move |_: &str| *seen.lock()));
    assert_eq!(
        runtime.resume_offset("nogap", 4096),
        4096,
        "a hub that already holds the session's state resumes where that state ends"
    );
}

#[test]
fn an_adopted_session_reattaches_from_the_keeper_floor_not_its_head() {
    // Darwin run14b, case `no-gap-history-altscreen-downtime-input`: a successor daemon adopted
    // a session the harness had spawned through the keeper, whose log held 720249 bytes at
    // offset 0. Discovery reported that head, the record stored it as a checkpoint offset, and
    // the first reattach asked the keeper for the suffix *after* the head. The keeper had
    // nothing past it, so the pump registered an empty hub and every client attach during the
    // next 30s answered `historyBytes: 0` while all 720 KiB sat retained. The resume cursor an
    // adopted record must carry is therefore the keeper's retained floor, never its head.
    let (_dir, store) = temp_store();
    let head = 720_249;
    reconcile_startup(
        &store,
        vec![KeeperSessionView {
            session_id: "nogap".into(),
            pid: 6909,
            epoch: 1,
            sequence_offset: head,
            cols: 80,
            rows: 24,
            owner: "keeper".into(),
            generation: "1.2.3".into(),
        }],
    )
    .expect("reconcile");

    let table = store.load().expect("table");
    let resume_at = table.sessions["nogap"].checkpoint_offset;
    assert_eq!(
        resume_at, 0,
        "an adopted session has no checkpoint, so a reattach must resume at the keeper's \
             retained floor: resuming at {head} asks for bytes past the head and yields no history"
    );
}

#[test]
fn an_existing_record_keeps_its_checkpoint_offset_through_discovery() {
    // The complement of the case above: discovery must only supply a resume cursor for a record
    // it creates. A record that already names a committed checkpoint keeps it, or the successor
    // would replay from the floor and redeliver bytes the checkpoint already covers.
    let (_dir, store) = temp_store();
    store
        .record(OwnershipRecord {
            checkpoint_offset: 4096,
            ..keeper_record("checkpointed")
        })
        .expect("record");
    reconcile_startup(
        &store,
        vec![KeeperSessionView {
            session_id: "checkpointed".into(),
            pid: 4242,
            epoch: 8,
            sequence_offset: 9000,
            cols: 80,
            rows: 24,
            owner: "keeper".into(),
            generation: "1.0.0".into(),
        }],
    )
    .expect("reconcile");

    let table = store.load().expect("table");
    assert_eq!(
        table.sessions["checkpointed"].checkpoint_offset, 4096,
        "discovery refreshes a known record's live fields but must not overwrite the offset \
             its committed checkpoint covers"
    );
}

#[test]
fn the_retry_delay_grows_from_the_base_and_is_capped() {
    let cadence = CheckpointCadence::default();
    assert_eq!(checkpoint_retry_delay(0, cadence), Duration::ZERO);
    let first = checkpoint_retry_delay(1, cadence);
    let second = checkpoint_retry_delay(2, cadence);
    let third = checkpoint_retry_delay(3, cadence);
    assert!(
        first < second && second < third,
        "{first:?} {second:?} {third:?}"
    );
    // Capped, and the cap is reached no later than the point where the cadence goes quiet.
    assert_eq!(
        checkpoint_retry_delay(CHECKPOINT_FAILURES_BEFORE_QUIET, cadence),
        CHECKPOINT_RETRY_MAX
    );
    assert_eq!(
        checkpoint_retry_delay(CHECKPOINT_FAILURES_BEFORE_QUIET + 40, cadence),
        CHECKPOINT_RETRY_MAX
    );
    // A longer cadence never makes the retry faster than an eighth of that cadence.
    let slow = CheckpointCadence {
        max_bytes: 1,
        max_interval: Duration::from_secs(4800),
    };
    assert!(checkpoint_retry_delay(1, slow) >= Duration::from_secs(600));
}

#[test]
fn a_failed_install_backs_off_instead_of_retrying_on_the_next_frame() {
    let start = Instant::now();
    let cadence = CheckpointCadence::default();
    let mut clock = CheckpointClock::new(cadence, start);
    // A full chunk of output makes a checkpoint due immediately.
    assert!(clock.observe(cadence.max_bytes, start));
    clock.skipped(start, true);
    assert_eq!(clock.consecutive_failures(), 1);
    // The very next frame produces the same amount again, but the backoff holds it back.
    assert!(!clock.observe(cadence.max_bytes, start));
    // ... and it is released exactly when the backoff expires, not before.
    let delay = checkpoint_retry_delay(1, cadence);
    // Output accumulates across the wait, but the backoff alone decides: the accumulated bytes
    // cross the byte threshold long before the wait ends, so the release instant is the only
    // thing under test here.
    assert!(!clock.observe(cadence.max_bytes, start + delay - Duration::from_millis(1)));
    assert!(clock.observe(0, start + delay));
}

#[test]
fn a_refusal_that_cannot_improve_goes_quiet_without_climbing() {
    let start = Instant::now();
    let cadence = CheckpointCadence::default();
    let mut clock = CheckpointClock::new(cadence, start);
    clock.skipped(start, false);
    assert_eq!(
        clock.consecutive_failures(),
        CHECKPOINT_FAILURES_BEFORE_QUIET
    );
    // Similarly a commit clears both the counter and the backoff.
    let mut clock = CheckpointClock::new(cadence, start);
    clock.skipped(start, true);
    clock.committed(900, at(start, 1));
    assert_eq!(clock.consecutive_failures(), 0);
    assert_eq!(clock.committed_offset(), 900);
    assert!(clock.observe(cadence.max_bytes, at(start, 1)));
}

#[test]
fn a_postponed_checkpoint_resets_the_thresholds_without_advancing_the_offset() {
    let start = Instant::now();
    let cadence = CheckpointCadence::default();
    let mut clock = CheckpointClock::new(cadence, start);
    clock.committed(512, start);
    assert!(clock.observe(cadence.max_bytes, start));
    clock.postponed(start);
    assert_eq!(clock.committed_offset(), 512);
    assert!(!clock.observe(cadence.max_bytes - 1, start));
}

#[test]
fn the_idle_cadence_fires_on_the_interval_and_not_before_it() {
    let start = Instant::now();
    let cadence = CheckpointCadence::default();
    let mut clock = CheckpointClock::new(cadence, start);
    assert!(!clock.interval_elapsed(at(start, 59)));
    assert!(clock.interval_elapsed(at(start, 60)));
    // An idle skip restarts the interval, so a quiet session is not checkpointed every frame.
    clock.postponed(at(start, 60));
    assert!(!clock.interval_elapsed(at(start, 100)));
    assert!(clock.interval_elapsed(at(start, 120)));
}

#[test]
fn the_idle_cadence_observe_cannot_fire_before_the_wall_clock_half() {
    let start = Instant::now();
    let cadence = CheckpointCadence::default();
    let mut clock = CheckpointClock::new(cadence, start);
    // Bytes alone do not fire; the byte threshold is the *other* half of "whichever first".
    assert!(!clock.observe(cadence.max_bytes - 1, at(start, 1)));
    assert!(!clock.interval_elapsed(at(start, 59)));
    assert!(clock.interval_elapsed(at(start, 60)));
}

/// A direct reader sleeps exactly until the wall-clock half comes due, so the deadline must be
/// the first instant `interval_elapsed` holds, a retry backoff included.
#[test]
fn the_interval_deadline_is_the_first_instant_the_interval_has_elapsed() {
    let start = Instant::now();
    let cadence = CheckpointCadence::default();
    let mut clock = CheckpointClock::new(cadence, start);
    let due = clock
        .interval_deadline()
        .expect("a finite cadence comes due");
    assert_eq!(due, at(start, 60));
    assert!(!clock.interval_elapsed(due - Duration::from_millis(1)));
    assert!(clock.interval_elapsed(due));
    for _ in 0..CHECKPOINT_FAILURES_BEFORE_QUIET {
        clock.skipped(start, true);
    }
    let backoff_end = clock.interval_deadline().expect("a backoff ends");
    assert_eq!(
        backoff_end,
        start + checkpoint_retry_delay(CHECKPOINT_FAILURES_BEFORE_QUIET, cadence)
    );
    assert!(!clock.interval_elapsed(backoff_end - Duration::from_millis(1)));
    assert!(clock.interval_elapsed(backoff_end));
    let never = CheckpointClock::new(
        CheckpointCadence {
            max_interval: Duration::MAX,
            ..cadence
        },
        start,
    );
    assert_eq!(never.interval_deadline(), None);
}

#[test]
fn an_anchor_seeds_the_committed_offset_so_the_first_commit_is_not_stale() {
    let start = Instant::now();
    let (_dir, store) = temp_store();
    let ownership = KeeperOwnership::new(store, CheckpointCadence::default());
    assert_eq!(ownership.committed_offset("s1"), 0);
    ownership.checkpoint_anchor("s1", 4096, start);
    assert_eq!(ownership.committed_offset("s1"), 4096);
    // An anchor below what is already committed never walks the offset backwards.
    ownership.checkpoint_committed("s1", 8192, start);
    ownership.checkpoint_anchor("s1", 4096, start);
    assert_eq!(ownership.committed_offset("s1"), 8192);
    // A zero anchor is not a seed: it would claim a commit that does not exist.
    ownership.checkpoint_anchor("s2", 0, start);
    assert_eq!(ownership.committed_offset("s2"), 0);
}

#[test]
fn stale_checkpoint_advances_to_the_authoritative_committed_offset() {
    let (_dir, store) = temp_store();
    let ownership = KeeperOwnership::new(store, CheckpointCadence::default());
    let now = Instant::now();
    let refusal = |offset| {
        Err(KeeperSessionError::Keeper(KeeperClientError::Refused {
            code: "STALE_CHECKPOINT".into(),
            message: String::new(),
            offset,
        }))
    };
    finish_checkpoint(&ownership, "s", 100, now, refusal(Some(120)));
    assert_eq!(ownership.committed_offset("s"), 120);
    finish_checkpoint(&ownership, "s", 130, now, refusal(Some(120)));
    assert_eq!(
        ownership.committed_offset("s"),
        120,
        "a behind refusal is not a commit"
    );
    finish_checkpoint(&ownership, "s", 140, now, refusal(None));
    assert_eq!(
        ownership.committed_offset("s"),
        120,
        "a missing wire offset is not proof"
    );
}

#[test]
fn a_checkpoint_id_is_derived_from_the_epoch_and_offset() {
    assert_eq!(checkpoint_id_for(0x1f, 0x2000), "cp-1f-2000");
    // The same state under the same epoch names the same upload, so a retry releases the
    // superseded attempt instead of charging a second buffer.
    assert_eq!(checkpoint_id_for(7, 512), checkpoint_id_for(7, 512));
    assert_ne!(checkpoint_id_for(7, 512), checkpoint_id_for(8, 512));
    assert_ne!(checkpoint_id_for(7, 512), checkpoint_id_for(7, 513));
}

#[test]
fn only_the_unknown_session_code_ends_a_pump_without_retrying() {
    use crate::daemon::keeper_client::KeeperClientError;
    let refused = |code: &str| {
        KeeperSessionError::Keeper(KeeperClientError::Refused {
            code: code.to_string(),
            message: String::new(),
            offset: None,
        })
    };
    // A vanished session will not come back, so its pump ends on the code rather than spending
    // the retry budget on a registry that no longer holds it.
    assert!(keeper_reports_session_gone(&refused(
        KEEPER_CODE_UNKNOWN_SESSION
    )));
    // Everything else keeps the socket-shadowing behaviour: a busy keeper, an exhausted budget
    // and a dropped connection are all worth another poll, and a fenced epoch is neither gone
    // nor retryable -- it just ends the pump through the non-transient arm.
    assert!(!keeper_reports_session_gone(&refused(
        "MEMORY_BUDGET_EXHAUSTED"
    )));
    assert!(!keeper_reports_session_gone(&refused("EPOCH_MISMATCH")));
    assert!(!keeper_reports_session_gone(&KeeperSessionError::Keeper(
        KeeperClientError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "UNKNOWN_SESSION in the text, which is not the code",
        ))
    )));
}

#[test]
fn transience_is_decided_by_wire_code_and_never_by_message() {
    use crate::daemon::keeper_client::KeeperClientError;
    let io = KeeperSessionError::Keeper(KeeperClientError::Io(std::io::Error::new(
        std::io::ErrorKind::ConnectionRefused,
        "message that mentions EPOCH_MISMATCH to bait a message-sniffing classifier",
    )));
    assert!(io.is_transient(), "a dropped connection may come back");
    assert!(!KeeperSessionError::Keeper(KeeperClientError::Protocol(
        "STALE_CHECKPOINT in the text".to_string()
    ))
    .is_transient());
    assert!(!KeeperSessionError::Incompatible("io error".to_string()).is_transient());
    assert!(!KeeperSessionError::NotKeeperOwned {
        session_id: "s".to_string()
    }
    .is_transient());
    // A refusal is transient by default -- the keeper was busy, or a budget is exhausted -- but
    // the two codes that describe a permanently fenced condition are not, and are recognised by
    // their wire code alone.
    let refused = |code: &str| {
        KeeperSessionError::Keeper(KeeperClientError::Refused {
            code: code.to_string(),
            message: "text is irrelevant to the classification".to_string(),
            offset: None,
        })
    };
    assert!(refused("CHECKPOINT_BUDGET_EXHAUSTED").is_transient());
    assert!(!refused("EPOCH_MISMATCH").is_transient());
    assert!(!refused("STALE_CHECKPOINT").is_transient());
    // A message that *says* EPOCH_MISMATCH under a different code is still transient: only the
    // code decides.
    assert!(KeeperSessionError::Keeper(KeeperClientError::Refused {
        code: "BUSY".to_string(),
        message: "EPOCH_MISMATCH".to_string(),
        offset: None,
    })
    .is_transient());
}

#[test]
fn a_suppressed_activation_reports_the_keeper_sessions_it_still_serves() {
    let suppressed = ActivationOutcome::Suppressed { keeper_sessions: 3 };
    assert!(
        !suppressed.is_active(),
        "a disable must not report durability for new sessions"
    );
    assert_eq!(
        suppressed,
        ActivationOutcome::Suppressed { keeper_sessions: 3 }
    );
    assert!(ActivationOutcome::AlreadyActive.is_active());
}

#[test]
fn a_close_only_clears_the_runtime_when_the_child_is_provably_gone() {
    // Success and UNKNOWN_SESSION are the only two answers that prove the child is gone.
    assert!(close_clears_runtime(&Ok(())));
    assert!(close_clears_runtime(&Err(KeeperSessionError::Keeper(
        KeeperClientError::Refused {
            code: KEEPER_CODE_UNKNOWN_SESSION.to_string(),
            message: "gone".to_string(),
            offset: None,
        }
    ))));
    // Every other failure leaves a live child with no addressable owner if the entries were
    // dropped: a retried close would fall through to the direct PTY path where it does not
    // exist. The entries must survive.
    assert!(!close_clears_runtime(&Err(KeeperSessionError::Keeper(
        KeeperClientError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "pool wait expired",
        ))
    ))));
    assert!(!close_clears_runtime(&Err(
        KeeperSessionError::Incompatible("no generation".to_string())
    )));
    assert!(!close_clears_runtime(&Err(KeeperSessionError::Keeper(
        KeeperClientError::Refused {
            code: "EPOCH_MISMATCH".to_string(),
            message: "fenced".to_string(),
            offset: None,
        }
    ))));
}

#[test]
fn the_sink_keeps_the_seam_in_band_and_each_chunk_with_its_log_offset() {
    // The seam must sit between the bytes it separates, and every chunk carries the absolute
    // log offset its first byte has, which is what the hub records for a checkpoint.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<KeeperOutput>(4);
    let sink = PumpSink(tx);
    assert!(sink.try_bytes(40, vec![7]));
    assert!(sink.try_gap());
    assert!(sink.try_bytes(90, vec![9]));
    drop(sink);
    assert_eq!(
        rx.try_recv().expect("first bytes"),
        KeeperOutput::Bytes {
            offset: 40,
            data: vec![7]
        }
    );
    assert_eq!(
        rx.try_recv().expect("the seam, in order"),
        KeeperOutput::Gap
    );
    assert_eq!(
        rx.try_recv().expect("post-gap bytes"),
        KeeperOutput::Bytes {
            offset: 90,
            data: vec![9]
        }
    );
}

#[test]
fn a_typed_sink_reports_a_dropped_receiver_instead_of_panicking() {
    // The pump treats `false` as "this session's reader is gone, end the pump". A closed channel
    // must produce that answer for both item kinds.
    let (typed_tx, typed_rx) = tokio::sync::mpsc::channel::<KeeperOutput>(1);
    let typed_sink = PumpSink(typed_tx);
    drop(typed_rx);
    assert!(!typed_sink.try_gap());
    assert!(!typed_sink.try_bytes(0, vec![1]));
}

#[test]
fn a_checkpoint_the_keeper_advertises_but_cannot_deliver_is_an_error_not_an_absent_one() {
    // `fetch_checkpoint` used to end in `.ok()`, which turned every fetch failure into "no
    // checkpoint": the attach then succeeded with no gap, the pump queued only the
    // post-checkpoint suffix, and it committed that incomplete state over the good one. The
    // decision the fix relies on is `Some(id)` -> a fetch that must succeed, `None` -> nothing
    // to fetch.
    let mut reply = crate::daemon::keeper_client::AttachReply {
        session_id: "s-1".to_string(),
        epoch: 3,
        sequence_offset: 4096,
        checkpoint_id: None,
        checkpoint_sequence_offset: 0,
        checkpoint_stored_bytes: 0,
        data_base64: String::new(),
        gap: None,
        data_chunked: false,
        live_output: false,
    };
    assert_eq!(
        checkpoint_to_fetch(&reply),
        None,
        "no checkpoint, nothing to fetch"
    );
    reply.checkpoint_id = Some("cp-1".to_string());
    reply.checkpoint_sequence_offset = 8192;
    assert_eq!(
        checkpoint_to_fetch(&reply),
        Some(("cp-1", 8192)),
        "an advertised checkpoint names both the id and the offset the fetch must present"
    );
    // And the failure type the fetch returns is a keeper error, which `is_transient` already
    // classifies: a dropped socket is retried by the next startup pass, a protocol mismatch is
    // not silently retried forever.
    let io = KeeperSessionError::Keeper(KeeperClientError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "checkpoint fetch timed out",
    )));
    assert!(io.is_transient());
}

#[test]
fn an_ownership_transaction_serializes_concurrent_writers_into_one_table() {
    // F-R2-01: the load -> modify -> save sequence is process-wide serialized, so concurrent
    // recorders cannot drop each other's entries. Each thread records its own session; every id
    // must survive.
    let (_dir, store) = temp_store();
    let store = Arc::new(store);
    let mut handles = Vec::new();
    for index in 0..8u32 {
        let store = Arc::clone(&store);
        handles.push(std::thread::spawn(move || {
            store
                .record(OwnershipRecord {
                    owner: SessionOwner::Keeper,
                    ..keeper_record(&format!("concurrent-{index}"))
                })
                .expect("record");
        }));
    }
    for handle in handles {
        handle.join().expect("thread");
    }
    let table = store.load().expect("table");
    for index in 0..8u32 {
        assert_eq!(
            table.owner_of(&format!("concurrent-{index}")),
            Some(SessionOwner::Keeper),
            "a concurrent save must not drop a record it never read"
        );
    }
}

#[test]
fn every_save_uses_a_unique_create_new_staging_file() {
    // F-R2-01: pid plus a counter, opened with `create_new`, so two saves in the same millisecond
    // cannot collide on one staging inode.
    let (dir, store) = temp_store();
    for _ in 0..16 {
        store
            .record(OwnershipRecord {
                owner: SessionOwner::Keeper,
                ..keeper_record("staging-1")
            })
            .expect("save");
    }
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .expect("dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("tmp-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "a successful save leaves no staging file behind: {leftovers:?}"
    );
    assert!(store.load().is_ok(), "the published table is readable");
}

#[test]
fn ownership_store_cache_hits_and_detects_external_edits_corruption_and_deletion() {
    let (dir, store) = temp_store();
    let path = dir.path().join(OWNERSHIP_FILE_NAME);
    for i in 0..50 {
        let id = format!("cached-sess-{i:02}");
        store
            .record(OwnershipRecord {
                owner: SessionOwner::Keeper,
                vault_principal: Some(format!("principal-{i:02}")),
                ..keeper_record(&id)
            })
            .expect("record");
    }
    store
        .enqueue_vault_revocation("pending-principal-1")
        .expect("enqueue");

    // Repeated reads hit the hydrated in-memory cache and return exact values.
    for _ in 0..10 {
        assert_eq!(
            store.vault_principal("cached-sess-25").as_deref(),
            Some("principal-25")
        );
        assert_eq!(
            store.pending_vault_revocations(),
            vec!["pending-principal-1".to_string()]
        );
        assert!(matches!(
            store.refuse_rollback_if_keeper_sessions(),
            Err(OwnershipRefusal::RollbackWithKeeperSessions { count: 50 })
        ));
    }

    // External writer (simulating another process) updates the file -> cache detects new stamp.
    let external = OwnershipStore::at(&path);
    external
        .record_vault_principal("cached-sess-25", "principal-updated-ext")
        .expect("external update");
    assert_eq!(
        store.vault_principal("cached-sess-25").as_deref(),
        Some("principal-updated-ext")
    );

    // External corruption -> cache invalidates and surfaces OwnershipError::Corrupt.
    std::fs::write(&path, b"{corrupt-json").expect("corrupt write");
    assert!(matches!(store.load(), Err(OwnershipError::Corrupt(_))));

    // External deletion -> cache invalidates and returns empty default table.
    std::fs::remove_file(&path).expect("remove");
    let empty = store.load().expect("empty default");
    assert!(empty.sessions.is_empty());
    assert!(store.refuse_rollback_if_keeper_sessions().is_ok());
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_ownership_store_cached_reads() {
    let (_dir, store) = temp_store();
    let mut table = OwnershipTable::default();
    for i in 0..200 {
        let id = format!("bench-own-{i:03}");
        table.record(OwnershipRecord {
            owner: SessionOwner::Keeper,
            vault_principal: Some(format!("principal-{i:03}")),
            ..keeper_record(&id)
        });
    }
    store.save(&table).expect("save");

    let iters = 2_000u32;
    let t0 = Instant::now();
    for _ in 0..iters {
        let p = store.vault_principal("bench-own-100");
        assert_eq!(p.as_deref(), Some("principal-100"));
    }
    let vp_ns = t0.elapsed().as_nanos() as f64 / iters as f64;

    let t1 = Instant::now();
    for _ in 0..iters {
        let loaded = store.load().expect("load");
        assert_eq!(loaded.sessions.len(), 200);
    }
    let load_us = t1.elapsed().as_micros() as f64 / iters as f64;

    println!(
        "10WH_BENCH ownership_store_cache sessions=200 vault_principal_ns={vp_ns:.1} load_us={load_us:.2}"
    );
}
