use super::*;

/// run-int1 Q08b: a predecessor that committed (here with nothing retained) stops accepting
/// for good, and its accept loops are told to close their listener copies instead of parking
/// on a gate that never reopens with the socket still connectable.
#[tokio::test]
async fn committed_handover_ends_every_gated_accept_loop() {
    let (_root, manager, terminals, _legacy) = committing_fixture();
    let parked = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { manager.gated_accept(std::future::pending::<()>).await })
    };
    tokio::task::yield_now().await;
    assert!(!parked.is_finished(), "an open gate keeps accepting");
    let commit = Arc::clone(&manager);
    tokio::task::spawn_blocking(move || commit.commit_handover_v5(&terminals))
        .await
        .unwrap()
        .unwrap();
    let ended = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
        .await
        .expect("the accept loop must end once the listeners are handed over")
        .unwrap();
    assert_eq!(ended, None);
    assert_eq!(manager.gated_accept(std::future::pending::<()>).await, None);
}

/// D-1: a request that only waits for the supervisor's reply ends when the commit closes the
/// gate, before the drain, so the commit does not wait it out (it waited 5 s and aborted
/// HANDOVER_BUSY).
#[test]
fn the_commit_gate_ends_reply_waits_before_the_drain() {
    let (_root, manager, terminals, _legacy) = committing_fixture();
    let (gate_tx, gate) = std::sync::mpsc::channel::<bool>();
    manager.on_accept_gate(move |closed| {
        let _ = gate_tx.send(closed);
    });
    // The reply wait: admitted before the commit, it ends only when it is told the gate closed.
    let guard = manager
        .retain_request(terminals.clone())
        .expect("admitted before commit");
    let waiting = std::thread::spawn(move || {
        let closed = gate.recv().expect("the gate is reported");
        drop(guard);
        (closed, gate)
    });
    let commit = {
        let manager = manager.clone();
        let terminals = terminals.clone();
        std::thread::spawn(move || manager.commit_handover_v5(&terminals))
    };
    commit
        .join()
        .unwrap()
        .expect("the commit does not wait for a reply wait");
    let (closed, _gate) = waiting.join().unwrap();
    assert!(closed, "the waits were told the gate closed");
}

/// A refused commit says what it waited for, so a daemon that cannot be updated tells why.
#[test]
fn a_refused_commit_names_the_requests_it_waited_for() {
    let (_root, manager, terminals, _legacy) = committing_fixture();
    let _first = manager.retain_request_for("GET /slow", terminals.clone());
    let _second = manager.retain_request_for("GET /slow", terminals.clone());
    drop(manager.retain_request_for("GET /done", terminals.clone()));
    let refusal = manager.commit_handover_v5(&terminals).unwrap_err();
    assert!(refusal.starts_with("HANDOVER_BUSY"), "{refusal}");
    assert!(refusal.ends_with(": GET /slow (2)"), "{refusal}");
}

fn committing_fixture() -> (
    tempfile::TempDir,
    Arc<HandoverManager>,
    Arc<TerminalService>,
    PathBuf,
) {
    let root = tempfile::tempdir().unwrap();
    let manager = Arc::new(HandoverManager::new(root.path().join("daemon.sock")));
    let legacy = root.path().join("legacy.sock");
    manager.force_prepared_for_test(legacy.clone());
    manager.set_retirement_action(|| {});
    (root, manager, Arc::new(TerminalService::default()), legacy)
}

