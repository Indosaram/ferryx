//! Durable state of the unified supervisor (migration 0020): the owner's one identity, the
//! projects and channels it answers for, admitted requests, typed execution bindings, wait
//! dependencies, dispatch receipts and pending wakes.
//!
//! Only storage lives here. Admission policy, dispatch and wake handling build on these
//! functions. Every multi-statement write runs in one `BEGIN IMMEDIATE` transaction
//! ([`WriteTx`]) that never spans a model or network call: callers commit first, then act.
//!
//! `lanes.status` is the one lifecycle authority (migration 0067): a goal's [`RunState`] keeps
//! only the scheduling sub-states and its terminal states (`completed`, `cancelled`) are derived
//! from the lane, so a goal can never outrun its lane. A terminal transition settles the lane
//! first, in the same transaction ([`transition_goal_in`]). A lane without a `supervisor_goals`
//! row stays historical until an explicit adoption. Requirements stay in
//! `lane_goal_requirements`; a supervisor goal references its `lane_goal` rather than copying
//! them. `supervisor_goals.revision` is the
//! authoritative revision of this path: every goal mutation names the revision it was decided
//! against (run-state moves also name the state), and a stale one is refused with
//! `REVISION_CONFLICT`. Owner corrections and owner holds (pause, await-owner, cancel) bump the
//! revision and supersede unsent intents of older revisions, so nothing decided before them
//! can dispatch.
//!
//! Delivery rests on one invariant: per goal and execution generation at most one dispatch is
//! *in flight* — `claimed`, `accepted`, `started`, or `uncertain` and not yet resolved by the
//! owner. A claim, a move into `ready` (which would allow a claim) and a released claim's
//! `dispatching -> ready` reset are refused or skipped while another dispatch is in flight
//! (`DISPATCH_IN_FLIGHT`); a partial unique index enforces the same invariant in the schema.
//! Only the owner releases an uncertain dispatch ([`resolve_uncertain_delivery`], or the
//! owner's `resolve_delivery` request in [`request`]); its row and evidence stay, and it is
//! never transmitted again: a resend is a new dispatch with its own request id. A claim given
//! back before transmission is `released`: never sent, never in flight.
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use uuid::Uuid;

use crate::error::HubError;
use crate::goals::contract::{self, RequirementSpec};
use crate::goals::types::{GoalError, GoalMode, ProposalState};
use crate::storage::{now_rfc3339, WriteTx};
pub use runtime::SupervisorRuntime;
pub use store::*;

mod store;

/// Native mhc memory name of the supervisor. It is never a machine or chat-thread id.
pub const MEMORY_NAME: &str = "ferryx-supervisor";

/// Native mhc memory name for `bot`: [`MEMORY_NAME`] for `default`, `ferryx-supervisor-<id>`
/// otherwise (plan `per-supervisor-lease` D8). The default identity is never renamed.
pub fn memory_name_for(bot: &crate::supervisor_home::SupervisorId) -> String {
    if bot.is_default() {
        MEMORY_NAME.to_owned()
    } else {
        format!("{MEMORY_NAME}-{}", bot.as_str())
    }
}

/// Continuation-turn budget of a newly admitted goal until the owner changes it.
pub const DEFAULT_TURN_LIMIT: u32 = 20;

/// Lane-key prefix of a lane created by admission.
pub use ferryx_hub_proto::agent_control::DISPATCH_REQUEST_PREFIX as LANE_KEY_PREFIX;

/// Source message id prefix of an explicit legacy-lane adoption: `adopt:<legacy lane key>`.
/// Reserved for adoption ([`AdmitTerms::adopts_lane`]), so the admitted request row also marks
/// the legacy lane as owned by the supervisor ([`supervisor_owns_lane`]).
pub const ADOPT_MESSAGE_PREFIX: &str = "adopt:";

/// Source message id prefix of an explicit adoption of one old channel session (a Slack or
/// Discord conversation of the legacy intake): `adopt-session:<session key>`. Like a lane, a
/// session is adopted once, whichever adapter asks (migration 0025 enforces it in the schema).
pub const ADOPT_SESSION_PREFIX: &str = "adopt-session:";

pub use ferryx_hub_proto::supervisor::{ExecutionKind, SESSION_ALREADY_BOUND, SETUP_CONFLICT};

/// Longest source message id, event id, run id or event key.
const MAX_ID_CHARS: usize = 512;

/// Longest request body or worker instruction.
const MAX_BODY_CHARS: usize = 64_000;

