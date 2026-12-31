//! Pure state-transition kernels for:
//! 1. `SessionLifecycleRegistry` (deterministic timestamp-based idle/hibernation decisions)
//! 2. `AgentState` producer precedence (the daemon's `AgentStateHub` calls it)
//! 3. `DeviceGrantKernel` per-device-grant admission gate

use std::collections::BTreeMap;
use std::fmt;

#[cfg(all(feature = "serde", not(kani)))]
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// 1. Session Lifecycle Kernel
// ---------------------------------------------------------------------------

/// Resource lifecycle of a logical terminal/agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub enum SessionProcessState {
    Standby,
    Running,
    Hibernated,
    Suspended,
}

impl Default for SessionProcessState {
    fn default() -> Self {
        Self::Standby
    }
}

/// Deterministic lifecycle record parameterized by an opaque monotonic timestamp (`u64` ms/ns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLifecycleRecordKernel {
    pub state: SessionProcessState,
    pub active: bool,
    pub idle_since: Option<u64>,
}

impl Default for SessionLifecycleRecordKernel {
    fn default() -> Self {
        Self {
            state: SessionProcessState::Standby,
            active: false,
            idle_since: None,
        }
    }
}

/// Pure, deterministic session lifecycle registry using caller-supplied `u64` timestamps.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionLifecycleRegistryKernel {
    records: BTreeMap<String, SessionLifecycleRecordKernel>,
}

impl SessionLifecycleRegistryKernel {
    pub fn insert_standby(&mut self, session_id: impl Into<String>) {
        self.records
            .insert(session_id.into(), SessionLifecycleRecordKernel::default());
    }

    pub fn mark_running(&mut self, session_id: impl Into<String>) {
        let record = self.records.entry(session_id.into()).or_default();
        record.state = SessionProcessState::Running;
        record.idle_since = None;
    }

    pub fn mark_hibernated(&mut self, session_id: impl Into<String>) {
        let record = self.records.entry(session_id.into()).or_default();
        record.state = SessionProcessState::Hibernated;
        record.idle_since = None;
    }

    pub fn mark_suspended(&mut self, session_id: impl Into<String>) {
        let record = self.records.entry(session_id.into()).or_default();
        record.state = SessionProcessState::Suspended;
        record.idle_since = None;
    }

    pub fn set_active(&mut self, session_id: &str, active: bool) {
        let record = self.records.entry(session_id.to_owned()).or_default();
        record.active = active;
    }

    pub fn mark_idle_at(&mut self, session_id: &str, now: u64) {
        let record = self.records.entry(session_id.to_owned()).or_default();
        if record.state == SessionProcessState::Running && record.idle_since.is_none() {
            record.idle_since = Some(now);
        }
    }

    pub fn mark_busy(&mut self, session_id: &str) {
        if let Some(record) = self.records.get_mut(session_id) {
            record.idle_since = None;
        }
    }

    pub fn state(&self, session_id: &str) -> Option<SessionProcessState> {
        self.records.get(session_id).map(|record| record.state)
    }

    pub fn remove(&mut self, session_id: &str) -> Option<SessionLifecycleRecordKernel> {
        self.records.remove(session_id)
    }

