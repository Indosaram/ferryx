//! The rules that hold for stored work after every commit.

use crate::{BlockKind, BlockRef, DispatchState, Phase, Releaser, Work};

/// The first rule `work` breaks. None of them can break through `decide`; a hit means the rows
/// were written some other way.
#[must_use]
pub fn broken_rule(work: &Work) -> Option<&'static str> {
    for block in &work.blocks {
        if block.kind.releaser() == Releaser::Owner {
            // His own pause is answered by the command that asked for it.
            if block.kind != BlockKind::OwnerPause && block.told_at_ms.is_none() {
                return Some("an owner block has no notice");
            }
        } else if block.escalate_at_ms.is_none() {
            return Some("a block has neither a notice nor a limit");
        }
        if matches!(block.reference, Some(BlockRef::Request(_))) && work.run.is_none() {
            return Some("a live question outlived its run");
        }
    }
    // Done only from a check of the request as it is now.
    if work.phase == Phase::Done
        && work
            .evidence
            .as_ref()
            .is_none_or(|evidence| evidence.request_revision != work.request_revision)
    {
        return Some("finished work without a current check");
    }
    if work.phase == Phase::Checking && work.attempt_revision < work.request_revision {
        return Some("a check while a correction is undelivered");
    }
    if work.phase.is_final() {
        return (!work.blocks.is_empty()).then_some("finished work has an open block");
    }
    let count = |ready: bool| {
        let same = |d: &&crate::Dispatch| (d.state == DispatchState::Ready) == ready;
        work.dispatches.iter().filter(same).count()
    };
    if count(false) > 1 {
        return Some("two attempts in flight");
    }
    if count(true) > 1
        || work
            .ready()
            .is_some_and(|d| d.request.revision != work.request_revision)
    {
        return Some("more than one ready dispatch, or a stale one");
    }
    let nothing_to_send = work
        .blocks
        .iter()
        .any(|block| block.reference == Some(BlockRef::NothingToSend));
    match work.phase {
        Phase::Queued if count(true) != usize::from(!nothing_to_send) => {
            Some("queued work without exactly one ready dispatch")
        }
        Phase::Sending if work.phase_deadline_ms.is_none() => Some("sending without a deadline"),
        // Inside the objection window the window itself is the clock.
        Phase::Checking
            if work.phase_deadline_ms.is_none() && !work.has_block(BlockKind::ObjectionWindow) =>
        {
            Some("checking without a deadline")
        }
        Phase::Running
            if !work.is_observed()
                && work.blocks.is_empty()
                && (work.run.is_none() || work.attempt().is_none()) =>
        {
            Some("running with no live attempt and no block")
        }
        _ => None,
    }
}
