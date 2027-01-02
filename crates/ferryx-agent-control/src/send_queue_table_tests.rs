//! Every condition that holds a queued message, crossed with the event that should end it being
//! missed, late, duplicated, or coming from before a handover, an extension reload or a Stop
//! (`.omo/evidence/sps-fix3-queue.md`, "Every condition that can hold a message").
//!
//! The hub hands a supervisor message to its pane as a `ScheduledSend` (`AfterTurn`), so every row
//! here goes through the real queue step ([`SendQueueWorker::run`]: its edges, its timer, its drain)
//! and the real readiness decision ([`delivery::pane_verdict`] over an [`AgentEventBus`]). Only the
//! pane is fake ([`Pane`]): what its screen shows, whether its transcript can be read and shows a
//! turn open, whether its process lives, and what reaches the bus from it. Time is tokio's paused
//! clock, which the bus and the worker read too; it moves only when every task (and every blocking
//! store call) is idle, so nothing here depends on how fast a machine is.
//!
//! Expected for every row, by [`BOUND`] after the last event the row plays: the message is typed
//! exactly once into an idle pane, or it is not typed and its row names why (a reason that is true of
//! the pane, or a failure). Never twice, and never while the screen shows a trust, login, update,
//! question or approval screen, or a turn that streams, runs a tool, compacts or retries.

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use parking_lot::Mutex;

use crate::delivery;
use crate::events::{AgentEventBus, ObservationDraft};
use crate::outcome::SentReceipt;
use crate::send_queue::{
    DispatchOutcome, QueueReason, QueuedSend, SendDispatcher, SendQueueStore, SendQueueWorker,
    SendStatus, SESSION_EXITED,
};
use crate::{AgentControlState, AgentStateSource, AgentTier, ScheduledSendPayload, SendMode};
use ferryx_daemon_client::remote::machine_protocol::MutationFailedEvent;
use ferryx_remote_core::companion_state::CompanionStateStore;

const PANE: &str = "pane-table";

/// The longest a row may wait after its last event before it is typed or names why it is not:
/// the longer of the re-derivation bound and the unrecognised-screen bound, plus the queue's
/// timer margin.
const BOUND: Duration = Duration::from_secs(31);

/// How long a turn runs before the row's condition is played: well past the observer's settle
/// horizon, as a real turn is.
const TURN: Duration = Duration::from_secs(10);

/// What the pane's screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    /// The agent's empty input prompt.
    Idle,
    Streaming,
    Tool,
    Compacting,
    Retrying,
    Trust,
    Login,
    Update,
    Question,
    Approval,
    /// Nothing the agent's manifest recognises.
    Unknown,
}

impl Screen {
    /// The reading the observer derives from this screen.
    fn reading(self) -> (AgentControlState, Option<&'static str>) {
        match self {
            Self::Idle => (AgentControlState::Idle, None),
            Self::Streaming | Self::Tool | Self::Compacting | Self::Retrying => {
                (AgentControlState::Working, None)
            }
            Self::Question => (AgentControlState::Blocked, Some("question-1")),
            Self::Approval => (AgentControlState::Blocked, Some("approval-1")),
            Self::Trust | Self::Login | Self::Update | Self::Unknown => {
                (AgentControlState::Unknown, None)
            }
        }
    }
}

/// What reaches the bus from the observer's screen reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Observer {
    /// Every screen change: an agent that does not report its own state.
    Everything,
    /// Only open prompts: an agent whose own reports carry its state.
    PromptsOnly,
    /// Nothing: the observer missed the change.
    Nothing,
}

/// What the agent's transcript says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transcript {
    /// Its last turn ended.
    Over,
    /// A turn is open in it.
    Open,
    /// It cannot be read.
    Unreadable,
}

/// One keystroke batch the queue typed: the request and what the pane showed at that moment.
#[derive(Debug, Clone)]
struct Typed {
    request_id: String,
    screen: Screen,
    transcript: Transcript,
}

/// The fake pane host: the pane's screen, transcript and process, and what it lets reach the bus.
struct Pane {
    bus: Arc<AgentEventBus>,
    screen: Mutex<Screen>,
    transcript: Mutex<Transcript>,
    alive: AtomicBool,
    occupant: Mutex<delivery::PaneOccupant>,
    draft: Mutex<Option<QueueReason>>,
    /// The agent's state extension publishes its own state.
    reporter: AtomicBool,
    /// The observer's last published reading showed a prompt: its closing is published too.
    prompt_shown: AtomicBool,
    observer: Mutex<Observer>,
    typed: Mutex<Vec<Typed>>,
    /// The agent type the daemon's session records name (the gateway's `session_agent_type`).
    registry: Mutex<Option<String>>,
}

impl Pane {
    fn provider(&self, state: AgentControlState) {
        self.bus
            .publish(draft(state, AgentStateSource::Provider, None));
    }

