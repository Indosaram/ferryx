//! Owner commands and blocks. Each owner command carries the revision the owner saw.

use super::{run, Tx};
use crate::effect::Effect;
use crate::limits;
use crate::model::{
    is_admission_hold, BlockKind, BlockRef, CancelCause, DispatchEnd, DispatchState, Phase,
    Refusal, RequestId, RunEnd, RunPhase, SendResolution,
};

fn seen(tx: &Tx, revision: u64) -> Result<(), Refusal> {
    if revision == tx.work.revision {
        Ok(())
    } else {
        Err(Refusal::Stale)
    }
}

/// A pause reaches a worker in `sending` and `running`. A claim not typed yet is revoked; if it
/// was typed after all, `Started` stops the worker then.
fn pause_worker(tx: &mut Tx) {
    if tx.work.is_observed() {
        return;
    }
    match tx.work.phase {
        Phase::Sending => {
            tx.revoke_claim();
            if tx.work.has_block(BlockKind::UnknownSend) {
                tx.stop_worker();
            }
        }
        Phase::Running => tx.stop_worker(),
        Phase::Queued | Phase::Checking | Phase::Done | Phase::Cancelled => {}
    }
}

fn open_pause(tx: &mut Tx, kind: BlockKind) {
    let already = tx.work.has_pause();
    tx.open(kind, None);
    if !already {
        pause_worker(tx);
    }
}

pub(super) fn pause(tx: &mut Tx, revision: u64) -> Result<(), Refusal> {
    seen(tx, revision)?;
    if tx.work.has_block(BlockKind::OwnerPause) {
        return Err(Refusal::InvalidCommand("already paused"));
    }
    open_pause(tx, BlockKind::OwnerPause);
    Ok(())
}

pub(super) fn resume(tx: &mut Tx, revision: u64) -> Result<(), Refusal> {
    seen(tx, revision)?;
    if !tx.work.has_pause() {
        return Err(Refusal::InvalidCommand("no pause block open"));
    }
    tx.close_where(|b| b.kind.is_pause());
    Ok(())
}

pub(super) fn open_block(
    tx: &mut Tx,
    kind: BlockKind,
    reference: Option<&BlockRef>,
) -> Result<(), Refusal> {
    match kind {
        BlockKind::CeilingPause => {
            open_pause(tx, kind);
            return Ok(());
        }
        BlockKind::RunFailed => tx.require_phase(Phase::Queued)?,
        BlockKind::CheckerUnavailable => {
            tx.require_phase(Phase::Checking)?;
            if tx.work.has_block(BlockKind::ObjectionWindow) {
                return Err(Refusal::InvalidCommand("the check already passed"));
            }
        }
        BlockKind::ChildGoal | BlockKind::ExternalEvent => {
            let Some(BlockRef::Dependency(dependency)) = reference else {
                return Err(Refusal::InvalidCommand("a wait names its dependency"));
            };
            if dependency.block_kind() != kind {
                return Err(Refusal::InvalidCommand("a wait names its dependency"));
            }
            run::add_wait(tx, dependency);
        }
        // A question found while the run's work is checked has no live request to answer; a
        // correction releases it.
        BlockKind::WorkerQuestion if reference.is_none() => tx.require_phase(Phase::Checking)?,
        BlockKind::OwnerDecision
        | BlockKind::LimitReached
        | BlockKind::GrantMissing
        | BlockKind::SetupMissing
        | BlockKind::HostUnreachable
        | BlockKind::Capacity => {}
        // Each has its own command: pause, the send results, the worker's question, the verdict.
        BlockKind::OwnerPause
        | BlockKind::UnknownSend
        | BlockKind::WorkerQuestion
        | BlockKind::ObjectionWindow => {
            return Err(Refusal::InvalidCommand("block has its own command"));
        }
    }
    // A goal the owner has to decide about has no claim running towards done.
    if kind == BlockKind::OwnerDecision {
        tx.close(BlockKind::ObjectionWindow);
    }
    tx.open(kind, reference.cloned());
    Ok(())
}

