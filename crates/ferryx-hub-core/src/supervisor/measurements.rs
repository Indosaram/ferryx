//! Daily supervisor measurements (T7).
//!
//! A day is a UTC calendar date. Every row is a full recomputation from the durable source
//! tables, so a late-arriving event or a second rollup on the same day changes the same row
//! instead of counting anything twice. Nothing here infers a day from a caller's clock: the
//! caller passes the UTC `day` (`YYYY-MM-DD`) explicitly, which keeps the rollup testable and
//! lets startup backfill an earlier day.
//!
//! The raw wake samples are the exception: [`record_wake_latency`] appends one sample per
//! delivered wake turn, with `day` and `latency_ms` derived from the caller's observation.
//! The samples are kept, so a day can be rolled up again with the percentiles of every sample
//! that arrived after the first pass.
//!
//! No IO beyond SQLite, no model calls, no owner text: health surfaces a compact table of
//! counts and typed failure codes only.
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use sqlx::SqlitePool;

use crate::error::Result;
use crate::storage::now_rfc3339;

/// Columns of one daily row, in [`DailyMeasurements`] field order.
const COLUMNS: &str = "day, model_calls_total, model_calls_ok, model_calls_failed, \
    model_calls_by_cause_json, judge_calls_total, judge_calls_capped, owner_messages_total, \
    owner_messages_answered_60s, goals_admitted, lanes_opened, lanes_closed, lanes_rejected, \
    reminders_sent, holds_confirmed, wake_latency_p50_ms, wake_latency_p95_ms, \
    updated_at, memory_model_calls, owner_memories_stored";

/// One persisted row exactly as [`COLUMNS`] selects it. A named row, not a tuple: sqlx
/// implements `FromRow` for tuples only up to 16 columns.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Row {
    day: String,
    model_calls_total: i64,
    model_calls_ok: i64,
    model_calls_failed: i64,
    model_calls_by_cause_json: String,
    judge_calls_total: i64,
    judge_calls_capped: i64,
    owner_messages_total: i64,
    owner_messages_answered_60s: i64,
    goals_admitted: i64,
    lanes_opened: i64,
    lanes_closed: i64,
    lanes_rejected: i64,
    reminders_sent: i64,
    holds_confirmed: i64,
    wake_latency_p50_ms: Option<i64>,
    wake_latency_p95_ms: Option<i64>,
    updated_at: String,
    memory_model_calls: i64,
    owner_memories_stored: i64,
}

/// One UTC day of supervisor measurements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyMeasurements {
    pub day: String,
    pub model_calls_total: i64,
    pub model_calls_ok: i64,
    pub model_calls_failed: i64,
    /// JSON object of typed failure code -> failed call count.
    pub model_calls_by_cause: Value,
    pub judge_calls_total: i64,
    pub judge_calls_capped: i64,
    pub owner_messages_total: i64,
    pub owner_messages_answered_60s: i64,
    pub goals_admitted: i64,
    pub lanes_opened: i64,
    pub lanes_closed: i64,
    pub lanes_rejected: i64,
    pub reminders_sent: i64,
    pub holds_confirmed: i64,
    pub wake_latency_p50_ms: Option<i64>,
    pub wake_latency_p95_ms: Option<i64>,
    pub updated_at: String,
    /// Owner-memory engine turns (role `owner_ingest`: digests and explicit learning requests).
    pub memory_model_calls: i64,
    /// Owner-memory rows created that day (`supervisor_memory`).
    pub owner_memories_stored: i64,
}

/// Per-day goal completion metrics computed directly from `supervisor_goals`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyWorkMeasurements {
    pub admitted: i64,
    pub finished: i64,
    pub cancelled: i64,
    pub median_finish_ms: Option<i64>,
}

/// Live snapshot of open work and blocks past their escalation limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenWorkMeasurements {
    pub open_now: i64,
    /// JSON object of block kind -> count of open blocks past `escalate_at_ms`.
    pub open_past_limit: Value,
}

/// Sample of one delivered wake turn: the time from the wake's due time (or its creation
/// when it was immediate) to the turn's settle time. `day` names the UTC day of the wake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeSample {
    pub day: String,
    pub latency_ms: i64,
    pub created_at: String,
}

/// Records one wake latency. Every argument is caller-derived from durable wake rows, so a
/// retry of the same turn would insert a second sample; callers record a sample once, at the
/// settle transition (right after the transaction that settles the turn commits).
pub async fn record_wake_latency(
    pool: &SqlitePool,
    day: &str,
    latency_ms: i64,
    created_at: &str,
) -> Result<()> {
    validate_day(day)?;
    if latency_ms < 0 {
        return Err(crate::error::HubError::message(
            "wake latency cannot be negative",
        ));
    }
    sqlx::query("INSERT INTO supervisor_wake_latencies(day, latency_ms, created_at) VALUES(?,?,?)")
        .bind(day)
        .bind(latency_ms)
        .bind(created_at)
        .execute(pool)
        .await?;
    Ok(())
}

fn validate_day(day: &str) -> Result<()> {
    if day.len() != 10
        || day.as_bytes()[4] != b'-'
        || day.as_bytes()[7] != b'-'
        || !day
            .bytes()
            .enumerate()
            .all(|(i, byte)| i == 4 || i == 7 || byte.is_ascii_digit())
    {
        return Err(crate::error::HubError::message(format!(
            "measurement day must be YYYY-MM-DD: {day}"
        )));
    }
    Ok(())
}