    pub fn hibernation_candidates_at(&self, now: u64, idle_timeout: u64) -> Vec<String> {
        self.records
            .iter()
            .filter_map(|(session_id, record)| {
                let idle_since = record.idle_since?;
                (record.state == SessionProcessState::Running
                    && !record.active
                    && now.saturating_sub(idle_since) >= idle_timeout)
                    .then(|| session_id.clone())
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// 2. Agent State Kernel
// ---------------------------------------------------------------------------
//
// Every decision about whose agent state a session keeps lives here. The daemon's `AgentStateHub`
// (`src-tauri/src/daemon/agent_state.rs`) calls [`resolve_agent_state`] for every publication,
// agent-report admission calls [`AgentStateWord::admit`], and the remote gateway presents states
// through [`sanitize_activity_state`]. `specs/AgentState.tla` models these rules, and
// `specs/AgentStateTrace.tla` checks traces recorded through them ([`agent_state_trace_record`]).

/// Who produced an agent-state frame.
///
/// The frame's `state` alone cannot answer "is this session still owned by an agent?": a running
/// agent reporting `idle` between turns and a daemon releasing a session whose agent process has
/// exited both look like `idle` on the wire. Consumers that choose between authoritative reports
/// and screen inference need that distinction, so it travels with the frame.
///
/// ROLLING-UPGRADE LIMITATION: this field is new, and the daemon that predates it emitted plain
/// `idle` frames for BOTH kinds of event — a self-report and a `release_foreground` /
/// `release_manual` release. A frame arriving without `origin` is therefore genuinely ambiguous,
/// not provably self-reported. It decodes to [`AgentStateOrigin::Agent`] because that is the
/// conservative choice for the consumer (it keeps extension ownership rather than handing a live
/// agent back to screen inference), NOT because the producer is known. While a predecessor daemon
/// still serves a session, its releases consequently do not re-arm screen inference on this side;
/// that session recovers when its next origin-carrying frame arrives.
///
/// WIRE RULE: older peers decode `origin` with no fallback variant, so an origin they do not know
/// fails the whole frame. [`AgentStateOrigin::Protocol`] therefore never serializes as itself
/// (`#[serde(skip)]`): it travels as the omitted wire default plus `stateSource: "protocol"`. An
/// unknown origin from a newer peer decodes to the default instead of failing the frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub enum AgentStateOrigin {
    /// The agent reported its own state through the Ferryx extension. Authoritative.
    #[default]
    Agent,
    /// The daemon observed the agent process leave this PTY; the reported state is a release.
    ProcessReleased,
    /// The daemon observed an agent process running in this PTY again. Carries no new activity.
    ProcessObserved,
    /// The daemon read this pane's provider session id from the agent process itself (its open
    /// session file or resume argv) because the agent reports nothing of its own. It names the
    /// session only; the activity is still the screen's to infer, so it never suppresses inference.
    ProcessDiscovered,
    /// The user reset this session's activity by hand.
    ManualReset,
    /// The program in the pane reported its state through OSC 7501 (program status). It claims
    /// the activity like a self-report, but never replaces a live extension report.
    #[cfg_attr(all(feature = "serde", not(kani)), serde(skip))]
    Protocol,
}

/// Wire marker for what `origin` cannot name compatibly. See [`AgentStateOrigin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub enum AgentStateWireSource {
    Protocol,
    /// The frame's provider session was read only from the agent's launch arguments. The agent may
    /// have switched conversations since, so it may fill an empty identity but never replace one.
    LaunchArgv,
}

/// How a reported turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub enum AgentOutcome {
    Done,
    Error,
}

/// What a blocked session needs from the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub enum AgentBlockedKind {
    Permission,
    Question,
    Auth,
}

impl AgentStateOrigin {
    /// A frame from the agent itself is the wire default, so it is omitted when serializing and
    /// absence decodes back to it. See the type docs for why absence is ambiguous in practice.
    pub fn is_self_reported(&self) -> bool {
        matches!(self, AgentStateOrigin::Agent)
    }

    /// Origins that serialize as the omitted `origin` field: the self-report, and a protocol
    /// report, which is marked by `stateSource` instead.
    pub fn is_wire_default(&self) -> bool {
        matches!(self, AgentStateOrigin::Agent | AgentStateOrigin::Protocol)
    }

    /// The `stateSource` marker this origin travels with.
    pub fn wire_source(&self) -> Option<AgentStateWireSource> {
        match self {
            AgentStateOrigin::Protocol => Some(AgentStateWireSource::Protocol),
            _ => None,
        }
    }

    /// Recombines a decoded `origin` with its `stateSource` marker.
    pub fn from_wire(origin: AgentStateOrigin, source: Option<AgentStateWireSource>) -> Self {
        match (origin, source) {
            (AgentStateOrigin::Agent, Some(AgentStateWireSource::Protocol)) => {
                AgentStateOrigin::Protocol
            }
            (origin, _) => origin,
        }
    }

    /// Whether the state is the program's own report (extension or OSC 7501), which outranks the
    /// screen in `derive_status`.
    pub fn is_provider_report(&self) -> bool {
        matches!(self, AgentStateOrigin::Agent | AgentStateOrigin::Protocol)
    }

    /// Whether the daemon itself ended the session's activity (a manual reset or a process
    /// release), so a turn still in flight was interrupted rather than finished.
    pub fn interrupts_turn(&self) -> bool {
        matches!(
            self,
            AgentStateOrigin::ManualReset | AgentStateOrigin::ProcessReleased
        )
    }

    /// Whether a frame of this origin settles which agent runs in the pane. The daemon's process
    /// walk (a sighting, a release that keeps the agent that just exited, a provider session read
    /// from the agent's own process) and the agent's own report are proof; an OSC 7501 `app` is
    /// whatever string the program chose and a manual reset says nothing about the program. An
    /// engine name (`engine_owned`) is the hosted agent's container, so only a fresh sighting of
    /// the engine process itself settles it.
    pub fn settles_identity(&self, engine_owned: bool) -> bool {
        if engine_owned {
            return *self == AgentStateOrigin::ProcessObserved;
        }
        match self {
            AgentStateOrigin::ProcessObserved
            | AgentStateOrigin::ProcessReleased
            | AgentStateOrigin::ProcessDiscovered
            | AgentStateOrigin::Agent => true,
            AgentStateOrigin::Protocol | AgentStateOrigin::ManualReset => false,
        }
    }

