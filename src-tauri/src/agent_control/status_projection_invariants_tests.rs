use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ferryx_hub_proto::supervisor::panel_contract::{
    Attention, AttentionActivity, AttentionAxes, AttentionCompletion, AttentionDemand,
    AttentionGroup, AttentionOwnership, AttentionRead,
};
use ferryx_hub_proto::supervisor::push_policy::{
    classify_frame, Admission, DecisionGate, PanelFrame, DECISION_BATCH_WINDOW,
};

use super::events::{
    next_journal_batch, AgentEventBus, JournalUpdate, ObservationDraft, AGENT_EVENT_RETAIN,
};
use super::{AgentControlOp, AgentControlState, AgentStateSource, AgentTier};
use crate::daemon::protocol::{AgentOutcome, AgentStateOrigin};
use crate::remote::backend::{OutcomeAckError, RemoteSessionBackend, RemoteSessionDetails};
use crate::remote::machine_operation_journal::MachineOperationJournal;
use crate::remote::server::agent_control_service::{acknowledge_outcome_episode, handle};
use crate::remote::state::RemoteGatewayState;
use crate::terminal::{AttachmentSnapshot, HistorySegment, SessionAttachment, TerminalSignal};

struct TestPane {
    session_id: String,
    ack_error: Option<OutcomeAckError>,
}

impl RemoteSessionBackend for TestPane {
    fn acknowledge_agent_outcome<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<(), OutcomeAckError>> {
        let result = match &self.ack_error {
            Some(err) => Err(err.clone()),
            None => Ok(()),
        };
        Box::pin(async move { result })
    }

    fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
        Box::pin(async move { vec![self.session_id.clone()] })
    }

    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        Box::pin(async move {
            if session_id != self.session_id {
                return Err("unknown session".to_string());
            }
            Ok(RemoteSessionDetails {
                session_id: self.session_id.clone(),
                workspace_id: None,
                worktree_label: None,
                worktree_path: None,
                running: true,
                cols: 100,
                rows: 30,
                hub_owned: false,
            })
        })
    }

    fn attach_with_sequence<'a>(
        &'a self,
        _session_id: &'a str,
        _after_sequence: Option<u64>,
    ) -> futures_util::future::BoxFuture<'a, Result<SessionAttachment, String>> {
        Box::pin(async move {
            let (sender, receiver) = tokio::sync::broadcast::channel(1);
            std::mem::forget(sender);
            let screen = b"$ ".to_vec();
            Ok(SessionAttachment {
                snapshot: AttachmentSnapshot {
                    session_id: self.session_id.clone(),
                    history_start_sequence: Some(1),
                    history_end_sequence: Some(1),
                    history: screen.clone(),
                    history_segments: vec![HistorySegment {
                        cols: Some(100),
                        rows: Some(30),
                        bytes: screen,
                    }],
                    gap: None,
                    history_incomplete: false,
                },
                receiver,
            })
        })
    }

    fn write_input<'a>(
        &'a self,
        _session_id: &'a str,
        _data: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn resize<'a>(
        &'a self,
        _session_id: &'a str,
        _cols: u16,
        _rows: u16,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn signal<'a>(
        &'a self,
        _session_id: &'a str,
        _signal: TerminalSignal,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

fn clocked_bus(initial_ms: i64) -> (Arc<AgentEventBus>, Arc<AtomicI64>) {
    let clock = Arc::new(AtomicI64::new(initial_ms));
    let reader = Arc::clone(&clock);
    let bus = Arc::new(AgentEventBus::with_clock(
        AGENT_EVENT_RETAIN,
        Box::new(move || reader.load(Ordering::SeqCst)),
    ));
    (bus, clock)
}

fn gateway_with_clock(
    session_id: &str,
    ack_error: Option<OutcomeAckError>,
    initial_ms: i64,
) -> (Arc<RemoteGatewayState>, Arc<AtomicI64>) {
    let backend = Arc::new(TestPane {
        session_id: session_id.to_string(),
        ack_error,
    });
    let (bus, clock) = clocked_bus(initial_ms);
    let mut state =
        RemoteGatewayState::new_with_backend(backend, crate::worktree::WorkspaceRegistry::new());
    state.agent_events = bus;
    (Arc::new(state), clock)
}