/// A request admitted just before the commit and parked inside its handler keeps the
/// decision unwritten until it finishes; new requests are refused HANDOVER_BUSY meanwhile.
#[test]
fn commit_waits_for_a_barrier_parked_request_before_writing_the_decision() {
    let (_root, manager, terminals, legacy) = committing_fixture();
    let transaction = legacy.with_extension("transaction");
    let parked = Arc::new(std::sync::Barrier::new(2));
    let request = {
        let guard = manager
            .retain_request(terminals.clone())
            .expect("admitted before commit");
        let parked = parked.clone();
        std::thread::spawn(move || {
            parked.wait(); // handler is running
            parked.wait(); // released by the test
            drop(guard);
        })
    };
    parked.wait();
    let (committing_tx, committing) = std::sync::mpsc::channel();
    manager.notify_when_committing(committing_tx);
    let commit = {
        let manager = manager.clone();
        let terminals = terminals.clone();
        std::thread::spawn(move || manager.commit_handover_v5(&terminals))
    };
    committing.recv().expect("gate closed");
    assert_eq!(manager.status(), HandoverStatus::Committing);
    assert!(
        !manager.accept_gate_open(),
        "public accepts must stop while committing"
    );
    assert!(
        !transaction.exists(),
        "decision written while a request was parked"
    );
    let refusal = manager
        .retain_request(terminals.clone())
        .err()
        .expect("new request refused");
    assert!(is_spawn_gate_busy(&refusal), "{refusal}");
    assert!(manager.retain_spawn_owner().is_err());

    parked.wait();
    request.join().unwrap();
    commit
        .join()
        .unwrap()
        .expect("commit after the parked request finished");
    assert!(
        transaction.exists(),
        "decision missing after the parked request finished"
    );
    assert_eq!(manager.status(), HandoverStatus::Retired);
    assert!(!manager.accept_gate_open());
}

#[test]
fn decision_write_failure_reopens_the_gate_and_keeps_serving() {
    let (_root, manager, terminals, legacy) = committing_fixture();
    manager.inject_commit_fault(Some(CommitFault::DecisionWrite));
    let error = manager.commit_handover_v5(&terminals).unwrap_err();
    assert!(error.contains("decision write failed"), "{error}");
    assert_eq!(manager.status(), HandoverStatus::Prepared);
    assert!(
        manager.accept_gate_open(),
        "accepts must resume after a failed commit"
    );
    assert!(!legacy.with_extension("transaction").exists());
    // The predecessor serves new requests again and the candidate can still abort cleanly.
    drop(
        manager
            .retain_request(terminals.clone())
            .expect("serves new requests"),
    );
    manager.abort_handover().expect("candidate abort accepted");
    assert_eq!(manager.status(), HandoverStatus::Active);
    assert_eq!(
        HandoverManager::recorded_decision(&legacy).unwrap(),
        Some(super::super::handover_transaction::HandoverState::Active),
        "the only durable decision is the abort, never Retired"
    );
}

/// Lease client double: hands over `fence` and records freezes and thaws.
struct LeaseDouble {
    fence: Option<u64>,
    frozen: AtomicBool,
    thawed: AtomicBool,
}

impl SupervisorLeaseHandover for LeaseDouble {
    fn freeze_for_handover(
        &self,
    ) -> Option<super::super::handover_transaction::SupervisorLeaseTransfer> {
        self.frozen.store(true, Ordering::SeqCst);
        self.fence.map(
            |fence| super::super::handover_transaction::SupervisorLeaseTransfer {
                machine_id: "rec-a".into(),
                fence,
                deadline_unix_ms: 1_800_000_105_000,
                supervisor_id: "default".into(),
            },
        )
    }

    fn thaw_after_failed_handover(&self) {
        self.thawed.store(true, Ordering::SeqCst);
    }
}

fn lease_double(fence: Option<u64>) -> Arc<LeaseDouble> {
    Arc::new(LeaseDouble {
        fence,
        frozen: AtomicBool::new(false),
        thawed: AtomicBool::new(false),
    })
}

/// Plan todo 9: the commit decision freezes the lease client and carries its lease to the
/// successor, which reads it back from the same record.
#[test]
fn the_commit_decision_hands_the_supervisor_lease_to_the_successor() {
    let (_root, manager, terminals, legacy) = committing_fixture();
    let lease = lease_double(Some(7));
    manager.set_supervisor_lease(Some(lease.clone()));
    manager.commit_handover_v5(&terminals).expect("commit");
    assert!(
        lease.frozen.load(Ordering::SeqCst),
        "the predecessor stops renewing at commit"
    );
    assert!(!lease.thawed.load(Ordering::SeqCst));
    let handed = HandoverManager::recorded_supervisor_lease(&legacy).expect("lease in the record");
    assert_eq!((handed.machine_id.as_str(), handed.fence), ("rec-a", 7));

    let successor = HandoverManager::new(legacy.with_file_name("successor.sock"));
    successor.adopt_recorded_supervisor_lease(&legacy);
    assert_eq!(successor.take_handed_supervisor_lease(), Some(handed));
    assert_eq!(successor.take_handed_supervisor_lease(), None, "taken once");
}

