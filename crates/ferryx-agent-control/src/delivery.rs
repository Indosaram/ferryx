//! Confirmed send: a supervisor instruction counts as delivered only when the observer sees the
//! pane start a turn after the bytes were accepted.
//!
//! `AgentControlOp::Send` ends at `DeliveryStage::Accepted`: the writer took the bytes. That is
//! not the agent having started. [`send_confirmed`] takes the observer cursor BEFORE the send,
//! runs the existing Send handler once, then waits on the observer log for a reading of the same
//! session, newer than the cursor, that is Working, Blocked, or carries a prompt. Nothing here
//! ever sends twice: an unconfirmed send is `Uncertain`, and the caller must not resend it.
//!
//! A pane that was already Working or Blocked before the send needs more: its next Working
//! reading proves nothing about this send, so the reading must also carry a screen revision
//! different from the pre-send one (see [`PreSend`]).

use std::sync::Arc;
use std::time::Duration;

pub use ferryx_agent_control_proto::delivery::{
    observe_deadline, parse_turn_start_ms, turn_start_deadline, PANE_READY_WAIT,
    TURN_START_DEFAULT_MS, TURN_START_ENV, TURN_START_MAX_MS, TURN_START_MIN_MS,
};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use super::events::{self, AgentEventBus, AgentObservation, AgentReplay, WaitHit};
use super::{
    classify_exit_without_report, AgentControlOp, AgentControlState, ChildExitContext,
    ExitWithoutReportReason,
};
use ferryx_foundation::scoped_contracts::{ScopeError, ScopeErrorCode};

/// Code for a delivery refused before typing because the pane was not ready.
pub use ferryx_hub_proto::agent_control::PANE_NOT_READY;

/// The daemon-side delivery backend used by [`send_confirmed`] and [`deliver`].
#[async_trait::async_trait]
pub trait AgentDeliveryBackend: Send + Sync {
    /// This daemon's observer event bus.
    fn agent_events(&self) -> Arc<AgentEventBus>;

    /// Execute one agent-control operation (used by [`send_confirmed`] for `AgentControlOp::Send`).
    async fn handle(&self, op: AgentControlOp) -> Result<(), ScopeError>;

    /// Type `text` once into `session_id` through the per-pane ordered input queue.
    async fn send_text(
        &self,
        session_id: String,
        text: String,
        request_id: Option<String>,
        authorize: Option<Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync>>,
        mode: TypingMode,
    ) -> Result<(), ScopeError>;
}

/// Code for an accepted send whose turn start was never observed.
pub const TURN_NOT_OBSERVED: &str = "TURN_NOT_OBSERVED";

/// What a confirmed send learned. Variant names mirror the hub-side `SendOutcome`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// The pane went Working or Blocked, or showed a prompt, after the send.
    Started,
    /// The bytes may have reached the pane but no turn start was seen. Never resend.
    Uncertain { code: String },
    /// The send was refused; the handler typed nothing.
    Refused { code: String },
}

/// The wire string of a scope code (SCREAMING_SNAKE_CASE, with the explicit
/// `OPERATION_OUTCOME_UNKNOWN` rename).
fn wire_code(code: ScopeErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{code:?}"))
}

fn refusal_outcome(error: &ScopeError) -> SendOutcome {
    let code = wire_code(error.code);
    if error.code == ScopeErrorCode::OperationOutcomeUnknown
        || ferryx_remote_chat::types::reference_is_outcome_unknown(&code)
    {
        SendOutcome::Uncertain { code }
    } else {
        SendOutcome::Refused { code }
    }
}

/// The pane's state as recorded just before the send.
///
/// When the latest pre-send reading was already Working or Blocked, `busy_revision` holds its
/// screen revision and a turn start additionally needs a reading whose screen revision differs
/// from it (on top of `sequence > cursor`). An idle or unknown pane needs only the newer
/// Working/Blocked/prompt reading.
#[derive(Debug, Clone, Default)]
struct PreSend {
    busy_revision: Option<Option<String>>,
}

impl PreSend {
    fn of(bus: &AgentEventBus, session_id: &str) -> Self {
        let busy_revision = bus
            .latest(session_id)
            .filter(|observation| {
                matches!(
                    observation.state,
                    AgentControlState::Working | AgentControlState::Blocked
                )
            })
            .map(|observation| observation.screen_revision);
        Self { busy_revision }
    }

    fn screen_moved(&self, observation: &AgentObservation) -> bool {
        match &self.busy_revision {
            Some(before) => observation.screen_revision != *before,
            None => true,
        }
    }
}

fn starts_turn(
    observation: &AgentObservation,
    session_id: &str,
    cursor: u64,
    pre: &PreSend,
) -> bool {
    observation.session_id == session_id
        && observation.sequence > cursor
        && (matches!(
            observation.state,
            AgentControlState::Working | AgentControlState::Blocked
        ) || observation.prompt_id.is_some())
        && pre.screen_moved(observation)
}

/// Newest sequence issued or logged ([`AgentEventBus::head`]). Not the log revision alone: a
/// reading can hold its sequence before it is logged, and must not count as newer than a cursor
/// taken before the send.
fn cursor_now(bus: &AgentEventBus) -> u64 {
    bus.head()
}

/// Whether any reading still in the log after `cursor` starts a turn for `session_id`.
///
/// `wait_for` hands back only the newest matching reading, so a Working that an Idle followed
/// before the wait looked would otherwise be skipped.
fn started_in_log(bus: &AgentEventBus, session_id: &str, cursor: u64, pre: &PreSend) -> bool {
    match bus.replay(cursor) {
        AgentReplay::Events { events, .. } => events
            .iter()
            .any(|observation| starts_turn(observation, session_id, cursor, pre)),
        AgentReplay::Gap { snapshot, .. } => snapshot
            .iter()
            .any(|observation| starts_turn(observation, session_id, cursor, pre)),
    }
}

/// Send `text` once through the existing Send handler, then wait up to `deadline` for the pane
/// to start a turn. Never retries the send.
pub async fn send_confirmed<B: AgentDeliveryBackend + ?Sized>(
    backend: &B,
    session_id: &str,
    text: String,
    request_id: String,
    deadline: Duration,
) -> SendOutcome {
    let bus = backend.agent_events();
    // Before the send, so a reading the send causes is always newer than the cursor.
    let mut cursor = cursor_now(&bus);
    let pre = PreSend::of(&bus, session_id);
    let op = AgentControlOp::Send {
        session_id: session_id.to_string(),
        text,
        request_id: Some(request_id),
        expected_conversation_id: None,
            receipt: false,
        };
    if let Err(error) = backend.handle(op).await {
        return refusal_outcome(&error);
    }

    let until = tokio::time::Instant::now() + deadline;
    loop {
        let remaining = until.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match events::wait_for(&bus, session_id, "any", cursor, None, remaining).await {
            None => break,
            Some(WaitHit::Observation(observation)) => {
                if starts_turn(&observation, session_id, cursor, &pre)
                    || started_in_log(&bus, session_id, cursor, &pre)
                {
                    return SendOutcome::Started;
                }
                cursor = cursor.max(observation.sequence);
            }
            Some(WaitHit::Gap {
                snapshot,
                after_sequence,
            }) => {
                // The cursor fell out of the log. The latest reading per session still counts
                // when it is newer than the cursor; otherwise keep waiting from the log head.
                if snapshot
                    .iter()
                    .any(|observation| starts_turn(observation, session_id, cursor, &pre))
                {
                    return SendOutcome::Started;
                }
                cursor = cursor.max(after_sequence);
            }
        }
    }
    SendOutcome::Uncertain {
        code: TURN_NOT_OBSERVED.to_string(),
    }
}

/// Code for a turn start that cannot be attributed to the delivered request: other input
/// reached the pane after the send's cursor (another request, a phone chat message, a person
/// typing), so the start may be theirs.
pub const FOREIGN_INPUT: &str = "FOREIGN_INPUT";

