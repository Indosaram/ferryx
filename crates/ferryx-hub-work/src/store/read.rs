//! What the drivers of the hub look for.

use ferryx_hub_proto::supervisor::GoalBlock;
use sqlx::{Row, SqliteConnection};

use super::codec::{self, uint};
use super::{load, StoreError};
use crate::{
    decide, limits, owner_actions, Attempt, Block, BlockKind, CancelCause, Command, DispatchState,
    Work,
};

/// Goals whose ready instruction may be claimed now, longest untouched first.
///
/// # Errors
/// Storage errors.
pub async fn runnable(conn: &mut SqliteConnection, now_ms: i64) -> Result<Vec<String>, StoreError> {
    Ok(sqlx::query_scalar(
        "SELECT g.goal_id FROM supervisor_goals g
          WHERE g.phase = 'queued' AND g.hold_class IS NULL
            AND coalesce(g.retry_not_before_ms, 0) <= ?
            AND NOT EXISTS(SELECT 1 FROM work_blocks b
                            WHERE b.goal_id = g.goal_id AND b.closed_at_ms IS NULL)
            AND EXISTS(SELECT 1 FROM supervisor_dispatches d
                        WHERE d.goal_id = g.goal_id AND d.state = 'ready'
                          AND d.goal_revision = g.request_revision)
          ORDER BY g.updated_at, g.goal_id",
    )
    .bind(now_ms)
    .fetch_all(conn)
    .await?)
}

