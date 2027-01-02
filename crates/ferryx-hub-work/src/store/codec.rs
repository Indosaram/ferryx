//! The text the tables hold for the model's values.

use chrono::{DateTime, SecondsFormat};
use ferryx_hub_core::supervisor::{dispatch_request_id, SupervisorError};

use crate::{
    BlockKind, BlockRef, CancelCause, Dependency, ImpossibleWait, LaneStatus, NoticeKind, Phase,
    Releaser, RequestId,
};

const PHASES: [(Phase, &str); 6] = [
    (Phase::Queued, "queued"),
    (Phase::Sending, "sending"),
    (Phase::Running, "running"),
    (Phase::Checking, "checking"),
    (Phase::Done, "done"),
    (Phase::Cancelled, "cancelled"),
];

const KINDS: [(BlockKind, &str); 15] = [
    (BlockKind::OwnerPause, "owner_pause"),
    (BlockKind::CeilingPause, "ceiling_pause"),
    (BlockKind::UnknownSend, "unknown_send"),
    (BlockKind::OwnerDecision, "owner_decision"),
    (BlockKind::WorkerQuestion, "worker_question"),
    (BlockKind::LimitReached, "limit_reached"),
    (BlockKind::GrantMissing, "grant_missing"),
    (BlockKind::RunFailed, "run_failed"),
    (BlockKind::SetupMissing, "setup_missing"),
    (BlockKind::HostUnreachable, "host_unreachable"),
    (BlockKind::ChildGoal, "child_goal"),
    (BlockKind::ExternalEvent, "external_event"),
    (BlockKind::Capacity, "capacity"),
    (BlockKind::CheckerUnavailable, "checker_unavailable"),
    (BlockKind::ObjectionWindow, "objection_window"),
];

const LANES: [(LaneStatus, &str); 6] = [
    (LaneStatus::Queued, "queued"),
    (LaneStatus::Working, "working"),
    (LaneStatus::Blocked, "blocked"),
    (LaneStatus::DoneClaimed, "done_claimed"),
    (LaneStatus::VerifiedDone, "verified_done"),
    (LaneStatus::Failed, "failed"),
];

const CANCEL_CAUSES: [(CancelCause, &str); 3] = [
    (CancelCause::Owner, "owner"),
    (CancelCause::CronRecovered, "cron_recovered"),
    (CancelCause::GoalReplaced, "goal_replaced"),
];

const UNMAPPED: &str = "REMOTE_HOST_UNMAPPED";
const NOTHING: &str = "NOTHING_TO_SEND";
const DEPENDENCY_FAILED: &str = "DEPENDENCY_FAILED";
const OBSERVED_ENDED: &str = "OBSERVED_ENDED";

fn name<T: Copy + PartialEq>(table: &[(T, &'static str)], value: T) -> &'static str {
    table
        .iter()
        .find(|(known, _)| *known == value)
        .map_or("", |(_, text)| text)
}

fn value<T: Copy>(
    table: &[(T, &'static str)],
    kind: &'static str,
    text: &str,
) -> Result<T, SupervisorError> {
    table
        .iter()
        .find(|(_, known)| *known == text)
        .map(|(value, _)| *value)
        .ok_or_else(|| SupervisorError::Unknown {
            kind,
            value: text.to_owned(),
        })
}

pub(super) fn phase_name(phase: Phase) -> &'static str {
    name(&PHASES, phase)
}

pub(super) fn phase(text: &str) -> Result<Phase, SupervisorError> {
    value(&PHASES, "phase", text)
}

pub(super) fn kind_name(kind: BlockKind) -> &'static str {
    name(&KINDS, kind)
}

pub(super) fn kind(text: &str) -> Result<BlockKind, SupervisorError> {
    value(&KINDS, "block kind", text)
}

pub(super) fn lane_name(status: LaneStatus) -> &'static str {
    name(&LANES, status)
}

/// `None` for a status work never gives a lane.
pub(super) fn lane(text: &str) -> Option<LaneStatus> {
    value(&LANES, "lane status", text).ok()
}

pub(super) fn releaser(releaser: Releaser) -> &'static str {
    match releaser {
        Releaser::Owner => "owner",
        Releaser::Host => "host",
        Releaser::Dependency => "dependency",
        Releaser::Capacity => "capacity",
        Releaser::Clock => "clock",
    }
}

pub(super) fn request_id(goal_id: &str, request: RequestId) -> String {
    dispatch_request_id(goal_id, int(request.revision), i64::from(request.ordinal))
}

fn parse_request(goal_id: &str, text: &str) -> Option<RequestId> {
    let prefix = request_id(
        goal_id,
        RequestId {
            revision: 0,
            ordinal: 0,
        },
    );
    let prefix = prefix.strip_suffix("0-d0")?;
    let (revision, ordinal) = text.strip_prefix(prefix)?.split_once("-d")?;
    Some(RequestId {
        revision: revision.parse().ok()?,
        ordinal: ordinal.parse().ok()?,
    })
}

pub(super) fn reference(goal_id: &str, reference: &BlockRef) -> String {
    match reference {
        BlockRef::Request(request) => request_id(goal_id, *request),
        BlockRef::Dependency(Dependency::Child(id) | Dependency::Event(id)) => id.clone(),
        BlockRef::RemoteHostUnmapped => UNMAPPED.to_owned(),
        BlockRef::NothingToSend => NOTHING.to_owned(),
        BlockRef::DependencyFailed(None) => DEPENDENCY_FAILED.to_owned(),
        BlockRef::DependencyFailed(Some(id)) => format!("{DEPENDENCY_FAILED}:{id}"),
        BlockRef::ObservedEnded => OBSERVED_ENDED.to_owned(),
        BlockRef::Code(code) => code.clone(),
        BlockRef::PublishApproval => PUBLISH_APPROVAL.to_owned(),
        BlockRef::InstructionTooLong => TOO_LONG.to_owned(),
        BlockRef::ImpossibleWait { why, goal } => format!("{}:{goal}", impossible_code(*why)),
    }
}

const TOO_LONG: &str = "INSTRUCTION_TOO_LONG";
const PUBLISH_APPROVAL: &str = "PUBLISH_APPROVAL";
const IMPOSSIBLE: [ImpossibleWait; 4] = [
    ImpossibleWait::SelfWait,
    ImpossibleWait::WaitCycle,
    ImpossibleWait::UnknownGoal,
    ImpossibleWait::BadEventKey,
];

const fn impossible_code(why: ImpossibleWait) -> &'static str {
    match why {
        ImpossibleWait::SelfWait => "SELF_WAIT",
        ImpossibleWait::WaitCycle => "WAIT_CYCLE",
        ImpossibleWait::UnknownGoal => "UNKNOWN_GOAL",
        ImpossibleWait::BadEventKey => "BAD_EVENT_KEY",
    }
}

