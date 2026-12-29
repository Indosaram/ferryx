use super::*;
use crate::agent_control::delivery::TypingMode;
use crate::agent_control::events::{AgentEventBus, ObservationDraft};
use crate::agent_control::{AgentControlState, AgentStateSource, AgentTier};
use crate::remote::backend::{RemoteSessionBackend, RemoteSessionDetails};
use crate::remote::reference_chat::input::REFERENCE_SUBMIT_ENTER;
use crate::remote::server::agent_control_service;
use crate::remote::RemoteGatewayState;
use crate::scoped_contracts::{ScopeError, ScopeErrorCode};
use futures_util::future::BoxFuture;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::oneshot;

fn cursor_now(bus: &AgentEventBus) -> u64 {
    bus.head()
}

const DEADLINE: Duration = Duration::from_secs(20);

/// One shell pane. Writing a submit's Enter publishes `on_enter` to the observer bus, which
/// stands in for the observer seeing the pane react to the send, unless `skip_enters` says
/// to let that many Enters pass silently first. Every write is recorded. When `gate` is
/// set, the next write signals its first half and does not complete until the second fires.
struct Pane {
    session_id: String,
    writes: Mutex<Vec<Vec<u8>>>,
    write_attempts: AtomicUsize,
    fail_writes: AtomicBool,
    bus: OnceLock<Arc<AgentEventBus>>,
    on_enter: Mutex<Vec<ObservationDraft>>,
    skip_enters: AtomicUsize,
    gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl RemoteSessionBackend for Pane {
    fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move { vec![self.session_id.clone()] })
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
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
                cols: 80,
                rows: 24,
                hub_owned: false,
            })
        })
    }
    fn attach_with_sequence<'a>(
        &'a self,
        _session_id: &'a str,
        _after_sequence: Option<u64>,
    ) -> BoxFuture<'a, Result<crate::terminal::SessionAttachment, String>> {
        Box::pin(async move {
            let screen = b"$ ".to_vec();
            let (sender, receiver) = tokio::sync::broadcast::channel(1);
            std::mem::forget(sender);
            Ok(crate::terminal::SessionAttachment {
                snapshot: crate::terminal::AttachmentSnapshot {
                    session_id: self.session_id.clone(),
                    history_start_sequence: Some(1),
                    history_end_sequence: Some(1),
                    history: screen.clone(),
                    history_segments: vec![crate::terminal::HistorySegment {
                        cols: Some(80),
                        rows: Some(24),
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
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        self.write_attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail_writes.load(Ordering::SeqCst) {
            return Box::pin(async { Err("the write failed".to_string()) });
        }
        self.writes.lock().expect("writes").push(data.to_vec());
        if data == REFERENCE_SUBMIT_ENTER && self.skip_enters.load(Ordering::SeqCst) > 0 {
            self.skip_enters.fetch_sub(1, Ordering::SeqCst);
        } else if data == REFERENCE_SUBMIT_ENTER {
            let bus = self.bus.get().expect("bus attached");
            for draft in self.on_enter.lock().expect("on_enter").drain(..) {
                bus.publish(draft);
            }
        }
        if let Some((entered, release)) = self.gate.lock().expect("gate").take() {
            return Box::pin(async move {
                let _ = entered.send(());
                let _ = release.await;
                Ok(())
            });
        }
        Box::pin(async { Ok(()) })
    }
    fn resize<'a>(
        &'a self,
        _session_id: &'a str,
        _cols: u16,
        _rows: u16,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("this pane never resizes".to_string()) })
    }
    fn signal<'a>(
        &'a self,
        _session_id: &'a str,
        _signal: crate::terminal::TerminalSignal,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("this pane is never signalled".to_string()) })
    }
}