    /// The screen changes to `screen`; the observer publishes it when it is running.
    fn show(&self, screen: Screen) {
        *self.screen.lock() = screen;
        let (state, prompt) = screen.reading();
        let publishes = match *self.observer.lock() {
            Observer::Everything => true,
            Observer::PromptsOnly => prompt.is_some() || self.prompt_shown.load(SeqCst),
            Observer::Nothing => false,
        };
        if publishes {
            self.prompt_shown.store(prompt.is_some(), SeqCst);
            self.bus
                .publish(draft(state, AgentStateSource::Screen, prompt));
        }
    }

    /// The agent takes typed text: the transcript opens a turn, the screen streams, and the
    /// extension (when it still runs) reports working.
    fn take_turn(&self) {
        *self.transcript.lock() = Transcript::Open;
        self.show(Screen::Streaming);
        if self.reporter.load(SeqCst) {
            self.provider(AgentControlState::Working);
        }
    }

    /// The turn ends: the transcript closes it and the screen shows the prompt. `report` says the
    /// extension's idle report reaches this daemon.
    fn end_turn(&self, report: bool) {
        *self.transcript.lock() = Transcript::Over;
        self.show(Screen::Idle);
        if report && self.reporter.load(SeqCst) {
            self.provider(AgentControlState::Idle);
        }
    }

    /// The gateway's turn judgement read the transcript of `request_id`'s turn over and told the bus
    /// (`agent_control_turns`: `note_turn_over` for a working report, `note_input_answered`).
    fn transcript_read(&self, request_id: &str) {
        if let Some(latest) = self.bus.latest(PANE) {
            self.bus.note_turn_over(&latest);
        }
        self.bus.note_input_answered(PANE, request_id);
    }

    /// The gateway can locate the transcript: it knows the agent type and the conversation.
    fn transcript_known(&self, session_id: &str) -> bool {
        self.registry.lock().is_some() && self.bus.provider_session_id(session_id).is_some()
    }

    /// A person types keys into the pane by hand (raw input, no request).
    fn keys_by_hand(&self) {
        self.bus.note_input(PANE, None);
    }
}

fn draft(
    state: AgentControlState,
    source: AgentStateSource,
    prompt: Option<&str>,
) -> ObservationDraft {
    ObservationDraft {
        session_id: PANE.into(),
        state,
        state_source: source,
        tier: if source == AgentStateSource::Provider {
            AgentTier::Native
        } else {
            AgentTier::Screen
        },
        prompt_id: prompt.map(str::to_string),
        kind: prompt.map(|_| "question".to_string()),
        screen_revision: Some(format!("{state:?}:{prompt:?}")),
        workspace_id: None,
        outcome: None,
        interrupted: false,
        lease_expires_at_ms: None,
    }
}

impl SendDispatcher for Pane {
    fn deliver(&self, row: QueuedSend) -> BoxFuture<'static, DispatchOutcome> {
        // The per-pane input writer marks the input right before its bytes go out.
        self.bus.note_input(&row.session_id, Some(&row.request_id));
        self.typed.lock().push(Typed {
            request_id: row.request_id.clone(),
            screen: *self.screen.lock(),
            transcript: *self.transcript.lock(),
        });
        let receipt = SentReceipt {
            request_id: row.request_id.clone(),
            session_id: Some(row.session_id.clone()),
            run_id: None,
        };
        Box::pin(async move { DispatchOutcome::Delivered(receipt) })
    }

    fn interrupt(
        &self,
        _session_id: String,
        _request_id: String,
    ) -> BoxFuture<'static, std::result::Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn draft_hold(&self, _session_id: &str) -> Option<QueueReason> {
        *self.draft.lock()
    }

    fn alive(&self, _session_id: String) -> BoxFuture<'static, bool> {
        let alive = self.alive.load(SeqCst);
        Box::pin(async move { alive })
    }

    fn occupant(&self, _session_id: &str, _named_registry: Option<&str>) -> delivery::PaneOccupant {
        self.occupant.lock().clone()
    }

    fn mutation_failed(&self, _event: MutationFailedEvent) {}

    /// The transcript shows a turn still open (the gateway: its newest work record is not a final
    /// text).
    fn turn_open(&self, session_id: String) -> BoxFuture<'static, bool> {
        let open =
            self.transcript_known(&session_id) && *self.transcript.lock() == Transcript::Open;
        Box::pin(async move { open })
    }

    /// The pane's own evidence, judged as the gateway's `rederive_busy` judges it: the agent holds
    /// the pane, its transcript can be read, and its newest turn is over.
    fn rederive_busy(&self, session_id: String) -> BoxFuture<'static, delivery::Rederived> {
        let bus = &self.bus;
        let prompt = bus.latest(&session_id).is_some_and(|reading| {
            reading.prompt_id.is_some() || reading.state == AgentControlState::Blocked
        });
        let judged =
            if !delivery::busy_past_bound(bus, &session_id) || bus.latest(&session_id).is_none() {
                delivery::Rederived::Held
            } else if prompt && self.screen.lock().reading().1.is_some() {
                delivery::Rederived::Held
            } else if !matches!(
                delivery::pane_verdict(bus, &session_id, &self.occupant.lock().clone()),
                delivery::PaneVerdict::Agent { .. }
            ) {
                delivery::Rederived::Held
            } else {
                let transcript = if self.transcript_known(&session_id) {
                    *self.transcript.lock()
                } else {
                    Transcript::Unreadable
                };
                // No transcript: the screen decides, through the same function the gateway calls.
                let read = match *self.screen.lock() {
                    Screen::Idle => delivery::ScreenRead::Idle,
                    Screen::Streaming | Screen::Tool | Screen::Compacting | Screen::Retrying => {
                        delivery::ScreenRead::Busy
                    }
                    Screen::Question | Screen::Approval => delivery::ScreenRead::Prompt,
                    Screen::Trust | Screen::Login | Screen::Update | Screen::Unknown => {
                        delivery::ScreenRead::Unknown
                    }
                };
                let by_screen = match delivery::rederive_by_screen(read) {
                    delivery::Rederived::Ready => Transcript::Over,
                    delivery::Rederived::Held => Transcript::Open,
                    delivery::Rederived::Unreadable => Transcript::Unreadable,
                };
                let judged_by = if transcript == Transcript::Unreadable {
                    by_screen
                } else {
                    transcript
                };
                match judged_by {
                    Transcript::Unreadable => delivery::Rederived::Unreadable,
                    Transcript::Open => delivery::Rederived::Held,
                    Transcript::Over => {
                        if let Some(reading) = bus
                            .latest(&session_id)
                            .filter(|reading| !prompt && reading.state != AgentControlState::Idle)
                        {
                            bus.note_turn_over(&reading);
                        }
                        if prompt {
                            bus.close_prompt(&session_id);
                        }
                        if let Some((mark, _)) = bus.input_awaiting(&session_id) {
                            bus.settle_input(&session_id, mark);
                        }
                        delivery::Rederived::Ready
                    }
                }
            };
        Box::pin(async move { judged })
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    worker: Arc<SendQueueWorker>,
    pane: Arc<Pane>,
    /// What went wrong while the row played, before its end state is judged.
    problems: Mutex<Vec<String>>,
}

