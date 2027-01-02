use thiserror::Error;

use crate::project::project_run_state;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Phase {
    Queued,
    Sending,
    Running,
    Checking,
    Done,
    Cancelled,
}

impl Phase {
    #[must_use]
    pub const fn is_final(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BlockKind {
    OwnerPause,
    CeilingPause,
    UnknownSend,
    OwnerDecision,
    WorkerQuestion,
    LimitReached,
    GrantMissing,
    RunFailed,
    SetupMissing,
    HostUnreachable,
    ChildGoal,
    ExternalEvent,
    Capacity,
    CheckerUnavailable,
    ObjectionWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Releaser {
    Owner,
    Host,
    Dependency,
    Capacity,
    Clock,
}

impl BlockKind {
    #[must_use]
    pub const fn releaser(self) -> Releaser {
        match self {
            Self::OwnerPause
            | Self::CeilingPause
            | Self::UnknownSend
            | Self::OwnerDecision
            | Self::WorkerQuestion
            | Self::LimitReached
            | Self::GrantMissing
            | Self::RunFailed
            | Self::SetupMissing => Releaser::Owner,
            Self::HostUnreachable => Releaser::Host,
            Self::ChildGoal | Self::ExternalEvent => Releaser::Dependency,
            Self::Capacity => Releaser::Capacity,
            Self::CheckerUnavailable | Self::ObjectionWindow => Releaser::Clock,
        }
    }

    #[must_use]
    pub const fn is_pause(self) -> bool {
        matches!(self, Self::OwnerPause | Self::CeilingPause)
    }

    /// Whether opening the block writes a notice. A pause the owner asked for is answered by
    /// the answer to his own command.
    #[must_use]
    pub fn is_owner_notified(self) -> bool {
        self.releaser() == Releaser::Owner && self != Self::OwnerPause
    }
}

/// A dispatch of one goal; the store writes it as the request id of
/// `(goal, goal_revision, ordinal)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId {
    pub revision: u64,
    pub ordinal: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DispatchState {
    Ready,
    Claimed,
    Started,
    Uncertain,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DispatchEnd {
    /// The dispatch row keeps the run and session that did it.
    Settled {
        run_id: String,
        session: String,
    },
    Superseded,
    Released,
}

/// An open dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Dispatch {
    pub request: RequestId,
    pub state: DispatchState,
    /// The binding generation it was claimed under.
    pub generation: u64,
    pub run_id: Option<String>,
    /// What the run was given before this correction, oldest first, until the run succeeds. A
    /// next attempt carries all of it.
    pub earlier: Vec<RequestId>,
}

/// One part of a new instruction, in order.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TextSource {
    /// The stored instruction of an earlier dispatch.
    Dispatch(RequestId),
    New(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunPhase {
    Queued,
    Running,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Run {
    pub run_id: String,
    pub state: RunPhase,
    /// Every dispatch claimed on this run, oldest first.
    pub requests: Vec<RequestId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RunEnd {
    Succeeded {
        response: Option<String>,
    },
    Failed(RunFailure),
    /// \`None\` when the hub stopped the run.
    Interrupted(Option<RunFailure>),
    Unknown,
}

/// The states a run row can end in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunRowState {
    Succeeded,
    Failed,
    Stopped,
}

impl RunRowState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

/// Why a run row did not succeed: a typed code and the host's own text, which is only stored.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RunFailure {
    pub code: String,
    pub text: String,
}

impl RunFailure {
    /// An end the hub brought about itself, which no host reported.
    fn of_the_hub(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            text: String::new(),
        }
    }
}

impl RunEnd {
    /// How the run row records this end.
    #[must_use]
    pub fn row(&self) -> (RunRowState, Option<RunFailure>) {
        match self {
            Self::Succeeded { .. } => (RunRowState::Succeeded, None),
            Self::Failed(failure) => (RunRowState::Failed, Some(failure.clone())),
            Self::Interrupted(Some(failure)) => (RunRowState::Stopped, Some(failure.clone())),
            Self::Interrupted(None) => (
                RunRowState::Stopped,
                Some(RunFailure::of_the_hub("RUN_INTERRUPTED")),
            ),
            Self::Unknown => (
                RunRowState::Stopped,
                Some(RunFailure::of_the_hub("RUN_UNOBSERVED")),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Dependency {
    Child(String),
    Event(String),
}

impl Dependency {
    #[must_use]
    pub const fn block_kind(&self) -> BlockKind {
        match self {
            Self::Child(_) => BlockKind::ChildGoal,
            Self::Event(_) => BlockKind::ExternalEvent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DependencyState {
    Pending,
    Finished,
    Failed,
    /// The goal asked for can never be waited for.
    Impossible(ImpossibleWait),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ImpossibleWait {
    SelfWait,
    WaitCycle,
    UnknownGoal,
    /// The event key is empty or longer than an id may be.
    BadEventKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Wait {
    pub id: u64,
    pub dependency: Dependency,
}

/// What a block is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BlockRef {
    /// The request a live worker asked from.
    Request(RequestId),
    Dependency(Dependency),
    RemoteHostUnmapped,
    NothingToSend,
    /// The failed child goal or event; `None` for the hold written at the upgrade.
    DependencyFailed(Option<String>),
    ObservedEnded,
    /// A worker asked to wait for a goal it cannot wait for.
    ImpossibleWait {
        why: ImpossibleWait,
        goal: String,
    },
    /// The next instruction is longer than one dispatch may carry.
    InstructionTooLong,
    /// A publishing job's staged fix waits for the owner's approved rerun.
    PublishApproval,
    /// An admission code the store only shows.
    Code(String),
}

/// The hold a goal is admitted with carries a code or nothing; the work raises every other
/// decision itself. Only an admission hold of a plan is released in its parts.
#[must_use]
pub const fn is_admission_hold(reference: Option<&BlockRef>) -> bool {
    matches!(reference, None | Some(BlockRef::Code(_)))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Block {
    pub id: u64,
    pub kind: BlockKind,
    pub reference: Option<BlockRef>,
    pub opened_at_ms: i64,
    /// When the limit passes; for a setup failure, when the clock retries.
    pub escalate_at_ms: Option<i64>,
    /// When the owner was first told about this block.
    pub told_at_ms: Option<i64>,
    pub reminded: bool,
    /// Every block the owner releases has one; its first notice uses it.
    pub notice_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Binding {
    pub session: String,
    /// The request the session was bound for.
    pub request: RequestId,
    /// The owner handed this session over; nothing is ever typed into it.
    pub observed: bool,
}

/// The newest dispatch ever created, open or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Latest {
    pub request: RequestId,
    /// It may have been typed, so a later correction does not carry it.
    pub sent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Evidence {
    pub id: String,
    pub request_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LaneStatus {
    Queued,
    Working,
    Blocked,
    DoneClaimed,
    VerifiedDone,
    Failed,
}

/// A check that passed, inside its objection window.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LaneClaim {
    pub evidence_id: String,
    pub claimed_at_ms: i64,
    pub objection_until_ms: i64,
}

/// What closes the lane of finished work.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CloseIntent {
    pub evidence_id: String,
    pub close_at_ms: i64,
}

/// Everything the lane row shows of this work.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Lane {
    pub status: LaneStatus,
    pub claim: Option<LaneClaim>,
    pub close: Option<CloseIntent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NoticeKind {
    Block(BlockKind),
    Late(BlockKind),
    Reminder(BlockKind),
    Done,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Notice {
    pub key: String,
    pub kind: NoticeKind,
    pub at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Work {
    pub goal_id: String,
    pub parent: Option<String>,
    /// Parts of this plan that are still open.
    pub parts: Vec<String>,
    pub phase: Phase,
    /// Zero until admitted.
    pub revision: u64,
    pub request_revision: u64,
    pub attempt_revision: u64,
    pub generation: u64,
    pub refusals: u32,
    pub max_send_refusals: u32,
    pub setup_retries: u32,
    pub rework: u32,
    pub max_rework: u32,
    pub phase_deadline_ms: Option<i64>,
    pub retry_not_before_ms: Option<i64>,
    pub binding: Option<Binding>,
    pub blocks: Vec<Block>,
    pub dispatches: Vec<Dispatch>,
    pub latest: Option<Latest>,
    pub run: Option<Run>,
    pub waits: Vec<Wait>,
    pub evidence: Option<Evidence>,
    pub ever_sent: bool,
    /// Set by the store when what the command would compose is too long. Never stored.
    pub instruction_too_long: bool,
    pub lane: Lane,
    /// Runs opened so far; the next run row takes the following number.
    pub run_attempts: u32,
    pub next_block_id: u64,
    pub next_wait_id: u64,
    pub next_ordinal: u32,
}

impl Work {
    /// A goal that has not been admitted yet.
    #[must_use]
    pub fn new(goal_id: &str) -> Self {
        Self {
            goal_id: goal_id.to_owned(),
            parent: None,
            parts: Vec::new(),
            phase: Phase::Queued,
            revision: 0,
            request_revision: 0,
            attempt_revision: 0,
            generation: 1,
            refusals: 0,
            max_send_refusals: crate::limits::MAX_SEND_REFUSALS,
            setup_retries: 0,
            rework: 0,
            max_rework: 0,
            phase_deadline_ms: None,
            retry_not_before_ms: None,
            binding: None,
            blocks: Vec::new(),
            dispatches: Vec::new(),
            latest: None,
            run: None,
            waits: Vec::new(),
            evidence: None,
            ever_sent: false,
            instruction_too_long: false,
            lane: Lane {
                status: LaneStatus::Queued,
                claim: None,
                close: None,
            },
            run_attempts: 0,
            next_block_id: 1,
            next_wait_id: 1,
            next_ordinal: 1,
        }
    }

    #[must_use]
    pub fn has_block(&self, kind: BlockKind) -> bool {
        self.blocks.iter().any(|b| b.kind == kind)
    }

    /// The next instruction did not fit in one dispatch: nothing is queued until a correction
    /// replaces the text.
    #[must_use]
    pub fn awaits_replacement_text(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| b.reference == Some(BlockRef::InstructionTooLong))
    }

    #[must_use]
    pub fn has_pause(&self) -> bool {
        self.blocks.iter().any(|b| b.kind.is_pause())
    }

    #[must_use]
    pub fn is_observed(&self) -> bool {
        self.binding.as_ref().is_some_and(|b| b.observed)
    }

    #[must_use]
    pub fn ready(&self) -> Option<&Dispatch> {
        self.dispatches
            .iter()
            .find(|d| d.state == DispatchState::Ready)
    }

    /// The attempt in flight: claimed, started or uncertain.
    #[must_use]
    pub fn attempt(&self) -> Option<&Dispatch> {
        self.dispatches
            .iter()
            .find(|d| d.state != DispatchState::Ready)
    }

    #[must_use]
    pub fn run_state(&self) -> &'static str {
        project_run_state(self.phase, &self.blocks)
    }
}

/// Names the send a worker or host result is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Attempt {
    pub request: RequestId,
    pub generation: u64,
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitRequest {
    WorkerBlocked,
    Dependency(Dependency, DependencyState),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Ok {
        response: String,
        waits: Vec<WaitRequest>,
    },
    Failed {
        no_harness_left: bool,
        failure: RunFailure,
    },
    Interrupted {
        failure: RunFailure,
    },
    /// A limit of the provider stopped it: no failed try, and no new one before `retry_at_ms`.
    Limited {
        failure: RunFailure,
        retry_at_ms: i64,
    },
    /// Nobody can observe the run any more.
    Unknown {
        code: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendResolution {
    Resend,
    Delivered,
}

/// Why a claimed request was never typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotSentReason {
    /// The host or the worker refused it; only this counts against the refusal limit.
    Refused,
    /// The hub lost its lease or its fence is stale.
    LeaseLost,
    /// The hub took the claim back itself: a pause, a correction or a cancel.
    Revoked,
    /// The hub found, after the claim, a reason not to send; it opens the block for it in the
    /// same transaction.
    Held,
}

/// Who cancelled a goal. The owner is told of the hub's own cancels by nothing: the job works
/// again, or another goal replaces this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CancelCause {
    Owner,
    /// The cron job the goal repairs succeeded by itself.
    CronRecovered,
    /// A failed backlog or repair goal the hub gave up on.
    GoalReplaced,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Admit {
        instruction: String,
        /// The session the owner handed over.
        observed: Option<String>,
        /// A pane the owner chose; nothing was sent to it yet.
        chosen: Option<String>,
        blocks: Vec<(BlockKind, Option<BlockRef>)>,
    },
    ObservedEnded {
        request: RequestId,
        generation: u64,
        pane_gone: bool,
    },
    Claim {
        run_id: String,
        harness_id: String,
        account_id: String,
    },
    NotSent {
        attempt: Attempt,
        reason: NotSentReason,
    },
    Started {
        attempt: Attempt,
        session: String,
    },
    SendUnknown {
        attempt: Attempt,
        code: String,
    },
    Steer {
        harness_can_steer: bool,
    },
    Steered {
        attempt: Attempt,
    },
    SteerUnknown {
        attempt: Attempt,
        code: String,
    },
    SteerRefused {
        attempt: Attempt,
    },
    /// A live worker asks the owner.
    Asked {
        attempt: Attempt,
        /// The question, shown to the owner; never read for a decision.
        detail: Option<String>,
    },
    RunEnded {
        attempt: Attempt,
        outcome: RunOutcome,
        usage: Option<u64>,
    },
    CheckPassed {
        request_revision: u64,
        evidence_id: String,
    },
    CheckFailed {
        request_revision: u64,
        correction: String,
    },
    Finish {
        request_revision: u64,
    },
    /// The watchdog: a limit passed, or a day passed since the owner was told.
    Overdue {
        block_id: u64,
    },
    OpenBlock {
        kind: BlockKind,
        reference: Option<BlockRef>,
        /// Why, in words for the owner. Shown, never read for a decision.
        detail: Option<String>,
    },
    CloseBlock {
        kind: BlockKind,
        reference: Option<BlockRef>,
    },
    DependencyEnded {
        dependency: Dependency,
        failed: bool,
    },
    ClockRetry,
    /// The plan this is a part of was approved: the same hold here is released.
    ReleasePartHold {
        reference: Option<BlockRef>,
    },
    Pause {
        revision: u64,
    },
    Resume {
        revision: u64,
    },
    Correct {
        revision: u64,
        text: String,
    },
    Retry {
        revision: u64,
        grant_present: bool,
    },
    Approve {
        revision: u64,
        grant_present: bool,
    },
    Answer {
        revision: u64,
        request: RequestId,
        text: String,
    },
    ResolveSend {
        revision: u64,
        resolution: SendResolution,
    },
    Cancel {
        revision: u64,
        /// Stored with the goal; only the owner's own cancel writes a notice.
        cause: CancelCause,
        /// The other goals cancelled in this transaction: the plan and its parts.
        cancelled_with: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Refusal {
    #[error("stale command or worker result")]
    Stale,
    #[error("command not valid in phase {0:?}")]
    InvalidPhase(Phase),
    #[error("work is blocked")]
    Blocked,
    #[error("command is not valid for current work state: {0}")]
    InvalidCommand(&'static str),
    #[error("grant is missing")]
    GrantMissing,
    #[error("block is not approvable")]
    NotApprovable,
    #[error("no worker session is known for this work")]
    NoWorkerSession,
    #[error("block is not retryable")]
    NotRetryable,
}