/// Recomputes `day` from its source tables and writes the one row with that day's key.
/// Safe to repeat: all aggregates are over the whole day and the write is an upsert on `day`.
pub async fn rollup_day(pool: &SqlitePool, day: &str) -> Result<DailyMeasurements> {
    validate_day(day)?;
    let day_start = format!("{day}T00:00:00+00:00");
    let day_end = format!("{}T00:00:00+00:00", next_day(day)?);

    let model: (i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN outcome = 'ok' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN outcome <> 'ok' THEN 1 ELSE 0 END), 0)
         FROM supervisor_model_calls
         WHERE created_at >= ? AND created_at < ?",
    )
    .bind(&day_start)
    .bind(&day_end)
    .fetch_one(pool)
    .await?;

    let causes: Vec<(String, i64)> = sqlx::query_as(
        "SELECT outcome, COUNT(*) FROM supervisor_model_calls
         WHERE created_at >= ? AND created_at < ? AND outcome <> 'ok'
         GROUP BY outcome ORDER BY outcome",
    )
    .bind(&day_start)
    .bind(&day_end)
    .fetch_all(pool)
    .await?;
    let mut by_cause = Map::new();
    for (code, count) in causes {
        by_cause.insert(code, json!(count));
    }

    let judge: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN used_fallback = 1 THEN 1 ELSE 0 END), 0)
         FROM judge_calls WHERE substr(created_at, 1, 10) = ?",
    )
    .bind(day)
    .fetch_one(pool)
    .await?;

    let owners: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN answered_at IS NOT NULL
                    AND (julianday(answered_at) - julianday(admitted_at)) * 86400000 <= 60000
                    THEN 1 ELSE 0 END), 0)
         FROM owner_answer_obligations
         WHERE substr(admitted_at, 1, 10) = ?",
    )
    .bind(day)
    .fetch_one(pool)
    .await?;

    let goals: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_goals WHERE substr(created_at, 1, 10) = ?",
    )
    .bind(day)
    .fetch_one(pool)
    .await?;

    let lanes: (i64, i64, i64) = sqlx::query_as(
        "SELECT
            COALESCE(SUM(CASE WHEN substr(created_at, 1, 10) = ? THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN status IN ('verified_done','closed')
                    AND substr(updated_at, 1, 10) = ? THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN status IN ('not_done','failed')
                    AND substr(updated_at, 1, 10) = ? THEN 1 ELSE 0 END), 0)
         FROM lanes",
    )
    .bind(day)
    .bind(day)
    .bind(day)
    .fetch_one(pool)
    .await?;

    // Reminders are the owner-message SLA reminders: an obligation keeps the time of its last
    // reminder, so the day counts the owner messages that were reminded at least once that day.
    let reminders: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM owner_answer_obligations
         WHERE substr(last_reminded_at, 1, 10) = ?",
    )
    .bind(day)
    .fetch_one(pool)
    .await?;
    // A confirmed hold is the durable notice a held lane gets once when it works on; counting distinct
    // lanes keeps a retried notice from inflating the day's measure.
    let holds: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT lane_key) FROM lane_events
         WHERE kind = 'held_lane_active' AND substr(created_at, 1, 10) = ?",
    )
    .bind(day)
    .fetch_one(pool)
    .await?;

    let (p50, p95) = percentiles(pool, day).await?;

    // What learning cost and what it stored: owner-memory engine turns and new memory rows.
    let memory_calls: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_model_calls
         WHERE role = 'owner_ingest' AND created_at >= ? AND created_at < ?",
    )
    .bind(&day_start)
    .bind(&day_end)
    .fetch_one(pool)
    .await?;
    let memories_stored: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_memory
          WHERE kind NOT IN ('lesson','note') AND substr(created_at, 1, 10) = ?",
    )
    .bind(day)
    .fetch_one(pool)
    .await?;

    let now = now_rfc3339();
    let by_cause_json = serde_json::to_string(&Value::Object(by_cause))
        .map_err(|error| crate::error::HubError::message(error.to_string()))?;
    sqlx::query(&format!(
        "INSERT INTO supervisor_daily_measurements({COLUMNS}) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
         ON CONFLICT(day) DO UPDATE SET
            model_calls_total = excluded.model_calls_total,
            model_calls_ok = excluded.model_calls_ok,
            model_calls_failed = excluded.model_calls_failed,
            model_calls_by_cause_json = excluded.model_calls_by_cause_json,
            judge_calls_total = excluded.judge_calls_total,
            judge_calls_capped = excluded.judge_calls_capped,
            owner_messages_total = excluded.owner_messages_total,
            owner_messages_answered_60s = excluded.owner_messages_answered_60s,
            goals_admitted = excluded.goals_admitted,
            lanes_opened = excluded.lanes_opened,
            lanes_closed = excluded.lanes_closed,
            lanes_rejected = excluded.lanes_rejected,
            reminders_sent = excluded.reminders_sent,
            holds_confirmed = excluded.holds_confirmed,
            wake_latency_p50_ms = excluded.wake_latency_p50_ms,
            wake_latency_p95_ms = excluded.wake_latency_p95_ms,
            updated_at = excluded.updated_at,
            memory_model_calls = excluded.memory_model_calls,
            owner_memories_stored = excluded.owner_memories_stored"
    ))
    .bind(day)
    .bind(model.0)
    .bind(model.1)
    .bind(model.2)
    .bind(&by_cause_json)
    .bind(judge.0)
    .bind(judge.1)
    .bind(owners.0)
    .bind(owners.1)
    .bind(goals)
    .bind(lanes.0)
    .bind(lanes.1)
    .bind(lanes.2)
    .bind(reminders)
    .bind(holds)
    .bind(p50)
    .bind(p95)
    .bind(&now)
    .bind(memory_calls)
    .bind(memories_stored)
    .execute(pool)
    .await?;

    from_row(
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_daily_measurements WHERE day = ?"
        ))
        .bind(day)
        .fetch_one(pool)
        .await?,
    )
}

fn next_day(day: &str) -> Result<String> {
    let date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .map_err(|error| crate::error::HubError::message(error.to_string()))?;
    Ok(date
        .succ_opt()
        .ok_or_else(|| crate::error::HubError::message("date overflow"))?
        .format("%Y-%m-%d")
        .to_string())
}

