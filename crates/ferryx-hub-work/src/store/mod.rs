//! One transaction per command. The store loads the work inside the write transaction, lets
//! [`decide`] judge it and writes the effects in order; it decides nothing itself. Nothing is
//! announced or typed here: [`Applied`] tells the caller what to do after its commit.

mod admit;
mod cascade;
mod codec;
mod load;
mod notice;
pub mod pane;
mod read;
mod side_run;
mod write;

use std::collections::BTreeSet;

use ferryx_hub_core::storage::WriteTx;
use ferryx_hub_core::supervisor::delivery::Revocations;
use ferryx_hub_core::supervisor::SupervisorError;
use sqlx::{Connection, SqliteConnection, SqlitePool};
use thiserror::Error;

pub use admit::{admit_in, admit_part_in, replayed, NewGoal};
pub use load::load;
pub use notice::{
    accept_in, due_notices, next_due, notice_failed, tell_in, Acceptance, DueNotice, Subject,
};
pub use read::{
    broken_rules, cancel_cause, in_flight, open_blocks, overdue, runnable, shown_blocks, InFlight,
    Overdue, RuleBreak,
};
pub use side_run::{end_side_run, open_side_run};
pub use write::stop_owed;

use self::cascade::Run;
use crate::{
    Attempt, BlockKind, BlockRef, Command, Effect, NotSentReason, Refusal, RequestId, Work,
};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[error(transparent)]
    Supervisor(#[from] SupervisorError),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
}

impl From<StoreError> for SupervisorError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Refused(refusal) => Self::Invalid(refusal.to_string()),
            StoreError::Supervisor(error) => error,
            StoreError::Sql(error) => Self::Sql(error),
        }
    }
}

/// What the store is given besides the command.
#[derive(Clone, Copy)]
pub struct Context<'a> {
    /// The typing fence of the running hub generation.
    pub revocations: &'a Revocations,
    pub now_ms: i64,
    /// Delivery mode and commit of finished work that is to be delivered; the store cannot
    /// read the worker's tree.
    pub delivery: Option<(&'a str, &'a str)>,
}

/// What a committed command changed and what is left to do outside the database.
#[derive(Debug, Default)]
pub struct Applied {
    /// Every goal a command changed, as it is now. The goal named by the caller comes first.
    pub goals: Vec<Work>,
    /// Workers to ask to stop, by goal.
    pub stop_workers: Vec<(String, Attempt)>,
    /// Answers to hand to the live run that asked, by goal.
    pub answers: Vec<(String, RequestId, String)>,
}

impl Applied {
    fn keep(&mut self, work: Work) {
        match self.goals.iter_mut().find(|w| w.goal_id == work.goal_id) {
            Some(known) => *known = work,
            None => self.goals.push(work),
        }
    }
}

/// Applies one command in its own transaction.
///
/// # Errors
/// [`StoreError`]; nothing is written then.
pub async fn apply(
    pool: &SqlitePool,
    context: &Context<'_>,
    goal_id: &str,
    command: Command,
) -> Result<Applied, StoreError> {
    let name = command.name();
    let mut tx = pool.begin_write().await?;
    let applied = apply_in(&mut tx, context, goal_id, command).await?;
    tx.commit().await?;
    crate::crash_point::reached(name, crate::crash_point::At::Committed);
    Ok(applied)
}

/// Applies one command inside the caller's write transaction (`BEGIN IMMEDIATE`), all of it
/// or none of it.
///
/// # Errors
/// [`StoreError`]; the caller's transaction is as it was.
pub async fn apply_in(
    conn: &mut SqliteConnection,
    context: &Context<'_>,
    goal_id: &str,
    command: Command,
) -> Result<Applied, StoreError> {
    let mut savepoint = conn.begin().await?;
    let mut run = Run {
        conn: &mut savepoint,
        context,
        applied: Applied::default(),
        cancelling: BTreeSet::new(),
        cancelled: BTreeSet::new(),
    };
    if matches!(command, Command::Claim { .. }) && write::stop_owed(run.conn, goal_id).await? {
        return Err(Refusal::Blocked.into());
    }
    run.command(goal_id.to_owned(), command).await?;
    let applied = run.applied;
    savepoint.commit().await?;
    Ok(applied)
}

/// Lease loss only undoes this hub's own claim and host mapping runs without a holder; every
/// other command needs the supervisor lease.
fn require_holder(goal_id: &str, command: &Command) -> Result<(), SupervisorError> {
    let exempt = matches!(
        command,
        Command::NotSent {
            reason: NotSentReason::LeaseLost,
            ..
        } | Command::OpenBlock {
            kind: BlockKind::OwnerDecision,
            reference: Some(BlockRef::RemoteHostUnmapped),
            ..
        } | Command::CloseBlock {
            kind: BlockKind::OwnerDecision,
            reference: Some(BlockRef::RemoteHostUnmapped),
        }
    );
    if exempt || ferryx_hub_core::holder::is_holder_now() {
        Ok(())
    } else {
        Err(SupervisorError::Standby {
            goal_id: goal_id.to_owned(),
        })
    }
}

/// Writes a test's own effects the way a command's are written.
#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn write_effects(
    conn: &mut SqliteConnection,
    context: &Context<'_>,
    next: &Work,
    effects: &[Effect],
) -> Result<(), StoreError> {
    for effect in effects {
        write::effect(conn, context, next, effect).await?;
    }
    write::describe(conn, next).await?;
    Ok(())
}

/// Drops the notice the upgrade left for a goal while it is unsent: a newer block's own notice
/// tells the owner instead.
///
/// # Errors
/// Storage errors.
pub async fn drop_unsent_upgrade_notice(
    conn: &mut sqlx::SqliteConnection,
    goal_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM work_outbox WHERE notice_key = 'upgrade:' || ? AND accepted_at_ms IS NULL",
    )
    .bind(goal_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Marks as accepted every notice the database at `previous` had already delivered, so a copy
/// that replaces it does not send them again.
///
/// # Errors
/// Storage errors.
pub async fn keep_accepted_notices(
    pool: &sqlx::SqlitePool,
    previous: &str,
) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    sqlx::query("ATTACH DATABASE ? AS previous")
        .bind(previous)
        .execute(&mut *conn)
        .await?;
    let kept = async {
        let converted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM previous.sqlite_master WHERE name = 'work_outbox')",
        )
        .fetch_one(&mut *conn)
        .await?;
        if converted {
            sqlx::query(
                "UPDATE work_outbox SET accepted_at_ms =
                    (SELECT p.accepted_at_ms FROM previous.work_outbox p
                      WHERE p.notice_key = work_outbox.notice_key)
                  WHERE accepted_at_ms IS NULL AND notice_key IN
                    (SELECT notice_key FROM previous.work_outbox WHERE accepted_at_ms IS NOT NULL)",
            )
            .execute(&mut *conn)
            .await?;
        }
        Ok(())
    }
    .await;
    sqlx::query("DETACH DATABASE previous")
        .execute(&mut *conn)
        .await?;
    kept
}
