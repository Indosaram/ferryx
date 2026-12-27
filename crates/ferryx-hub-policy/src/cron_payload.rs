//! A scheduled job's stored settings: when it runs next and what a directive may change.
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use chrono_tz::Tz;
use cron::Schedule;
use serde_json::Value;
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::runtime_signals::poke_scheduler;
use crate::storage::WriteTx;

pub const ONESHOT_GRACE: Duration = Duration::from_secs(120);

pub fn next_run_tz(
    expression: &str,
    after: DateTime<Utc>,
    timezone: Option<&str>,
) -> Result<DateTime<Utc>> {
    if let Some(timestamp) = expression.strip_prefix("once:") {
        let ts = DateTime::parse_from_rfc3339(timestamp)
            .map(|value| value.with_timezone(&Utc))
            .map_err(|error| {
                HubError::config(format!("invalid one-shot timestamp `{timestamp}`: {error}"))
            })?;
        if ts >= after {
            return Ok(ts);
        }
        if after - ts <= TimeDelta::from_std(ONESHOT_GRACE).unwrap_or(TimeDelta::seconds(120)) {
            return Ok(ts);
        }
        return Err(HubError::config(format!(
            "one-shot timestamp `{timestamp}` is more than 120s in the past and cannot be scheduled"
        )));
    }
    if let Some(interval) = parse_interval(expression)? {
        let delta = TimeDelta::from_std(interval)
            .map_err(|_| HubError::config("cron interval is too large"))?;
        return after
            .checked_add_signed(delta)
            .ok_or_else(|| HubError::config("cron interval is too large"));
    }
    let normalized = normalize_cron_expression(expression);
    let schedule = Schedule::from_str(&normalized).map_err(|error| {
        HubError::config(format!("invalid cron expression `{expression}`: {error}"))
    })?;
    let Some(tz_name) = timezone.map(str::trim).filter(|name| !name.is_empty()) else {
        return schedule.after(&after).next().ok_or_else(|| {
            HubError::config(format!("cron expression `{expression}` has no next run"))
        });
    };
    let tz: Tz = tz_name
        .parse()
        .map_err(|_| HubError::config(format!("invalid timezone `{tz_name}`")))?;
    schedule
        .after(&after.with_timezone(&tz))
        .next()
        .map(|instant| instant.with_timezone(&Utc))
        .ok_or_else(|| HubError::config(format!("cron expression `{expression}` has no next run")))
}

/// Payload key naming why the breaker paused a job ([`PAUSE_REPEATED_FAILURE`] or
/// [`PAUSE_UNCERTAIN_PUBLISH`]).
pub const PAUSED_REASON_KEY: &str = "paused_reason";

/// Payload key holding when the breaker paused a job (RFC 3339).
pub const PAUSED_AT_KEY: &str = "paused_at";

/// Payload key holding the normalized failure signature that paused a job.
pub const PAUSED_SIGNATURE_KEY: &str = "paused_signature";

/// Payload keys an owner directive never sets: the breaker owns the pause fields (a pause is
/// cleared by resuming the job), and what a job runs changes only through `cron.run`.
pub const DIRECTIVE_LOCKED_KEYS: &[&str] = &[
    PAUSED_REASON_KEY,
    PAUSED_AT_KEY,
    PAUSED_SIGNATURE_KEY,
    "command",
    "script",
    "shell",
];

