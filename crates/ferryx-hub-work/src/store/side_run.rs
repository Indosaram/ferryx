//! Runs beside a goal's own attempt: a review of its work. No command decides about them and
//! they never move the goal; they share the run table so the owner sees them.

use sqlx::SqliteConnection;

use super::StoreError;

/// Records the start of the side run `run_id` of `goal_id`.
pub async fn open_side_run(
    conn: &mut SqliteConnection,
    goal_id: &str,
    run_id: &str,
    harness_id: &str,
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state,
                created_at)
         SELECT ?, ?, COALESCE(MAX(attempt), 0) + 1, ?, 'running', ?
           FROM supervisor_goal_runs WHERE goal_id = ?",
    )
    .bind(run_id)
    .bind(goal_id)
    .bind(harness_id)
    .bind(at)
    .bind(goal_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Ends a running side run as `state`. An ended one keeps its first end.
pub async fn end_side_run(
    conn: &mut SqliteConnection,
    run_id: &str,
    state: &str,
    failure: Option<&str>,
    at: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE supervisor_goal_runs SET state = ?, failure = ?, ended_at = ?
          WHERE run_id = ? AND state = 'running' AND instr(run_id, 'review:') = 1",
    )
    .bind(state)
    .bind(failure)
    .bind(at)
    .bind(run_id)
    .execute(conn)
    .await?;
    Ok(())
}