    /// Whether a frame of this origin claims the session's activity, which suppresses screen
    /// inference on the consumer: the agent's own report (for as long as it lives) and a process
    /// release (the exited agent's screen must not resurrect its activity), and a protocol report.
    /// A process sighting, a discovered provider session and a manual reset carry no activity of
    /// their own.
    pub fn claims_activity(&self) -> bool {
        match self {
            AgentStateOrigin::Agent
            | AgentStateOrigin::ProcessReleased
            | AgentStateOrigin::Protocol => true,
            AgentStateOrigin::ProcessObserved
            | AgentStateOrigin::ProcessDiscovered
            | AgentStateOrigin::ManualReset => false,
        }
    }
}

/// The state words the daemon publishes for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStateWord {
    Working,
    Blocked,
    Idle,
}

impl AgentStateWord {
    pub const fn as_str(self) -> &'static str {
        match self {
            AgentStateWord::Working => "working",
            AgentStateWord::Blocked => "blocked",
            AgentStateWord::Idle => "idle",
        }
    }

    /// The word an agent may report, in its exact spelling. Anything else is a state the UI cannot
    /// render, and the report is rejected.
    pub fn admit(word: &str) -> Option<Self> {
        match word {
            "working" => Some(AgentStateWord::Working),
            "blocked" => Some(AgentStateWord::Blocked),
            "idle" => Some(AgentStateWord::Idle),
            _ => None,
        }
    }

    /// Reads a retained or presented word, tolerating the case and whitespace a foreign producer
    /// may have left and the presentation words (`waiting` is blocked, `done` is idle).
    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "waiting" => Some(AgentStateWord::Blocked),
            "done" => Some(AgentStateWord::Idle),
            word => Self::admit(word),
        }
    }
}

/// The activity word a remote client is shown for a session, or `None` for anything outside the
/// whitelist (`working`, `waiting`, `done`). A blocked session is presented as `waiting`.
pub fn sanitize_activity_state(state: &str) -> Option<&'static str> {
    match state.trim().to_ascii_lowercase().as_str() {
        "working" => Some("working"),
        "waiting" | "blocked" => Some("waiting"),
        "done" => Some("done"),
        _ => None,
    }
}

/// A program status reported through OSC 7501 that still has records (not cleared).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramReportState {
    Working,
    Blocked,
    Done,
    Error,
    Idle,
}

/// One OSC 7501 report: its state, and what a blocked program needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramReport {
    pub state: ProgramReportState,
    pub kind: Option<AgentBlockedKind>,
}

/// The activity part of a session's agent state: what the precedence rules read and decide. The
/// identity (agent name, provider session) and the blocked detail stay with the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentActivity {
    /// The state word as published. A frame from another daemon may carry a word this build does
    /// not know; the rules read it through [`AgentStateWord::parse`].
    pub word: String,
    pub origin: AgentStateOrigin,
    pub outcome: Option<AgentOutcome>,
    pub kind: Option<AgentBlockedKind>,
}

impl AgentActivity {
    fn released(origin: AgentStateOrigin, outcome: Option<AgentOutcome>) -> Self {
        Self {
            word: AgentStateWord::Idle.as_str().to_string(),
            origin,
            outcome,
            kind: None,
        }
    }

    fn protocol(report: ProgramReport) -> Self {
        let (word, outcome) = match report.state {
            ProgramReportState::Working => (AgentStateWord::Working, None),
            ProgramReportState::Blocked => (AgentStateWord::Blocked, None),
            ProgramReportState::Done => (AgentStateWord::Idle, Some(AgentOutcome::Done)),
            ProgramReportState::Error => (AgentStateWord::Idle, Some(AgentOutcome::Error)),
            ProgramReportState::Idle => (AgentStateWord::Idle, None),
        };
        Self {
            word: word.as_str().to_string(),
            origin: AgentStateOrigin::Protocol,
            outcome,
            kind: report
                .kind
                .filter(|_| report.state == ProgramReportState::Blocked),
        }
    }

    fn word_is(&self, word: AgentStateWord) -> bool {
        AgentStateWord::parse(&self.word) == Some(word)
    }
}

/// One event that may change a session's agent state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStateInput {
    /// A frame published as the session's state: the agent's own report through ingress, or a
    /// frame a remote session's producer sent.
    Report,
    /// A frame read from a predecessor daemon's attach stream. `unchanged`: it equals the
    /// retained state.
    Legacy { is_snapshot: bool, unchanged: bool },
    /// The pane program's OSC 7501 status; `None` once its records are cleared.
    Protocol(Option<ProgramReport>),
    /// The user reset the session's activity.
    ManualReset,
    /// A remote session's target exited or disconnected for good.
    RemoteRelease,
    /// The pane's agent process left the foreground.
    ForegroundRelease,
    /// An agent process owns the PTY (again). `sighted`: the process listing named the agent.
    /// `other_agent`: it is a different program than the retained identity. `replaced`: it took
    /// over from another agent with no prompt in between; the caller released that one first.
    ForegroundObserved {
        sighted: bool,
        other_agent: bool,
        replaced: bool,
    },
    /// A provider session id discovered from the agent process. `holds_live_provider`: the
    /// retained state carries an identity discovery must leave alone.
    Discovered { holds_live_provider: bool },
}