/// What a delivery learned once its bytes were typed. A refusal (nothing typed) and an
/// unknown outcome are errors of the send itself, exactly as for a plain send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "stage",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DeliveryReport {
    /// The pane started a turn that only this request can have caused. `run_id` names the
    /// observer reading that started it ([`ferryx_hub_proto::agent_control::pty_run_id`]).
    Started {
        request_id: String,
        session_id: String,
        run_id: String,
    },
    /// The bytes were typed but no start attributable to this request was seen. Never resend.
    Accepted {
        request_id: String,
        session_id: String,
        code: String,
    },
    /// Nothing was typed: the pane was not observed ready (idle, with no prompt) before the
    /// send, so its next turn start could not be attributed to this request.
    NotReady {
        request_id: String,
        session_id: String,
        code: String,
        /// What the pane was doing instead, in words (its latest reading). Absent from older
        /// daemons' replies.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

/// How long an input stays able to start a turn the observer has not published yet: the
/// observer's trailing debounce plus its quiet timer (`daemon::agent_observer::ObserverTiming`).
pub fn input_settle_horizon() -> Duration {
    let timing = crate::observer_timing::ObserverTiming::default();
    timing.debounce + timing.quiet
}

/// Whether the latest reading of `session_id` is idle with no prompt AND covers the newest
/// input that reached the pane: no turn is running, so the pane's next turn start can be
/// attributed to what is typed now. A pane without readings (a fresh pane still booting) is
/// not ready.
///
/// Readings trail the pane by the observer's debounce and quiet timer, so an idle reading
/// alone can be stale: input of another request (a phone chat message, an agent-control Send,
/// raw keys) written just before may have started a turn the observer has not published. The
/// pane counts as ready only when its idle reading was allocated after that input's mark and
/// the input is older than the observer's settle horizon
/// ([`AgentEventBus::input_observed`]). The send queue drains a pane on the edge into this state.
pub fn pane_ready(bus: &AgentEventBus, session_id: &str) -> bool {
    bus.latest(session_id).is_some_and(|observation| {
        // An agent that reports itself working while its transcript shows the turn over (only
        // background work goes on, [`AgentEventBus::note_turn_over`]) takes input as an idle one.
        reads_idle(bus, &observation)
            && bus.input_observed(session_id, observation.sequence, input_settle_horizon())
    })
}

/// Whether `reading` lets input in: idle with no prompt, or a working report of a turn whose
/// transcript shows it over while only background work goes on ([`AgentEventBus::note_turn_over`]).
pub fn reads_idle(bus: &AgentEventBus, reading: &AgentObservation) -> bool {
    reading.prompt_id.is_none()
        && (reading.state == AgentControlState::Idle || bus.turn_over_covers(reading))
}

/// Who holds a pane, as the daemon that owns it knows: the facts the typing gate needs besides
/// the observer's readings. The gateway gathers them (`typing_gate::occupant`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneOccupant {
    /// The pane's process ended or the pane was closed.
    Exited,
    /// The pane's process is stopped (suspended or hibernated): it reads no input.
    Suspended,
    /// No agent runs in the pane: a plain shell, or the shell an agent left.
    Shell,
    /// An agent runs in the pane. `reported` says its own hook or extension reported a state
    /// since it took the pane, which proves it finished starting.
    Agent { registry: String, reported: bool },
    /// The caller names the agent of a pane this host holds but cannot see an agent in (an agent
    /// run over SSH from the pane): it stands for that agent once the pane has been read at all.
    Named { registry: String },
    /// This host cannot see the pane (one it does not hold, or a host without a process table
    /// for it); only the readings decide, and a screen-only idle reading counts only once the
    /// screen has been quiet for [`UNVERIFIED_BOOT_QUIET`].
    Unverified,
    /// The daemon will resume this pane by itself (`resume_hold`): nothing runs in it yet.
    Resuming,
}

/// How long the screen of a pane this host cannot see must stay unchanged before a screen-only
/// idle reading lets text be typed: an agent that is still starting redraws.
pub const UNVERIFIED_BOOT_QUIET: Duration = Duration::from_secs(2);

/// Whether a pane this host cannot see may still be starting: its newest reading is an idle
/// screen whose last change (or, without one, the start of its idle state) lies within
/// [`UNVERIFIED_BOOT_QUIET`]. A reading with neither time, the agent's own report, and any
/// reading that is not idle are judged as before.
fn unverified_may_be_booting(latest: Option<&AgentObservation>, now_ms: i64) -> bool {
    let Some(reading) = latest else {
        return false;
    };
    if reading.state != AgentControlState::Idle
        || reading.state_source == crate::AgentStateSource::Provider
    {
        return false;
    }
    let quiet = i64::try_from(UNVERIFIED_BOOT_QUIET.as_millis()).unwrap_or(i64::MAX);
    reading
        .screen_changed_at_ms
        .or(reading.state_since_ms)
        .is_some_and(|changed| now_ms.saturating_sub(changed) < quiet)
}

/// Whether an agent that does not report its own state, and was not read idle after it took the
/// pane, has still settled: its newest reading is idle with no prompt, and neither its screen nor
/// the pane's occupant changed for [`UNVERIFIED_BOOT_QUIET`]. The observer publishes only changed
/// readings, so a quiet agent that went idle before its presence was noted (the presence feed
/// and the observer wake on the same agent state, in either order) is read no more; without this
/// it would be refused for good. An agent still starting redraws, which restarts the quiet time.
fn settled_since_presence(bus: &AgentEventBus, session_id: &str) -> bool {
    let Some(noted) = bus.unreported_agent_noted_ms(session_id) else {
        return false;
    };
    let Some(reading) = bus.latest(session_id) else {
        return false;
    };
    if reading.state != AgentControlState::Idle || reading.prompt_id.is_some() {
        return false;
    }
    let quiet = i64::try_from(UNVERIFIED_BOOT_QUIET.as_millis()).unwrap_or(i64::MAX);
    let changed = reading
        .screen_changed_at_ms
        .or(reading.state_since_ms)
        .map_or(noted, |changed| changed.max(noted));
    bus.lease_deadline(0).saturating_sub(changed) >= quiet
}

/// How long an agent's screen may read as nothing its manifest recognises (`AgentControlState::
/// Unknown` from the screen, no prompt) before a waiting message tells the owner so: the queue
/// row then names [`SCREEN_UNRECOGNIZED`] instead of a plain wait, and nothing is typed.
pub const UNRECOGNIZED_SCREEN_BOUND: Duration = Duration::from_secs(30);

/// When, by the bus clock, the newest reading of `session_id` became an unrecognised screen: Unknown,
/// read from the screen, with no prompt. `None` for any other reading.
fn unrecognized_since(bus: &AgentEventBus, session_id: &str) -> Option<i64> {
    let reading = bus.latest(session_id)?;
    if reading.state != AgentControlState::Unknown
        || reading.state_source == crate::AgentStateSource::Provider
        || reading.prompt_id.is_some()
    {
        return None;
    }
    // A pane a handover passed on reads unknown with no state time at all (sps-fix3-queue: its
    // agent's idle report went to the predecessor). Its wait is bounded from when this daemon
    // first saw the agent, so the owner is told instead of the message waiting for ever.
    reading
        .state_since_ms
        .or_else(|| bus.unreported_agent_noted_ms(session_id))
}

/// How long until the unrecognised screen of `session_id` reaches [`UNRECOGNIZED_SCREEN_BOUND`],
/// zero once it has; `None` when its screen is not unrecognised.
pub fn unrecognized_due_in(bus: &AgentEventBus, session_id: &str) -> Option<Duration> {
    let since = unrecognized_since(bus, session_id)?;
    let bound = i64::try_from(UNRECOGNIZED_SCREEN_BOUND.as_millis()).unwrap_or(i64::MAX);
    let left = since
        .saturating_add(bound)
        .saturating_sub(bus.lease_deadline(0));
    Some(Duration::from_millis(u64::try_from(left).unwrap_or(0)))
}

