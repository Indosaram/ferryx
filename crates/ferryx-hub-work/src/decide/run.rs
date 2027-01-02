//! What a live run, a handed-over session or a dependency reports.

use super::Tx;
use crate::effect::{DispatchMark, Effect};
use crate::model::{
    Attempt, BlockKind, BlockRef, Dependency, DependencyState, DispatchEnd, DispatchState, Phase,
    Refusal, RequestId, Run, RunEnd, RunOutcome, Wait, WaitRequest,
};

/// The live run the result names, by the run's id, the generation and one of its requests.
fn live<'a>(tx: &'a Tx, attempt: &Attempt) -> Result<&'a Run, Refusal> {
    tx.require_phase(Phase::Running)?;
    tx.work
        .run
        .as_ref()
        .filter(|run| {
            run.run_id == attempt.run_id
                && attempt.generation == tx.work.generation
                && run.requests.contains(&attempt.request)
        })
        .ok_or(Refusal::Stale)
}

pub(super) fn asked(tx: &mut Tx, attempt: &Attempt, detail: Option<&str>) -> Result<(), Refusal> {
    live(tx, attempt)?;
    let reference = Some(BlockRef::Request(attempt.request));
    tx.open(BlockKind::WorkerQuestion, reference.clone());
    if let Some(detail) = detail {
        tx.explain(BlockKind::WorkerQuestion, reference.as_ref(), detail);
    }
    Ok(())
}

pub(super) fn ended(
    tx: &mut Tx,
    attempt: &Attempt,
    outcome: &RunOutcome,
    usage: Option<u64>,
) -> Result<(), Refusal> {
    live(tx, attempt)?;
    let end = match outcome {
        RunOutcome::Ok { response, .. } => RunEnd::Succeeded {
            response: Some(response.clone()),
        },
        RunOutcome::Failed { failure, .. } => RunEnd::Failed(failure.clone()),
        RunOutcome::Interrupted { failure } | RunOutcome::Limited { failure, .. } => {
            RunEnd::Interrupted(Some(failure.clone()))
        }
        RunOutcome::Unknown { .. } => RunEnd::Unknown,
    };
    tx.close_live_question();
    tx.emit(Effect::RecordUsage {
        request: attempt.request,
        tokens: usage,
    });
    tx.emit(Effect::EndRun {
        run_id: attempt.run_id.clone(),
        end,
    });
    let current = tx.work.attempt().cloned();
    match outcome {
        RunOutcome::Ok { waits, .. } => {
            let mut undelivered = false;
            if let Some(d) = current {
                match d.state {
                    // The run succeeded, so only the correction is still owed.
                    DispatchState::Claimed => {
                        tx.emit(Effect::ForgetEarlier { request: d.request });
                        undelivered = true;
                    }
                    DispatchState::Started => {
                        let end = tx.settled(&attempt.run_id)?;
                        tx.close_dispatch(d.request, end);
                    }
                    // The owner still has to say whether it arrived.
                    DispatchState::Uncertain => {
                        tx.emit(Effect::ForgetEarlier { request: d.request });
                    }
                    DispatchState::Ready => {}
                }
            }
            tx.enter_after_attempt(undelivered);
            if undelivered {
                tx.requeue_attempt(DispatchEnd::Released);
            }
            for wait in waits {
                open_wait(tx, wait);
            }
        }
        RunOutcome::Failed {
            no_harness_left, ..
        } => {
            requeue_after_end(tx, &attempt.run_id)?;
            if *no_harness_left {
                tx.open(BlockKind::RunFailed, None);
            }
        }
        RunOutcome::Interrupted { .. } => requeue_after_end(tx, &attempt.run_id)?,
        RunOutcome::Limited { retry_at_ms, .. } => {
            requeue_after_end(tx, &attempt.run_id)?;
            tx.emit(Effect::RetryNotBefore(Some(*retry_at_ms)));
        }
        RunOutcome::Unknown { code } => {
            if let Some(d) = current.filter(|d| d.state != DispatchState::Uncertain) {
                tx.emit(Effect::SetDispatch {
                    request: d.request,
                    to: DispatchMark::Uncertain { code: code.clone() },
                });
            }
            tx.open(BlockKind::UnknownSend, None);
            tx.explain(BlockKind::UnknownSend, None, code);
        }
    }
    Ok(())
}