/// Typed failure of supervisor storage. [`SupervisorError::code`] is the stable wire code.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    #[error("goal {goal_id} revision changed (expected {expected}, found {actual})")]
    RevisionConflict {
        goal_id: String,
        expected: i64,
        actual: i64,
    },
    #[error("goal {goal_id} is {actual}, not {expected}")]
    StateConflict {
        goal_id: String,
        expected: RunState,
        actual: RunState,
    },
    #[error("goal {goal_id} has no live run on its current execution generation")]
    NoLiveRun { goal_id: String },
    #[error("goal {goal_id} has dispatch {request_id} in flight; it takes no new dispatch")]
    DispatchInFlight { goal_id: String, request_id: String },
    #[error("dispatch {request_id} was released before transmission: {why}")]
    ClaimReleased { request_id: String, why: String },
    #[error(
        "{source_adapter} message {source_message_id} was already admitted as goal {goal_id} with a different body"
    )]
    RequestBodyChanged {
        source_adapter: ChannelProvider,
        source_message_id: String,
        goal_id: String,
        revision: i64,
    },
    #[error("goal {goal_id} cannot move from {from} to {to}")]
    IllegalTransition {
        goal_id: String,
        from: RunState,
        to: RunState,
    },
    #[error("goal {goal_id} is {state}")]
    GoalClosed { goal_id: String, state: RunState },
    #[error("execution generation changed (expected {expected}, found {actual})")]
    StaleGeneration { expected: i64, actual: i64 },
    /// An automatic retry of a configuration launch failure that is not allowed now: the goal
    /// is no longer held for that cause, its retries are spent, or the last one is too recent.
    /// Nothing was written.
    #[error("goal {goal_id} is not due for an automatic retry: {why}")]
    RetryNotDue { goal_id: String, why: String },
    #[error("goal {goal_id} already has an unsent dispatch")]
    DispatchPending { goal_id: String },
    #[error("dispatch {request_id} cannot be claimed: {why}")]
    NotClaimable { request_id: String, why: String },
    #[error("dispatch {request_id} cannot move from {from} to {to}")]
    ReceiptOutOfOrder {
        request_id: String,
        from: DispatchState,
        to: DispatchState,
    },
    #[error("dispatch {request_id} belongs to run {expected:?}, not {actual}")]
    RunMismatch {
        request_id: String,
        expected: Option<String>,
        actual: String,
    },
    #[error("dispatch {request_id} receipt names session {actual}, the binding has {expected:?}")]
    SessionMismatch {
        request_id: String,
        expected: Option<String>,
        actual: String,
    },
    #[error("{kind} {id} not found")]
    NotFound { kind: &'static str, id: String },
    #[error("{0} belongs to a different owner")]
    CrossOwner(String),
    #[error("goal {0} cannot wait on itself")]
    SelfWait(String),
    #[error("goal {goal} waiting on {child} would close a dependency cycle")]
    WaitCycle { goal: String, child: String },
    #[error("invalid supervisor request: {0}")]
    Invalid(String),
    #[error("unknown {kind}: {value}")]
    Unknown { kind: &'static str, value: String },
    /// A legacy lane API (goal set, mode, approve, discard, `lane.drive`) aimed at a lane the
    /// supervisor owns.
    #[error(
        "SUPERVISOR_OWNED: lane {lane_key} belongs to a supervisor goal; change it through the supervisor"
    )]
    SupervisorOwned { lane_key: String },
    /// An adoption whose legacy lane the legacy path still drives at commit: a worker attached
    /// to a lane that has not ended, a legacy goal turn pending or in flight, or a lane close
    /// removing its worktree.
    #[error("legacy lane {lane_key} cannot be adopted now: {why}")]
    LegacyLaneLive { lane_key: String, why: String },
    /// An adoption whose legacy goal became stricter (off, or supervised under a `full`
    /// adoption) or changed its adopted terms after the adoption read it. Adopting again takes
    /// the current terms.
    #[error("legacy lane {lane_key} changed while its adoption was prepared: {why}")]
    LegacyTermsChanged { lane_key: String, why: String },
    /// Set-up would change what the installation already holds: give it a second owner,
    /// rename a project or move a project's host mapping. Nothing was written.
    #[error("SETUP_CONFLICT: {0}")]
    SetupConflict(String),
    /// The owner chose a pane for a new goal that another open goal is already bound to on
    /// that host. Nothing was written (409-class).
    #[error("SESSION_ALREADY_BOUND: session {session_id} on host {host_id} is bound to open goal {goal_id}")]
    SessionAlreadyBound {
        host_id: String,
        session_id: String,
        goal_id: String,
    },
    /// An admission that finishes the owner's answer to a question that his message no longer
    /// answers: its turn was stopped, which opened the question again. Nothing was written.
    #[error("question {question_id} is no longer answered by this message; its turn ended")]
    AnswerReopened { question_id: String },
    /// This machine does not hold the supervisor lease now: the goal write is held, nothing
    /// was written.
    #[error("SUPERVISOR_STANDBY: goal {goal_id} is held; this machine does not hold the supervisor lease")]
    Standby { goal_id: String },
    #[error(transparent)]
    Goal(#[from] GoalError),
    #[error("supervisor storage failed: {0}")]
    Storage(String),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
}

