//! The hub-loop fence of one lane.
use sqlx::SqlitePool;

use crate::request_failure::RequestFailure;
use crate::storage::WriteTx;
use crate::supervisor::panel_contract::SessionRef;

pub const HOLD_UNCONFIRMED: &str = "HOLD_UNCONFIRMED";

/// Holds one lane on the hub-loop fence (oversight ceilings). The fence is read back inside the
/// same transaction ([`crate::lanes::pause::pause_in`]); a failed read-back is `HOLD_UNCONFIRMED`
/// and changes nothing. `Ok(false)` when the lane was already held. Only an explicit continue
/// releases it.
pub async fn hold_lane(
    pool: &SqlitePool,
    rt: &super::SupervisorRuntime,
    lane: &str,
    by: &str,
) -> Result<bool, RequestFailure> {
    let mut tx = pool.begin_write().await?;
    let changed = crate::lanes::pause::pause_in(&mut tx, rt, lane, by)
        .await
        .map_err(|error| RequestFailure::new(HOLD_UNCONFIRMED, format!("not held: {error}")))?;
    tx.commit().await?;
    rt.poke_wakes();
    Ok(changed)
}

pub async fn lane_held(pool: &SqlitePool, lane: &str) -> crate::error::Result<bool> {
    // `paused` is a scheduling sub-state of the goal; whether the lane is still open at all is
    // the lane's own status.
    Ok(crate::lanes::pause::is_paused(pool, lane).await?
        || sqlx::query_scalar::<_, bool>(&format!(
            "SELECT EXISTS(SELECT 1 FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key
          WHERE g.lane_key = ? AND g.run_state = 'paused' AND l.status NOT IN {}
        )",
            crate::lanes::view::ENDED_SQL
        ))
        .bind(lane)
        .fetch_one(pool)
        .await?)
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
