//! The hub-loop fence of one lane.
use sqlx::SqlitePool;

use crate::request_failure::RequestFailure;
use crate::storage::WriteTx;
use crate::supervisor::panel_contract::SessionRef;

pub use crate::lanes::pause::is_paused as lane_held;

pub const HOLD_UNCONFIRMED: &str = "HOLD_UNCONFIRMED";

/// Holds the lane of `run` at its ceiling on the hub-loop fence: the ceiling is noted as
/// reported in the same transaction as the hold, so one without the other never stays. A failure
/// is `HOLD_UNCONFIRMED` and changes nothing. `Ok(false)` when the run moved on, or the lane has
/// no goal and is history. Only an explicit continue releases it.
pub async fn hold_at_ceiling(
    pool: &SqlitePool,
    rt: &super::SupervisorRuntime,
    lane: &str,
    run: i64,
) -> Result<bool, RequestFailure> {
    let unconfirmed = |error: crate::error::HubError| {
        RequestFailure::new(HOLD_UNCONFIRMED, format!("not held: {error}"))
    };
    let mut tx = pool.begin_write().await?;
    let noted = sqlx::query(
        "UPDATE lane_oversight SET ceiling_reported = 1 WHERE lane_key = ? AND run = ?
            AND EXISTS(SELECT 1 FROM supervisor_goals g WHERE g.lane_key = lane_oversight.lane_key)",
    )
    .bind(lane)
    .bind(run)
    .execute(&mut *tx)
    .await?;
    if noted.rows_affected() != 1 {
        return Ok(false);
    }
    let applied =
        crate::lanes::pause::pause_in(&mut tx, rt, lane, crate::lanes::oversight::CEILING_HOLD)
            .await
            .map_err(unconfirmed)?;
    tx.commit().await?;
    if let Some(applied) = &applied {
        super::announce_work(rt, applied);
    }
    Ok(true)
}

/// `hub_meta` prefix of a held session whose current working stretch was already surfaced.
pub const ACTIVE_KEY: &str = "supervisor_hold_active:";

/// Clears the active-stretch markers of every session of `lane_key` inside the caller's
/// transaction: a lane held again starts a fresh stretch, and its lead hears it again.
pub async fn clear_active_in(
    conn: &mut sqlx::SqliteConnection,
    lane_key: &str,
) -> sqlx::Result<()> {
    let bound: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT b.host_id, b.provider_session_id FROM supervisor_execution_bindings b
           JOIN supervisor_goals g ON g.goal_id = b.goal_id
          WHERE g.lane_key = ? AND b.provider_session_id IS NOT NULL",
    )
    .bind(lane_key)
    .fetch_all(&mut *conn)
    .await?;
    let mut keys: Vec<String> = bound
        .into_iter()
        .filter_map(|(host, session)| {
            session.map(|session| format!("{ACTIVE_KEY}{}", SessionRef::new(&host, &session)))
        })
        .collect();
    let lane: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT lead_session_key, session_key, omo_thread_id FROM lanes WHERE key = ?",
    )
    .bind(lane_key)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((lead, session_key, thread)) = lane {
        for id in [Some(lead), Some(session_key), thread]
            .into_iter()
            .flatten()
        {
            keys.push(format!("{ACTIVE_KEY}{}", SessionRef::new("local", &id)));
        }
    }
    for key in keys {
        sqlx::query("DELETE FROM hub_meta WHERE key = ?")
            .bind(key)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}