/// What a publication does to the retained agent state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStateEffect {
    /// Nothing changes and nothing is broadcast.
    Ignore,
    /// The incoming frame becomes the state as it is. `baseline`: the first frame of a
    /// predecessor's session, a quiet baseline rather than a live edge.
    PublishIncoming { baseline: bool },
    /// The retained word, kind and detail stay; the origin becomes `origin`, and the outcome is
    /// dropped when `clear_outcome`.
    Relabel {
        origin: AgentStateOrigin,
        clear_outcome: bool,
    },
    /// The daemon replaces the activity with this one; the detail is dropped.
    Replace(AgentActivity),
}

impl AgentStateEffect {
    /// The activity retained after this effect, given the retained one and the incoming frame.
    pub fn apply(
        &self,
        previous: Option<&AgentActivity>,
        incoming: Option<&AgentActivity>,
    ) -> Option<AgentActivity> {
        match self {
            AgentStateEffect::Ignore => previous.cloned(),
            AgentStateEffect::PublishIncoming { .. } => incoming.cloned(),
            AgentStateEffect::Relabel {
                origin,
                clear_outcome,
            } => previous.map(|previous| AgentActivity {
                word: previous.word.clone(),
                origin: *origin,
                outcome: if *clear_outcome {
                    None
                } else {
                    previous.outcome
                },
                kind: previous.kind,
            }),
            AgentStateEffect::Replace(activity) => Some(activity.clone()),
        }
    }
}

/// Decides what `input` does to a session whose retained activity is `previous`.
///
/// - A report or a live predecessor frame always wins; a predecessor's replay never replaces a
///   retained state, and its first frame is a quiet baseline.
/// - An OSC 7501 report never replaces a live extension (`Agent`) report. Its clear releases only
///   a state the protocol itself installed, back to screen inference (`ProcessObserved`, idle).
/// - A manual reset or a release ends the activity: `idle`, no kind. A foreground release of a
///   turn the program said was `working` carries `Error`: a finished turn reports `idle` first.
/// - A process sighting carries no activity. It re-arms a released session, renames a pane a
///   different program took over, and never touches a live report or a manual reset of the same
///   agent.
/// - Discovery names the session only: the word, outcome and kind stay, a self-report or a manual
///   reset keeps its origin, and a discovered origin never claims the activity.
pub fn resolve_agent_state(
    previous: Option<&AgentActivity>,
    input: AgentStateInput,
) -> AgentStateEffect {
    use AgentStateOrigin as Origin;
    let idle = |origin| AgentStateEffect::Replace(AgentActivity::released(origin, None));
    match input {
        AgentStateInput::Report => AgentStateEffect::PublishIncoming { baseline: false },
        AgentStateInput::Legacy {
            is_snapshot,
            unchanged,
        } => match previous {
            None => AgentStateEffect::PublishIncoming { baseline: true },
            Some(_) if is_snapshot || unchanged => AgentStateEffect::Ignore,
            Some(_) => AgentStateEffect::PublishIncoming { baseline: false },
        },
        AgentStateInput::Protocol(report) => {
            match (previous.map(|previous| previous.origin), report) {
                (Some(Origin::Agent), _) => AgentStateEffect::Ignore,
                (_, Some(report)) => AgentStateEffect::Replace(AgentActivity::protocol(report)),
                (Some(Origin::Protocol), None) => idle(Origin::ProcessObserved),
                (_, None) => AgentStateEffect::Ignore,
            }
        }
        AgentStateInput::ManualReset => idle(Origin::ManualReset),
        // Only the release's own exact word counts as already released: a predecessor frame that
        // spells it otherwise is re-released, so the session is left in the canonical form.
        AgentStateInput::RemoteRelease => match previous {
            None => AgentStateEffect::Ignore,
            Some(previous)
                if previous.origin == Origin::ProcessReleased
                    && previous.word == AgentStateWord::Idle.as_str() =>
            {
                AgentStateEffect::Ignore
            }
            Some(_) => idle(Origin::ProcessReleased),
        },
        AgentStateInput::ForegroundRelease => {
            let died_mid_turn = previous.is_some_and(|previous| {
                previous.word_is(AgentStateWord::Working) && previous.origin.is_provider_report()
            });
            AgentStateEffect::Replace(AgentActivity::released(
                Origin::ProcessReleased,
                died_mid_turn.then_some(AgentOutcome::Error),
            ))
        }
        AgentStateInput::ForegroundObserved {
            sighted,
            other_agent,
            replaced,
        } => match previous {
            None if sighted => idle(Origin::ProcessObserved),
            None => AgentStateEffect::Ignore,
            Some(previous) => {
                let released = previous.origin == Origin::ProcessReleased;
                let reporting = previous.origin.is_provider_report();
                if other_agent && (replaced || released || !reporting) {
                    idle(Origin::ProcessObserved)
                } else if released {
                    AgentStateEffect::Relabel {
                        origin: Origin::ProcessObserved,
                        clear_outcome: true,
                    }
                } else {
                    AgentStateEffect::Ignore
                }
            }
        },
        AgentStateInput::Discovered {
            holds_live_provider,
        } => match previous {
            None => AgentStateEffect::PublishIncoming { baseline: false },
            Some(_) if holds_live_provider => AgentStateEffect::Ignore,
            Some(previous) => AgentStateEffect::Relabel {
                origin: if previous.origin.is_provider_report()
                    || previous.origin == Origin::ManualReset
                {
                    previous.origin
                } else {
                    Origin::ProcessDiscovered
                },
                clear_outcome: false,
            },
        },
    }
}