pub(super) fn close_block(
    tx: &mut Tx,
    kind: BlockKind,
    reference: Option<&BlockRef>,
) -> Result<(), Refusal> {
    let allowed = match kind {
        BlockKind::HostUnreachable | BlockKind::Capacity | BlockKind::CheckerUnavailable => true,
        BlockKind::OwnerDecision => reference == Some(&BlockRef::RemoteHostUnmapped),
        BlockKind::OwnerPause
        | BlockKind::CeilingPause
        | BlockKind::UnknownSend
        | BlockKind::WorkerQuestion
        | BlockKind::LimitReached
        | BlockKind::GrantMissing
        | BlockKind::RunFailed
        | BlockKind::SetupMissing
        | BlockKind::ChildGoal
        | BlockKind::ExternalEvent
        | BlockKind::ObjectionWindow => false,
    };
    let matches = |b: &crate::model::Block| b.kind == kind && b.reference.as_ref() == reference;
    if !allowed || !tx.work.blocks.iter().any(matches) {
        return Err(Refusal::InvalidCommand("block cannot be closed this way"));
    }
    tx.close_where(matches);
    Ok(())
}

pub(super) fn correct(tx: &mut Tx, revision: u64, text: &str) -> Result<(), Refusal> {
    seen(tx, revision)?;
    let revision = revision + 1;
    tx.emit(Effect::Revision(revision));
    tx.emit(Effect::RequestRevision(revision));
    tx.queue_new(text);
    tx.close_where(|b| match b.kind {
        BlockKind::CheckerUnavailable | BlockKind::ObjectionWindow => true,
        BlockKind::WorkerQuestion => b.reference.is_none(),
        BlockKind::OwnerDecision => matches!(
            b.reference,
            Some(BlockRef::NothingToSend | BlockRef::InstructionTooLong)
        ),
        _ => false,
    });
    if tx.work.phase == Phase::Checking {
        tx.enter(Phase::Queued);
    }
    Ok(())
}

/// An owner retry gives one more round of the same size.
fn reset_tries(tx: &mut Tx) {
    tx.emit(Effect::Counters {
        refusals: 0,
        rework: 0,
        setup_retries: 0,
    });
    tx.emit(Effect::RetryNotBefore(None));
}

pub(super) fn retry(tx: &mut Tx, revision: u64, grant_present: bool) -> Result<(), Refusal> {
    seen(tx, revision)?;
    if !matches!(tx.work.phase, Phase::Queued | Phase::Checking) {
        return Err(Refusal::InvalidPhase(tx.work.phase));
    }
    let retryable = |kind| {
        matches!(
            kind,
            BlockKind::RunFailed
                | BlockKind::SetupMissing
                | BlockKind::LimitReached
                | BlockKind::CheckerUnavailable
                | BlockKind::GrantMissing
        )
    };
    if !tx.work.blocks.iter().any(|b| retryable(b.kind)) {
        return Err(Refusal::NotRetryable);
    }
    if tx.work.has_block(BlockKind::GrantMissing) && !grant_present {
        return Err(Refusal::GrantMissing);
    }
    // Anything but the checker's own trouble means the work runs again.
    let again = tx
        .work
        .blocks
        .iter()
        .any(|b| retryable(b.kind) && b.kind != BlockKind::CheckerUnavailable);
    if again {
        may_run_again(tx)?;
    }
    tx.close_where(|b| retryable(b.kind));
    reset_tries(tx);
    if tx.work.phase == Phase::Checking {
        if again {
            run_again(tx);
        } else {
            tx.enter(Phase::Checking);
        }
    }
    Ok(())
}

/// Checked work is not queued again while the owner still has to say whether a correction
/// arrived.
fn may_run_again(tx: &Tx) -> Result<(), Refusal> {
    if tx.work.phase == Phase::Checking && tx.work.has_block(BlockKind::UnknownSend) {
        Err(Refusal::Blocked)
    } else {
        Ok(())
    }
}

