//! Agent-control observations and the replay log a supervisor waits on.
//!
//! The sequence domain is the machine-events sequence when that stream is attached, so a change
//! the events socket already carries is the same number `agents events` and `agents wait` use.
//! The log keeps a bounded tail. A cursor that falls out of the tail is a gap plus a snapshot of
//! the latest observation per session, the same recovery `inventoryInvalidated` asks for. The
//! prompt body never enters the log: it is fetched with `agents read`.
//!
//! The tail is durable. The daemon machine journal (one store of record, one writer) keeps the
//! same bounded rows, each stamped with the epoch that issued its sequence. Every run mints a
//! fresh epoch: a cold bus adopts the persisted rows as its snapshot and continues numbering
//! above them, while a bus that already published refuses them and continues above the refused
//! head. Either way a cursor minted before the restart is a gap plus snapshot, never a replay,
//! because no run can order another epoch's numbers. Only a cursor carrying this run's epoch,
//! inside the retained tail and above the gap boundary, replays.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast;

pub use ferryx_agent_control_proto::events::{until_is_known, PromptAction};

use super::{
    derive_status, AgentControlState, AgentStateSource, AgentTier, ChildResultReport,
    ChildResultStatus, ExitWithoutReportReason, NextActionHint, ProviderReport, TriageState,
    WaitMode,
};

/// Machine-events type for one slim agent-control change.
pub const AGENT_CONTROL_EVENT: &str = "agentControlChanged";

/// Events-socket frame telling a remote client that a session's prompt card may have changed.
pub const AGENT_PROMPT_CHANGED_FRAME: &str = "agentPromptChanged";

/// How many sessions one socket's prompt filter remembers. The oldest is forgotten first: a
/// forgotten reading only costs one spare frame, a forgotten verdict one more ownership read.
pub const PROMPT_FILTER_SESSIONS: usize = 256;

/// Per-socket memory of the prompt and screen each session last showed, so a state-only change
/// sends no frame. A session the socket has not seen yet always sends one: a spare refetch is
/// cheaper than a card left open on another device. It also caches whether the socket's surface
/// may see a session at all, so the ownership read runs once per session.
#[derive(Default)]
pub struct PromptChangeFilter {
    seen: HashMap<String, (Option<String>, Option<String>)>,
    exposure: HashMap<String, bool>,
    order: VecDeque<String>,
}

impl PromptChangeFilter {
    /// The cached verdict for whether this socket may see `session_id`.
    pub fn exposure(&self, session_id: &str) -> Option<bool> {
        self.exposure.get(session_id).copied()
    }

    pub fn remember_exposure(&mut self, session_id: &str, exposed: bool) {
        self.track(session_id);
        self.exposure.insert(session_id.to_string(), exposed);
    }

    fn track(&mut self, session_id: &str) {
        if self.seen.contains_key(session_id) || self.exposure.contains_key(session_id) {
            return;
        }
        self.order.push_back(session_id.to_string());
        while self.order.len() > PROMPT_FILTER_SESSIONS {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
                self.exposure.remove(&oldest);
            }
        }
    }

    /// The `agentPromptChanged` frame for this observation, if its prompt or screen moved.
    pub fn frame(&mut self, observation: &AgentObservation) -> Option<String> {
        let reading = (
            observation.prompt_id.clone(),
            observation.screen_revision.clone(),
        );
        if self.seen.get(&observation.session_id) == Some(&reading) {
            return None;
        }
        self.track(&observation.session_id);
        self.seen.insert(observation.session_id.clone(), reading);
        Some(
            json!({
                "type": AGENT_PROMPT_CHANGED_FRAME,
                "sessionId": observation.session_id,
                "promptId": observation.prompt_id,
                "screenRevision": observation.screen_revision,
            })
            .to_string(),
        )
    }
}

/// The backend session a history frame names, for the same exposure check as prompt pushes.
///
/// A frame that is not the contract object has no session. Callers that must hide machine-only
/// sessions treat that as not exposed.
pub fn reference_history_frame_session(frame: &str) -> Option<String> {
    let value: Value = serde_json::from_str(frame).ok()?;
    let session = value.get("target")?.get("backendSessionId")?.as_str()?;
    if session.is_empty() {
        return None;
    }
    Some(session.to_string())
}

/// How many observations the log retains. Older cursors come back as a gap.
pub const AGENT_EVENT_RETAIN: usize = 256;

/// How many input marks the bus keeps per session. A cursor older than the oldest kept mark
/// counts as if another input had arrived.
const INPUT_MARKS_PER_SESSION: usize = 32;

/// One change a supervisor can wait for. The prompt body is intentionally absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentObservation {
    pub sequence: u64,
    pub session_id: String,
    pub state: AgentControlState,
    pub state_source: AgentStateSource,
    pub tier: AgentTier,
    pub prompt_id: Option<String>,
    pub kind: Option<String>,
    pub screen_revision: Option<String>,
    /// Epoch ms when the session entered `state`; unchanged while later readings keep it.
    pub state_since_ms: Option<i64>,
    /// Epoch ms when `screen_revision` last changed.
    pub screen_changed_at_ms: Option<i64>,
    /// Whether the owner acknowledged the session's current episode (its open prompt, or the
    /// completion it last reached). The bus stamps it from its read store; a draft never has it.
    #[serde(default)]
    pub read: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_ms: Option<i64>,
}

impl AgentObservation {
    /// The slim object published inside a machine event. The events API adds `sequence`
    /// beside it so a supervisor can advance its cursor; the prompt body stays absent.
    pub fn slim(&self) -> Value {
        json!({
            "sessionId": self.session_id,
            "state": self.state,
            "stateSource": self.state_source,
            "tier": self.tier,
            "promptId": self.prompt_id,
            "kind": self.kind,
            "screenRevision": self.screen_revision,
            "stateSince": self.state_since_ms,
            "screenChangedAt": self.screen_changed_at_ms,
            "read": self.read,
            "completedAtMs": self.completed_at_ms,
            "lastSeenAtMs": self.last_seen_at_ms,
            "leaseExpiresAtMs": self.lease_expires_at_ms,
        })
    }

    /// Slim payload plus the sequence a waiter advances.
    pub fn sequenced(&self) -> Value {
        let mut value = self.slim();
        value["sequence"] = json!(self.sequence);
        value
    }

    pub fn same_reading(&self, other: &ObservationDraft) -> bool {
        self.session_id == other.session_id
            && self.state == other.state
            && self.state_source == other.state_source
            && self.tier == other.tier
            && self.prompt_id == other.prompt_id
            && self.kind == other.kind
            && self.screen_revision == other.screen_revision
            && self.lease_expires_at_ms == other.lease_expires_at_ms
            && !(other.outcome.is_some() && self.completed_at_ms.is_none())
    }
}

/// A reading that does not yet have a sequence.
#[derive(Debug, Clone, PartialEq)]
pub struct ObservationDraft {
    pub session_id: String,
    pub state: AgentControlState,
    pub state_source: AgentStateSource,
    pub tier: AgentTier,
    pub prompt_id: Option<String>,
    pub kind: Option<String>,
    pub screen_revision: Option<String>,
    pub workspace_id: Option<String>,
    pub outcome: Option<ferryx_daemon_client::daemon::protocol::AgentOutcome>,
    pub interrupted: bool,
    pub lease_expires_at_ms: Option<i64>,
}

/// What `events` returns. A gap carries the current snapshot instead of a partial tail.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentReplay {
    Events {
        events: Vec<AgentObservation>,
        after_sequence: u64,
    },
    Gap {
        snapshot: Vec<AgentObservation>,
        after_sequence: u64,
    },
}

/// One observation in the durable tail, stamped with the epoch that issued its sequence.
///
/// The epoch is what makes the row orderable at all: sequences restart with the daemon, so a
/// sequence is only comparable with others of the same epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableObservation {
    pub instance: String,
    #[serde(flatten)]
    pub observation: AgentObservation,
}

/// The bounded observation tail a previous run persisted, in the store of record (the daemon
/// machine journal). It is the durable form of this bus's log: same rows, same bound, same
/// `evictedThrough` rule.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationHistory {
    /// The bus epoch that issued these sequences. `None` until a reading is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// Highest sequence this epoch issued.
    #[serde(default)]
    pub head: u64,
    /// Highest sequence that fell out of `retained`. A cursor below it missed a reading.
    #[serde(default)]
    pub evicted_through: u64,
    /// The retained tail, oldest first.
    #[serde(default)]
    pub retained: Vec<DurableObservation>,
}

impl ObservationHistory {
    /// Whether nothing was ever persisted, so there is no history for a restart to adopt.
    pub fn is_empty(&self) -> bool {
        self.instance.is_none() && self.retained.is_empty() && self.head == 0
    }

    /// The newest reading per session, the snapshot a gap returns.
    pub fn snapshot(&self) -> Vec<AgentObservation> {
        let mut latest: HashMap<&str, &AgentObservation> = HashMap::new();
        for row in &self.retained {
            latest.insert(row.observation.session_id.as_str(), &row.observation);
        }
        let mut items: Vec<AgentObservation> = latest.into_values().cloned().collect();
        items.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        items
    }

    /// Appends one observation under `instance`, keeping the newest `capacity` rows and moving
    /// `evicted_through` past the ones it drops. Returns whether the tail changed: a row at or
    /// below the newest kept sequence is a retried write, not a second reading.
    ///
    /// A reading of another epoch replaces the tail. Two epochs are never spliced: their
    /// sequences overlap and a cursor of one orders nothing in the other.
    pub fn push(
        &mut self,
        instance: &str,
        observation: &AgentObservation,
        capacity: usize,
    ) -> bool {
        let capacity = capacity.max(1);
        if self.instance.as_deref() != Some(instance) {
            *self = Self {
                instance: Some(instance.to_string()),
                head: 0,
                evicted_through: 0,
                retained: Vec::new(),
            };
        }
        if self
            .retained
            .last()
            .is_some_and(|row| row.observation.sequence >= observation.sequence)
        {
            return false;
        }
        self.head = self.head.max(observation.sequence);
        self.retained.push(DurableObservation {
            instance: instance.to_string(),
            observation: observation.clone(),
        });
        while self.retained.len() > capacity {
            if let Some(evicted) = self.retained.first().cloned() {
                self.evicted_through = self.evicted_through.max(evicted.observation.sequence);
                self.retained.remove(0);
            }
        }
        true
    }
}

/// Receives every logged observation with the epoch that issued it, for the durable journal.
/// It runs on the publishing thread, outside the bus lock, and must not block.
pub type ObservationSink = Arc<dyn Fn(&str, &AgentObservation) + Send + Sync>;

/// One durable write the journal's single writer performs for the bus.
#[derive(Debug, Clone, PartialEq)]
pub enum JournalUpdate {
    Removed(String),
    /// A session's newest stamps changed.
    Stamps(String, SessionStamps),
    /// One observation was logged under the bus epoch.
    Observed(String, AgentObservation),
}

/// One batch of journal updates, gathered for a single journal write.
#[derive(Debug, Clone, Default)]
pub struct JournalBatch {
    pub removed: std::collections::BTreeSet<String>,
    /// The newest stamps per session this batch carried.
    pub stamps: std::collections::BTreeMap<String, SessionStamps>,
    /// Observations to append, oldest first, at most [`AGENT_EVENT_RETAIN`] of them.
    pub observations: Vec<(String, AgentObservation)>,
}

/// How many observations one journal write appends. More than the tail can retain would only be
/// trimmed away again, so a busy window keeps the newest.
pub const JOURNAL_OBSERVATIONS_PER_WRITE: usize = AGENT_EVENT_RETAIN;

struct Log {
    revision: u64,
    /// The newest [`AttentionRecord::observed_at_ms`] handed out. Every record takes a strictly
    /// greater one, so two readings of a session order by it exactly as their contents were read.
    observed_stamp: i64,
    /// Highest sequence a cursor may no longer ask from. Two things raise it: an observation that
    /// fell out of `retained` (the cursor missed a reading), and a refused epoch whose sequences
    /// this run cannot attribute (`start_above`). Sequences are shared with other machine events,
    /// so a hole in `retained` alone is not a gap.
    evicted_through: u64,
    retained: VecDeque<AgentObservation>,
    latest: HashMap<String, AgentObservation>,
    /// Stamps a previous daemon run persisted, until this run's first reading of the session
    /// replaces them. Never part of `latest`, `snapshot` or a replay: a seed is not a reading.
    seeds: HashMap<String, SessionStamps>,
    /// The read store: per session, the current attention episode and whether it was
    /// acknowledged. Kept apart from drafts so an observer tick never undoes an acknowledgement.
    reads: HashMap<String, ReadMark>,
    /// Per session, the person's triage of an attention episode. Never journaled with the
    /// stamps: see [`SessionTriage`].
    triage: HashMap<String, SessionTriage>,
    /// Structured prompt action attached to the session's current attention episode.
    /// In-memory only: never enters [`SessionStamps`].
    prompt_actions: HashMap<String, (String, PromptAction)>,
    /// Last episode per session that already received a prompt-action response.
    settled_prompt_episodes: HashMap<String, String>,
    /// Latest completion outcome per session (cleared when returning to Working).
    outcomes: HashMap<String, ferryx_daemon_client::daemon::protocol::AgentOutcome>,
    /// Epoch ms when each session entered `Working` for its current turn.
    working_since_ms: HashMap<String, i64>,
    /// Measured duration (ms) of each session's last completed turn, cleared on the next `Working`.
    last_turn_duration_ms: HashMap<String, u64>,
    capacity: usize,
}

/// Request to respond to a structured [`PromptAction`] on a specific attention episode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RespondPromptAction {
    pub episode_id: String,
    pub action_choice: String,
}

/// Outcome returned when a [`RespondPromptAction`] is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptActionOutcome {
    pub session_id: String,
    pub episode_id: String,
    pub action_choice: String,
    pub action: Option<PromptAction>,
}

/// Why a [`RespondPromptAction`] was refused. Nothing was mutated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "camelCase")]
pub enum PromptActionError {
    /// The episode is no longer active, already settled, or belongs to a different session.
    EpisodeSettled,
    /// The chosen action is empty or not allowed for the prompt.
    InvalidChoice { choice: String },
}

/// One consistent reading of a session's attention facts; see [`AgentEventBus::attention_record`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttentionRecord {
    pub episode_id: Option<String>,
    pub completed_at_ms: Option<i64>,
    pub last_seen_at_ms: Option<i64>,
    pub read: bool,
    pub observed_at_ms: i64,
}

/// One session's triage of an attention episode: settled (done), snoozed, or open.
///
/// Kept apart from [`ReadMark`] on purpose. The read mark travels inside [`SessionStamps`] into
/// the step-55 machine journal, whose readers refuse unknown fields; a populated triage field
/// must never reach that file. Triage is persisted in the companion store
/// (`remote::companion_state::SessionTriageMark`) and restored with [`AgentEventBus::seed_triage`].
/// A mark belongs to one episode: when the session opens a new episode the mark is no longer
/// effective, so a settled or snoozed session wakes up.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTriage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_revision: Option<u64>,
    /// The (settled, snooze) pair the last mark replaced, which an undo restores. In memory
    /// only: an undo after a daemon restart reopens the episode.
    #[serde(skip)]
    previous: Option<(Option<u64>, Option<u64>)>,
}

impl SessionTriage {
    /// The wire state of the mark.
    pub fn state(&self) -> TriageState {
        match (self.settled_at_ms, self.snooze_until_ms) {
            (Some(_), _) => TriageState::Done,
            (None, Some(_)) => TriageState::Snoozed,
            (None, None) => TriageState::Open,
        }
    }

    pub fn revision(&self) -> u64 {
        self.triage_revision.unwrap_or(0)
    }

    /// A mark for `episode`, carrying `revision` and nothing else.
    fn open(episode: Option<String>, revision: Option<u64>) -> Self {
        Self {
            episode,
            triage_revision: revision,
            ..Self::default()
        }
    }

    /// A mark as the companion store persisted it, for [`AgentEventBus::seed_triage`]. It has
    /// nothing to undo: the replaced mark lived in the previous run's memory only.
    pub fn persisted(
        episode: Option<String>,
        settled_at_ms: Option<u64>,
        snooze_until_ms: Option<u64>,
        revision: u64,
    ) -> Self {
        Self {
            episode,
            settled_at_ms,
            snooze_until_ms,
            triage_revision: Some(revision),
            previous: None,
        }
    }
}

/// A triage change the person asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriageChange {
    pub state: TriageState,
    pub snooze_until_ms: Option<u64>,
    pub expected_episode: Option<String>,
    pub expected_revision: Option<u64>,
}

/// Why a triage change was refused. Nothing changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriageRefusal {
    /// The session moved on to another episode than the one the caller triaged.
    StaleEpisode,
    /// Another device changed the triage after the revision the caller saw.
    StaleRevision,
    /// A snooze needs a wake time in the future.
    InvalidSnooze,
}

/// The effective mark of `session_id`: its stored mark while that still names the current
/// episode, else an open mark for the current episode that keeps the revision counting.
fn effective_triage(log: &Log, session_id: &str) -> SessionTriage {
    let episode = log
        .reads
        .get(session_id)
        .and_then(|mark| mark.episode.clone());
    match log.triage.get(session_id) {
        Some(mark) if mark.episode == episode => mark.clone(),
        Some(mark) => SessionTriage::open(episode, mark.triage_revision),
        None => SessionTriage::open(episode, None),
    }
}

/// One session's current attention episode and whether the owner acknowledged it.
///
/// The episode is `prompt:<promptId>` while a prompt is open, and `done:<stateSince>` from the
/// moment a session leaves `working` for `idle` or `unknown`. A new episode starts unread; an
/// acknowledgement marks the current one read and never answers or resolves the prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadMark {
    pub episode: Option<String>,
    pub read: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_ms: Option<i64>,
}

/// What a session's state and screen timestamps depend on: the state and screen revision they
/// were measured against, so a later reading can tell whether each one changed. This is what
/// the journal keeps per session across a daemon restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStamps {
    pub state: AgentControlState,
    pub screen_revision: Option<String>,
    pub state_since_ms: Option<i64>,
    pub screen_changed_at_ms: Option<i64>,
    /// The session's read mark, journaled with its stamps so a restart or handover keeps an
    /// acknowledgement. Absent in journals written before read state existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<ReadMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_ms: Option<i64>,
}

impl SessionStamps {
    fn of(observation: &AgentObservation, read: Option<&ReadMark>) -> Self {
        Self {
            state: observation.state,
            screen_revision: observation.screen_revision.clone(),
            state_since_ms: observation.state_since_ms,
            screen_changed_at_ms: observation.screen_changed_at_ms,
            read: read.cloned(),
            completed_at_ms: observation.completed_at_ms,
            last_seen_at_ms: observation.last_seen_at_ms,
            lease_expires_at_ms: observation.lease_expires_at_ms,
        }
    }
}

/// Receives a session's stamps whenever a reading changes them.
pub type StampSink = Arc<dyn Fn(&str, &SessionStamps) + Send + Sync>;

/// Receives the session id whenever `remove_session` clears a pane from the bus.
pub type RemovalSink = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
struct JournalBatchAccum {
    removed: std::collections::BTreeSet<String>,
    stamps: std::collections::BTreeMap<String, SessionStamps>,
    observations: VecDeque<(String, AgentObservation)>,
}

impl From<JournalBatchAccum> for JournalBatch {
    fn from(accum: JournalBatchAccum) -> Self {
        Self {
            removed: accum.removed,
            stamps: accum.stamps,
            observations: accum.observations.into(),
        }
    }
}

/// One update folded into the batch: stamps keep only the newest per session, observations keep
/// every row in arrival order (a replay is a sequence, not a set).
fn push_update(batch: &mut JournalBatchAccum, update: JournalUpdate) {
    match update {
        JournalUpdate::Removed(id) => {
            batch.stamps.remove(&id);
            batch.observations.retain(|(_, row)| row.session_id != id);
            batch.removed.insert(id);
        }
        JournalUpdate::Stamps(id, stamps) => {
            batch.removed.remove(&id);
            batch.stamps.insert(id, stamps);
        }
        JournalUpdate::Observed(instance, observation) => {
            batch.observations.push_back((instance, observation));
            while batch.observations.len() > JOURNAL_OBSERVATIONS_PER_WRITE {
                batch.observations.pop_front();
            }
        }
    }
}

/// Waits for one update, then keeps collecting for `window`, keeping only the newest stamps per
/// session and every observation in order. Returns `None` once the channel is closed with nothing
/// left. A busy session moves its screen revision many times a second; the journal is rewritten
/// and synced per batch, not per reading. The `bool` is true when the channel closed, so the
/// caller writes this batch and stops.
pub fn next_journal_batch(
    updates: &std::sync::mpsc::Receiver<JournalUpdate>,
    window: Duration,
) -> Option<(JournalBatch, bool)> {
    let mut batch = JournalBatchAccum::default();
    push_update(&mut batch, updates.recv().ok()?);
    let deadline = std::time::Instant::now() + window;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match updates.recv_timeout(left) {
            Ok(update) => push_update(&mut batch, update),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return Some((batch.into(), false)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Some((batch.into(), true));
            }
        }
    }
}

/// Which inputs reached each pane, in arrival order. A delivery reads it to tell whether a turn
/// start can only have been caused by its own input.
#[derive(Default)]
struct InputLedger {
    /// Last mark issued; marks count up across every session.
    issued: u64,
    sessions: HashMap<String, SessionInputs>,
    /// When this bus began recording inputs (bus clock, ms): nothing earlier is known.
    since_ms: i64,
}

#[derive(Default)]
struct SessionInputs {
    /// (mark, request id of the input, `None` when it had none; bus clock when it arrived).
    marks: VecDeque<(u64, Option<String>, i64)>,
    /// Highest mark that fell out of `marks`.
    evicted_through: u64,
    /// When the newest mark that fell out of `marks` arrived (bus clock, ms).
    evicted_ms: i64,
    /// The marks of `marks` that answered an open prompt: such keys continue the turn that
    /// asked, they start none.
    answers: VecDeque<u64>,
    /// The newest mark of any request, raw keys included. Never evicted.
    last: Option<LastMark>,
}

/// When the newest input reached a pane, and how far the observer had got by then.
#[derive(Clone, Copy)]
struct LastMark {
    mark: u64,
    at: tokio::time::Instant,
    /// [`AgentEventBus::head`] read right AFTER the mark was issued (`u64::MAX` until then): a
    /// reading with a higher sequence was allocated after the input went out.
    head: u64,
}

/// The last assistant line of each session, from the latest-started read that has finished.
#[derive(Default)]
struct LineReads {
    started: u64,
    newest: HashMap<String, (u64, Option<String>)>,
}

/// Shared machine-events sequence stream attached to [`AgentEventBus`].
pub trait MachineEventSink: Send + Sync {
    /// Current head of the shared sequence domain.
    fn sequence(&self) -> u64;
    /// Raise the sequence floor so restarted readings never reuse persisted numbers.
    fn resume_sequence(&self, floor: u64);
    /// Publish one event into the shared stream and return its assigned sequence.
    fn publish_sequenced(
        &self,
        kind: &str,
        workspace: Option<&str>,
        session: Option<&str>,
        payload: Value,
    ) -> u64;
}

/// Structured failure from evaluating an `expected_conversation_id` precondition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationGuardError {
    /// The supplied `expected_conversation_id` was malformed (empty, control chars, or too long).
    Invalid(&'static str),
    /// The session's active `provider_session_id` is not currently known.
    IdentityUnknown { expected: String },
    /// The session's active `provider_session_id` differs from the caller's precondition.
    Mismatch { expected: String, actual: String },
}

