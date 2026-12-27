//! When the clocks of a pane run stand still.
use sqlx::SqlitePool;

use super::store::Row;
use super::{AgentState, Backend};
use crate::error::Result;
use crate::supervisor::ownership::PAUSE_KEY_PREFIX;
use crate::supervisor::run_queue::RUN_HELD;

/// Whether `lane`'s run is held by something other than its agent: a run's clocks go on only
/// while its agent could work or its grading could run. It reads what each gate leaves behind when
/// it refuses, so a gate's own rule stays where it is:
///
/// - the owner's "stop" or pause of everything, his pause of the goal and a held lane;
/// - a goal that is neither running nor graded: its instruction is not sent yet (a limit, a
///   fence, a full or unreachable host, no free slot), or it waits for the owner, a part or an
///   event;
/// - a grading that was refused or failed, which leaves a time to ask again: a limit, a fence, a
///   pin or a missing agent ([`crate::spend_guard::hold`]); a held review ([`RUN_HELD`]); parts
///   that are not finished; the quota block of the lane.
///
/// The usage limit of the agent itself is in its reading ([`super::LaneReading::at_usage_limit`]).
///
/// `seen` is the run and its agent's state; `None`, before any pane was read, answers only what
/// holds the lane whatever its agent does.
pub(super) async fn held_by_us(
    pool: &SqlitePool,
    lane: &str,
    seen: Option<(&Row, AgentState)>,
) -> Result<bool> {
    if crate::control::is_paused(pool).await.unwrap_or(true)
        || crate::supervisor::hold::lane_held(pool, lane).await?
    {
        return Ok(true);
    }
    let paused: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_goals g JOIN hub_meta m ON m.key = ? || g.goal_id
          WHERE g.lane_key = ?)",
    )
    .bind(PAUSE_KEY_PREFIX)
    .bind(lane)
    .fetch_one(pool)
    .await?;
    let Some((row, state)) = seen else {
        return Ok(paused);
    };
    // A pane that cannot be read: its host or daemon is off, or no agent runs in it.
    if paused || row.backend == Backend::Unknown {
        return Ok(true);
    }
    match state {
        AgentState::Working => return Ok(false),
        AgentState::AwaitingOwner => return Ok(true),
        AgentState::Idle if row.snapshot.waiting_on_owner => return Ok(true),
        AgentState::Idle | AgentState::Unknown => {}
    }
    let goal: Option<(String, bool)> = sqlx::query_as(
        "SELECT g.run_state, g.verify_judge_retry_at_ms IS NOT NULL
                OR instr(COALESCE(l.queued_reason, ''), ?) = 1
                OR EXISTS(SELECT 1 FROM supervisor_goal_parts p
                     JOIN supervisor_goals c ON c.goal_id = p.child_goal_id
                    WHERE p.parent_goal_id = g.goal_id
                      AND c.run_state NOT IN ('completed', 'cancelled'))
           FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key
          WHERE g.lane_key = ?",
    )
    .bind(RUN_HELD)
    .bind(lane)
    .fetch_optional(pool)
    .await?;
    match goal {
        // The quota block comes from the hub's own checks, not from the agent in the pane.
        Some((run_state, _)) if run_state == "running" => Ok(false),
        Some((run_state, held)) if run_state != "verifying" || held => Ok(true),
        _ => Ok(crate::spend_guard::lane_quota_blocked(pool, lane).await),
    }
}