fn impossible(text: &str) -> Option<BlockRef> {
    let (code, goal) = text.split_once(':')?;
    let why = IMPOSSIBLE
        .into_iter()
        .find(|w| impossible_code(*w) == code)?;
    Some(BlockRef::ImpossibleWait {
        why,
        goal: goal.to_owned(),
    })
}

pub(super) fn parse_reference(goal_id: &str, kind: BlockKind, text: String) -> Option<BlockRef> {
    Some(match kind {
        // The request in doubt is the attempt in flight; the block itself names nothing.
        BlockKind::UnknownSend => return None,
        BlockKind::ChildGoal => BlockRef::Dependency(Dependency::Child(text)),
        BlockKind::ExternalEvent => BlockRef::Dependency(Dependency::Event(text)),
        BlockKind::WorkerQuestion => {
            parse_request(goal_id, &text).map_or(BlockRef::Code(text), BlockRef::Request)
        }
        _ => match text.as_str() {
            UNMAPPED => BlockRef::RemoteHostUnmapped,
            NOTHING => BlockRef::NothingToSend,
            DEPENDENCY_FAILED => BlockRef::DependencyFailed(None),
            OBSERVED_ENDED => BlockRef::ObservedEnded,
            TOO_LONG => BlockRef::InstructionTooLong,
            PUBLISH_APPROVAL => BlockRef::PublishApproval,
            _ => text
                .strip_prefix(DEPENDENCY_FAILED)
                .and_then(|rest| rest.strip_prefix(':'))
                .map(|id| BlockRef::DependencyFailed(Some(id.to_owned())))
                .or_else(|| impossible(&text))
                .unwrap_or(BlockRef::Code(text)),
        },
    })
}

pub(super) fn cancel_cause_name(cause: CancelCause) -> &'static str {
    name(&CANCEL_CAUSES, cause)
}

pub(super) fn cancel_cause(text: &str) -> Result<CancelCause, SupervisorError> {
    value(&CANCEL_CAUSES, "cancel cause", text)
}

pub(super) fn notice_kind(kind: &NoticeKind) -> String {
    match kind {
        NoticeKind::Block(kind) => kind_name(*kind).to_owned(),
        NoticeKind::Late(kind) => format!("late:{}", kind_name(*kind)),
        NoticeKind::Reminder(kind) => format!("reminder:{}", kind_name(*kind)),
        NoticeKind::Done => "done".to_owned(),
        NoticeKind::Cancelled => "cancelled".to_owned(),
    }
}

pub(super) fn subject(text: &str) -> Result<super::Subject, SupervisorError> {
    let subject = match text {
        "done" => NoticeKind::Done,
        "cancelled" => NoticeKind::Cancelled,
        "stopped_at_upgrade" => return Ok(super::Subject::StoppedAtUpgrade),
        "line" => return Ok(super::Subject::Line),
        _ => match text.split_once(':') {
            Some(("late", block)) => NoticeKind::Late(kind(block)?),
            Some(("reminder", block)) => NoticeKind::Reminder(kind(block)?),
            _ => NoticeKind::Block(kind(text)?),
        },
    };
    Ok(super::Subject::Work(subject))
}

/// A revision, generation or id as SQLite holds it.
pub(super) fn int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// A column the schema keeps non-negative.
pub(super) fn uint(value: i64) -> Result<u64, SupervisorError> {
    u64::try_from(value).map_err(|_| SupervisorError::Storage(format!("negative count {value}")))
}

pub(super) fn count(value: i64) -> Result<u32, SupervisorError> {
    u32::try_from(value)
        .map_err(|_| SupervisorError::Storage(format!("count out of range {value}")))
}

pub(super) fn stamp(at_ms: i64) -> Result<String, SupervisorError> {
    DateTime::from_timestamp_millis(at_ms)
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
        .ok_or_else(|| SupervisorError::Storage(format!("time out of range {at_ms}")))
}

pub(super) fn millis(text: &str) -> Result<i64, SupervisorError> {
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.timestamp_millis())
        .map_err(|error| SupervisorError::Storage(format!("unreadable time {text}: {error}")))
}