/// The conversations travel in the commit record only, and neither a record without them nor
/// an entry this build cannot read changes the decision.
#[test]
fn the_commit_decision_hands_the_learned_conversations_to_the_successor() {
    use super::super::handover_transaction::HandoverState;
    use crate::daemon::agent_state::{AgentState, AgentStateHub};
    use crate::daemon::protocol::{
        AgentProviderSession, AgentProviderSessionKey, AgentStateOrigin,
    };

    let states = Arc::new(AgentStateHub::default());
    states.publish_canonical(AgentState {
        session_id: "s1".into(),
        state: "idle".into(),
        agent: Some("claude".into()),
        provider_session: Some(AgentProviderSession {
            key: AgentProviderSessionKey::SessionId,
            id: "switched".into(),
            transcript_path: None,
            launcher: None,
        }),
        detail: None,
        origin: AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });
    let learned = states.learned_conversations();
    assert_eq!(learned.len(), 1);

    let recorded = HandoverManager::recorded_agent_conversations;
    let (_root, manager, _terminals, legacy) = committing_fixture();
    manager.set_agent_states(Arc::clone(&states));
    manager.abort_handover().expect("abort");
    assert!(recorded(&legacy).is_empty());

    let (_root, manager, terminals, legacy) = committing_fixture();
    manager.set_agent_states(states);
    manager.commit_handover_v5(&terminals).expect("commit");
    assert_eq!(recorded(&legacy), learned);

    let record = legacy.with_extension("transaction");
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    let entries = json["agentConversations"].as_array_mut().unwrap();
    entries.push(serde_json::json!({"sessionId": "s2", "providerSession": "unknown"}));
    std::fs::write(&record, json.to_string()).unwrap();
    assert_eq!(recorded(&legacy), learned);
    json.as_object_mut().unwrap().remove("agentConversations");
    std::fs::write(&record, json.to_string()).unwrap();
    assert!(recorded(&legacy).is_empty());
    assert_eq!(
        HandoverManager::recorded_decision(&legacy).unwrap(),
        Some(HandoverState::Retired)
    );
}

#[test]
fn a_failed_decision_write_resumes_renewing_and_an_abort_hands_nothing_over() {
    let (_root, manager, terminals, legacy) = committing_fixture();
    let lease = lease_double(Some(7));
    manager.set_supervisor_lease(Some(lease.clone()));
    // The decision cannot be written: its pending file is already taken.
    std::fs::write(legacy.with_extension("transaction.pending"), b"").unwrap();
    manager.commit_handover_v5(&terminals).unwrap_err();
    assert!(lease.frozen.load(Ordering::SeqCst));
    assert!(
        lease.thawed.load(Ordering::SeqCst),
        "no decision on disk: the predecessor keeps the lease"
    );

    std::fs::remove_file(legacy.with_extension("transaction.pending")).unwrap();
    manager.abort_handover().expect("abort");
    assert_eq!(
        HandoverManager::recorded_supervisor_lease(&legacy),
        None,
        "an abort record carries no lease"
    );
}

/// A decision write that fails after taking its pending file removes it again, so the next
/// decision for the same handover can still be written.
#[cfg(unix)]
#[test]
fn a_failed_decision_write_leaves_no_pending_file_behind() {
    let (_root, manager, terminals, legacy) = committing_fixture();
    // A directory at the decision path makes the rename fail after the pending file exists.
    std::fs::create_dir(legacy.with_extension("transaction")).unwrap();
    manager.commit_handover_v5(&terminals).unwrap_err();
    assert!(
        !legacy.with_extension("transaction.pending").exists(),
        "the pending file must not survive"
    );
    assert_eq!(manager.status(), HandoverStatus::Prepared);

    std::fs::remove_dir(legacy.with_extension("transaction")).unwrap();
    manager
        .abort_handover()
        .expect("a later decision is still writable");
}