/// The one judgement of a pane that every path typing into it asks, under the pane's input step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneVerdict {
    Exited,
    Suspended,
    Shell,
    /// The agent's screen has shown nothing its manifest recognises for
    /// [`UNRECOGNIZED_SCREEN_BOUND`]: no queued text is typed into it blind, and the owner is told.
    Unrecognized {
        registry: Option<String>,
    },
    /// An agent took the pane and has not yet been seen idle: it accepts no input yet.
    Booting {
        registry: Option<String>,
    },
    Agent {
        registry: Option<String>,
        conversation: Option<String>,
        /// [`pane_ready`]: idle, no prompt, and the newest input settled.
        idle: bool,
        /// An open question, approval or menu. Judged apart from working/idle: an agent can
        /// report working while its permission menu is open, and a blocked pane with no card
        /// is still holding a prompt.
        prompt: Option<String>,
    },
}

/// How a send waits for its pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypingMode {
    /// A person's own send, or "Send now": typed while the agent works, as typing it would be.
    Explicit,
    /// Queued messages and automatic deliveries: typed only into an idle pane.
    WhenIdle,
}

/// Why the typing gate typed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateRefusal {
    Exited,
    Suspended,
    Shell,
    Booting,
    PromptOpen(String),
    Busy,
    Unrecognized,
}

/// How long waiting text may be held on a pane that reads busy (a working report, or an input
/// no reading has covered) before the pane's state is re-derived from its own evidence.
pub const REDERIVE_BOUND: Duration = Duration::from_secs(20);

/// What a pane's own evidence (agent transcript, open prompt, agent process) says about a pane
/// that has read busy for [`REDERIVE_BOUND`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rederived {
    /// Within the bound, or the evidence shows a turn running: the hold stands.
    Held,
    /// The newest turn is over with nothing typed after it and no prompt is open; the bus has
    /// been told, so the pane reads ready.
    Ready,
    /// Neither the transcript nor the screen can be read: the sender is told, nothing is guessed.
    /// (No transcript but a screen that keeps changing is `Held`; one quiet for the bound with no
    /// prompt on it is `Ready`.)
    Unreadable,
}

/// What the pane's screen reads at a re-derivation with no transcript to judge by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenRead {
    /// The screen classifier reads the agent idle and no prompt or dialog is open.
    Idle,
    /// The classifier reads it working (a spinner, a static tool line, a silent command).
    Busy,
    /// A question, approval or other dialog is open.
    Prompt,
    /// The screen cannot be read, or reads as nothing known.
    Unknown,
}

/// The re-derivation's decision when the transcript cannot be read: only a screen that
/// positively reads idle lets text in; a busy screen or an open prompt holds, quiet or not; an
/// unknown screen leaves nothing to judge by.
pub fn rederive_by_screen(read: ScreenRead) -> Rederived {
    match read {
        ScreenRead::Idle => Rederived::Ready,
        ScreenRead::Busy | ScreenRead::Prompt => Rederived::Held,
        ScreenRead::Unknown => Rederived::Unreadable,
    }
}

/// How long until `session_id` has read busy (or held a prompt) for [`REDERIVE_BOUND`]: its
/// newest uncovered input and, when it reports working or a prompt, that report both that old.
/// `None` when nothing was read.
pub fn rederive_due_in(bus: &AgentEventBus, session_id: &str) -> Option<Duration> {
    let reading = bus.latest(session_id)?;
    let input_left = bus
        .input_awaiting(session_id)
        .map_or(Duration::ZERO, |(_, at)| {
            REDERIVE_BOUND.saturating_sub(at.elapsed())
        });
    let report_left = if reading.state == AgentControlState::Idle && reading.prompt_id.is_none() {
        Duration::ZERO
    } else {
        let now = bus.lease_deadline(0);
        // A turn that keeps reporting is running: the newest of its reports counts.
        let since = reading
            .state_since_ms
            .into_iter()
            .chain(
                (reading.state_source == crate::AgentStateSource::Provider)
                    .then(|| bus.provider_reported_ms(session_id))
                    .flatten(),
            )
            .max()
            .unwrap_or(now);
        let age = now.saturating_sub(since);
        REDERIVE_BOUND.saturating_sub(Duration::from_millis(u64::try_from(age).unwrap_or(0)))
    };
    Some(input_left.max(report_left))
}

/// Whether `session_id` has read busy past [`REDERIVE_BOUND`] ([`rederive_due_in`] is zero).
pub fn busy_past_bound(bus: &AgentEventBus, session_id: &str) -> bool {
    rederive_due_in(bus, session_id) == Some(Duration::ZERO)
}

/// The `refusalCode` of a pane that was gone.
pub const PANE_EXITED: &str = "PANE_EXITED";
/// The `refusalCode` of a stopped pane.
pub const PANE_SUSPENDED: &str = "PANE_SUSPENDED";
/// The `refusalCode` of a pane with no agent in it.
pub const NO_AGENT: &str = "NO_AGENT";
/// The `refusalCode` of an agent that is still starting.
pub const AGENT_BOOTING: &str = "AGENT_BOOTING";
/// The `refusalCode` of a pane holding a prompt.
pub const PROMPT_OPEN: &str = "PROMPT_OPEN";
/// The `refusalCode` of a pane that is not idle.
pub const AGENT_BUSY: &str = "AGENT_BUSY";
/// The `refusalCode` of a pane whose screen Ferryx has not recognised for
/// [`UNRECOGNIZED_SCREEN_BOUND`].
pub const SCREEN_UNRECOGNIZED: &str = "SCREEN_UNRECOGNIZED";

impl GateRefusal {
    /// The machine-readable code a refusal carries in `details.refusalCode`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Exited => PANE_EXITED,
            Self::Suspended => PANE_SUSPENDED,
            Self::Shell => NO_AGENT,
            Self::Booting => AGENT_BOOTING,
            Self::PromptOpen(_) => PROMPT_OPEN,
            Self::Busy => AGENT_BUSY,
            Self::Unrecognized => SCREEN_UNRECOGNIZED,
        }
    }

    /// Whether the pane may take the send later as it is: a refusal that only waits.
    pub fn waits(&self) -> bool {
        matches!(
            self,
            Self::Suspended | Self::Booting | Self::PromptOpen(_) | Self::Busy | Self::Unrecognized
        )
    }

    pub fn message(&self) -> String {
        match self {
            Self::Exited => "the pane is gone; nothing was typed".into(),
            Self::Suspended => {
                "the pane is suspended and reads no input; resume it first. Nothing was typed"
                    .into()
            }
            Self::Shell => {
                "Chat input cannot be sent to a plain shell; start an agent first".into()
            }
            Self::Booting => "the agent is still starting; nothing was typed".into(),
            Self::PromptOpen(prompt) => {
                format!(
                    "the pane holds an open prompt ({prompt}); answer it first. Nothing was typed"
                )
            }
            Self::Busy => "the agent is working; nothing was typed".into(),
            Self::Unrecognized => format!(
                "the agent's screen has shown nothing Ferryx recognises as ready for input for {} s (an unknown dialog?); look at the pane. Nothing was typed",
                UNRECOGNIZED_SCREEN_BOUND.as_secs()
            ),
        }
    }

    /// The refusal as the error a send returns. Every one typed nothing.
    pub fn scope_error(&self) -> ScopeError {
        let code = match self {
            Self::Exited => ScopeErrorCode::NotFound,
            Self::Shell => ScopeErrorCode::Unsupported,
            Self::Suspended
            | Self::Booting
            | Self::PromptOpen(_)
            | Self::Busy
            | Self::Unrecognized => ScopeErrorCode::ControlConflict,
        };
        ScopeError {
            code,
            message: self.message(),
            retryable: self.waits(),
            // `noAgent` is the cause every chat client reads to say a message met a plain shell.
            details: match self {
                Self::Shell => {
                    serde_json::json!({ "refusalCode": self.code(), "cause": "noAgent" })
                }
                _ => serde_json::json!({ "refusalCode": self.code() }),
            },
        }
    }

    /// The refusal a send error carries, if the typing gate refused it.
    pub fn of_error(error: &ScopeError) -> Option<&'static str> {
        let code = error.details.get("refusalCode")?.as_str()?;
        [
            PANE_EXITED,
            PANE_SUSPENDED,
            NO_AGENT,
            AGENT_BOOTING,
            PROMPT_OPEN,
            AGENT_BUSY,
            SCREEN_UNRECOGNIZED,
        ]
        .into_iter()
        .find(|known| *known == code)
    }
}

