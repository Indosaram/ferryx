use crate::model::{
    Block, BlockKind, BlockRef, CloseIntent, Lane, LaneClaim, LaneStatus, Phase, Releaser, Work,
};

/// The lane row of this work. Finished work closes its lane at `now`.
#[must_use]
pub fn project_lane(work: &Work, now: i64) -> Lane {
    let evidence = work.evidence.as_ref().map(|e| e.id.clone());
    let claim = work
        .blocks
        .iter()
        .find(|b| b.kind == BlockKind::ObjectionWindow)
        .and_then(|window| {
            Some(LaneClaim {
                evidence_id: evidence.clone()?,
                claimed_at_ms: window.opened_at_ms,
                objection_until_ms: window.escalate_at_ms?,
            })
        });
    let close = evidence
        .filter(|_| work.phase == Phase::Done)
        .map(|evidence_id| CloseIntent {
            evidence_id,
            close_at_ms: now,
        });
    Lane {
        status: project_lane_status(work.phase, &work.blocks, work.ever_sent),
        claim,
        close,
    }
}

#[must_use]
pub fn project_run_state(phase: Phase, blocks: &[Block]) -> &'static str {
    match phase {
        Phase::Done => "completed",
        Phase::Cancelled => "cancelled",
        Phase::Queued | Phase::Sending | Phase::Running | Phase::Checking => {
            let has = |k: BlockKind| blocks.iter().any(|b| b.kind == k);
            if has(BlockKind::OwnerPause) || has(BlockKind::CeilingPause) {
                "paused"
            } else if has(BlockKind::UnknownSend) {
                "delivery_uncertain"
            } else if has(BlockKind::OwnerDecision)
                || has(BlockKind::WorkerQuestion)
                || has(BlockKind::LimitReached)
                || has(BlockKind::GrantMissing)
                || has(BlockKind::RunFailed)
            {
                "awaiting_owner"
            } else if has(BlockKind::SetupMissing) || has(BlockKind::HostUnreachable) {
                "degraded"
            } else if has(BlockKind::ChildGoal) {
                "waiting_children"
            } else if has(BlockKind::ExternalEvent) {
                "waiting_event"
            } else {
                match phase {
                    Phase::Queued => "ready",
                    Phase::Sending => "dispatching",
                    Phase::Running => "running",
                    Phase::Checking => "verifying",
                    Phase::Done => "completed",
                    Phase::Cancelled => "cancelled",
                }
            }
        }
    }
}

#[must_use]
pub fn project_lane_status(phase: Phase, blocks: &[Block], ever_sent: bool) -> LaneStatus {
    match phase {
        Phase::Done => LaneStatus::VerifiedDone,
        Phase::Cancelled => LaneStatus::Failed,
        Phase::Queued | Phase::Sending | Phase::Running | Phase::Checking => {
            if blocks.iter().any(|b| b.kind == BlockKind::ObjectionWindow) {
                LaneStatus::DoneClaimed
            } else if blocks.iter().any(|b| b.kind.releaser() == Releaser::Owner) {
                LaneStatus::Blocked
            } else if !ever_sent {
                LaneStatus::Queued
            } else {
                LaneStatus::Working
            }
        }
    }
}

/// A command the owner can give about an open block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OwnerAction {
    Approve,
    Answer,
    Correct,
    Retry,
    Resume,
    Resend,
    Delivered,
    MapHost,
    Cancel,
}

impl OwnerAction {
    /// The id clients switch on.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Answer => "answer",
            Self::Correct => "correct",
            Self::Retry => "retry",
            Self::Resume => "resume",
            Self::Resend => "resend",
            Self::Delivered => "delivered",
            Self::MapHost => "map_host",
            Self::Cancel => "cancel",
        }
    }
}

/// What the owner can do about a block, the command that releases it first. Every open goal can
/// be cancelled.
#[must_use]
pub fn owner_actions(kind: BlockKind, reference: Option<&BlockRef>) -> Vec<OwnerAction> {
    use OwnerAction::{
        Answer, Approve, Cancel, Correct, Delivered, MapHost, Resend, Resume, Retry,
    };
    match kind {
        BlockKind::OwnerPause | BlockKind::CeilingPause => vec![Resume, Cancel],
        BlockKind::UnknownSend => vec![Resend, Delivered, Cancel],
        BlockKind::OwnerDecision => match reference {
            Some(BlockRef::RemoteHostUnmapped) => vec![MapHost, Cancel],
            Some(BlockRef::NothingToSend | BlockRef::InstructionTooLong) => vec![Correct, Cancel],
            _ => vec![Approve, Correct, Cancel],
        },
        BlockKind::WorkerQuestion => match reference {
            Some(_) => vec![Answer, Cancel],
            None => vec![Correct, Cancel],
        },
        BlockKind::GrantMissing => vec![Approve, Retry, Cancel],
        BlockKind::RunFailed
        | BlockKind::SetupMissing
        | BlockKind::LimitReached
        | BlockKind::CheckerUnavailable => vec![Retry, Correct, Cancel],
        BlockKind::HostUnreachable
        | BlockKind::ChildGoal
        | BlockKind::ExternalEvent
        | BlockKind::Capacity
        | BlockKind::ObjectionWindow => vec![Correct, Cancel],
    }
}
