//! Lane pause and resume: the lead or owner stops driving a live lane, and the tracker shows it
//! Paused. A goal's lane is paused through its goal (`owner_pause`, or `ceiling_pause` for a run
//! at its ceiling); only a lane without a goal keeps a `lane_pauses` row.
use std::collections::HashSet;

use crate::supervisor::delivery::Revocations;
use ferryx_hub_work::store::{self, Context};
use ferryx_hub_work::{BlockKind, Command, Work};
use sqlx::{SqliteConnection, SqlitePool};

use crate::error::{HubError, Result};
use crate::lanes::oversight::CEILING_HOLD;
use crate::storage::{now_rfc3339, WriteTx};

/// The keys of every paused lane: an open pause block of its goal, or, for a lane without a goal,
/// an unresumed pause row. A row of a goal's lane is left from before blocks and says nothing.
pub const PAUSED_LANES: &str = "(SELECT p.lane_key FROM lane_pauses p
      WHERE p.resumed_at IS NULL
        AND NOT EXISTS(SELECT 1 FROM supervisor_goals g WHERE g.lane_key = p.lane_key)
    UNION SELECT g.lane_key FROM supervisor_goals g JOIN work_blocks b ON b.goal_id = g.goal_id
      WHERE b.closed_at_ms IS NULL AND b.kind IN ('owner_pause', 'ceiling_pause'))";

pub async fn is_paused(pool: &SqlitePool, key: &str) -> Result<bool> {
    let mut conn = pool.acquire().await?;
    is_paused_in(&mut conn, key).await
}

/// [`is_paused`] inside the caller's transaction.
pub async fn is_paused_in(conn: &mut SqliteConnection, key: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(&format!("SELECT ? IN {PAUSED_LANES}"))
        .bind(key)
        .fetch_one(conn)
        .await?)
}

pub async fn paused_keys(pool: &SqlitePool) -> Result<HashSet<String>> {
    let keys: Vec<String> = sqlx::query_scalar(&format!("SELECT lane_key FROM {PAUSED_LANES}"))
        .fetch_all(pool)
        .await?;
    Ok(keys.into_iter().collect())
}

/// The goal a lane belongs to, if any.
pub(crate) async fn goal_of(conn: &mut SqliteConnection, key: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT goal_id FROM supervisor_goals WHERE lane_key = ?")
            .bind(key)
            .fetch_optional(conn)
            .await?,
    )
}

pub(crate) async fn load_goal(conn: &mut SqliteConnection, goal: &str) -> Result<Work> {
    store::load(conn, goal)
        .await
        .map_err(|error| HubError::message(error.to_string()))
}

/// A goal command of the lane layer. None of them finishes work, so none needs a delivery.
pub(crate) async fn goal_command(
    conn: &mut SqliteConnection,
    revocations: &Revocations,
    goal: &str,
    command: Command,
) -> Result<()> {
    let context = Context {
        revocations,
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    store::apply_in(conn, &context, goal, command)
        .await
        .map(drop)
        .map_err(|error| HubError::message(error.to_string()))
}

async fn lane_status(conn: &mut SqliteConnection, key: &str) -> Result<String> {
    sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(key)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| HubError::message(format!("lane not found: {key}")))
}

/// The pause history row, from = to = the current status.
async fn note(conn: &mut SqliteConnection, key: &str, reason: &str) -> Result<()> {
    let status = lane_status(conn, key).await?;
    sqlx::query("INSERT INTO lane_history(lane_key, at, from_status, to_status, reason) VALUES (?, ?, ?, ?, ?)")
        .bind(key)
        .bind(now_rfc3339())
        .bind(&status)
        .bind(&status)
        .bind(reason)
        .execute(conn)
        .await?;
    Ok(())
}