impl SupervisorError {
    /// Stable code shown to adapters; `REVISION_CONFLICT` maps to HTTP 409.
    pub fn code(&self) -> &'static str {
        match self {
            SupervisorError::RevisionConflict { .. } => "REVISION_CONFLICT",
            SupervisorError::StateConflict { .. } => "REVISION_CONFLICT",
            SupervisorError::NoLiveRun { .. } => "NO_LIVE_RUN",
            SupervisorError::DispatchInFlight { .. } => "DISPATCH_IN_FLIGHT",
            SupervisorError::ClaimReleased { .. } => "SUPERSEDED",
            SupervisorError::RequestBodyChanged { .. } => "REQUEST_CONFLICT",
            SupervisorError::IllegalTransition { .. } => "ILLEGAL_TRANSITION",
            SupervisorError::GoalClosed { .. } => "GOAL_CLOSED",
            SupervisorError::StaleGeneration { .. } => "STALE_GENERATION",
            SupervisorError::DispatchPending { .. } => "DISPATCH_PENDING",
            SupervisorError::RetryNotDue { .. } => "RETRY_NOT_DUE",
            SupervisorError::NotClaimable { .. } => "NOT_CLAIMABLE",
            SupervisorError::ReceiptOutOfOrder { .. } => "RECEIPT_OUT_OF_ORDER",
            SupervisorError::RunMismatch { .. } => "RUN_MISMATCH",
            SupervisorError::SessionMismatch { .. } => "SESSION_MISMATCH",
            SupervisorError::NotFound { .. } => "NOT_FOUND",
            SupervisorError::CrossOwner(_) => "CROSS_OWNER",
            SupervisorError::SelfWait(_) | SupervisorError::WaitCycle { .. } => "WAIT_CYCLE",
            SupervisorError::SupervisorOwned { .. } => SUPERVISOR_OWNED,
            SupervisorError::LegacyLaneLive { .. } => admission::LEGACY_LANE_LIVE,
            SupervisorError::LegacyTermsChanged { .. } => admission::LEGACY_TERMS_CHANGED,
            SupervisorError::SetupConflict(_) => SETUP_CONFLICT,
            SupervisorError::SessionAlreadyBound { .. } => SESSION_ALREADY_BOUND,
            SupervisorError::AnswerReopened { .. } => "SUPERVISOR_WORK_STALE",
            SupervisorError::Standby { .. } => crate::holder::SUPERVISOR_STANDBY,
            SupervisorError::Invalid(_)
            | SupervisorError::Unknown { .. }
            | SupervisorError::Goal(_) => "INVALID_REQUEST",
            SupervisorError::Sql(_) | SupervisorError::Storage(_) => "STORAGE",
        }
    }
}

impl From<ferryx_hub_proto::ProtoError> for SupervisorError {
    fn from(error: ferryx_hub_proto::ProtoError) -> Self {
        match error {
            ferryx_hub_proto::ProtoError::Unknown { kind, value } => {
                SupervisorError::Unknown { kind, value }
            }
            ferryx_hub_proto::ProtoError::Message(msg) => SupervisorError::Invalid(msg),
        }
    }
}

impl From<SupervisorError> for HubError {
    fn from(error: SupervisorError) -> Self {
        match error {
            SupervisorError::Sql(error) => HubError::Sql(error),
            SupervisorError::Storage(error) => HubError::message(error),
            other => HubError::message(format!("{}: {other}", other.code())),
        }
    }
}

/// A snake_case enum with `ALL`, `as_str`, `Display` and a `FromStr` that refuses any other
/// string with [`SupervisorError::Unknown`]. Serde uses the same strings.
macro_rules! supervisor_enum {
    ($(#[$meta:meta])* $name:ident, $kind:literal, { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &[$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = SupervisorError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                match text {
                    $($text => Ok($name::$variant),)+
                    other => Err(SupervisorError::Unknown { kind: $kind, value: other.to_owned() }),
                }
            }
        }
    };
}

supervisor_enum!(
    /// Persisted run state of a supervisor goal, separate from the lane lifecycle.
    RunState, "run state", {
        Ready => "ready",
        Dispatching => "dispatching",
        Running => "running",
        WaitingChildren => "waiting_children",
        WaitingEvent => "waiting_event",
        AwaitingOwner => "awaiting_owner",
        Verifying => "verifying",
        Completed => "completed",
        Paused => "paused",
        Degraded => "degraded",
        DeliveryUncertain => "delivery_uncertain",
        Cancelled => "cancelled",
    }
);