impl PaneVerdict {
    /// Why a send in `mode` may not be typed into this pane now, or `None` when it may.
    pub fn refusal(&self, mode: TypingMode) -> Option<GateRefusal> {
        match self {
            Self::Exited => Some(GateRefusal::Exited),
            Self::Suspended => Some(GateRefusal::Suspended),
            Self::Shell => Some(GateRefusal::Shell),
            Self::Booting { .. } => Some(GateRefusal::Booting),
            // A person's own send is typed as typing it would be; only waiting text is held.
            Self::Unrecognized { .. } if mode == TypingMode::WhenIdle => {
                Some(GateRefusal::Unrecognized)
            }
            Self::Unrecognized { .. } => None,
            Self::Agent {
                prompt: Some(prompt),
                ..
            } => Some(GateRefusal::PromptOpen(prompt.clone())),
            Self::Agent { idle: false, .. } if mode == TypingMode::WhenIdle => {
                Some(GateRefusal::Busy)
            }
            Self::Agent { .. } => None,
        }
    }
}

/// The pane verdict of `session_id`: the daemon's `occupant` facts, then the observer's readings.
pub fn pane_verdict(bus: &AgentEventBus, session_id: &str, occupant: &PaneOccupant) -> PaneVerdict {
    let overdue = || unrecognized_due_in(bus, session_id).is_some_and(|left| left.is_zero());
    let registry = match occupant {
        PaneOccupant::Exited => return PaneVerdict::Exited,
        PaneOccupant::Suspended => return PaneVerdict::Suspended,
        PaneOccupant::Shell => {
            bus.note_agent(session_id, false, false);
            return PaneVerdict::Shell;
        }
        PaneOccupant::Agent { registry, reported } => {
            bus.note_agent(session_id, true, *reported);
            if !*reported
                && !bus.agent_booted(session_id)
                && !settled_since_presence(bus, session_id)
            {
                let registry = Some(registry.clone());
                return if overdue() {
                    PaneVerdict::Unrecognized { registry }
                } else {
                    PaneVerdict::Booting { registry }
                };
            }
            Some(registry.clone())
        }
        PaneOccupant::Named { registry } => {
            if bus.latest(session_id).is_none() {
                return PaneVerdict::Booting {
                    registry: Some(registry.clone()),
                };
            }
            Some(registry.clone())
        }
        PaneOccupant::Resuming => return PaneVerdict::Booting { registry: None },
        PaneOccupant::Unverified => {
            // The bus stamps its readings with its own clock: their age is judged by the same one.
            if unverified_may_be_booting(bus.latest(session_id).as_ref(), bus.lease_deadline(0)) {
                return PaneVerdict::Booting { registry: None };
            }
            None
        }
    };
    if overdue() {
        return PaneVerdict::Unrecognized { registry };
    }
    PaneVerdict::Agent {
        registry,
        conversation: bus.provider_session_id(session_id),
        idle: pane_ready(bus, session_id),
        prompt: open_prompt(bus, session_id),
    }
}

/// The prompt open in `session_id`, whether its agent reads working or idle: the one question
/// the typing gate asks about prompts. Backed by the observer's newest reading (its prompt id, or
/// a blocked state with no card), which `classify_screen` derives from
/// `prompts_core::reference_open_prompt`; the gate's own screen read uses that function too.
pub fn open_prompt(bus: &AgentEventBus, session_id: &str) -> Option<String> {
    bus.latest(session_id).and_then(|reading| {
        reading.prompt_id.or_else(|| {
            (reading.state == AgentControlState::Blocked).then(|| "blocked".to_string())
        })
    })
}

