//! One transaction per command. The store loads the work inside the write transaction, lets
//! [`decide`] judge it and writes the effects in order; it decides nothing itself. Nothing is
//! announced or typed here: [`Applied`] tells the caller what to do after its commit.

mod admit;
mod cascade;
mod codec;
mod load;
mod read;
mod write;

use std::collections::BTreeSet;

use ferryx_hub_core::storage::WriteTx;
use ferryx_hub_core::supervisor::delivery::Revocations;
use ferryx_hub_core::supervisor::SupervisorError;
use sqlx::{Connection, SqliteConnection, SqlitePool};
use thiserror::Error;

pub use admit::{admit_in, admit_part_in, replayed, NewGoal};
pub use load::load;
pub use read::{in_flight, open_blocks, overdue, runnable, InFlight, Overdue};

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
    let mut tx = pool.begin_write().await?;
    let applied = apply_in(&mut tx, context, goal_id, command).await?;
    tx.commit().await?;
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