fn from_row(row: Row) -> Result<DailyMeasurements> {
    Ok(DailyMeasurements {
        day: row.day,
        model_calls_total: row.model_calls_total,
        model_calls_ok: row.model_calls_ok,
        model_calls_failed: row.model_calls_failed,
        model_calls_by_cause: serde_json::from_str(&row.model_calls_by_cause_json)
            .map_err(|error| crate::error::HubError::message(error.to_string()))?,
        judge_calls_total: row.judge_calls_total,
        judge_calls_capped: row.judge_calls_capped,
        owner_messages_total: row.owner_messages_total,
        owner_messages_answered_60s: row.owner_messages_answered_60s,
        goals_admitted: row.goals_admitted,
        lanes_opened: row.lanes_opened,
        lanes_closed: row.lanes_closed,
        lanes_rejected: row.lanes_rejected,
        reminders_sent: row.reminders_sent,
        holds_confirmed: row.holds_confirmed,
        wake_latency_p50_ms: row.wake_latency_p50_ms,
        wake_latency_p95_ms: row.wake_latency_p95_ms,
        updated_at: row.updated_at,
        memory_model_calls: row.memory_model_calls,
        owner_memories_stored: row.owner_memories_stored,
    })
}

/// Percentiles by nearest rank over that day's raw samples: the sample at `ceil(p/100 * n)`,
/// 1-based and clamped to the sample set. For an even count that makes `p50` the lower median,
/// and for any count `p95` is the first sample at or past the 95th percentile.
pub async fn percentiles(pool: &SqlitePool, day: &str) -> Result<(Option<i64>, Option<i64>)> {
    let mut samples: Vec<i64> = sqlx::query_scalar(
        "SELECT latency_ms FROM supervisor_wake_latencies WHERE day = ? ORDER BY latency_ms, id",
    )
    .bind(day)
    .fetch_all(pool)
    .await?;
    if samples.is_empty() {
        return Ok((None, None));
    }
    samples.sort_unstable();
    let p50 = nearest_rank(&samples, 50);
    let p95 = nearest_rank(&samples, 95);
    Ok((Some(p50), Some(p95)))
}

fn nearest_rank(sorted: &[i64], percentile: usize) -> i64 {
    // ceil(n * p / 100) in integer arithmetic: round up at least one rank, so a single sample
    // reports itself and a 1-in-5 slowest sample is the p95.
    let rank = (sorted.len() * percentile).div_ceil(100);
    let rank = rank.clamp(1, sorted.len());
    sorted[rank - 1]
}

/// The persisted measurements of the last `days` days, oldest first, including days with no
/// rollup row yet (reported as an all-zero row with no samples).
pub async fn last_n_days(pool: &SqlitePool, days: usize) -> Result<Vec<DailyMeasurements>> {
    let days = days.clamp(1, 31);
    let today = Utc::now().date_naive();
    let mut result = Vec::with_capacity(days);
    for offset in (0..days).rev() {
        let day = today
            .checked_sub_signed(chrono::Duration::days(i64::try_from(offset).unwrap_or(31)))
            .unwrap_or(today)
            .format("%Y-%m-%d")
            .to_string();
        let row: Option<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_daily_measurements WHERE day = ?"
        ))
        .bind(&day)
        .fetch_optional(pool)
        .await?;
        result.push(match row {
            Some(row) => from_row(row)?,
            None => DailyMeasurements {
                day,
                model_calls_total: 0,
                model_calls_ok: 0,
                model_calls_failed: 0,
                model_calls_by_cause: json!({}),
                judge_calls_total: 0,
                judge_calls_capped: 0,
                owner_messages_total: 0,
                owner_messages_answered_60s: 0,
                goals_admitted: 0,
                lanes_opened: 0,
                lanes_closed: 0,
                lanes_rejected: 0,
                reminders_sent: 0,
                holds_confirmed: 0,
                wake_latency_p50_ms: None,
                wake_latency_p95_ms: None,
                updated_at: String::new(),
                memory_model_calls: 0,
                owner_memories_stored: 0,
            },
        });
    }
    Ok(result)
}

/// Rounds a count to an integer percent. A zero denominator has no rate: callers show `-`.
fn percent(part: i64, whole: i64) -> Option<i64> {
    if whole == 0 {
        None
    } else {
        Some((part.saturating_mul(100) + whole / 2) / whole)
    }
}

/// A compact ASCII table for `ferryx-cli hub health` and the control status reply. Each cell
/// is a count or percentage; no owner text is ever included. The `p50/p95` column is shared.
pub fn format_health_table(days: &[DailyMeasurements]) -> String {
    let mut lines = Vec::with_capacity(days.len() + 2);
    lines.push(format!(
        "{:<10} {:>6} {:>6} {:>6} {:>6} {:>5} {:>4} {:>4} {:>4} {:>4} {:>4} {:>9}",
        "day",
        "model",
        "fail%",
        "judge",
        "cap%",
        "goal",
        "open",
        "shut",
        "rej",
        "rem",
        "hold",
        "wake p50/p95"
    ));
    lines.push(format!(
        "{:<10} {:>6} {:>6} {:>6} {:>6} {:>5} {:>4} {:>4} {:>4} {:>4} {:>4} {:>9}",
        "-", "-", "-", "-", "-", "-", "-", "-", "-", "-", "-", "-"
    ));
    for day in days {
        lines.push(format!(
            "{:<10} {:>6} {:>6} {:>6} {:>6} {:>5} {:>4} {:>4} {:>4} {:>4} {:>4} {:>9}",
            day.day,
            day.model_calls_total,
            percent(day.model_calls_failed, day.model_calls_total)
                .map_or_else(|| "-".to_owned(), |rate| format!("{rate}%")),
            day.judge_calls_total,
            percent(day.judge_calls_capped, day.judge_calls_total)
                .map_or_else(|| "-".to_owned(), |rate| format!("{rate}%")),
            day.goals_admitted,
            day.lanes_opened,
            day.lanes_closed,
            day.lanes_rejected,
            day.reminders_sent,
            day.holds_confirmed,
            match (day.wake_latency_p50_ms, day.wake_latency_p95_ms) {
                (Some(p50), Some(p95)) => format!("{p50}/{p95}"),
                _ => "-".to_owned(),
            }
        ));
    }
    lines.join("\n")
}

