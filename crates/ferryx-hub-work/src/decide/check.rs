//! Verdicts, the objection window and the watchdog.

use super::Tx;
use crate::effect::Effect;
use crate::limits;
use crate::model::{BlockKind, Evidence, NoticeKind, Phase, Refusal, Releaser};

/// A verdict is about the latest request, and the attempt it judges carried it.
fn current(tx: &Tx, request_revision: u64) -> Result<(), Refusal> {
    tx.require_phase(Phase::Checking)?;
    if request_revision == tx.work.request_revision
        && tx.work.attempt_revision == tx.work.request_revision
    {
        Ok(())
    } else {
        Err(Refusal::Stale)
    }
}

pub(super) fn passed(tx: &mut Tx, request_revision: u64, evidence: &str) -> Result<(), Refusal> {
    current(tx, request_revision)?;
    if tx
        .work
        .blocks
        .iter()
        .any(|b| b.kind != BlockKind::CheckerUnavailable)
    {
        return Err(Refusal::Blocked);
    }
    tx.close(BlockKind::CheckerUnavailable);
    tx.emit(Effect::Evidence(Evidence {
        id: evidence.to_owned(),
        request_revision,
    }));
    if tx.work.parent.is_some() && limits::PLAN_PART_OBJECTION_WINDOW_MS == 0 {
        done(tx);
    } else {
        tx.open(BlockKind::ObjectionWindow, None);
        // The window is the only clock from here on.
        tx.emit(Effect::Deadline(None));
    }
    Ok(())
}

pub(super) fn failed(tx: &mut Tx, request_revision: u64, correction: &str) -> Result<(), Refusal> {
    current(tx, request_revision)?;
    let closable = |kind| {
        matches!(
            kind,
            BlockKind::CheckerUnavailable | BlockKind::ObjectionWindow
        )
    };
    if tx.work.blocks.iter().any(|b| !closable(b.kind)) {
        return Err(Refusal::Blocked);
    }
    tx.close_where(|b| closable(b.kind));
    tx.enter(Phase::Queued);
    tx.queue_new(correction);
    let rework = tx.work.rework.saturating_add(1);
    tx.emit(Effect::Counters {
        refusals: tx.work.refusals,
        rework,
        setup_retries: tx.work.setup_retries,
    });
    if rework > tx.work.max_rework {
        tx.open(BlockKind::LimitReached, None);
    }
    Ok(())
}

pub(super) fn finish(tx: &mut Tx, request_revision: u64) -> Result<(), Refusal> {
    current(tx, request_revision)?;
    let [window] = tx.work.blocks.as_slice() else {
        return Err(Refusal::Blocked);
    };
    if window.kind != BlockKind::ObjectionWindow {
        return Err(Refusal::Blocked);
    }
    if window.escalate_at_ms.is_none_or(|due| due > tx.now) {
        return Err(Refusal::InvalidCommand("objection window not yet due"));
    }
    if tx.work.evidence.as_ref().map(|e| e.request_revision) != Some(request_revision) {
        return Err(Refusal::Stale);
    }
    done(tx);
    Ok(())
}

fn done(tx: &mut Tx) {
    tx.close_where(|_| true);
    tx.enter(Phase::Done);
    tx.emit(Effect::RecordDelivery);
    tx.emit(Effect::GoalEnded {
        failed: false,
        except: Vec::new(),
    });
}

/// One limit notice for a block something else releases, then one reminder a day after the
/// owner was first told.
pub(super) fn overdue(tx: &mut Tx, block_id: u64) -> Result<(), Refusal> {
    let block = tx
        .work
        .blocks
        .iter()
        .find(|b| b.id == block_id)
        .ok_or(Refusal::Stale)?;
    let kind = block.kind;
    match block.told_at_ms {
        None => {
            let limited = kind.releaser() != Releaser::Owner && kind != BlockKind::ObjectionWindow;
            if !limited || block.escalate_at_ms.is_none_or(|due| due > tx.now) {
                return Err(Refusal::InvalidCommand("no limit has passed"));
            }
            tx.emit(Effect::BlockTold {
                id: block_id,
                at_ms: tx.now,
            });
            tx.notify(&format!("{block_id}:late"), NoticeKind::Late(kind));
        }
        Some(told) => {
            if block.reminded
                || told.saturating_add(limits::effective_ms(limits::REMINDER_DELAY_MS)) > tx.now
            {
                return Err(Refusal::InvalidCommand("no reminder is due"));
            }
            tx.emit(Effect::BlockReminded { id: block_id });
            tx.notify(&format!("{block_id}:reminder"), NoticeKind::Reminder(kind));
        }
    }
    Ok(())
}
