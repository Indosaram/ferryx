//! The hub-loop fence of one lane.
use sqlx::SqlitePool;

use crate::request_failure::RequestFailure;
use crate::storage::WriteTx;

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