/// Computes one UTC day's goal completion metrics from `supervisor_goals`.
pub async fn daily_work_measurements(
    pool: &SqlitePool,
    day: &str,
) -> Result<DailyWorkMeasurements> {
    validate_day(day)?;
    let (admitted, finished, cancelled): (i64, i64, i64) = sqlx::query_as(
        "SELECT
            COALESCE(SUM(CASE WHEN substr(created_at, 1, 10) = ? THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN phase = 'done'
                    AND substr(updated_at, 1, 10) = ? THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN phase = 'cancelled'
                    AND substr(updated_at, 1, 10) = ? THEN 1 ELSE 0 END), 0)
         FROM supervisor_goals",
    )
    .bind(day)
    .bind(day)
    .bind(day)
    .fetch_one(pool)
    .await?;

    let finish_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT created_at, updated_at FROM supervisor_goals
         WHERE phase = 'done' AND substr(updated_at, 1, 10) = ?",
    )
    .bind(day)
    .fetch_all(pool)
    .await?;
    let mut durations = Vec::with_capacity(finish_rows.len());
    for (created_at, updated_at) in finish_rows {
        if let (Ok(start), Ok(end)) = (
            DateTime::parse_from_rfc3339(&created_at),
            DateTime::parse_from_rfc3339(&updated_at),
        ) {
            let ms = end.signed_duration_since(start).num_milliseconds();
            if ms >= 0 {
                durations.push(ms);
            }
        }
    }
    durations.sort_unstable();
    let median_finish_ms = if durations.is_empty() {
        None
    } else {
        Some(nearest_rank(&durations, 50))
    };

    Ok(DailyWorkMeasurements {
        admitted,
        finished,
        cancelled,
        median_finish_ms,
    })
}

/// Computes live open goal counts and open blocks past their escalation limit at `now_ms`.
pub async fn open_work_measurements(
    pool: &SqlitePool,
    now_ms: i64,
) -> Result<OpenWorkMeasurements> {
    let open_now: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_goals
         WHERE phase NOT IN ('done', 'cancelled')",
    )
    .fetch_one(pool)
    .await?;

    let past: Vec<(String, i64)> = sqlx::query_as(
        "SELECT kind, COUNT(*) FROM work_blocks
         WHERE closed_at_ms IS NULL
           AND escalate_at_ms IS NOT NULL
           AND escalate_at_ms <= ?
         GROUP BY kind
         ORDER BY kind",
    )
    .bind(now_ms)
    .fetch_all(pool)
    .await?;

    let mut open_past_limit = Map::new();
    for (kind, count) in past {
        open_past_limit.insert(kind, json!(count));
    }

    Ok(OpenWorkMeasurements {
        open_now,
        open_past_limit: Value::Object(open_past_limit),
    })
}

/// The health JSON object: a compact table plus machine-readable daily rows and live work counts.
/// Used by both the control status reply and the dashboard health endpoint so they never diverge.
pub async fn health_summary(pool: &SqlitePool) -> Result<Value> {
    health_summary_at(pool, Utc::now().timestamp_millis()).await
}

/// [`health_summary`] evaluated at an explicit `now_ms` (Unix epoch milliseconds).
pub async fn health_summary_at(pool: &SqlitePool, now_ms: i64) -> Result<Value> {
    let days = last_n_days(pool, 7).await?;
    let table = format_health_table(&days);
    let mut rows = Vec::with_capacity(days.len());
    let mut latest_work = DailyWorkMeasurements {
        admitted: 0,
        finished: 0,
        cancelled: 0,
        median_finish_ms: None,
    };
    for day in &days {
        let work = daily_work_measurements(pool, &day.day).await?;
        rows.push(json!({
            "day": day.day,
            "model_calls_total": day.model_calls_total,
            "model_calls_ok": day.model_calls_ok,
            "model_calls_failed": day.model_calls_failed,
            "model_calls_by_cause": day.model_calls_by_cause,
            "judge_calls_total": day.judge_calls_total,
            "judge_calls_capped": day.judge_calls_capped,
            "owner_messages_total": day.owner_messages_total,
            "owner_messages_answered_60s": day.owner_messages_answered_60s,
            "goals_admitted": day.goals_admitted,
            "lanes_opened": day.lanes_opened,
            "lanes_closed": day.lanes_closed,
            "lanes_rejected": day.lanes_rejected,
            "reminders_sent": day.reminders_sent,
            "holds_confirmed": day.holds_confirmed,
            "wake_latency_p50_ms": day.wake_latency_p50_ms,
            "wake_latency_p95_ms": day.wake_latency_p95_ms,
            "memory_model_calls": day.memory_model_calls,
            "owner_memories_stored": day.owner_memories_stored,
            "admitted": work.admitted,
            "finished": work.finished,
            "cancelled": work.cancelled,
            "medianFinishMs": work.median_finish_ms,
        }));
        latest_work = work;
    }
    let open = open_work_measurements(pool, now_ms).await?;
    Ok(json!({
        "table": table,
        "days": rows,
        "admitted": latest_work.admitted,
        "finished": latest_work.finished,
        "cancelled": latest_work.cancelled,
        "medianFinishMs": latest_work.median_finish_ms,
        "openNow": open.open_now,
        "openPastLimit": open.open_past_limit,
    }))
}

/// Recomputes one day at startup from the durable tables. The upsert makes a restart or a
/// second process repeating the same day harmless. Failures are logged and never keep the
/// hub from starting: measurements are observability, not admission state.
pub async fn rollup_on_start(pool: &SqlitePool, day: &str) {
    match rollup_day(pool, day).await {
        Ok(measured) => tracing::info!(day = %measured.day, "supervisor measurements rolled up"),
        Err(error) => tracing::warn!(%error, day = %day, "supervisor measurement rollup failed"),
    }
}

