//! When the clocks of a pane run stand still.
use sqlx::SqlitePool;

use super::store::Row;
use super::{AgentState, Backend, LaneRef};
use crate::agent_control::LOCAL_HOST_ID;
use crate::error::Result;
use crate::supervisor::panel_contract::SessionRef;
use crate::supervisor::PAUSE_KEY_PREFIX;
use ferryx_hub_proto::supervisor::recovery::CARD_PREFIX;

/// Whether `lane`'s run is held by something other than its agent: a run's clocks go on only
/// while its agent could work or its verdict could be given.
///
/// - the owner's "stop" or pause of everything, his pause of the goal and a held lane;
/// - a goal that waits: it has an open block, or it is neither running nor checked;
/// - the quota block of the lane, unless the goal is running.
///
/// The usage limit or outage of the agent itself is in its reading
/// ([`super::LaneReading::waits_for_provider`]) and in the open incident of [`recovering`].
///
/// `seen` is the run and its agent's state; `None`, before any pane was read, answers only what
/// holds the lane whatever its agent does.
pub(super) async fn held_by_us(
    pool: &SqlitePool,
    lane: &str,
    seen: Option<(&Row, AgentState)>,
) -> Result<bool> {
    if crate::control_state::is_paused(pool).await.unwrap_or(true)
        || crate::lanes::pause::is_paused(pool, lane).await?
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
        "SELECT g.phase, EXISTS(SELECT 1 FROM work_blocks b
                  WHERE b.goal_id = g.goal_id AND b.closed_at_ms IS NULL)
           FROM supervisor_goals g WHERE g.lane_key = ?",
    )
    .bind(lane)
    .fetch_optional(pool)
    .await?;
    match goal {
        Some((_, true)) => Ok(true),
        // The quota block comes from the hub's own checks, not from the agent in the pane.
        Some((phase, false)) if phase == "running" => Ok(false),
        Some((phase, false)) if phase != "checking" => Ok(true),
        _ => Ok(crate::spend_guard::lane_quota_blocked(pool, lane).await),
    }
}

/// Whether `lane`'s own pane still waits to be resumed in a usage limit or outage recovery has
/// open. One incident can cover several panes of a computer; each is named only until it works
/// again, so the others never hold it. A retry clears the pane's fault for as long as the new turn
/// runs, and a ceiling hold in that time would stop recovery from resuming an agent that was only
/// waiting.
pub(super) async fn recovering(pool: &SqlitePool, lane: &LaneRef) -> Result<bool> {
    let Some(pane) = lane.pane.as_deref() else {
        return Ok(false);
    };
    let session = SessionRef::new(lane.host.as_deref().unwrap_or(LOCAL_HOST_ID), pane);
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_actions a, json_each(a.evidence_json) e
          WHERE a.live = 1
            AND (instr(a.incident_key, ? || 'quota:') = 1
                 OR instr(a.incident_key, ? || 'upstream:') = 1)
            AND json_extract(e.value, '$.id') = ?)",
    )
    .bind(CARD_PREFIX)
    .bind(CARD_PREFIX)
    .bind(session.as_str())
    .fetch_one(pool)
    .await?)
}