impl RunState {
    /// `completed` and `cancelled` never move again.
    pub fn is_terminal(self) -> bool {
        matches!(self, RunState::Completed | RunState::Cancelled)
    }

    /// Owner holds. Entering one bumps the goal revision and supersedes older unsent intents.
    pub fn is_owner_hold(self) -> bool {
        matches!(
            self,
            RunState::Paused | RunState::AwaitingOwner | RunState::Cancelled
        )
    }

    /// The transition table. `submit -> ready -> dispatching -> running`; only verification
    /// reaches `completed`; owner holds (`awaiting_owner`, `paused`), `degraded` and `cancelled`
    /// are reachable from every live state. Staying in the same state is not a transition.
    ///
    /// `running` is listed from `paused`, `degraded`, `delivery_uncertain` and `ready` because
    /// a pause never stops a worker and a restart or a late receipt may find one still running;
    /// [`transition_goal`] additionally requires a live run (a started, unsettled dispatch on
    /// the binding's current generation, run and session) for every move into `running`, and
    /// refuses every move into `ready` while any dispatch is in flight. Without a live run,
    /// resuming a paused goal goes to `ready`; with one, it resumes to `running`.
    ///
    /// A resume may also restore what the pause interrupted (see
    /// [`request`](self::request)): `paused` reaches `verifying` (the run settled during the
    /// pause, or its dependencies resolved), `waiting_children`/`waiting_event` (waits are
    /// still pending) and `delivery_uncertain` (an unresolved uncertain delivery remains). An
    /// owner approval releases `awaiting_owner` the same way (a hold placed at verify time goes
    /// back to `verifying`), so those moves are listed from `awaiting_owner` too. The owner's
    /// `delivered` answer to an uncertain delivery records its run settled, so
    /// `delivery_uncertain` reaches `verifying` (or waiting, with dependencies pending).
    pub fn can_transition_to(self, to: RunState) -> bool {
        use RunState::*;
        if self.is_terminal() || self == to {
            return false;
        }
        match to {
            Ready => matches!(
                self,
                Paused
                    | Degraded
                    | Verifying
                    | AwaitingOwner
                    | WaitingChildren
                    | WaitingEvent
                    | DeliveryUncertain
            ),
            Dispatching => self == Ready,
            Running => matches!(
                self,
                Dispatching | Paused | Degraded | DeliveryUncertain | Ready | AwaitingOwner
            ),
            WaitingChildren | WaitingEvent => {
                matches!(
                    self,
                    Running
                        | Verifying
                        | WaitingChildren
                        | WaitingEvent
                        | Paused
                        | AwaitingOwner
                        | DeliveryUncertain
                )
            }
            Verifying => matches!(
                self,
                Running
                    | WaitingChildren
                    | WaitingEvent
                    | Paused
                    | AwaitingOwner
                    | DeliveryUncertain
            ),
            Completed => self == Verifying,
            DeliveryUncertain => matches!(self, Dispatching | Running | Paused | AwaitingOwner),
            AwaitingOwner | Paused | Degraded | Cancelled => true,
        }
    }
}

/// Channel provider of a binding, and the source adapter of an admitted request: the stored id
/// of a messenger in the adapter table ([`crate::chat::adapter`]), or one of the internal
/// sources below. Serde uses the same string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(into = "&'static str")]
pub struct ChannelProvider(&'static str);

impl ChannelProvider {
    pub const DESKTOP: Self = Self("desktop");
    pub const PHONE: Self = Self("phone");
    pub const CLI: Self = Self("cli");
    pub const MCP: Self = Self("mcp");
    /// Only an owner-memory provenance adapter (owner turns imported from earlier agent
    /// sessions, migration 0045); no binding or request carries it.
    pub const IMPORT: Self = Self("import");
    /// Work the hub admits itself (migration 0074); a request or memory source may carry it, a
    /// binding or clarification never does.
    pub const SYSTEM: Self = Self("system");

    const INTERNAL: [Self; 6] = [
        Self::DESKTOP,
        Self::PHONE,
        Self::CLI,
        Self::MCP,
        Self::IMPORT,
        Self::SYSTEM,
    ];

    /// The id a messenger adapter declares; it is known once the adapter is in the table.
    pub const fn messenger(id: &'static str) -> Self {
        Self(id)
    }

    /// Every known provider.
    pub fn all() -> impl Iterator<Item = Self> {
        Self::INTERNAL.into_iter().chain(
            crate::chat::adapter::ADAPTERS
                .iter()
                .map(|adapter| adapter.provider()),
        )
    }

    /// Whether this is a messenger's conversation rather than an internal source.
    pub fn is_messenger(self) -> bool {
        !Self::INTERNAL.contains(&self)
    }

    pub fn as_str(self) -> &'static str {
        self.0
    }
}