fn pane(session_id: &str, on_enter: Vec<ObservationDraft>) -> (Arc<Pane>, Arc<RemoteGatewayState>) {
    let backend = Arc::new(Pane {
        session_id: session_id.to_string(),
        writes: Mutex::new(Vec::new()),
        write_attempts: AtomicUsize::new(0),
        fail_writes: AtomicBool::new(false),
        bus: OnceLock::new(),
        on_enter: Mutex::new(on_enter),
        skip_enters: AtomicUsize::new(0),
        gate: Mutex::new(None),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        Arc::clone(&backend) as Arc<dyn RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    assert!(backend.bus.set(Arc::clone(&state.agent_events)).is_ok());
    (backend, state)
}

fn draft(session_id: &str, state: AgentControlState) -> ObservationDraft {
    ObservationDraft {
        session_id: session_id.to_string(),
        state,
        state_source: AgentStateSource::Screen,
        tier: AgentTier::Screen,
        prompt_id: None,
        kind: None,
        screen_revision: Some(format!("rev-{state:?}")),
        workspace_id: None,
        outcome: None,
        lease_expires_at_ms: None,
        interrupted: false,
    }
}

/// One submit is its body write plus the separately written Enter.
fn assert_one_submit(backend: &Pane) {
    let writes = backend.writes.lock().expect("writes").clone();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(writes[1], REFERENCE_SUBMIT_ENTER);
    assert_eq!(backend.write_attempts.load(Ordering::SeqCst), 2);
}

async fn send(state: &Arc<RemoteGatewayState>, session_id: &str, request_id: &str) -> SendOutcome {
    send_confirmed(
        state,
        session_id,
        "do it".into(),
        request_id.into(),
        DEADLINE,
    )
    .await
}

fn not_observed() -> SendOutcome {
    SendOutcome::Uncertain {
        code: TURN_NOT_OBSERVED.into(),
    }
}

#[tokio::test(start_paused = true)]
async fn a_working_reading_after_the_send_is_started() {
    let session_id = "delivery-started";
    let (backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );

    assert_eq!(
        send(&state, session_id, "hub-goal-1").await,
        SendOutcome::Started
    );
    assert_one_submit(&backend);
}

#[tokio::test(start_paused = true)]
async fn a_blocked_reading_after_the_send_is_started() {
    let session_id = "delivery-blocked";
    let (_backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Blocked)],
    );

    assert_eq!(
        send(&state, session_id, "hub-goal-2").await,
        SendOutcome::Started
    );
}

#[tokio::test(start_paused = true)]
async fn a_working_reading_followed_by_idle_before_the_wait_is_still_started() {
    let session_id = "delivery-fast-turn";
    let (_backend, state) = pane(
        session_id,
        vec![
            draft(session_id, AgentControlState::Working),
            draft(session_id, AgentControlState::Idle),
        ],
    );

    assert_eq!(
        send(&state, session_id, "hub-goal-3").await,
        SendOutcome::Started
    );
}

#[tokio::test(start_paused = true)]
async fn a_working_reading_published_by_another_task_after_the_send_is_started() {
    let session_id = "delivery-live";
    let (_backend, state) = pane(session_id, vec![draft(session_id, AgentControlState::Idle)]);
    // Subscribed before the send: the Idle the Enter publishes wakes this task, which then
    // publishes Working. Whether send_confirmed sees it through `ready()` or the live
    // subscription depends on scheduling; the test asserts only the outcome.
    let mut receiver = state.agent_events.subscribe();
    let bus = Arc::clone(&state.agent_events);
    let observer = tokio::spawn(async move {
        let idle = receiver.recv().await.expect("the Idle reading");
        assert_eq!(idle.state, AgentControlState::Idle);
        bus.publish(draft("delivery-live", AgentControlState::Working));
    });

    assert_eq!(
        send(&state, session_id, "hub-goal-4").await,
        SendOutcome::Started
    );
    observer.await.expect("observer task");
}

#[tokio::test(start_paused = true)]
async fn a_pane_already_working_before_the_send_with_no_new_reading_is_uncertain() {
    let session_id = "delivery-busy-silent";
    let (_backend, state) = pane(session_id, Vec::new());
    state
        .agent_events
        .publish(draft(session_id, AgentControlState::Working));

    assert_eq!(
        send(&state, session_id, "hub-goal-11").await,
        not_observed()
    );
}