impl ConversationGuardError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "INVALID_REQUEST",
            Self::IdentityUnknown { .. } => super::CONVERSATION_IDENTITY_UNKNOWN_CODE,
            Self::Mismatch { .. } => super::CONVERSATION_MISMATCH_CODE,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Invalid(reason) => (*reason).to_string(),
            Self::IdentityUnknown { expected } => format!(
                "active conversation identity is unknown; refused delivery expecting `{expected}`"
            ),
            Self::Mismatch { expected, actual } => {
                format!("active conversation `{actual}` does not match expected `{expected}`")
            }
        }
    }

    pub fn details_json(&self) -> serde_json::Value {
        match self {
            Self::Invalid(_) => serde_json::Value::Null,
            Self::IdentityUnknown { expected } => serde_json::json!({
                "expected": expected,
                "actual": serde_json::Value::Null,
            }),
            Self::Mismatch { expected, actual } => serde_json::json!({
                "expected": expected,
                "actual": actual,
            }),
        }
    }
}

/// The agent holding one pane, as far as the typing gate cares.
#[derive(Debug, Clone, Copy)]
struct AgentPresence {
    /// [`AgentEventBus::head`] when the agent was first seen in the pane: readings at or before
    /// it are older than the agent.
    since: u64,
    /// The agent's own hook or extension reports its state, so only its own idle proves it booted.
    reports: bool,
    booted: bool,
    /// The agent ran before this daemon started (a handover or an adopted pane): an idle screen
    /// proves it is up, even one read before this bus first saw it, as its own report of that
    /// idle may have gone to the earlier daemon.
    adopted: bool,
    /// Which arrival on this bus this is: a later agent in the same pane has a higher one.
    arrival: u64,
    /// This bus's clock when the agent was first seen in the pane.
    noted_ms: i64,
}

/// Retained agent-control observations. Publishing also forwards a slim machine event when the
/// machine stream is attached.
pub struct AgentEventBus {
    /// Ephemeral, verified observer liveness; never restored from durable state.
    leases: Mutex<HashMap<String, i64>>,
    /// Latest observed `provider_session_id` per PTY session, populated from agent hooks and
    /// session discovery probes. Used to enforce `expected_conversation_id` preconditions.
    provider_sessions: Mutex<HashMap<String, String>>,
    /// The permission requests each session's agent holds open, as its extension last reported.
    permissions: Mutex<HashMap<String, Vec<ferryx_remote_chat::types::PendingPermission>>>,
    /// The agent each pane holds now, as the daemon last said, with whether it finished starting.
    agents: Mutex<HashMap<String, AgentPresence>>,
    /// Panes whose agent started before this daemon did ([`AgentEventBus::note_adopted`]).
    adopted: Mutex<std::collections::HashSet<String>>,
    /// When each session's agent last reported its own state (bus clock, ms), repeated reports
    /// of the same state included: a turn that keeps reporting is running.
    reported: Mutex<HashMap<String, i64>>,
    /// Counts agent arrivals, so each one is told apart from the next in the same pane.
    arrivals: std::sync::atomic::AtomicU64,
    /// Latest structured child result report per session (including 3-way exit classifications).
    child_results: Mutex<HashMap<String, ChildResultReport>>,
    /// Broadcast channel for structured child result reports so multi-session waiters wake
    /// immediately when a delegated child finishes or exits without a report.
    child_result_tx: broadcast::Sender<ChildResultReport>,
    log: Mutex<Log>,
    stamp_sink: Mutex<Option<StampSink>>,
    /// The durable journal's receiver of logged observations. Installed by the same writer that
    /// takes the stamps, so the journal keeps one writer.
    observation_sink: Mutex<Option<ObservationSink>>,
    removal_sink: Mutex<Option<RemovalSink>>,
    /// Per session: held by one reader from its first content read until it takes its stamp.
    observations: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    lines: Mutex<LineReads>,
    tx: broadcast::Sender<AgentObservation>,
    /// The id of every session [`Self::remove_session`] removed, with [`Self::head`] at its
    /// removal, so machine sockets can tell their peers the session is gone and drop its older
    /// readings.
    removed_tx: broadcast::Sender<(String, u64)>,
    /// Advisory `referenceHistoryChanged` frames. A relay forwards these bytes opaquely.
    history_tx: broadcast::Sender<String>,
    /// The panes a person pressed an interrupt key in (Ctrl-C, or Escape alone), outside any
    /// `Stop` request: their typed messages are stopped, not left running until judged.
    interrupts_tx: broadcast::Sender<String>,
    machine_events: Mutex<Option<Arc<dyn MachineEventSink>>>,
    local_sequence: Mutex<u64>,
    inputs: Mutex<InputLedger>,
    /// Per pane, the reading a turn-over proof covers: the agent reported itself working, but the
    /// transcript shows that turn ended, so it takes input while only background work goes on
    /// ([`AgentEventBus::note_turn_over`]).
    turn_over: Mutex<HashMap<String, i64>>,
    /// How often the per-session readers (`latest`, `state_of`) took the log lock.
    #[cfg(any(test, feature = "test-support"))]
    reader_locks: std::sync::atomic::AtomicU64,
    /// This bus's observer epoch. Sequences restart with the daemon, so a sequence is only
    /// comparable with others of the same epoch; run ids and wait replies carry it. Every run
    /// mints a fresh one on first use, including a run that adopts the durable journal: the
    /// persisted rows outlived their epoch, which no later run can speak for.
    instance: OnceLock<String>,
    /// Epoch ms clock for the state and screen timestamps; tests inject a fixed one.
    now_ms: Box<dyn Fn() -> i64 + Send + Sync>,
}

fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// The (state since, screen changed at) pair for `draft` against the session's previous
/// reading: an unchanged state or screen revision keeps its time, a changed one takes `now`.
/// With no reading yet in this run, the stamps a previous run persisted stand in for it, so a
/// restart does not move either time.
fn stamps(log: &Log, draft: &ObservationDraft, now: i64) -> (Option<i64>, Option<i64>) {
    let previous = effective_stamps(log, &draft.session_id);
    let state_since = match &previous {
        Some(seen) if seen.state == draft.state => seen.state_since_ms,
        _ => Some(now),
    };
    let screen_changed_at = match &previous {
        Some(seen) if seen.screen_revision == draft.screen_revision => seen.screen_changed_at_ms,
        _ => Some(now),
    };
    (state_since, screen_changed_at)
}

/// The session's newest stamps: its latest reading in this run, else a persisted seed.
fn effective_stamps(log: &Log, session_id: &str) -> Option<SessionStamps> {
    log.latest
        .get(session_id)
        .map(|seen| SessionStamps::of(seen, log.reads.get(session_id)))
        .or_else(|| log.seeds.get(session_id).cloned())
}

/// The episode-key prefix of a completion, followed by the edge's `state_since`.
const DONE_EPISODE: &str = "done:";

/// The episode a reading opens, if it opens one: an open prompt is its own episode, and a
/// `working` -> `idle`/`unknown` edge is a completion keyed by when it happened. Any other
/// reading continues the current episode.
fn opened_episode(
    previous: Option<AgentControlState>,
    draft: &ObservationDraft,
    state_since_ms: Option<i64>,
) -> Option<String> {
    if draft.interrupted && draft.outcome.is_none() {
        return None;
    }
    if draft.outcome.is_some() {
        return Some(format!(
            "{DONE_EPISODE}{}",
            state_since_ms.unwrap_or_default()
        ));
    }
    if let Some(prompt_id) = &draft.prompt_id {
        return Some(format!("prompt:{prompt_id}"));
    }
    let done = draft.state == AgentControlState::Idle
        || (draft.state == AgentControlState::Unknown
            && draft.state_source != AgentStateSource::None);
    if (done && previous == Some(AgentControlState::Working))
        || (draft.state == AgentControlState::Idle && previous == Some(AgentControlState::Blocked))
    {
        return Some(format!(
            "{DONE_EPISODE}{}",
            state_since_ms.unwrap_or_default()
        ));
    }
    None
}

/// The read mark `draft` leaves: a new episode starts unread, a continued one keeps its mark.
/// `ack` names the episode an acknowledgement saw; it marks the resulting episode read only when
/// that is still the one, so a prompt that opened in between stays unread.
fn next_read(
    log: &Log,
    draft: &ObservationDraft,
    _state_since_ms: Option<i64>,
    ack: Option<&Option<String>>,
    now: i64,
) -> Option<ReadMark> {
    let previous = effective_stamps(log, &draft.session_id).map(|seen| seen.state);
    let current = log.reads.get(&draft.session_id);
    let continuing_outcome = draft.outcome.is_some()
        && previous == Some(draft.state)
        && current.is_some_and(|mark| {
            mark.episode
                .as_deref()
                .is_some_and(|ep| ep.starts_with(DONE_EPISODE))
        });
    let opening = if ack.is_some() || continuing_outcome {
        None
    } else {
        opened_episode(previous, draft, Some(now))
    };
    let last_seen = current.and_then(|mark| mark.last_seen_at_ms);
    let mut mark = match opening {
        // A done edge always leaves `working`, so it is a new completion even when its time
        // repeats the last one's; a prompt is new only under a new id.
        Some(episode)
            if episode.starts_with(DONE_EPISODE)
                || current.and_then(|mark| mark.episode.as_ref()) != Some(&episode) =>
        {
            Some(ReadMark {
                // A completion is read once `last_seen >= completed`, so it must land strictly
                // after the watermark the last acknowledgement left: one in the same millisecond
                // (or under a clock that stepped back) would otherwise open already read.
                completed_at_ms: if episode.starts_with(DONE_EPISODE) {
                    Some(last_seen.map_or(now, |seen| now.max(seen.saturating_add(1))))
                } else {
                    current.and_then(|mark| mark.completed_at_ms)
                },
                last_seen_at_ms: last_seen,
                lease_expires_at_ms: draft.lease_expires_at_ms,
                episode: Some(episode),
                read: false,
            })
        }
        _ => current.cloned().or_else(|| {
            ack.map(|_| ReadMark {
                episode: None,
                read: false,
                completed_at_ms: None,
                last_seen_at_ms: None,
                lease_expires_at_ms: draft.lease_expires_at_ms,
            })
        }),
    };
    if let Some(mark) = mark.as_mut() {
        if draft.state == AgentControlState::Working && previous != Some(AgentControlState::Working)
        {
            mark.completed_at_ms = None;
        }
        mark.lease_expires_at_ms = draft.lease_expires_at_ms;
        if ack.is_some_and(|acked| *acked == mark.episode) {
            mark.read = true;
            // The watermark covers the completion it acknowledges, even one stamped ahead of `now`.
            let seen = mark.last_seen_at_ms.unwrap_or(now).max(now);
            mark.last_seen_at_ms = Some(mark.completed_at_ms.map_or(seen, |done| seen.max(done)));
        }
    }
    mark
}

/// The draft that reproduces `observation`, for re-recording it.
fn draft_of(observation: &AgentObservation) -> ObservationDraft {
    ObservationDraft {
        session_id: observation.session_id.clone(),
        state: observation.state,
        state_source: observation.state_source,
        tier: observation.tier,
        prompt_id: observation.prompt_id.clone(),
        kind: observation.kind.clone(),
        screen_revision: observation.screen_revision.clone(),
        workspace_id: None,
        outcome: None,
        interrupted: false,
        lease_expires_at_ms: observation.lease_expires_at_ms,
    }
}

fn mark_is_read(mark: &ReadMark) -> bool {
    mark.read
        || (mark
            .episode
            .as_deref()
            .is_some_and(|ep| ep.starts_with(DONE_EPISODE))
            && mark
                .completed_at_ms
                .zip(mark.last_seen_at_ms)
                .is_some_and(|(done, seen)| seen >= done))
}

impl AgentEventBus {
    pub fn new(capacity: usize) -> Self {
        Self::with_clock(capacity, Box::new(system_now_ms))
    }

    pub fn with_clock(capacity: usize, now_ms: Box<dyn Fn() -> i64 + Send + Sync>) -> Self {
        let capacity = capacity.max(1);
        let (tx, _) = broadcast::channel(capacity);
        let (history_tx, _) = broadcast::channel(64);
        let (removed_tx, _) = broadcast::channel(64);
        let (interrupts_tx, _) = broadcast::channel(64);
        let (child_result_tx, _) = broadcast::channel(64);
        Self {
            log: Mutex::new(Log {
                revision: 0,
                observed_stamp: 0,
                evicted_through: 0,
                retained: VecDeque::new(),
                latest: HashMap::new(),
                seeds: HashMap::new(),
                reads: HashMap::new(),
                triage: HashMap::new(),
                prompt_actions: HashMap::new(),
                settled_prompt_episodes: HashMap::new(),
                outcomes: HashMap::new(),
                working_since_ms: HashMap::new(),
                last_turn_duration_ms: HashMap::new(),
                capacity,
            }),
            stamp_sink: Mutex::new(None),
            observation_sink: Mutex::new(None),
            removal_sink: Mutex::new(None),
            observations: Mutex::new(HashMap::new()),
            lines: Mutex::default(),
            tx,
            removed_tx,
            history_tx,
            interrupts_tx,
            machine_events: Mutex::new(None),
            local_sequence: Mutex::new(0),
            inputs: Mutex::new(InputLedger {
                since_ms: now_ms(),
                ..InputLedger::default()
            }),
            turn_over: Mutex::new(HashMap::new()),
            #[cfg(any(test, feature = "test-support"))]
            reader_locks: std::sync::atomic::AtomicU64::new(0),
            instance: OnceLock::new(),
            now_ms,
            leases: Mutex::new(HashMap::new()),
            provider_sessions: Mutex::new(HashMap::new()),
            permissions: Mutex::new(HashMap::new()),
            agents: Mutex::new(HashMap::new()),
            adopted: Mutex::new(std::collections::HashSet::new()),
            reported: Mutex::new(HashMap::new()),
            arrivals: std::sync::atomic::AtomicU64::new(0),
            child_results: Mutex::new(HashMap::new()),
            child_result_tx,
        }
    }

    /// Record a structured child result report (or 3-way report-less exit classification) for a
    /// session and wake any multi-session waiters watching that session.
    pub fn record_child_result(&self, report: ChildResultReport) {
        self.child_results
            .lock()
            .insert(report.session_id.clone(), report.clone());
        let _ = self.child_result_tx.send(report);
    }

    /// Return the latest recorded structured child result report for `session_id`, if any.
    pub fn child_result(&self, session_id: &str) -> Option<ChildResultReport> {
        self.child_results.lock().get(session_id).cloned()
    }

    /// Subscribe to structured child result reports published from now on.
    pub fn subscribe_child_results(&self) -> broadcast::Receiver<ChildResultReport> {
        self.child_result_tx.subscribe()
    }

    /// Replaces the permission requests the session's agent says it holds open.
    pub fn set_permissions(
        &self,
        session_id: &str,
        pending: Vec<ferryx_remote_chat::types::PendingPermission>,
    ) {
        let mut permissions = self.permissions.lock();
        if pending.is_empty() {
            permissions.remove(session_id);
        } else {
            permissions.insert(session_id.to_string(), pending);
        }
    }

    pub fn permissions(
        &self,
        session_id: &str,
    ) -> Vec<ferryx_remote_chat::types::PendingPermission> {
        self.permissions
            .lock()
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Records (or clears, when `None` or empty) the latest observed `provider_session_id` for a
    /// PTY session. Populated from agent hooks and session discovery probes.
    pub fn set_provider_session_id(&self, session_id: &str, provider_session_id: Option<&str>) {
        let mut sessions = self.provider_sessions.lock();
        match provider_session_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            Some(id) => {
                sessions.insert(session_id.to_string(), id.to_string());
            }
            None => {
                sessions.remove(session_id);
            }
        }
    }

    /// Returns the latest observed `provider_session_id` for `session_id`, if known.
    pub fn provider_session_id(&self, session_id: &str) -> Option<String> {
        self.provider_sessions.lock().get(session_id).cloned()
    }

    /// Records whether an agent holds `session_id` now. An agent that takes the pane starts
    /// booting at the current head; one that leaves it takes its conversation with it, so a send
    /// bound to that conversation can never land in whatever runs next. `reports` says the
    /// agent's own hook or extension reported a state since it took the pane.
    pub fn note_agent(&self, session_id: &str, present: bool, reports: bool) {
        if !present {
            if self.agents.lock().remove(session_id).is_some() {
                self.provider_sessions.lock().remove(session_id);
                self.permissions.lock().remove(session_id);
            }
            self.adopted.lock().remove(session_id);
            return;
        }
        let since = self.head();
        let adopted = self.adopted.lock().contains(session_id);
        // An idle report the agent itself made already proves it is up, even when it was read
        // before its presence was noted here: the presence feed and the observer both wake on
        // the same agent state, in either order, and a hooked agent that is idle reports nothing
        // more. A screen-only idle read before the presence may still be the shell's.
        let idle = self.latest(session_id).is_some_and(|reading| {
            reading.state == AgentControlState::Idle
                && reading.prompt_id.is_none()
                && (adopted || reading.state_source == AgentStateSource::Provider)
        });
        let mut agents = self.agents.lock();
        let presence = agents
            .entry(session_id.to_string())
            .or_insert_with(|| AgentPresence {
                // An agent an earlier daemon started is settled by any reading of this run, and
                // already by an idle one read before.
                since: if adopted { 0 } else { since },
                reports: false,
                booted: idle,
                adopted,
                arrival: self
                    .arrivals
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    .saturating_add(1),
                noted_ms: (self.now_ms)(),
            });
        presence.reports |= reports;
    }

    /// `session_id`'s pane ran before this daemon started (a handover passed it on, or it was
    /// adopted): an agent in it may have been idle for long, and its own report of that idle went
    /// to the earlier daemon. An idle screen reading, even one read before the agent is noted,
    /// proves it is up.
    pub fn note_adopted(&self, session_id: &str) {
        self.adopted.lock().insert(session_id.to_string());
        let idle = self.latest(session_id).is_some_and(|reading| {
            reading.state == AgentControlState::Idle && reading.prompt_id.is_none()
        });
        if let Some(presence) = self.agents.lock().get_mut(session_id) {
            presence.adopted = true;
            presence.since = 0;
            presence.booted |= idle;
        }
    }

    /// Names the agent holding `session_id` now, as this bus run saw it arrive. A send queued
    /// under one mark is never bound to the conversation of an agent with another: that agent
    /// started after the send was written.
    pub fn agent_mark(&self, session_id: &str) -> Option<String> {
        let arrival = self.agents.lock().get(session_id)?.arrival;
        Some(format!("{}:{arrival}", self.instance()))
    }

    /// The agent of `session_id` left the pane, or its process ended: forget it and its
    /// conversation.
    pub fn agent_left(&self, session_id: &str) {
        self.agents.lock().remove(session_id);
        self.adopted.lock().remove(session_id);
        self.provider_sessions.lock().remove(session_id);
        self.permissions.lock().remove(session_id);
    }

    /// Whether the agent holding `session_id` finished starting: it was read idle, with no prompt,
    /// after it took the pane, from its own report when it reports at all. A quiet screen before
    /// the agent started never counts.
    pub fn agent_booted(&self, session_id: &str) -> bool {
        self.agents
            .lock()
            .get(session_id)
            .is_some_and(|presence| presence.booted)
    }

    /// The bus clock when the agent holding `session_id` was first seen, while it is one that
    /// has not booted by a reading and does not report its own state: only then may a quiet
    /// screen settle it (`delivery::pane_verdict`).
    pub fn unreported_agent_noted_ms(&self, session_id: &str) -> Option<i64> {
        self.agents
            .lock()
            .get(session_id)
            .filter(|presence| !presence.booted && !presence.reports)
            .map(|presence| presence.noted_ms)
    }

    fn note_boot_reading(&self, observation: &AgentObservation) {
        let mut agents = self.agents.lock();
        let Some(presence) = agents.get_mut(&observation.session_id) else {
            return;
        };
        if !presence.booted
            && observation.sequence > presence.since
            && observation.state == AgentControlState::Idle
            && observation.prompt_id.is_none()
            && (observation.state_source == AgentStateSource::Provider
                || !presence.reports
                || presence.adopted)
        {
            presence.booted = true;
        }
    }

    /// Enforces an `expected_conversation_id` precondition for `session_id`.
    /// Uses the bus's latest observed `provider_session_id`, falling back to `fallback_actual`
    /// (e.g., from `SessionService`) if the bus has not yet observed one.
    pub fn check_expected_conversation_id(
        &self,
        session_id: &str,
        expected: &str,
        fallback_actual: Option<&str>,
    ) -> Result<(), ConversationGuardError> {
        let expected = super::validate_expected_conversation_id(expected)
            .map_err(ConversationGuardError::Invalid)?;
        let actual = self.provider_session_id(session_id).or_else(|| {
            fallback_actual
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(ToString::to_string)
        });
        match actual {
            None => Err(ConversationGuardError::IdentityUnknown {
                expected: expected.to_string(),
            }),
            Some(actual) if actual != expected => Err(ConversationGuardError::Mismatch {
                expected: expected.to_string(),
                actual,
            }),
            Some(_) => Ok(()),
        }
    }

    /// The observer epoch of every sequence this bus issues.
    pub fn instance(&self) -> &str {
        self.instance
            .get_or_init(|| uuid::Uuid::new_v4().simple().to_string())
            .as_str()
    }

    /// Resumes durable history before observers start or readings are published.
    /// Rows are retained for snapshots, while replay cursors use this process's epoch.
    /// Returns whether the history was adopted.
    pub fn adopt_history(&self, history: ObservationHistory) -> bool {
        if history.is_empty() {
            return false;
        }
        let ObservationHistory {
            instance,
            head,
            evicted_through,
            retained: rows,
        } = history;
        let Some(instance) = instance else {
            return false;
        };
        let current_instance = self.instance().to_owned();
        let warm = {
            let log = self.log.lock();
            !log.retained.is_empty() || log.revision > 0
        };
        if warm {
            self.start_above(&instance, head, evicted_through);
            return false;
        }
        let mut retained: VecDeque<AgentObservation> = rows
            .into_iter()
            .filter(|row| row.instance == instance)
            .map(|row| row.observation)
            .collect();
        let mut log = self.log.lock();
        let newest = retained.back().map_or(0, |last| last.sequence);
        log.revision = head.max(newest);
        // A stored head with no rows left means the tail was dropped out of band: every reading
        // up to the head is gone, so a cursor below it is a gap, never an empty "nothing new".
        log.evicted_through = log.revision.max(evicted_through);
        log.capacity = log.capacity.max(retained.len());
        for observation in retained.drain(..) {
            log.latest
                .insert(observation.session_id.clone(), observation.clone());
            push_retained_sorted(&mut log.retained, observation);
        }
        let working_starts: Vec<(String, i64)> = log
            .latest
            .iter()
            .filter_map(|(session_id, observation)| {
                (observation.state == AgentControlState::Working)
                    .then_some(observation.state_since_ms)
                    .flatten()
                    .map(|since| (session_id.clone(), since))
            })
            .collect();
        for (session_id, since) in working_starts {
            log.working_since_ms.insert(session_id, since);
        }
        // The resumed rows are the session's newest readings, so `latest` holds them; the read
        // store is left to the stamps seeded just before, which carry the acknowledgement an
        // ack may have made after the last resumed row.
        let revision = log.revision;
        drop(log);
        {
            let mut sequence = self.local_sequence.lock();
            *sequence = (*sequence).max(revision);
        }
        self.raise_machine_events_floor(revision);
        tracing::debug!(
            stored_instance = instance,
            current_instance,
            revision,
            "adopted agent history as a snapshot under a fresh epoch"
        );
        true
    }

    /// Moves the attached machine-events stream above `floor`, so a reading published after a
    /// restart lands above the resumed rows instead of reusing their sequences.
    fn raise_machine_events_floor(&self, floor: u64) {
        if floor == 0 {
            return;
        }
        if let Some(events) = self.machine_events.lock().clone() {
            events.resume_sequence(floor);
        }
    }