impl std::fmt::Display for ChannelProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl FromStr for ChannelProvider {
    type Err = SupervisorError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::all()
            .find(|provider| provider.0 == text)
            .ok_or_else(|| SupervisorError::Unknown {
                kind: "channel provider",
                value: text.to_owned(),
            })
    }
}

// Written out: the derive reads the `&'static str` field as borrowed input.
impl<'de> Deserialize<'de> for ChannelProvider {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl From<ChannelProvider> for &'static str {
    fn from(provider: ChannelProvider) -> Self {
        provider.0
    }
}

// `ExecutionKind` is defined in `ferryx_hub_proto::supervisor` and re-exported above.

supervisor_enum!(
    /// Life of one dispatch intent. Each receipt is a separate fact. `released` is a claim
    /// given back before transmission; `superseded` an intent replaced before it was claimed.
    DispatchState, "dispatch state", {
        Ready => "ready",
        Claimed => "claimed",
        Accepted => "accepted",
        Started => "started",
        Settled => "settled",
        Uncertain => "uncertain",
        Superseded => "superseded",
        Released => "released",
    }
);

supervisor_enum!(
    WaitKind, "wait kind", {
        ChildGoal => "child_goal",
        ExternalEvent => "external_event",
    }
);

supervisor_enum!(
    WaitState, "wait state", {
        Pending => "pending",
        Satisfied => "satisfied",
        Failed => "failed",
        Cancelled => "cancelled",
    }
);

supervisor_enum!(
    /// What one event delivered to a wait says. A failure resolves the wait; it is not success.
    WaitOutcome, "wait outcome", {
        Progress => "progress",
        Satisfied => "satisfied",
        Failed => "failed",
    }
);