/// One pass recomputes the day that just ended and today: a write that landed just before
/// midnight is readable after it, and today's row follows the running hub.
pub fn rollup_days(now: DateTime<Utc>) -> [String; 2] {
    let today = now.date_naive();
    let yesterday = today.pred_opt().unwrap_or(today);
    [
        yesterday.format("%Y-%m-%d").to_string(),
        today.format("%Y-%m-%d").to_string(),
    ]
}

/// Boot rollup, then one pass an hour for the life of the hub. Each pass is a recomputation,
/// so the interval only bounds how stale the health table is, never what it counts.
pub async fn serve(pool: SqlitePool) {
    loop {
        for day in rollup_days(Utc::now()) {
            match rollup_day(&pool, &day).await {
                Ok(_) => tracing::debug!(day = %day, "supervisor measurements rolled up"),
                Err(error) => {
                    tracing::warn!(%error, day = %day, "supervisor measurement rollup failed")
                }
            }
        }
        tokio::time::sleep(ROLLUP_INTERVAL).await;
    }
}

/// How often [`serve`] recomputes the running day.
const ROLLUP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// How a wake's latency is measured from its durable rows. Immediate wakes use `created_at`;
/// a deferred wake starts at `due_at`. A negative or unparsable duration is not recorded.
pub fn wake_latency_ms(
    due_at: Option<&str>,
    created_at: &str,
    settled_at: DateTime<Utc>,
) -> Option<(String, i64)> {
    let started = wake_start(due_at, created_at)?;
    let ms = settled_at.signed_duration_since(started).num_milliseconds();
    if ms < 0 {
        return None;
    }
    Some((started.format("%Y-%m-%d").to_string(), ms))
}