fn run_again(tx: &mut Tx) {
    tx.close(BlockKind::CheckerUnavailable);
    tx.close(BlockKind::ObjectionWindow);
    tx.enter(Phase::Queued);
}

pub(super) fn clock_retry(tx: &mut Tx) -> Result<(), Refusal> {
    if !matches!(tx.work.phase, Phase::Queued | Phase::Checking) {
        return Err(Refusal::InvalidPhase(tx.work.phase));
    }
    let due = tx.work.blocks.iter().any(|b| {
        b.kind == BlockKind::SetupMissing && b.escalate_at_ms.is_some_and(|t| t <= tx.now)
    });
    if !due || tx.work.setup_retries >= limits::SETUP_MISSING_MAX_RETRIES {
        return Err(Refusal::NotRetryable);
    }
    may_run_again(tx)?;
    tx.emit(Effect::Counters {
        refusals: tx.work.refusals,
        rework: tx.work.rework,
        setup_retries: tx.work.setup_retries + 1,
    });
    tx.close(BlockKind::SetupMissing);
    if tx.work.phase == Phase::Checking {
        run_again(tx);
    }
    Ok(())
}

pub(super) fn approve(tx: &mut Tx, revision: u64, grant_present: bool) -> Result<(), Refusal> {
    seen(tx, revision)?;
    if tx.work.has_block(BlockKind::GrantMissing) && !grant_present {
        return Err(Refusal::GrantMissing);
    }
    let approvable = |b: &crate::model::Block| match b.kind {
        BlockKind::OwnerDecision => !matches!(
            b.reference,
            Some(
                BlockRef::RemoteHostUnmapped
                    | BlockRef::NothingToSend
                    | BlockRef::InstructionTooLong
            )
        ),
        BlockKind::GrantMissing | BlockKind::RunFailed => true,
        _ => false,
    };
    if !tx.work.blocks.iter().any(approvable) {
        return Err(Refusal::NotApprovable);
    }
    let decisions: Vec<Option<BlockRef>> = tx
        .work
        .blocks
        .iter()
        .filter(|b| b.kind == BlockKind::OwnerDecision && is_admission_hold(b.reference.as_ref()))
        .map(|b| b.reference.clone())
        .collect();
    let retried = tx.work.has_block(BlockKind::RunFailed);
    tx.close_where(approvable);
    if retried {
        reset_tries(tx);
    }
    // A plan held as a whole releases the same hold of its open parts.
    for goal_id in tx.work.parts.clone() {
        for reference in &decisions {
            tx.emit(Effect::ReleasePartHold {
                goal_id: goal_id.clone(),
                reference: reference.clone(),
            });
        }
    }
    Ok(())
}

/// The plan's approval reaching one part. A part without that hold is left as it is.
pub(super) fn release_part_hold(tx: &mut Tx, reference: Option<&BlockRef>) -> Result<(), Refusal> {
    if !is_admission_hold(reference) {
        return Err(Refusal::NotApprovable);
    }
    tx.close_where(|b| b.kind == BlockKind::OwnerDecision && b.reference.as_ref() == reference);
    Ok(())
}

pub(super) fn answer(
    tx: &mut Tx,
    revision: u64,
    request: RequestId,
    text: &str,
) -> Result<(), Refusal> {
    seen(tx, revision)?;
    let reference = Some(BlockRef::Request(request));
    if !tx.work.blocks.iter().any(|b| b.reference == reference) {
        return Err(Refusal::InvalidCommand(
            "no live question from that request",
        ));
    }
    tx.close_where(|b| b.reference == reference);
    tx.emit(Effect::Answer {
        request,
        text: text.to_owned(),
    });
    Ok(())
}