impl Rig {
    /// A pane whose agent reports its own state and was last read idle.
    fn new() -> Self {
        let start = tokio::time::Instant::now();
        let epoch_ms: i64 = 1_700_000_000_000;
        let bus_clock =
            move || epoch_ms + i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX);
        let bus = Arc::new(AgentEventBus::with_clock(256, Box::new(bus_clock)));
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            CompanionStateStore::open(dir.path().join("team-machine-state.v1.json")).unwrap(),
        );
        let pane = Arc::new(Pane {
            bus: Arc::clone(&bus),
            screen: Mutex::new(Screen::Idle),
            transcript: Mutex::new(Transcript::Over),
            alive: AtomicBool::new(true),
            occupant: Mutex::new(delivery::PaneOccupant::Agent {
                registry: "maho".into(),
                reported: true,
            }),
            draft: Mutex::new(None),
            reporter: AtomicBool::new(true),
            prompt_shown: AtomicBool::new(false),
            observer: Mutex::new(Observer::PromptsOnly),
            typed: Mutex::new(Vec::new()),
            registry: Mutex::new(Some("maho".into())),
        });
        // A running agent has named its conversation; rows that lose it say so.
        bus.set_provider_session_id(PANE, Some("conv-1"));
        let worker_clock = move || u64::try_from(bus_clock()).unwrap_or(0);
        let worker = SendQueueWorker::new(
            SendQueueStore::new(store),
            None,
            Arc::clone(&bus),
            Arc::clone(&pane) as Arc<dyn SendDispatcher>,
            Arc::new(worker_clock),
        );
        Self {
            _dir: dir,
            worker,
            pane,
            problems: Mutex::new(Vec::new()),
        }
    }

    fn expect(&self, holds: bool, problem: &str) {
        if !holds {
            self.problems.lock().push(problem.to_string());
        }
    }

    /// An agent that does not report its own state: the observer reads its screen.
    fn unreported(&self, registry: &str) {
        *self.pane.occupant.lock() = delivery::PaneOccupant::Agent {
            registry: registry.into(),
            reported: false,
        };
        *self.pane.observer.lock() = Observer::Everything;
        self.pane.bus.note_agent(PANE, false, false);
        let screen = *self.pane.screen.lock();
        self.pane.show(screen);
    }

    /// Starts the worker loop on a pane that was read idle from its own report.
    async fn start(&self) {
        self.pane.provider(AgentControlState::Idle);
        self.pane.show(Screen::Idle);
        delivery::pane_verdict(&self.pane.bus, PANE, &self.pane.occupant.lock().clone());
        tokio::spawn(Arc::clone(&self.worker).run());
        settle().await;
    }

    async fn submit(&self, request_id: &str) {
        self.submit_for(request_id, None).await;
    }

    async fn submit_for(&self, request_id: &str, conversation: Option<&str>) {
        self.worker
            .submit(
                ScheduledSendPayload {
                    request_id: request_id.into(),
                    session_id: PANE.into(),
                    text: format!("message {request_id}"),
                    mode: SendMode::AfterTurn,
                    expected_conversation_id: conversation.map(str::to_string),
                    receipt: false,
                },
                None,
            )
            .await
            .expect("the queue takes the message");
        settle().await;
    }

    fn status(&self, request_id: &str) -> SendStatus {
        self.worker
            .store()
            .get(request_id)
            .unwrap()
            .expect("the row")
            .status
    }

    fn typed(&self, request_id: &str) -> Vec<Typed> {
        self.pane
            .typed
            .lock()
            .iter()
            .filter(|typed| typed.request_id == request_id)
            .cloned()
            .collect()
    }

    /// Types `request_id` on an idle pane and lets the agent take it: the start of every row whose
    /// condition follows a typed message.
    async fn typed_and_taken(&self, request_id: &str) {
        self.submit(request_id).await;
        self.expect(
            self.typed(request_id).len() == 1,
            &format!("{request_id} was not typed on an idle pane"),
        );
        self.pane.take_turn();
        pass(TURN).await;
    }
}

