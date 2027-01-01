//! Admission, sending and steering.

use super::{is_live, Tx};
use crate::effect::{DispatchMark, Effect};
use crate::limits;
use crate::model::{
    Attempt, Binding, BlockKind, BlockRef, Dispatch, DispatchEnd, DispatchState, NotSentReason,
    Phase, Refusal, RunEnd, TextSource,
};

pub(super) fn admit(
    tx: &mut Tx,
    instruction: &str,
    (observed, chosen): (Option<&str>, Option<&str>),
    blocks: &[(BlockKind, Option<BlockRef>)],
) -> Result<(), Refusal> {
    let admissible = |kind: BlockKind| match kind {
        BlockKind::OwnerDecision
        | BlockKind::GrantMissing
        | BlockKind::SetupMissing
        | BlockKind::LimitReached
        | BlockKind::HostUnreachable
        | BlockKind::Capacity => true,
        BlockKind::OwnerPause
        | BlockKind::CeilingPause
        | BlockKind::UnknownSend
        | BlockKind::WorkerQuestion
        | BlockKind::RunFailed
        | BlockKind::ChildGoal
        | BlockKind::ExternalEvent
        | BlockKind::CheckerUnavailable
        | BlockKind::ObjectionWindow => false,
    };
    if !blocks.iter().all(|(kind, _)| admissible(*kind)) {
        return Err(Refusal::InvalidCommand("not an admission block"));
    }
    tx.emit(Effect::Revision(1));
    tx.emit(Effect::RequestRevision(1));
    let request = tx.create_dispatch(vec![TextSource::New(instruction.to_owned())]);
    if let Some(session) = observed {
        tx.close_dispatch(request, DispatchEnd::Superseded);
        tx.emit(Effect::Bind(Binding {
            session: session.to_owned(),
            request,
            observed: true,
        }));
        tx.emit(Effect::AttemptRevision(1));
        tx.emit(Effect::EverSent);
        tx.enter(Phase::Running);
    } else if let Some(session) = chosen {
        tx.emit(Effect::Chosen(Binding {
            session: session.to_owned(),
            request,
            observed: false,
        }));
    }
    for (kind, reference) in blocks {
        tx.open(*kind, reference.clone());
    }
    Ok(())
}

pub(super) fn claim(
    tx: &mut Tx,
    run_id: &str,
    harness_id: &str,
    account_id: &str,
) -> Result<(), Refusal> {
    // Another claim won: its attempt is in flight.
    if tx.work.attempt().is_some() {
        return Err(Refusal::Stale);
    }
    tx.require_phase(Phase::Queued)?;
    if !tx.work.blocks.is_empty() || tx.work.retry_not_before_ms.is_some_and(|t| t > tx.now) {
        return Err(Refusal::Blocked);
    }
    let request = tx
        .work
        .ready()
        .filter(|d| d.request.revision == tx.work.request_revision)
        .map(|d| d.request)
        .ok_or(Refusal::InvalidCommand("no claimable ready dispatch"))?;
    // A new run has reported no session yet.
    // The pane the owner chose is kept until a dispatch has reached one.
    if tx
        .work
        .binding
        .as_ref()
        .is_some_and(|b| b.observed || tx.work.ever_sent)
    {
        tx.emit(Effect::Unbind);
    }
    tx.emit(Effect::ClaimDispatch {
        request,
        run_id: run_id.to_owned(),
        generation: tx.work.generation,
        earlier: Vec::new(),
    });
    tx.emit(Effect::OpenRun {
        run_id: run_id.to_owned(),
        request,
        harness_id: harness_id.to_owned(),
        account_id: account_id.to_owned(),
        attempt: tx.work.run_attempts.saturating_add(1),
    });
    tx.emit(Effect::AttemptRevision(tx.work.request_revision));
    tx.emit(Effect::RetryNotBefore(None));
    tx.enter(Phase::Sending);
    Ok(())
}

/// The attempt in flight, when the result names exactly it.
fn current<'a>(tx: &'a Tx, attempt: &Attempt) -> Result<&'a Dispatch, Refusal> {
    tx.work
        .attempt()
        .filter(|d| {
            d.request == attempt.request
                && d.generation == attempt.generation
                && d.run_id.as_deref() == Some(attempt.run_id.as_str())
        })
        .ok_or(Refusal::Stale)
}

fn sending(tx: &Tx, attempt: &Attempt) -> Result<DispatchState, Refusal> {
    tx.require_phase(Phase::Sending)?;
    Ok(current(tx, attempt)?.state)
}

