//! Which lanes are legacy history. No lane is launched or driven from here: work runs through a
//! supervisor goal.
use sqlx::SqlitePool;

use crate::error::Result;

/// Code of a refused drive, reopen or send to a legacy lane: one under a legacy goal contract, or
/// one of legacy origin ([`crate::supervisor::lane_origin::legacy_history_lane`]). The legacy intake
/// that drove such lanes is gone; the lane is history until an explicit adoption moves its work
/// to the unified supervisor.
pub use crate::lane_state::LEGACY_LANE_HISTORICAL;

/// Whether lane `key` is legacy history: of legacy origin, or under a legacy goal contract.
pub async fn legacy_history(pool: &SqlitePool, key: &str) -> Result<bool> {
    let goal: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lane_goal WHERE lane_key = ? AND mode <> 'off')",
    )
    .bind(key)
    .fetch_one(pool)
    .await?;
    Ok(goal || crate::supervisor::lane_origin::legacy_history_lane(pool, key).await?)
}