supervisor_enum!(
    WakeCause, "wake cause", {
        DependencyReady => "dependency_ready",
        DependencyFailed => "dependency_failed",
        OwnerCorrection => "owner_correction",
        OwnerControl => "owner_control",
        TurnSettled => "turn_settled",
        Deadline => "deadline",
        Report => "report",
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorIdentity {
    pub supervisor_id: String,
    pub owner_principal: String,
    pub memory_name: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub project_id: String,
    pub supervisor_id: String,
    pub name: String,
    pub repo_identity: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectHost {
    pub project_id: String,
    pub host_id: String,
    pub git_common_dir: String,
    pub updated_at: String,
}

/// Where a conversation happens and who authenticated in it. Empty strings mean "none".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelAddress {
    pub provider: ChannelProvider,
    pub workspace_id: String,
    pub account_id: String,
    pub channel_id: String,
    pub thread_id: String,
    pub owner_principal: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelBinding {
    pub binding_id: String,
    pub supervisor_id: String,
    pub address: ChannelAddress,
    pub project_id: Option<String>,
    pub goal_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorGoal {
    pub goal_id: String,
    pub supervisor_id: String,
    pub project_id: String,
    pub lane_key: String,
    pub owner_principal: String,
    pub run_state: RunState,
    pub state_detail: Option<String>,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

/// The worker a goal is bound to. Never stored in `lanes.omo_thread_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionBinding {
    pub goal_id: String,
    pub kind: ExecutionKind,
    pub host_id: String,
    pub provider_session_id: Option<String>,
    pub run_id: Option<String>,
    pub generation: i64,
    pub updated_at: String,
}

/// One dispatch intent and its receipts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dispatch {
    pub id: i64,
    pub goal_id: String,
    pub goal_revision: i64,
    pub ordinal: i64,
    /// Stable transport request id, transmitted at most once.
    pub request_id: String,
    pub generation: i64,
    pub instruction: String,
    pub state: DispatchState,
    pub run_id: Option<String>,
    /// Provider session that observed the start or settle.
    pub provider_session_id: Option<String>,
    pub uncertain_code: Option<String>,
    pub claimed_at: Option<String>,
    pub accepted_at: Option<String>,
    pub started_at: Option<String>,
    pub settled_at: Option<String>,
    pub uncertain_at: Option<String>,
    /// When the owner resolved this uncertain delivery, allowing a resend.
    pub owner_resolved_at: Option<String>,
    pub created_at: String,
}

impl Dispatch {
    /// Claimed, accepted, started, or uncertain and not yet resolved by the owner: the
    /// worker may be busy with it. At most one per goal and generation.
    pub fn is_in_flight(&self) -> bool {
        match self.state {
            DispatchState::Claimed | DispatchState::Accepted | DispatchState::Started => true,
            DispatchState::Uncertain => self.owner_resolved_at.is_none(),
            DispatchState::Ready
            | DispatchState::Settled
            | DispatchState::Superseded
            | DispatchState::Released => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    pub wait_id: String,
    pub supervisor_id: String,
    pub goal_id: String,
    pub kind: WaitKind,
    pub child_goal_id: Option<String>,
    pub event_key: Option<String>,
    pub state: WaitState,
    pub created_at: String,
    pub resolved_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingWake {
    pub id: i64,
    pub goal_id: String,
    pub cause: WakeCause,
    pub event_id: String,
    pub goal_revision: i64,
    pub generation: i64,
    pub due_at: String,
    pub consumed_at: Option<String>,
    pub created_at: String,
}

/// The host and kind of worker an admitted goal targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionTarget {
    pub kind: ExecutionKind,
    pub host_id: String,
}

/// An existing pane the owner chose for a new goal: its provider session on the goal's host.
/// Bound in the admission transaction ([`admit_request_bound`]), so the dispatcher never sees
/// the goal unbound and never launches a pane for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundSession {
    pub host_id: String,
    pub session_id: String,
}

/// One owner request to admit. Actor fields are server-derived from the authenticated
/// adapter, never taken from model arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmitRequest {
    pub supervisor_id: String,
    pub owner_principal: String,
    pub source_adapter: ChannelProvider,
    pub source_message_id: String,
    /// The original request text exactly as authored; its hash is the replay check.
    pub body: String,
    pub project_id: String,
    pub channel_binding_id: Option<String>,
    pub target: ExecutionTarget,
    /// Title and working directory of the lane on the target host.
    pub title: String,
    pub cwd: String,
    /// First worker instruction, carried by the initial ready dispatch intent.
    pub instruction: String,
    pub requirements: Vec<RequirementSpec>,
    pub mode: GoalMode,
    pub turn_limit: u32,
    /// The operations the request was granted, persisted with the goal
    /// (`supervisor_goals.operation_grant`). Empty grants no write operation.
    pub operation_grant: Vec<admission::OperationClass>,
}

impl AdmitRequest {
    fn validate(&self) -> Result<(), SupervisorError> {
        require_uuid("supervisor id", &self.supervisor_id)?;
        require_uuid("project id", &self.project_id)?;
        if let Some(binding_id) = &self.channel_binding_id {
            require_uuid("channel binding id", binding_id)?;
        }
        require_id("owner principal", &self.owner_principal, 256)?;
        require_id("source message id", &self.source_message_id, MAX_ID_CHARS)?;
        require_id("host id", &self.target.host_id, 256)?;
        require_text("request body", &self.body, MAX_BODY_CHARS)?;
        require_text("lane title", &self.title, 256)?;
        require_text("working directory", &self.cwd, 4096)?;
        require_text("instruction", &self.instruction, MAX_BODY_CHARS)?;
        contract::validate(&self.requirements, self.turn_limit)?;
        Ok(())
    }
}

/// Conditions of one admission that are checked and applied inside its write transaction, so
/// no other writer, dispatcher or restart ever sees the goal before they hold.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdmitTerms {
    /// Commit the goal directly on owner hold: `awaiting_owner` with this `state_detail` and
    /// its initial intent superseded (revision 2, as a hold after admission would leave it).
    /// The goal is never `ready`, so nothing can claim it and the reason is never replaced.
    pub owner_hold: Option<String>,
    /// The legacy lane this admission adopts. The request's source message id must be
    /// `adopt:<lane>` ([`ADOPT_MESSAGE_PREFIX`]). A lane is adopted once: an earlier
    /// `adopt:<lane>` admission from any adapter answers as the replay (or refuses a different
    /// owner or body), checked under the write lock. Refused with `LEGACY_LANE_LIVE` when,
    /// inside the transaction, the legacy lane still has a worker attached (and has not ended)
    /// or a legacy goal turn pending or in flight, or a lane close is removing its worktree,
    /// and with `LEGACY_TERMS_CHANGED` when its legacy goal is now stricter than the request's
    /// mode. Requires [`AdmitTerms::legacy_goal_read`].
    pub adopts_lane: Option<String>,
    /// The legacy goal as the adoption read it ([`LegacyGoalRead`]); required with
    /// `adopts_lane` and refused without it. An adoption whose legacy goal changed since
    /// (requirements or turn limit replaced, a turn counted, a goal created or removed) is
    /// refused with `LEGACY_TERMS_CHANGED` under the write lock, so the adopted terms are
    /// never stale.
    pub legacy_goal_read: Option<LegacyGoalRead>,
    /// Handover of an existing agent session: commit the goal as `running`, bound to that pane,
    /// with NO dispatch intent; the dispatcher never transmits for it.
    pub observed: bool,
    /// The id the new goal gets, chosen before admission so its contract can name it (a cron
    /// goal's verifier records `verifier:<goal_id>`). `None` draws a fresh one. A replay keeps
    /// the goal it already admitted.
    pub goal_id: Option<Uuid>,
    /// The question whose recorded answer this admission turns into work. Unless the request's
    /// source message still answers it inside the transaction, the admission is refused
    /// ([`SupervisorError::AnswerReopened`]): a stop that opened the question again starts no goal.
    pub answers: Option<String>,
    /// The digest of one work item of the source message. With it, the message may admit
    /// several distinct items, each once; without it the message admits one goal.
    pub work_item: Option<String>,
}

/// `(revision, turns_used)` of a legacy lane's `lane_goal`, or `None` when it has none: what
/// an adoption copies (requirements and turn limit bump the revision; the budget left is the
/// turn limit minus the turns used). The mode is re-checked separately.
pub type LegacyGoalRead = Option<(i64, u32)>;

/// What admission persisted. A replay of the same source message returns the same receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionReceipt {
    pub supervisor_id: String,
    pub goal_id: String,
    pub lane_key: String,
    pub source_adapter: ChannelProvider,
    pub source_message_id: String,
    /// Goal revision the request was admitted at.
    pub revision: i64,
    /// Request id of the initial dispatch intent.
    pub dispatch_request_id: String,
    pub admitted_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub receipt: AdmissionReceipt,
    /// True when the source message was admitted before and nothing new was written.
    pub duplicate: bool,
}

/// A delivery receipt for a claimed dispatch. Started and settled name the run and the
/// provider session that observed it, so a receipt identifies its target, not just a
/// generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Receipt {
    Accepted,
    Started {
        run_id: String,
        provider_session_id: String,
    },
    Settled {
        run_id: String,
        provider_session_id: String,
    },
    Uncertain {
        code: String,
    },
}

