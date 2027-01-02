//! Lane pause and resume: the lead or owner stops driving a live lane, and the tracker shows it
//! Paused. A lane is paused through its goal (`owner_pause`, or `ceiling_pause` for a run at its
//! ceiling); a lane without a goal is history and cannot be paused.
use std::collections::HashSet;

use crate::supervisor::delivery::Revocations;
use ferryx_hub_work::store::{self, Applied, Context};
use ferryx_hub_work::{BlockKind, Command, Work};
use sqlx::{SqliteConnection, SqlitePool};

use crate::error::{HubError, Result};
use crate::lanes::oversight::CEILING_HOLD;
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::announce_work;

/// The keys of every paused lane: its goal has an open pause block.
pub const PAUSED_LANES: &str =
    "(SELECT g.lane_key FROM supervisor_goals g JOIN work_blocks b ON b.goal_id = g.goal_id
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
/// Announce what it returns after the commit.
pub(crate) async fn goal_command(
    conn: &mut SqliteConnection,
    revocations: &Revocations,
    goal: &str,
    command: Command,
) -> Result<Applied> {
    let context = Context {
        revocations,
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    store::apply_in(conn, &context, goal, command)
        .await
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

/// Pauses a live lane; false when it was already paused. A lane without a goal is refused with
/// [`HubError::LegacyLaneHistorical`].
pub async fn pause(
    pool: &SqlitePool,
    rt: &crate::supervisor::SupervisorRuntime,
    key: &str,
    by: &str,
) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
    let applied = pause_in(&mut tx, rt, key, by).await?;
    tx.commit().await?;
    // A worker this asked to stop is recorded on its run row; the announcement's poke stops it.
    if let Some(applied) = &applied {
        announce_work(rt, applied);
    }
    crate::lanes::oversight::poke();
    Ok(applied.is_some())
}

/// [`pause`] inside the caller's write transaction; `None` when it was already paused.
pub async fn pause_in(
    conn: &mut SqliteConnection,
    rt: &crate::supervisor::SupervisorRuntime,
    key: &str,
    by: &str,
) -> Result<Option<Applied>> {
    let status = lane_status(conn, key).await?;
    let Some(goal) = goal_of(conn, key).await? else {
        return Err(HubError::LegacyLaneHistorical(format!(
            "lane {key} has no goal and is history; adopt it to continue"
        )));
    };
    let work = load_goal(conn, &goal).await?;
    if work.phase.is_final() || status == "closed" {
        return Err(HubError::message(format!("cannot pause a {status} lane")));
    }
    let command = if by == CEILING_HOLD {
        if work.has_pause() {
            return Ok(None);
        }
        Command::OpenBlock {
            detail: None,
            kind: BlockKind::CeilingPause,
            reference: None,
        }
    } else {
        if work.has_block(BlockKind::OwnerPause) {
            return Ok(None);
        }
        Command::Pause {
            revision: work.revision,
        }
    };
    let applied = goal_command(conn, rt.revocations(), &goal, command).await?;
    note(conn, key, "paused").await?;
    Ok(Some(applied))
}

/// Clears an active pause; false when the lane was not paused.
pub async fn resume(
    pool: &SqlitePool,
    rt: &crate::supervisor::SupervisorRuntime,
    key: &str,
) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
    let applied = resume_in(&mut tx, key).await?;
    tx.commit().await?;
    if let Some(applied) = &applied {
        announce_work(rt, applied);
    }
    crate::lanes::oversight::poke();
    Ok(applied.is_some())
}

/// [`resume`] inside the caller's transaction; `None` when the lane was not paused.
pub async fn resume_in(conn: &mut SqliteConnection, key: &str) -> Result<Option<Applied>> {
    let Some(goal) = goal_of(conn, key).await? else {
        return Ok(None);
    };
    let work = load_goal(conn, &goal).await?;
    if !work.has_pause() {
        return Ok(None);
    }
    let command = Command::Resume {
        revision: work.revision,
    };
    // A resume revokes no claim, so there is no typing fence to reach.
    let applied = goal_command(conn, &Revocations::default(), &goal, command).await?;
    note(conn, key, "resumed").await?;
    let now = now_rfc3339();
    sqlx::query("UPDATE lanes SET last_activity_at = ?, updated_at = ? WHERE key = ?")
        .bind(&now)
        .bind(&now)
        .bind(key)
        .execute(&mut *conn)
        .await?;
    Ok(Some(applied))
}