    /// Keeps a bus that refuses a stored history from serving that epoch's cursors: numbering
    /// resumes above the stored head, and every cursor at or below it becomes a gap.
    ///
    /// `replay` takes only a number, so a refusal cannot be detected from the cursor itself: a
    /// cursor of the refused epoch whose number happens to fall inside this run's range is
    /// indistinguishable from one of this run's own. The only honest answer for that range is the
    /// designed recovery — a gap plus the snapshot — which is why the boundary rises on **both**
    /// paths, cold and warm alike. A warm bus gaps its own early rows that share the refused
    /// range for the same reason: they cannot be told apart, so replaying them would be the
    /// splice this rule exists to prevent. Cursors above the refused head are unambiguously this
    /// run's and keep replaying.
    ///
    /// The refused rows are left in the store; the first write of this epoch replaces them there
    /// (`ObservationHistory::push` never splices two epochs).
    fn start_above(&self, refused_instance: &str, head: u64, evicted_through: u64) {
        // `after < evicted_through` is the gap test, so the boundary must sit one past the last
        // refused sequence: a cursor exactly at the refused head has seen a row this run cannot
        // attribute. A history with no head has no refused sequence to cover.
        let boundary = if head == 0 {
            evicted_through
        } else {
            evicted_through.max(head).saturating_add(1)
        };
        let revision = {
            let mut log = self.log.lock();
            log.evicted_through = log.evicted_through.max(boundary);
            log.revision
        };
        {
            let mut sequence = self.local_sequence.lock();
            *sequence = (*sequence).max(revision).max(head);
        }
        self.raise_machine_events_floor(head);
        tracing::debug!(
            refused_instance,
            head,
            boundary,
            "agent observations of another epoch were not resumed; numbering continues above them"
        );
    }

    /// The latest reading of every session, by session id.
    pub fn snapshot(&self) -> Vec<AgentObservation> {
        snapshot_of(&self.log.lock().latest)
    }

    pub fn attach_machine_events<S: MachineEventSink + 'static>(&self, events: Arc<S>) {
        self.attach_machine_events_sink(events);
    }

    pub fn attach_machine_events_sink(&self, events: Arc<dyn MachineEventSink>) {
        // A bus that adopted durable rows keeps their numbers as its floor, while the stream's
        // counter restarts with the daemon; raise it so a new reading cannot reuse one. The log
        // lock is released before the stream is locked: `allocate` holds the stream while it
        // takes the log, and the reverse order here would deadlock.
        let floor = {
            let log = self.log.lock();
            log.revision
        };
        events.resume_sequence(floor);
        *self.machine_events.lock() = Some(events);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentObservation> {
        self.tx.subscribe()
    }

    /// The ids of sessions removed from now on. A lagged receiver no longer knows which sessions
    /// are gone and must have its subscribers read the whole list again.
    pub fn subscribe_removals(&self) -> broadcast::Receiver<(String, u64)> {
        self.removed_tx.subscribe()
    }

    /// A person pressed an interrupt key in `session_id`.
    pub fn note_interrupt(&self, session_id: &str) {
        // No subscriber is the ordinary case on a bus that records no turns.
        let _ = self.interrupts_tx.send(session_id.to_string());
    }

    /// The panes interrupted from now on ([`Self::note_interrupt`]). A lagged receiver no
    /// longer knows which panes were interrupted; their turns are judged as usual.
    pub fn subscribe_interrupts(&self) -> broadcast::Receiver<String> {
        self.interrupts_tx.subscribe()
    }

    /// Subscribe before a history frame is published. A lagged receiver only loses hints.
    pub fn subscribe_history(&self) -> broadcast::Receiver<String> {
        self.history_tx.subscribe()
    }

    /// Emit the contract frame unchanged. No path, content, or model is added here, and a
    /// relay is not asked to interpret it: both event sockets send these bytes as-is.
    pub fn publish_reference_history(
        &self,
        event: &ferryx_remote_chat::types::ReferenceHistoryEvent,
    ) {
        let Ok(frame) = serde_json::to_string(event) else {
            return;
        };
        let _ = self.history_tx.send(frame);
    }

    pub fn latest(&self, session_id: &str) -> Option<AgentObservation> {
        self.reader_log().latest.get(session_id).cloned()
    }

    /// Records that the turn behind `reading` (a working report of the agent's own) is over: the
    /// agent's transcript ends it (its final answer, or the interrupt) and only work it left in
    /// the background goes on. Agents such as maho keep reporting working while a background
    /// shell or monitor runs, which held every message for as long as that work ran. The proof
    /// covers that working episode (its `state_since_ms`) until the next turn can have begun:
    /// input reaching the pane ([`Self::note_input`]), a new report of the agent's own
    /// ([`Self::end_turn_over`]), or any reading that is not working. An agent that goes from one
    /// turn to the next without reporting idle keeps the same `state_since_ms`, so the episode
    /// alone cannot tell the turns apart. A reading taken before the pane's newest input may
    /// predate the turn that input started, so it proves nothing. The reading is sent again so
    /// every waiter re-judges the pane.
    pub fn note_turn_over(&self, reading: &AgentObservation) {
        let Some(since) = reading.state_since_ms else {
            return;
        };
        // Any source: a screen-read working state whose turn the transcript shows over is as stale
        // as a provider's (TableTest AnswerThenReporterSilent: the prompt closing read working).
        if reading.state != AgentControlState::Working {
            return;
        }
        // Held across the input check: `note_input` removes the proof under this lock after its
        // mark is issued, so a proof is either refused here or removed there.
        let mut turn_over = self.turn_over.lock();
        let input_after = self
            .inputs
            .lock()
            .sessions
            .get(&reading.session_id)
            .and_then(|session| session.last)
            .is_some_and(|last| reading.sequence <= last.head);
        if input_after {
            return;
        }
        let previous = turn_over.insert(reading.session_id.clone(), since);
        drop(turn_over);
        if previous != Some(since) {
            let _ = self.tx.send(reading.clone());
        }
    }

    /// Ends the turn-over proof of `session_id`: the agent reported its own state again while the
    /// proof stood, which is a new turn (a background job woke it) unless the report says
    /// otherwise, and an agent that reports working twice without idle gives nothing else to
    /// tell the turns apart ([`Self::note_turn_over`]).
    pub fn end_turn_over(&self, session_id: &str) {
        self.turn_over.lock().remove(session_id);
    }

    /// Whether `reading` is a working report of a turn its transcript showed over
    /// ([`Self::note_turn_over`]).
    pub fn turn_over_covers(&self, reading: &AgentObservation) -> bool {
        reading.state == AgentControlState::Working
            && reading.state_since_ms.is_some()
            && self.turn_over.lock().get(&reading.session_id) == reading.state_since_ms.as_ref()
    }

    /// When `session_id`'s agent last reported its own state, repeated reports included.
    pub fn provider_reported_ms(&self, session_id: &str) -> Option<i64> {
        self.reported.lock().get(session_id).copied()
    }

    /// The session's current state, without copying its reading.
    pub fn state_of(&self, session_id: &str) -> Option<AgentControlState> {
        self.reader_log()
            .latest
            .get(session_id)
            .map(|reading| reading.state)
    }

    fn reader_log(&self) -> parking_lot::MutexGuard<'_, Log> {
        #[cfg(any(test, feature = "test-support"))]
        self.reader_locks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.log.lock()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn reader_lock_count(&self) -> u64 {
        self.reader_locks.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The completion episode of the session's last turn: `Some(state_since)` of the reading
    /// that moved it from working to idle or unknown, until it works again or a prompt opens a
    /// new episode. Read from the read store, so a completion and its read mark are one episode.
    pub fn completion(&self, session_id: &str) -> Option<Option<i64>> {
        let log = self.log.lock();
        if effective_stamps(&log, session_id)
            .is_some_and(|seen| seen.state == AgentControlState::Working)
        {
            return None;
        }
        let since = log
            .reads
            .get(session_id)?
            .episode
            .as_deref()?
            .strip_prefix(DONE_EPISODE)?;
        Some(since.parse().ok())
    }

    /// Numbers a last-line read before it starts; see [`Self::finish_line_read`].
    pub fn begin_line_read(&self) -> u64 {
        let mut lines = self.lines.lock();
        lines.started += 1;
        lines.started
    }

    /// Keeps `line` unless a read started after `ticket` has already finished. Line reads run
    /// outside the observation lock, so a slow one may finish after a newer one.
    pub fn finish_line_read(&self, session_id: &str, ticket: u64, line: Option<String>) {
        let mut lines = self.lines.lock();
        let held = lines.newest.entry(session_id.to_owned()).or_default();
        if ticket > held.0 {
            *held = (ticket, line);
        }
    }

    /// The line of the latest-started read of `session_id` that has finished.
    pub fn last_line(&self, session_id: &str) -> Option<String> {
        self.lines.lock().newest.get(session_id)?.1.clone()
    }

    /// The lock a reader of `session_id` holds while it reads what decides the session's state
    /// and until [`Self::attention_record`] stamps it, so that stamp order is state order.
    pub fn observation_lock(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.observations.lock();
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        locks.entry(session_id.to_owned()).or_default().clone()
    }

    /// The session's episode, completion, last-seen time and read state, read under one lock
    /// together with a stamp (epoch ms on this machine's clock) that is strictly greater than every
    /// stamp issued before. A frame carrying the stamp as its `observedAt` therefore never
    /// orders ahead of a frame whose contents were read after its own.
    pub fn attention_record(&self, session_id: &str) -> AttentionRecord {
        let now = (self.now_ms)();
        let mut log = self.log.lock();
        log.observed_stamp = log.observed_stamp.saturating_add(1).max(now);
        let stamps = effective_stamps(&log, session_id);
        let read = log.reads.get(session_id);
        AttentionRecord {
            episode_id: read.and_then(|mark| mark.episode.clone()),
            completed_at_ms: stamps.as_ref().and_then(|stamps| stamps.completed_at_ms),
            last_seen_at_ms: stamps.and_then(|stamps| stamps.last_seen_at_ms),
            read: read.is_some_and(mark_is_read),
            observed_at_ms: log.observed_stamp,
        }
    }

    pub fn episode_id(&self, session_id: &str) -> Option<String> {
        self.log.lock().reads.get(session_id)?.episode.clone()
    }

    pub fn completed_at_ms(&self, session_id: &str) -> Option<i64> {
        effective_stamps(&self.log.lock(), session_id)?.completed_at_ms
    }

    pub fn last_seen_at_ms(&self, session_id: &str) -> Option<i64> {
        effective_stamps(&self.log.lock(), session_id)?.last_seen_at_ms
    }

    pub fn remove_session(&self, session_id: &str) -> bool {
        let mut log = self.log.lock();
        let latest = log.latest.remove(session_id).is_some();
        let seed = log.seeds.remove(session_id).is_some();
        let read = log.reads.remove(session_id).is_some();
        log.triage.remove(session_id);
        log.prompt_actions.remove(session_id);
        log.settled_prompt_episodes.remove(session_id);
        log.outcomes.remove(session_id);
        log.working_since_ms.remove(session_id);
        log.last_turn_duration_ms.remove(session_id);
        log.retained.retain(|row| row.session_id != session_id);
        drop(log);
        self.provider_sessions.lock().remove(session_id);
        self.permissions.lock().remove(session_id);
        self.agents.lock().remove(session_id);
        self.adopted.lock().remove(session_id);
        self.lines.lock().newest.remove(session_id);
        let input = self.inputs.lock().sessions.remove(session_id).is_some();
        let sink = self.removal_sink.lock().clone();
        if let Some(sink) = sink {
            sink(session_id);
        }
        // Announced even for a session with no reading: a peer may hold its row from a list.
        let _ = self.removed_tx.send((session_id.to_owned(), self.head()));
        latest || seed || read || input
    }

    /// Loads the stamps a previous run persisted. Call before the observers start: a seed only
    /// stands in for a session's first reading of this run, and a session with no seed (and no
    /// reading) has no stamps.
    pub fn seed_stamps(&self, seeds: impl IntoIterator<Item = (String, SessionStamps)>) {
        let mut log = self.log.lock();
        for (session_id, stamps) in seeds {
            if !log.latest.contains_key(&session_id) {
                if let Some(read) = &stamps.read {
                    log.reads
                        .entry(session_id.clone())
                        .or_insert_with(|| read.clone());
                }
                log.seeds.insert(session_id, stamps);
            }
        }
    }

    /// Whether the owner acknowledged the session's current episode. A session with no episode
    /// yet, or one this bus never saw, is unread.
    pub fn read_state(&self, session_id: &str) -> bool {
        self.log
            .lock()
            .reads
            .get(session_id)
            .is_some_and(mark_is_read)
    }

    /// Latest recorded outcome for `session_id`, if any.
    pub fn outcome(
        &self,
        session_id: &str,
    ) -> Option<ferryx_daemon_client::daemon::protocol::AgentOutcome> {
        self.log.lock().outcomes.get(session_id).copied()
    }

    /// Measured duration (ms) of `session_id`'s last completed turn, until the next `Working`
    /// turn clears it.
    pub fn turn_duration_ms(&self, session_id: &str) -> Option<u64> {
        self.log
            .lock()
            .last_turn_duration_ms
            .get(session_id)
            .copied()
    }

    /// The session's effective triage of its current episode. A mark left on an older episode
    /// reads open: the new episode woke the session.
    pub fn triage(&self, session_id: &str) -> SessionTriage {
        effective_triage(&self.log.lock(), session_id)
    }

    /// Restores a mark the companion store persisted. It only takes effect while it still names
    /// the session's current episode, and never replaces a mark this run already made.
    pub fn seed_triage(&self, session_id: &str, mark: SessionTriage) {
        self.log
            .lock()
            .triage
            .entry(session_id.to_string())
            .or_insert(mark);
    }

    /// Applies one triage change to the session's current episode and returns the new mark.
    ///
    /// `Done` settles the episode, `Snoozed` hides it until `snooze_until_ms`, and `Open` reopens
    /// it; `Open` with an expected revision is an undo that restores the mark the last change
    /// replaced. A stale episode or revision is refused and changes nothing. Every accepted
    /// change bumps the revision, so two devices cannot both undo the same change.
    pub fn apply_triage(
        &self,
        session_id: &str,
        change: &TriageChange,
        now_ms: u64,
    ) -> Result<SessionTriage, TriageRefusal> {
        let mut log = self.log.lock();
        let mut mark = effective_triage(&log, session_id);
        if change.expected_episode.is_some() && change.expected_episode != mark.episode {
            return Err(TriageRefusal::StaleEpisode);
        }
        if change
            .expected_revision
            .is_some_and(|revision| revision != mark.revision())
        {
            return Err(TriageRefusal::StaleRevision);
        }
        let replaced = (mark.settled_at_ms, mark.snooze_until_ms);
        match change.state {
            TriageState::Done => {
                mark.previous = Some(replaced);
                mark.settled_at_ms = Some(now_ms);
                mark.snooze_until_ms = None;
            }
            TriageState::Snoozed => {
                let until = change
                    .snooze_until_ms
                    .filter(|until| *until > now_ms)
                    .ok_or(TriageRefusal::InvalidSnooze)?;
                mark.previous = Some(replaced);
                mark.settled_at_ms = None;
                mark.snooze_until_ms = Some(until);
            }
            TriageState::Open => {
                let restored = match (change.expected_revision, mark.previous.take()) {
                    (Some(_), Some(previous)) => previous,
                    _ => (None, None),
                };
                (mark.settled_at_ms, mark.snooze_until_ms) = restored;
            }
        }
        mark.triage_revision = Some(mark.revision().saturating_add(1));
        log.triage.insert(session_id.to_string(), mark.clone());
        Ok(mark)
    }

    /// Attach a structured [`PromptAction`] to `session_id`'s current attention episode.
    pub fn set_prompt_action(
        &self,
        session_id: &str,
        episode_id: impl Into<String>,
        action: PromptAction,
    ) {
        let mut log = self.log.lock();
        let episode_id = episode_id.into();
        if log
            .settled_prompt_episodes
            .get(session_id)
            .is_some_and(|settled| settled == &episode_id)
        {
            log.settled_prompt_episodes.remove(session_id);
        }
        log.prompt_actions
            .insert(session_id.to_string(), (episode_id, action));
    }

    /// Return the active [`PromptAction`] for `session_id`, if any.
    pub fn prompt_action(&self, session_id: &str) -> Option<(String, PromptAction)> {
        let log = self.log.lock();
        let (stored_ep, action) = log.prompt_actions.get(session_id)?;
        if let Some(current_ep) = log.reads.get(session_id).and_then(|m| m.episode.as_deref()) {
            if current_ep != stored_ep {
                return None;
            }
        }
        Some((stored_ep.clone(), action.clone()))
    }

    /// Clear any attached [`PromptAction`] for `session_id`.
    pub fn clear_prompt_action(&self, session_id: &str) {
        self.log.lock().prompt_actions.remove(session_id);
    }

    /// Respond to a structured [`PromptAction`] on a specific attention episode.
    ///
    /// Refuses stale, settled, or mismatched episodes with [`PromptActionError::EpisodeSettled`]
    /// without mutating unrelated sessions.
    pub fn respond_prompt_action(
        &self,
        session_id: &str,
        request: &RespondPromptAction,
    ) -> Result<PromptActionOutcome, PromptActionError> {
        if request.action_choice.trim().is_empty() {
            return Err(PromptActionError::InvalidChoice {
                choice: request.action_choice.clone(),
            });
        }
        let mut log = self.log.lock();
        let triage = effective_triage(&log, session_id);
        if triage.episode.as_deref() == Some(request.episode_id.as_str())
            && triage.state() == TriageState::Done
        {
            return Err(PromptActionError::EpisodeSettled);
        }
        if log
            .settled_prompt_episodes
            .get(session_id)
            .is_some_and(|settled| settled == &request.episode_id)
        {
            return Err(PromptActionError::EpisodeSettled);
        }
        let current_ep = log.reads.get(session_id).and_then(|m| m.episode.as_deref());
        if let Some(ep) = current_ep {
            if ep != request.episode_id {
                return Err(PromptActionError::EpisodeSettled);
            }
        }
        let stored_action = match log.prompt_actions.get(session_id) {
            Some((stored_ep, action)) => {
                if stored_ep != &request.episode_id {
                    return Err(PromptActionError::EpisodeSettled);
                }
                Some(action.clone())
            }
            None => {
                if current_ep != Some(request.episode_id.as_str()) {
                    return Err(PromptActionError::EpisodeSettled);
                }
                None
            }
        };
        if let Some(PromptAction::AskOverlay { options, .. }) = &stored_action {
            if !options.is_empty() && !options.iter().any(|opt| opt == &request.action_choice) {
                return Err(PromptActionError::InvalidChoice {
                    choice: request.action_choice.clone(),
                });
            }
        }
        log.prompt_actions.remove(session_id);
        log.settled_prompt_episodes
            .insert(session_id.to_string(), request.episode_id.clone());
        Ok(PromptActionOutcome {
            session_id: session_id.to_string(),
            episode_id: request.episode_id.clone(),
            action_choice: request.action_choice.clone(),
            action: stored_action,
        })
    }

    /// Marks the session's current episode read and republishes its latest reading under a new
    /// sequence, so every events client sees the flip. Never answers or resolves a prompt: a new
    /// prompt id or a new completion opens an unread episode again. `None` when the session has
    /// no reading yet (the mark is still kept for its first one).
    pub fn acknowledge(&self, session_id: &str) -> Option<AgentObservation> {
        self.acknowledge_episode(session_id, None)
    }

    pub fn acknowledge_episode(
        &self,
        session_id: &str,
        expected_episode: Option<&str>,
    ) -> Option<AgentObservation> {
        self.acknowledge_episode_matched(session_id, expected_episode)
            .0
    }

    /// Atomically verifies `expected_episode` under the bus lock and marks `session_id`'s current
    /// episode read when it matches (or when `expected_episode` is `None`). Returns
    /// `(republished_observation, matched)`.
    pub fn acknowledge_episode_matched(
        &self,
        session_id: &str,
        expected_episode: Option<&str>,
    ) -> (Option<AgentObservation>, bool) {
        let (latest, episode) = {
            let log = self.log.lock();
            if expected_episode.is_some_and(|expected| {
                log.reads
                    .get(session_id)
                    .and_then(|mark| mark.episode.as_deref())
                    != Some(expected)
            }) {
                return (None, false);
            }
            let latest = log.latest.get(session_id).cloned();
            (
                latest,
                log.reads
                    .get(session_id)
                    .and_then(|mark| mark.episode.clone()),
            )
        };
        let now = (self.now_ms)();
        let Some(latest) = latest else {
            let stamps = {
                let mut log = self.log.lock();
                if expected_episode.is_some_and(|expected| {
                    log.reads
                        .get(session_id)
                        .and_then(|mark| mark.episode.as_deref())
                        != Some(expected)
                }) {
                    return (None, false);
                }
                let mark = log.reads.entry(session_id.to_string()).or_insert(ReadMark {
                    episode: None,
                    read: false,
                    completed_at_ms: None,
                    last_seen_at_ms: None,
                    lease_expires_at_ms: None,
                });
                mark.read = true;
                mark.last_seen_at_ms = Some(mark.last_seen_at_ms.unwrap_or(now).max(now));
                let mark = mark.clone();
                log.seeds.get_mut(session_id).map(|stamps| {
                    stamps.last_seen_at_ms = mark.last_seen_at_ms;
                    stamps.read = Some(mark);
                    stamps.clone()
                })
            };
            if let Some(stamps) = stamps {
                let sink = self.stamp_sink.lock().clone();
                if let Some(sink) = sink {
                    sink(session_id, &stamps);
                }
            }
            return (None, true);
        };
        let draft = draft_of(&latest);
        let sequence = self.allocate(&draft, now, Some(&episode));
        match self.record_read_checked(sequence, draft, now, Some(&episode), expected_episode) {
            Some(observation) => (Some(observation), true),
            None => (None, false),
        }
    }

    /// Installs the receiver of stamp changes (the journal writer). It runs on the publishing
    /// thread, outside the bus lock, and must not block.
    pub fn set_stamp_sink(&self, sink: StampSink) {
        *self.stamp_sink.lock() = Some(sink);
    }

    /// Installs the receiver of logged observations (the same journal writer as the stamps).
    /// It runs on the publishing thread, outside the bus lock, and must not block.
    pub fn set_observation_sink(&self, sink: ObservationSink) {
        *self.observation_sink.lock() = Some(sink);
    }

    pub fn set_removal_sink(&self, sink: RemovalSink) {
        *self.removal_sink.lock() = Some(sink);
    }

    /// Drops both installed sinks, which closes the writer's queue so the writer drains what it
    /// holds and ends. The gateway calls it to retire the writer when it is dropped; clearing
    /// only one sink would leave the queue open and the writer waiting on it.
    pub fn clear_stamp_sink(&self) {
        *self.stamp_sink.lock() = None;
        *self.observation_sink.lock() = None;
        *self.removal_sink.lock() = None;
    }

    /// The session's newest stamps: its latest reading, else its persisted seed. An entry listed
    /// before the observer's first reading of this run still shows the real times.
    pub fn stamps(&self, session_id: &str) -> Option<SessionStamps> {
        effective_stamps(&self.log.lock(), session_id)
    }

    pub fn revision(&self) -> u64 {
        self.log.lock().revision
    }

    /// The newest input mark. Take it before a send; [`Self::foreign_input_since`] compares
    /// against it.
    pub fn input_cursor(&self) -> u64 {
        self.inputs.lock().issued
    }

    /// Record that input under `request_id` (`None`: raw keys) is reaching `session_id`. Every
    /// writer calls it right before its bytes go out: the per-target input queue's writer for
    /// chat, agent-control and phone input, and each raw write path for keystrokes and pastes.
    /// The transcript shows the turn of `request_id`'s input begun and over. When that input is
    /// still the newest one that reached the pane, it no longer waits for a reading allocated
    /// after it: an agent whose reporter stopped publishing (a reload of its extension,
    /// sps-fix3-queue: the provider reading stayed idle from before the input) otherwise held
    /// every later message `AGENT_BUSY` for ever. Any newer input (another request, raw keys)
    /// keeps its own mark, so nothing is typed into a turn that input may have started.
    pub fn note_input_answered(&self, session_id: &str, request_id: &str) {
        let mut ledger = self.inputs.lock();
        let Some(session) = ledger.sessions.get_mut(session_id) else {
            return;
        };
        // Its own input is the newest, or only answers to the prompt its turn opened followed it
        // (sps-fix3-queue, nirvana g1-q: the hub's answer "g1-q-answer" stayed the newest mark
        // and held the next message `AGENT_BUSY` for ever).
        let own = session
            .marks
            .iter()
            .rev()
            .find(|(mark, _, _)| !session.answers.contains(mark))
            .is_some_and(|(_, id, _)| id.as_deref() == Some(request_id));
        if own {
            session.last = None;
        }
    }

    /// The pane's own evidence (its screen shows no prompt, its transcript the turn over) found
    /// the prompt this bus still holds closed, and no reading said so: it is published closed.
    pub fn close_prompt(&self, session_id: &str) -> bool {
        let Some(reading) = self.latest(session_id) else {
            return false;
        };
        if reading.prompt_id.is_none() && reading.state != AgentControlState::Blocked {
            return false;
        }
        let mut draft = draft_of(&reading);
        draft.prompt_id = None;
        draft.kind = None;
        draft.state = AgentControlState::Idle;
        draft.state_source = AgentStateSource::Screen;
        self.publish(draft);
        true
    }

    pub fn note_input(&self, session_id: &str, request_id: Option<&str>) {
        self.mark_input(session_id, request_id, false);
    }

    /// The newest input mark of `session_id` that no reading or answered turn has covered yet,
    /// and when it went out.
    pub fn input_awaiting(&self, session_id: &str) -> Option<(u64, tokio::time::Instant)> {
        let ledger = self.inputs.lock();
        let last = ledger.sessions.get(session_id)?.last?;
        Some((last.mark, last.at))
    }

    /// The pane's own evidence (its transcript, screen and process) shows that the input `mark`
    /// started no turn that still runs: it no longer waits for a reading. A newer input keeps
    /// its own mark. Returns whether `mark` was still the newest.
    pub fn settle_input(&self, session_id: &str, mark: u64) -> bool {
        let mut ledger = self.inputs.lock();
        let Some(session) = ledger.sessions.get_mut(session_id) else {
            return false;
        };
        if session.last.is_some_and(|last| last.mark == mark) {
            session.last = None;
            return true;
        }
        false
    }

    /// [`Self::note_input`] for the keys that answer a prompt open in `session_id`.
    pub fn note_answer_input(&self, session_id: &str, request_id: &str) {
        self.mark_input(session_id, Some(request_id), true);
    }

    fn mark_input(&self, session_id: &str, request_id: Option<&str>, answer: bool) {
        let at = tokio::time::Instant::now();
        let at_ms = (self.now_ms)();
        let mark = {
            let mut guard = self.inputs.lock();
            let ledger = &mut *guard;
            ledger.issued = ledger.issued.saturating_add(1);
            let mark = ledger.issued;
            let session = ledger.sessions.entry(session_id.to_string()).or_default();
            session
                .marks
                .push_back((mark, request_id.map(str::to_string), at_ms));
            if answer {
                session.answers.push_back(mark);
            }
            while session.marks.len() > INPUT_MARKS_PER_SESSION {
                if let Some((evicted, _, evicted_ms)) = session.marks.pop_front() {
                    session.evicted_through = session.evicted_through.max(evicted);
                    session.evicted_ms = session.evicted_ms.max(evicted_ms);
                }
            }
            let through = session.evicted_through;
            session.answers.retain(|kept| *kept > through);
            session.last = Some(LastMark {
                mark,
                at,
                head: u64::MAX,
            });
            mark
        };
        // Read after the mark exists, so a reading allocated before the input went out is never
        // newer than it. Until this lands the mark counts as unobserved, which is conservative.
        let head = self.head();
        {
            let mut ledger = self.inputs.lock();
            if let Some(last) = ledger
                .sessions
                .get_mut(session_id)
                .and_then(|session| session.last.as_mut())
                .filter(|last| last.mark == mark)
            {
                last.head = head;
            }
        }
        // The input may start the next turn, which a turn-over proof must not cover. Removed
        // after the mark, so `note_turn_over` either sees the mark or loses its proof here.
        self.turn_over.lock().remove(session_id);
    }

    /// Whether the newest input that reached `session_id` (any request, raw keys included) can
    /// no longer be starting a turn the observer has not published: a reading with a sequence
    /// above `reading` was allocated after it, and it is at least `horizon` old. The observer
    /// publishes a pane's reading only once its output settles and calls a quiet screen idle
    /// only after its quiet timer, so an idle reading taken earlier may predate the turn the
    /// input started. A pane no input reached is settled.
    pub fn input_observed(&self, session_id: &str, reading: u64, horizon: Duration) -> bool {
        let ledger = self.inputs.lock();
        let Some(last) = ledger
            .sessions
            .get(session_id)
            .and_then(|session| session.last)
        else {
            return true;
        };
        reading > last.head && last.at.elapsed() >= horizon
    }

    /// When the newest input that reached `session_id` becomes `horizon` old, if any did.
    pub fn input_settles_at(
        &self,
        session_id: &str,
        horizon: Duration,
    ) -> Option<tokio::time::Instant> {
        let ledger = self.inputs.lock();
        ledger
            .sessions
            .get(session_id)
            .and_then(|session| session.last)
            .map(|last| last.at + horizon)
    }

    /// Whether input other than `request_id`'s reached `session_id` after the mark `after`.
    /// Marks that fell out of the bounded ledger after `after` count as foreign.
    pub fn foreign_input_since(&self, session_id: &str, after: u64, request_id: &str) -> bool {
        let ledger = self.inputs.lock();
        let Some(session) = ledger.sessions.get(session_id) else {
            return false;
        };
        session.evicted_through > after
            || session
                .marks
                .iter()
                .any(|(mark, id, _)| *mark > after && id.as_deref() != Some(request_id))
    }

    /// Highest input sequence mark recorded on `session_id` excluding `exclude_request_id`,
    /// failing closed via `evicted_through` if older marks fell out of the bounded ledger.
    /// Input on other sessions never advances this watermark.
    pub fn latest_human_input_seq(
        &self,
        session_id: &str,
        exclude_request_id: Option<&str>,
    ) -> u64 {
        let ledger = self.inputs.lock();
        let Some(session) = ledger.sessions.get(session_id) else {
            return 0;
        };
        let retained = session
            .marks
            .iter()
            .rev()
            .find(|(_, id, _)| match exclude_request_id {
                Some(excluded) => id.as_deref() != Some(excluded),
                None => true,
            })
            .map_or(0, |(mark, _, _)| *mark);
        retained.max(session.evicted_through)
    }

    /// Whether any input (a request's, raw keys) reached `session_id` after `from_ms` and up to
    /// `to_ms` (bus clock), or `None` when this bus cannot say: it began recording later, or a
    /// mark of that span fell out of the bounded ledger.
    pub fn input_between(&self, session_id: &str, from_ms: i64, to_ms: i64) -> Option<bool> {
        let ledger = self.inputs.lock();
        if ledger.since_ms > from_ms {
            return None;
        }
        let Some(session) = ledger.sessions.get(session_id) else {
            return Some(false);
        };
        if session.evicted_through > 0 && session.evicted_ms > from_ms {
            return None;
        }
        Some(
            session
                .marks
                .iter()
                .any(|(_, _, at_ms)| *at_ms > from_ms && *at_ms <= to_ms),
        )
    }

    /// Newest sequence issued in the shared domain or logged, whichever is higher.
    ///
    /// An observation holds its sequence (`allocate_sequence`) before `publish` logs it, so the
    /// log revision alone can sit below a reading already in flight. A cursor taken from `head`
    /// is at or past every such reading. `replay(head())` stays an `Events` cursor: the domain
    /// head and the revision only grow, so `after <= domain_head().max(revision)` still holds
    /// when `replay` checks it (only an eviction past the cursor makes it a gap).
    pub fn head(&self) -> u64 {
        let domain = self.domain_head();
        domain.max(self.log.lock().revision)
    }

    /// Record one changed reading and wake waiters. Unchanged readings are the caller's to drop.
    pub fn publish(&self, draft: ObservationDraft) -> AgentObservation {
        let now = (self.now_ms)();
        let sequence = self.allocate_sequence(&draft, now);
        self.record(sequence, draft, now)
    }

    /// Log a reading under a sequence `allocate_sequence` already issued and wake waiters.
    fn record(&self, sequence: u64, draft: ObservationDraft, now: i64) -> AgentObservation {
        self.record_read(sequence, draft, now, None)
    }

    /// [`Self::record`], with `ack` (the episode an acknowledgement saw) marking the reading's
    /// episode read before it is logged, so the stamp sink journals the flip. An acknowledgement
    /// re-records the session's latest reading as of this lock, never an older copy of it.
    fn record_read(
        &self,
        sequence: u64,
        draft: ObservationDraft,
        now: i64,
        ack: Option<&Option<String>>,
    ) -> AgentObservation {
        self.record_read_checked(sequence, draft, now, ack, None)
            .expect("unchecked record_read always records")
    }

    fn record_read_checked(
        &self,
        sequence: u64,
        mut draft: ObservationDraft,
        now: i64,
        ack: Option<&Option<String>>,
        expected_episode: Option<&str>,
    ) -> Option<AgentObservation> {
        if draft.state_source == AgentStateSource::Provider {
            self.reported.lock().insert(draft.session_id.clone(), now);
        }
        let observation;
        let changed_stamps;
        {
            let mut log = self.log.lock();
            if let Some(expected) = expected_episode {
                if log
                    .reads
                    .get(&draft.session_id)
                    .and_then(|mark| mark.episode.as_deref())
                    != Some(expected)
                {
                    return None;
                }
            }
            if ack.is_some() {
                if let Some(latest) = log.latest.get(&draft.session_id) {
                    draft = draft_of(latest);
                }
            }
            let (state_since_ms, screen_changed_at_ms) = stamps(&log, &draft, now);
            let previous = effective_stamps(&log, &draft.session_id);
            let previous_state = previous.as_ref().map(|seen| seen.state);
            let read = next_read(&log, &draft, state_since_ms, ack, now);
            if ack.is_none() {
                if draft.state == AgentControlState::Working {
                    // Working again after an answered prompt is still the same turn.
                    if !matches!(
                        previous_state,
                        Some(AgentControlState::Working | AgentControlState::Blocked)
                    ) {
                        log.working_since_ms
                            .insert(draft.session_id.clone(), state_since_ms.unwrap_or(now));
                        log.last_turn_duration_ms.remove(&draft.session_id);
                    } else {
                        log.working_since_ms
                            .entry(draft.session_id.clone())
                            .or_insert_with(|| state_since_ms.unwrap_or(now));
                    }
                } else if draft.interrupted && draft.outcome.is_none() {
                    log.working_since_ms.remove(&draft.session_id);
                    log.last_turn_duration_ms.remove(&draft.session_id);
                } else {
                    let current = log.reads.get(&draft.session_id);
                    let continuing_outcome = draft.outcome.is_some()
                        && previous_state == Some(draft.state)
                        && current.is_some_and(|mark| {
                            mark.episode
                                .as_deref()
                                .is_some_and(|ep| ep.starts_with(DONE_EPISODE))
                        });
                    let opening_done = !continuing_outcome
                        && opened_episode(previous_state, &draft, Some(now))
                            .as_deref()
                            .is_some_and(|ep| ep.starts_with(DONE_EPISODE));
                    if opening_done {
                        let started_at =
                            log.working_since_ms.remove(&draft.session_id).or_else(|| {
                                previous
                                    .as_ref()
                                    .filter(|seen| seen.state == AgentControlState::Working)
                                    .and_then(|seen| seen.state_since_ms)
                            });
                        if let Some(started_at) = started_at {
                            let duration_ms = now.saturating_sub(started_at).max(0) as u64;
                            log.last_turn_duration_ms
                                .insert(draft.session_id.clone(), duration_ms);
                        }
                    }
                }
            }
            // A turn-over proof covers one working episode: any other state ends it, so a turn
            // that starts later (even within the same millisecond) is never covered.
            if draft.state != AgentControlState::Working {
                self.turn_over.lock().remove(&draft.session_id);
            }
            observation = AgentObservation {
                sequence,
                session_id: draft.session_id,
                state: draft.state,
                state_source: draft.state_source,
                tier: draft.tier,
                prompt_id: draft.prompt_id,
                kind: draft.kind,
                screen_revision: draft.screen_revision,
                state_since_ms,
                screen_changed_at_ms,
                completed_at_ms: read.as_ref().and_then(|mark| mark.completed_at_ms),
                last_seen_at_ms: read.as_ref().and_then(|mark| mark.last_seen_at_ms),
                lease_expires_at_ms: draft.lease_expires_at_ms,
                read: read.as_ref().is_some_and(mark_is_read),
            };
            if let Some(read) = &read {
                log.reads
                    .insert(observation.session_id.clone(), read.clone());
            }
            if draft.state == AgentControlState::Working {
                log.outcomes.remove(&observation.session_id);
            } else if let Some(outcome) = draft.outcome {
                log.outcomes.insert(observation.session_id.clone(), outcome);
            }
            // A new episode wakes a settled or snoozed session: its mark named the old one.
            let episode = read.as_ref().and_then(|read| read.episode.clone());
            let woken = match log.triage.get(&observation.session_id) {
                Some(mark) if mark.episode != episode => {
                    let revision = if mark.state() == TriageState::Open {
                        mark.triage_revision
                    } else {
                        Some(mark.revision().saturating_add(1))
                    };
                    Some(SessionTriage::open(episode, revision))
                }
                _ => None,
            };
            if let Some(woken) = woken {
                log.triage.insert(observation.session_id.clone(), woken);
            }
            log.revision = log.revision.max(sequence);
            let current = SessionStamps::of(&observation, read.as_ref());
            changed_stamps = (previous.as_ref() != Some(&current)).then_some(current);
            log.seeds.remove(&observation.session_id);
            log.latest
                .insert(observation.session_id.clone(), observation.clone());
            push_retained_sorted(&mut log.retained, observation.clone());
            while log.retained.len() > log.capacity {
                if let Some(evicted) = log.retained.pop_front() {
                    log.evicted_through = log.evicted_through.max(evicted.sequence);
                }
            }
        }
        self.note_boot_reading(&observation);
        let _ = self.tx.send(observation.clone());
        if let Some(changed) = changed_stamps {
            let sink = self.stamp_sink.lock().clone();
            if let Some(sink) = sink {
                sink(&observation.session_id, &changed);
            }
        }
        // The durable tail: the same row the in-memory log just kept, under this bus's epoch.
        // Read before the lock is taken again so the epoch is bound once for the whole row.
        let sink = self.observation_sink.lock().clone();
        if let Some(sink) = sink {
            sink(self.instance(), &observation);
        }
        Some(observation)
    }

    fn allocate_sequence(&self, draft: &ObservationDraft, now: i64) -> u64 {
        self.allocate(draft, now, None)
    }

    fn allocate(&self, draft: &ObservationDraft, now: i64, ack: Option<&Option<String>>) -> u64 {
        if let Some(events) = self.machine_events.lock().clone() {
            let (draft, state_since_ms, screen_changed_at_ms, read) = {
                let log = self.log.lock();
                let draft = match (ack, log.latest.get(&draft.session_id)) {
                    (Some(_), Some(latest)) => draft_of(latest),
                    _ => draft.clone(),
                };
                let (state_since_ms, screen_changed_at_ms) = stamps(&log, &draft, now);
                let read = next_read(&log, &draft, state_since_ms, ack, now);
                (draft, state_since_ms, screen_changed_at_ms, read)
            };
            return events.publish_sequenced(
                AGENT_CONTROL_EVENT,
                draft.workspace_id.as_deref(),
                Some(draft.session_id.as_str()),
                AgentObservation {
                    sequence: 0,
                    session_id: draft.session_id.clone(),
                    state: draft.state,
                    state_source: draft.state_source,
                    tier: draft.tier,
                    prompt_id: draft.prompt_id.clone(),
                    kind: draft.kind.clone(),
                    screen_revision: draft.screen_revision.clone(),
                    state_since_ms,
                    screen_changed_at_ms,
                    completed_at_ms: read.as_ref().and_then(|mark| mark.completed_at_ms),
                    last_seen_at_ms: read.as_ref().and_then(|mark| mark.last_seen_at_ms),
                    lease_expires_at_ms: draft.lease_expires_at_ms,
                    read: read.as_ref().is_some_and(mark_is_read),
                }
                .slim(),
            );
        }
        let mut sequence = self.local_sequence.lock();
        *sequence = sequence.saturating_add(1);
        *sequence
    }

    /// Newest sequence issued in the shared domain, agent observation or not.
    fn domain_head(&self) -> u64 {
        let attached = self.machine_events.lock().clone();
        match attached {
            Some(events) => events.sequence(),
            None => *self.local_sequence.lock(),
        }
    }

    /// Replay for a trusted in-process caller: the bus supplies its own epoch, so a bare numeric
    /// cursor is read as this run's. Anything that crosses a process boundary must not take this
    /// path, because the number alone cannot say which run minted it.
    pub fn replay(&self, after: u64) -> AgentReplay {
        self.replay_in_instance(after, Some(self.instance()))
    }

    /// Replay only when the caller's cursor belongs to this observer epoch. A caller that passes
    /// `None` — one holding only a number, as a remote client does — is deliberately a gap: the
    /// number alone cannot be ordered across a daemon restart.
    pub fn replay_in_instance(&self, after: u64, instance: Option<&str>) -> AgentReplay {
        let head = self.domain_head();
        let log = self.log.lock();
        // A cursor past every issued sequence belongs to another daemon run. A cursor inside
        // the domain but past the last agent observation is current, not a gap: other machine
        // events share these numbers.
        if instance != Some(self.instance())
            || after > head.max(log.revision)
            || after < log.evicted_through
        {
            return AgentReplay::Gap {
                snapshot: snapshot_of(&log.latest),
                after_sequence: log.revision,
            };
        }
        let events = if after >= log.revision {
            Vec::new()
        } else {
            let start = log
                .retained
                .partition_point(|event| event.sequence <= after);
            log.retained.range(start..).cloned().collect()
        };
        AgentReplay::Events {
            events,
            // Never the domain head: an observation can hold a sequence before it is logged.
            after_sequence: log.revision.max(after),
        }
    }
}

/// Inserts an observation into `retained` preserving non-decreasing `sequence` order so
/// `replay_in_instance` can binary-search with `partition_point` even under concurrent publishes.
fn push_retained_sorted(retained: &mut VecDeque<AgentObservation>, observation: AgentObservation) {
    if retained
        .back()
        .is_some_and(|last| last.sequence > observation.sequence)
    {
        let idx = retained.partition_point(|event| event.sequence <= observation.sequence);
        retained.insert(idx, observation);
    } else {
        retained.push_back(observation);
    }
}

fn snapshot_of(latest: &HashMap<String, AgentObservation>) -> Vec<AgentObservation> {
    let mut items: Vec<_> = latest.values().cloned().collect();
    items.sort_by(|left, right| left.session_id.cmp(&right.session_id));
    items
}

/// Whether a wait's `until` matches this observation.
pub fn matches_until(observation: &AgentObservation, until: &str) -> bool {
    match until {
        "any" => true,
        "prompt" => observation.prompt_id.is_some(),
        "working" => observation.state == AgentControlState::Working,
        "blocked" => observation.state == AgentControlState::Blocked,
        "idle" => observation.state == AgentControlState::Idle,
        _ => false,
    }
}

/// A wait either sees the reading it asked for, or learns its cursor fell out of the log.
pub enum WaitHit {
    Observation(AgentObservation),
    Gap {
        snapshot: Vec<AgentObservation>,
        after_sequence: u64,
    },
}

fn revision_advanced(observation: &AgentObservation, after_revision: Option<&str>) -> bool {
    match after_revision {
        Some(revision) => observation.screen_revision.as_deref() != Some(revision),
        None => true,
    }
}

fn acceptable(
    observation: &AgentObservation,
    session_id: &str,
    until: &str,
    after: u64,
    after_revision: Option<&str>,
) -> bool {
    observation.session_id == session_id
        && observation.sequence > after
        && matches_until(observation, until)
        && revision_advanced(observation, after_revision)
}

fn ready(
    bus: &AgentEventBus,
    session_id: &str,
    until: &str,
    after: u64,
    after_revision: Option<&str>,
) -> Option<WaitHit> {
    match bus.replay(after) {
        AgentReplay::Gap {
            snapshot,
            after_sequence,
        } => Some(WaitHit::Gap {
            snapshot,
            after_sequence,
        }),
        AgentReplay::Events { events, .. } => events
            .into_iter()
            .rev()
            .find(|event| acceptable(event, session_id, until, after, after_revision))
            .map(WaitHit::Observation),
    }
}

/// Block until `until` matches a newer reading, the log gaps, or `timeout` elapses.
///
/// `None` is the timeout. A gap is returned immediately so the caller resyncs from the snapshot
/// instead of waiting on a cursor the log no longer has.
pub async fn wait_for(
    bus: &AgentEventBus,
    session_id: &str,
    until: &str,
    after: u64,
    after_revision: Option<&str>,
    timeout: std::time::Duration,
) -> Option<WaitHit> {
    if let Some(hit) = ready(bus, session_id, until, after, after_revision) {
        return Some(hit);
    }
    let mut receiver = bus.subscribe();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, receiver.recv()).await {
            Err(_) => return None,
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return ready(bus, session_id, until, after, after_revision)
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                if let Some(hit) = ready(bus, session_id, until, after, after_revision) {
                    return Some(hit);
                }
            }
            Ok(Ok(observation)) => {
                if acceptable(&observation, session_id, until, after, after_revision) {
                    return Some(WaitHit::Observation(observation));
                }
                if let AgentReplay::Gap {
                    snapshot,
                    after_sequence,
                } = bus.replay(after)
                {
                    return Some(WaitHit::Gap {
                        snapshot,
                        after_sequence,
                    });
                }
            }
        }
    }
}

