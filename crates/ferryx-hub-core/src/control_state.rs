//! Persisted hub pause/stop flags and guard-check control framing shared across core/engine/http.
use serde_json::json;

use crate::error::Result;

pub const LAST_JOB_COUNT_KEY: &str = "last_job_count";

pub async fn job_count(conn: &mut sqlx::SqliteConnection) -> std::result::Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM scheduled_jobs) + (SELECT COUNT(*) FROM cron_jobs)",
    )
    .fetch_one(&mut *conn)
    .await
}

pub async fn store_job_count(
    conn: &mut sqlx::SqliteConnection,
    count: i64,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(LAST_JOB_COUNT_KEY)
    .bind(count.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn record_job_count(pool: &sqlx::SqlitePool) -> std::result::Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let count = job_count(&mut conn).await?;
    store_job_count(&mut conn, count).await
}

pub async fn set_paused(pool: &sqlx::SqlitePool, paused: bool) -> Result<()> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES('supervisor_paused', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(if paused { "1" } else { "0" })
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether the owner paused every supervisor action. A hub that never set it is not paused.
pub async fn is_paused(pool: &sqlx::SqlitePool) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM hub_meta WHERE key = 'supervisor_paused' AND value = '1')
             OR EXISTS(SELECT 1 FROM supervisor_stop)",
    )
    .fetch_one(pool)
    .await?)
}

/// Whether the owner stopped every supervisor action (`stop` until the matching resume).
pub async fn supervisor_stopped(pool: &sqlx::SqlitePool) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_stop)")
            .fetch_one(pool)
            .await?,
    )
}

pub async fn is_stopped(pool: &sqlx::SqlitePool) -> Result<bool> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = 'hub_stopped'")
            .fetch_optional(pool)
            .await?;
    Ok(value.as_deref() != Some("0"))
}

/// Whether the owner stopped the hub (`hub stop` persisted `hub_stopped=1`).
pub async fn stopped_by_owner(pool: &sqlx::SqlitePool) -> Result<bool> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = 'hub_stopped'")
            .fetch_optional(pool)
            .await?;
    Ok(value.as_deref() == Some("1"))
}

/// JSON control line for `ControlOp::GuardCheck`.
pub fn guard_check_control_line(
    token: &str,
    program: &str,
    argv: &[String],
    cwd: Option<&str>,
) -> String {
    let mut line = json!({
        "op": "guard_check",
        "token": token,
        "program": program,
        "argv": argv,
        "cwd": cwd,
    })
    .to_string();
    line.push('\n');
    line
}