/// RFC 7396 merge: a `null` removes the key, an object merges into an object, anything else
/// replaces the value.
pub fn merge_patch(target: &mut Value, patch: &Value) {
    let Value::Object(patch) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(serde_json::Map::new());
    }
    if let Value::Object(target) = target {
        for (key, value) in patch {
            if value.is_null() {
                target.remove(key);
            } else {
                merge_patch(target.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
    }
}

/// Cron wall clock uses `schedule.timezone` when the payload has one, then `timezone` / `tz`.
/// An empty name means UTC, which is what the cron crate uses when no zone is stored.
pub fn payload_timezone(payload: &Value) -> Option<&str> {
    payload
        .pointer("/schedule/timezone")
        .or_else(|| payload.get("timezone"))
        .or_else(|| payload.get("tz"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

pub fn job_expression(column: &str, payload: &Value) -> String {
    let column = column.trim();
    if !column.is_empty() {
        return column.to_owned();
    }
    payload
        .pointer("/schedule/expr")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|expr| !expr.is_empty())
        .unwrap_or("")
        .to_owned()
}

/// Applies an owner directive's settings `patch` (RFC 7396) to `job_id`'s payload in one write
/// transaction. A patch that changes the schedule or its time zone must still parse, and an
/// enabled job is rescheduled from it. Returns the top-level keys the patch named, or `None`
/// when there is no such job.
pub async fn patch_job_payload(
    pool: &SqlitePool,
    job_id: &str,
    patch: &serde_json::Map<String, Value>,
) -> Result<Option<Vec<String>>> {
    if let Some(key) = patch
        .keys()
        .find(|key| DIRECTIVE_LOCKED_KEYS.contains(&key.as_str()))
    {
        return Err(HubError::message(format!(
            "cron job setting {key} cannot be changed by a directive"
        )));
    }
    let mut tx = pool.begin_write().await?;
    let row: Option<(String, String, i64)> =
        sqlx::query_as("SELECT expression, payload_json, enabled FROM scheduled_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((expression, payload_json, enabled)) = row else {
        return Ok(None);
    };
    let mut payload: Value = serde_json::from_str(&payload_json)
        .map_err(|error| HubError::message(format!("invalid cron payload: {error}")))?;
    let patch = Value::Object(patch.clone());
    merge_patch(&mut payload, &patch);
    let now = Utc::now();
    let reschedules = ["schedule", "timezone", "tz"]
        .iter()
        .any(|key| patch.get(key).is_some());
    let next_run_at = if reschedules {
        let expression = job_expression(&expression, &payload);
        Some(next_run_tz(&expression, now, payload_timezone(&payload))?.to_rfc3339())
    } else {
        None
    };
    let text = serde_json::to_string(&payload)
        .map_err(|error| HubError::message(format!("encode cron payload: {error}")))?;
    sqlx::query(
        "UPDATE scheduled_jobs SET payload_json = ?,
             next_run_at = CASE WHEN ? IS NOT NULL AND enabled = 1 THEN ? ELSE next_run_at END,
             updated_at = ? WHERE id = ?",
    )
    .bind(&text)
    .bind(&next_run_at)
    .bind(&next_run_at)
    .bind(now.to_rfc3339())
    .bind(job_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if reschedules && enabled == 1 {
        poke_scheduler();
    }
    Ok(Some(
        patch
            .as_object()
            .map(|patch| patch.keys().cloned().collect())
            .unwrap_or_default(),
    ))
}

pub fn parse_interval(expression: &str) -> Result<Option<Duration>> {
    let value = expression
        .strip_prefix("interval:")
        .or_else(|| expression.strip_prefix("@every "))
        .or_else(|| expression.strip_prefix("every "));
    let Some(value) = value.map(str::trim) else {
        return Ok(None);
    };
    let split = value
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let amount: u64 = number
        .parse()
        .map_err(|_| HubError::config(format!("invalid interval expression `{expression}`")))?;
    if amount == 0 {
        return Err(HubError::config("cron interval must be greater than zero"));
    }
    let duration = match unit.trim() {
        "ms" => Duration::from_millis(amount),
        "s" | "sec" | "secs" => Duration::from_secs(amount),
        "m" | "min" | "mins" => Duration::from_secs(amount.saturating_mul(60)),
        "h" | "hr" | "hrs" => Duration::from_secs(amount.saturating_mul(3_600)),
        "d" | "day" | "days" => Duration::from_secs(amount.saturating_mul(86_400)),
        _ => {
            return Err(HubError::config(format!(
                "invalid interval unit in `{expression}`"
            )))
        }
    };
    Ok(Some(duration))
}

pub fn normalize_cron_expression(expression: &str) -> String {
    let parts: Vec<&str> = expression.split_whitespace().collect();
    if parts.len() == 5 {
        let day = unix_day_of_week_to_crate(parts[4]);
        format!(
            "0 {} {} {} {} {day}",
            parts[0], parts[1], parts[2], parts[3]
        )
    } else {
        expression.to_string()
    }
}

pub fn unix_day_of_week_to_crate(field: &str) -> String {
    fn unix_days(item: &str) -> Option<Vec<u32>> {
        let (range, step) = match item.split_once('/') {
            Some((range, step)) => (range, step.parse::<u32>().ok().filter(|step| *step > 0)?),
            None => (item, 1),
        };
        let (start, end) = match range.split_once('-') {
            Some((start, end)) => (start.parse::<u32>().ok()?, end.parse::<u32>().ok()?),
            None if item.contains('/') => (range.parse::<u32>().ok()?, 6),
            None => {
                let day = range.parse::<u32>().ok()?;
                (day, day)
            }
        };
        (start <= end && end <= 7).then(|| (start..=end).step_by(step as usize).collect())
    }
    field
        .split(',')
        .map(|item| match unix_days(item) {
            Some(days) => {
                let mut crate_days: Vec<u32> = days
                    .into_iter()
                    .map(|day| if day == 7 { 1 } else { day + 1 })
                    .collect();
                crate_days.sort_unstable();
                crate_days.dedup();
                crate_days
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            }
            None => item.to_string(),
        })
        .collect::<Vec<_>>()
        .join(",")
}