impl Receipt {
    fn state(&self) -> DispatchState {
        match self {
            Receipt::Accepted => DispatchState::Accepted,
            Receipt::Started { .. } => DispatchState::Started,
            Receipt::Settled { .. } => DispatchState::Settled,
            Receipt::Uncertain { .. } => DispatchState::Uncertain,
        }
    }

    fn allowed_from(&self) -> &'static [DispatchState] {
        use DispatchState::*;
        match self {
            Receipt::Accepted => &[Claimed],
            // An uncertain dispatch may still be shown to have run (restart reconciliation).
            Receipt::Started { .. } => &[Claimed, Accepted, Uncertain],
            // A settle may arrive without its start having been observed.
            Receipt::Settled { .. } => &[Accepted, Started, Uncertain],
            Receipt::Uncertain { .. } => &[Claimed, Accepted],
        }
    }

    /// The run and provider session a start or settle observed.
    fn run(&self) -> Option<(&str, &str)> {
        match self {
            Receipt::Started {
                run_id,
                provider_session_id,
            }
            | Receipt::Settled {
                run_id,
                provider_session_id,
            } => Some((run_id.as_str(), provider_session_id.as_str())),
            Receipt::Accepted | Receipt::Uncertain { .. } => None,
        }
    }
}

/// What a goal waits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitTarget {
    ChildGoal(String),
    ExternalEvent(String),
}

/// What recording one wait event changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitEventReceipt {
    /// False when this (wait, event) pair was already recorded; nothing changed.
    pub inserted: bool,
    pub wait: Wait,
    /// The wake persisted by this event, if it made the goal eligible to resume.
    pub wake: Option<PendingWake>,
}

/// Lane key of an admitted goal: deterministic from the goal id.
pub fn lane_key_for(goal_id: &Uuid) -> String {
    let simple = goal_id.simple().to_string();
    format!("{LANE_KEY_PREFIX}{}", &simple[..20])
}

/// Stable transport request id of one dispatch intent.
pub fn dispatch_request_id(goal_id: &str, revision: i64, ordinal: i64) -> String {
    format!("{LANE_KEY_PREFIX}{goal_id}-r{revision}-d{ordinal}")
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Whether an automatic retry of a configuration launch failure is still to come for a goal held
/// `degraded` with `detail`.
pub(crate) async fn launch_retry_pending(
    pool: &SqlitePool,
    goal_id: &str,
    detail: Option<&str>,
) -> Result<bool, SupervisorError> {
    Ok(detail.is_some_and(is_config_launch_failure)
        && auto_retry_count(pool, goal_id).await? < AUTO_RETRY_LIMIT)
}

fn require_text(label: &str, value: &str, max_chars: usize) -> Result<(), SupervisorError> {
    if value.trim().is_empty() {
        return Err(SupervisorError::Invalid(format!("{label} is required")));
    }
    if value.chars().count() > max_chars {
        return Err(SupervisorError::Invalid(format!(
            "{label} exceeds {max_chars} characters"
        )));
    }
    Ok(())
}

/// An identifier: non-empty, bounded, no surrounding whitespace and no control characters.
fn require_id(label: &str, value: &str, max_chars: usize) -> Result<(), SupervisorError> {
    require_text(label, value, max_chars)?;
    if value.trim() != value || value.chars().any(char::is_control) {
        return Err(SupervisorError::Invalid(format!(
            "{label} has surrounding whitespace or control characters"
        )));
    }
    Ok(())
}

/// A canonical lowercase hyphenated UUID, the only form stored.
fn require_uuid(label: &str, value: &str) -> Result<(), SupervisorError> {
    match Uuid::parse_str(value) {
        Ok(parsed) if parsed.hyphenated().to_string() == value => Ok(()),
        _ => Err(SupervisorError::Invalid(format!(
            "{label} must be a lowercase hyphenated UUID"
        ))),
    }
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database) if database.is_unique_violation())
}