/// The input fields of one trace record: event name, then the flags and report it carries.
struct TraceInput {
    event: &'static str,
    snapshot: bool,
    unchanged: bool,
    report: Option<ProgramReport>,
    sighted: bool,
    other: bool,
    replaced: bool,
    live: bool,
}

impl TraceInput {
    fn new(event: &'static str) -> Self {
        Self {
            event,
            snapshot: false,
            unchanged: false,
            report: None,
            sighted: false,
            other: false,
            replaced: false,
            live: false,
        }
    }
}

/// One NDJSON record of `specs/AgentStateTrace.tla`: the input, the incoming frame (if any), the
/// effect [`resolve_agent_state`] chose and the activity retained after it (`None` for a session
/// with no state).
pub fn agent_state_trace_record(
    step: u64,
    input: AgentStateInput,
    incoming: Option<&AgentActivity>,
    effect: &AgentStateEffect,
    after: Option<&AgentActivity>,
) -> String {
    let fields = match input {
        AgentStateInput::Report => TraceInput::new("report"),
        AgentStateInput::Legacy {
            is_snapshot,
            unchanged,
        } => TraceInput {
            snapshot: is_snapshot,
            unchanged,
            ..TraceInput::new("legacy")
        },
        AgentStateInput::Protocol(report) => TraceInput {
            report,
            ..TraceInput::new("protocol")
        },
        AgentStateInput::ManualReset => TraceInput::new("manual_reset"),
        AgentStateInput::RemoteRelease => TraceInput::new("remote_release"),
        AgentStateInput::ForegroundRelease => TraceInput::new("foreground_release"),
        AgentStateInput::ForegroundObserved {
            sighted,
            other_agent,
            replaced,
        } => TraceInput {
            sighted,
            other: other_agent,
            replaced,
            ..TraceInput::new("observed")
        },
        AgentStateInput::Discovered {
            holds_live_provider,
        } => TraceInput {
            live: holds_live_provider,
            ..TraceInput::new("discovered")
        },
    };
    let report = match fields.report.map(|report| report.state) {
        None => "clear",
        Some(ProgramReportState::Working) => "working",
        Some(ProgramReportState::Blocked) => "blocked",
        Some(ProgramReportState::Done) => "done",
        Some(ProgramReportState::Error) => "error",
        Some(ProgramReportState::Idle) => "idle",
    };
    let effect = match effect {
        AgentStateEffect::Ignore => "ignore",
        AgentStateEffect::PublishIncoming { baseline: true } => "baseline",
        AgentStateEffect::PublishIncoming { baseline: false } => "incoming",
        AgentStateEffect::Relabel { .. } => "relabel",
        AgentStateEffect::Replace(_) => "replace",
    };
    format!(
        "{{\"step\":{step},\"event\":\"{}\",\"snapshot\":{},\"unchanged\":{},\"report\":\"{report}\",\"rkind\":\"{}\",\"sighted\":{},\"other\":{},\"replaced\":{},\"live\":{},{},\"effect\":\"{effect}\",\"present\":{},{}}}",
        fields.event,
        fields.snapshot,
        fields.unchanged,
        kind_trace_name(fields.report.and_then(|report| report.kind)),
        fields.sighted,
        fields.other,
        fields.replaced,
        fields.live,
        activity_trace_fields("f_", incoming),
        after.is_some(),
        activity_trace_fields("", after),
    )
}

/// One NDJSON `sanitize` record of `specs/AgentStateTrace.tla`: a raw activity word and the word
/// [`sanitize_activity_state`] presents for it (`none` when it is dropped).
pub fn agent_state_sanitize_record(step: u64, raw: &str) -> String {
    format!(
        "{{\"step\":{step},\"event\":\"sanitize\",\"raw\":{},\"presented\":\"{}\"}}",
        json_string(raw),
        sanitize_activity_state(raw).unwrap_or("none"),
    )
}