/// The instant a wake started waiting: its `due_at` when it was deferred, its `created_at`
/// when it was due at once. `None` when neither timestamp parses.
pub fn wake_start(due_at: Option<&str>, created_at: &str) -> Option<DateTime<Utc>> {
    let text = due_at.unwrap_or(created_at);
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage;

    async fn pool() -> SqlitePool {
        storage::memory().await.expect("memory migrations apply")
    }

    async fn seed(pool: &SqlitePool, day: &str) {
        let date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").expect("day");
        // Everything that must fall outside the seeded day sits one UTC day before it, so the
        // fixture holds whatever day the caller names.
        let other = date
            .pred_opt()
            .unwrap_or(date)
            .format("%Y-%m-%d")
            .to_string();
        // Model calls: two ok, one MHC_PROTOCOL, one MHC_ENGINE_EXITED; another day's call
        // must never leak into this day's row.
        for (id, outcome, at) in [
            ("ok1", "ok", format!("{day}T00:01:00+00:00")),
            ("ok2", "ok", format!("{day}T23:59:59+00:00")),
            ("p1", "MHC_PROTOCOL", format!("{day}T12:00:00+00:00")),
            ("e1", "MHC_ENGINE_EXITED", format!("{day}T12:00:01+00:00")),
            ("other", "MHC_QUOTA", format!("{other}T12:00:00+00:00")),
        ] {
            sqlx::query(
                "INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at)
                 VALUES(?, 'r', 1, ?, 1, ?)",
            )
            .bind(id)
            .bind(outcome)
            .bind(&at)
            .execute(pool)
            .await
            .expect("seed model call");
        }
        // Judges: three calls, one capped on this day; the capped call on another day is out.
        for (id, fallback, at) in [
            ("j1", 0, format!("{day}T01:00:00+00:00")),
            ("j2", 1, format!("{day}T02:00:00+00:00")),
            ("j3", 0, format!("{day}T03:00:00+00:00")),
            ("j4", 1, format!("{other}T03:00:00+00:00")),
        ] {
            sqlx::query(
                "INSERT INTO judge_calls(id, purpose, kind, ms, outcome, used_fallback, created_at)
                 VALUES(?, 'inbox_class', 'choice', 1, 'ok', ?, ?)",
            )
            .bind(id)
            .bind(fallback)
            .bind(&at)
            .execute(pool)
            .await
            .expect("seed judge call");
        }
        // Owner obligations: one answered in 2 s, one in 61 s, one unanswered but reminded on
        // this day, one reminded on another day.
        for (id, admitted, answered, reminded) in [
            (
                "o1",
                format!("{day}T00:00:00+00:00"),
                Some(format!("{day}T00:00:02+00:00")),
                None,
            ),
            (
                "o2",
                format!("{day}T00:00:00+00:00"),
                Some(format!("{day}T00:01:01+00:00")),
                None,
            ),
            (
                "o3",
                format!("{day}T00:00:00+00:00"),
                None,
                Some(format!("{day}T00:01:00+00:00")),
            ),
            (
                "o4",
                format!("{day}T00:00:00+00:00"),
                None,
                Some(format!("{other}T00:01:00+00:00")),
            ),
        ] {
            sqlx::query(
                "INSERT INTO owner_answer_obligations(adapter, conversation_id, source_message_id,
                     admitted_at, answered_at, last_reminded_at)
                 VALUES('slack', 'c', ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(&admitted)
            .bind(answered)
            .bind(reminded)
            .execute(pool)
            .await
            .expect("seed obligation");
        }
        sqlx::query(
            "INSERT INTO supervisor_identity(supervisor_id, owner_principal, created_at)
             VALUES('11111111-1111-4111-8111-111111111111', 'owner', ?)",
        )
        .bind(format!("{day}T00:00:00+00:00"))
        .execute(pool)
        .await
        .expect("seed identity");
        sqlx::query(
            "INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at)
             VALUES('22222222-2222-4222-8222-222222222222',
                    '11111111-1111-4111-8111-111111111111', 'p', 'repo', ?)",
        )
        .bind(format!("{day}T00:00:00+00:00"))
        .execute(pool)
        .await
        .expect("seed project");
        // Lanes first: lane_goal and supervisor_goals reference them (foreign keys are on).
        // One lane opened today, one closed today, one rejected today, one unrelated.
        for (key, created, updated, status) in [
            (
                "l-open",
                format!("{day}T00:00:00+00:00"),
                format!("{day}T00:00:00+00:00"),
                "working",
            ),
            (
                "l-close",
                format!("{other}T00:00:00+00:00"),
                format!("{day}T05:00:00+00:00"),
                "closed",
            ),
            (
                "l-reject",
                format!("{other}T00:00:00+00:00"),
                format!("{day}T05:00:00+00:00"),
                "failed",
            ),
            (
                "l-other",
                format!("{other}T00:00:00+00:00"),
                format!("{other}T05:00:00+00:00"),
                "closed",
            ),
            (
                "k-33333333-3333-4333-8333-333333333333",
                format!("{other}T00:00:00+00:00"),
                format!("{other}T00:00:00+00:00"),
                "queued",
            ),
            (
                "k-44444444-4444-4444-8444-444444444444",
                format!("{other}T00:00:00+00:00"),
                format!("{other}T00:00:00+00:00"),
                "queued",
            ),
        ] {
            sqlx::query(
                "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals,
                     last_activity_at, created_at, updated_at)
                 VALUES(?, 't', 'lead', '/w', 'lead', ?, '', ?, ?, ?)",
            )
            .bind(key)
            .bind(status)
            .bind(&updated)
            .bind(&created)
            .bind(&updated)
            .execute(pool)
            .await
            .expect("seed lane");
        }
        // One goal admitted this day, one from a previous day.
        for lane_key in [
            "k-33333333-3333-4333-8333-333333333333",
            "k-44444444-4444-4444-8444-444444444444",
        ] {
            sqlx::query("INSERT INTO lane_goal(lane_key, updated_at) VALUES(?, ?)")
                .bind(lane_key)
                .bind(format!("{day}T00:00:00+00:00"))
                .execute(pool)
                .await
                .expect("seed lane goal");
        }
        for (id, created) in [
            (
                "33333333-3333-4333-8333-333333333333",
                format!("{day}T00:00:00+00:00"),
            ),
            (
                "44444444-4444-4444-8444-444444444444",
                format!("{other}T00:00:00+00:00"),
            ),
        ] {
            sqlx::query(
                "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key,
                     owner_principal, created_at, updated_at)
                 VALUES(?, '11111111-1111-4111-8111-111111111111',
                        '22222222-2222-4222-8222-222222222222', ?, 'owner', ?, ?)",
            )
            .bind(id)
            .bind(format!("k-{id}"))
            .bind(&created)
            .bind(&created)
            .execute(pool)
            .await
            .expect("seed goal");
        }
        // One confirmed hold notice on this day, twice (a retried notice is one lane).
        for kind in ["held_lane_active", "held_lane_active"] {
            sqlx::query(
                "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at)
                 VALUES(?, 'lead', ?, 'x', ?)",
            )
            .bind("l-open")
            .bind(kind)
            .bind(format!("{day}T06:00:00+00:00"))
            .execute(pool)
            .await
            .expect("seed lane event");
        }
        // Five samples with an intentional odd count: p50 is the third sample (200), p95 the
        // fifth (500).
        for latency in [10, 100, 200, 300, 500] {
            record_wake_latency(pool, day, latency, &format!("{day}T07:00:00+00:00"))
                .await
                .expect("seed wake latency");
        }
    }

    /// The measured values only: the write stamp is the one field a re-rollup moves.
    fn metrics(measured: &DailyMeasurements) -> DailyMeasurements {
        let mut copy = measured.clone();
        copy.updated_at.clear();
        copy
    }

    #[tokio::test]
    async fn rollup_reads_every_source_table_and_records_typed_failures() {
        let pool = pool().await;
        let day = "2026-11-27";
        seed(&pool, day).await;
        let measured = rollup_day(&pool, day).await.expect("rollup succeeds");
        assert_eq!(measured.model_calls_total, 4);
        assert_eq!(measured.model_calls_ok, 2);
        assert_eq!(measured.model_calls_failed, 2);
        assert_eq!(
            measured.model_calls_by_cause,
            json!({
                "MHC_ENGINE_EXITED": 1,
                "MHC_PROTOCOL": 1,
            })
        );
        assert_eq!(measured.judge_calls_total, 3);
        assert_eq!(measured.judge_calls_capped, 1);
        assert_eq!(measured.owner_messages_total, 4);
        assert_eq!(measured.owner_messages_answered_60s, 1);
        assert_eq!(measured.goals_admitted, 1);
        assert_eq!(measured.lanes_opened, 1);
        assert_eq!(measured.lanes_closed, 1);
        assert_eq!(measured.lanes_rejected, 1);
        assert_eq!(measured.reminders_sent, 1);
        assert_eq!(measured.holds_confirmed, 1);
        assert_eq!(measured.wake_latency_p50_ms, Some(200));
        assert_eq!(measured.wake_latency_p95_ms, Some(500));
    }

    #[tokio::test]
    async fn rerollup_is_idempotent_even_after_new_source_rows() {
        let pool = pool().await;
        let day = "2026-11-27";
        seed(&pool, day).await;
        let first = rollup_day(&pool, day).await.expect("first rollup");
        let row_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_daily_measurements WHERE day = ?")
                .bind(day)
                .fetch_one(&pool)
                .await
                .expect("count rows");
        assert_eq!(row_count, 1);
        let again = rollup_day(&pool, day).await.expect("second rollup");
        // Every measure is identical; only the row's write stamp moves.
        assert_eq!(metrics(&first), metrics(&again));

        sqlx::query(
            "INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at)
             VALUES('late', 'r', 1, 'MHC_QUOTA', 1, ?)",
        )
        .bind(format!("{day}T23:59:59+00:00"))
        .execute(&pool)
        .await
        .expect("late row");
        let updated = rollup_day(&pool, day).await.expect("third rollup");
        assert_eq!(updated.model_calls_total, 5);
        assert_eq!(updated.model_calls_failed, 3);
        assert_eq!(
            updated.model_calls_by_cause,
            json!({
                "MHC_ENGINE_EXITED": 1,
                "MHC_PROTOCOL": 1,
                "MHC_QUOTA": 1,
            })
        );
        let row_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_daily_measurements WHERE day = ?")
                .bind(day)
                .fetch_one(&pool)
                .await
                .expect("count rows");
        assert_eq!(row_count, 1, "one row per UTC day");
    }

    #[tokio::test]
    async fn percentiles_cover_empty_one_even_and_odd_samples() {
        let pool = pool().await;
        assert_eq!(
            percentiles(&pool, "2026-11-27").await.expect("empty"),
            (None, None)
        );
        record_wake_latency(&pool, "2026-11-27", 42, "2026-11-27T00:00:00+00:00")
            .await
            .expect("one sample");
        assert_eq!(
            percentiles(&pool, "2026-11-27").await.expect("one"),
            (Some(42), Some(42))
        );
        for latency in [10, 100] {
            record_wake_latency(&pool, "2026-11-27", latency, "2026-11-27T00:00:00+00:00")
                .await
                .expect("more samples");
        }
        // 10, 42, 100: p50 = 42, p95 = 100.
        assert_eq!(
            percentiles(&pool, "2026-11-27").await.expect("three"),
            (Some(42), Some(100))
        );
        assert_eq!(nearest_rank(&[10, 100, 200, 300, 500], 50), 200);
        assert_eq!(nearest_rank(&[10, 100, 200, 300, 500], 95), 500);
        assert_eq!(
            nearest_rank(&[10, 100, 200, 300], 50),
            100,
            "even count: lower median"
        );
        assert_eq!(nearest_rank(&[10, 100, 200, 300], 95), 300);
    }

    #[test]
    fn rollup_days_cover_the_previous_and_current_utc_day() {
        let now = DateTime::parse_from_rfc3339("2026-11-29T00:10:00+00:00")
            .expect("timestamp")
            .with_timezone(&Utc);
        assert_eq!(
            rollup_days(now),
            ["2026-11-28".to_owned(), "2026-11-29".to_owned()]
        );
        let first = DateTime::parse_from_rfc3339("2026-03-01T23:00:00+00:00")
            .expect("timestamp")
            .with_timezone(&Utc);
        assert_eq!(
            rollup_days(first),
            ["2026-02-28".to_owned(), "2026-03-01".to_owned()]
        );
    }

    #[test]
    fn wake_latency_uses_due_time_and_never_goes_negative() {
        let settled = DateTime::parse_from_rfc3339("2026-11-27T00:01:30+00:00")
            .expect("timestamp")
            .with_timezone(&Utc);
        assert_eq!(
            wake_latency_ms(
                Some("2026-11-27T00:01:00+00:00"),
                "2026-11-26T23:59:00+00:00",
                settled
            ),
            Some(("2026-11-27".to_owned(), 30_000))
        );
        let later = DateTime::parse_from_rfc3339("2026-11-27T00:02:00+00:00")
            .expect("timestamp")
            .with_timezone(&Utc);
        assert_eq!(
            wake_latency_ms(None, "2026-11-27T00:01:00+00:00", later),
            Some(("2026-11-27".to_owned(), 60_000))
        );
        assert_eq!(
            wake_latency_ms(None, "2026-11-27T00:03:00+00:00", later),
            None
        );
        assert!(validate_day("2026-11-27").is_ok());
        assert!(validate_day("2026-11-2").is_err());
    }

    #[tokio::test]
    async fn last_n_days_and_health_table_cover_seven_days_oldest_first() {
        let pool = pool().await;
        let days = last_n_days(&pool, 7).await.expect("seven days");
        assert_eq!(days.len(), 7);
        assert!(
            days.first().expect("oldest").day <= days.last().expect("newest").day,
            "oldest first"
        );
        let today = Utc::now().format("%Y-%m-%d").to_string();
        seed(&pool, &today).await;
        rollup_day(&pool, &today).await.expect("rollup today");
        let summary = health_summary(&pool).await.expect("health summary");
        let table = summary["table"].as_str().expect("table").to_owned();
        assert!(table.starts_with("day       "));
        assert!(table.contains("wake p50/p95"));
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 9, "header, separator, seven days");
        let rows = summary["days"].as_array().expect("rows");
        assert_eq!(rows.len(), 7);
        // The seeded day is in the window with its measured values, whatever day the test runs.
        let today_row = rows
            .iter()
            .find(|row| row["day"] == json!(today))
            .expect("today's row in the window");
        assert_eq!(today_row["model_calls_total"], 4);
        assert_eq!(today_row["model_calls_by_cause"]["MHC_PROTOCOL"], 1);
    }

    #[test]
    fn health_table_formats_counts_rates_and_missing_percentiles() {
        let rows = vec![
            DailyMeasurements {
                day: "2026-11-26".to_owned(),
                model_calls_total: 10,
                model_calls_failed: 3,
                judge_calls_total: 0,
                judge_calls_capped: 0,
                goals_admitted: 1,
                lanes_opened: 2,
                lanes_closed: 3,
                lanes_rejected: 4,
                reminders_sent: 5,
                holds_confirmed: 6,
                wake_latency_p50_ms: Some(120),
                wake_latency_p95_ms: Some(480),
                model_calls_ok: 7,
                model_calls_by_cause: json!({}),
                owner_messages_total: 0,
                owner_messages_answered_60s: 0,
                updated_at: String::new(),
                memory_model_calls: 0,
                owner_memories_stored: 0,
            },
            DailyMeasurements {
                day: "2026-11-27".to_owned(),
                model_calls_total: 0,
                model_calls_failed: 0,
                judge_calls_total: 0,
                judge_calls_capped: 0,
                goals_admitted: 0,
                lanes_opened: 0,
                lanes_closed: 0,
                lanes_rejected: 0,
                reminders_sent: 0,
                holds_confirmed: 0,
                wake_latency_p50_ms: None,
                wake_latency_p95_ms: None,
                model_calls_ok: 0,
                model_calls_by_cause: json!({}),
                owner_messages_total: 0,
                owner_messages_answered_60s: 0,
                updated_at: String::new(),
                memory_model_calls: 0,
                owner_memories_stored: 0,
            },
        ];
        let table = format_health_table(&rows);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[2].contains("30%"), "{table}");
        assert!(lines[2].contains("120/480"), "{table}");
        assert!(lines[3].contains("      -"), "{table}");
        assert!(table.is_ascii(), "health table stays ASCII");
        assert_eq!(percent(3, 10), Some(30));
        assert_eq!(percent(0, 0), None);
    }

    #[tokio::test]
    async fn work_measurements_and_health_summary_count_phases_and_past_limit_blocks() {
        let pool = pool().await;
        let today = Utc::now().format("%Y-%m-%d").to_string();
        let yesterday = Utc::now()
            .date_naive()
            .pred_opt()
            .expect("yesterday")
            .format("%Y-%m-%d")
            .to_string();
        sqlx::query(
            "INSERT INTO supervisor_identity(supervisor_id, owner_principal, created_at)
             VALUES('11111111-1111-4111-8111-111111111111', 'owner', ?)",
        )
        .bind(format!("{today}T00:00:00+00:00"))
        .execute(&pool)
        .await
        .expect("seed identity");
        sqlx::query(
            "INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at)
             VALUES('22222222-2222-4222-8222-222222222222',
                    '11111111-1111-4111-8111-111111111111', 'p', 'repo', ?)",
        )
        .bind(format!("{today}T00:00:00+00:00"))
        .execute(&pool)
        .await
        .expect("seed project");

        let goals = [
            (
                "g-done-1",
                "done",
                format!("{today}T01:00:00+00:00"),
                format!("{today}T01:00:10+00:00"),
            ),
            (
                "g-done-2",
                "done",
                format!("{today}T02:00:00+00:00"),
                format!("{today}T02:00:30+00:00"),
            ),
            (
                "g-done-3",
                "done",
                format!("{today}T03:00:00+00:00"),
                format!("{today}T03:00:50+00:00"),
            ),
            (
                "g-cancel",
                "cancelled",
                format!("{today}T04:00:00+00:00"),
                format!("{today}T04:05:00+00:00"),
            ),
            (
                "g-open",
                "queued",
                format!("{today}T05:00:00+00:00"),
                format!("{today}T05:00:00+00:00"),
            ),
            (
                "g-prev-done",
                "done",
                format!("{yesterday}T01:00:00+00:00"),
                format!("{yesterday}T01:01:00+00:00"),
            ),
        ];
        for (id, phase, created, updated) in &goals {
            let lane_key = format!("k-{id}");
            sqlx::query(
                "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status,
                     done_signals, last_activity_at, created_at, updated_at)
                 VALUES(?, 't', 'lead', '/w', 'lead', 'queued', '', ?, ?, ?)",
            )
            .bind(&lane_key)
            .bind(updated)
            .bind(created)
            .bind(updated)
            .execute(&pool)
            .await
            .expect("seed lane");
            sqlx::query("INSERT INTO lane_goal(lane_key, updated_at) VALUES(?, ?)")
                .bind(&lane_key)
                .bind(updated)
                .execute(&pool)
                .await
                .expect("seed lane goal");
            sqlx::query(
                "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key,
                     owner_principal, phase, created_at, updated_at)
                 VALUES(?, '11111111-1111-4111-8111-111111111111',
                        '22222222-2222-4222-8222-222222222222', ?, 'owner', ?, ?, ?)",
            )
            .bind(format!("{id:-<36}"))
            .bind(&lane_key)
            .bind(phase)
            .bind(created)
            .bind(updated)
            .execute(&pool)
            .await
            .expect("seed goal");
        }

        let now_ms = 1_700_000_000_000_i64;
        for (n, (kind, releaser, escalate_at_ms, closed_at_ms)) in [
            ("worker_question", "owner", Some(now_ms - 1_000), None),
            ("worker_question", "owner", Some(now_ms), None),
            ("host_unreachable", "host", Some(now_ms - 5_000), None),
            ("host_unreachable", "host", Some(now_ms + 5_000), None),
            (
                "worker_question",
                "owner",
                Some(now_ms - 2_000),
                Some(now_ms - 100),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query(
                "INSERT INTO work_blocks(goal_id, kind, releaser, ref, goal_revision, opened_at_ms,
                     notice_key, escalate_at_ms, closed_at_ms)
                 VALUES(?6, ?1, ?2, ?3, 1, 0, ?3, ?4, ?5)",
            )
            .bind(kind)
            .bind(releaser)
            .bind(format!("b{n}"))
            .bind(escalate_at_ms)
            .bind(closed_at_ms)
            .bind(format!("{:-<36}", "g-open"))
            .execute(&pool)
            .await
            .expect("seed work block");
        }

        let daily = daily_work_measurements(&pool, &today)
            .await
            .expect("daily work");
        assert_eq!(daily.admitted, 5);
        assert_eq!(daily.finished, 3);
        assert_eq!(daily.cancelled, 1);
        assert_eq!(daily.median_finish_ms, Some(30_000));

        let summary = health_summary_at(&pool, now_ms)
            .await
            .expect("health summary");
        assert_eq!(summary["admitted"], 5);
        assert_eq!(summary["finished"], 3);
        assert_eq!(summary["cancelled"], 1);
        assert_eq!(summary["medianFinishMs"], 30_000);
        assert_eq!(summary["openNow"], 1);
        assert_eq!(
            summary["openPastLimit"],
            json!({
                "host_unreachable": 1,
                "worker_question": 2,
            })
        );
        let today_row = summary["days"]
            .as_array()
            .expect("days")
            .iter()
            .find(|row| row["day"] == json!(today))
            .expect("today row");
        assert_eq!(today_row["admitted"], 5);
        assert_eq!(today_row["finished"], 3);
        assert_eq!(today_row["cancelled"], 1);
        assert_eq!(today_row["medianFinishMs"], 30_000);
    }
}