/// Pauses a live lane; false when it was already paused.
pub async fn pause(
    pool: &SqlitePool,
    rt: &crate::supervisor::SupervisorRuntime,
    key: &str,
    by: &str,
) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
    let changed = pause_in(&mut tx, rt, key, by).await?;
    tx.commit().await?;
    // A worker this asked to stop is recorded on its run row; the sweep stops it now.
    rt.poke_dispatcher();
    crate::lanes::oversight::poke();
    Ok(changed)
}

/// [`pause`] inside the caller's write transaction.
pub async fn pause_in(
    conn: &mut SqliteConnection,
    rt: &crate::supervisor::SupervisorRuntime,
    key: &str,
    by: &str,
) -> Result<bool> {
    let status = lane_status(conn, key).await?;
    if let Some(goal) = goal_of(conn, key).await? {
        let work = load_goal(conn, &goal).await?;
        if work.phase.is_final() || status == "closed" {
            return Err(HubError::message(format!("cannot pause a {status} lane")));
        }
        let command = if by == CEILING_HOLD {
            if work.has_pause() {
                return Ok(false);
            }
            Command::OpenBlock {
                detail: None,
                kind: BlockKind::CeilingPause,
                reference: None,
            }
        } else {
            if work.has_block(BlockKind::OwnerPause) {
                return Ok(false);
            }
            Command::Pause {
                revision: work.revision,
            }
        };
        goal_command(conn, rt.revocations(), &goal, command).await?;
        note(conn, key, "paused").await?;
        return Ok(true);
    }
    if matches!(status.as_str(), "closed" | "failed" | "verified_done") {
        return Err(HubError::message(format!("cannot pause a {status} lane")));
    }
    let paused: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lane_pauses WHERE lane_key = ? AND resumed_at IS NULL)",
    )
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    if paused {
        return Ok(false);
    }
    let now = now_rfc3339();
    sqlx::query(
        "INSERT INTO lane_pauses(lane_key, paused_at, paused_by, resumed_at) VALUES (?, ?, ?, NULL)
         ON CONFLICT(lane_key) DO UPDATE SET paused_at = excluded.paused_at, paused_by = excluded.paused_by, resumed_at = NULL",
    )
    .bind(key)
    .bind(&now)
    .bind(by)
    .execute(&mut *conn)
    .await?;
    let confirmed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lane_pauses WHERE lane_key = ? AND resumed_at IS NULL)",
    )
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    if !confirmed {
        return Err(HubError::message(
            "HOLD_UNCONFIRMED: not held; pause readback failed",
        ));
    }
    note(conn, key, "paused").await?;
    Ok(true)
}

/// Clears an active pause; false when the lane was not paused.
pub async fn resume(pool: &SqlitePool, key: &str) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
    let cleared = resume_in(&mut tx, key).await?;
    tx.commit().await?;
    crate::lanes::oversight::poke();
    Ok(cleared)
}

/// [`resume`] inside the caller's transaction.
pub async fn resume_in(conn: &mut SqliteConnection, key: &str) -> Result<bool> {
    let now = now_rfc3339();
    if let Some(goal) = goal_of(conn, key).await? {
        let work = load_goal(conn, &goal).await?;
        if !work.has_pause() {
            return Ok(false);
        }
        let command = Command::Resume {
            revision: work.revision,
        };
        // A resume revokes no claim, so there is no typing fence to reach.
        goal_command(conn, &Revocations::default(), &goal, command).await?;
    } else {
        let cleared = sqlx::query(
            "UPDATE lane_pauses SET resumed_at = ? WHERE lane_key = ? AND resumed_at IS NULL",
        )
        .bind(&now)
        .bind(key)
        .execute(&mut *conn)
        .await?;
        if cleared.rows_affected() != 1 {
            return Ok(false);
        }
    }
    note(conn, key, "resumed").await?;
    sqlx::query("UPDATE lanes SET last_activity_at = ?, updated_at = ? WHERE key = ?")
        .bind(&now)
        .bind(&now)
        .bind(key)
        .execute(&mut *conn)
        .await?;
    Ok(true)
}
