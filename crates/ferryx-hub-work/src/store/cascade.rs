//! The command in progress and the commands it causes on other goals, in one transaction.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;

use sqlx::SqliteConnection;

use super::{load, require_holder, write, Applied, Context, StoreError};
use crate::{
    decide, BlockRef, CancelCause, Change, Command, Dependency, DependencyState, Effect,
    ImpossibleWait, Refusal, RunOutcome, SendResolution, WaitRequest, Work,
};
use ferryx_hub_core::supervisor::{
    require_id, require_text, SupervisorError, MAX_BODY_CHARS, MAX_ID_CHARS,
};

const SHORTENED: &str = "\n[shortened]";

/// `text` with at least `excess` characters fewer; `None` when that would leave none of it.
fn shortened(text: &str, excess: usize) -> Option<String> {
    let keep = text
        .chars()
        .count()
        .checked_sub(excess + SHORTENED.len())
        .filter(|keep| *keep > 0)?;
    Some(text.chars().take(keep).chain(SHORTENED.chars()).collect())
}

type Step<'a> = Pin<Box<dyn Future<Output = Result<(), StoreError>> + Send + 'a>>;

/// The command in progress together with the commands it causes on other goals.
pub(super) struct Run<'a, 'c> {
    pub(super) conn: &'a mut SqliteConnection,
    pub(super) context: &'a Context<'c>,
    pub(super) applied: Applied,
    /// Goals of this transaction's cancel; none is cancelled twice.
    pub(super) cancelling: BTreeSet<String>,
    /// Goals this transaction has cancelled; they are told nothing about each other.
    pub(super) cancelled: BTreeSet<String>,
}