/// Waits up to `deadline` for `session_id` to be observed ready. It subscribes before it reads
/// the latest reading, so a reading published in between is never missed, and it also wakes
/// when the newest input of the pane passes the observer's settle horizon.
pub async fn wait_until_ready(bus: &AgentEventBus, session_id: &str, deadline: Duration) -> bool {
    let mut receiver = bus.subscribe();
    let until = tokio::time::Instant::now() + deadline;
    loop {
        if pane_ready(bus, session_id) {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= until {
            return false;
        }
        let wake = bus
            .input_settles_at(session_id, input_settle_horizon())
            .filter(|at| *at > now)
            .map_or(until, |at| at.min(until));
        if let Ok(Err(broadcast::error::RecvError::Closed)) =
            tokio::time::timeout_at(wake, receiver.recv()).await
        {
            return pane_ready(bus, session_id);
        }
    }
}

fn not_ready(bus: &AgentEventBus, request_id: String, session_id: &str) -> DeliveryReport {
    DeliveryReport::NotReady {
        request_id,
        session_id: session_id.to_string(),
        code: ferryx_hub_proto::agent_control::PANE_NOT_READY.to_string(),
        message: Some(not_ready_message(bus.latest(session_id).as_ref())),
    }
}

/// Why a pane was not ready, from its latest reading: the words a refusal carries to the hub.
fn not_ready_message(latest: Option<&AgentObservation>) -> String {
    let Some(observation) = latest else {
        return "the pane has no observer reading yet (still starting)".to_string();
    };
    let state = serde_json::to_value(observation.state)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{:?}", observation.state));
    match (&observation.prompt_id, &observation.kind) {
        (Some(prompt), Some(kind)) => {
            format!("the pane is {state} on an open {kind} prompt ({prompt})")
        }
        (Some(prompt), None) => format!("the pane is {state} on an open prompt ({prompt})"),
        (None, _) if observation.state == AgentControlState::Idle => {
            "the pane reads idle but newer input to it is not settled yet".to_string()
        }
        (None, _) => format!("the pane is {state}, not idle"),
    }
}

/// The earliest reading after `after` that starts a turn for `session_id`.
fn first_start(
    readings: impl IntoIterator<Item = AgentObservation>,
    session_id: &str,
    after: u64,
    pre: &PreSend,
) -> Option<AgentObservation> {
    readings
        .into_iter()
        .filter(|observation| starts_turn(observation, session_id, after, pre))
        .min_by_key(|observation| observation.sequence)
}

fn logged_start(
    bus: &AgentEventBus,
    session_id: &str,
    after: u64,
    pre: &PreSend,
) -> Option<AgentObservation> {
    match bus.replay(after) {
        AgentReplay::Events { events, .. } => first_start(events, session_id, after, pre),
        AgentReplay::Gap { snapshot, .. } => first_start(snapshot, session_id, after, pre),
    }
}

/// Type `text` once into `session_id`, then attribute the pane's next turn start to
/// `request_id` only when the cause cannot be anything else.
///
/// Nothing is typed unless the pane is observed ready: its latest reading idle with no prompt,
/// newer than the pane's newest input and taken once that input is older than the observer's
/// settle horizon, waited for up to [`PANE_READY_WAIT`] (subscribe first) and checked again
/// under the pane's input step after the blocked-prompt probe, right before the first byte.
/// Otherwise the report is [`DeliveryReport::NotReady`]. A busy pane's next reading belongs to
/// its running turn, a fresh pane's to its boot, and a pane whose newest input is not yet
/// covered by an idle reading may be starting that input's turn, so none can carry this
/// request's start.
///
/// The observer cursor and the input cursor are both taken BEFORE the send (subscribe before
/// trigger). A start is a reading of this session newer than that cursor that is Working,
/// Blocked or carries a prompt. It is attributed only when no other input reached this pane
/// since the cursor ([`AgentEventBus::foreign_input_since`]): every writer marks the ledger
/// right before its bytes go out, the input queue's writer with its request id (another
/// request, a phone chat message) and each raw write path without one (a person typing or
/// pasting). Activity of another session, or of this pane caused by someone else, never starts
/// this request's run. Its run id names the start reading and this daemon's observer epoch.
/// Never retries the send.
///
/// Known limit: activity the agent starts on its own between the cursor and the Enter (a hook,
/// a background notification) carries no input mark and is still attributed to this request;
/// so is the turn of an earlier input whose agent showed an idle screen after that input and
/// then stayed silent for the whole settle horizon before it started.
pub async fn deliver<B: AgentDeliveryBackend + ?Sized>(
    backend: &B,
    session_id: &str,
    text: String,
    request_id: String,
    deadline: Duration,
    authorize: Option<Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync>>,
) -> Result<DeliveryReport, ScopeError> {
    let bus = backend.agent_events();
    if !wait_until_ready(&bus, session_id, PANE_READY_WAIT).await {
        return Ok(not_ready(&bus, request_id, session_id));
    }
    let origin = cursor_now(&bus);
    let inputs = bus.input_cursor();
    let pre = PreSend::of(&bus, session_id);
    // The typing gate asks the pane verdict again under the pane's input step: input queued
    // ahead of this one may have started a turn while it waited.
    match backend
        .send_text(
            session_id.to_string(),
            text,
            Some(request_id.clone()),
            authorize,
            TypingMode::WhenIdle,
        )
        .await
    {
        Ok(_) => {}
        // Refused under the step because the pane only has to be waited for: nothing was typed.
        Err(error)
            if GateRefusal::of_error(&error).is_some()
                && error.code == ScopeErrorCode::ControlConflict =>
        {
            return Ok(DeliveryReport::NotReady {
                request_id,
                session_id: session_id.to_string(),
                code: ferryx_hub_proto::agent_control::PANE_NOT_READY.to_string(),
                message: Some(error.message),
            });
        }
        Err(error) => return Err(error),
    }

    let attribute = |observation: &AgentObservation| {
        if bus.foreign_input_since(session_id, inputs, &request_id) {
            DeliveryReport::Accepted {
                request_id: request_id.clone(),
                session_id: session_id.to_string(),
                code: FOREIGN_INPUT.to_string(),
            }
        } else {
            DeliveryReport::Started {
                request_id: request_id.clone(),
                session_id: session_id.to_string(),
                run_id: ferryx_hub_proto::agent_control::pty_run_id(
                    session_id,
                    bus.instance(),
                    observation.sequence,
                ),
            }
        }
    };
    let mut cursor = origin;
    let until = tokio::time::Instant::now() + deadline;
    loop {
        // Every reading since the send, including one published while the bytes were typed.
        if let Some(start) = logged_start(&bus, session_id, origin, &pre) {
            return Ok(attribute(&start));
        }
        let remaining = until.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match events::wait_for(&bus, session_id, "any", cursor, None, remaining).await {
            None => break,
            Some(WaitHit::Observation(observation)) => {
                if starts_turn(&observation, session_id, origin, &pre) {
                    return Ok(attribute(&observation));
                }
                cursor = cursor.max(observation.sequence);
            }
            Some(WaitHit::Gap {
                snapshot,
                after_sequence,
            }) => {
                if let Some(start) = first_start(snapshot, session_id, origin, &pre) {
                    return Ok(attribute(&start));
                }
                cursor = cursor.max(after_sequence);
            }
        }
    }
    Ok(DeliveryReport::Accepted {
        request_id,
        session_id: session_id.to_string(),
        code: TURN_NOT_OBSERVED.to_string(),
    })
}

/// Code for a delivery the target answered as typed but without a readable start receipt.
pub const START_RECEIPT_MISSING: &str = "START_RECEIPT_MISSING";

/// The hub's view of one delivery on this machine: a start receipt, a typed send without one,
/// a pane that was not ready (nothing typed), or the send's own failure. A failure is a
/// refusal only for a code that proves nothing was typed
/// ([`ferryx_hub_proto::agent_control::Delivery::from_error_code`]); any other is uncertain.
pub fn hub_delivery(
    result: Result<DeliveryReport, ScopeError>,
) -> ferryx_hub_proto::agent_control::Delivery {
    use ferryx_hub_proto::agent_control::{Delivery, StartReceipt};
    match result {
        Ok(DeliveryReport::Started {
            request_id,
            session_id,
            run_id,
        }) => Delivery::Started(StartReceipt {
            request_id,
            session_id,
            run_id,
        }),
        Ok(DeliveryReport::Accepted { code, .. }) => Delivery::Uncertain {
            accepted: true,
            code,
        },
        Ok(DeliveryReport::NotReady { code, message, .. }) => {
            Delivery::from_error(Some(code.as_str()), message.as_deref())
        }
        Err(error) => Delivery::from_error(
            Some(wire_code(error.code).as_str()),
            Some(error.message.as_str()),
        ),
    }
}

/// The hub's view of a successful `Deliver` reply (`{delivery}`) from a paired host. The send
/// was typed, so a reply without a readable report is accepted without a start, never a start.
pub fn hub_delivery_from_reply(
    result: &serde_json::Value,
) -> ferryx_hub_proto::agent_control::Delivery {
    match result
        .get("delivery")
        .cloned()
        .map(serde_json::from_value::<DeliveryReport>)
    {
        Some(Ok(report)) => hub_delivery(Ok(report)),
        _ => ferryx_hub_proto::agent_control::Delivery::Uncertain {
            accepted: true,
            code: START_RECEIPT_MISSING.to_string(),
        },
    }
}

/// Build a [`ChildExitContext`] by unifying a [`DeliveryReport`] (`Started`, `TURN_NOT_OBSERVED`,
/// `PANE_NOT_READY`, `FOREIGN_INPUT`) with the child's exit telemetry.
///
/// Any unconfirmed or refused delivery yields `instruction_confirmed = false` with the delivery
/// code attached so [`classify_exit_without_report`] classifies a subsequent report-less exit as
/// [`ExitWithoutReportReason::InstructionNotReceived`] (never `SilentExit`).
pub fn child_exit_context_from_delivery(
    report: &DeliveryReport,
    exit_code: Option<i32>,
    terminated_by_signal: bool,
    exited_mid_turn: bool,
) -> ChildExitContext {
    match report {
        DeliveryReport::Started { .. } => ChildExitContext {
            instruction_confirmed: true,
            delivery_code: None,
            exit_code,
            terminated_by_signal,
            exited_mid_turn,
        },
        DeliveryReport::Accepted { code, .. } | DeliveryReport::NotReady { code, .. } => {
            ChildExitContext {
                instruction_confirmed: false,
                delivery_code: Some(code.clone()),
                exit_code,
                terminated_by_signal,
                exited_mid_turn,
            }
        }
    }
}

/// Classify a report-less child exit given its [`DeliveryReport`] and exit telemetry.
pub fn classify_delivery_exit(
    report: &DeliveryReport,
    exit_code: Option<i32>,
    terminated_by_signal: bool,
    exited_mid_turn: bool,
) -> ExitWithoutReportReason {
    let ctx =
        child_exit_context_from_delivery(report, exit_code, terminated_by_signal, exited_mid_turn);
    classify_exit_without_report(&ctx)
}

/// Build a [`ChildExitContext`] from a [`SendOutcome`] (`Started`, `Uncertain`, `Refused`) and
/// the child's exit telemetry.
pub fn child_exit_context_from_send_outcome(
    outcome: &SendOutcome,
    exit_code: Option<i32>,
    terminated_by_signal: bool,
    exited_mid_turn: bool,
) -> ChildExitContext {
    match outcome {
        SendOutcome::Started => ChildExitContext {
            instruction_confirmed: true,
            delivery_code: None,
            exit_code,
            terminated_by_signal,
            exited_mid_turn,
        },
        SendOutcome::Uncertain { code } | SendOutcome::Refused { code } => ChildExitContext {
            instruction_confirmed: false,
            delivery_code: Some(code.clone()),
            exit_code,
            terminated_by_signal,
            exited_mid_turn,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentStateSource, AgentTier};

    fn not_ready_report(
        session_id: &str,
        request_id: &str,
        message: Option<&str>,
    ) -> DeliveryReport {
        DeliveryReport::NotReady {
            request_id: request_id.into(),
            session_id: session_id.into(),
            code: ferryx_hub_proto::agent_control::PANE_NOT_READY.into(),
            message: message.map(str::to_string),
        }
    }

    /// Decisions 1, 11 and 14: what each pane verdict lets a send type, per mode.
    #[test]
    fn the_typing_gate_admits_only_an_agent_without_an_open_prompt() {
        use TypingMode::{Explicit, WhenIdle};
        let agent = |idle, prompt: Option<&str>| PaneVerdict::Agent {
            registry: Some("claude".into()),
            conversation: None,
            idle,
            prompt: prompt.map(str::to_string),
        };
        for mode in [Explicit, WhenIdle] {
            for (verdict, refusal) in [
                (PaneVerdict::Exited, GateRefusal::Exited),
                (PaneVerdict::Suspended, GateRefusal::Suspended),
                (PaneVerdict::Shell, GateRefusal::Shell),
                (
                    PaneVerdict::Booting { registry: None },
                    GateRefusal::Booting,
                ),
                // An open prompt stops typing whether the agent reads working or idle.
                (agent(true, Some("p")), GateRefusal::PromptOpen("p".into())),
                (agent(false, Some("p")), GateRefusal::PromptOpen("p".into())),
            ] {
                assert_eq!(verdict.refusal(mode), Some(refusal), "{verdict:?} {mode:?}");
            }
            assert_eq!(agent(true, None).refusal(mode), None);
        }
        // Only a queued or automatic delivery waits for idle.
        assert_eq!(agent(false, None).refusal(Explicit), None);
        assert_eq!(
            agent(false, None).refusal(WhenIdle),
            Some(GateRefusal::Busy)
        );
        // A suspended pane is never typed into: the send is refused with how to resume it, and
        // a queued row waits for it rather than failing.
        let suspended = GateRefusal::Suspended;
        assert!(suspended.message().contains("resume it first"));
        assert!(suspended.waits());
        assert_eq!(
            GateRefusal::of_error(&suspended.scope_error()),
            Some(PANE_SUSPENDED)
        );
    }

    /// Who holds a pane decides when it boots: a detected agent until it is read idle after it
    /// arrived, a named one until the pane has been read at all, and a pane this host cannot see
    /// never (only its readings decide).
    #[test]
    fn a_pane_boots_by_who_holds_it() {
        let bus = AgentEventBus::new(16);
        let booting = |verdict: PaneVerdict| matches!(verdict, PaneVerdict::Booting { .. });
        let named = PaneOccupant::Named {
            registry: "claude".into(),
        };
        let detected = PaneOccupant::Agent {
            registry: "claude".into(),
            reported: false,
        };
        assert!(booting(pane_verdict(&bus, "s", &named)));
        assert!(booting(pane_verdict(&bus, "s", &detected)));
        assert!(!booting(pane_verdict(&bus, "s", &PaneOccupant::Unverified)));

        bus.publish(crate::events::ObservationDraft {
            session_id: "s".into(),
            state: AgentControlState::Idle,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some("idle".into()),
            workspace_id: None,
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        });
        assert!(matches!(
            pane_verdict(&bus, "s", &named),
            PaneVerdict::Agent { registry: Some(ref registry), .. } if registry == "claude"
        ));
        // The idle reading came after the agent was first seen here: it finished starting.
        assert!(!booting(pane_verdict(&bus, "s", &detected)));
    }

    /// A quiet agent that reported idle itself before the daemon noted its presence is up: its
    /// first message is typed. An idle screen read before the presence may still be the shell's.
    #[test]
    fn an_agent_idle_by_its_own_report_before_its_presence_takes_its_first_message() {
        let detected = PaneOccupant::Agent {
            registry: "claude".into(),
            reported: false,
        };
        for (source, tier, booting) in [
            (AgentStateSource::Provider, AgentTier::Native, false),
            (AgentStateSource::Screen, AgentTier::Screen, true),
        ] {
            let bus = AgentEventBus::new(16);
            bus.publish(crate::events::ObservationDraft {
                session_id: "s".into(),
                state: AgentControlState::Idle,
                state_source: source,
                tier,
                prompt_id: None,
                kind: None,
                screen_revision: Some("idle".into()),
                workspace_id: None,
                outcome: None,
                interrupted: false,
                lease_expires_at_ms: None,
            });
            let verdict = pane_verdict(&bus, "s", &detected);
            assert_eq!(
                matches!(verdict, PaneVerdict::Booting { .. }),
                booting,
                "{source:?}: {verdict:?}"
            );
            if !booting {
                assert_eq!(verdict.refusal(TypingMode::WhenIdle), None, "{verdict:?}");
            }
        }
    }

    #[test]
    fn an_unrecorded_pane_whose_screen_just_went_quiet_may_still_be_booting() {
        let reading = |state, source, changed: Option<i64>| AgentObservation {
            sequence: 1,
            session_id: "s".into(),
            state,
            state_source: source,
            tier: AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some("rev".into()),
            state_since_ms: None,
            screen_changed_at_ms: changed,
            read: false,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
        };
        let quiet = i64::try_from(UNVERIFIED_BOOT_QUIET.as_millis()).expect("quiet");
        let now = 100_000;
        let fresh = reading(
            AgentControlState::Idle,
            AgentStateSource::Screen,
            Some(now - 10),
        );
        let settled = reading(
            AgentControlState::Idle,
            AgentStateSource::Screen,
            Some(now - quiet),
        );
        let reported = reading(
            AgentControlState::Idle,
            AgentStateSource::Provider,
            Some(now - 10),
        );
        let working = reading(
            AgentControlState::Working,
            AgentStateSource::Screen,
            Some(now - 10),
        );
        assert!(unverified_may_be_booting(Some(&fresh), now));
        assert!(!unverified_may_be_booting(Some(&settled), now));
        assert!(!unverified_may_be_booting(Some(&reported), now));
        assert!(!unverified_may_be_booting(Some(&working), now));
        assert!(!unverified_may_be_booting(None, now));
    }

    /// sps-fix3-queue (nirvana-build, 44433dd01): after a handover the pane read
    /// `unknown`, source `none`, with no state time, so the bound never started and the message
    /// waited AGENT_BOOTING for ever. The wait is bounded from when this daemon saw the agent.
    #[test]
    fn a_handed_over_pane_with_no_state_time_is_reported_after_the_bound() {
        let clock = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(10_000));
        let reader = std::sync::Arc::clone(&clock);
        let bus = AgentEventBus::with_clock(
            16,
            Box::new(move || reader.load(std::sync::atomic::Ordering::SeqCst)),
        );
        bus.note_adopted("s");
        bus.publish(crate::events::ObservationDraft {
            session_id: "s".into(),
            state: AgentControlState::Unknown,
            state_source: AgentStateSource::None,
            tier: AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            workspace_id: None,
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        });
        let maho = PaneOccupant::Agent {
            registry: "maho".into(),
            reported: false,
        };
        let held = pane_verdict(&bus, "s", &maho);
        assert!(matches!(held, PaneVerdict::Booting { .. }), "{held:?}");
        assert!(
            unrecognized_due_in(&bus, "s").is_some(),
            "the wait is bounded"
        );
        let bound = i64::try_from(UNRECOGNIZED_SCREEN_BOUND.as_millis()).expect("bound");
        clock.store(10_000 + bound, std::sync::atomic::Ordering::SeqCst);
        let told = pane_verdict(&bus, "s", &maho);
        assert!(matches!(told, PaneVerdict::Unrecognized { .. }), "{told:?}");
        assert_eq!(
            told.refusal(TypingMode::WhenIdle)
                .map(|refusal| refusal.code()),
            Some(SCREEN_UNRECOGNIZED)
        );
    }

    /// MINOR 9: an agent whose screen reads as nothing its manifest knows is never typed into by a
    /// waiting message; after [`UNRECOGNIZED_SCREEN_BOUND`] the refusal tells the owner
    /// (`SCREEN_UNRECOGNIZED`), while a person's own send still goes through. An agent that starts
    /// slowly, its screen unknown until it draws its recognised idle screen, still takes its first
    /// message. On a397207f2 the quiet unknown screen was read Idle after 2 s and typed into, and
    /// no refusal named it.
    #[test]
    fn an_unrecognised_screen_is_reported_after_the_bound_and_a_slow_agent_still_starts() {
        let clock = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(10_000));
        let reader = std::sync::Arc::clone(&clock);
        let bus = AgentEventBus::with_clock(
            16,
            Box::new(move || reader.load(std::sync::atomic::Ordering::SeqCst)),
        );
        let draft = |state, revision: &str| crate::events::ObservationDraft {
            session_id: "s".into(),
            state,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some(revision.into()),
            workspace_id: None,
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        };
        let hookless = PaneOccupant::Agent {
            registry: "claude".into(),
            reported: false,
        };
        let at = |ms: i64| clock.store(ms, std::sync::atomic::Ordering::SeqCst);
        let bound = i64::try_from(UNRECOGNIZED_SCREEN_BOUND.as_millis()).expect("bound");
        let quiet = i64::try_from(UNVERIFIED_BOOT_QUIET.as_millis()).expect("quiet");

        bus.publish(draft(AgentControlState::Unknown, "starting"));
        at(10_000 + bound - 1);
        let waiting = pane_verdict(&bus, "s", &hookless);
        assert!(
            matches!(waiting, PaneVerdict::Booting { .. }),
            "{waiting:?}"
        );
        assert_eq!(
            unrecognized_due_in(&bus, "s"),
            Some(Duration::from_millis(1))
        );
        at(10_000 + bound);
        let told = pane_verdict(&bus, "s", &hookless);
        assert!(matches!(told, PaneVerdict::Unrecognized { .. }), "{told:?}");
        let refusal = told.refusal(TypingMode::WhenIdle).expect("held");
        assert_eq!(refusal.code(), SCREEN_UNRECOGNIZED);
        assert!(refusal.waits());
        assert_eq!(told.refusal(TypingMode::Explicit), None);

        // The agent finally draws its recognised idle screen: it takes its first message.
        let drawn = 10_000 + bound + 5_000;
        at(drawn);
        bus.publish(draft(AgentControlState::Idle, "ready"));
        at(drawn + quiet);
        let ready = pane_verdict(&bus, "s", &hookless);
        assert!(matches!(ready, PaneVerdict::Agent { .. }), "{ready:?}");
        assert_eq!(ready.refusal(TypingMode::Explicit), None);
        assert_eq!(unrecognized_due_in(&bus, "s"), None);
    }

    #[test]
    fn a_quiet_agent_idle_before_its_presence_takes_its_first_message_once_settled() {
        let clock = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(10_000));
        let reader = std::sync::Arc::clone(&clock);
        let bus = AgentEventBus::with_clock(
            16,
            Box::new(move || reader.load(std::sync::atomic::Ordering::SeqCst)),
        );
        let idle = |revision: &str| crate::events::ObservationDraft {
            session_id: "s".into(),
            state: AgentControlState::Idle,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some(revision.into()),
            workspace_id: None,
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        };
        let hookless = PaneOccupant::Agent {
            registry: "omo".into(),
            reported: false,
        };
        let quiet = i64::try_from(UNVERIFIED_BOOT_QUIET.as_millis()).expect("quiet");
        let at = |ms: i64| clock.store(ms, std::sync::atomic::Ordering::SeqCst);
        // The agent drew its idle screen, then its presence was noted; nothing is read after.
        bus.publish(idle("idle"));
        at(10_500);
        assert!(matches!(
            pane_verdict(&bus, "s", &hookless),
            PaneVerdict::Booting { .. }
        ));
        // Still within the quiet time after the presence: it may yet redraw.
        at(10_500 + quiet - 1);
        assert!(matches!(
            pane_verdict(&bus, "s", &hookless),
            PaneVerdict::Booting { .. }
        ));
        // Quiet for that long: the first message is taken, with no other reading or input.
        at(10_500 + quiet);
        let verdict = pane_verdict(&bus, "s", &hookless);
        assert!(matches!(verdict, PaneVerdict::Agent { .. }), "{verdict:?}");

        // A screen that changed as the presence was noted has been quiet for no time at all.
        let other = AgentEventBus::with_clock(16, Box::new(|| 20_000));
        other.publish(idle("shell"));
        assert!(matches!(
            pane_verdict(&other, "s", &hookless),
            PaneVerdict::Booting { .. }
        ));
        // An agent that reports its own state is settled only by its own report.
        let hooked = AgentEventBus::new(16);
        hooked.publish(idle("idle"));
        hooked.note_agent("s", true, true);
        assert!(hooked.unreported_agent_noted_ms("s").is_none());
    }

    #[test]
    fn a_pane_held_for_its_resume_accepts_no_input() {
        let bus = AgentEventBus::new(16);
        assert!(matches!(
            pane_verdict(&bus, "s", &PaneOccupant::Resuming),
            PaneVerdict::Booting { registry: None }
        ));
    }

    #[test]
    fn scope_codes_map_to_their_wire_strings() {
        assert_eq!(
            wire_code(ScopeErrorCode::ControlConflict),
            "CONTROL_CONFLICT"
        );
        assert_eq!(
            wire_code(ScopeErrorCode::OperationOutcomeUnknown),
            "OPERATION_OUTCOME_UNKNOWN"
        );
    }

    fn scope(code: ScopeErrorCode) -> ScopeError {
        ScopeError {
            code,
            message: "x".into(),
            retryable: false,
            details: serde_json::Value::Null,
        }
    }

    #[test]
    fn delivery_reports_map_to_hub_stages() {
        use ferryx_hub_proto::agent_control::{Delivery, StartReceipt};
        let started = DeliveryReport::Started {
            request_id: "sv-1".into(),
            session_id: "pane".into(),
            run_id: "pty:pane:e1:4".into(),
        };
        let wire = serde_json::to_value(&started).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"stage": "started", "requestId": "sv-1", "sessionId": "pane", "runId": "pty:pane:e1:4"})
        );
        assert_eq!(
            hub_delivery_from_reply(&serde_json::json!({ "delivery": wire })),
            Delivery::Started(StartReceipt {
                request_id: "sv-1".into(),
                session_id: "pane".into(),
                run_id: "pty:pane:e1:4".into(),
            })
        );
        // A typed send without a readable receipt is never a start.
        for reply in [
            serde_json::json!({}),
            serde_json::json!({"delivery": {"stage": "started"}}),
        ] {
            assert_eq!(
                hub_delivery_from_reply(&reply),
                Delivery::Uncertain {
                    accepted: true,
                    code: START_RECEIPT_MISSING.into()
                }
            );
        }
        assert_eq!(
            hub_delivery(Ok(DeliveryReport::Accepted {
                request_id: "sv-1".into(),
                session_id: "pane".into(),
                code: FOREIGN_INPUT.into(),
            })),
            Delivery::Uncertain {
                accepted: true,
                code: FOREIGN_INPUT.into()
            }
        );
        assert_eq!(
            hub_delivery(Err(scope(ScopeErrorCode::ControlConflict))),
            Delivery::Refused {
                code: "CONTROL_CONFLICT".into()
            }
        );
        assert_eq!(
            hub_delivery(Err(scope(ScopeErrorCode::OperationOutcomeUnknown))),
            Delivery::Uncertain {
                accepted: false,
                code: "OPERATION_OUTCOME_UNKNOWN".into()
            }
        );
        // A pane that was not ready typed nothing: released and held.
        let not_ready = serde_json::to_value(not_ready_report("pane", "sv-1", None)).unwrap();
        assert_eq!(
            not_ready,
            serde_json::json!({"stage": "notReady", "requestId": "sv-1", "sessionId": "pane", "code": "PANE_NOT_READY"})
        );
        assert_eq!(
            hub_delivery_from_reply(&serde_json::json!({ "delivery": not_ready })),
            Delivery::Refused {
                code: ferryx_hub_proto::agent_control::PANE_NOT_READY.into()
            }
        );
        // A failure that can follow a write is never a refusal.
        assert_eq!(
            hub_delivery(Err(scope(ScopeErrorCode::Timeout))),
            Delivery::Uncertain {
                accepted: false,
                code: "TIMEOUT".into()
            }
        );
    }

    // A refusal keeps the daemon's own words: the hub can log and show why the pane refused
    // (a trust menu, a busy pane), where it used to store only CONTROL_CONFLICT.
    #[test]
    fn a_refusal_keeps_its_message_across_the_reply() {
        use ferryx_hub_proto::agent_control::Delivery;
        let mut refusal = scope(ScopeErrorCode::ControlConflict);
        refusal.message = "the pane holds a blocked prompt: Accessing workspace".into();
        let refused = hub_delivery(Err(refusal));
        assert_eq!(
            refused.refusal_message(),
            Some("the pane holds a blocked prompt: Accessing workspace")
        );
        let report = DeliveryReport::NotReady {
            request_id: "sv-1".into(),
            session_id: "pane".into(),
            code: ferryx_hub_proto::agent_control::PANE_NOT_READY.into(),
            message: Some("the pane is blocked on an open menu prompt (p-1)".into()),
        };
        let wire = serde_json::to_value(&report).unwrap();
        assert_eq!(
            wire["message"],
            "the pane is blocked on an open menu prompt (p-1)"
        );
        let delivery = hub_delivery_from_reply(&serde_json::json!({ "delivery": wire }));
        assert_eq!(
            delivery,
            Delivery::Refused {
                code: ferryx_hub_proto::agent_control::PANE_NOT_READY.into()
            }
        );
        assert_eq!(
            delivery.refusal_message(),
            Some("the pane is blocked on an open menu prompt (p-1)")
        );
        // An older daemon's reply has no message and still reads.
        let old = serde_json::json!({"stage": "notReady", "requestId": "sv-1", "sessionId": "pane", "code": "PANE_NOT_READY"});
        assert_eq!(
            hub_delivery_from_reply(&serde_json::json!({ "delivery": old })).refusal_message(),
            None
        );
    }

    #[test]
    fn a_not_ready_pane_says_what_it_was_doing() {
        assert_eq!(
            not_ready_message(None),
            "the pane has no observer reading yet (still starting)"
        );
        let mut reading = AgentObservation {
            sequence: 3,
            session_id: "pane".into(),
            state: AgentControlState::Blocked,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: Some("p-1".into()),
            kind: Some("menu".into()),
            screen_revision: None,
            state_since_ms: None,
            screen_changed_at_ms: None,
            read: false,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
        };
        assert_eq!(
            not_ready_message(Some(&reading)),
            "the pane is blocked on an open menu prompt (p-1)"
        );
        reading.prompt_id = None;
        assert_eq!(
            not_ready_message(Some(&reading)),
            "the pane is blocked, not idle"
        );
        reading.state = AgentControlState::Idle;
        assert_eq!(
            not_ready_message(Some(&reading)),
            "the pane reads idle but newer input to it is not settled yet"
        );
    }

    /// sps-iv4: maho reports working while a background shell it left runs, after its turn ended.
    /// The transcript's end of that turn (`note_turn_over`) lets the pane take the next message,
    /// a waiting delivery wakes on it, and a new working episode is not covered.
    #[tokio::test]
    async fn a_working_report_whose_turn_is_over_takes_the_next_message() {
        let bus = AgentEventBus::new(16);
        let working = |screen: &str| crate::events::ObservationDraft {
            session_id: "s".into(),
            state: AgentControlState::Working,
            state_source: AgentStateSource::Provider,
            tier: AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: Some(screen.into()),
            workspace_id: None,
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        };
        let reading = bus.publish(working("answering"));
        assert!(!pane_ready(&bus, "s"), "a running turn takes no message");

        let waiting = wait_until_ready(&bus, "s", Duration::from_secs(30));
        tokio::pin!(waiting);
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        bus.note_turn_over(&reading);
        assert!(waiting.await, "the waiting delivery wakes on the proof");
        assert!(pane_ready(&bus, "s"));
        // The same working episode, re-read (the screen moved), stays covered.
        bus.publish(working("background"));
        assert!(pane_ready(&bus, "s"));

        // A turn that starts later is a new episode: not covered.
        let mut idle = working("idle");
        idle.state = AgentControlState::Idle;
        bus.publish(idle);
        bus.publish(working("next turn"));
        assert!(!pane_ready(&bus, "s"));
    }

    #[test]
    fn delivery_outcomes_unify_with_exit_without_report_classifier() {
        let turn_not_observed = DeliveryReport::Accepted {
            request_id: "req-1".into(),
            session_id: "child-1".into(),
            code: TURN_NOT_OBSERVED.into(),
        };
        assert_eq!(
            classify_delivery_exit(&turn_not_observed, Some(0), false, false),
            ExitWithoutReportReason::InstructionNotReceived,
            "TURN_NOT_OBSERVED + clean child exit must classify as instruction_not_received, never silent_exit"
        );

        let pane_not_ready = not_ready_report("child-1", "req-2", Some("pane still starting"));
        assert_eq!(
            classify_delivery_exit(&pane_not_ready, Some(0), false, false),
            ExitWithoutReportReason::InstructionNotReceived,
            "PANE_NOT_READY + child exit must classify as instruction_not_received"
        );

        let foreign = DeliveryReport::Accepted {
            request_id: "req-3".into(),
            session_id: "child-1".into(),
            code: FOREIGN_INPUT.into(),
        };
        assert_eq!(
            classify_delivery_exit(&foreign, Some(0), false, false),
            ExitWithoutReportReason::InstructionNotReceived
        );

        let started = DeliveryReport::Started {
            request_id: "req-4".into(),
            session_id: "child-1".into(),
            run_id: "pty:child-1:e1:5".into(),
        };
        assert_eq!(
            classify_delivery_exit(&started, Some(1), false, false),
            ExitWithoutReportReason::ProcessExit
        );
        assert_eq!(
            classify_delivery_exit(&started, None, true, false),
            ExitWithoutReportReason::ProcessExit
        );
        assert_eq!(
            classify_delivery_exit(&started, Some(0), false, true),
            ExitWithoutReportReason::ProcessExit
        );
        assert_eq!(
            classify_delivery_exit(&started, Some(0), false, false),
            ExitWithoutReportReason::SilentExit
        );

        // SendOutcome unification
        let uncertain = SendOutcome::Uncertain {
            code: TURN_NOT_OBSERVED.into(),
        };
        assert_eq!(
            classify_exit_without_report(&child_exit_context_from_send_outcome(
                &uncertain,
                Some(0),
                false,
                false,
            )),
            ExitWithoutReportReason::InstructionNotReceived
        );
        assert_eq!(
            classify_exit_without_report(&child_exit_context_from_send_outcome(
                &SendOutcome::Started,
                Some(0),
                false,
                false,
            )),
            ExitWithoutReportReason::SilentExit
        );
    }
}