/// Per-session outcome reported by [`wait_multi`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiWaitSessionOutcome {
    pub session_id: String,
    pub matched: bool,
    pub exited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<AgentObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_result: Option<ChildResultReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_classification: Option<ExitWithoutReportReason>,
    pub next_action: NextActionHint,
}

/// Aggregated result of [`wait_multi`] across one or more sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiWaitOutcome {
    pub mode: WaitMode,
    pub completed: bool,
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_session_id: Option<String>,
    pub instance: String,
    pub sessions: Vec<MultiWaitSessionOutcome>,
    pub next_action: NextActionHint,
}

/// Derive a deterministic [`NextActionHint`] from a session's latest observation, optional
/// structured [`ChildResultReport`], exit classification, and timeout flag.
pub fn derive_next_action_hint(
    session_id: &str,
    observation: Option<&AgentObservation>,
    child_result: Option<&ChildResultReport>,
    exit_classification: Option<ExitWithoutReportReason>,
    timed_out: bool,
) -> NextActionHint {
    if let Some(reason) =
        exit_classification.or_else(|| child_result.and_then(|report| report.exit_classification))
    {
        return match reason {
            ExitWithoutReportReason::ProcessExit => NextActionHint {
                action: "inspect_or_respawn".into(),
                reason: format!("session {session_id} exited without report (process_exit)"),
                suggested_command: Some(format!("ferryx-cli agents read {session_id}")),
            },
            ExitWithoutReportReason::InstructionNotReceived => NextActionHint {
                action: "redeliver_or_respawn".into(),
                reason: format!(
                    "session {session_id} exited before instruction was observed (instruction_not_received)"
                ),
                suggested_command: Some(format!(
                    "ferryx-cli agents deliver {session_id} \"<prompt>\""
                )),
            },
            ExitWithoutReportReason::SilentExit => NextActionHint {
                action: "inspect_output".into(),
                reason: format!(
                    "session {session_id} exited cleanly without submitting a structured report (silent_exit)"
                ),
                suggested_command: Some(format!("ferryx-cli agents read {session_id}")),
            },
        };
    }

    if let Some(report) = child_result {
        match report.status {
            ChildResultStatus::Failed => {
                return NextActionHint {
                    action: "inspect_failure".into(),
                    reason: if report.summary.is_empty() {
                        format!("child session {session_id} reported failure")
                    } else {
                        format!("child session {session_id} failed: {}", report.summary)
                    },
                    suggested_command: Some(format!("ferryx-cli agents read {session_id}")),
                };
            }
            ChildResultStatus::Blocked => {
                return NextActionHint {
                    action: "answer_or_unblock".into(),
                    reason: if report.summary.is_empty() {
                        format!("child session {session_id} reported blocked state")
                    } else {
                        format!("child session {session_id} blocked: {}", report.summary)
                    },
                    suggested_command: Some(format!("ferryx-cli agents read {session_id}")),
                };
            }
            ChildResultStatus::Completed => {
                return NextActionHint {
                    action: "collect_result".into(),
                    reason: if report.summary.is_empty() {
                        format!("child session {session_id} completed with structured report")
                    } else {
                        format!("child session {session_id} completed: {}", report.summary)
                    },
                    suggested_command: Some(format!("ferryx-cli agents read {session_id}")),
                };
            }
            ChildResultStatus::ExitedWithoutReport => {
                return NextActionHint {
                    action: "inspect_or_respawn".into(),
                    reason: format!("child session {session_id} exited without report"),
                    suggested_command: Some(format!("ferryx-cli agents read {session_id}")),
                };
            }
        }
    }

    if timed_out {
        return NextActionHint {
            action: "retry_wait_or_inspect".into(),
            reason: format!("wait timed out before session {session_id} reached requested state"),
            suggested_command: Some(format!("ferryx-cli agents read {session_id}")),
        };
    }

    if let Some(obs) = observation {
        if let Some(prompt_id) = obs.prompt_id.as_deref() {
            let revision = obs.screen_revision.as_deref().unwrap_or("<rev>");
            return NextActionHint {
                action: "answer_prompt".into(),
                reason: format!("session {session_id} is blocked on prompt {prompt_id}"),
                suggested_command: Some(format!(
                    "ferryx-cli agents answer {session_id} --prompt {prompt_id} --revision {revision} --option 1"
                )),
            };
        }
        return match obs.state {
            AgentControlState::Blocked => NextActionHint {
                action: "inspect_blocked".into(),
                reason: format!("session {session_id} is blocked and needs attention"),
                suggested_command: Some(format!("ferryx-cli agents read {session_id}")),
            },
            AgentControlState::Idle => NextActionHint {
                action: "send_or_read".into(),
                reason: format!("session {session_id} is idle and ready for next instruction"),
                suggested_command: Some(format!("ferryx-cli agents read {session_id}")),
            },
            AgentControlState::Working => NextActionHint {
                action: "wait_or_queue".into(),
                reason: format!("session {session_id} is still working"),
                suggested_command: Some(format!(
                    "ferryx-cli agents wait {session_id} --until idle"
                )),
            },
            AgentControlState::Unknown => NextActionHint {
                action: "inspect_session".into(),
                reason: format!("session {session_id} state is unknown"),
                suggested_command: Some(format!("ferryx-cli agents read {session_id}")),
            },
        };
    }

    NextActionHint {
        action: "inspect_session".into(),
        reason: format!("no observation recorded yet for session {session_id}"),
        suggested_command: Some(format!("ferryx-cli agents read {session_id}")),
    }
}