impl Run<'_, '_> {
    pub(super) fn command(&mut self, goal_id: String, mut command: Command) -> Step<'_> {
        Box::pin(async move {
            require_holder(&goal_id, &command)?;
            let work = load(self.conn, &goal_id).await?;
            self.complete(&work, &mut command).await?;
            self.execute(&work, &command).await?;
            // A wait opened on a child that already ended is settled at once.
            if let Command::OpenBlock {
                reference: Some(BlockRef::Dependency(Dependency::Child(child))),
                ..
            } = &command
            {
                if let Some(failed) = self.ended(child).await? {
                    let ended = Command::DependencyEnded {
                        dependency: Dependency::Child(child.clone()),
                        failed,
                    };
                    self.command(goal_id, ended).await?;
                }
            }
            Ok(())
        })
    }

    /// Writes what `decide` says about `work`, effect by effect.
    pub(super) async fn execute(
        &mut self,
        work: &Work,
        command: &Command,
    ) -> Result<(), StoreError> {
        let change = self.judge(work, command).await?;
        if change.effects.is_empty() {
            return Ok(());
        }
        let goal_id = work.goal_id.clone();
        if matches!(command, Command::Cancel { .. }) {
            self.cancelled.insert(goal_id.clone());
        }
        self.applied.keep(change.next.clone());
        let mark: i64 =
            sqlx::query_scalar("SELECT coalesce(max(seq), 0) FROM supervisor_state_events")
                .fetch_one(&mut *self.conn)
                .await?;
        for effect in &change.effects {
            match effect {
                Effect::CancelPart { goal_id: part } => {
                    let Command::Cancel { cause, .. } = command else {
                        return Err(Refusal::InvalidCommand("only a cancel cancels parts").into());
                    };
                    self.cancel_part(part, *cause).await?;
                }
                Effect::ReleasePartHold {
                    goal_id: part,
                    reference,
                } => {
                    let release = Command::ReleasePartHold {
                        reference: reference.clone(),
                    };
                    self.command(part.clone(), release).await?;
                }
                Effect::GoalEnded { failed, except } => {
                    self.goal_ended(&goal_id, *failed, except).await?;
                }
                Effect::StopWorker { attempt } => {
                    write::effect(self.conn, self.context, &change.next, effect).await?;
                    self.applied
                        .stop_workers
                        .push((goal_id.clone(), attempt.clone()));
                }
                Effect::Answer { request, text } => {
                    self.applied
                        .answers
                        .push((goal_id.clone(), *request, text.clone()));
                }
                other => write::effect(self.conn, self.context, &change.next, other).await?,
            }
        }
        write::describe(self.conn, &change.next).await?;
        write::touched(self.conn, &goal_id, self.context.now_ms).await?;
        self.one_state_event(&goal_id, mark).await?;
        Ok(())
    }

    /// What `decide` says about the command, told whether the instruction it would compose
    /// fits in one dispatch. The owner is refused; a worker's end is never refused.
    async fn judge(&mut self, work: &Work, command: &Command) -> Result<Change, StoreError> {
        let change = decide(work, command, self.context.now_ms)?;
        for effect in &change.effects {
            let Effect::CreateDispatch { compose, .. } = effect else {
                continue;
            };
            let text = write::composed(self.conn, &work.goal_id, compose).await?;
            let over = text.chars().count().saturating_sub(MAX_BODY_CHARS);
            if over == 0 {
                continue;
            }
            // A check finding is cut to what fits, so the worker hears of it.
            if let Command::CheckFailed {
                request_revision,
                correction,
            } = command
            {
                if let Some(correction) = shortened(correction.trim_end(), over) {
                    let shorter = Command::CheckFailed {
                        request_revision: *request_revision,
                        correction,
                    };
                    return Ok(decide(work, &shorter, self.context.now_ms)?);
                }
            }
            if matches!(
                command,
                Command::Correct { .. }
                    | Command::ResolveSend {
                        resolution: SendResolution::Resend,
                        ..
                    }
            ) {
                require_text("instruction", &text, MAX_BODY_CHARS)?;
            }
            let mut told = work.clone();
            told.instruction_too_long = true;
            let mut change = decide(&told, command, self.context.now_ms)?;
            change.next.instruction_too_long = false;
            return Ok(change);
        }
        Ok(change)
    }

    /// The triggers record every write that moved the state; a command is one move.
    async fn one_state_event(&mut self, goal_id: &str, mark: i64) -> Result<(), sqlx::Error> {
        const OWN: &str = "seq > ?1 AND goal_id = ?2 AND source = 'goal'";
        let (first, last, count): (Option<i64>, Option<i64>, i64) = sqlx::query_as(&format!(
            "SELECT min(seq), max(seq), count(*) FROM supervisor_state_events WHERE {OWN}"
        ))
        .bind(mark)
        .bind(goal_id)
        .fetch_one(&mut *self.conn)
        .await?;
        if count < 2 {
            return Ok(());
        }
        sqlx::query(
            "UPDATE supervisor_state_events
                SET (from_state, from_revision) =
                    (SELECT from_state, from_revision FROM supervisor_state_events WHERE seq = ?1)
              WHERE seq = ?2",
        )
        .bind(first)
        .bind(last)
        .execute(&mut *self.conn)
        .await?;
        // A command that ends where it began moved nothing.
        sqlx::query(&format!(
            "DELETE FROM supervisor_state_events WHERE {OWN}
               AND (seq <> ?3 OR (from_state IS to_state AND from_revision IS to_revision))"
        ))
        .bind(mark)
        .bind(goal_id)
        .bind(last)
        .execute(&mut *self.conn)
        .await?;
        Ok(())
    }

    /// Fills in what only the database knows, read inside this transaction: every goal a
    /// cancel reaches, and whether a child a run waits for has already ended.
    async fn complete(&mut self, work: &Work, command: &mut Command) -> Result<(), StoreError> {
        match command {
            Command::Cancel { cancelled_with, .. } => {
                if self.cancelling.is_empty() {
                    self.cancelling = self.plan_of(&work.goal_id).await?;
                }
                *cancelled_with = self
                    .cancelling
                    .iter()
                    .filter(|id| **id != work.goal_id)
                    .cloned()
                    .collect();
            }
            Command::RunEnded {
                outcome: RunOutcome::Ok { waits, .. },
                ..
            } => {
                for wait in waits {
                    if let WaitRequest::Dependency(Dependency::Event(key), state) = wait {
                        if require_id("event key", key, MAX_ID_CHARS).is_err() {
                            // Stored only to show the owner what was asked for.
                            *key = key.chars().take(MAX_ID_CHARS).collect();
                            *state = DependencyState::Impossible(ImpossibleWait::BadEventKey);
                        }
                    }
                    if let WaitRequest::Dependency(Dependency::Child(child), state) = wait {
                        *state = match write::child_refusal(self.conn, &work.goal_id, child).await?
                        {
                            Some(SupervisorError::SelfWait(_)) => {
                                DependencyState::Impossible(ImpossibleWait::SelfWait)
                            }
                            Some(SupervisorError::WaitCycle { .. }) => {
                                DependencyState::Impossible(ImpossibleWait::WaitCycle)
                            }
                            Some(_) => DependencyState::Impossible(ImpossibleWait::UnknownGoal),
                            None => match self.ended(child).await? {
                                Some(true) => DependencyState::Failed,
                                Some(false) => DependencyState::Finished,
                                None => DependencyState::Pending,
                            },
                        };
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// `Some(failed)` once the goal is final.
    async fn ended(&mut self, goal_id: &str) -> Result<Option<bool>, sqlx::Error> {
        let phase: Option<String> =
            sqlx::query_scalar("SELECT phase FROM supervisor_goals WHERE goal_id = ?")
                .bind(goal_id)
                .fetch_optional(&mut *self.conn)
                .await?;
        Ok(match phase.as_deref() {
            Some("done") => Some(false),
            Some("cancelled") => Some(true),
            _ => None,
        })
    }

    /// The goal and every open part below it.
    async fn plan_of(&mut self, goal_id: &str) -> Result<BTreeSet<String>, sqlx::Error> {
        let ids: Vec<String> = sqlx::query_scalar(
            "WITH RECURSIVE plan(goal_id) AS (
                SELECT ?
                UNION
                SELECT p.child_goal_id FROM supervisor_goal_parts p
                  JOIN plan ON p.parent_goal_id = plan.goal_id
                  JOIN supervisor_goals g ON g.goal_id = p.child_goal_id
                 WHERE g.phase NOT IN ('done','cancelled')
            )
            SELECT goal_id FROM plan",
        )
        .bind(goal_id)
        .fetch_all(&mut *self.conn)
        .await?;
        Ok(ids.into_iter().collect())
    }

    async fn cancel_part(&mut self, goal_id: &str, cause: CancelCause) -> Result<(), StoreError> {
        // Taken out of the set once reached, so parts that name each other cannot loop.
        if !self.cancelling.remove(goal_id) || self.ended(goal_id).await?.is_some() {
            return Ok(());
        }
        let work = load(self.conn, goal_id).await?;
        let mut cancelled_with: BTreeSet<String> =
            self.cancelled.union(&self.cancelling).cloned().collect();
        cancelled_with.remove(goal_id);
        let cancel = Command::Cancel {
            revision: work.revision,
            cause,
            cancelled_with: cancelled_with.into_iter().collect(),
        };
        require_holder(goal_id, &cancel)?;
        Box::pin(self.execute(&work, &cancel)).await
    }

    async fn goal_ended(
        &mut self,
        goal_id: &str,
        failed: bool,
        except: &[String],
    ) -> Result<(), StoreError> {
        let waiting: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT w.goal_id FROM supervisor_waits w
               JOIN supervisor_goals g ON g.goal_id = w.goal_id
              WHERE w.child_goal_id = ? AND w.state = 'pending'
                AND g.phase NOT IN ('done','cancelled')
              ORDER BY w.goal_id",
        )
        .bind(goal_id)
        .fetch_all(&mut *self.conn)
        .await?;
        for waiter in waiting.into_iter().filter(|w| !except.contains(w)) {
            let ended = Command::DependencyEnded {
                dependency: Dependency::Child(goal_id.to_owned()),
                failed,
            };
            self.command(waiter, ended).await?;
        }
        Ok(())
    }
}
