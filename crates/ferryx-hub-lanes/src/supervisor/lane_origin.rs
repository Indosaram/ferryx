//! Where a lane came from: legacy intake, or a cron goal of the hub itself.
use sqlx::SqlitePool;

/// `hub_meta` key holding the highest lane rowid that is legacy history (see
/// [`legacy_history_lane`]). Written once, by the first conversion; never moved.
pub const LEGACY_LANE_MARK: &str = "supervisor_legacy_lane_mark";

/// Whether `lane_key` is legacy history: a lane the legacy intake owned (one that existed by the
/// mark [`convert_at_startup`] records, other than a cron remediation or tracker issue lane,
/// which the hub itself runs) that no adoption moved to the supervisor. Such a lane is never
/// driven, reopened or sent to again; only an adoption brings its work back. A hub without
/// legacy history has no mark and no such lane.
pub async fn legacy_history_lane(pool: &SqlitePool, lane_key: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lanes l
          WHERE l.key = ?
            AND l.rowid <= (SELECT CAST(value AS INTEGER) FROM hub_meta WHERE key = ?)
            AND substr(l.key, 1, length(?)) <> ?
            AND substr(l.key, 1, length(?)) <> ?
            AND l.lead_session_key <> 'tracker'
            AND NOT EXISTS(SELECT 1 FROM supervisor_goals g WHERE g.lane_key = l.key)
            AND NOT EXISTS(SELECT 1 FROM supervisor_requests r WHERE r.source_message_id = ? || l.key))",
    )
    .bind(lane_key)
    .bind(LEGACY_LANE_MARK)
    .bind(super::LANE_KEY_PREFIX)
    .bind(super::LANE_KEY_PREFIX)
    .bind(CRON_LANE_KEY_PREFIX)
    .bind(CRON_LANE_KEY_PREFIX)
    .bind(super::ADOPT_MESSAGE_PREFIX)
    .fetch_one(pool)
    .await
}

/// The conversation channel of the hub's own events.
pub const SYSTEM_CHANNEL: &str = "system";

/// Source id prefix (after `system:`) of a cron goal: `system:cron-problem-<problem id>`.
pub const CRON_SOURCE_PREFIX: &str = "cron-problem-";

/// True for the lane of a cron goal ([`is_cron_goal`]): the job's live checkout, where the
/// worker's fix stays uncommitted and unpushed by design (its grant has no Commit or Push).
pub async fn is_cron_lane(pool: &SqlitePool, lane_key: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_requests r
           JOIN supervisor_goals g ON g.goal_id = r.goal_id
          WHERE g.lane_key = ? AND r.source_adapter = 'system' AND r.source_message_id LIKE ?)",
    )
    .bind(lane_key)
    .bind(format!("{SYSTEM_CHANNEL}:{CRON_SOURCE_PREFIX}%"))
    .fetch_one(pool)
    .await
}

/// Every remediation lane key starts with this, so the one-live-lane reservation can find them.
pub const CRON_LANE_KEY_PREFIX: &str = "cron-fix-";

/// The lane whose admitted worktree `lane_key` works in: itself, or for a delivery repair the
/// repaired goal's lane, followed back to the first. The relation is the admission the hub
/// recorded for the repair (`supervisor::delivery_driver`) naming a stored delivery, so neither a
/// shared path nor anything a worker writes can claim it.
pub async fn tree_lane(pool: &SqlitePool, lane_key: &str) -> Result<String, sqlx::Error> {
    let mut lane = lane_key.to_owned();
    while let Some(repaired) = sqlx::query_scalar::<_, String>(
        "SELECT source.lane_key FROM supervisor_goals repair
           JOIN supervisor_requests r ON r.id =
                (SELECT MIN(id) FROM supervisor_requests WHERE goal_id = repair.goal_id)
           JOIN supervisor_deliveries d
                ON instr(r.source_message_id, 'system:delivery:' || d.goal_id || ':') = 1
           JOIN supervisor_goals source ON source.goal_id = d.goal_id
          WHERE repair.lane_key = ? AND r.source_adapter = 'system'",
    )
    .bind(&lane)
    .fetch_optional(pool)
    .await?
    {
        lane = repaired;
    }
    Ok(lane)
}