/// A failed or stopped run: the next attempt carries everything, so nothing is left to ask.
fn requeue_after_end(tx: &mut Tx, run_id: &str) -> Result<(), Refusal> {
    tx.close(BlockKind::UnknownSend);
    tx.enter(Phase::Queued);
    let end = match tx.work.attempt().map(|d| d.state) {
        Some(DispatchState::Started) => tx.settled(run_id)?,
        _ => DispatchEnd::Released,
    };
    tx.requeue_attempt(end);
    Ok(())
}

fn open_wait(tx: &mut Tx, wait: &WaitRequest) {
    match wait {
        // A correction that waits is the answer.
        WaitRequest::WorkerBlocked => {
            if tx.work.phase == Phase::Checking {
                tx.open(BlockKind::WorkerQuestion, None);
            }
        }
        WaitRequest::Dependency(dependency, DependencyState::Impossible(why)) => {
            let (Dependency::Child(goal) | Dependency::Event(goal)) = dependency;
            tx.open(
                BlockKind::OwnerDecision,
                Some(BlockRef::ImpossibleWait {
                    why: *why,
                    goal: goal.clone(),
                }),
            );
        }
        WaitRequest::Dependency(dependency, state) => {
            add_wait(tx, dependency);
            match state {
                DependencyState::Pending => tx.open(
                    dependency.block_kind(),
                    Some(BlockRef::Dependency(dependency.clone())),
                ),
                DependencyState::Finished => settle_dependency(tx, dependency, false),
                DependencyState::Failed => settle_dependency(tx, dependency, true),
                DependencyState::Impossible(_) => {}
            }
        }
    }
}

pub(super) fn add_wait(tx: &mut Tx, dependency: &Dependency) {
    tx.emit(Effect::OpenWait(Wait {
        id: tx.work.next_wait_id,
        dependency: dependency.clone(),
    }));
}

/// Closes the block of an ended dependency and settles every wait on it.
fn settle_dependency(tx: &mut Tx, dependency: &Dependency, failed: bool) {
    let reference = Some(BlockRef::Dependency(dependency.clone()));
    tx.close_where(|b| b.reference == reference);
    let waits: Vec<u64> = tx
        .work
        .waits
        .iter()
        .filter(|w| w.dependency == *dependency)
        .map(|w| w.id)
        .collect();
    for id in waits {
        tx.emit(Effect::SettleWait { id, failed });
    }
    if failed {
        let (id, named) = match dependency {
            Dependency::Child(id) => (id, format!("DEPENDENCY_FAILED: child goal {id}")),
            Dependency::Event(id) => (id, format!("DEPENDENCY_FAILED: event {id}")),
        };
        let reference = Some(BlockRef::DependencyFailed(Some(id.clone())));
        tx.open(BlockKind::OwnerDecision, reference.clone());
        tx.explain(BlockKind::OwnerDecision, reference.as_ref(), &named);
    }
}

pub(super) fn dependency_ended(
    tx: &mut Tx,
    dependency: &Dependency,
    failed: bool,
) -> Result<(), Refusal> {
    let reference = Some(BlockRef::Dependency(dependency.clone()));
    if !tx.work.waits.iter().any(|w| w.dependency == *dependency)
        && !tx.work.blocks.iter().any(|b| b.reference == reference)
    {
        return Err(Refusal::InvalidCommand("nothing waits for it"));
    }
    settle_dependency(tx, dependency, failed);
    Ok(())
}

pub(super) fn observed_ended(
    tx: &mut Tx,
    request: RequestId,
    generation: u64,
    pane_gone: bool,
) -> Result<(), Refusal> {
    tx.require_phase(Phase::Running)?;
    let bound = tx.work.binding.as_ref().filter(|b| b.observed);
    if bound.map(|b| b.request) != Some(request) || generation != tx.work.generation {
        return Err(Refusal::Stale);
    }
    tx.enter_after_attempt(false);
    if pane_gone && tx.work.phase == Phase::Checking {
        tx.open(BlockKind::OwnerDecision, Some(BlockRef::ObservedEnded));
    }
    Ok(())
}