/// Only a prepared handover commits: an Active daemon has no legacy socket and no decision
/// record, so a commit there would retire the only owner of every session.
#[test]
fn an_unprepared_daemon_refuses_to_commit() {
    let root = tempfile::tempdir().unwrap();
    let manager = Arc::new(HandoverManager::new(root.path().join("daemon.sock")));
    manager.set_retirement_action(|| panic!("an unprepared daemon must not retire"));
    let error = manager
        .commit_handover_v5(&Arc::new(TerminalService::default()))
        .unwrap_err();
    assert!(error.contains("Active"), "{error}");
    assert_eq!(manager.status(), HandoverStatus::Active);
    assert!(manager.accept_gate_open());
}

/// A committed predecessor exits only once the handler answering the commit is done with it.
#[tokio::test]
async fn a_committed_predecessor_retires_after_the_commit_reply() {
    let (_root, manager, terminals, _legacy) = committing_fixture();
    let (retired_tx, mut retired) = tokio::sync::watch::channel(false);
    manager.set_retirement_action(move || {
        retired_tx.send_replace(true);
    });
    let reply = manager.expect_commit_reply();
    let commit = Arc::clone(&manager);
    tokio::task::spawn_blocking(move || commit.commit_handover_v5(&terminals))
        .await
        .unwrap()
        .unwrap();
    // Held well past the old fixed 100 ms delay: no retirement while the reply is pending.
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            retired.wait_for(|done| *done)
        )
        .await
        .is_err(),
        "retired before the commit reply was written"
    );
    reply.send(()).unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        retired.wait_for(|done| *done),
    )
    .await
    .expect("retires once the reply is written")
    .unwrap();
}

/// An abort decision never freezes the lease client: the predecessor keeps the hub and
/// keeps renewing, and nothing needs thawing.
#[test]
fn an_abort_decision_leaves_the_lease_client_renewing() {
    let (_root, manager, _terminals, legacy) = committing_fixture();
    let lease = lease_double(Some(7));
    manager.set_supervisor_lease(Some(lease.clone()));
    manager.abort_handover().expect("abort");
    assert_eq!(manager.status(), HandoverStatus::Active);
    assert_eq!(
        HandoverManager::recorded_decision(&legacy).unwrap(),
        Some(super::super::handover_transaction::HandoverState::Active)
    );
    assert!(
        !lease.frozen.load(Ordering::SeqCst),
        "an abort must not stop renewing"
    );
    assert!(!lease.thawed.load(Ordering::SeqCst));
}