#[tokio::test(start_paused = true)]
async fn a_pane_already_working_needs_a_new_screen_revision_after_the_send() {
    let session_id = "delivery-busy-same-screen";
    // The send republishes Working on the same screen: a newer sequence, but no evidence.
    let (_backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );
    state
        .agent_events
        .publish(draft(session_id, AgentControlState::Working));

    assert_eq!(
        send(&state, session_id, "hub-goal-12").await,
        not_observed()
    );
}

#[tokio::test(start_paused = true)]
async fn a_pane_already_working_with_a_moved_screen_after_the_send_is_started() {
    let session_id = "delivery-busy-moved";
    let mut moved = draft(session_id, AgentControlState::Working);
    moved.screen_revision = Some("rev-after-send".into());
    let (_backend, state) = pane(session_id, vec![moved]);
    state
        .agent_events
        .publish(draft(session_id, AgentControlState::Working));

    assert_eq!(
        send(&state, session_id, "hub-goal-13").await,
        SendOutcome::Started
    );
}

#[tokio::test(start_paused = true)]
async fn no_reading_is_uncertain_at_the_deadline_after_exactly_one_submit() {
    let session_id = "delivery-silent";
    let (backend, state) = pane(session_id, Vec::new());
    let begun = tokio::time::Instant::now();

    assert_eq!(send(&state, session_id, "hub-goal-5").await, not_observed());
    assert!(begun.elapsed() >= DEADLINE);
    assert_one_submit(&backend);
}

#[tokio::test(start_paused = true)]
async fn a_reading_for_another_session_is_ignored() {
    let session_id = "delivery-own";
    let (_backend, state) = pane(
        session_id,
        vec![draft("delivery-other", AgentControlState::Working)],
    );

    assert_eq!(send(&state, session_id, "hub-goal-6").await, not_observed());
}

#[tokio::test(start_paused = true)]
async fn a_reading_at_or_before_the_cursor_is_ignored() {
    let session_id = "delivery-stale";
    let (_backend, state) = pane(session_id, Vec::new());
    let before = state
        .agent_events
        .publish(draft(session_id, AgentControlState::Working));
    // The cursor is the domain head, which other machine events may have moved further.
    assert!(cursor_now(&state.agent_events) >= before.sequence);

    assert_eq!(send(&state, session_id, "hub-goal-7").await, not_observed());
}

#[tokio::test(start_paused = true)]
async fn an_idle_reading_alone_is_not_a_turn_start() {
    let session_id = "delivery-idle";
    let (_backend, state) = pane(session_id, vec![draft(session_id, AgentControlState::Idle)]);

    assert_eq!(send(&state, session_id, "hub-goal-8").await, not_observed());
}

