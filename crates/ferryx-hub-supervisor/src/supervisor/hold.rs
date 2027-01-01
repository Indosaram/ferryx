//! Confirmed hub-loop holds. Native worker backends must provide their own readback.
pub use ferryx_hub_lanes::supervisor::hold::*;
use ferryx_hub_work::Command;
use sqlx::SqlitePool;

use super::panel_contract::SessionRef;
use super::request::{
    announce, command_in, note_in, refused, revision_of, stop_worker, RequestContext,
    RequestFailure,
};
use super::{execution_binding_of, ExecutionKind, RunState, SupervisorGoal};
use crate::storage::WriteTx;

pub const QUIET_KEY: &str = "supervisor_hold_released:";
/// `lane_events` kind of that surfacing: the lead's once-per-active-stretch notice.
pub const HELD_LANE_ACTIVE: &str = "held_lane_active";

/// The lanes of the thread `?` that work goes on in: a goal's lane until its goal ends, whatever
/// its status shows of the goal's blocks; a lane without a goal while it is `working` or `waiting`.
const LIVE_THREAD_LANES: &str = "FROM lanes l LEFT JOIN supervisor_goals g ON g.lane_key = l.key
     WHERE l.thread_channel_id = ?
       AND (g.goal_id IS NULL AND l.status IN ('working', 'waiting')
            OR g.phase NOT IN ('done', 'cancelled'))";

/// Whether a Slack thread owns at least one live lane.
pub async fn thread_has_active_lane(
    pool: &SqlitePool,
    channel: &str,
    thread_ts: &str,
) -> crate::error::Result<bool> {
    let thread = crate::lanes::threads::thread_ref(channel, thread_ts);
    Ok(
        sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 {LIVE_THREAD_LANES})"))
            .bind(thread)
            .fetch_one(pool)
            .await?,
    )
}

/// Owner command over every live lane rooted in one Slack thread.
pub async fn slack_thread_command(
    pool: &SqlitePool,
    rt: &super::SupervisorRuntime,
    channel: &str,
    thread_ts: &str,
    owner: &str,
) -> Result<Vec<String>, RequestFailure> {
    let thread = crate::lanes::threads::thread_ref(channel, thread_ts);
    let mut tx = pool
        .begin_write()
        .await
        .map_err(|error| RequestFailure::new("STORAGE", error.to_string()))?;
    let lanes: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT l.key, l.lead_session_key {LIVE_THREAD_LANES} ORDER BY l.key"
    ))
    .bind(&thread)
    .fetch_all(&mut *tx)
    .await
    .map_err(|error| RequestFailure::new("STORAGE", error.to_string()))?;
    let mut changed = Vec::new();
    let mut held = Vec::new();
    for (key, lead) in lanes {
        let paused = match goal_of_lane(&mut tx, &key).await? {
            Some(goal) if goal.run_state == RunState::Paused => false,
            Some(goal) => {
                let pause = Command::Pause {
                    revision: revision_of(goal.revision),
                };
                let applied = command_in(&mut tx, rt, &goal.goal_id, pause)
                    .await
                    .map_err(|error| refused(&goal, goal.revision, error))?;
                note_in(&mut tx, &goal.goal_id, super::request::OWNER_PAUSED).await?;
                held.push(applied);
                true
            }
            None => crate::lanes::pause::pause_in(&mut tx, rt, &key, owner)
                .await
                .map_err(|error| {
                    RequestFailure::new(HOLD_UNCONFIRMED, format!("not held: {error}"))
                })?,
        };
        if paused {
            changed.push(format!("{key}:{lead}"));
        }
    }
    tx.commit()
        .await
        .map_err(|error| RequestFailure::new("STORAGE", error.to_string()))?;
    let control = super::owner_commands::agent_control();
    for applied in &held {
        announce(rt, applied);
        for (goal_id, _) in &applied.stop_workers {
            stop_worker(pool, rt, control.as_ref(), applied, goal_id).await;
        }
    }
    Ok(changed)
}

/// The supervisor goal whose lane this is.
async fn goal_of_lane(
    conn: &mut sqlx::SqliteConnection,
    lane_key: &str,
) -> Result<Option<SupervisorGoal>, RequestFailure> {
    let goal_id: Option<String> =
        sqlx::query_scalar("SELECT goal_id FROM supervisor_goals WHERE lane_key = ?")
            .bind(lane_key)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(match goal_id {
        Some(goal_id) => Some(super::require_goal(conn, &goal_id).await?),
        None => None,
    })
}