/// Only a committed (Retired) record hands a lease over, even when an abort record was
/// written carrying one.
#[test]
fn only_a_retired_record_hands_over_its_supervisor_lease() {
    use super::super::handover_transaction::{
        HandoverState, HandoverTransaction, SupervisorLeaseTransfer,
    };
    let root = tempfile::tempdir().unwrap();
    let legacy = root.path().join("legacy.sock");
    let identity = legacy.to_string_lossy().into_owned();
    let lease = SupervisorLeaseTransfer {
        machine_id: "rec-a".into(),
        fence: 7,
        deadline_unix_ms: 1_800_000_105_000,
        supervisor_id: "default".into(),
    };
    let write = |state: HandoverState, rollback_reason: Option<&str>| {
        let mut record =
            HandoverTransaction::new_simple(&identity, &identity, 1, 0, 0, 0, &identity);
        record.state = state;
        record.rollback_reason = rollback_reason.map(str::to_owned);
        record.supervisor_lease = Some(lease.clone());
        std::fs::write(
            legacy.with_extension("transaction"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    };

    write(HandoverState::Active, Some("predecessor abort decision"));
    assert_eq!(
        HandoverManager::recorded_decision(&legacy).unwrap(),
        Some(HandoverState::Active)
    );
    assert_eq!(
        HandoverManager::recorded_supervisor_lease(&legacy),
        None,
        "an abort hands nothing over"
    );
    let successor = HandoverManager::new(root.path().join("successor.sock"));
    successor.adopt_recorded_supervisor_lease(&legacy);
    assert_eq!(successor.take_handed_supervisor_lease(), None);

    write(HandoverState::Retired, None);
    assert_eq!(
        HandoverManager::recorded_supervisor_lease(&legacy),
        Some(lease)
    );
}

/// A failed decision write thaws the frozen lease client only when no record reached the
/// disk; an unreadable or readable record keeps it frozen.
#[test]
fn only_a_missing_record_after_a_failed_decision_write_resumes_renewing() {
    use super::super::handover_transaction::HandoverState;
    assert!(HandoverManager::decision_missing(&Ok(None)));
    assert!(
        !HandoverManager::decision_missing(&Err("unreadable record".into())),
        "it may be the commit"
    );
    assert!(
        !HandoverManager::decision_missing(&Ok(Some(HandoverState::Retired))),
        "the commit landed"
    );
    assert!(!HandoverManager::decision_missing(&Ok(Some(
        HandoverState::Active
    ))));
}

fn control_fixture() -> (Arc<HandoverManager>, Arc<TerminalService>) {
    let root = tempfile::tempdir().unwrap();
    let manager = Arc::new(HandoverManager::new(root.path().join("control.sock")));
    (manager, Arc::new(TerminalService::default()))
}

#[test]
fn control_shutdown_with_wrong_count_restores_active() {
    use crate::daemon::control::ShutdownDecision;
    let (manager, terminals) = control_fixture();
    let decision = manager.control_shutdown(&terminals, 1);
    assert_eq!(
        decision,
        ShutdownDecision::CountChanged {
            restore: crate::daemon::control::OwnerStatus::Active,
            live: 0
        }
    );
    assert_eq!(manager.status(), HandoverStatus::Active);
    assert!(!manager.retiring_signalled());
    assert!(manager.retain_spawn_owner().is_ok());
}

#[test]
fn control_shutdown_while_a_spawn_is_parked_answers_spawn_in_flight() {
    use crate::daemon::control::{ShutdownDecision, CODE_SPAWN_IN_FLIGHT};
    let (manager, terminals) = control_fixture();
    let parked = std::sync::Arc::new(std::sync::Barrier::new(2));
    let spawn = {
        let manager = manager.clone();
        let parked = parked.clone();
        std::thread::spawn(move || {
            let guard = manager.retain_spawn_owner().unwrap();
            parked.wait();
            parked.wait();
            drop(guard);
        })
    };
    parked.wait();
    assert_eq!(
        manager.control_shutdown(&terminals, 0),
        ShutdownDecision::Refuse(CODE_SPAWN_IN_FLIGHT)
    );
    assert_eq!(manager.status(), HandoverStatus::Active);
    parked.wait();
    spawn.join().unwrap();
}

#[test]
fn control_shutdown_first_makes_the_next_spawn_daemon_retiring() {
    use crate::daemon::control::{ShutdownDecision, CODE_DAEMON_RETIRING};
    let (manager, terminals) = control_fixture();
    assert_eq!(
        manager.control_shutdown(&terminals, 0),
        ShutdownDecision::Proceed { live: 0 }
    );
    assert_eq!(manager.status(), HandoverStatus::Retiring);
    let refusal = manager.retain_spawn_owner().err().expect("spawn refused");
    assert!(refusal.starts_with(CODE_DAEMON_RETIRING), "{refusal}");
}

#[test]
fn control_shutdown_stale_count_on_retiring_daemon_stays_retiring() {
    use crate::daemon::control::ShutdownDecision;
    let (manager, terminals) = control_fixture();
    manager.control_retire_when_idle(&terminals);
    assert!(matches!(
        manager.control_shutdown(&terminals, 5),
        ShutdownDecision::CountChanged { .. }
    ));
    assert_eq!(manager.status(), HandoverStatus::Retiring);
}

#[test]
fn control_retire_and_shutdown_on_draining_daemon_change_nothing() {
    use crate::daemon::control::{ShutdownDecision, CODE_NOT_ACTIVE_OWNER};
    let (manager, terminals) = control_fixture();
    *manager.status.write() = HandoverStatus::Draining;
    assert_eq!(manager.control_retire_when_idle(&terminals), 0);
    assert_eq!(manager.status(), HandoverStatus::Draining);
    assert_eq!(
        manager.control_shutdown(&terminals, 0),
        ShutdownDecision::Refuse(CODE_NOT_ACTIVE_OWNER)
    );
    assert_eq!(manager.status(), HandoverStatus::Draining);
}

#[tokio::test]
async fn control_retire_when_idle_waits_for_a_parked_spawn() {
    use crate::daemon::control::CODE_DAEMON_RETIRING;
    let (manager, terminals) = control_fixture();
    let parked = std::sync::Arc::new(std::sync::Barrier::new(2));
    let spawn = {
        let manager = manager.clone();
        let parked = parked.clone();
        std::thread::spawn(move || {
            let guard = manager.retain_spawn_owner().unwrap();
            parked.wait();
            parked.wait();
            drop(guard);
        })
    };
    parked.wait();
    assert_eq!(manager.control_retire_when_idle(&terminals), 0);
    assert_eq!(manager.status(), HandoverStatus::Retiring);
    manager.check_retirement_if_empty(&terminals);
    assert!(
        !manager.retiring_signalled(),
        "no exit while a spawn is parked"
    );
    let refusal = manager
        .retain_spawn_owner()
        .err()
        .expect("second spawn refused");
    assert!(refusal.starts_with(CODE_DAEMON_RETIRING), "{refusal}");
    let ready = manager.retiring_ready();
    parked.wait();
    spawn.join().unwrap();
    // The dropped SpawnOwnerGuard re-checked the predicate; notify_one left a permit.
    tokio::time::timeout(std::time::Duration::from_secs(5), ready.notified())
        .await
        .expect("retirement signalled after the parked spawn finished");
    assert!(manager.retiring_signalled());
}

#[test]
fn control_retirement_waits_for_in_flight_request() {
    let (manager, terminals) = control_fixture();
    let request = manager.retain_request(terminals.clone()).unwrap();
    manager.control_retire_when_idle(&terminals);
    manager.check_retirement_if_empty(&terminals);
    assert!(
        !manager.retiring_signalled(),
        "no exit while a response is unflushed"
    );
    drop(request);
    assert!(manager.retiring_signalled());
}

#[cfg(unix)]
#[tokio::test]
async fn local_split_reliability_handover_private_prepare_after_publication() {
    let root = tempfile::tempdir().unwrap();
    let canonical = root.path().join("private.sock");
    let manager = Arc::new(HandoverManager::new(canonical.clone()));
    let terminals = Arc::new(TerminalService::default());
    let owner = manager.retain_spawn_owner().unwrap();
    // F2-1 (`ecf80277`) made every spawn-gate refusal a typed, retryable busy token that
    // ALSO names the guard, so the bare-token equality this test predates is stale:
    // assert the token and the guard it names, as the F2 contract states.
    let refusal = manager.prepare_handover(&terminals).unwrap_err();
    assert!(is_spawn_gate_busy(&refusal), "{refusal}");
    assert!(refusal.contains("1 in-flight spawn"), "{refusal}");
    assert_eq!(manager.status(), HandoverStatus::Active);
    drop(owner);
    // `prepare_handover` allocates the legacy socket inside the daemon runtime directory
    // (`get_runtime_dir()`), never inside this fixture's canonical socket directory, so the
    // containment target is that runtime directory rather than `root`.
    let runtime_dir = get_runtime_dir();
    fs::create_dir_all(&runtime_dir).expect("daemon runtime directory");
    let (legacy, sessions, listener) = manager.prepare_handover(&terminals).unwrap();
    assert!(
        legacy.starts_with(&runtime_dir),
        "legacy socket {} must live inside the daemon runtime directory {}",
        legacy.display(),
        runtime_dir.display()
    );
    assert!(legacy
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("legacy-")));
    assert!(sessions.is_empty());
    assert!(manager.retain_spawn_owner().is_err());
    manager.abort_handover().unwrap();
    drop(listener);
    assert!(!legacy.exists());
    assert!(manager.retain_spawn_owner().is_ok());
}

#[test]
fn local_split_reliability_handover_prepared_owner_and_abort() {
    let root = tempfile::tempdir().unwrap();
    let manager = Arc::new(HandoverManager::new(root.path().join("private.sock")));
    let owner = manager.retain_spawn_owner().unwrap();
    let terminals = Arc::new(TerminalService::default());
    // F2-1 (`ecf80277`): the refusal is the typed, retryable busy token naming the
    // in-flight spawn, not the bare `HANDOVER_BUSY` this test predates.
    let refusal = manager.commit_handover_v5(&terminals).unwrap_err();
    assert!(is_spawn_gate_busy(&refusal), "{refusal}");
    assert!(refusal.contains("1 in-flight spawn"), "{refusal}");
    drop(owner);
    *manager.status.write() = HandoverStatus::Prepared;
    // The same typed token covers the other guard: a prepared handover refuses a new
    // spawn, and the refusal names the status it is in. (`SpawnOwnerGuard` is not
    // `Debug`, so this matches rather than calling `unwrap_err`.)
    let prepared_refusal = match manager.retain_spawn_owner() {
        Ok(_) => panic!("a prepared handover must not admit a new spawn owner"),
        Err(refusal) => refusal,
    };
    assert!(is_spawn_gate_busy(&prepared_refusal), "{prepared_refusal}");
    assert!(prepared_refusal.contains("Prepared"), "{prepared_refusal}");
    manager.abort_handover().unwrap();
    assert!(manager.retain_spawn_owner().is_ok());
}

/// F2 retry contract. A handover blocked by an in-flight spawn is a *retryable* busy
/// outcome, not a structural failure: while the spawn holds the gate the refusal is the
/// typed `HANDOVER_BUSY` outcome naming the guard, and the same handover succeeds once
/// that spawn completes.
#[cfg(unix)]
#[test]
fn a_blocked_handover_reports_busy_and_succeeds_on_retry_after_the_spawn_completes() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _runtime_guard = runtime.enter();
    let root = tempfile::tempdir().unwrap();
    let manager = Arc::new(HandoverManager::new(root.path().join("private.sock")));
    let terminals = Arc::new(TerminalService::default());

    // Given: one in-flight spawn holds the gate for its whole lifecycle.
    let spawn = manager.retain_spawn_owner().expect("spawn claims the gate");

    // When: a handover is prepared while that spawn is still in flight.
    let refusal = match manager.prepare_handover(&terminals) {
        Ok(_) => panic!("a handover must not prepare while a spawn is in flight"),
        Err(refusal) => refusal,
    };

    // Then: the refusal is the retryable spawn-gate outcome, and it names the guard.
    assert!(is_spawn_gate_busy(&refusal), "{refusal}");
    assert!(refusal.contains("1 in-flight spawn"), "{refusal}");
    assert_eq!(manager.status(), HandoverStatus::Active);

    // When: the spawn completes and the caller retries the same handover.
    drop(spawn);
    let runtime_dir = get_runtime_dir();
    fs::create_dir_all(&runtime_dir).expect("daemon runtime directory");
    let (legacy, sessions, listener) = manager
        .prepare_handover(&terminals)
        .expect("the retry succeeds once the spawn has completed");

    // Then: the retry takes the handover instead of reporting busy again.
    assert!(sessions.is_empty());
    assert!(legacy.exists());
    assert_eq!(manager.status(), HandoverStatus::Prepared);
    manager.abort_handover().unwrap();
    drop(listener);
}

#[test]
fn generated_legacy_socket_paths_are_unique_and_parseable_for_predecessor_pid() {
    let pid = std::process::id();
    let mut seen = std::collections::HashSet::new();
    for _ in 0..100 {
        let path = HandoverManager::generate_legacy_socket_path();
        assert!(
            seen.insert(path.clone()),
            "legacy path {} generated more than once",
            path.display()
        );
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("valid legacy socket file name");
        assert!(file_name.starts_with(&format!("legacy-{pid}-")));
        #[cfg(feature = "local-split-qa")]
        {
            assert_eq!(
                crate::daemon::qa_producers::predecessor_pid_from_legacy_path(&path),
                Some(pid)
            );
        }
    }
}
