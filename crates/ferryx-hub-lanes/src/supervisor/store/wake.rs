use crate::lanes::dispatch::BATCH_WINDOW_SECS;
use super::*;

pub type WakeRow = (
    i64,
    String,
    String,
    String,
    i64,
    i64,
    String,
    Option<String>,
    String,
);

pub const WAKE_COLUMNS: &str =
    "id, goal_id, cause, event_id, goal_revision, generation, due_at, consumed_at, created_at";

pub fn wake_from_row(row: WakeRow) -> Result<PendingWake, SupervisorError> {
    let (id, goal_id, cause, event_id, goal_revision, generation, due_at, consumed_at, created_at) =
        row;
    Ok(PendingWake {
        id,
        goal_id,
        cause: cause.parse()?,
        event_id,
        goal_revision,
        generation,
        due_at,
        consumed_at,
        created_at,
    })
}

/// Persists one wake for `goal` at its current revision and `generation`. A replay of the
/// same (goal, cause, event) returns the row already written.
pub async fn insert_wake(
    conn: &mut SqliteConnection,
    goal: &SupervisorGoal,
    generation: i64,
    cause: WakeCause,
    event_id: &str,
    due_at: &str,
) -> Result<PendingWake, SupervisorError> {
    sqlx::query(
        "INSERT INTO supervisor_pending_wakes(goal_id, cause, event_id, goal_revision, generation,
                due_at, created_at)
         VALUES(?,?,?,?,?,?,?) ON CONFLICT(goal_id, cause, event_id) DO NOTHING",
    )
    .bind(&goal.goal_id)
    .bind(cause.as_str())
    .bind(event_id)
    .bind(goal.revision)
    .bind(generation)
    .bind(due_at)
    .bind(now_rfc3339())
    .execute(&mut *conn)
    .await?;
    let sql = format!(
        "SELECT {WAKE_COLUMNS} FROM supervisor_pending_wakes
         WHERE goal_id = ? AND cause = ? AND event_id = ?"
    );
    let row: WakeRow = sqlx::query_as(&sql)
        .bind(&goal.goal_id)
        .bind(cause.as_str())
        .bind(event_id)
        .fetch_one(&mut *conn)
        .await?;
    wake_from_row(row)
}

/// Persists a wake for `goal_id` at its current revision and generation, due at `due_at`.
/// Replays of the same (goal, cause, event) return the row already written.
pub async fn enqueue_wake(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    cause: WakeCause,
    event_id: &str,
    due_at: DateTime<Utc>,
) -> Result<PendingWake, SupervisorError> {
    require_id("event id", event_id, MAX_ID_CHARS)?;
    let mut tx = pool.begin_write().await?;
    let goal = require_goal(&mut tx, goal_id).await?;
    let generation = require_binding(&mut tx, goal_id).await?.generation;
    let wake = insert_wake(
        &mut tx,
        &goal,
        generation,
        cause,
        event_id,
        &due_at.to_rfc3339(),
    )
    .await?;
    tx.commit().await?;
    rt.changes().announce(goal_id);
    Ok(wake)
}

/// Unconsumed wakes due by `due_by`, oldest first.
pub async fn pending_wakes(
    pool: &SqlitePool,
    due_by: DateTime<Utc>,
    limit: u32,
) -> Result<Vec<PendingWake>, SupervisorError> {
    let sql = format!(
        "SELECT {WAKE_COLUMNS} FROM supervisor_pending_wakes
         WHERE consumed_at IS NULL AND due_at <= ? ORDER BY due_at, id LIMIT ?"
    );
    let rows: Vec<WakeRow> = sqlx::query_as(&sql)
        .bind(due_by.to_rfc3339())
        .bind(i64::from(limit))
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(wake_from_row).collect()
}

/// Marks a wake consumed. Returns false when it was already consumed (another consumer won).
pub async fn consume_wake(pool: &SqlitePool, wake_id: i64) -> Result<bool, SupervisorError> {
    let updated = sqlx::query(
        "UPDATE supervisor_pending_wakes SET consumed_at = ? WHERE id = ? AND consumed_at IS NULL",
    )
    .bind(now_rfc3339())
    .bind(wake_id)
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() == 1)
}

pub fn batch_window() -> chrono::Duration {
    chrono::Duration::seconds(BATCH_WINDOW_SECS)
}

/// Queues an ordinary worker report for `goal_id`, received at `received_at`. It joins the
/// goal's batch: due one batch window after it arrived, admitted with the oldest. A replay of
/// the same event id is the same wake.
pub async fn report(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    event_id: &str,
    received_at: DateTime<Utc>,
) -> Result<PendingWake, SupervisorError> {
    let wake = enqueue_wake(
        pool,
        rt,
        goal_id,
        WakeCause::Report,
        event_id,
        received_at + batch_window(),
    )
    .await?;
    rt.poke_wakes();
    Ok(wake)
}

/// Persists an explicit deadline for `goal_id`; it wakes the goal once `due_at` passes.
pub async fn schedule_deadline(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    deadline_id: &str,
    due_at: DateTime<Utc>,
) -> Result<PendingWake, SupervisorError> {
    let wake = enqueue_wake(pool, rt, goal_id, WakeCause::Deadline, deadline_id, due_at).await?;
    rt.poke_wakes();
    Ok(wake)
}