fn activity_trace_fields(prefix: &str, activity: Option<&AgentActivity>) -> String {
    let (origin, word, outcome, kind) = match activity {
        Some(activity) => (
            match activity.origin {
                AgentStateOrigin::Agent => "Agent",
                AgentStateOrigin::ProcessReleased => "ProcessReleased",
                AgentStateOrigin::ProcessObserved => "ProcessObserved",
                AgentStateOrigin::ProcessDiscovered => "ProcessDiscovered",
                AgentStateOrigin::ManualReset => "ManualReset",
                AgentStateOrigin::Protocol => "Protocol",
            },
            activity.word.as_str(),
            match activity.outcome {
                None => "none",
                Some(AgentOutcome::Done) => "done",
                Some(AgentOutcome::Error) => "error",
            },
            kind_trace_name(activity.kind),
        ),
        None => ("None", "idle", "none", "none"),
    };
    format!(
        "\"{prefix}origin\":\"{origin}\",\"{prefix}word\":{},\"{prefix}outcome\":\"{outcome}\",\"{prefix}kind\":\"{kind}\"",
        json_string(word),
    )
}

fn kind_trace_name(kind: Option<AgentBlockedKind>) -> &'static str {
    match kind {
        None => "none",
        Some(AgentBlockedKind::Permission) => "permission",
        Some(AgentBlockedKind::Question) => "question",
        Some(AgentBlockedKind::Auth) => "auth",
    }
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ch if u32::from(ch) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(ch))),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// 3. DeviceGrantKernel Per-Device-Grant Kernel
// ---------------------------------------------------------------------------

/// Refusal of the per-device-grant admission gate, mirroring
/// `ferryx-remote-gateway/src/remote/device_grants.rs::GrantRefusal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantRefusal {
    /// No grant exists for the device at all.
    NoGrant,
    /// The selection's workspace lies outside the granted workspaces.
    WorkspaceNotGranted,
    /// The selection's session lies outside the granted sessions.
    SessionNotGranted,
}

impl fmt::Display for GrantRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for GrantRefusal {}

impl GrantRefusal {
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoGrant => "NO_DEVICE_GRANT",
            Self::WorkspaceNotGranted => "GRANT_WORKSPACE_MISMATCH",
            Self::SessionNotGranted => "GRANT_SESSION_MISMATCH",
        }
    }
}

/// Pure per-device-grant state machine mirroring `DeviceGrantStore::admit`
/// (friction-overhaul-20261230 todo 13, successor of the single
/// `RemoteDesktopLock` mirror lock).
///
/// A device holds at most one grant: a set of workspaces, and optionally a set
/// of sessions (`None` sessions = every session in a granted workspace). An
/// attach binds the device to a selection inside its grant; input is admitted
/// only on a live attach whose selection still lies inside the device's
/// current grant. One device's grant/selection never leaks to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceGrantKernel {
    /// Granted workspaces. Empty = the device holds no grant.
    pub granted_workspaces: Vec<String>,
    /// `None` means every session in a granted workspace is granted; `Some`
    /// pins the device to a session subset. Matches `DeviceGrant.allowed_sessions`.
    pub granted_sessions: Option<Vec<String>>,
    /// Grant revision: bumped on every `grant`/`revoke` so a holder can fence a
    /// stale view of the grant (same epoch-fencing pattern as the retired lock).
    pub epoch: u64,
    /// The attached selection (workspace, session) once admitted.
    attached: Option<(String, Option<String>)>,
}

impl Default for DeviceGrantKernel {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceGrantKernel {
    pub const fn new() -> Self {
        Self {
            granted_workspaces: Vec::new(),
            granted_sessions: None,
            epoch: 0,
            attached: None,
        }
    }

    /// Whether the device currently holds any grant.
    pub fn has_grant(&self) -> bool {
        !self.granted_workspaces.is_empty()
    }

    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    pub const fn is_attached(&self) -> bool {
        self.attached.is_some()
    }

    pub const fn attached(&self) -> Option<&(String, Option<String>)> {
        self.attached.as_ref()
    }

    /// Whether the grant admits `session` inside `workspace`
    /// (`DeviceGrant::admits`).
    pub fn admits(&self, workspace: &str, session: Option<&str>) -> bool {
        if !self.granted_workspaces.iter().any(|w| w == workspace) {
            return false;
        }
        match (&self.granted_sessions, session) {
            (Some(sessions), Some(session)) => sessions.iter().any(|s| s == session),
            (None, _) => true,
            (Some(_), None) => true,
        }
    }

    /// Issue or replace the grant. Epoch only moves up.
    pub fn grant(&mut self, workspaces: Vec<String>, sessions: Option<Vec<String>>) {
        self.granted_workspaces = workspaces;
        self.granted_sessions = sessions;
        self.epoch = self.epoch.saturating_add(1);
    }

    /// Revoke deletes the grant.
    pub fn revoke(&mut self) {
        self.granted_workspaces = Vec::new();
        self.granted_sessions = None;
        self.epoch = self.epoch.saturating_add(1);
    }

    /// Admission gate for an attach: refused when the selection is not a
    /// subset of the device's grant. On success the selection is bound
    /// atomically, so the admitted attach can never point outside the grant.
    pub fn attach(&mut self, workspace: &str, session: Option<&str>) -> Result<(), GrantRefusal> {
        if !self.has_grant() {
            return Err(GrantRefusal::NoGrant);
        }
        if !self.granted_workspaces.iter().any(|w| w == workspace) {
            return Err(GrantRefusal::WorkspaceNotGranted);
        }
        if let (Some(sessions), Some(session)) = (&self.granted_sessions, session) {
            if !sessions.iter().any(|s| s == session) {
                return Err(GrantRefusal::SessionNotGranted);
            }
        }
        self.attached = Some((workspace.to_string(), session.map(str::to_string)));
        Ok(())
    }