pub(super) fn resolve_send(
    tx: &mut Tx,
    revision: u64,
    resolution: SendResolution,
) -> Result<(), Refusal> {
    seen(tx, revision)?;
    let uncertain = tx
        .work
        .attempt()
        .filter(|d| d.state == DispatchState::Uncertain)
        .cloned();
    let (true, Some(d)) = (tx.work.has_block(BlockKind::UnknownSend), uncertain) else {
        return Err(Refusal::InvalidCommand("unknown_send is not open"));
    };
    let run = tx.work.run.clone();
    // Delivery can only be confirmed when there is a worker session to grade.
    let worker = match (resolution, d.run_id.as_deref()) {
        (SendResolution::Delivered, Some(run_id)) => Some((run_id, tx.session()?)),
        (SendResolution::Delivered, None) => return Err(Refusal::NoWorkerSession),
        (SendResolution::Resend, _) => None,
    };
    tx.close(BlockKind::UnknownSend);
    match resolution {
        SendResolution::Resend => {
            // The worker may have been typed to, so it is stopped and the claim taken back while
            // its generation still names it.
            if !tx.work.is_observed() {
                tx.revoke_claim();
                tx.stop_worker();
            }
            if let Some(run) = run {
                tx.close_live_question();
                tx.emit(Effect::EndRun {
                    run_id: run.run_id,
                    end: RunEnd::Interrupted(None),
                });
            }
            // A receipt of the old attempt is refused from here on.
            tx.emit(Effect::Generation(tx.work.generation + 1));
            // There is nothing left for the checker to judge.
            tx.close(BlockKind::CheckerUnavailable);
            tx.enter(Phase::Queued);
            tx.requeue_attempt(DispatchEnd::Superseded);
        }
        SendResolution::Delivered => {
            tx.sent();
            let Some((run_id, session)) = worker else {
                return Ok(());
            };
            // A run that has not ended is still working, so it is watched like a started one.
            if let Some(run) = run {
                tx.start_dispatch(d.request, run_id)?;
                if run.state == RunPhase::Queued {
                    tx.emit(Effect::StartRun { run_id: run.run_id });
                }
                // A pause already stopped this worker when the send became unknown or later.
                if tx.work.phase == Phase::Sending {
                    tx.enter(Phase::Running);
                }
                return Ok(());
            }
            let run_id = run_id.to_owned();
            tx.close_dispatch(d.request, DispatchEnd::Settled { run_id, session });
            if matches!(tx.work.phase, Phase::Sending | Phase::Running) {
                tx.enter_after_attempt(false);
            }
        }
    }
    Ok(())
}

pub(super) fn cancel(
    tx: &mut Tx,
    revision: u64,
    cause: CancelCause,
    cancelled_with: &[String],
) -> Result<(), Refusal> {
    seen(tx, revision)?;
    tx.emit(Effect::CancelCause(cause));
    // A claim may already be typed, so the worker is stopped as well as the claim revoked.
    if !tx.work.is_observed() && matches!(tx.work.phase, Phase::Sending | Phase::Running) {
        if tx.work.phase == Phase::Sending {
            tx.revoke_claim();
        }
        tx.stop_worker();
    }
    if let Some(run_id) = tx.work.run.as_ref().map(|r| r.run_id.clone()) {
        tx.emit(Effect::EndRun {
            run_id,
            end: RunEnd::Interrupted(None),
        });
    }
    for request in tx
        .work
        .dispatches
        .iter()
        .map(|d| d.request)
        .collect::<Vec<_>>()
    {
        tx.close_dispatch(request, DispatchEnd::Superseded);
    }
    for id in tx.work.waits.iter().map(|w| w.id).collect::<Vec<_>>() {
        tx.emit(Effect::CancelWait { id });
    }
    tx.close_where(|_| true);
    let parts = tx.work.parts.clone();
    for goal_id in parts.clone() {
        tx.emit(Effect::CancelPart { goal_id });
    }
    tx.emit(Effect::GoalEnded {
        failed: true,
        // None of the goals cancelled here is told that this one ended.
        except: cancelled_with.iter().cloned().chain(parts).collect(),
    });
    tx.enter(Phase::Cancelled);
    Ok(())
}