fn child_report_is_terminal(report: &ChildResultReport) -> bool {
    matches!(
        report.status,
        ChildResultStatus::Completed
            | ChildResultStatus::Failed
            | ChildResultStatus::ExitedWithoutReport
    )
}

fn child_report_is_failure(report: &ChildResultReport) -> bool {
    matches!(
        report.status,
        ChildResultStatus::Failed | ChildResultStatus::ExitedWithoutReport
    )
}

/// Multi-session fan-in waiter supporting [`WaitMode::Any`] and [`WaitMode::All`].
///
/// Watches live observations, structured [`ChildResultReport`] arrivals, and session removals
/// simultaneously so a crashed or report-less child (`process_exit`, `instruction_not_received`,
/// `silent_exit`) wakes `wait-any` and resolves its slot in `wait-all` immediately instead of
/// hanging until `timeout`.
pub async fn wait_multi(
    bus: &AgentEventBus,
    session_ids: &[String],
    mode: WaitMode,
    until: &str,
    timeout: Duration,
) -> MultiWaitOutcome {
    let mut unique_ids: Vec<String> = Vec::with_capacity(session_ids.len());
    let mut watched: HashSet<String> = HashSet::with_capacity(session_ids.len());
    for sid in session_ids {
        if watched.insert(sid.clone()) {
            unique_ids.push(sid.clone());
        }
    }

    let mut obs_rx = bus.subscribe();
    let mut child_rx = bus.subscribe_child_results();
    let mut removed_rx = bus.subscribe_removals();

    let mut observations: HashMap<String, AgentObservation> = HashMap::new();
    let mut child_results: HashMap<String, ChildResultReport> = HashMap::new();
    let mut exit_reasons: HashMap<String, ExitWithoutReportReason> = HashMap::new();
    let mut resolved: HashSet<String> = HashSet::new();
    let mut exited_map: HashMap<String, bool> = HashMap::new();

    // Seed from current latest bus state and recorded child results.
    for sid in &unique_ids {
        if let Some(obs) = bus.latest(sid) {
            if matches_until(&obs, until) {
                resolved.insert(sid.clone());
            }
            observations.insert(sid.clone(), obs);
        }
        if let Some(report) = bus.child_result(sid) {
            if let Some(reason) = report.exit_classification {
                exit_reasons.insert(sid.clone(), reason);
            }
            if child_report_is_failure(&report) {
                exited_map.insert(sid.clone(), true);
                resolved.insert(sid.clone());
            } else if child_report_is_terminal(&report) {
                resolved.insert(sid.clone());
            }
            child_results.insert(sid.clone(), report);
        }
    }

    let mut wake_session_id: Option<String> = unique_ids
        .iter()
        .find(|sid| resolved.contains(*sid))
        .cloned();

    let is_done = |resolved: &HashSet<String>, total: usize| -> bool {
        if total == 0 {
            return true;
        }
        match mode {
            WaitMode::Any => !resolved.is_empty(),
            WaitMode::All => resolved.len() >= total,
        }
    };

    let mut timed_out = false;
    let deadline = tokio::time::Instant::now() + timeout;

    while !is_done(&resolved, unique_ids.len()) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            timed_out = true;
            break;
        }

        tokio::select! {
            _ = tokio::time::sleep(remaining) => {
                timed_out = true;
                break;
            }
            res = obs_rx.recv() => {
                match res {
                    Ok(obs) => {
                        if watched.contains(&obs.session_id) {
                            let sid = obs.session_id.clone();
                            let matched = matches_until(&obs, until);
                            observations.insert(sid.clone(), obs);
                            if matched {
                                resolved.insert(sid.clone());
                                if wake_session_id.is_none() {
                                    wake_session_id = Some(sid);
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        for sid in &unique_ids {
                            if let Some(obs) = bus.latest(sid) {
                                let matched = matches_until(&obs, until);
                                observations.insert(sid.clone(), obs);
                                if matched {
                                    resolved.insert(sid.clone());
                                    if wake_session_id.is_none() {
                                        wake_session_id = Some(sid.clone());
                                    }
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            res = child_rx.recv() => {
                match res {
                    Ok(report) => {
                        if watched.contains(&report.session_id) {
                            let sid = report.session_id.clone();
                            if let Some(reason) = report.exit_classification {
                                exit_reasons.insert(sid.clone(), reason);
                            }
                            if child_report_is_failure(&report) {
                                exited_map.insert(sid.clone(), true);
                                resolved.insert(sid.clone());
                                if wake_session_id.is_none() {
                                    wake_session_id = Some(sid.clone());
                                }
                            } else if child_report_is_terminal(&report) {
                                resolved.insert(sid.clone());
                                if wake_session_id.is_none() {
                                    wake_session_id = Some(sid.clone());
                                }
                            }
                            child_results.insert(sid, report);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        for sid in &unique_ids {
                            if let Some(report) = bus.child_result(sid) {
                                if let Some(reason) = report.exit_classification {
                                    exit_reasons.insert(sid.clone(), reason);
                                }
                                if child_report_is_failure(&report) {
                                    exited_map.insert(sid.clone(), true);
                                    resolved.insert(sid.clone());
                                    if wake_session_id.is_none() {
                                        wake_session_id = Some(sid.clone());
                                    }
                                } else if child_report_is_terminal(&report) {
                                    resolved.insert(sid.clone());
                                    if wake_session_id.is_none() {
                                        wake_session_id = Some(sid.clone());
                                    }
                                }
                                child_results.insert(sid.clone(), report);
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            res = removed_rx.recv() => {
                if let Ok((removed_sid, _)) = res {
                    if watched.contains(&removed_sid) && !resolved.contains(&removed_sid) {
                        exited_map.insert(removed_sid.clone(), true);
                        exit_reasons
                            .entry(removed_sid.clone())
                            .or_insert(ExitWithoutReportReason::ProcessExit);
                        resolved.insert(removed_sid.clone());
                        if wake_session_id.is_none() {
                            wake_session_id = Some(removed_sid);
                        }
                    }
                }
            }
        }
    }

    let mut sessions = Vec::with_capacity(unique_ids.len());
    for sid in &unique_ids {
        let obs = observations.get(sid).cloned();
        let report = child_results.get(sid).cloned();
        let exit_classification = exit_reasons
            .get(sid)
            .copied()
            .or_else(|| report.as_ref().and_then(|r| r.exit_classification));
        let exited = exited_map.get(sid).copied().unwrap_or(false)
            || exit_classification.is_some()
            || report.as_ref().is_some_and(child_report_is_failure);
        let matched = !exited
            && (obs.as_ref().is_some_and(|o| matches_until(o, until))
                || report
                    .as_ref()
                    .is_some_and(|r| r.status == ChildResultStatus::Completed));
        let session_timed_out = timed_out && !matched && !exited;
        let next_action = derive_next_action_hint(
            sid,
            obs.as_ref(),
            report.as_ref(),
            exit_classification,
            session_timed_out,
        );
        sessions.push(MultiWaitSessionOutcome {
            session_id: sid.clone(),
            matched,
            exited,
            observation: obs,
            child_result: report,
            exit_classification,
            next_action,
        });
    }

    let completed = !timed_out
        && match mode {
            WaitMode::Any => sessions.iter().any(|s| s.matched || s.exited),
            WaitMode::All => sessions.iter().all(|s| s.matched || s.exited),
        };

    // Choose the top-level nextAction:
    // 1. Any failed/exited session surfaces its failure reason & remediation first.
    // 2. Timeout surfaces pending sessions.
    // 3. In WaitMode::Any, surface the waking session's nextAction.
    // 4. In WaitMode::All when all matched cleanly, summarize collection.
    let next_action = if let Some(failed) = sessions.iter().find(|s| s.exited) {
        failed.next_action.clone()
    } else if timed_out {
        let pending: Vec<&str> = sessions
            .iter()
            .filter(|s| !s.matched && !s.exited)
            .map(|s| s.session_id.as_str())
            .collect();
        let pending_list = if pending.is_empty() {
            unique_ids.join(" ")
        } else {
            pending.join(" ")
        };
        NextActionHint {
            action: "retry_wait_or_inspect".into(),
            reason: format!(
                "timed out waiting ({}) for sessions to reach `{until}`: {}",
                mode.as_str(),
                pending_list
            ),
            suggested_command: Some(format!(
                "ferryx-cli agents wait-{} {} --until {}",
                mode.as_str(),
                pending_list,
                until
            )),
        }
    } else if mode == WaitMode::Any {
        wake_session_id
            .as_deref()
            .and_then(|sid| sessions.iter().find(|s| s.session_id == sid))
            .map(|s| s.next_action.clone())
            .unwrap_or_else(|| NextActionHint {
                action: "inspect_sessions".into(),
                reason: format!("wait-any woke for `{until}`"),
                suggested_command: None,
            })
    } else {
        NextActionHint {
            action: "collect_results".into(),
            reason: format!("all {} sessions reached `{until}`", sessions.len()),
            suggested_command: sessions
                .first()
                .map(|s| format!("ferryx-cli agents read {}", s.session_id)),
        }
    };

    MultiWaitOutcome {
        mode,
        completed,
        timed_out,
        wake_session_id,
        instance: bus.instance().to_string(),
        sessions,
        next_action,
    }
}

impl AgentEventBus {
    pub fn set_verified_lease(&self, session_id: &str, lease_expires_at_ms: Option<i64>) {
        let mut leases = self.leases.lock();
        if let Some(expires) = lease_expires_at_ms {
            leases.insert(session_id.to_string(), expires);
        } else {
            leases.remove(session_id);
        }
    }

    pub fn verified_lease(&self, session_id: &str) -> Option<i64> {
        self.leases.lock().get(session_id).copied()
    }

    pub fn lease_deadline(&self, stale_ms: i64) -> i64 {
        (self.now_ms)().saturating_add(stale_ms)
    }
}

/// How many of a screen's last non-empty lines [`asks_before_work`] reads: where a login or update
/// screen asks its question, below whatever the conversation printed.
const ASKING_LINES: usize = 6;

/// MINOR 9, for an agent whose manifest cannot show its ready input: a quiet screen that asks to
/// log in or to update is no ready input either. It stays Unknown, so no work is typed into it,
/// and the send queue reports SCREEN_UNRECOGNIZED once the bound passes.
fn asks_before_work(text: &str) -> bool {
    const ASKS: [&str; 13] = [
        "log in",
        "login",
        "sign in",
        "sign-in",
        "authenticate",
        "authorization code",
        "paste the code",
        "api key",
        "update available",
        "new version",
        "to update",
        "updating",
        "press enter to continue",
    ];
    text.lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(ASKING_LINES)
        .any(|line| {
            let line = line.to_lowercase();
            ASKS.iter().any(|ask| line.contains(ask))
        })
}

/// Screen + provider reading the observer publishes.
///
/// A self-reported provider state is left alone. A prompt on the screen is blocked. For an
/// unmatched screen-only reading of an agent whose manifest cannot recognise its ready input (no
/// idle rule, or no known agent), `quiet_elapsed` (the quiet timer, not a poll) moves Unknown to
/// Idle. An agent whose manifest knows its ready input stays Unknown on a quiet screen none of its
/// rules matches (a dialog or screen no catalog knows): text is not typed into it blind (MINOR 9),
/// and the send queue keeps the message with its reason. A current Working rule is positive
/// evidence even without new output.
pub fn classify_screen(
    provider: Option<&ProviderReport>,
    cols: u16,
    rows: u16,
    text: &str,
    title: &str,
    quiet_elapsed: bool,
    permissions: &[ferryx_remote_chat::types::PendingPermission],
) -> ObservationDraft {
    let engine = ferryx_agent_detect::default_engine();
    let detection = engine.detect(
        &ferryx_agent_detect::ScreenInput {
            rows: text.lines().map(str::to_string).collect(),
            title: title.to_string(),
        },
        None,
    );
    let agent = ferryx_agent_detect::resolve_agent_identity(
        provider.and_then(|report| report.agent.as_deref()),
        detection.as_ref().map(|found| found.manifest_id.as_str()),
    );
    // An open dialog blocks the pane whatever the agent reports, whether or not a card can be read.
    let open = agent.as_ref().and_then(|agent| {
        ferryx_remote_chat::prompts_core::reference_open_prompt(
            agent,
            text,
            &ferryx_remote_chat::prompts_core::ReferencePromptSession {
                permissions,
                ..Default::default()
            },
        )
    });
    let mut status = derive_status(
        provider,
        detection.as_ref().map(|found| found.state),
        open.is_some(),
    );
    let knows_ready_input = agent
        .as_deref()
        .is_some_and(|agent| engine.knows_ready_input(agent));
    if quiet_elapsed
        && status.source != AgentStateSource::Provider
        && open.is_none()
        && !detection
            .as_ref()
            .is_some_and(|found| found.state == ferryx_agent_detect::AgentActivity::Working)
        && !matches!(
            status.state,
            AgentControlState::Blocked | AgentControlState::Idle
        )
        && !knows_ready_input
    {
        status.state = AgentControlState::Idle;
        status.source = AgentStateSource::Screen;
    }
    // MINOR 9: whatever else its screen matched, a login or update screen of an agent that cannot
    // show its ready input is no ready input.
    if status.state == AgentControlState::Idle
        && status.source != AgentStateSource::Provider
        && !knows_ready_input
        && asks_before_work(text)
    {
        status.state = AgentControlState::Unknown;
    }
    let revision = ferryx_remote_chat::screen::reference_screen_revision(cols, rows, text);
    // A dialog only the terminal can answer is still its own prompt and episode.
    let terminal_only = matches!(
        open,
        Some(ferryx_remote_chat::prompts_core::ReferenceOpenPrompt::Unreadable(_))
    );
    let pending = open.map(ferryx_remote_chat::prompts_core::ReferenceOpenPrompt::into_prompt);
    ObservationDraft {
        session_id: String::new(),
        state: status.state,
        state_source: status.source,
        tier: status.tier,
        prompt_id: pending.as_ref().map(|prompt| prompt.id.clone()),
        kind: pending.map(|prompt| {
            if terminal_only {
                ferryx_remote_chat::prompts_core::REFERENCE_PROMPT_TERMINAL_ONLY.to_string()
            } else {
                prompt_kind(&prompt.kind)
            }
        }),
        screen_revision: Some(revision),
        workspace_id: None,
        outcome: provider.and_then(|report| report.outcome),
        interrupted: false,
        lease_expires_at_ms: None,
    }
}

fn prompt_kind(kind: &ferryx_remote_chat::types::ReferencePromptKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "question".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(session: &str, state: AgentControlState) -> ObservationDraft {
        ObservationDraft {
            session_id: session.into(),
            state,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some("rev".into()),
            workspace_id: None,
            outcome: None,
            lease_expires_at_ms: None,
            interrupted: false,
        }
    }

    #[test]
    fn an_agent_an_earlier_daemon_started_counts_as_up_once_read_idle() {
        let bus = AgentEventBus::new(16);
        bus.publish(draft("idle", AgentControlState::Idle));
        bus.note_adopted("idle");
        assert!(!bus.agent_booted("idle"), "no agent is known in it yet");
        bus.note_agent("idle", true, true);
        assert!(bus.agent_booted("idle"), "its last reading was idle");

        bus.note_adopted("shell");
        assert_eq!(
            bus.agent_mark("shell"),
            None,
            "adoption alone names no agent"
        );

        bus.note_agent("reporting", true, true);
        bus.note_adopted("reporting");
        assert!(!bus.agent_booted("reporting"), "nothing read yet");
        bus.publish(draft("reporting", AgentControlState::Idle));
        assert!(
            bus.agent_booted("reporting"),
            "its own idle report went to the earlier daemon; an idle screen settles it"
        );

        bus.note_adopted("busy");
        bus.note_agent("busy", true, false);
        bus.publish(draft("busy", AgentControlState::Working));
        assert!(!bus.agent_booted("busy"));
    }

    #[test]
    fn the_prompt_filter_forgets_the_oldest_session_past_its_bound() {
        let mut filter = PromptChangeFilter::default();
        let observation = |session: String| AgentObservation {
            sequence: 1,
            session_id: session,
            state: AgentControlState::Blocked,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: Some("p".into()),
            kind: None,
            screen_revision: Some("rev".into()),
            state_since_ms: None,
            screen_changed_at_ms: None,
            read: false,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
        };
        filter.remember_exposure("s0", true);
        for index in 0..=PROMPT_FILTER_SESSIONS {
            assert!(filter.frame(&observation(format!("s{index}"))).is_some());
        }
        assert_eq!(filter.order.len(), PROMPT_FILTER_SESSIONS);
        assert!(filter.seen.len() <= PROMPT_FILTER_SESSIONS);
        assert_eq!(
            filter.exposure("s0"),
            None,
            "the oldest session is forgotten"
        );
        // A forgotten session's unchanged reading sends one spare frame; a remembered one none.
        assert!(filter.frame(&observation("s0".into())).is_some());
        assert!(filter
            .frame(&observation(format!("s{PROMPT_FILTER_SESSIONS}")))
            .is_none());
    }

    #[test]
    fn replay_returns_the_tail_and_a_gap_when_the_cursor_fell_out() {
        let bus = AgentEventBus::new(2);
        let first = bus.publish(draft("s", AgentControlState::Idle));
        let second = bus.publish(draft("s", AgentControlState::Working));
        let third = bus.publish(draft("s", AgentControlState::Blocked));
        assert!(first.sequence < second.sequence && second.sequence < third.sequence);

        match bus.replay(0) {
            AgentReplay::Gap {
                snapshot,
                after_sequence,
            } => {
                assert_eq!(after_sequence, third.sequence);
                assert_eq!(snapshot.len(), 1);
                assert_eq!(snapshot[0].state, AgentControlState::Blocked);
            }
            AgentReplay::Events { .. } => panic!("the dropped head must be a gap"),
        }

        match bus.replay(first.sequence) {
            AgentReplay::Events {
                events,
                after_sequence,
            } => {
                assert_eq!(after_sequence, third.sequence);
                assert_eq!(
                    events
                        .iter()
                        .map(|event| event.sequence)
                        .collect::<Vec<_>>(),
                    vec![second.sequence, third.sequence]
                );
            }
            AgentReplay::Gap { .. } => panic!("a cursor still inside the tail is not a gap"),
        }
    }

    #[test]
    fn a_fresh_cursor_is_not_a_gap_when_other_machine_events_took_the_first_sequences() {
        let bus = AgentEventBus::new(8);
        // Simulate the shared machine-events domain: agent observations start at 4.
        *bus.local_sequence.lock() = 3;
        let first = bus.publish(draft("s", AgentControlState::Idle));
        *bus.local_sequence.lock() = first.sequence + 5;
        let second = bus.publish(draft("s", AgentControlState::Working));
        match bus.replay(0) {
            AgentReplay::Events { events, .. } => {
                assert_eq!(
                    events
                        .iter()
                        .map(|event| event.sequence)
                        .collect::<Vec<_>>(),
                    vec![first.sequence, second.sequence]
                );
            }
            AgentReplay::Gap { .. } => panic!("nothing was evicted, so a cursor of 0 is not a gap"),
        }
        match bus.replay(first.sequence + 2) {
            AgentReplay::Events { events, .. } => assert_eq!(events.len(), 1),
            AgentReplay::Gap { .. } => panic!("a hole made by other machine events is not a gap"),
        }
    }

    #[test]
    fn attention_records_take_strictly_increasing_stamps_on_a_still_clock() {
        let bus = AgentEventBus::with_clock(8, Box::new(|| 1_000));
        let first = bus.attention_record("s");
        let second = bus.attention_record("s");
        let other = bus.attention_record("t");
        assert_eq!(first.observed_at_ms, 1_000);
        assert!(second.observed_at_ms > first.observed_at_ms);
        assert!(other.observed_at_ms > second.observed_at_ms);
        assert!(!first.read && first.episode_id.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn head_covers_a_sequence_issued_before_its_reading_is_logged() {
        let bus = AgentEventBus::new(8);
        let logged = bus.publish(draft("s", AgentControlState::Idle));
        // A reading took its sequence but `publish` has not logged it yet.
        let in_flight = bus.allocate_sequence(&draft("s", AgentControlState::Working), 0);
        // The domain also moved ahead of the log for other machine events.
        *bus.local_sequence.lock() = in_flight + 2;
        let head = bus.head();
        assert_eq!(bus.revision(), logged.sequence);
        assert!(head > bus.revision());
        assert!(in_flight <= head);

        bus.record(in_flight, draft("s", AgentControlState::Working), 0);
        match bus.replay(head) {
            AgentReplay::Events { events, .. } => {
                assert!(
                    events.is_empty(),
                    "a reading at or before head is not newer: {events:?}"
                )
            }
            AgentReplay::Gap { .. } => panic!("head is a valid cursor"),
        }
        let hit = wait_for(
            &bus,
            "s",
            "working",
            head,
            None,
            std::time::Duration::from_secs(1),
        )
        .await;
        assert!(
            hit.is_none(),
            "the in-flight reading must not satisfy a wait from head"
        );
    }

    #[test]
    fn provider_conversation_is_cleared_on_agent_exit() {
        let bus = AgentEventBus::new(8);
        bus.note_agent("s", true, true);
        let first = bus.agent_mark("s").expect("an agent holds the pane");
        bus.set_provider_session_id("s", Some("conv-a"));
        // A shell verdict and an exit both take the conversation with the agent.
        bus.note_agent("s", false, false);
        assert_eq!(bus.provider_session_id("s"), None);
        assert_eq!(bus.agent_mark("s"), None);
        bus.note_agent("s", true, true);
        bus.set_provider_session_id("s", Some("conv-b"));
        bus.agent_left("s");
        assert_eq!(bus.provider_session_id("s"), None);
        bus.note_agent("s", true, false);
        assert_ne!(bus.agent_mark("s").expect("a new agent"), first);
    }

    fn clocked_bus() -> (AgentEventBus, Arc<std::sync::atomic::AtomicI64>) {
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_000));
        let reader = Arc::clone(&clock);
        let bus = AgentEventBus::with_clock(
            8,
            Box::new(move || reader.load(std::sync::atomic::Ordering::SeqCst)),
        );
        (bus, clock)
    }

    fn revised(session: &str, state: AgentControlState, revision: &str) -> ObservationDraft {
        let mut reading = draft(session, state);
        reading.screen_revision = Some(revision.into());
        reading
    }

    #[test]
    fn an_unchanged_revision_keeps_screen_changed_at() {
        let (bus, clock) = clocked_bus();
        let first = bus.publish(draft("s", AgentControlState::Working));
        assert_eq!(first.screen_changed_at_ms, Some(1_000));
        clock.store(5_000, std::sync::atomic::Ordering::SeqCst);
        let mut again = draft("s", AgentControlState::Working);
        again.prompt_id = Some("p".into());
        let second = bus.publish(again);
        assert_eq!(second.screen_changed_at_ms, Some(1_000));
        assert_eq!(second.state_since_ms, Some(1_000));
        assert_eq!(second.slim()["screenChangedAt"], 1_000);
    }

    #[test]
    fn a_state_change_resets_state_since() {
        let (bus, clock) = clocked_bus();
        bus.publish(draft("s", AgentControlState::Working));
        clock.store(5_000, std::sync::atomic::Ordering::SeqCst);
        let idle = bus.publish(draft("s", AgentControlState::Idle));
        assert_eq!(idle.state_since_ms, Some(5_000));
        assert_eq!(idle.screen_changed_at_ms, Some(1_000));
        assert_eq!(idle.slim()["stateSince"], 5_000);
        assert_eq!(
            bus.latest("s").and_then(|seen| seen.state_since_ms),
            Some(5_000)
        );
    }

    #[test]
    fn blocked_to_idle_opens_a_completion_and_stale_prompt_ack_is_refused() {
        let (bus, clock) = clocked_bus();
        bus.publish(draft("s", AgentControlState::Working));
        let mut prompt = draft("s", AgentControlState::Blocked);
        prompt.prompt_id = Some("p1".into());
        bus.publish(prompt);
        clock.store(2_000, std::sync::atomic::Ordering::SeqCst);
        let done = bus.publish(draft("s", AgentControlState::Idle));
        assert_eq!(bus.episode_id("s").as_deref(), Some("done:2000"));
        assert_eq!(done.completed_at_ms, Some(2_000));
        assert!(!done.read && !bus.read_state("s"));
        assert!(bus.acknowledge_episode("s", Some("prompt:p1")).is_none());
        assert!(!bus.read_state("s"));
        clock.store(3_000, std::sync::atomic::Ordering::SeqCst);
        let acked = bus.acknowledge_episode("s", Some("done:2000")).unwrap();
        assert!(acked.read);
        assert_eq!(acked.last_seen_at_ms, Some(3_000));
        bus.publish(draft("s", AgentControlState::Working));
        assert_eq!(bus.completed_at_ms("s"), None);
        assert_eq!(bus.last_seen_at_ms("s"), Some(3_000));
    }

    #[test]
    fn explicit_outcomes_complete_without_a_working_reading() {
        for outcome in [
            ferryx_daemon_client::daemon::protocol::AgentOutcome::Done,
            ferryx_daemon_client::daemon::protocol::AgentOutcome::Error,
        ] {
            let (bus, _) = clocked_bus();
            let mut reading = draft("s", AgentControlState::Idle);
            reading.outcome = Some(outcome);
            assert_eq!(bus.publish(reading).completed_at_ms, Some(1_000));
            assert_eq!(bus.episode_id("s").as_deref(), Some("done:1000"));
            assert!(!bus.read_state("s"));
        }
    }

    #[test]
    fn interrupted_or_manual_release_does_not_complete_a_turn() {
        let (bus, _) = clocked_bus();
        bus.publish(draft("s", AgentControlState::Working));
        let mut release = draft("s", AgentControlState::Idle);
        release.interrupted = true;
        bus.publish(release);
        assert_eq!(bus.completion("s"), None);
        assert_eq!(bus.completed_at_ms("s"), None);
    }

    #[test]
    fn explicit_removal_evicts_readings_seeds_marks_and_inputs() {
        let (bus, _) = clocked_bus();
        bus.seed_stamps([("seed".into(), seed(AgentControlState::Idle, "r", 1, 2))]);
        bus.publish(draft("s", AgentControlState::Working));
        bus.publish(draft("s", AgentControlState::Idle));
        bus.note_input("s", None);
        assert!(bus.remove_session("s"));
        assert!(bus.remove_session("seed"));
        assert!(!bus.remove_session("s"));
        assert!(bus.snapshot().is_empty());
        assert!(bus.latest("s").is_none());
        assert!(bus.stamps("s").is_none() && bus.stamps("seed").is_none());
        assert!(bus.episode_id("s").is_none() && bus.completion("s").is_none());
        assert!(bus.completed_at_ms("s").is_none());
        assert!(!bus.inputs.lock().sessions.contains_key("s"));
    }

    /// sps N1: an agent that goes from one turn to the next without reporting idle keeps the
    /// working episode's `state_since_ms`. Input into the pane can start that next turn, so it
    /// ends the proof; and a turn-over seen on a reading taken before the input is no proof.
    #[tokio::test]
    async fn input_into_the_pane_ends_the_turn_over_proof() {
        let (bus, clock) = clocked_bus();
        let working = |revision: &str| ObservationDraft {
            state_source: AgentStateSource::Provider,
            tier: AgentTier::Native,
            ..revised("s", AgentControlState::Working, revision)
        };
        let turn_a = bus.publish(working("a"));
        bus.note_turn_over(&turn_a);
        assert!(bus.turn_over_covers(&turn_a));

        // Message B is typed; its turn runs Working with the same since.
        bus.note_input("s", Some("b"));
        clock.fetch_add(10, std::sync::atomic::Ordering::SeqCst);
        let turn_b = bus.publish(working("b"));
        assert_eq!(turn_b.state_since_ms, turn_a.state_since_ms);
        assert!(!bus.turn_over_covers(&turn_b), "turn b is running");

        // A late judgement of turn a, from the reading before B's input, proves nothing.
        bus.note_turn_over(&turn_a);
        assert!(!bus.turn_over_covers(&turn_b));

        // B's own end, seen on a reading taken after its input, still counts.
        bus.note_turn_over(&turn_b);
        assert!(bus.turn_over_covers(&turn_b));
        bus.end_turn_over("s");
        assert!(
            !bus.turn_over_covers(&turn_b),
            "a new report of its own ends it"
        );
    }

    #[test]
    fn last_seen_is_monotonic_and_reads_only_completed_episodes() {
        let (bus, clock) = clocked_bus();
        bus.publish(draft("s", AgentControlState::Working));
        bus.publish(draft("s", AgentControlState::Idle));
        bus.acknowledge("s");
        clock.store(500, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(bus.acknowledge("s").unwrap().last_seen_at_ms, Some(1_000));
        let mut log = bus.log.lock();
        let mark = log.reads.get_mut("s").unwrap();
        mark.read = false;
        assert!(mark_is_read(mark));
        mark.episode = Some("prompt:p1".into());
        assert!(!mark_is_read(mark));
    }

    #[test]
    fn a_completion_in_the_millisecond_of_the_last_ack_opens_unread() {
        // The clock never moves: the ack and the next completion share one millisecond.
        let (bus, _clock) = clocked_bus();
        bus.publish(draft("s", AgentControlState::Working));
        bus.publish(draft("s", AgentControlState::Idle));
        bus.acknowledge("s");
        assert!(bus.read_state("s"));
        bus.publish(draft("s", AgentControlState::Working));
        let next = bus.publish(draft("s", AgentControlState::Idle));
        assert!(!next.read, "{next:?}");
        assert!(!bus.read_state("s"), "a new completion starts unread");
        assert!(next.completed_at_ms > next.last_seen_at_ms, "{next:?}");
        bus.acknowledge("s");
        assert!(bus.read_state("s"));
        assert!(bus.last_seen_at_ms("s") >= bus.completed_at_ms("s"));
    }

    #[test]
    fn a_revision_change_in_the_same_state_moves_only_screen_changed_at() {
        let (bus, clock) = clocked_bus();
        bus.publish(revised("s", AgentControlState::Working, "r1"));
        clock.store(7_000, std::sync::atomic::Ordering::SeqCst);
        let next = bus.publish(revised("s", AgentControlState::Working, "r2"));
        assert_eq!(next.state_since_ms, Some(1_000));
        assert_eq!(next.screen_changed_at_ms, Some(7_000));
    }

    #[test]
    fn the_slim_payload_has_no_prompt_body() {
        let observation = AgentObservation {
            sequence: 1,
            session_id: "s".into(),
            state: AgentControlState::Blocked,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: Some("p".into()),
            kind: Some("approval".into()),
            screen_revision: Some("rev".into()),
            state_since_ms: Some(1_000),
            screen_changed_at_ms: Some(2_000),
            read: false,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
        };
        let slim = observation.slim();
        assert_eq!(slim["stateSince"], 1_000);
        assert_eq!(slim["screenChangedAt"], 2_000);
        assert_eq!(slim["sessionId"], "s");
        assert_eq!(slim["promptId"], "p");
        assert_eq!(slim["kind"], "approval");
        assert!(slim.get("body").is_none());
        assert!(slim.get("text").is_none());
        assert!(slim.get("screen").is_none());
    }

    #[test]
    fn quiet_time_makes_a_screen_only_unknown_idle_and_leaves_a_provider_alone() {
        let quiet = classify_screen(None, 80, 24, "hello", "", true, &[]);
        assert_eq!(quiet.state, AgentControlState::Idle);
        assert_eq!(quiet.state_source, AgentStateSource::Screen);
        let fresh = classify_screen(None, 80, 24, "hello", "", false, &[]);
        assert_eq!(fresh.state, AgentControlState::Unknown);

        let provider = ProviderReport {
            agent: Some("omo".into()),
            state: "working".into(),
            self_reported: true,
            detail: None,
            outcome: None,
        };
        let held = classify_screen(Some(&provider), 80, 24, "hello", "", true, &[]);
        assert_eq!(held.state, AgentControlState::Working);
        assert_eq!(held.state_source, AgentStateSource::Provider);
        assert_eq!(held.tier, AgentTier::Native);
    }

    /// MINOR 9: a quiet screen none of claude's rules matches (a dialog no catalog knows) is no
    /// evidence that claude takes input, so it stays Unknown and is not typed into; an agent whose
    /// manifest has no idle rule (droid) still settles to Idle on the quiet timer. On a397207f2
    /// both read Idle after the quiet time.
    #[test]
    fn a_quiet_unknown_screen_is_idle_only_for_an_agent_that_cannot_show_its_ready_input() {
        let screen_of = |agent: &str| ProviderReport {
            agent: Some(agent.into()),
            state: "unknown".into(),
            self_reported: false,
            detail: None,
            outcome: None,
        };
        let claude = classify_screen(Some(&screen_of("claude")), 80, 24, "hello", "", true, &[]);
        assert_eq!(claude.state, AgentControlState::Unknown);
        let droid = classify_screen(Some(&screen_of("droid")), 80, 24, "hello", "", true, &[]);
        assert_eq!(droid.state, AgentControlState::Idle);
        assert_eq!(droid.state_source, AgentStateSource::Screen);
        // Nor does a quiet login or update screen of an agent without idle rules read Idle: the
        // quiet timer moved both to Idle before, and queued work was typed into them.
        for asking in [
            "Welcome to Droid\n\nPlease sign in to continue:\n> ",
            "Droid v2.1\n\nA new version is available. Press Enter to continue",
        ] {
            let held = classify_screen(Some(&screen_of("droid")), 80, 24, asking, "", true, &[]);
            assert_eq!(held.state, AgentControlState::Unknown, "{asking}");
        }
    }

    #[test]
    fn a_prompt_on_the_screen_stays_blocked_through_the_quiet_timer() {
        let screen = include_str!(
            "../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"
        );
        let reading = classify_screen(None, 100, 30, screen, "", true, &[]);
        assert_eq!(reading.state, AgentControlState::Blocked);
        assert!(reading.prompt_id.is_some(), "the approval card has an id");
        assert_eq!(reading.kind.as_deref(), Some("approval"));
    }

    #[test]
    fn an_open_maho_permission_menu_is_blocked_even_while_the_agent_reports_working() {
        let provider = ProviderReport {
            agent: Some("maho".into()),
            state: "working".into(),
            self_reported: true,
            detail: None,
            outcome: None,
        };
        let screen = include_str!(
            "../../../crates/ferryx-remote-chat/src/fixtures/prompt-omo/maho-approval.screen"
        );
        // The approval card is read only for a permission the agent's own extension holds open;
        // a menu a command merely prints is still blocked, but only the terminal can answer it.
        let held = [ferryx_remote_chat::types::PendingPermission {
            id: "permission-1".to_string(),
            session_id: "s".to_string(),
            permission: "todo".to_string(),
            tool: "todo".to_string(),
            input: serde_json::json!({ "op": "init" }),
        }];
        let reading = classify_screen(Some(&provider), 120, 32, screen, "", false, &held);
        assert_eq!(reading.state, AgentControlState::Blocked);
        assert_eq!(reading.kind.as_deref(), Some("approval"));
        let unheld = classify_screen(Some(&provider), 120, 32, screen, "", false, &[]);
        assert_eq!(unheld.state, AgentControlState::Blocked);
        assert_eq!(
            unheld.kind.as_deref(),
            Some(ferryx_remote_chat::prompts_core::REFERENCE_PROMPT_TERMINAL_ONLY)
        );
    }

    #[test]
    fn only_other_input_on_the_same_pane_after_the_cursor_is_foreign() {
        let bus = AgentEventBus::new(8);
        bus.note_input("pane", Some("before"));
        let cursor = bus.input_cursor();
        assert!(
            !bus.foreign_input_since("pane", cursor, "mine"),
            "earlier input is not foreign"
        );
        bus.note_input("pane", Some("mine"));
        bus.note_input("other-pane", Some("theirs"));
        assert!(!bus.foreign_input_since("pane", cursor, "mine"));
        bus.note_input("pane", None);
        assert!(
            bus.foreign_input_since("pane", cursor, "mine"),
            "untagged input is foreign"
        );

        // Marks that fell out of the bounded ledger after the cursor count as foreign.
        let cursor = bus.input_cursor();
        for _ in 0..=INPUT_MARKS_PER_SESSION {
            bus.note_input("busy", Some("mine"));
        }
        assert!(
            bus.foreign_input_since("busy", cursor, "mine"),
            "a mark evicted after the cursor can no longer be attributed"
        );
    }

    #[test]
    fn input_between_two_stamps_is_told_only_while_the_ledger_covers_them() {
        let now = Arc::new(std::sync::atomic::AtomicI64::new(1_000));
        let clock = Arc::clone(&now);
        let bus = AgentEventBus::with_clock(
            8,
            Box::new(move || clock.load(std::sync::atomic::Ordering::SeqCst)),
        );
        assert_eq!(
            bus.input_between("pane", 500, 2_000),
            None,
            "before the bus ran"
        );
        assert_eq!(bus.input_between("pane", 1_000, 2_000), Some(false));
        now.store(1_500, std::sync::atomic::Ordering::SeqCst);
        bus.note_input("pane", None);
        assert_eq!(bus.input_between("pane", 1_000, 2_000), Some(true));
        assert_eq!(bus.input_between("pane", 1_500, 2_000), Some(false));
        assert_eq!(bus.input_between("other", 1_000, 2_000), Some(false));
        now.store(3_000, std::sync::atomic::Ordering::SeqCst);
        for _ in 0..=INPUT_MARKS_PER_SESSION {
            bus.note_input("pane", Some("hub"));
        }
        assert_eq!(
            bus.input_between("pane", 1_000, 2_000),
            None,
            "a mark that fell out of the ledger after the span's start may have been in it"
        );
    }

    /// sps-fix3-queue: maho's reporter stopped publishing after a reload, its idle reading
    /// predated every later input, and each message after the next waited `AGENT_BUSY` for ever.
    #[tokio::test(start_paused = true)]
    async fn an_input_whose_turn_the_transcript_shows_over_needs_no_later_reading() {
        let bus = AgentEventBus::new(8);
        let horizon = std::time::Duration::from_secs(3);
        bus.note_input("pane", Some("probe"));
        tokio::time::advance(horizon * 2).await;
        assert!(
            !bus.input_observed("pane", 0, horizon),
            "an old reading covers no new input"
        );

        bus.note_input_answered("pane", "probe");
        assert!(bus.input_observed("pane", 0, horizon));

        // A newer input keeps its own mark: its turn may run.
        bus.note_input("pane", Some("first"));
        bus.note_input("pane", None);
        bus.note_input_answered("pane", "first");
        tokio::time::advance(horizon * 2).await;
        assert!(!bus.input_observed("pane", 0, horizon));
    }

    /// sps-fix3-queue, nirvana g1-q: the hub answered maho's question under "g1-q-answer"; the
    /// transcript showed g1-q over, but the answer's mark stayed the newest and the next message
    /// waited `AGENT_BUSY` for ever.
    #[tokio::test(start_paused = true)]
    async fn answers_to_its_prompt_do_not_keep_an_answered_turn_s_input_open() {
        let bus = AgentEventBus::new(8);
        let horizon = std::time::Duration::from_secs(3);
        bus.note_input("pane", Some("g1-q"));
        bus.note_answer_input("pane", "g1-q-answer");
        bus.note_answer_input("pane", "g1-q-answer");
        tokio::time::advance(horizon * 2).await;
        assert!(!bus.input_observed("pane", 0, horizon));
        bus.note_input_answered("pane", "g1-q");
        assert!(
            bus.input_observed("pane", 0, horizon),
            "the answers continued g1-q's turn"
        );

        // Keys that are not an answer may start a turn of their own.
        bus.note_input("pane", Some("next"));
        bus.note_answer_input("pane", "next-answer");
        bus.note_input("pane", None);
        bus.note_input_answered("pane", "next");
        tokio::time::advance(horizon * 2).await;
        assert!(!bus.input_observed("pane", 0, horizon));
    }

    #[tokio::test(start_paused = true)]
    async fn an_input_is_observed_only_by_a_later_reading_past_the_horizon() {
        let bus = AgentEventBus::new(8);
        let horizon = std::time::Duration::from_secs(3);
        assert!(
            bus.input_observed("pane", 0, horizon),
            "a pane no input reached is settled"
        );
        assert!(bus.input_settles_at("pane", horizon).is_none());

        let earlier = bus.publish(draft("pane", AgentControlState::Idle));
        let typed = tokio::time::Instant::now();
        bus.note_input("pane", Some("theirs"));
        assert_eq!(bus.input_settles_at("pane", horizon), Some(typed + horizon));
        assert!(
            !bus.input_observed("pane", earlier.sequence, horizon),
            "a reading from before"
        );
        let later = bus.publish(draft("pane", AgentControlState::Working));
        assert!(
            !bus.input_observed("pane", later.sequence, horizon),
            "within the horizon"
        );
        tokio::time::advance(horizon).await;
        assert!(
            !bus.input_observed("pane", earlier.sequence, horizon),
            "still from before"
        );
        assert!(bus.input_observed("pane", later.sequence, horizon));
        assert!(bus.input_observed("other-pane", 0, horizon), "per pane");
    }

    fn seed(state: AgentControlState, revision: &str, since: i64, changed: i64) -> SessionStamps {
        SessionStamps {
            state,
            screen_revision: Some(revision.into()),
            state_since_ms: Some(since),
            screen_changed_at_ms: Some(changed),
            read: None,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
        }
    }

    #[test]
    fn a_fresh_bus_keeps_seeded_stamps_when_state_and_revision_are_unchanged() {
        let (bus, clock) = clocked_bus();
        bus.seed_stamps([(
            "s".to_string(),
            seed(AgentControlState::Working, "rev", 100, 200),
        )]);
        // The restart happened at 1_000 (the bus clock), long after both seeded times.
        clock.store(9_000, std::sync::atomic::Ordering::SeqCst);
        let first = bus.publish(draft("s", AgentControlState::Working));
        assert_eq!(first.state_since_ms, Some(100));
        assert_eq!(
            first.screen_changed_at_ms,
            Some(200),
            "downtime is not hidden by a reset"
        );
        assert_eq!(first.slim()["screenChangedAt"], 200);
    }

    #[test]
    fn a_seed_stands_in_before_the_first_reading_and_is_not_a_reading() {
        let (bus, _clock) = clocked_bus();
        bus.seed_stamps([(
            "s".to_string(),
            seed(AgentControlState::Idle, "rev", 100, 200),
        )]);
        assert_eq!(
            bus.stamps("s"),
            Some(seed(AgentControlState::Idle, "rev", 100, 200))
        );
        assert!(
            bus.latest("s").is_none() && bus.snapshot().is_empty(),
            "a seed is not an observation"
        );
        assert_eq!(bus.revision(), 0);
        assert_eq!(
            bus.stamps("unknown-session"),
            None,
            "a session nobody persisted stays None"
        );
    }

    #[test]
    fn a_changed_state_after_restart_moves_only_state_since() {
        let (bus, clock) = clocked_bus();
        bus.seed_stamps([(
            "s".to_string(),
            seed(AgentControlState::Working, "rev", 100, 200),
        )]);
        clock.store(5_000, std::sync::atomic::Ordering::SeqCst);
        let idle = bus.publish(draft("s", AgentControlState::Idle));
        assert_eq!(idle.state_since_ms, Some(5_000));
        assert_eq!(idle.screen_changed_at_ms, Some(200));
    }

    #[test]
    fn a_changed_revision_after_restart_moves_only_screen_changed_at() {
        let (bus, clock) = clocked_bus();
        bus.seed_stamps([(
            "s".to_string(),
            seed(AgentControlState::Working, "old", 100, 200),
        )]);
        clock.store(6_000, std::sync::atomic::Ordering::SeqCst);
        let next = bus.publish(revised("s", AgentControlState::Working, "new"));
        assert_eq!(next.state_since_ms, Some(100));
        assert_eq!(next.screen_changed_at_ms, Some(6_000));
    }

    #[test]
    fn an_unseeded_session_after_restart_starts_at_the_observation_time() {
        let (bus, _clock) = clocked_bus();
        bus.seed_stamps([(
            "other".to_string(),
            seed(AgentControlState::Working, "rev", 100, 200),
        )]);
        let first = bus.publish(draft("s", AgentControlState::Working));
        assert_eq!(first.state_since_ms, Some(1_000));
        assert_eq!(first.screen_changed_at_ms, Some(1_000));
    }

    #[test]
    fn a_seed_never_overrides_a_reading_this_run_already_made() {
        let (bus, _clock) = clocked_bus();
        bus.publish(draft("s", AgentControlState::Working));
        bus.seed_stamps([(
            "s".to_string(),
            seed(AgentControlState::Working, "rev", 1, 2),
        )]);
        assert_eq!(
            bus.stamps("s").and_then(|seen| seen.state_since_ms),
            Some(1_000)
        );
    }

    #[test]
    fn the_sink_hears_only_changed_stamps_with_the_state_and_revision_they_measure() {
        let (bus, clock) = clocked_bus();
        let heard = Arc::new(Mutex::new(Vec::<(String, SessionStamps)>::new()));
        let sink_heard = Arc::clone(&heard);
        bus.set_stamp_sink(Arc::new(move |id, stamps| {
            sink_heard.lock().push((id.to_string(), stamps.clone()))
        }));
        bus.publish(revised("s", AgentControlState::Working, "r1"));
        // Same state, revision and stamps, and the same prompt again: nothing to persist.
        let mut prompt_only = revised("s", AgentControlState::Working, "r1");
        prompt_only.prompt_id = Some("p".into());
        bus.publish(prompt_only.clone());
        bus.publish(prompt_only);
        clock.store(4_000, std::sync::atomic::Ordering::SeqCst);
        bus.publish(revised("s", AgentControlState::Working, "r2"));
        let heard = heard.lock();
        // The new prompt opened an unread episode, which the journal keeps with the stamps.
        let episode = Some(ReadMark {
            episode: Some("prompt:p".into()),
            read: false,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
        });
        assert_eq!(heard.len(), 3, "{heard:?}");
        assert_eq!(
            heard[0].1,
            seed(AgentControlState::Working, "r1", 1_000, 1_000)
        );
        assert_eq!(
            heard[1].1,
            SessionStamps {
                read: episode.clone(),
                ..seed(AgentControlState::Working, "r1", 1_000, 1_000)
            }
        );
        assert_eq!(
            heard[2].1,
            SessionStamps {
                read: episode,
                ..seed(AgentControlState::Working, "r2", 1_000, 4_000)
            }
        );
    }

    #[test]
    fn an_unchanged_seeded_session_does_not_rewrite_its_stamps_on_the_first_reading() {
        let (bus, _clock) = clocked_bus();
        let heard = Arc::new(Mutex::new(0usize));
        let sink_heard = Arc::clone(&heard);
        bus.set_stamp_sink(Arc::new(move |_, _| *sink_heard.lock() += 1));
        bus.seed_stamps([(
            "s".to_string(),
            seed(AgentControlState::Working, "rev", 100, 200),
        )]);
        bus.publish(draft("s", AgentControlState::Working));
        assert_eq!(*heard.lock(), 0);
    }

    mod read_state {
        use super::*;

        fn prompt(session: &str, prompt_id: &str) -> ObservationDraft {
            let mut reading = draft(session, AgentControlState::Blocked);
            reading.prompt_id = Some(prompt_id.into());
            reading.kind = Some("question".into());
            reading
        }

        #[test]
        fn a_new_wait_episode_is_unread() {
            let (bus, clock) = clocked_bus();
            bus.publish(draft("s", AgentControlState::Working));
            assert!(!bus.read_state("s"));
            let blocked = bus.publish(prompt("s", "p1"));
            assert!(!blocked.read, "a new prompt is unread");
            assert_eq!(blocked.slim()["read"], false);
            clock.store(2_000, std::sync::atomic::Ordering::SeqCst);
            bus.publish(draft("s", AgentControlState::Working));
            clock.store(3_000, std::sync::atomic::Ordering::SeqCst);
            let done = bus.publish(draft("s", AgentControlState::Idle));
            assert!(
                !done.read,
                "a working -> idle edge is a new unread completion"
            );
            assert!(!bus.read_state("s"));
        }

        #[tokio::test]
        async fn acknowledge_marks_read_and_publishes_an_observation() {
            let bus = AgentEventBus::new(8);
            let before = bus.publish(prompt("s", "p1"));
            let mut events = bus.subscribe();
            let acked = bus.acknowledge("s").expect("the session has a reading");
            assert!(acked.read && bus.read_state("s"));
            assert!(
                acked.sequence > before.sequence,
                "the flip is a new sequence"
            );
            assert_eq!(
                events.recv().await.unwrap(),
                acked,
                "subscribers hear the flip"
            );
            match bus.replay(before.sequence) {
                AgentReplay::Events { events, .. } => {
                    assert_eq!(events.len(), 1);
                    assert!(events[0].read);
                    assert_eq!(events[0].sequenced()["read"], true);
                }
                AgentReplay::Gap { .. } => panic!("the flip is on the events log"),
            }
            // The observer's next unchanged tick does not undo the acknowledgement.
            assert!(bus.latest("s").unwrap().same_reading(&prompt("s", "p1")));
            assert!(bus.publish(prompt("s", "p1")).read);
            assert!(bus.acknowledge("unknown").is_none());
        }

        #[test]
        fn a_new_prompt_after_ack_is_unread_again() {
            let (bus, clock) = clocked_bus();
            bus.publish(prompt("s", "p1"));
            bus.acknowledge("s");
            assert!(bus.read_state("s"));
            let next = bus.publish(prompt("s", "p2"));
            assert!(
                !next.read && !bus.read_state("s"),
                "a new prompt id reopens attention"
            );
            bus.acknowledge("s");
            bus.publish(draft("s", AgentControlState::Working));
            clock.store(9_000, std::sync::atomic::Ordering::SeqCst);
            assert!(
                !bus.publish(draft("s", AgentControlState::Idle)).read,
                "a new completion reopens it"
            );
        }

        #[test]
        fn acking_an_open_demand_makes_it_seen_without_resolving_the_prompt() {
            let bus = AgentEventBus::new(8);
            bus.publish(prompt("s", "p1"));
            let acked = bus.acknowledge("s").unwrap();
            assert!(acked.read);
            assert_eq!(acked.state, AgentControlState::Blocked, "still waiting");
            assert_eq!(
                acked.prompt_id.as_deref(),
                Some("p1"),
                "the prompt stays open"
            );
            assert_eq!(acked.kind.as_deref(), Some("question"));
            let repaint = bus.publish(ObservationDraft {
                screen_revision: Some("r2".into()),
                ..prompt("s", "p1")
            });
            assert!(
                repaint.read,
                "the same prompt stays seen until a new prompt id"
            );
        }

        #[test]
        fn a_prompt_published_while_an_ack_is_in_flight_stays_unread() {
            // The clock is read after acknowledge's snapshot and before its record, with no lock
            // held: publishing there is a prompt landing exactly in that gap.
            let hook: Arc<std::sync::OnceLock<std::sync::Weak<AgentEventBus>>> = Arc::default();
            let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let clock = {
                let (hook, armed) = (Arc::clone(&hook), Arc::clone(&armed));
                move || {
                    if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        if let Some(bus) = hook.get().and_then(std::sync::Weak::upgrade) {
                            bus.publish(prompt("s", "p2"));
                        }
                    }
                    1_000
                }
            };
            let bus = Arc::new(AgentEventBus::with_clock(8, Box::new(clock)));
            hook.set(Arc::downgrade(&bus)).unwrap();
            bus.publish(prompt("s", "p1"));
            armed.store(true, std::sync::atomic::Ordering::SeqCst);
            let acked = bus.acknowledge("s").expect("the session has a reading");
            assert_eq!(
                acked.prompt_id.as_deref(),
                Some("p2"),
                "the ack re-records the newest reading"
            );
            assert!(
                !acked.read,
                "the prompt that opened during the ack is unread"
            );
            assert!(!bus.read_state("s"));
            assert_eq!(
                bus.latest("s").unwrap().prompt_id.as_deref(),
                Some("p2"),
                "no stale copy replaced it"
            );
            assert!(bus.acknowledge("s").unwrap().read, "a later ack marks it");
        }

        #[test]
        fn a_read_mark_survives_a_restart_through_the_journaled_stamps() {
            let bus = AgentEventBus::new(8);
            let heard = Arc::new(Mutex::new(None::<SessionStamps>));
            let sink_heard = Arc::clone(&heard);
            bus.set_stamp_sink(Arc::new(move |_, stamps| {
                *sink_heard.lock() = Some(stamps.clone())
            }));
            bus.publish(prompt("s", "p1"));
            bus.acknowledge("s");
            let persisted = heard.lock().clone().expect("the ack was journaled");
            assert_eq!(
                persisted
                    .read
                    .as_ref()
                    .and_then(|mark| mark.episode.as_deref()),
                Some("prompt:p1")
            );
            assert!(persisted.read.as_ref().unwrap().read);
            assert!(persisted.last_seen_at_ms.is_some());
            let restarted = AgentEventBus::new(8);
            restarted.seed_stamps([("s".to_string(), persisted)]);
            assert!(restarted.read_state("s"));
            assert!(restarted.publish(prompt("s", "p1")).read);
            assert!(!restarted.publish(prompt("s", "p2")).read);
        }

        #[test]
        fn an_unread_completion_survives_a_restart_and_a_new_turn_ends_it() {
            let (bus, clock) = clocked_bus();
            let heard = Arc::new(Mutex::new(None::<SessionStamps>));
            let sink_heard = Arc::clone(&heard);
            bus.set_stamp_sink(Arc::new(move |_, stamps| {
                *sink_heard.lock() = Some(stamps.clone())
            }));
            bus.publish(draft("s", AgentControlState::Working));
            clock.store(5_000, std::sync::atomic::Ordering::SeqCst);
            bus.publish(draft("s", AgentControlState::Idle));
            assert_eq!(bus.completion("s"), Some(Some(5_000)));
            let persisted = heard.lock().clone().expect("the completion was journaled");
            let restarted = AgentEventBus::new(8);
            restarted.seed_stamps([("s".to_string(), persisted)]);
            assert_eq!(
                restarted.completion("s"),
                Some(Some(5_000)),
                "a restart keeps the completion"
            );
            assert!(!restarted.read_state("s"), "and keeps it unread");
            restarted.publish(draft("s", AgentControlState::Working));
            assert_eq!(restarted.completion("s"), None, "a new turn ends it");
        }

        #[test]
        fn working_to_unknown_with_no_state_source_does_not_open_a_completion() {
            let (bus, clock) = clocked_bus();
            bus.publish(draft("s", AgentControlState::Working));
            clock.store(5_000, std::sync::atomic::Ordering::SeqCst);
            let mut empty_shell = draft("s", AgentControlState::Unknown);
            empty_shell.state_source = AgentStateSource::None;
            bus.publish(empty_shell);
            assert_eq!(
                bus.completion("s"),
                None,
                "an unknown shell with no agent signal is not a reported completion"
            );
        }
    }

    #[test]
    fn the_journal_batcher_keeps_the_newest_stamps_and_every_observation_in_order() {
        let (queue, updates) = std::sync::mpsc::channel();
        let observed = |sequence: u64| {
            JournalUpdate::Observed(
                "epoch".into(),
                AgentObservation {
                    sequence,
                    session_id: "s".into(),
                    state: AgentControlState::Working,
                    state_source: AgentStateSource::Screen,
                    tier: AgentTier::Screen,
                    prompt_id: None,
                    kind: None,
                    screen_revision: Some("rev".into()),
                    state_since_ms: None,
                    screen_changed_at_ms: None,
                    read: false,
                    completed_at_ms: None,
                    last_seen_at_ms: None,
                    lease_expires_at_ms: None,
                },
            )
        };
        queue
            .send(JournalUpdate::Stamps(
                "a".to_string(),
                seed(AgentControlState::Working, "r1", 1, 1),
            ))
            .unwrap();
        queue.send(observed(3)).unwrap();
        queue
            .send(JournalUpdate::Stamps(
                "a".to_string(),
                seed(AgentControlState::Working, "r2", 1, 2),
            ))
            .unwrap();
        queue.send(observed(4)).unwrap();
        queue.send(observed(5)).unwrap();
        drop(queue);
        let (batch, closed) =
            next_journal_batch(&updates, Duration::from_secs(5)).expect("a batch");
        assert!(
            closed,
            "a disconnected queue ends the writer without waiting out the window"
        );
        assert_eq!(
            batch.stamps.len(),
            1,
            "stamps collapse to the newest per session"
        );
        assert_eq!(batch.stamps["a"].screen_revision.as_deref(), Some("r2"));
        assert_eq!(
            batch
                .observations
                .iter()
                .map(|(_, observation)| observation.sequence)
                .collect::<Vec<_>>(),
            vec![3, 4, 5],
            "a replay is a sequence, so every row keeps its arrival order"
        );
        assert!(next_journal_batch(&updates, Duration::from_secs(5)).is_none());
    }

    #[tokio::test]
    async fn a_subscriber_that_subscribed_first_receives_one_history_frame_without_a_path() {
        use ferryx_foundation::scoped_contracts::{Epoch, TargetRef};
        use ferryx_remote_chat::types::{ReferenceHistoryEvent, ReferenceTargetRef};

        let bus = AgentEventBus::new(4);
        let mut frames = bus.subscribe_history();
        let event = ReferenceHistoryEvent::ReferenceHistoryChanged {
            target: ReferenceTargetRef::without_provider_session(TargetRef {
                host_id: "host".into(),
                owner_id: "owner".into(),
                epoch: Epoch(3),
                backend_session_id: "sess".into(),
            }),
            change_seq: "7".into(),
        };
        bus.publish_reference_history(&event);
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), frames.recv())
            .await
            .expect("bounded")
            .expect("frame");
        assert_eq!(frame, serde_json::to_string(&event).expect("opaque frame"));
        assert!(!frame.contains("path"));
        assert!(!frame.contains("/tmp"));
        assert_eq!(
            reference_history_frame_session(&frame).as_deref(),
            Some("sess")
        );
        let value: serde_json::Value = serde_json::from_str(&frame).expect("json");
        assert_eq!(value["type"], "referenceHistoryChanged");
        assert_eq!(value["changeSeq"], "7");
        assert!(value.get("path").is_none());
        assert!(value["target"].get("model").is_none());
    }

    mod durable_history {
        use super::*;

        fn row(
            instance: &str,
            sequence: u64,
            session: &str,
            state: AgentControlState,
        ) -> DurableObservation {
            DurableObservation {
                instance: instance.into(),
                observation: AgentObservation {
                    sequence,
                    session_id: session.into(),
                    state,
                    state_source: AgentStateSource::Screen,
                    tier: AgentTier::Screen,
                    prompt_id: None,
                    kind: None,
                    screen_revision: Some(format!("rev-{sequence}")),
                    state_since_ms: Some(1_000),
                    screen_changed_at_ms: Some(1_000),
                    read: false,
                    completed_at_ms: None,
                    last_seen_at_ms: None,
                    lease_expires_at_ms: None,
                },
            }
        }

        fn history(instance: &str, rows: Vec<DurableObservation>, head: u64) -> ObservationHistory {
            ObservationHistory {
                instance: Some(instance.into()),
                head,
                evicted_through: 0,
                retained: rows,
            }
        }

        /// A `push` trims to capacity, remembers the highest dropped sequence, and refuses a
        /// retried row so a duplicate write cannot extend the tail twice.
        #[test]
        fn push_evicts_at_capacity_and_reports_through_evicted_through() {
            let mut log = ObservationHistory::default();
            for sequence in 1..=4 {
                assert!(log.push(
                    "epoch-a",
                    &row("epoch-a", sequence, "s", AgentControlState::Working).observation,
                    2
                ));
            }
            assert_eq!(log.retained.len(), 2, "the tail is bounded by capacity");
            assert_eq!(
                log.retained
                    .iter()
                    .map(|row| row.observation.sequence)
                    .collect::<Vec<_>>(),
                vec![3, 4]
            );
            assert_eq!(log.evicted_through, 2, "a cursor at 2 missed a reading");
            assert_eq!(log.head, 4);

            // A retried write of the newest row is not a second reading.
            assert!(!log.push(
                "epoch-a",
                &row("epoch-a", 4, "s", AgentControlState::Idle).observation,
                2
            ));
            assert_eq!(log.retained.len(), 2);
            assert_eq!(
                log.retained.last().map(|row| row.observation.state),
                Some(AgentControlState::Working)
            );
        }

        /// `snapshot` is one row per session: the newest reading, ordered by session id.
        #[test]
        fn snapshot_returns_the_newest_reading_per_session_once() {
            let mut log = ObservationHistory::default();
            for (sequence, session, state) in [
                (1, "b", AgentControlState::Working),
                (2, "a", AgentControlState::Blocked),
                (3, "b", AgentControlState::Idle),
                (4, "a", AgentControlState::Working),
            ] {
                log.push(
                    "epoch-a",
                    &row("epoch-a", sequence, session, state).observation,
                    8,
                );
            }
            let snapshot = log.snapshot();
            assert_eq!(
                snapshot
                    .iter()
                    .map(|seen| seen.session_id.as_str())
                    .collect::<Vec<_>>(),
                vec!["a", "b"],
                "one row per session, sorted"
            );
            assert_eq!(snapshot[0].sequence, 4, "a's newest reading");
            assert_eq!(snapshot[1].sequence, 3, "b's newest reading");
            assert_eq!(snapshot[1].state, AgentControlState::Idle);
        }

        /// A row of another epoch replaces the tail rather than splicing into it: two epochs'
        /// sequences overlap, so keeping both would order readings that never shared a domain.
        #[test]
        fn a_row_of_another_epoch_replaces_the_tail_instead_of_splicing() {
            let mut log = ObservationHistory::default();
            log.push(
                "epoch-a",
                &row("epoch-a", 7, "s", AgentControlState::Working).observation,
                8,
            );
            log.push(
                "epoch-b",
                &row("epoch-b", 1, "s", AgentControlState::Idle).observation,
                8,
            );
            assert_eq!(log.instance.as_deref(), Some("epoch-b"));
            assert_eq!(log.retained.len(), 1);
            assert_eq!(log.retained[0].observation.sequence, 1);
            assert_eq!(
                log.evicted_through, 0,
                "the new epoch starts with nothing evicted"
            );
            assert_eq!(log.head, 1);
        }

        #[test]
        fn a_restart_keeps_history_as_snapshot_but_gaps_old_epoch_cursors() {
            let before = AgentEventBus::new(8);
            let mut first = None;
            for _ in 1..=5 {
                first = Some(before.publish(draft("s", AgentControlState::Working)));
            }
            let cursor = 10;
            let epoch = before.instance().to_string();
            let tail = history(
                &epoch,
                vec![DurableObservation {
                    instance: epoch.clone(),
                    observation: first.expect("row at agent head 5"),
                }],
                5,
            );
            drop(before);

            let after = AgentEventBus::new(8);
            assert!(
                after.adopt_history(tail.clone()),
                "a fresh bus adopts the stored epoch"
            );
            assert_ne!(
                after.instance(),
                epoch,
                "a restart mints a different cursor epoch"
            );
            assert_eq!(
                after.snapshot().len(),
                1,
                "stored rows remain available in the recovery snapshot"
            );
            match after.replay_in_instance(cursor, Some(&epoch)) {
                AgentReplay::Gap { snapshot, .. } => {
                    assert_eq!(snapshot.len(), 1);
                }
                AgentReplay::Events { events, .. } => {
                    panic!("old shared cursor 10 must not replay the retained agent history: {events:?}")
                }
            }
            assert!(
                matches!(after.replay(10), AgentReplay::Gap { .. }),
                "a numeric cursor without the old epoch gaps"
            );
            for sequence in 1..=10 {
                after.publish(draft("s", AgentControlState::Idle));
                assert_eq!(after.head(), 5 + sequence);
            }
            assert!(
                after.head() > cursor,
                "the new shared sequence domain passed the old cursor"
            );
            let next = after.publish(draft("s", AgentControlState::Working));
            assert!(
                next.sequence > cursor,
                "the new sequence domain advances beyond the old shared cursor: {next:?}"
            );
            assert!(matches!(
                after.replay_in_instance(cursor, Some(&epoch)),
                AgentReplay::Gap { .. }
            ));
            // The same number presented under the NEW epoch is a new-domain cursor: sequences below
            // the adopted head were never minted here, so the replay starts after the cursor and
            // every row it returns belongs to this run. (The old epoch, asserted above, gaps.)
            match after.replay_in_instance(cursor, Some(after.instance())) {
                AgentReplay::Events { events, .. } => {
                    assert!(
                        events.iter().all(|event| event.sequence > cursor),
                        "a replay never re-sends consumed rows"
                    );
                    assert!(
                        !events.is_empty(),
                        "the rows published in this epoch replay after the cursor"
                    );
                    assert!(
                        events.iter().all(|event| event.sequence <= after.head()),
                        "a replay never runs past the head"
                    );
                }
                AgentReplay::Gap { .. } => {
                    panic!("a cursor inside this epoch's retained tail must replay, not gap")
                }
            }

            let mut emptied = tail;
            emptied.retained.clear();
            let without_rows = AgentEventBus::new(8);
            assert!(
                without_rows.adopt_history(emptied),
                "the epoch and head are still durable"
            );
            assert_ne!(without_rows.instance(), epoch);
            match without_rows.replay_in_instance(cursor, Some(&epoch)) {
                AgentReplay::Gap { .. } => {}
                AgentReplay::Events { events, .. } => {
                    panic!("deleting the rows must break the replay, got {events:?}")
                }
            }
        }

        /// A cursor minted in another epoch is a gap plus a snapshot, never a silent replay.
        #[test]
        fn a_cursor_of_another_epoch_is_a_gap_and_a_snapshot_not_a_wrong_replay() {
            let bus = AgentEventBus::new(8);
            let first = bus.publish(draft("s", AgentControlState::Working));
            bus.publish(draft("s", AgentControlState::Idle));
            // A cursor from a previous daemon run: inside this run's domain, below its head.
            let stale = first.sequence.saturating_sub(1).min(bus.revision());
            match bus.replay(stale) {
                AgentReplay::Gap { .. } => {
                    panic!("a same-epoch cursor inside the tail is not a gap")
                }
                AgentReplay::Events { events, .. } => assert_eq!(events.len(), 2),
            }
            // A cursor past this run's head belongs to another daemon run: a gap with the
            // current snapshot, which is the designed recovery, not a bug.
            match bus.replay(bus.revision() + 1) {
                AgentReplay::Gap { .. } => {}
                AgentReplay::Events { events, .. } => {
                    panic!("a cross-epoch cursor must gap: {events:?}")
                }
            }

            // Two runs with different epochs: the old cursor cannot order the new run's rows.
            // The old run got as far as sequence 5, so the refused head covers 1..=5.
            let old = AgentEventBus::new(8);
            let mut minted = None;
            for revision in 1..=5 {
                let reading = old.publish(ObservationDraft {
                    screen_revision: Some(format!("old-rev-{revision}")),
                    ..draft("s", AgentControlState::Working)
                });
                minted = Some(reading);
            }
            let minted = minted.expect("the old run observed");
            let old_epoch = old.instance().to_string();
            let old_tail = history(
                &old_epoch,
                vec![DurableObservation {
                    instance: old_epoch.clone(),
                    observation: minted.clone(),
                }],
                minted.sequence,
            );
            drop(old);

            let new_run = AgentEventBus::new(8);
            // This run bound its epoch first (a reading landed before the journal was read), so
            // the stored history is refused and its rows are never spliced in.
            let own = new_run.publish(draft("s", AgentControlState::Idle));
            assert!(
                !new_run.adopt_history(old_tail),
                "a bound epoch refuses another epoch's tail"
            );
            assert_ne!(new_run.instance(), old_epoch);
            assert_eq!(
                minted.sequence, 5,
                "the refused head covers this run's early numbers"
            );
            assert_eq!(
                own.sequence, 1,
                "this run's first row shares a number with the refused epoch"
            );
            // THE FALSIFICATION OF THE HEADLINE GUARANTEE: stale cursors of another epoch whose
            // NUMBER falls inside this run's range. `replay` takes only a number, so no guard on
            // `after > head` can catch these; only the refused epoch's boundary can. Before the
            // fix `evicted_through` stayed 0 on this warm path, so both returned `Events` — the
            // stale `0` even got this run's row handed to it, which is the splice.
            for stale in [0, own.sequence, minted.sequence] {
                match new_run.replay(stale) {
                    AgentReplay::Gap { snapshot, .. } => {
                        assert_eq!(snapshot.len(), 1, "a gap still carries the snapshot");
                        assert_eq!(snapshot[0].session_id, "s");
                        assert_eq!(
                            snapshot[0], own,
                            "the snapshot is this run's newest reading"
                        );
                    }
                    AgentReplay::Events { events, .. } => panic!(
                        "a cursor at {stale} of the refused epoch must gap even though its number \
                         is in range, got this run's rows: {events:?}"
                    ),
                }
            }
            // A cursor above the boundary replays. The boundary is one past the refused head, and
            // `after < evicted_through` is the gap test, so this run's rows inside the refused
            // range are only reachable through the gap's snapshot (the designed resync), and
            // every row above it replays normally.
            let after_refusal = new_run.publish(draft("s", AgentControlState::Working));
            assert_eq!(
                after_refusal.sequence,
                minted.sequence + 1,
                "numbering continues directly above the refused head, reusing nothing"
            );
            let later = new_run.publish(draft("s", AgentControlState::Idle));
            match new_run.replay(after_refusal.sequence) {
                AgentReplay::Events { events, .. } => {
                    assert_eq!(
                        events,
                        vec![later.clone()],
                        "only rows above the boundary replay"
                    );
                }
                AgentReplay::Gap { .. } => panic!("a cursor above the refused boundary replays"),
            }
            // A cursor past every issued sequence is still the plain out-of-range gap.
            match new_run.replay(later.sequence + 1) {
                AgentReplay::Gap { snapshot, .. } => {
                    assert_eq!(snapshot.len(), 1);
                    assert_eq!(snapshot[0].session_id, "s");
                }
                AgentReplay::Events { events, .. } => {
                    panic!("a cursor past head must gap: {events:?}")
                }
            }
            // NOTE: an assertion that `replay(minted.sequence + 1)` gaps was REMOVED here, not
            // relaxed. It contradicted `start_above`'s own rule: once this run publishes at and
            // above the refused head, that number is no longer outside this run, so per the doc
            // comment "cursors above the refused head are unambiguously this run's sequences" it
            // replays. The block above proves exactly that (it gets `later` back), and the two
            // blocks above that prove the stale in-range cursors still gap. The refused-head case
            // is now covered by the loop, which is where the boundary rule actually lives.
        }

        /// The durable write the daemon's one writer performs: every logged row reaches the
        /// writer stamped with the bus epoch, in arrival order.
        #[tokio::test]
        async fn the_sink_carries_every_logged_row_under_the_bus_epoch_into_the_journal_batch() {
            let bus = AgentEventBus::new(8);
            let (queue, updates) = std::sync::mpsc::channel();
            let sink_queue = std::sync::Mutex::new(queue);
            bus.set_observation_sink(Arc::new(move |instance, observation| {
                if let Ok(queue) = sink_queue.lock() {
                    let _ = queue.send(JournalUpdate::Observed(
                        instance.to_string(),
                        observation.clone(),
                    ));
                }
            }));
            let published = [
                bus.publish(draft("s", AgentControlState::Working)),
                bus.publish(draft("s", AgentControlState::Blocked)),
            ];
            let epoch = bus.instance().to_string();
            bus.clear_stamp_sink();
            let (batch, closed) =
                next_journal_batch(&updates, Duration::from_millis(1)).expect("a batch");
            assert!(closed, "clearing the sinks closes the writer's queue");
            assert_eq!(
                batch.observations.len(),
                2,
                "every row, not only the newest"
            );
            assert_eq!(
                batch
                    .observations
                    .iter()
                    .map(|(instance, observation)| (instance.as_str(), observation.sequence))
                    .collect::<Vec<_>>(),
                vec![
                    (epoch.as_str(), published[0].sequence),
                    (epoch.as_str(), published[1].sequence)
                ]
            );
        }
    }

    mod triage {
        use super::*;

        fn change(state: TriageState) -> TriageChange {
            TriageChange {
                state,
                snooze_until_ms: None,
                expected_episode: None,
                expected_revision: None,
            }
        }

        /// A pane that finished a turn: its current episode is a completion.
        fn finished(bus: &AgentEventBus, session: &str) -> String {
            bus.publish(draft(session, AgentControlState::Working));
            bus.publish(draft(session, AgentControlState::Idle));
            bus.episode_id(session).expect("a completion episode")
        }

        #[test]
        fn done_snooze_and_undo_move_the_revision_and_undo_restores_the_replaced_mark() {
            let bus = AgentEventBus::with_clock(16, Box::new(|| 1_000));
            let episode = finished(&bus, "s");
            assert_eq!(bus.triage("s").state(), TriageState::Open);

            let snoozed = bus
                .apply_triage(
                    "s",
                    &TriageChange {
                        snooze_until_ms: Some(5_000),
                        ..change(TriageState::Snoozed)
                    },
                    1_000,
                )
                .unwrap();
            assert_eq!(
                (snoozed.state(), snoozed.revision()),
                (TriageState::Snoozed, 1)
            );
            let done = bus
                .apply_triage(
                    "s",
                    &TriageChange {
                        expected_episode: Some(episode.clone()),
                        ..change(TriageState::Done)
                    },
                    1_100,
                )
                .unwrap();
            assert_eq!(
                (done.state(), done.settled_at_ms, done.revision()),
                (TriageState::Done, Some(1_100), 2)
            );

            let undone = bus
                .apply_triage(
                    "s",
                    &TriageChange {
                        expected_revision: Some(2),
                        ..change(TriageState::Open)
                    },
                    1_200,
                )
                .unwrap();
            assert_eq!(
                undone.state(),
                TriageState::Snoozed,
                "the undo restores the snooze the done replaced"
            );
            assert_eq!(
                (undone.snooze_until_ms, undone.revision()),
                (Some(5_000), 3)
            );
        }

        #[test]
        fn a_stale_undo_or_episode_is_refused_and_changes_nothing() {
            let bus = AgentEventBus::with_clock(16, Box::new(|| 1_000));
            let episode = finished(&bus, "s");
            bus.apply_triage("s", &change(TriageState::Done), 1_000)
                .unwrap();
            let before = bus.triage("s");

            let stale = TriageChange {
                expected_revision: Some(0),
                ..change(TriageState::Open)
            };
            assert_eq!(
                bus.apply_triage("s", &stale, 1_100),
                Err(TriageRefusal::StaleRevision)
            );
            let other = TriageChange {
                expected_episode: Some(format!("{episode}-old")),
                ..change(TriageState::Done)
            };
            assert_eq!(
                bus.apply_triage("s", &other, 1_100),
                Err(TriageRefusal::StaleEpisode)
            );
            let past = TriageChange {
                snooze_until_ms: Some(999),
                ..change(TriageState::Snoozed)
            };
            assert_eq!(
                bus.apply_triage("s", &past, 1_100),
                Err(TriageRefusal::InvalidSnooze)
            );
            assert_eq!(bus.triage("s"), before);
        }

        #[test]
        fn a_new_episode_wakes_a_settled_session_and_an_old_undo_goes_stale() {
            let now = Arc::new(std::sync::atomic::AtomicI64::new(1_000));
            let clock = Arc::clone(&now);
            let bus = AgentEventBus::with_clock(
                16,
                Box::new(move || clock.load(std::sync::atomic::Ordering::SeqCst)),
            );
            finished(&bus, "s");
            let done = bus
                .apply_triage("s", &change(TriageState::Done), 1_000)
                .unwrap();

            now.store(2_000, std::sync::atomic::Ordering::SeqCst);
            let next = finished(&bus, "s");
            let woken = bus.triage("s");
            assert_eq!(
                woken.state(),
                TriageState::Open,
                "the new completion is not settled"
            );
            assert_eq!(woken.episode.as_deref(), Some(next.as_str()));
            assert_eq!(woken.settled_at_ms, None);
            let undo = TriageChange {
                expected_revision: Some(done.revision()),
                ..change(TriageState::Open)
            };
            assert_eq!(
                bus.apply_triage("s", &undo, 2_000),
                Err(TriageRefusal::StaleRevision)
            );
        }

        #[test]
        fn triage_never_reaches_the_journaled_stamps() {
            let bus = AgentEventBus::with_clock(16, Box::new(|| 1_000));
            let heard = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&heard);
            bus.set_stamp_sink(Arc::new(move |_: &str, stamps: &SessionStamps| {
                sink.lock().push(serde_json::to_value(stamps).unwrap());
            }));
            finished(&bus, "s");
            bus.apply_triage(
                "s",
                &TriageChange {
                    snooze_until_ms: Some(9_000),
                    ..change(TriageState::Snoozed)
                },
                1_000,
            )
            .unwrap();
            bus.acknowledge("s");
            let heard = heard.lock();
            assert!(!heard.is_empty());
            for stamps in heard.iter() {
                let text = stamps.to_string();
                for field in ["settledAtMs", "snoozeUntilMs", "triageRevision"] {
                    assert!(
                        !text.contains(field),
                        "{field} leaked into the journal: {text}"
                    );
                }
            }
        }

        #[test]
        fn a_seeded_mark_counts_only_for_the_episode_it_names() {
            let bus = AgentEventBus::with_clock(16, Box::new(|| 1_000));
            let episode = finished(&bus, "s");
            bus.seed_triage(
                "s",
                SessionTriage {
                    episode: Some("done:1".into()),
                    settled_at_ms: Some(5),
                    triage_revision: Some(4),
                    ..Default::default()
                },
            );
            assert_eq!(bus.triage("s").state(), TriageState::Open);
            assert_eq!(bus.triage("s").revision(), 4, "the revision keeps counting");
            let fresh = AgentEventBus::with_clock(16, Box::new(|| 1_000));
            let current = finished(&fresh, "s");
            assert_eq!(current, episode);
            fresh.seed_triage(
                "s",
                SessionTriage {
                    episode: Some(current),
                    settled_at_ms: Some(5),
                    ..Default::default()
                },
            );
            assert_eq!(fresh.triage("s").state(), TriageState::Done);
        }

        #[test]
        fn prompt_action_variants_serialize_and_round_trip() {
            let variants = vec![
                PromptAction::ToolApproval {
                    tool_name: "bash".into(),
                    summary: "Run cargo test".into(),
                },
                PromptAction::PermissionOverlay {
                    scope: "network".into(),
                },
                PromptAction::AskOverlay {
                    question: "Continue?".into(),
                    options: vec!["yes".into(), "no".into()],
                },
                PromptAction::Questions { count: 3 },
                PromptAction::PlanReview {
                    plan_title: "Refactor auth".into(),
                },
            ];
            for variant in variants {
                let wire = serde_json::to_value(&variant).expect("serialize PromptAction");
                let decoded: PromptAction =
                    serde_json::from_value(wire).expect("deserialize PromptAction");
                assert_eq!(decoded, variant);
            }
        }

        #[test]
        fn respond_prompt_action_handles_round_trip_and_rejects_settled_episode() {
            let bus = AgentEventBus::with_clock(16, Box::new(|| 1_000));
            bus.set_prompt_action(
                "s1",
                "prompt:p1",
                PromptAction::AskOverlay {
                    question: "Apply patch?".into(),
                    options: vec!["approve".into(), "deny".into()],
                },
            );
            bus.set_prompt_action(
                "s2",
                "prompt:p2",
                PromptAction::ToolApproval {
                    tool_name: "write_file".into(),
                    summary: "Write config".into(),
                },
            );

            // Invalid choice for AskOverlay is refused without clearing the prompt.
            assert_eq!(
                bus.respond_prompt_action(
                    "s1",
                    &RespondPromptAction {
                        episode_id: "prompt:p1".into(),
                        action_choice: "maybe".into(),
                    },
                ),
                Err(PromptActionError::InvalidChoice {
                    choice: "maybe".into(),
                })
            );
            assert!(bus.prompt_action("s1").is_some());

            // Valid choice succeeds and clears only s1.
            let outcome = bus
                .respond_prompt_action(
                    "s1",
                    &RespondPromptAction {
                        episode_id: "prompt:p1".into(),
                        action_choice: "approve".into(),
                    },
                )
                .expect("accept valid choice");
            assert_eq!(outcome.session_id, "s1");
            assert_eq!(outcome.episode_id, "prompt:p1");
            assert_eq!(outcome.action_choice, "approve");
            assert!(bus.prompt_action("s1").is_none());
            assert!(bus.prompt_action("s2").is_some());

            // Responding again to the settled episode returns EpisodeSettled.
            assert_eq!(
                bus.respond_prompt_action(
                    "s1",
                    &RespondPromptAction {
                        episode_id: "prompt:p1".into(),
                        action_choice: "deny".into(),
                    },
                ),
                Err(PromptActionError::EpisodeSettled)
            );

            // Responding with a stale episode id on s2 returns EpisodeSettled without mutating s2.
            assert_eq!(
                bus.respond_prompt_action(
                    "s2",
                    &RespondPromptAction {
                        episode_id: "prompt:stale".into(),
                        action_choice: "approve".into(),
                    },
                ),
                Err(PromptActionError::EpisodeSettled)
            );
            assert!(bus.prompt_action("s2").is_some());
        }
    }

    #[test]
    fn working_to_idle_done_records_turn_duration_ms_for_long_turns_gate() {
        use std::sync::atomic::Ordering;

        let (bus, clock) = clocked_bus();

        // Short turn: 15_000 ms (below the 60_000 ms LongTurns gate).
        clock.store(10_000, Ordering::SeqCst);
        bus.publish(draft("s", AgentControlState::Working));
        assert_eq!(bus.turn_duration_ms("s"), None);
        clock.store(25_000, Ordering::SeqCst);
        let mut short_done = draft("s", AgentControlState::Idle);
        short_done.outcome = Some(ferryx_daemon_client::daemon::protocol::AgentOutcome::Done);
        bus.publish(short_done);
        let short_ms = bus.turn_duration_ms("s").expect("short turn duration");
        assert_eq!(short_ms, 15_000);

        // Entering Working resets last_turn_duration_ms until the next completion.
        clock.store(30_000, Ordering::SeqCst);
        bus.publish(draft("s", AgentControlState::Working));
        assert_eq!(bus.turn_duration_ms("s"), None);

        // Staying Working across a screen repaint keeps the original working_since_ms.
        clock.store(55_000, Ordering::SeqCst);
        bus.publish(revised("s", AgentControlState::Working, "r2"));
        assert_eq!(bus.turn_duration_ms("s"), None);

        // Long turn: 65_000 ms (at or above the 60_000 ms LongTurns gate).
        clock.store(95_000, Ordering::SeqCst);
        let mut long_done = revised("s", AgentControlState::Idle, "r3");
        long_done.outcome = Some(ferryx_daemon_client::daemon::protocol::AgentOutcome::Done);
        bus.publish(long_done);
        let long_ms = bus.turn_duration_ms("s").expect("long turn duration");
        assert_eq!(long_ms, 65_000);

        // A turn that waits on a prompt halfway is measured from its start, not from the answer.
        clock.store(100_000, Ordering::SeqCst);
        bus.publish(draft("asked", AgentControlState::Working));
        clock.store(160_000, Ordering::SeqCst);
        bus.publish(draft("asked", AgentControlState::Blocked));
        clock.store(165_000, Ordering::SeqCst);
        bus.publish(draft("asked", AgentControlState::Working));
        clock.store(170_000, Ordering::SeqCst);
        let mut asked_done = draft("asked", AgentControlState::Idle);
        asked_done.outcome = Some(ferryx_daemon_client::daemon::protocol::AgentOutcome::Done);
        bus.publish(asked_done);
        assert_eq!(bus.turn_duration_ms("asked"), Some(70_000));

        // Acknowledging the completion preserves turn_duration_ms; removing the session clears it.
        let (acked, matched) = bus.acknowledge_episode_matched("s", Some("done:95000"));
        assert!(matched);
        assert!(acked.is_some());
        assert_eq!(bus.turn_duration_ms("s"), Some(65_000));
        let (stale_acked, stale_matched) = bus.acknowledge_episode_matched("s", Some("done:1"));
        assert!(!stale_matched);
        assert!(stale_acked.is_none());

        assert!(bus.remove_session("s"));
        assert_eq!(bus.turn_duration_ms("s"), None);
    }

    #[test]
    fn conversation_guard_bus_tracks_provider_session_id_and_enforces_precondition() {
        let bus = AgentEventBus::new(16);

        // Unknown identity fails closed with CONVERSATION_IDENTITY_UNKNOWN.
        assert_eq!(
            bus.check_expected_conversation_id("s1", "conv-A", None),
            Err(ConversationGuardError::IdentityUnknown {
                expected: "conv-A".into()
            })
        );

        // Fallback works when bus has not yet recorded an id.
        assert_eq!(
            bus.check_expected_conversation_id("s1", "conv-A", Some("conv-A")),
            Ok(())
        );
        assert_eq!(
            bus.check_expected_conversation_id("s1", "conv-A", Some("conv-B")),
            Err(ConversationGuardError::Mismatch {
                expected: "conv-A".into(),
                actual: "conv-B".into(),
            })
        );

        // Bus value takes precedence and tracks rotation conv-A -> conv-B.
        bus.set_provider_session_id("s1", Some("conv-A"));
        assert_eq!(bus.provider_session_id("s1").as_deref(), Some("conv-A"));
        assert_eq!(
            bus.check_expected_conversation_id("s1", "conv-A", None),
            Ok(())
        );

        bus.set_provider_session_id("s1", Some("conv-B"));
        let err = bus
            .check_expected_conversation_id("s1", "conv-A", Some("conv-A"))
            .unwrap_err();
        assert_eq!(
            err,
            ConversationGuardError::Mismatch {
                expected: "conv-A".into(),
                actual: "conv-B".into(),
            }
        );
        assert_eq!(err.code(), crate::CONVERSATION_MISMATCH_CODE);
        assert_eq!(
            err.details_json(),
            serde_json::json!({ "expected": "conv-A", "actual": "conv-B" })
        );

        // Malformed expected id fails with INVALID_REQUEST.
        assert!(matches!(
            bus.check_expected_conversation_id("s1", "  ", None),
            Err(ConversationGuardError::Invalid(_))
        ));

        // Removing the session clears its provider_session_id.
        bus.remove_session("s1");
        assert_eq!(bus.provider_session_id("s1"), None);
    }

    #[test]
    fn replay_in_instance_partition_point_exact_across_head_tail_gap_and_out_of_order() {
        let bus = AgentEventBus::new(16);
        let mut seqs = Vec::new();
        for i in 0..24 {
            let obs = bus.publish(ObservationDraft {
                session_id: format!("sess-{}", i % 8),
                state: AgentControlState::Working,
                state_source: AgentStateSource::Screen,
                tier: AgentTier::Screen,
                prompt_id: None,
                kind: None,
                screen_revision: Some(format!("rev-{i}")),
                workspace_id: None,
                outcome: None,
                interrupted: false,
                lease_expires_at_ms: None,
            });
            seqs.push(obs.sequence);
        }
        let head = *seqs.last().unwrap();
        let instance = bus.instance().to_string();

        // At head: empty Events, no Gap.
        match bus.replay_in_instance(head, Some(&instance)) {
            AgentReplay::Events {
                events,
                after_sequence,
            } => {
                assert!(events.is_empty());
                assert_eq!(after_sequence, head);
            }
            AgentReplay::Gap { .. } => panic!("at-head cursor must not be a gap"),
        }

        // 5 before head: exact last 5 observations in strictly ascending sequence order.
        match bus.replay_in_instance(head - 5, Some(&instance)) {
            AgentReplay::Events {
                events,
                after_sequence,
            } => {
                let got: Vec<u64> = events.iter().map(|e| e.sequence).collect();
                assert_eq!(got, vec![head - 4, head - 3, head - 2, head - 1, head]);
                assert_eq!(after_sequence, head);
            }
            AgentReplay::Gap { .. } => panic!("in-tail cursor must not be a gap"),
        }

        // Evicted cursor or wrong/missing instance returns Gap with sorted snapshot.
        match bus.replay_in_instance(1, Some(&instance)) {
            AgentReplay::Gap {
                snapshot,
                after_sequence,
            } => {
                assert_eq!(after_sequence, head);
                assert_eq!(snapshot.len(), 8);
                let ids: Vec<&str> = snapshot.iter().map(|s| s.session_id.as_str()).collect();
                let mut sorted = ids.clone();
                sorted.sort();
                assert_eq!(ids, sorted);
            }
            AgentReplay::Events { .. } => panic!("evicted cursor must return Gap"),
        }
        assert!(matches!(
            bus.replay_in_instance(head, None),
            AgentReplay::Gap { .. }
        ));

        // Out-of-order insertion helper keeps retained sorted for partition_point.
        let mut retained = VecDeque::new();
        for seq in [10_u64, 30, 20, 25, 5, 30] {
            let mut obs = bus.latest("sess-0").unwrap();
            obs.sequence = seq;
            push_retained_sorted(&mut retained, obs);
        }
        let ordered: Vec<u64> = retained.iter().map(|o| o.sequence).collect();
        assert_eq!(ordered, vec![5, 10, 20, 25, 30, 30]);
    }

    #[test]
    fn next_journal_batch_evicts_oldest_observations_in_order_on_overflow() {
        let bus = AgentEventBus::new(16);
        let template = bus.publish(ObservationDraft {
            session_id: "s-batch".into(),
            state: AgentControlState::Working,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some("r0".into()),
            workspace_id: None,
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let total = JOURNAL_OBSERVATIONS_PER_WRITE + 150;
        for seq in 1..=total {
            let mut obs = template.clone();
            obs.sequence = seq as u64;
            tx.send(JournalUpdate::Observed("ep-1".into(), obs))
                .unwrap();
        }
        drop(tx);
        let (batch, closed) = next_journal_batch(&rx, Duration::from_secs(1)).unwrap();
        assert!(closed);
        assert_eq!(batch.observations.len(), JOURNAL_OBSERVATIONS_PER_WRITE);
        assert_eq!(batch.observations.first().unwrap().1.sequence, 151);
        assert_eq!(batch.observations.last().unwrap().1.sequence, total as u64);
    }

    #[tokio::test]
    async fn wait_multi_deduplicates_and_resolves_many_sessions_in_all_mode() {
        let bus = Arc::new(AgentEventBus::new(256));
        let mut requested: Vec<String> = (0..64).map(|i| format!("w-{i}")).collect();
        requested.push("w-0".into());
        requested.push("w-63".into());

        let publisher = Arc::clone(&bus);
        let handle = tokio::spawn(async move {
            tokio::task::yield_now().await;
            // Interleave unrelated noise sessions with watched sessions.
            for i in 0..64 {
                publisher.publish(ObservationDraft {
                    session_id: format!("noise-{i}"),
                    state: AgentControlState::Idle,
                    state_source: AgentStateSource::Screen,
                    tier: AgentTier::Screen,
                    prompt_id: None,
                    kind: None,
                    screen_revision: None,
                    workspace_id: None,
                    outcome: None,
                    interrupted: false,
                    lease_expires_at_ms: None,
                });
                publisher.publish(ObservationDraft {
                    session_id: format!("w-{i}"),
                    state: AgentControlState::Idle,
                    state_source: AgentStateSource::Screen,
                    tier: AgentTier::Screen,
                    prompt_id: None,
                    kind: None,
                    screen_revision: None,
                    workspace_id: None,
                    outcome: None,
                    interrupted: false,
                    lease_expires_at_ms: None,
                });
            }
        });

        let outcome = wait_multi(
            &bus,
            &requested,
            WaitMode::All,
            "idle",
            Duration::from_secs(5),
        )
        .await;
        handle.await.unwrap();
        assert!(outcome.completed);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.sessions.len(), 64);
        assert!(outcome.sessions.iter().all(|s| s.matched));
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_events_replay_in_instance() {
        let bus = AgentEventBus::new(4_096);
        let mut head = 0;
        for i in 0..4_096usize {
            let obs = bus.publish(ObservationDraft {
                session_id: format!("bench-session-{}", i % 500),
                state: AgentControlState::Working,
                state_source: AgentStateSource::Screen,
                tier: AgentTier::Screen,
                prompt_id: None,
                kind: None,
                screen_revision: Some(format!("rev-{i}")),
                workspace_id: None,
                outcome: None,
                interrupted: false,
                lease_expires_at_ms: None,
            });
            head = obs.sequence;
        }
        let instance = bus.instance().to_string();
        let started = std::time::Instant::now();
        let mut returned_events = 0usize;
        for i in 0..2_000u64 {
            let cursor = head.saturating_sub(i % 4);
            if let AgentReplay::Events { events, .. } =
                bus.replay_in_instance(cursor, Some(&instance))
            {
                returned_events += events.len();
            }
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        println!(
            "10WH_BENCH events_replay_in_instance_2000_calls elapsed_ms={elapsed_ms:.3} returned_events={returned_events}"
        );
        assert_eq!(returned_events, 3_000);
    }
}