fn draft(session_id: &str, state: AgentControlState, source: AgentStateSource) -> ObservationDraft {
    ObservationDraft {
        session_id: session_id.to_string(),
        state,
        state_source: source,
        tier: AgentTier::Native,
        prompt_id: None,
        kind: None,
        screen_revision: Some("rev-1".into()),
        workspace_id: None,
        outcome: None,
        interrupted: false,
        lease_expires_at_ms: None,
    }
}

#[test]
fn invariant_1_working_to_idle_and_working_blocked_idle_open_completion_episodes() {
    let (bus, clock) = clocked_bus(1_000);
    let direct_id = "inv1-working-idle";
    bus.publish(draft(
        direct_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    assert_eq!(bus.completed_at_ms(direct_id), None);
    assert_eq!(bus.episode_id(direct_id), None);

    clock.store(2_000, Ordering::SeqCst);
    let direct_done = bus.publish(draft(
        direct_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    assert_eq!(direct_done.completed_at_ms, Some(2_000));
    assert_eq!(bus.completed_at_ms(direct_id), Some(2_000));
    let direct_ep = bus
        .episode_id(direct_id)
        .expect("Working -> Idle must open an episode");
    assert!(!direct_ep.is_empty());
    assert_eq!(bus.completion(direct_id), Some(Some(2_000)));
    assert!(!bus.read_state(direct_id));

    let blocked_id = "inv1-working-blocked-idle";
    clock.store(3_000, Ordering::SeqCst);
    bus.publish(draft(
        blocked_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    clock.store(4_000, Ordering::SeqCst);
    bus.publish(ObservationDraft {
        prompt_id: Some("p-1".into()),
        kind: Some("approval".into()),
        ..draft(
            blocked_id,
            AgentControlState::Blocked,
            AgentStateSource::Screen,
        )
    });
    assert_eq!(bus.episode_id(blocked_id).as_deref(), Some("prompt:p-1"));

    clock.store(5_000, Ordering::SeqCst);
    let blocked_done = bus.publish(draft(
        blocked_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    assert_eq!(blocked_done.completed_at_ms, Some(5_000));
    assert_eq!(bus.completed_at_ms(blocked_id), Some(5_000));
    let blocked_ep = bus
        .episode_id(blocked_id)
        .expect("Working -> Blocked -> Idle must open a completion episode");
    assert!(!blocked_ep.is_empty());
    assert_ne!(blocked_ep, "prompt:p-1");
    assert_eq!(bus.completion(blocked_id), Some(Some(5_000)));
    assert!(!bus.read_state(blocked_id));
}

#[tokio::test]
async fn invariant_1_outcome_done_and_error_open_episodes_and_error_projects_failed_needs_you() {
    for (outcome, at_ms) in [(AgentOutcome::Done, 1_500), (AgentOutcome::Error, 2_500)] {
        let (bus, _) = clocked_bus(at_ms);
        let id = "inv1-bus-outcome";
        let published = bus.publish(ObservationDraft {
            outcome: Some(outcome),
            ..draft(id, AgentControlState::Idle, AgentStateSource::Provider)
        });
        assert_eq!(published.completed_at_ms, Some(at_ms));
        assert_eq!(bus.completed_at_ms(id), Some(at_ms));
        let ep = bus
            .episode_id(id)
            .expect("explicit outcome must open an episode");
        assert!(!ep.is_empty());
        assert!(!bus.read_state(id));
    }

    let id = "inv1-error-projection";
    let (root, services) = ferryx_foundation::blocking::run_blocking(|| {
        let root = tempfile::tempdir().expect("temporary daemon root");
        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        let services = server
            .remote_state()
            .machine_services
            .clone()
            .expect("daemon services");
        Ok((root, services))
    })
    .await
    .expect("daemon services");

    let backend = Arc::new(TestPane {
        session_id: id.to_string(),
        ack_error: None,
    });
    let (bus, clock) = clocked_bus(7_000);
    let mut state =
        RemoteGatewayState::new_with_backend(backend, crate::worktree::WorkspaceRegistry::new());
    state.agent_events = bus;
    state.machine_services = Some(Arc::clone(&services));
    let state = Arc::new(state);

    state.agent_events.publish(draft(
        id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    clock.store(8_000, Ordering::SeqCst);
    state.agent_events.publish(ObservationDraft {
        outcome: Some(AgentOutcome::Error),
        ..draft(id, AgentControlState::Idle, AgentStateSource::Provider)
    });
    services
        .sessions
        .agent_state_hub()
        .publish_canonical(crate::daemon::agent_state::AgentState {
            session_id: id.into(),
            state: "idle".into(),
            agent: Some("omo".into()),
            provider_session: None,
            detail: None,
            origin: AgentStateOrigin::ProcessReleased,
            outcome: Some(AgentOutcome::Error),
            kind: None,
        });

    let read = handle(
        &state,
        AgentControlOp::Read {
            session_id: id.to_string(),
        },
    )
    .await
    .expect("read");
    let session = &read["session"];
    assert_eq!(session["completedAtMs"], 8_000);
    assert!(!session["episodeId"].as_str().unwrap_or_default().is_empty());
    assert_eq!(session["outcome"], "error");
    assert_eq!(session["health"]["type"], "failed");
    assert_eq!(session["attention"]["axes"]["demand"], "error");
    assert_eq!(session["attention"]["group"], "needsYou");

    let contract_attention = Attention::of(AttentionAxes {
        demand: AttentionDemand::Error,
        activity: AttentionActivity::Stopped,
        completion: AttentionCompletion::Reported,
        read: AttentionRead::Unread,
        ownership: AttentionOwnership::Owner,
    });
    assert_eq!(contract_attention.group, AttentionGroup::NeedsYou);

    ferryx_foundation::blocking::run_blocking(move || {
        drop(root);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn invariant_2_episode_ack_advances_last_seen_for_local_ssh_and_paired_sessions() {
    let cases = [
        ("local-gui-1", None),
        ("ssh-pane-1", Some(OutcomeAckError::NoMirror)),
        ("paired-session-1", None),
    ];

    for (session_id, ack_error) in cases {
        let (state, clock) = gateway_with_clock(session_id, ack_error, 1_000);
        state.agent_events.publish(draft(
            session_id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        clock.store(2_000, Ordering::SeqCst);
        state.agent_events.publish(draft(
            session_id,
            AgentControlState::Idle,
            AgentStateSource::Provider,
        ));

        let episode = state
            .agent_events
            .episode_id(session_id)
            .expect("completion episode");
        let completed_at = state
            .agent_events
            .completed_at_ms(session_id)
            .expect("completed_at_ms");
        assert_eq!(completed_at, 2_000);
        assert!(!state.agent_events.read_state(session_id));
        assert_eq!(state.agent_events.last_seen_at_ms(session_id), None);

        clock.store(2_500, Ordering::SeqCst);
        let reply = handle(
            &state,
            AgentControlOp::Acknowledge {
                session_id: session_id.to_string(),
                expected_episode: Some(episode.clone()),
            },
        )
        .await
        .expect("episode ack must succeed");
        assert_eq!(reply["session"]["read"], true, "{session_id}: {reply}");
        assert!(state.agent_events.read_state(session_id));

        let last_seen = state
            .agent_events
            .last_seen_at_ms(session_id)
            .expect("last_seen_at_ms must be recorded");
        assert!(
            last_seen >= completed_at,
            "{session_id}: expected last_seen ({last_seen}) >= completed_at ({completed_at})"
        );
        assert_eq!(last_seen, 2_500);
    }
}

#[test]
fn invariant_2_episode_ack_survives_journal_restart_via_seed_stamps() {
    let dir = tempfile::tempdir().expect("tempdir");
    let journal_path = dir.path().join("machine-operations.v1.json");
    let session_id = "restart-session-1";

    let (bus, clock) = clocked_bus(1_000);
    let (tx, rx) = std::sync::mpsc::channel();
    let sink_tx = std::sync::Mutex::new(tx);
    bus.set_stamp_sink(Arc::new(move |id, stamps| {
        if let Ok(guard) = sink_tx.lock() {
            let _ = guard.send(JournalUpdate::Stamps(id.to_string(), stamps.clone()));
        }
    }));

    bus.publish(draft(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    clock.store(3_000, Ordering::SeqCst);
    bus.publish(draft(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    let episode = bus.episode_id(session_id).expect("completion episode");

    clock.store(3_750, Ordering::SeqCst);
    let acked = bus
        .acknowledge_episode(session_id, Some(&episode))
        .expect("matching episode ack");
    assert!(acked.read);
    assert_eq!(acked.completed_at_ms, Some(3_000));
    assert_eq!(acked.last_seen_at_ms, Some(3_750));

    bus.clear_stamp_sink();
    let (batch, closed) =
        next_journal_batch(&rx, Duration::from_millis(1)).expect("persisted stamp batch");
    assert!(closed);
    let journal = MachineOperationJournal::open(journal_path.clone());
    journal.record_journal(batch).expect("record_journal");
    drop(journal);
    drop(bus);

    let reopened = MachineOperationJournal::open(journal_path);
    let persisted = reopened.agent_stamps().expect("agent_stamps");
    let restarted = AgentEventBus::new(AGENT_EVENT_RETAIN);
    restarted.seed_stamps(persisted);

    assert_eq!(
        restarted.episode_id(session_id).as_deref(),
        Some(episode.as_str())
    );
    let completed = restarted
        .completed_at_ms(session_id)
        .expect("completed_at_ms survives restart");
    let last_seen = restarted
        .last_seen_at_ms(session_id)
        .expect("last_seen_at_ms survives restart");
    assert_eq!(completed, 3_000);
    assert_eq!(last_seen, 3_750);
    assert!(last_seen >= completed);
    assert!(restarted.read_state(session_id));

    let repeated = restarted.publish(draft(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    assert!(repeated.read);
    assert_eq!(repeated.completed_at_ms, Some(3_000));
    assert_eq!(repeated.last_seen_at_ms, Some(3_750));
}

#[tokio::test]
async fn invariant_2_stale_expected_episode_never_swallows_newer_episode() {
    let session_id = "inv2-stale-episode";
    let (state, clock) = gateway_with_clock(session_id, Some(OutcomeAckError::NoMirror), 1_000);

    state.agent_events.publish(ObservationDraft {
        prompt_id: Some("prompt-old".into()),
        kind: Some("question".into()),
        ..draft(
            session_id,
            AgentControlState::Blocked,
            AgentStateSource::Screen,
        )
    });
    let old_episode = state
        .agent_events
        .episode_id(session_id)
        .expect("old prompt episode");

    clock.store(2_000, Ordering::SeqCst);
    state.agent_events.publish(draft(
        session_id,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    clock.store(3_000, Ordering::SeqCst);
    state.agent_events.publish(draft(
        session_id,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    let new_episode = state
        .agent_events
        .episode_id(session_id)
        .expect("new completion episode");
    assert_ne!(old_episode, new_episode);
    assert!(!state.agent_events.read_state(session_id));

    clock.store(3_500, Ordering::SeqCst);
    assert!(
        state
            .agent_events
            .acknowledge_episode(session_id, Some(&old_episode))
            .is_none(),
        "bus must reject stale expected_episode"
    );
    acknowledge_outcome_episode(&state, session_id, Some(&old_episode))
        .await
        .expect("stale outcome ack returns cleanly without swallowing");

    assert!(
        !state.agent_events.read_state(session_id),
        "stale ack must NEVER mark newer episode read"
    );
    assert_eq!(state.agent_events.last_seen_at_ms(session_id), None);
    assert_eq!(
        state.agent_events.episode_id(session_id).as_deref(),
        Some(new_episode.as_str())
    );

    clock.store(4_000, Ordering::SeqCst);
    acknowledge_outcome_episode(&state, session_id, Some(&new_episode))
        .await
        .expect("matching episode ack succeeds");
    assert!(state.agent_events.read_state(session_id));
    assert_eq!(state.agent_events.last_seen_at_ms(session_id), Some(4_000));
}

#[test]
fn invariant_3_remove_session_leaves_zero_trace_in_latest_reads_completion_and_snapshot() {
    let (bus, clock) = clocked_bus(1_000);
    let target = "inv3-removed";
    let survivor = "inv3-survivor";

    bus.publish(draft(
        target,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    bus.publish(draft(
        survivor,
        AgentControlState::Working,
        AgentStateSource::Provider,
    ));
    clock.store(2_000, Ordering::SeqCst);
    bus.publish(draft(
        target,
        AgentControlState::Idle,
        AgentStateSource::Provider,
    ));
    bus.acknowledge_episode(target, Some("done:2000"));
    bus.note_input(target, Some("req-1"));

    assert!(bus.latest(target).is_some());
    assert!(bus.read_state(target));
    assert!(bus.completion(target).is_some());
    assert_eq!(bus.snapshot().len(), 2);

    assert!(bus.remove_session(target));
    assert!(!bus.remove_session(target));

    assert!(bus.latest(target).is_none(), "latest must be empty");
    assert!(!bus.read_state(target), "reads must be empty");
    assert!(
        bus.episode_id(target).is_none(),
        "episode_id must be cleared"
    );
    assert!(
        bus.completed_at_ms(target).is_none(),
        "completed_at_ms must be cleared"
    );
    assert!(
        bus.last_seen_at_ms(target).is_none(),
        "last_seen_at_ms must be cleared"
    );
    assert!(
        bus.completion(target).is_none(),
        "completion must be cleared"
    );
    assert!(bus.stamps(target).is_none(), "stamps must be cleared");
    assert!(!bus.foreign_input_since(target, 0, "other"));
    assert!(bus
        .input_settles_at(target, Duration::from_secs(1))
        .is_none());

    let snapshot = bus.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].session_id, survivor);
}

#[tokio::test]
async fn invariant_3_panel_session_removed_cancels_held_pushes_in_push_policy_and_gateway() {
    let gate = DecisionGate::default();
    let now = Instant::now();
    assert_eq!(
        gate.admit("mac:first", "p1", false, false, now),
        Admission::Send
    );
    assert!(matches!(
        gate.admit("mac:removed", "p2", false, false, now),
        Admission::Held { .. }
    ));
    assert!(matches!(
        gate.admit("mac:kept", "p3", false, false, now),
        Admission::Held { .. }
    ));

    let removed_frame = serde_json::json!({
        "type": "panel.sessionRemoved",
        "sessionRef": "mac:removed"
    });
    match classify_frame(&removed_frame) {
        PanelFrame::LeftNeedsYou { session_ref } => {
            assert!(gate.left_needs_you(&session_ref));
        }
        other => panic!("panel.sessionRemoved must classify as LeftNeedsYou, got {other:?}"),
    }
    assert!(!gate.left_needs_you("mac:removed"));
    assert_eq!(
        gate.flush(now + DECISION_BATCH_WINDOW, |_| false, false),
        vec!["mac:kept".to_string()]
    );
    assert_eq!(
        classify_frame(&serde_json::json!({ "type": "panel.sessionRemoved" })),
        PanelFrame::Ignore
    );

    let (state, _) = gateway_with_clock("mac:removed", None, 1_000);
    assert_eq!(
        state
            .decision_gate
            .admit("mac:first", "p1", false, false, now),
        Admission::Send
    );
    assert!(matches!(
        state
            .decision_gate
            .admit("mac:removed", "p2", false, false, now),
        Admission::Held { .. }
    ));
    assert_eq!(state.handle_panel_frame(&removed_frame).await, 0);
    assert!(
        state
            .decision_gate
            .flush(now + DECISION_BATCH_WINDOW, |_| false, false)
            .is_empty(),
        "gateway handle_panel_frame must cancel held pushes on panel.sessionRemoved"
    );
}