/// Pauses the goal and asks its live worker to stop.
pub async fn confirm(
    pool: &SqlitePool,
    context: &RequestContext,
    goal: &SupervisorGoal,
) -> Result<(), RequestFailure> {
    let binding = execution_binding_of(pool, &goal.goal_id).await?;
    if let Some(binding) = &binding {
        match binding.kind {
            ExecutionKind::Mhc => {
                return Err(RequestFailure::new(
                    HOLD_UNCONFIRMED,
                    "not held: native goal hold/readback capability is unavailable",
                ));
            }
            ExecutionKind::Pty => {}
        }
    }
    let mut tx = pool.begin_write().await?;
    let pause = Command::Pause {
        revision: revision_of(goal.revision),
    };
    let applied = command_in(&mut tx, &context.runtime, &goal.goal_id, pause)
        .await
        .map_err(|error| refused(goal, goal.revision, error))?;
    note_in(&mut tx, &goal.goal_id, super::request::OWNER_PAUSED).await?;
    tx.commit().await?;
    // The run queue stops a hub run when it hears of the pause.
    announce(&context.runtime, &applied);
    let stop = stop_worker(
        pool,
        &context.runtime,
        context.control.as_ref(),
        &applied,
        &goal.goal_id,
    )
    .await;
    if stop["state"] == "failed" {
        // The confirmed hold remains set even when interruption fails.
        tracing::warn!(%stop, goal = %goal.goal_id, "held worker interruption failed");
    }
    Ok(())
}

/// Host-qualified bindings prevent one host's held pane from blocking a different host.
/// Only a binding whose lane is still open holds: an ended lane (the lifecycle authority) never
/// holds its old pane, whatever its goal's scheduling state says.
pub async fn session_held(pool: &SqlitePool, session: &SessionRef) -> crate::error::Result<bool> {
    let bound: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM supervisor_execution_bindings b
         JOIN supervisor_goals g ON g.goal_id = b.goal_id
         JOIN lanes l ON l.key = g.lane_key AND l.status NOT IN {ended}
         WHERE b.host_id = ? AND b.provider_session_id = ?
           AND g.lane_key IN {paused})",
        ended = crate::lanes::view::ENDED_SQL,
        paused = crate::lanes::pause::PAUSED_LANES
    ))
    .bind(session.host_id())
    .bind(session.backend_session_id())
    .fetch_one(pool)
    .await?;
    if bound {
        return Ok(true);
    }
    if session.host_id() != "local" {
        return Ok(false);
    }
    let lane_paused: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM lanes l
         WHERE (l.omo_thread_id = ? OR l.lead_session_key = ? OR l.session_key = ?)
           AND l.key IN {})",
        crate::lanes::pause::PAUSED_LANES
    ))
    .bind(session.backend_session_id())
    .bind(session.backend_session_id())
    .bind(session.backend_session_id())
    .fetch_one(pool)
    .await?;
    Ok(lane_paused)
}

/// Whether `session` is the pane of an open lane: the one its goal is bound to, else its own.
pub async fn session_overseen(
    pool: &SqlitePool,
    session: &SessionRef,
) -> crate::error::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lanes l
           LEFT JOIN supervisor_goals g ON g.lane_key = l.key
           LEFT JOIN supervisor_execution_bindings b ON b.goal_id = g.goal_id AND b.kind = 'pty'
          WHERE l.status IN ('working', 'not_done')
            AND COALESCE(b.provider_session_id, l.omo_thread_id) = ?
            AND COALESCE(CASE WHEN b.provider_session_id IS NOT NULL
                              THEN b.host_id ELSE l.host_id END, 'local') = ?)",
    )
    .bind(session.backend_session_id())
    .bind(session.host_id())
    .fetch_one(pool)
    .await?)
}