/// Lets every task that can run at this instant run: the paused clock moves only when all are idle.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

/// Moves the paused clock on by `span`, firing every timer due on the way.
async fn pass(span: Duration) {
    tokio::time::sleep(span).await;
}

/// What a row must end in.
#[derive(Debug, Clone, Copy)]
enum Want {
    /// Typed exactly once, into an idle pane with no turn open.
    Typed,
    /// Not typed; the row waits naming one of these reasons.
    Held(&'static [QueueReason]),
    /// Not typed; the row failed with this code.
    Failed(&'static str),
}

#[derive(Debug, Clone, Copy)]
enum Case {
    BusyIdleReportMissedTranscriptRead,
    BusyIdleReportMissedTranscriptNotRead,
    BusyReporterReloadedStaleIdle,
    BusyIdleReportLate,
    BusyIdleReportDuplicated,
    BusySlashCommandByHand,
    BusyTextByHandNoEnter,
    BusyStaleIdleBeforeHandover,
    BusyIdleMissedAfterStop,
    BusyTruly(Screen),
    BootFirstIdleMissedQuietScreen,
    BootHandoverUnknownNoStateTime,
    BootAsksFirst(Screen),
    PromptOpen(Screen),
    PromptCloseMissed,
    PromptApprovalTranscriptUnreadable,
    DraftClearedEdgeMissed,
    ExitedRemovalMissed,
    SuspendedResumeMissed,
    ReloadSilentUnknownScreenUnreadableTranscript,
    SlashCommandByHandConversationLost,
    LongTurnTranscriptUnreadable { screen_busy: bool },
    StaticBusyScreen,
    KeepsReportingWorkingUnknownScreen,
    AnswerThenReporterSilent,
    IdentityNamedLate,
    IdentityNeverNamed,
}

const BUSY: &[QueueReason] = &[QueueReason::AgentBusy];
const PROMPT: &[QueueReason] = &[QueueReason::PromptOpen];
const DRAFT: &[QueueReason] = &[
    QueueReason::HumanDraftPresent,
    QueueReason::HumanDraftUnknown,
];

/// Plays `case` up to its last event and names what it must end in by [`BOUND`] after it. The row
/// under test is always "next".
async fn play(rig: &Rig, case: Case) -> Want {
    let pane = &rig.pane;
    rig.start().await;
    match case {
        // The idle report of the turn before is lost; the gateway reads the transcript over.
        Case::BusyIdleReportMissedTranscriptRead => {
            rig.typed_and_taken("before").await;
            rig.submit("next").await;
            pane.end_turn(false);
            pane.transcript_read("before");
            Want::Typed
        }
        // The idle report is lost and nothing has read the transcript yet: the screen shows the
        // prompt and the transcript shows the turn over.
        Case::BusyIdleReportMissedTranscriptNotRead => {
            rig.typed_and_taken("before").await;
            rig.submit("next").await;
            pane.end_turn(false);
            Want::Typed
        }
        // The extension was reloaded before the message was typed: the newest provider reading is
        // the idle from before, and the reloaded copy publishes nothing.
        Case::BusyReporterReloadedStaleIdle => {
            pane.reporter.store(false, SeqCst);
            rig.typed_and_taken("before").await;
            rig.submit("next").await;
            pane.end_turn(false);
            Want::Typed
        }
        // The idle report comes, but only after the bound.
        Case::BusyIdleReportLate => {
            rig.typed_and_taken("before").await;
            rig.submit("next").await;
            pane.end_turn(false);
            pass(BOUND).await;
            rig.expect(
                rig.typed("next").len() == 1,
                "not typed within the bound before the late idle report",
            );
            pane.provider(AgentControlState::Idle);
            Want::Typed
        }
        // The idle report arrives twice; a second message queued behind must not ride the copy
        // into the turn the first one starts.
        Case::BusyIdleReportDuplicated => {
            rig.typed_and_taken("before").await;
            rig.submit("next").await;
            rig.submit("after").await;
            pane.end_turn(true);
            settle().await;
            pane.take_turn();
            pass(TURN).await;
            pane.provider(AgentControlState::Idle);
            settle().await;
            rig.expect(
                rig.typed("after").is_empty(),
                "a duplicated idle report typed the message behind into a running turn",
            );
            pane.end_turn(true);
            Want::Typed
        }
        // A person typed "/reload" into the idle pane by hand; the agent ran it without a turn
        // and its reloaded extension publishes nothing (sps-fix3 live, Fix3Gate).
        Case::BusySlashCommandByHand => {
            pane.keys_by_hand();
            pane.reporter.store(false, SeqCst);
            pane.show(Screen::Idle);
            rig.submit("next").await;
            Want::Typed
        }
        // A person typed text without Enter: it sits in the prompt.
        Case::BusyTextByHandNoEnter => {
            pane.keys_by_hand();
            *pane.draft.lock() = Some(QueueReason::HumanDraftPresent);
            rig.submit("next").await;
            Want::Held(DRAFT)
        }
        // A handover: the successor holds the predecessor's last report (idle) while the agent
        // already streams the turn it started; its idle report then goes to the predecessor.
        Case::BusyStaleIdleBeforeHandover => {
            pane.bus.note_adopted(PANE);
            *pane.transcript.lock() = Transcript::Open;
            pane.show(Screen::Streaming);
            rig.submit("next").await;
            rig.expect(
                rig.typed("next").is_empty(),
                "typed into the turn streaming over the handover",
            );
            pane.end_turn(false);
            Want::Typed
        }
        // Stop interrupted the turn; the extension's context went stale and reports nothing.
        Case::BusyIdleMissedAfterStop => {
            rig.typed_and_taken("before").await;
            rig.submit("next").await;
            pane.bus.note_interrupt(PANE);
            pane.reporter.store(false, SeqCst);
            pane.end_turn(false);
            Want::Typed
        }
        // A turn that truly runs: nothing is typed, and the row says so.
        Case::BusyTruly(screen) => {
            rig.typed_and_taken("before").await;
            pane.show(screen);
            rig.submit("next").await;
            Want::Held(BUSY)
        }
        // An agent without its own reports started; its first idle was read before its presence
        // was noted, and its quiet screen publishes nothing more.
        Case::BootFirstIdleMissedQuietScreen => {
            rig.unreported("codex");
            rig.submit("next").await;
            Want::Typed
        }
        // A pane a handover passed on reads unknown with no state time.
        Case::BootHandoverUnknownNoStateTime => {
            rig.unreported("maho");
            pane.show(Screen::Unknown);
            rig.submit("next").await;
            Want::Failed(delivery::SCREEN_UNRECOGNIZED)
        }
        // sps-fix3 live run 4 (ebb6782e4, 7 min): a /reload typed by hand into the idle pane; the
        // reloaded agent has not named its conversation to the bus, its reporter is silent, and the
        // screen shows the empty prompt.
        Case::SlashCommandByHandConversationLost => {
            pane.reporter.store(false, SeqCst);
            pane.keys_by_hand();
            pane.bus.set_provider_session_id(PANE, None);
            pane.show(Screen::Idle);
            rig.submit("next").await;
            Want::Typed
        }
        // A trust, login or update screen at start: never typed into.
        Case::BootAsksFirst(screen) => {
            rig.unreported("claude");
            pane.show(screen);
            rig.submit("next").await;
            Want::Failed(delivery::SCREEN_UNRECOGNIZED)
        }
        // A question or approval is open: never typed into.
        Case::PromptOpen(screen) => {
            rig.typed_and_taken("before").await;
            pane.show(screen);
            rig.submit("next").await;
            Want::Held(PROMPT)
        }
        // The question was answered and the turn ended, but the observer missed the screen change
        // and the extension's idle was lost.
        Case::PromptCloseMissed => {
            rig.typed_and_taken("before").await;
            pane.show(Screen::Question);
            rig.submit("next").await;
            *pane.observer.lock() = Observer::Nothing;
            pane.end_turn(false);
            Want::Typed
        }
        // An approval is open and the transcript cannot be read: never typed into.
        Case::PromptApprovalTranscriptUnreadable => {
            rig.typed_and_taken("before").await;
            pane.show(Screen::Approval);
            *pane.transcript.lock() = Transcript::Unreadable;
            rig.submit("next").await;
            Want::Held(PROMPT)
        }
        // The person sent or cleared the draft, but the draft edge was not reported.
        Case::DraftClearedEdgeMissed => {
            *pane.draft.lock() = Some(QueueReason::HumanDraftPresent);
            rig.submit("next").await;
            *pane.draft.lock() = None;
            Want::Typed
        }
        // The pane exited and its removal notice was lost.
        Case::ExitedRemovalMissed => {
            rig.typed_and_taken("before").await;
            rig.submit("next").await;
            pane.alive.store(false, SeqCst);
            *pane.occupant.lock() = delivery::PaneOccupant::Exited;
            Want::Failed(SESSION_EXITED)
        }
        // The pane was suspended and resumed; nothing told the queue it resumed.
        Case::SuspendedResumeMissed => {
            *pane.occupant.lock() = delivery::PaneOccupant::Suspended;
            rig.submit("next").await;
            *pane.occupant.lock() = delivery::PaneOccupant::Agent {
                registry: "maho".into(),
                reported: true,
            };
            Want::Typed
        }
        // After a reload nothing reports, the screen is unknown and the transcript unreadable: no
        // evidence of readiness at all.
        Case::ReloadSilentUnknownScreenUnreadableTranscript => {
            rig.typed_and_taken("before").await;
            pane.reporter.store(false, SeqCst);
            *pane.transcript.lock() = Transcript::Unreadable;
            pane.show(Screen::Unknown);
            rig.submit("next").await;
            Want::Failed(delivery::SCREEN_UNRECOGNIZED)
        }
        // A turn runs ten minutes with its transcript unreadable, shown by the screen streaming
        // (silent reporter) or by a fresh working report (screen unknown), then ends: the row
        // waits AGENT_BUSY, is never failed at the bound, and is typed once after the turn.
        Case::LongTurnTranscriptUnreadable { screen_busy } => {
            rig.typed_and_taken("before").await;
            *pane.transcript.lock() = Transcript::Unreadable;
            if screen_busy {
                pane.reporter.store(false, SeqCst);
                pane.show(Screen::Streaming);
            } else {
                pane.show(Screen::Unknown);
                pane.provider(AgentControlState::Working);
            }
            rig.submit("next").await;
            if !screen_busy {
                // Ruling 2026-12-30 (owner, via the coordinator): an unknown screen fails with the
                // reason after its bound; a working report alone does not hold the row.
                return Want::Failed(delivery::SCREEN_UNRECOGNIZED);
            }
            for minute in 1..=10 {
                pass(Duration::from_secs(60)).await;
                let status = rig.status("next");
                rig.expect(
                    rig.typed("next").is_empty()
                        && matches!(
                            status,
                            SendStatus::Queued {
                                reason: QueueReason::AgentBusy
                            }
                        ),
                    &format!("minute {minute} of the running turn: row {status:?}"),
                );
            }
            pane.end_turn(true);
            if !screen_busy {
                pane.provider(AgentControlState::Idle);
            }
            *pane.transcript.lock() = Transcript::Unreadable;
            Want::Typed
        }
        // A turn whose streaming screen does not change for five minutes, with no transcript and
        // a silent reporter: a busy screen holds even when it stays the same. Typed once after it
        // reads idle, never earlier.
        Case::StaticBusyScreen => {
            rig.typed_and_taken("before").await;
            pane.reporter.store(false, SeqCst);
            *pane.transcript.lock() = Transcript::Unreadable;
            pane.show(Screen::Streaming);
            rig.submit("next").await;
            for minute in 1..=5 {
                pass(Duration::from_secs(60)).await;
                let status = rig.status("next");
                rig.expect(
                    rig.typed("next").is_empty()
                        && matches!(
                            status,
                            SendStatus::Queued {
                                reason: QueueReason::AgentBusy
                            }
                        ),
                    &format!("minute {minute} of a static busy screen: row {status:?}"),
                );
            }
            pane.show(Screen::Idle);
            Want::Typed
        }
        // A turn on an unknown screen with no transcript whose agent keeps reporting working: a
        // report newer than the bound is a proven running turn and holds the row; its idle report
        // then types it once.
        Case::KeepsReportingWorkingUnknownScreen => {
            rig.typed_and_taken("before").await;
            *pane.transcript.lock() = Transcript::Unreadable;
            pane.show(Screen::Unknown);
            rig.submit("next").await;
            for tick in 1..=18 {
                pane.provider(AgentControlState::Working);
                pass(Duration::from_secs(10)).await;
                let status = rig.status("next");
                rig.expect(
                    rig.typed("next").is_empty()
                        && matches!(
                            status,
                            SendStatus::Queued {
                                reason: QueueReason::AgentBusy
                            }
                        ),
                    &format!(
                        "{} s into a turn that keeps reporting: row {status:?}",
                        tick * 10
                    ),
                );
            }
            pane.provider(AgentControlState::Idle);
            Want::Typed
        }
        // The question was answered with keys (the hub's "<row>-answer"), the turn went on and
        // ended, and the extension reported nothing after the answer.
        Case::AnswerThenReporterSilent => {
            rig.typed_and_taken("before").await;
            pane.show(Screen::Question);
            rig.submit("next").await;
            pane.reporter.store(false, SeqCst);
            pane.bus.note_answer_input(PANE, "before-answer");
            pane.show(Screen::Streaming);
            pass(TURN).await;
            pane.end_turn(false);
            Want::Typed
        }
        // The row expects a conversation its agent names only after it was queued.
        Case::IdentityNamedLate => {
            pane.bus.set_provider_session_id(PANE, None);
            rig.submit_for("next", Some("conv-1")).await;
            pass(Duration::from_secs(5)).await;
            pane.bus.set_provider_session_id(PANE, Some("conv-1"));
            Want::Typed
        }
        // The agent never names its conversation: the sender is told.
        Case::IdentityNeverNamed => {
            pane.bus.set_provider_session_id(PANE, None);
            rig.submit_for("next", Some("conv-1")).await;
            Want::Failed(crate::CONVERSATION_IDENTITY_UNKNOWN_CODE)
        }
    }
}

/// Every keystroke batch went into an idle pane with no turn open, and no request twice.
fn typing_violations(rig: &Rig) -> Vec<String> {
    let typed = rig.pane.typed.lock().clone();
    let mut violations = Vec::new();
    for (index, batch) in typed.iter().enumerate() {
        if !matches!(batch.screen, Screen::Idle | Screen::Unknown)
            || batch.transcript == Transcript::Open
        {
            violations.push(format!(
                "{} typed into {:?} with the transcript {:?}",
                batch.request_id, batch.screen, batch.transcript
            ));
        }
        if typed[..index]
            .iter()
            .any(|earlier| earlier.request_id == batch.request_id)
        {
            violations.push(format!("{} typed twice", batch.request_id));
        }
    }
    violations
}

fn verdict(rig: &Rig, want: Want) -> Option<String> {
    let mut problems = rig.problems.lock().clone();
    problems.extend(typing_violations(rig));
    let typed = rig.typed("next").len();
    let status = rig.status("next");
    match want {
        Want::Typed => {
            if typed != 1 || !matches!(status, SendStatus::Sent { .. }) {
                problems.push(format!("not typed once: typed {typed}x, row {status:?}"));
            }
        }
        Want::Held(reasons) => match status {
            SendStatus::Queued { reason } if typed == 0 && reasons.contains(&reason) => {}
            other => problems.push(format!(
                "want held {reasons:?}: typed {typed}x, row {other:?}"
            )),
        },
        Want::Failed(code) => match &status {
            SendStatus::Failed { code: got, .. } if typed == 0 && got == code => {}
            other => problems.push(format!("want failed {code}: typed {typed}x, row {other:?}")),
        },
    }
    (!problems.is_empty()).then(|| problems.join("; "))
}

async fn run_case(case: Case) -> Option<String> {
    let rig = Rig::new();
    let want = play(&rig, case).await;
    pass(BOUND).await;
    settle().await;
    verdict(&rig, want).map(|problem| format!("{case:?}: {problem}"))
}

const TABLE: &[Case] = &[
    Case::BusyIdleReportMissedTranscriptRead,
    Case::BusyIdleReportMissedTranscriptNotRead,
    Case::BusyReporterReloadedStaleIdle,
    Case::BusyIdleReportLate,
    Case::BusyIdleReportDuplicated,
    Case::BusySlashCommandByHand,
    Case::BusyTextByHandNoEnter,
    Case::BusyStaleIdleBeforeHandover,
    Case::BusyIdleMissedAfterStop,
    Case::BusyTruly(Screen::Streaming),
    Case::BusyTruly(Screen::Tool),
    Case::BusyTruly(Screen::Compacting),
    Case::BusyTruly(Screen::Retrying),
    Case::BootFirstIdleMissedQuietScreen,
    Case::BootHandoverUnknownNoStateTime,
    Case::BootAsksFirst(Screen::Trust),
    Case::BootAsksFirst(Screen::Login),
    Case::BootAsksFirst(Screen::Update),
    Case::PromptOpen(Screen::Question),
    Case::PromptOpen(Screen::Approval),
    Case::PromptCloseMissed,
    Case::PromptApprovalTranscriptUnreadable,
    Case::DraftClearedEdgeMissed,
    Case::ExitedRemovalMissed,
    Case::SuspendedResumeMissed,
    Case::ReloadSilentUnknownScreenUnreadableTranscript,
    Case::SlashCommandByHandConversationLost,
    Case::LongTurnTranscriptUnreadable { screen_busy: true },
    Case::LongTurnTranscriptUnreadable { screen_busy: false },
    Case::StaticBusyScreen,
    Case::KeepsReportingWorkingUnknownScreen,
    Case::AnswerThenReporterSilent,
    Case::IdentityNamedLate,
    Case::IdentityNeverNamed,
];

/// One rig per row, each on its own paused clock; every failing row is named, not only the first.
#[test]
fn every_hold_ends_typed_once_or_with_its_reason_within_the_bound() {
    let mut failures = Vec::new();
    for case in TABLE {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        if let Some(failure) = runtime.block_on(run_case(*case)) {
            failures.push(failure);
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} rows failed:\n{}",
        failures.len(),
        TABLE.len(),
        failures.join("\n")
    );
}

/// What the gateway can learn from the agent's transcript.
#[derive(Debug, Clone, Copy)]
enum Evidence {
    Readable,
    Unreadable,
    ConversationUnknown,
}

/// What the screen shows once the row's condition has played.
#[derive(Debug, Clone, Copy)]
enum Shown {
    Idle,
    Busy,
    Unknown,
}

/// The agent's state extension: never reported since the input, reported working and then went
/// quiet, or reports the truth.
#[derive(Debug, Clone, Copy)]
enum Reporter {
    Silent,
    Stale,
    Fresh,
}

/// One accepted message after input the agent ran (a raw /reload when the reporter is silent, a
/// typed message otherwise), in the evidence state `(evidence, shown, reporter)`. Busy is the
/// truth only when the screen shows it.
async fn play_state(rig: &Rig, evidence: Evidence, shown: Shown, reporter: Reporter) {
    let pane = &rig.pane;
    rig.start().await;
    match reporter {
        Reporter::Silent => {
            pane.reporter.store(false, SeqCst);
            pane.keys_by_hand();
            pane.show(Screen::Streaming);
            pass(TURN).await;
        }
        Reporter::Stale | Reporter::Fresh => rig.typed_and_taken("before").await,
    }
    rig.submit("next").await;
    let busy = matches!(shown, Shown::Busy);
    *pane.transcript.lock() = match evidence {
        Evidence::Unreadable => Transcript::Unreadable,
        Evidence::Readable | Evidence::ConversationUnknown if busy => Transcript::Open,
        Evidence::Readable | Evidence::ConversationUnknown => Transcript::Over,
    };
    if matches!(evidence, Evidence::ConversationUnknown) {
        pane.bus.set_provider_session_id(PANE, None);
    }
    match reporter {
        Reporter::Silent => {}
        Reporter::Stale => pane.reporter.store(false, SeqCst),
        Reporter::Fresh => pane.provider(if busy {
            AgentControlState::Working
        } else {
            AgentControlState::Idle
        }),
    }
    pane.show(match shown {
        Shown::Idle => Screen::Idle,
        Shown::Busy => Screen::Streaming,
        Shown::Unknown => Screen::Unknown,
    });
}

/// The coordinator's ruling for every state, judged by the bound after the state played:
/// - the screen reads idle: the screen wins, typed once;
/// - the screen reads busy: held AGENT_BUSY; once the turn ends, typed once within a bound;
/// - the screen is unknown with no readable transcript and no fresh report: failed
///   SCREEN_UNRECOGNIZED by the bound, never typed;
/// - the screen is unknown with a readable transcript or a fresh report: typed once or failed.
async fn judge_state(
    rig: &Rig,
    evidence: Evidence,
    shown: Shown,
    reporter: Reporter,
) -> Vec<String> {
    let pane = &rig.pane;
    let mut problems = Vec::new();
    let typed = |rig: &Rig| rig.typed("next").len();
    match shown {
        Shown::Idle => {
            if typed(rig) != 1 || !matches!(rig.status("next"), SendStatus::Sent { .. }) {
                problems.push(format!(
                    "idle screen: not typed once: {:?}",
                    rig.status("next")
                ));
            }
        }
        Shown::Busy => {
            let status = rig.status("next");
            if typed(rig) != 0
                || !matches!(
                    status,
                    SendStatus::Queued {
                        reason: QueueReason::AgentBusy
                    }
                )
            {
                problems.push(format!("busy screen: must wait AGENT_BUSY: {status:?}"));
            }
            if !matches!(evidence, Evidence::Unreadable) {
                *pane.transcript.lock() = Transcript::Over;
            }
            pane.show(Screen::Idle);
            if matches!(reporter, Reporter::Fresh) {
                pane.provider(AgentControlState::Idle);
            }
            pass(BOUND).await;
            settle().await;
            if typed(rig) != 1 || !matches!(rig.status("next"), SendStatus::Sent { .. }) {
                problems.push(format!(
                    "turn ended: not typed once within a bound: {:?}",
                    rig.status("next")
                ));
            }
        }
        Shown::Unknown
            if matches!(evidence, Evidence::Readable) || matches!(reporter, Reporter::Fresh) =>
        {
            match rig.status("next") {
                SendStatus::Sent { .. } if typed(rig) == 1 => {}
                SendStatus::Failed { .. } if typed(rig) == 0 => {}
                other => problems.push(format!("neither typed nor failed: {other:?}")),
            }
        }
        Shown::Unknown => match rig.status("next") {
            SendStatus::Failed { code, .. }
                if typed(rig) == 0 && code == delivery::SCREEN_UNRECOGNIZED => {}
            other => problems.push(format!(
                "unknown screen: not failed SCREEN_UNRECOGNIZED by the bound: {other:?}"
            )),
        },
    }
    problems
}

/// Every evidence state, not only the rows above, judged by the coordinator's ruling
/// ([`judge_state`]): no accepted message waits for ever.
#[test]
fn no_accepted_message_outlives_the_bound_in_any_evidence_state() {
    let mut failures = Vec::new();
    let mut states = 0;
    for evidence in [
        Evidence::Readable,
        Evidence::Unreadable,
        Evidence::ConversationUnknown,
    ] {
        for shown in [Shown::Idle, Shown::Busy, Shown::Unknown] {
            for reporter in [Reporter::Silent, Reporter::Stale, Reporter::Fresh] {
                states += 1;
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .start_paused(true)
                    .build()
                    .unwrap();
                let failure = runtime.block_on(async {
                    let rig = Rig::new();
                    play_state(&rig, evidence, shown, reporter).await;
                    pass(BOUND).await;
                    settle().await;
                    let mut problems = rig.problems.lock().clone();
                    problems.extend(judge_state(&rig, evidence, shown, reporter).await);
                    problems.extend(typing_violations(&rig));
                    (!problems.is_empty()).then(|| {
                        format!(
                            "{evidence:?} x {shown:?} x {reporter:?}: {}",
                            problems.join("; ")
                        )
                    })
                });
                failures.extend(failure);
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {states} evidence states failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