/// Who cancelled the goal; `None` for a goal that is not cancelled.
///
/// # Errors
/// Storage errors and unreadable rows.
pub async fn cancel_cause(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<Option<CancelCause>, StoreError> {
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT cancel_cause FROM supervisor_goals WHERE goal_id = ?")
            .bind(goal_id)
            .fetch_optional(conn)
            .await?;
    Ok(stored
        .flatten()
        .map(|text| codec::cancel_cause(&text))
        .transpose()?)
}

/// The open blocks of one goal, oldest first.
///
/// # Errors
/// Storage errors and unreadable rows.
pub async fn open_blocks(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<Vec<Block>, StoreError> {
    let mut work = Work::new(goal_id);
    load::blocks(conn, &mut work).await?;
    Ok(work.blocks)
}

/// The open blocks of one goal as clients show them, oldest first.
///
/// # Errors
/// Storage errors and unreadable rows.
pub async fn shown_blocks(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<Vec<GoalBlock>, StoreError> {
    let mut shown = Vec::new();
    for block in open_blocks(conn, goal_id).await? {
        let detail: String =
            sqlx::query_scalar("SELECT detail FROM work_blocks WHERE block_id = ?")
                .bind(codec::int(block.id))
                .fetch_one(&mut *conn)
                .await?;
        shown.push(GoalBlock {
            kind: codec::kind_name(block.kind).to_owned(),
            releaser: codec::releaser(block.kind.releaser()).to_owned(),
            since_ms: block.opened_at_ms,
            limit_ms: block.escalate_at_ms,
            detail: (!detail.is_empty()).then_some(detail),
            actions: owner_actions(block.kind, block.reference.as_ref())
                .into_iter()
                .map(|action| action.as_str().to_owned())
                .collect(),
        });
    }
    Ok(shown)
}

/// Something whose time has passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overdue {
    /// A limit, an objection window or a setup retry, or a reminder that is due.
    Block { goal_id: String, block_id: u64 },
    /// A phase past its deadline.
    Phase { goal_id: String },
}

/// Everything due at `now_ms`.
///
/// # Errors
/// Storage errors.
pub async fn overdue(conn: &mut SqliteConnection, now_ms: i64) -> Result<Vec<Overdue>, StoreError> {
    let rows = sqlx::query(
        "SELECT b.goal_id, b.block_id, b.releaser, b.kind, b.escalate_at_ms, b.opened_at_ms,
                (SELECT o.created_at_ms FROM work_outbox o
                  WHERE o.goal_id = b.goal_id
                    AND o.notice_key LIKE '%:' || b.block_id || ':late') AS late_at,
                EXISTS(SELECT 1 FROM work_outbox o
                  WHERE o.goal_id = b.goal_id
                    AND o.notice_key LIKE '%:' || b.block_id || ':reminder') AS reminded
           FROM work_blocks b
          WHERE b.closed_at_ms IS NULL ORDER BY b.block_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut due = Vec::new();
    for row in rows {
        let kind = codec::kind(row.try_get("kind")?)?;
        let told: Option<i64> = if kind.is_owner_notified() {
            Some(row.try_get("opened_at_ms")?)
        } else {
            row.try_get("late_at")?
        };
        let limit: Option<i64> = row.try_get("escalate_at_ms")?;
        let passed = limit.is_some_and(|at| at <= now_ms);
        let reminder = !row.try_get::<bool, _>("reminded")?
            && told.is_some_and(|at| {
                at.saturating_add(limits::effective_ms(limits::REMINDER_DELAY_MS)) <= now_ms
            });
        // A setup failure is retried exactly when the clock retry would be accepted; every
        // other limit is acted on once: the notice, or `Finish` for an objection window.
        let act = passed
            && if kind == BlockKind::SetupMissing {
                let work = load(conn, row.try_get("goal_id")?).await?;
                decide(&work, &Command::ClockRetry, now_ms).is_ok_and(|c| !c.effects.is_empty())
            } else {
                told.is_none()
            };
        if act || reminder {
            due.push(Overdue::Block {
                goal_id: row.try_get("goal_id")?,
                block_id: uint(row.try_get("block_id")?)?,
            });
        }
    }
    let late: Vec<String> = sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_goals
          WHERE phase_deadline_ms <= ? AND phase NOT IN ('done','cancelled') ORDER BY goal_id",
    )
    .bind(now_ms)
    .fetch_all(conn)
    .await?;
    due.extend(late.into_iter().map(|goal_id| Overdue::Phase { goal_id }));
    Ok(due)
}

/// Stored work that breaks a rule of [`crate::rules`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleBreak {
    pub goal_id: String,
    pub rule: &'static str,
}

/// Checks every open goal, every finished one that still has an open block, and every done one
/// whose evidence is older than its request. Goals done before the upgrade have none stored.
///
/// # Errors
/// Storage errors and unreadable rows.
pub async fn broken_rules(conn: &mut SqliteConnection) -> Result<Vec<RuleBreak>, StoreError> {
    let goals: Vec<String> = sqlx::query_scalar(
        "SELECT g.goal_id FROM supervisor_goals g
          WHERE g.phase NOT IN ('done','cancelled')
             OR (g.phase = 'done' AND g.evidence_revision <> g.request_revision)
             OR EXISTS(SELECT 1 FROM work_blocks b
                        WHERE b.goal_id = g.goal_id AND b.closed_at_ms IS NULL)
          ORDER BY g.goal_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut broken = Vec::new();
    for goal_id in goals {
        let work = load(conn, &goal_id).await?;
        if let Some(rule) = crate::rules::broken_rule(&work) {
            broken.push(RuleBreak { goal_id, rule });
        }
    }
    Ok(broken)
}

/// A send that is claimed, started or in doubt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlight {
    pub goal_id: String,
    pub attempt: Attempt,
    pub state: DispatchState,
}

/// Every attempt in flight.
///
/// # Errors
/// Storage errors and unreadable rows.
pub async fn in_flight(conn: &mut SqliteConnection) -> Result<Vec<InFlight>, StoreError> {
    let goals: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT d.goal_id FROM supervisor_dispatches d
           JOIN supervisor_goals g ON g.goal_id = d.goal_id
          WHERE g.phase NOT IN ('done','cancelled')
            AND d.state IN ('claimed','accepted','started','uncertain')
          ORDER BY d.goal_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut flights = Vec::new();
    for goal_id in goals {
        let work = load(conn, &goal_id).await?;
        if let Some(d) = work.attempt() {
            if let Some(run_id) = &d.run_id {
                flights.push(InFlight {
                    attempt: Attempt {
                        request: d.request,
                        generation: d.generation,
                        run_id: run_id.clone(),
                    },
                    state: d.state,
                    goal_id,
                });
            }
        }
    }
    Ok(flights)
}