#[tokio::test(start_paused = true)]
async fn a_person_who_just_typed_refuses_with_control_conflict() {
    let session_id = "delivery-human-typing";
    let (backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );
    // Same process-global human-input clock exposure as the existing service test.
    crate::remote::server::agent_control_service::note_human_keystrokes(session_id);

    assert_eq!(
        send(&state, session_id, "hub-goal-9").await,
        SendOutcome::Refused {
            code: "CONTROL_CONFLICT".into()
        }
    );
    assert_eq!(backend.write_attempts.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn an_outcome_unknown_send_is_uncertain_and_written_once() {
    let session_id = "delivery-outcome-unknown";
    let (backend, state) = pane(session_id, Vec::new());
    backend.fail_writes.store(true, Ordering::SeqCst);

    assert_eq!(
        send(&state, session_id, "hub-goal-10").await,
        SendOutcome::Uncertain {
            code: "OPERATION_OUTCOME_UNKNOWN".into()
        }
    );
    assert_eq!(backend.write_attempts.load(Ordering::SeqCst), 1);
}

async fn deliver_one(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    request_id: &str,
) -> Result<DeliveryReport, ScopeError> {
    deliver(
        state,
        session_id,
        "do it".into(),
        request_id.into(),
        DEADLINE,
        None,
    )
    .await
}

/// The pane's agent reported itself idle with no prompt: ready for a delivery. This gateway
/// cannot see the pane's process, so a screen-only idle reading would count only after the
/// screen stayed quiet for `UNVERIFIED_BOOT_QUIET`; an agent's own report counts at once.
fn ready_pane(state: &Arc<RemoteGatewayState>, session_id: &str) {
    let mut reported = draft(session_id, AgentControlState::Idle);
    reported.state_source = AgentStateSource::Provider;
    reported.tier = AgentTier::Native;
    state.agent_events.publish(reported);
}

fn run_id(state: &Arc<RemoteGatewayState>, session_id: &str, sequence: u64) -> String {
    ferryx_hub_proto::agent_control::pty_run_id(session_id, state.agent_events.instance(), sequence)
}

#[tokio::test(start_paused = true)]
async fn a_start_caused_only_by_this_delivery_is_its_run() {
    let session_id = "deliver-causal";
    let (backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );
    ready_pane(&state, session_id);
    let cursor = cursor_now(&state.agent_events);

    let report = deliver_one(&state, session_id, "sv-goal-r1-d1")
        .await
        .expect("typed");
    let start = state
        .agent_events
        .latest(session_id)
        .expect("the start reading");
    assert!(start.sequence > cursor);
    assert_eq!(
        report,
        DeliveryReport::Started {
            request_id: "sv-goal-r1-d1".into(),
            session_id: session_id.into(),
            run_id: run_id(&state, session_id, start.sequence),
        }
    );
    assert_eq!(
        ferryx_hub_proto::agent_control::pty_run_start(
            &run_id(&state, session_id, start.sequence),
            session_id
        ),
        Some((state.agent_events.instance(), start.sequence))
    );
    assert_one_submit(&backend);
}

#[tokio::test(start_paused = true)]
async fn a_start_after_other_input_reached_the_pane_is_not_this_deliverys() {
    let session_id = "deliver-foreign";
    let (backend, state) = pane(session_id, vec![draft(session_id, AgentControlState::Idle)]);
    ready_pane(&state, session_id);
    // Subscribed before the send: when the pane reacts to the Enter, a phone chat message
    // (another request id) is typed into the same pane, then the pane starts working.
    let mut receiver = state.agent_events.subscribe();
    let bus = Arc::clone(&state.agent_events);
    let other = tokio::spawn(async move {
        let idle = receiver.recv().await.expect("the Idle reading");
        assert_eq!(idle.session_id, "deliver-foreign");
        bus.note_input("deliver-foreign", Some("phone-chat-1"));
        bus.publish(draft("deliver-foreign", AgentControlState::Working));
    });

    let report = deliver_one(&state, session_id, "sv-goal-r1-d1")
        .await
        .expect("typed");
    other.await.expect("the other input");
    assert_eq!(
        report,
        DeliveryReport::Accepted {
            request_id: "sv-goal-r1-d1".into(),
            session_id: session_id.into(),
            code: FOREIGN_INPUT.into(),
        }
    );
    assert_one_submit(&backend);
}

#[tokio::test(start_paused = true)]
async fn activity_of_another_pane_is_never_this_deliverys_start() {
    let session_id = "deliver-own";
    let (backend, state) = pane(
        session_id,
        vec![draft("deliver-other", AgentControlState::Working)],
    );
    ready_pane(&state, session_id);

    assert_eq!(
        deliver_one(&state, session_id, "sv-goal-r1-d2")
            .await
            .expect("typed"),
        DeliveryReport::Accepted {
            request_id: "sv-goal-r1-d2".into(),
            session_id: session_id.into(),
            code: TURN_NOT_OBSERVED.into(),
        }
    );
    assert_one_submit(&backend);
}

#[tokio::test(start_paused = true)]
async fn a_refused_delivery_types_nothing() {
    let session_id = "deliver-human-typing";
    let (backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );
    ready_pane(&state, session_id);
    crate::remote::server::agent_control_service::note_human_keystrokes(session_id);

    let error = deliver_one(&state, session_id, "sv-goal-r1-d3")
        .await
        .expect_err("refused");
    assert_eq!(error.code, ScopeErrorCode::ControlConflict);
    assert_eq!(backend.write_attempts.load(Ordering::SeqCst), 0);
}

fn not_ready_report(session_id: &str, request_id: &str, message: Option<&str>) -> DeliveryReport {
    DeliveryReport::NotReady {
        request_id: request_id.into(),
        session_id: session_id.into(),
        code: ferryx_hub_proto::agent_control::PANE_NOT_READY.into(),
        message: message.map(str::to_string),
    }
}

/// An owner hold revoked the supervisor request after its claim: the daemon's delivery
/// path (the fence `DaemonBridge::deliver` passes) types nothing and the hub reads it as a
/// refusal, never an uncertain send.
#[tokio::test(start_paused = true)]
async fn a_revoked_supervisor_request_types_nothing() {
    let session_id = "deliver-revoked";
    let request_id = "sv-goal-revoked-r1-d1";
    let (backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );
    ready_pane(&state, session_id);
    let revocations = Arc::new(ferryx_hub::supervisor::delivery::Revocations::default());
    revocations.revoke([request_id]);

    let result = deliver(
        &state,
        session_id,
        "do it".into(),
        request_id.into(),
        DEADLINE,
        Some(supervisor_fence(&revocations, request_id)),
    )
    .await;
    assert_eq!(
        backend.write_attempts.load(Ordering::SeqCst),
        0,
        "nothing was written"
    );
    assert!(
        matches!(
            hub_delivery(result),
            ferryx_hub_proto::agent_control::Delivery::Refused { .. }
        ),
        "a pre-write refusal"
    );
}

/// The fence refuses only before the first byte: once it passed, the ask before Enter
/// passes too, even if a revoke landed in between.
#[test]
fn the_supervisor_fence_refuses_only_before_the_first_byte() {
    let request_id = "sv-goal-one-shot-r1-d1";
    let revocations = Arc::new(ferryx_hub::supervisor::delivery::Revocations::default());
    let fence = supervisor_fence(&revocations, request_id);
    assert!(fence().is_ok(), "before the first byte, not revoked");
    revocations.revoke([request_id]);
    assert!(fence().is_ok(), "before Enter, after the first byte");
    let fresh = supervisor_fence(&revocations, request_id);
    let refused = fresh().expect_err("a new delivery of a revoked request");
    assert_eq!(refused.code, ScopeErrorCode::ControlConflict);
}

#[tokio::test(start_paused = true)]
async fn a_busy_pane_is_never_typed_into() {
    let session_id = "deliver-busy";
    let (backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );
    // The agent is mid-turn: its next reading belongs to that turn, not to this request.
    let mut busy = draft(session_id, AgentControlState::Working);
    busy.screen_revision = Some("rev-earlier-turn".into());
    state.agent_events.publish(busy);
    let begun = tokio::time::Instant::now();

    assert_eq!(
        deliver_one(&state, session_id, "sv-goal-r1-d4")
            .await
            .expect("not an error"),
        not_ready_report(
            session_id,
            "sv-goal-r1-d4",
            Some("the pane is working, not idle")
        )
    );
    assert!(
        begun.elapsed() >= PANE_READY_WAIT,
        "it waited the bounded time for readiness"
    );
    assert_eq!(
        backend.write_attempts.load(Ordering::SeqCst),
        0,
        "nothing was typed"
    );
}

#[tokio::test(start_paused = true)]
async fn a_pane_with_no_readings_is_never_typed_into() {
    let session_id = "deliver-fresh";
    // A pane launched just now: no reading yet, so a boot-time reading could pass for a start.
    let (backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );

    assert_eq!(
        deliver_one(&state, session_id, "sv-goal-r1-d5")
            .await
            .expect("not an error"),
        not_ready_report(
            session_id,
            "sv-goal-r1-d5",
            Some("the pane has no observer reading yet (still starting)")
        )
    );
    assert_eq!(
        backend.write_attempts.load(Ordering::SeqCst),
        0,
        "nothing was typed"
    );
}

#[tokio::test(start_paused = true)]
async fn a_busy_pane_that_turns_idle_within_the_wait_is_delivered_to() {
    let session_id = "deliver-busy-then-idle";
    let (backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );
    state
        .agent_events
        .publish(draft(session_id, AgentControlState::Working));
    let mut delivery = Box::pin(deliver_one(&state, session_id, "sv-goal-r1-d6"));
    // One poll: the delivery is now subscribed and waiting for the pane to be ready.
    tokio::select! {
        biased;
        _ = &mut delivery => panic!("a busy pane is not delivered to at once"),
        () = std::future::ready(()) => {}
    }
    assert_eq!(backend.write_attempts.load(Ordering::SeqCst), 0);
    ready_pane(&state, session_id);

    let report = delivery.await.expect("typed");
    let start = state
        .agent_events
        .latest(session_id)
        .expect("the start reading");
    assert_eq!(start.state, AgentControlState::Working);
    assert_eq!(
        report,
        DeliveryReport::Started {
            request_id: "sv-goal-r1-d6".into(),
            session_id: session_id.into(),
            run_id: run_id(&state, session_id, start.sequence),
        }
    );
    assert_one_submit(&backend);
}

#[tokio::test(start_paused = true)]
async fn input_of_another_request_with_no_reading_yet_keeps_the_pane_unready() {
    let session_id = "deliver-stale-ready";
    let (backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );
    ready_pane(&state, session_id);
    // A phone chat message is typed in full; the observer has not published its turn yet
    // (its Enter publishes nothing), so the latest reading is still the stale Idle.
    backend.skip_enters.store(1, Ordering::SeqCst);
    agent_control_service::send_text(
        &state,
        session_id.into(),
        "a message from the phone".into(),
        Some("phone-chat-1".into()),
        None,
        TypingMode::Explicit,
    )
    .await
    .expect("the other message was typed");
    let begun = tokio::time::Instant::now();

    assert_eq!(
        deliver_one(&state, session_id, "sv-goal-r1-d9")
            .await
            .expect("not an error"),
        not_ready_report(
            session_id,
            "sv-goal-r1-d9",
            Some("the pane reads idle but newer input to it is not settled yet")
        ),
        "the stale Idle cannot carry this request's start"
    );
    assert!(
        begun.elapsed() >= PANE_READY_WAIT,
        "it waited the bounded time for readiness"
    );
    assert_eq!(
        backend.writes.lock().expect("writes").len(),
        2,
        "only the other message was typed"
    );
}

#[tokio::test(start_paused = true)]
async fn a_pane_idle_after_other_input_is_delivered_to_once_the_observer_settles() {
    let session_id = "deliver-settled-ready";
    let (backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );
    ready_pane(&state, session_id);
    backend.skip_enters.store(1, Ordering::SeqCst);
    agent_control_service::send_text(
        &state,
        session_id.into(),
        "a message from the phone".into(),
        Some("phone-chat-2".into()),
        None,
        TypingMode::Explicit,
    )
    .await
    .expect("the other message was typed");
    let settles = state
        .agent_events
        .input_settles_at(session_id, input_settle_horizon())
        .expect("the other message was marked");
    // The agent reports the pane idle after that message, but within the settle horizon.
    let mut after = draft(session_id, AgentControlState::Idle);
    after.screen_revision = Some("rev-after-the-phone-message".into());
    after.state_source = AgentStateSource::Provider;
    after.tier = AgentTier::Native;
    state.agent_events.publish(after);

    let report = deliver_one(&state, session_id, "sv-goal-r1-d10")
        .await
        .expect("typed");
    assert!(
        tokio::time::Instant::now() >= settles,
        "nothing is typed before the other message is past the observer's settle horizon"
    );
    let start = state
        .agent_events
        .latest(session_id)
        .expect("the start reading");
    assert_eq!(
        report,
        DeliveryReport::Started {
            request_id: "sv-goal-r1-d10".into(),
            session_id: session_id.into(),
            run_id: run_id(&state, session_id, start.sequence),
        }
    );
    assert_eq!(backend.writes.lock().expect("writes").len(), 4);
}

#[tokio::test(start_paused = true)]
async fn an_input_queued_ahead_and_typed_after_the_readiness_check_keeps_the_delivery_untyped() {
    let session_id = "deliver-queued-ahead";
    let (backend, state) = pane(
        session_id,
        vec![draft(session_id, AgentControlState::Working)],
    );
    ready_pane(&state, session_id);
    // The input ahead is a phone chat message: another request id typed through the same
    // per-pane queue and writer. It holds the pane's step inside its first write until
    // released, and its Enter publishes nothing; the delivery's Enter publishes Working.
    backend.skip_enters.store(1, Ordering::SeqCst);
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    *backend.gate.lock().expect("gate") = Some((entered_tx, release_rx));
    let before = state.agent_events.input_cursor();
    let ahead_state = Arc::clone(&state);
    let ahead = tokio::spawn(async move {
        agent_control_service::send_text(
            &ahead_state,
            "deliver-queued-ahead".into(),
            "a message from the phone".into(),
            Some("phone-chat-1".into()),
            None,
            TypingMode::Explicit,
        )
        .await
    });
    entered_rx.await.expect("the input ahead is being typed");
    // Marked at the write itself, while its transaction is still running: a mark issued
    // only after the transaction joins would leave the ledger unchanged here.
    assert_eq!(
        state.agent_events.input_cursor(),
        before + 1,
        "the first write was marked"
    );
    // The observer then reads the pane idle again and the first write settles, so the
    // readiness check before the cursor passes; the Enter ahead is still to come.
    let mut after = draft(session_id, AgentControlState::Idle);
    after.screen_revision = Some("rev-composer-filled".into());
    // The agent's own idle report: a pane this gateway cannot see is otherwise judged by its
    // screen, which went quiet only now (UNVERIFIED_BOOT_QUIET).
    after.state_source = AgentStateSource::Provider;
    after.tier = AgentTier::Native;
    state.agent_events.publish(after);
    tokio::time::advance(input_settle_horizon()).await;

    // One poll: the delivery passes its readiness check, takes its cursors now and queues
    // behind the input ahead.
    let mut delivery = Box::pin(deliver_one(&state, session_id, "sv-goal-r1-d7"));
    tokio::select! {
        biased;
        _ = &mut delivery => panic!("the delivery cannot finish while the step is held"),
        () = std::future::ready(()) => {}
    }
    let cursor = state.agent_events.input_cursor();
    release_tx.send(()).expect("release the input ahead");
    ahead.await.expect("the input ahead").expect("typed");
    assert_eq!(
        state.agent_events.input_cursor(),
        cursor + 1,
        "the Enter ahead was marked"
    );

    assert_eq!(
        delivery.await.expect("typed"),
        // The agent's own idle report is older than the Enter ahead, so under the step the
        // agent is taken to be working on it (a screen-only reading would say the input is not
        // settled yet; this gateway judges such a reading only once its screen stayed quiet).
        not_ready_report(
            session_id,
            "sv-goal-r1-d7",
            Some("the agent is working; nothing was typed")
        ),
        "the Enter ahead reached the pane after the readiness check: under the step the \
         pane is no longer observed ready, so nothing is typed"
    );
    let writes = backend.writes.lock().expect("writes").clone();
    assert_eq!(
        writes.len(),
        2,
        "only the message ahead was typed: {writes:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_keystroke_in_the_pane_then_typing_in_another_pane_is_still_foreign() {
    let session_id = "deliver-keystroke";
    let (backend, state) = pane(session_id, vec![draft(session_id, AgentControlState::Idle)]);
    ready_pane(&state, session_id);
    // Subscribed before the send: when the pane reacts to the Enter, a person types a key
    // into this pane, then into another pane, then this pane starts working.
    let mut receiver = state.agent_events.subscribe();
    let bus = Arc::clone(&state.agent_events);
    let person = tokio::spawn(async move {
        let idle = receiver.recv().await.expect("the Idle reading");
        assert_eq!(idle.session_id, "deliver-keystroke");
        agent_control_service::note_raw_write(&bus, "deliver-keystroke", b"k");
        for _ in 0..64 {
            agent_control_service::note_raw_write(&bus, "deliver-keystroke-other", b"k");
        }
        bus.publish(draft("deliver-keystroke", AgentControlState::Working));
    });

    let report = deliver_one(&state, session_id, "sv-goal-r1-d8")
        .await
        .expect("typed");
    person.await.expect("the person typing");
    assert_eq!(
        report,
        DeliveryReport::Accepted {
            request_id: "sv-goal-r1-d8".into(),
            session_id: session_id.into(),
            code: FOREIGN_INPUT.into(),
        },
        "typing elsewhere never erases this pane's keystroke"
    );
    assert_one_submit(&backend);
}