fn check_revision(goal: &SupervisorGoal, expected: i64) -> Result<(), SupervisorError> {
    if goal.revision == expected {
        Ok(())
    } else {
        Err(SupervisorError::RevisionConflict {
            goal_id: goal.goal_id.clone(),
            expected,
            actual: goal.revision,
        })
    }
}

fn check_generation(actual: i64, expected: i64) -> Result<(), SupervisorError> {
    if actual == expected {
        Ok(())
    } else {
        Err(SupervisorError::StaleGeneration { expected, actual })
    }
}

fn check_open(goal: &SupervisorGoal) -> Result<(), SupervisorError> {
    if goal.run_state.is_terminal() {
        Err(SupervisorError::GoalClosed {
            goal_id: goal.goal_id.clone(),
            state: goal.run_state,
        })
    } else {
        Ok(())
    }
}

#[derive(sqlx::FromRow)]
struct DispatchRow {
    id: i64,
    goal_id: String,
    goal_revision: i64,
    ordinal: i64,
    request_id: String,
    generation: i64,
    instruction: String,
    state: String,
    run_id: Option<String>,
    provider_session_id: Option<String>,
    uncertain_code: Option<String>,
    claimed_at: Option<String>,
    accepted_at: Option<String>,
    started_at: Option<String>,
    settled_at: Option<String>,
    uncertain_at: Option<String>,
    owner_resolved_at: Option<String>,
    created_at: String,
}

/// An earlier admission of the same source message.
struct Admitted {
    supervisor_id: String,
    owner_principal: String,
    body_sha256: String,
    current_revision: i64,
    receipt: AdmissionReceipt,
}

/// A goal's automatic retries so far (`hub_meta`, JSON `{"count":n,"lastAt":"<rfc3339>"}`).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RetryRecord {
    count: u32,
    last_at: Option<String>,
}

pub mod activity;
pub mod adapters;
pub mod admission;
pub mod answer_history;
pub mod answers;
pub mod app_work;
pub mod assistant;
pub mod autonomy;
pub mod autonomy_rules;
pub mod backlog;
pub mod backlog_start;
pub mod changes;
pub mod command_guard;
pub mod completion;
pub mod core_agent;
pub mod core_model;
pub mod core_tools;
pub mod core_watch;
pub mod cutover;
pub mod delivery;
pub mod delivery_driver;
pub mod delivery_git;
pub mod delivery_pr;
pub mod delivery_report;
pub mod discovery;
pub mod dispatcher;
#[cfg(any(test, feature = "test-support"))]
pub mod fake_core_host;
pub mod fap_assets;
pub mod fap_host;
pub mod fault;
pub mod fence_gate;
pub mod goal_delivery;
pub mod goal_report;
pub mod handover;
pub mod health;
pub mod hold;
pub mod instructions;
pub mod lane_admission;
pub mod lane_launch;
pub mod legacy_profile;
pub mod lessons;
pub mod measurements;
pub mod memory;
pub mod memory_import;
pub mod obligations;
pub mod orchestration;
pub mod orchestration_view;
pub mod owner_commands;
pub mod owner_decision;
pub mod owner_memory;
pub mod ownership;
pub mod panel_contract;
pub mod parts_finish;
pub mod plan_parts;
pub mod pr_lane;
pub mod project_digest;
pub mod project_memory;
pub mod project_record;
pub mod prompt_judge;
pub mod push_policy;
pub mod questions;
pub mod receipts;
pub mod recovery;
pub mod reference_docs;
pub mod request;
pub mod restricted;
pub mod role_health;
pub mod rules;
pub mod run_queue;
pub mod runtime;
pub mod scope;
pub mod session_control;
pub mod session_tools;
pub mod settings;
pub mod settlement;
pub mod setup;
pub mod system_work;
pub mod transcript;
pub mod undo;
pub mod usage_limits;
pub mod wakes;
pub mod work_call;
pub mod work_list;
pub mod work_router;
pub mod worker_screen;