pub(super) fn not_sent(
    tx: &mut Tx,
    attempt: &Attempt,
    reason: NotSentReason,
) -> Result<(), Refusal> {
    if !is_live(sending(tx, attempt)?) {
        return Err(Refusal::Stale);
    }
    // Proof it was never typed also answers an open question about its delivery.
    tx.close(BlockKind::UnknownSend);
    tx.emit(Effect::EndRun {
        run_id: attempt.run_id.clone(),
        end: RunEnd::Interrupted(None),
    });
    tx.enter(Phase::Queued);
    tx.requeue_attempt(DispatchEnd::Released);
    if reason == NotSentReason::Refused {
        let refusals = tx.work.refusals.saturating_add(1);
        tx.emit(Effect::Counters {
            refusals,
            rework: tx.work.rework,
            setup_retries: tx.work.setup_retries,
        });
        tx.emit(Effect::RetryNotBefore(Some(
            tx.now.saturating_add(limits::SEND_REFUSAL_BACKOFF_MS),
        )));
        if refusals > tx.work.max_send_refusals {
            tx.open(BlockKind::RunFailed, None);
        }
    }
    Ok(())
}

pub(super) fn started(tx: &mut Tx, attempt: &Attempt, session: &str) -> Result<(), Refusal> {
    if !is_live(sending(tx, attempt)?) {
        return Err(Refusal::Stale);
    }
    tx.close(BlockKind::UnknownSend);
    tx.emit(Effect::Bind(Binding {
        session: session.to_owned(),
        request: attempt.request,
        observed: false,
    }));
    tx.start_dispatch(attempt.request, &attempt.run_id)?;
    tx.emit(Effect::StartRun {
        run_id: attempt.run_id.clone(),
    });
    tx.emit(Effect::EverSent);
    tx.enter(Phase::Running);
    if tx.work.has_pause() {
        tx.stop_worker();
    }
    Ok(())
}

pub(super) fn send_unknown(tx: &mut Tx, attempt: &Attempt, code: &str) -> Result<(), Refusal> {
    if sending(tx, attempt)? != DispatchState::Claimed {
        return Err(Refusal::Stale);
    }
    tx.emit(Effect::SetDispatch {
        request: attempt.request,
        to: DispatchMark::Uncertain {
            code: code.to_owned(),
        },
    });
    tx.open(BlockKind::UnknownSend, None);
    tx.explain(BlockKind::UnknownSend, code);
    // It may have been typed, so an open pause reaches the worker too.
    if tx.work.has_pause() {
        tx.stop_worker();
    }
    Ok(())
}

/// Records a correction for the live run before it is typed.
pub(super) fn steer(tx: &mut Tx, harness_can_steer: bool) -> Result<(), Refusal> {
    tx.require_phase(Phase::Running)?;
    let work = &tx.work;
    if work.is_observed()
        || !harness_can_steer
        || work.attempt_revision >= work.request_revision
        || work.has_pause()
        || work.has_block(BlockKind::UnknownSend)
    {
        return Err(Refusal::InvalidCommand("cannot steer in current state"));
    }
    let (Some(old), Some(new), Some(run)) = (work.attempt(), work.ready(), work.run.as_ref())
    else {
        return Err(Refusal::InvalidCommand("no live run or no correction"));
    };
    if old.state != DispatchState::Started {
        return Err(Refusal::InvalidCommand("an earlier steer is undelivered"));
    }
    let mut earlier = old.earlier.clone();
    earlier.push(old.request);
    let (old, new, run_id) = (old.request, new.request, run.run_id.clone());
    tx.close_dispatch(old, DispatchEnd::Superseded);
    tx.emit(Effect::ClaimDispatch {
        request: new,
        run_id: run_id.clone(),
        generation: tx.work.generation,
        earlier,
    });
    tx.emit(Effect::JoinRun {
        run_id,
        request: new,
    });
    tx.emit(Effect::AttemptRevision(tx.work.request_revision));
    Ok(())
}

/// The claimed correction of a live run, when the result names exactly it.
fn steering(tx: &Tx, attempt: &Attempt) -> Result<(), Refusal> {
    tx.require_phase(Phase::Running)?;
    let d = current(tx, attempt)?;
    if d.state == DispatchState::Claimed && !d.earlier.is_empty() {
        Ok(())
    } else {
        Err(Refusal::Stale)
    }
}

pub(super) fn steered(tx: &mut Tx, attempt: &Attempt) -> Result<(), Refusal> {
    steering(tx, attempt)?;
    tx.start_dispatch(attempt.request, &attempt.run_id)
}

pub(super) fn steer_unknown(tx: &mut Tx, attempt: &Attempt, code: &str) -> Result<(), Refusal> {
    steering(tx, attempt)?;
    tx.emit(Effect::SetDispatch {
        request: attempt.request,
        to: DispatchMark::Uncertain {
            code: code.to_owned(),
        },
    });
    tx.open(BlockKind::UnknownSend, None);
    Ok(())
}

pub(super) fn steer_refused(tx: &mut Tx, attempt: &Attempt) -> Result<(), Refusal> {
    steering(tx, attempt)?;
    tx.emit(Effect::EndRun {
        run_id: attempt.run_id.clone(),
        end: RunEnd::Interrupted(None),
    });
    tx.enter(Phase::Queued);
    tx.requeue_attempt(DispatchEnd::Released);
    Ok(())
}
