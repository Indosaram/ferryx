//! The lane projection.

use super::super::codec::{self, stamp};
use crate::Phase;
use ferryx_hub_core::lane_state::GOAL_CANCELLED_REASON;
use ferryx_hub_core::lane_state::GOAL_CONVERGED_REASON;
use sqlx::SqliteConnection;

use super::super::StoreError;
use crate::{Lane, LaneStatus, Work};

/// The lane row shows the work. A closed lane keeps its status.
pub(super) async fn write_lane(
    conn: &mut SqliteConnection,
    next: &Work,
    lane: &Lane,
    at: &str,
) -> Result<(), StoreError> {
    let (key, current): (String, String) = sqlx::query_as(
        "SELECT l.key, l.status FROM lanes l
           JOIN supervisor_goals g ON g.lane_key = l.key WHERE g.goal_id = ?",
    )
    .bind(&next.goal_id)
    .fetch_one(&mut *conn)
    .await?;
    let status = codec::lane_name(lane.status);
    if current != status && current != "closed" {
        sqlx::query("UPDATE lanes SET status = ?, updated_at = ? WHERE key = ?")
            .bind(status)
            .bind(at)
            .bind(&key)
            .execute(&mut *conn)
            .await?;
        let reason = match (lane.status, next.phase) {
            (LaneStatus::VerifiedDone, _) => GOAL_CONVERGED_REASON,
            (_, Phase::Cancelled) => GOAL_CANCELLED_REASON,
            _ => "work",
        };
        sqlx::query(
            "INSERT INTO lane_history(lane_key, at, from_status, to_status, reason)
             VALUES(?,?,?,?,?)",
        )
        .bind(&key)
        .bind(at)
        .bind(&current)
        .bind(status)
        .bind(reason)
        .execute(&mut *conn)
        .await?;
    }
    if let Some(claim) = &lane.claim {
        sqlx::query(
            "UPDATE lanes SET claim_evidence = ?, claim_at = ?, claim_objection_until = ?
              WHERE key = ?",
        )
        .bind(&claim.evidence_id)
        .bind(stamp(claim.claimed_at_ms)?)
        .bind(stamp(claim.objection_until_ms)?)
        .bind(&key)
        .execute(&mut *conn)
        .await?;
    } else {
        sqlx::query("UPDATE lanes SET claim_objection_until = NULL WHERE key = ?")
            .bind(&key)
            .execute(&mut *conn)
            .await?;
    }
    // The close is bound to the claim and contract revision it was decided for, as the lane
    // closer checks.
    let intent: Option<(Option<String>, i64)> = sqlx::query_as(
        "SELECT l.claim_at, g.revision FROM lanes l
           JOIN lane_goal g ON g.lane_key = l.key WHERE l.key = ?",
    )
    .bind(&key)
    .fetch_optional(&mut *conn)
    .await?;
    let close = match (&lane.close, intent) {
        (Some(close), Some((claim_at, revision))) => Some(
            serde_json::json!({
                "at": at,
                "evidence": close.evidence_id,
                "close_at": stamp(close.close_at_ms)?,
                "claim_at": claim_at,
                "contract_revision": revision,
            })
            .to_string(),
        ),
        _ => None,
    };
    sqlx::query("UPDATE lanes SET close_intent_json = ? WHERE key = ?")
        .bind(close)
        .bind(&key)
        .execute(conn)
        .await?;
    Ok(())
}