    /// The device views nothing: its attach is dropped.
    pub fn detach(&mut self) {
        self.attached = None;
    }

    /// Move the desktop selection. The selection can only ever move inside the
    /// grant: moving outside is refused and the admitted selection never escapes.
    pub fn select(&mut self, workspace: &str, session: Option<&str>) -> Result<(), GrantRefusal> {
        if !self.is_attached() {
            return Err(GrantRefusal::NoGrant);
        }
        if !self.granted_workspaces.iter().any(|w| w == workspace) {
            return Err(GrantRefusal::WorkspaceNotGranted);
        }
        if let (Some(sessions), Some(session)) = (&self.granted_sessions, session) {
            if !sessions.iter().any(|s| s == session) {
                return Err(GrantRefusal::SessionNotGranted);
            }
        }
        self.attached = Some((workspace.to_string(), session.map(str::to_string)));
        Ok(())
    }

    /// Admission gate for input: admitted only on a live attach whose selection
    /// still lies inside the device's current grant. Input after the grant
    /// under the attach is revoked or narrowed is refused. A device holding no
    /// grant at all is refused with `NoGrant` (matching
    /// `DeviceGrantStore::admit`, which refuses `NoGrant` before inspecting the
    /// selection); a revoked grant takes that branch even while a stale attach
    /// is still bound, and a narrowed grant keeps fencing on the bound
    /// selection (`SessionNotGranted` below).
    pub fn input(&self) -> Result<(), GrantRefusal> {
        if !self.has_grant() {
            return Err(GrantRefusal::NoGrant);
        }
        let Some((workspace, session)) = &self.attached else {
            return Err(GrantRefusal::NoGrant);
        };
        if !self.granted_workspaces.iter().any(|w| w == workspace) {
            return Err(GrantRefusal::WorkspaceNotGranted);
        }
        if let (Some(sessions), Some(session)) = (&self.granted_sessions, session) {
            if !sessions.iter().any(|s| s == session) {
                return Err(GrantRefusal::SessionNotGranted);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_kernel_hibernation_rules() {
        let mut reg = SessionLifecycleRegistryKernel::default();
        reg.insert_standby("bg");
        reg.mark_running("bg");
        reg.mark_idle_at("bg", 100);

        reg.mark_running("active");
        reg.mark_idle_at("active", 100);
        reg.set_active("active", true);

        reg.mark_running("busy");
        reg.mark_idle_at("busy", 100);
        reg.mark_busy("busy");

        assert!(reg.hibernation_candidates_at(199, 100).is_empty());
        assert_eq!(reg.hibernation_candidates_at(200, 100), vec!["bg"]);
    }

    fn activity(word: &str, origin: AgentStateOrigin) -> AgentActivity {
        AgentActivity {
            word: word.to_string(),
            origin,
            outcome: None,
            kind: None,
        }
    }

    #[test]
    fn agent_state_precedence() {
        let agent = activity("working", AgentStateOrigin::Agent);
        let same_agent = AgentStateInput::ForegroundObserved {
            sighted: true,
            other_agent: false,
            replaced: false,
        };
        let working = Some(ProgramReport {
            state: ProgramReportState::Working,
            kind: None,
        });
        assert_eq!(
            resolve_agent_state(Some(&agent), AgentStateInput::Protocol(working)),
            AgentStateEffect::Ignore
        );
        assert_eq!(
            resolve_agent_state(Some(&agent), same_agent),
            AgentStateEffect::Ignore
        );
        let released = resolve_agent_state(Some(&agent), AgentStateInput::ForegroundRelease)
            .apply(Some(&agent), None)
            .expect("a release leaves a state");
        assert_eq!(released.origin, AgentStateOrigin::ProcessReleased);
        assert_eq!(released.word, "idle");
        assert_eq!(released.outcome, Some(AgentOutcome::Error));
        let rearmed = resolve_agent_state(Some(&released), same_agent)
            .apply(Some(&released), None)
            .expect("a sighting re-arms a release");
        assert_eq!(rearmed.origin, AgentStateOrigin::ProcessObserved);
        assert_eq!(rearmed.outcome, None);
        assert_eq!(
            resolve_agent_state(Some(&released), AgentStateInput::RemoteRelease),
            AgentStateEffect::Ignore
        );
        assert_eq!(
            resolve_agent_state(
                None,
                AgentStateInput::Legacy {
                    is_snapshot: true,
                    unchanged: false
                }
            ),
            AgentStateEffect::PublishIncoming { baseline: true }
        );
        assert_eq!(
            resolve_agent_state(
                Some(&agent),
                AgentStateInput::Legacy {
                    is_snapshot: true,
                    unchanged: false
                }
            ),
            AgentStateEffect::Ignore
        );
    }

    #[test]
    fn only_the_exact_released_word_skips_a_remote_release() {
        let exact = activity("idle", AgentStateOrigin::ProcessReleased);
        assert_eq!(
            resolve_agent_state(Some(&exact), AgentStateInput::RemoteRelease),
            AgentStateEffect::Ignore
        );
        let foreign = activity("IDLE", AgentStateOrigin::ProcessReleased);
        assert_eq!(
            resolve_agent_state(Some(&foreign), AgentStateInput::RemoteRelease)
                .apply(Some(&foreign), None),
            Some(exact)
        );
    }

    #[test]
    fn origins_that_interrupt_and_settle_identity() {
        let interrupting: Vec<_> = ALL_ORIGINS
            .into_iter()
            .filter(AgentStateOrigin::interrupts_turn)
            .collect();
        assert_eq!(
            interrupting,
            [
                AgentStateOrigin::ProcessReleased,
                AgentStateOrigin::ManualReset
            ]
        );
        for origin in ALL_ORIGINS {
            assert_eq!(
                origin.settles_identity(true),
                origin == AgentStateOrigin::ProcessObserved
            );
            assert_eq!(
                origin.settles_identity(false),
                !matches!(
                    origin,
                    AgentStateOrigin::Protocol | AgentStateOrigin::ManualReset
                )
            );
        }
    }

    const ALL_ORIGINS: [AgentStateOrigin; 6] = [
        AgentStateOrigin::Agent,
        AgentStateOrigin::ProcessReleased,
        AgentStateOrigin::ProcessObserved,
        AgentStateOrigin::ProcessDiscovered,
        AgentStateOrigin::ManualReset,
        AgentStateOrigin::Protocol,
    ];

    #[test]
    fn discovery_names_the_session_and_keeps_a_manual_reset() {
        let discovered = AgentStateInput::Discovered {
            holds_live_provider: false,
        };
        for origin in [
            AgentStateOrigin::Agent,
            AgentStateOrigin::Protocol,
            AgentStateOrigin::ManualReset,
        ] {
            let retained = activity("idle", origin);
            assert_eq!(
                resolve_agent_state(Some(&retained), discovered).apply(Some(&retained), None),
                Some(retained)
            );
        }
        let released = activity("idle", AgentStateOrigin::ProcessReleased);
        let after = resolve_agent_state(Some(&released), discovered)
            .apply(Some(&released), None)
            .expect("discovery relabels a release");
        assert_eq!(after.origin, AgentStateOrigin::ProcessDiscovered);
        assert!(!after.origin.claims_activity());
    }

    #[test]
    fn activity_words_are_whitelisted() {
        assert_eq!(
            AgentStateWord::admit("working"),
            Some(AgentStateWord::Working)
        );
        assert_eq!(AgentStateWord::admit("Working"), None);
        assert_eq!(
            AgentStateWord::parse(" Working "),
            Some(AgentStateWord::Working)
        );
        assert_eq!(
            AgentStateWord::parse("waiting"),
            Some(AgentStateWord::Blocked)
        );
        assert_eq!(AgentStateWord::parse(" Done"), Some(AgentStateWord::Idle));
        assert_eq!(sanitize_activity_state(" Blocked "), Some("waiting"));
        assert_eq!(sanitize_activity_state("idle"), None);
    }

    #[test]
    fn device_grant_kernel_admission_gates() {
        let mut k = DeviceGrantKernel::new();
        // NoUngrantedAttach: an attach without a grant is never admitted.
        assert_eq!(k.attach("w1", None), Err(GrantRefusal::NoGrant));
        k.grant(vec!["w1".into()], Some(vec!["s1".into()]));
        assert_eq!(k.epoch(), 1);
        // Subset: admitted.
        assert_eq!(k.attach("w1", Some("s1")), Ok(()));
        assert_eq!(k.input(), Ok(()));
        // selection not a subset of the grant: refused.
        assert_eq!(k.attach("w2", None), Err(GrantRefusal::WorkspaceNotGranted));
        assert_eq!(
            k.select("w1", Some("s2")),
            Err(GrantRefusal::SessionNotGranted)
        );
        // Selection stays inside the grant (device isolation: it never escapes).
        assert_eq!(k.input(), Ok(()));
        // NoInputAfterRevoke: input after the grant is revoked is never admitted.
        k.revoke();
        assert_eq!(k.input(), Err(GrantRefusal::NoGrant));
        // Narrowing the grant also fences input on the stale selection.
        k.grant(vec!["w1".into()], Some(vec!["s9".into()]));
        assert_eq!(k.input(), Err(GrantRefusal::SessionNotGranted));
        // Re-attach inside the narrowed grant admits input again.
        assert_eq!(k.attach("w1", Some("s9")), Ok(()));
        assert_eq!(k.input(), Ok(()));
    }
}