/// Release only explicitly held lanes in a Slack thread; each release resets its quiet clock
/// and its active-stretch marker, so a lane held again alerts its lead again.
pub async fn resume_slack_thread(
    pool: &SqlitePool,
    rt: &super::SupervisorRuntime,
    channel: &str,
    thread_ts: &str,
) -> Result<Vec<String>, RequestFailure> {
    let thread = crate::lanes::threads::thread_ref(channel, thread_ts);
    let keys: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT l.key {LIVE_THREAD_LANES} AND l.key IN {} ORDER BY l.key",
        crate::lanes::pause::PAUSED_LANES
    ))
    .bind(thread)
    .fetch_all(pool)
    .await?;
    let mut resumed = Vec::new();
    for key in keys {
        let mut tx = pool.begin_write().await?;
        let applied = match goal_of_lane(&mut tx, &key).await? {
            Some(goal) => {
                let resume = Command::Resume {
                    revision: revision_of(goal.revision),
                };
                let applied = command_in(&mut tx, rt, &goal.goal_id, resume)
                    .await
                    .map_err(|error| refused(&goal, goal.revision, error))?;
                Some(applied)
            }
            None => {
                if !crate::lanes::pause::resume_in(&mut tx, &key)
                    .await
                    .map_err(|error| RequestFailure::new("STORAGE", error.to_string()))?
                {
                    continue;
                }
                None
            }
        };
        clear_active_in(&mut tx, &key).await?;
        tx.commit().await?;
        if let Some(applied) = applied {
            announce(rt, &applied);
        }
        resumed.push(key);
    }
    Ok(resumed)
}

/// Once per active stretch, surface a held worker that starts independently. Never release it.
/// The lead hears it through the lane's own event queue, so a held lane that comes back to life
/// on its own is news exactly once per stretch rather than a log line nobody reads.
pub async fn observe(
    pool: &SqlitePool,
    session: &super::panel_contract::FleetSession,
) -> crate::error::Result<bool> {
    if !session_held(pool, &session.session_ref).await? {
        return Ok(false);
    }
    let key = format!("{ACTIVE_KEY}{}", session.session_ref);
    let mut tx = pool.begin_write().await?;
    if session.state != "working" {
        sqlx::query("DELETE FROM hub_meta WHERE key = ?")
            .bind(key)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(false);
    }
    let inserted =
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES(?, '1') ON CONFLICT(key) DO NOTHING")
            .bind(&key)
            .execute(&mut *tx)
            .await?;
    if inserted.rows_affected() == 0 {
        tx.commit().await?;
        return Ok(false);
    }
    tracing::warn!(session = %session.session_ref, "held worker started independently; hold remains active");
    if let Some((lane, lead)) = held_lane_of(&mut tx, &session.session_ref).await? {
        sqlx::query("INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at) VALUES(?,?,?,?,?)")
            .bind(&lane).bind(&lead).bind(HELD_LANE_ACTIVE)
            .bind(format!(
                "held lane {lane} started working independently (session {}); the hold remains active",
                session.session_ref
            ))
            .bind(crate::storage::now_rfc3339())
            .execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// The lane a held session belongs to and the lead its events go to: the session's own goal
/// binding first, else the local lane it leads or belongs to.
async fn held_lane_of(
    conn: &mut sqlx::SqliteConnection,
    session: &SessionRef,
) -> crate::error::Result<Option<(String, String)>> {
    let bound: Option<(String, String)> = sqlx::query_as(
        "SELECT g.lane_key, l.lead_session_key FROM supervisor_execution_bindings b
           JOIN supervisor_goals g ON g.goal_id = b.goal_id
           JOIN lanes l ON l.key = g.lane_key
          WHERE b.host_id = ? AND b.provider_session_id = ?
          ORDER BY g.updated_at DESC LIMIT 1",
    )
    .bind(session.host_id())
    .bind(session.backend_session_id())
    .fetch_optional(&mut *conn)
    .await?;
    if bound.is_some() || session.host_id() != "local" {
        return Ok(bound);
    }
    Ok(sqlx::query_as(
        "SELECT l.key, l.lead_session_key FROM lanes l
          WHERE l.omo_thread_id = ? OR l.lead_session_key = ? OR l.session_key = ?
          ORDER BY l.key LIMIT 1",
    )
    .bind(session.backend_session_id())
    .bind(session.backend_session_id())
    .bind(session.backend_session_id())
    .fetch_optional(&mut *conn)
    .await?)
}
