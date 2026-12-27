//! Scheduled jobs ported from omo-gateway's cron scheduler.
//!
//! A due job is claimed with a lease. A run whose owner process is gone is failed at
//! once for a job of this machine, else when its lease has expired; the stale-lease
//! safety net ends the rest. Retries back off. Delivery targets come from the job
//! payload (`<messenger>:CHAT`, `origin`).
//! The scheduler sleeps until the next `next_run_at`; it does not poll.
use crate::chat::adapter::{adapter_for, imported_home, ADAPTERS};
use crate::storage::WriteTx;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use chrono_tz::Tz;
use cron::Schedule;
use serde_json::Value;
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::storage::now_rfc3339;

pub const LEASE: TimeDelta = TimeDelta::minutes(30);
pub const STALE_LEASE: TimeDelta = TimeDelta::minutes(120);
pub const ONESHOT_GRACE: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Delivery {
    pub platform: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
}

pub fn should_reclaim<F>(
    owner_pid: Option<u32>,
    lease_expired: bool,
    lease_age: TimeDelta,
    is_alive: F,
) -> bool
where
    F: Fn(u32) -> bool,
{
    if !lease_expired {
        return false;
    }
    if lease_age >= STALE_LEASE {
        return true;
    }
    match owner_pid {
        None => true,
        Some(0) => true,
        Some(pid) => !is_alive(pid),
    }
}

/// The smallest failure backoff ceiling. A job whose own period is longer is capped at that
/// period instead ([`failure_backoff_ceiling`]).
pub const FAILURE_BACKOFF_CEILING: Duration = Duration::from_secs(3600);

/// The backoff after `consecutive_failures` failures with the default 1 h ceiling.
pub fn failure_backoff(consecutive_failures: u32) -> Duration {
    failure_backoff_capped(consecutive_failures, FAILURE_BACKOFF_CEILING)
}

/// Exponential backoff from 10 s, capped at `ceiling` (never below 10 s).
pub fn failure_backoff_capped(consecutive_failures: u32, ceiling: Duration) -> Duration {
    if consecutive_failures == 0 {
        return Duration::ZERO;
    }
    let exponent = (consecutive_failures - 1).min(10);
    let multiplier = 1u64.checked_shl(exponent).unwrap_or(1024);
    let ceiling = ceiling.as_secs().max(10);
    Duration::from_secs((10u64.saturating_mul(multiplier)).clamp(10, ceiling))
}

/// The backoff ceiling of a job: the larger of [`FAILURE_BACKOFF_CEILING`] and the job's own
/// interval between two consecutive scheduled runs, so a failing 2 h job is not retried on a
/// tighter cadence than its schedule and its backoff can still grow past 1 h.
pub fn failure_backoff_ceiling(
    expression: &str,
    now: DateTime<Utc>,
    timezone: Option<&str>,
) -> Duration {
    let interval = next_run_tz(expression, now, timezone)
        .ok()
        .and_then(|first| {
            let second = next_run_tz(expression, first, timezone).ok()?;
            (second - first).to_std().ok()
        });
    interval.map_or(FAILURE_BACKOFF_CEILING, |interval| {
        interval.max(FAILURE_BACKOFF_CEILING)
    })
}

pub fn next_run(expression: &str, after: DateTime<Utc>) -> Result<DateTime<Utc>> {
    next_run_tz(expression, after, None)
}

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

pub fn next_run_after_failure(
    expression: &str,
    now: DateTime<Utc>,
    consecutive_failures: u32,
    timezone: Option<&str>,
) -> Result<Option<DateTime<Utc>>> {
    if expression.starts_with("once:") {
        return Ok(None);
    }
    let scheduled = next_run_tz(expression, now, timezone)?;
    let ceiling = failure_backoff_ceiling(expression, now, timezone);
    let backoff = TimeDelta::from_std(failure_backoff_capped(consecutive_failures, ceiling))
        .map_err(|_| HubError::config("backoff duration out of range"))?;
    Ok(Some(std::cmp::max(scheduled, now + backoff)))
}

/// `deliver` may be a string or a list. `<messenger>:CHAT` names a chat (some messengers take
/// `:THREAD` too), a bare messenger name its origin. `local` is dropped.
pub fn delivery_targets(payload: &Value) -> Vec<Delivery> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut push = |platform: &str, chat_id: String, thread_id: Option<String>| {
        let key = (
            platform.to_owned(),
            chat_id.clone(),
            thread_id.clone().unwrap_or_default(),
        );
        if seen.insert(key) {
            out.push(Delivery {
                platform: platform.to_owned(),
                chat_id,
                thread_id,
            });
        }
    };
    // Bare chats (the legacy `channel_id` and unprefixed targets) belong to one messenger.
    let bare = ADAPTERS
        .iter()
        .find(|adapter| adapter.takes_bare_targets())
        .map(|adapter| adapter.id());
    let named = |name: &str| ADAPTERS.iter().find(|adapter| adapter.id() == name);
    if let Some((platform, chat)) = bare.zip(payload.get("channel_id").and_then(|value| {
        value
            .as_u64()
            .map(|n| n.to_string())
            .or_else(|| value.as_str().map(str::to_owned))
    })) {
        let chat = chat.trim().to_owned();
        if !chat.is_empty() {
            push(platform, chat, None);
        }
    }
    let deliver = match payload.get("deliver") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(","),
        _ => String::new(),
    };
    for part in deliver.split(',') {
        let part = part.trim();
        if part.is_empty() || part == "local" {
            continue;
        }
        if let Some((name, rest)) = part.split_once(':') {
            if let Some(adapter) = adapter_for(name) {
                if let Some((chat, thread)) = adapter.cron_target(rest) {
                    push(adapter.id(), chat, thread);
                }
            }
            continue;
        }
        if part == "origin" || part == "all" || named(part).is_some() {
            if let Some(origin) = payload.get("origin") {
                let platform = origin
                    .get("platform")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let chat = origin
                    .get("chat_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let thread = origin
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if named(&platform).is_some() && !chat.is_empty() {
                    push(&platform, chat, thread);
                }
            } else if let Some(adapter) = named(part).filter(|adapter| adapter.takes_payload_home())
            {
                if let Some(home) = payload.get("home_channel").and_then(Value::as_str) {
                    let chat = home.trim().trim_start_matches('#').to_owned();
                    push(adapter.id(), chat, None);
                }
            }
            continue;
        }
        let chat = part.trim_start_matches('#').trim().to_owned();
        if let Some(platform) = bare.filter(|_| !chat.is_empty()) {
            push(platform, chat, None);
        }
    }
    out
}

pub fn map_payload(payload_json: &str) -> Result<(Value, String)> {
    let payload: Value = serde_json::from_str(payload_json)
        .map_err(|error| HubError::message(format!("invalid cron payload: {error}")))?;
    let delivery =
        serde_json::to_string(&delivery_targets(&payload)).unwrap_or_else(|_| "[]".into());
    Ok((payload, delivery))
}

/// Explicit auth-expiry markers emitted by cron scripts when an external session or token
/// requires owner re-authentication rather than a code fix.
pub const AUTH_REQUIRED_MARKERS: [&str; 4] = [
    "LOGIN_REQUIRED",
    "AUTH_REQUIRED",
    "PASSKEY_REQUIRED",
    "LOGIN_EXPIRED",
];

/// True when a cron failure error explicitly signals expired external authentication.
pub fn is_auth_required_error(error: &str) -> bool {
    AUTH_REQUIRED_MARKERS
        .iter()
        .any(|marker| error.contains(marker))
}

/// A failed run, a dropped delivery, or an expired lease becomes an incident kind.
pub fn incident_kind(
    status: &str,
    error: Option<&str>,
    delivery_failed: bool,
) -> Option<(&'static str, String)> {
    if delivery_failed {
        return Some((
            "delivery_failed",
            error.unwrap_or("delivery failed").to_owned(),
        ));
    }
    match status {
        "failed" if error == Some("lease expired before completion") => {
            Some(("stuck", "lease expired before completion".into()))
        }
        "failed" if error.is_some_and(is_auth_required_error) => Some((
            "auth_required",
            error.unwrap_or("authentication required").to_owned(),
        )),
        "failed" => Some(("failed", error.unwrap_or("cron run failed").to_owned())),
        _ => None,
    }
}

/// The one owner inbox item a failing cron job holds, however often it fails.
pub fn cron_owner_item_id(job_id: &str) -> String {
    format!("cron:job:{job_id}")
}

/// The latest failure of a job, as its owner inbox item shows it.
pub struct CronOwnerItem<'a> {
    pub job_id: &'a str,

    pub title: &'a str,
    /// Snippet and proposed action.
    pub action: &'a str,
    pub reason: &'a str,
    pub lane_key: Option<&'a str>,
    pub at: &'a str,
}

/// Upserts the job's single owner item to the latest failure. An item that was not open
/// reopens with a fresh `decided_at` and loses its alert obligation, so the owner is told
/// once; an open item keeps both, so repeat failures do not re-alert.
pub async fn upsert_cron_owner_item(
    conn: &mut sqlx::SqliteConnection,
    item: &CronOwnerItem<'_>,
) -> Result<()> {
    upsert_owner_item_with_id(conn, &cron_owner_item_id(item.job_id), item).await
}

/// [`upsert_cron_owner_item`] under an explicit item id (a pause notice is its own item).
async fn upsert_owner_item_with_id(
    conn: &mut sqlx::SqliteConnection,
    id: &str,
    item: &CronOwnerItem<'_>,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM delivery_obligations WHERE id = ?
           AND NOT EXISTS (SELECT 1 FROM inbox_decisions WHERE item_id = ? AND status = 'open')",
    )
    .bind(format!("{}{id}", crate::owner_alert::OBLIGATION_PREFIX))
    .bind(id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, raw_hash, collected_at) VALUES(?, 'cron', ?, ?, ?, ?, ?, 'cron', ?)
         ON CONFLICT(id) DO UPDATE SET title = excluded.title, snippet = excluded.snippet, received_at = excluded.received_at",
    )
    .bind(id)
    .bind(id)
    .bind(item.job_id)
    .bind(item.title)
    .bind(item.action)
    .bind(item.at)
    .bind(item.at)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO inbox_decisions(item_id, class, reason, proposed_action, lane_key, status, decided_at) VALUES(?, 'owner', ?, ?, ?, 'open', ?)
         ON CONFLICT(item_id) DO UPDATE SET class = 'owner', reason = excluded.reason, proposed_action = excluded.proposed_action,
           lane_key = COALESCE(excluded.lane_key, inbox_decisions.lane_key),
           decided_at = CASE WHEN inbox_decisions.status = 'open' THEN inbox_decisions.decided_at ELSE excluded.decided_at END,
           status = 'open'",
    )
    .bind(id)
    .bind(item.reason)
    .bind(item.action)
    .bind(item.lane_key)
    .bind(item.at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// A clean run settles the job's owner item and any legacy per-incident items it left.
pub async fn close_cron_owner_items(pool: &SqlitePool, job_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE inbox_decisions SET status = 'done'
          WHERE status = 'open' AND class = 'owner'
            AND (item_id = ?
                 OR (item_id LIKE 'cron:%' AND item_id IN (SELECT id FROM inbox_items WHERE source = 'cron' AND author = ?)))",
    )
    .bind(cron_owner_item_id(job_id))
    .bind(job_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The newest legacy owner item of a job, which its collapsed item inherits.
#[derive(sqlx::FromRow)]
struct LegacyOwnerRow {
    title: Option<String>,
    snippet: String,
    received_at: String,
    reason: String,
    proposed_action: Option<String>,
    lane_key: Option<String>,
    decided_at: String,
}

/// Collapses the open legacy per-incident/per-problem cron owner items (`cron:<id>`) into one
/// `cron:job:<job_id>` item per job, marked already alerted, and dismisses the legacy ones.
/// Idempotent; returns how many legacy decisions were dismissed.
pub async fn reconcile_cron_owner_items(pool: &SqlitePool) -> Result<u64> {
    const LEGACY: &str = "d.status = 'open' AND d.class = 'owner' AND i.source = 'cron'
        AND d.item_id LIKE 'cron:%' AND d.item_id NOT LIKE 'cron:job:%' AND d.item_id NOT LIKE 'cron:env:%'
        AND d.item_id NOT LIKE 'cron:paused:%'";
    let mut tx = pool.begin_write().await?;
    // Remediation problem items (`cron:<problem id>`) were written without an author; take the
    // job from the problem row so they collapse with the rest of the job.
    sqlx::query(
        "UPDATE inbox_items SET author = (SELECT p.job_id FROM cron_problems p WHERE p.id = inbox_items.source_ref)
          WHERE source = 'cron' AND (author IS NULL OR author = '') AND id NOT LIKE 'cron:job:%'
            AND EXISTS (SELECT 1 FROM cron_problems p WHERE p.id = inbox_items.source_ref)",
    )
    .execute(&mut *tx)
    .await?;
    let jobs: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT DISTINCT i.author FROM inbox_decisions d JOIN inbox_items i ON i.id = d.item_id
          WHERE {LEGACY} AND i.author IS NOT NULL AND i.author != ''"
    ))
    .fetch_all(&mut *tx)
    .await?;
    let mut dismissed = 0_u64;
    for job_id in jobs {
        let id = cron_owner_item_id(&job_id);
        let already_open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM inbox_decisions WHERE item_id = ? AND status = 'open'",
        )
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
        if already_open == 0 {
            let newest: LegacyOwnerRow = sqlx::query_as(&format!(
                "SELECT i.title, i.snippet, i.received_at, d.reason, d.proposed_action, d.lane_key, d.decided_at
                   FROM inbox_decisions d JOIN inbox_items i ON i.id = d.item_id
                  WHERE {LEGACY} AND i.author = ?
                  ORDER BY julianday(d.decided_at) DESC, d.item_id DESC LIMIT 1"
            ))
            .bind(&job_id)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, raw_hash, collected_at) VALUES(?, 'cron', ?, ?, ?, ?, ?, 'cron', ?)
                 ON CONFLICT(id) DO UPDATE SET title = excluded.title, snippet = excluded.snippet, received_at = excluded.received_at",
            )
            .bind(&id)
            .bind(&id)
            .bind(&job_id)
            .bind(newest.title)
            .bind(newest.snippet)
            .bind(newest.received_at)
            .bind(now_rfc3339())
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO inbox_decisions(item_id, class, reason, proposed_action, lane_key, status, decided_at) VALUES(?, 'owner', ?, ?, ?, 'open', ?)
                 ON CONFLICT(item_id) DO UPDATE SET class = 'owner', reason = excluded.reason, proposed_action = excluded.proposed_action,
                   lane_key = excluded.lane_key, status = 'open', decided_at = excluded.decided_at",
            )
            .bind(&id)
            .bind(newest.reason)
            .bind(newest.proposed_action)
            .bind(newest.lane_key)
            .bind(newest.decided_at)
            .execute(&mut *tx)
            .await?;
            // The backlog was alerted item by item already; the collapsed item is not news.
            sqlx::query(
                "INSERT INTO delivery_obligations(id, state, body, updated_at) VALUES(?, 'delivered', 'collapsed legacy cron owner items', ?)
                 ON CONFLICT(id) DO UPDATE SET state = 'delivered', updated_at = excluded.updated_at",
            )
            .bind(format!("{}{id}", crate::owner_alert::OBLIGATION_PREFIX))
            .bind(now_rfc3339())
            .execute(&mut *tx)
            .await?;
        }
        let done = sqlx::query(&format!(
            "UPDATE inbox_decisions SET status = 'dismissed'
              WHERE item_id IN (SELECT d.item_id FROM inbox_decisions d JOIN inbox_items i ON i.id = d.item_id
                                 WHERE {LEGACY} AND i.author = ?)"
        ))
        .bind(&job_id)
        .execute(&mut *tx)
        .await?;
        dismissed += done.rows_affected();
    }
    tx.commit().await?;
    Ok(dismissed)
}

/// omo-gateway's `needs_owner`: a cron failure refreshes the job's one open owner item
/// (`cron:job:<job_id>`), so the owner alert sweep posts it once and the digest lists it. A
/// host/environment fault refreshes the fault's one item instead, naming every job it fails.
async fn escalate_incident(
    pool: &SqlitePool,
    job_id: &str,
    kind: &str,
    detail: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let at = now.to_rfc3339();
    if let Some(fault) = crate::cron_exec::EnvironmentFault::parse(detail) {
        let mut tx = pool.begin_write().await?;
        crate::cron_remediate::upsert_environment_item(&mut tx, &fault, &at).await?;
        tx.commit().await?;
        return Ok(());
    }
    let action = crate::judge::scrub_for_external(&crate::cron_remediate::strip_ansi(detail));
    // The digest groups cron items by the text before ": 확인 필요" / ": needs you".
    let title = crate::locale::text(
        &format!("{job_id}: 확인 필요 - {kind}: {action}"),
        &format!("{job_id}: needs you - {kind}: {action}"),
    );
    let mut tx = pool.begin_write().await?;
    upsert_cron_owner_item(
        &mut tx,
        &CronOwnerItem {
            job_id,
            title: &title,
            action: &action,
            reason: kind,
            lane_key: None,
            at: &at,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

pub fn remediation_due(consecutive_failures: u32, open_incident: bool) -> bool {
    consecutive_failures >= 3 && !open_incident
}

pub fn socket_paths(home: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = crate::supervisor_home::supervisor_home_in(
        home,
        &crate::supervisor_home::SupervisorId::default(),
    );
    (dir.join("cron.sock"), dir.join("cron-run-now.sock"))
}

/// The sockets the hub serves: `cron.sock` and `cron-run-now.sock` in the default bot's home.
pub fn native_socket_paths(home: &std::path::Path) -> Vec<std::path::PathBuf> {
    let (cron, run_now) = socket_paths(home);
    vec![cron, run_now]
}

pub const PUBLISHING_JOBS: [&str; 3] = [
    "omon-playstore-daily-publish",
    "omon-vpn-mall-daily-publish-v2",
    "omon-content-intel-publish-ready",
];

pub fn publishing(id: &str, payload: &Value) -> bool {
    PUBLISHING_JOBS.contains(&id)
        || payload.get("external_effect").and_then(Value::as_bool) == Some(true)
}

/// Finished runs in a row that must all fail with one failure signature before the circuit
/// breaker pauses the job.
pub const CRON_BREAKER_THRESHOLD: u32 = 3;
/// Payload key naming why the breaker paused a job ([`PAUSE_REPEATED_FAILURE`] or
/// [`PAUSE_UNCERTAIN_PUBLISH`]).
pub const PAUSED_REASON_KEY: &str = "paused_reason";
/// Payload key holding when the breaker paused a job (RFC 3339).
pub const PAUSED_AT_KEY: &str = "paused_at";
/// Payload key holding the normalized failure signature that paused a job.
pub const PAUSED_SIGNATURE_KEY: &str = "paused_signature";
/// The last [`CRON_BREAKER_THRESHOLD`] runs failed the same way.
pub const PAUSE_REPEATED_FAILURE: &str = "repeated_failure";
/// A publishing job failed without knowing whether it published: a rerun could publish twice.
pub const PAUSE_UNCERTAIN_PUBLISH: &str = "uncertain_publish";
/// The `cron_incidents.kind` a pause opens.
pub const PAUSED_INCIDENT_KIND: &str = "paused";
/// Payload key holding when the breaker tripped for a publishing job whose pause waits for its
/// owner alert to be delivered (RFC 3339; it names the pause's owner item).
pub const PAUSE_PENDING_AT_KEY: &str = "pause_pending_at";
/// Payload key holding the failure signature a pending pause waits on: a failure with another
/// signature drops the pending pause.
pub const PAUSE_PENDING_SIGNATURE_KEY: &str = "pause_pending_signature";
/// Payload key holding when a job that kept skipping outside its window was retired (RFC 3339).
pub const RETIRED_AT_KEY: &str = "retired_at";
/// Payload key holding when the owner re-enabled a retired job (RFC 3339): skips before it no
/// longer count toward retiring it again.
pub const RETIRE_RESUMED_AT_KEY: &str = "retire_resumed_at";
/// Finished runs in a row that must all skip outside their window before the job is retired.
pub const RETIRE_AFTER_SKIPS: u32 = 3;

/// Output of a run that did nothing because its job's active window is over.
pub fn outside_window_skip(output: &str) -> bool {
    let output = output.to_lowercase();
    ["outside", "window", "skipping"]
        .iter()
        .all(|word| output.contains(word))
}

/// True when the job's last [`RETIRE_AFTER_SKIPS`] runs finished after `since` (all of them
/// when `None`) all skipped outside their window.
async fn kept_skipping(pool: &SqlitePool, job_id: &str, since: Option<&str>) -> Result<bool> {
    let outputs: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT output FROM cron_runs
          WHERE job_id = ? AND status != 'running' AND finished_at IS NOT NULL
            AND (? IS NULL OR julianday(finished_at) > julianday(?))
          ORDER BY julianday(finished_at) DESC, rowid DESC LIMIT ?",
    )
    .bind(job_id)
    .bind(since)
    .bind(since)
    .bind(i64::from(RETIRE_AFTER_SKIPS))
    .fetch_all(pool)
    .await?;
    Ok(outputs.len() == RETIRE_AFTER_SKIPS as usize
        && outputs
            .iter()
            .all(|output| output.as_deref().is_some_and(outside_window_skip)))
}
/// Markers a run prints (or fails with) when it cannot tell whether its external effect
/// happened. `PUBLISH_UNCERTAIN` is the publishers' own; the other is the generic one.
pub const UNCERTAIN_MARKERS: [&str; 2] = ["PUBLISH_UNCERTAIN", "FERRYX_CRON_UNCERTAIN"];

/// A failed run of a publishing job ([`publishing`]) whose error or output says the publish
/// outcome is unknown. Such a job is paused at once and never rerun automatically.
pub fn uncertain_publish(job_id: &str, payload: &Value, error: Option<&str>, output: &str) -> bool {
    publishing(job_id, payload)
        && UNCERTAIN_MARKERS.iter().any(|marker| {
            error.is_some_and(|error| error.contains(marker)) || output.contains(marker)
        })
}

/// The normalized signature of a failed run, equal for the same failure whatever its
/// timestamps, run ids, counts or durations ([`problem_signature`] with every number,
/// including long hex-looking ones, collapsed). The cause is first normalized through
/// [`humanize_cron_cause`](crate::cron_remediate::humanize_cron_cause) in a fixed locale, so the
/// legacy `Some(N)` and the current `exit code N` script failures sign alike.
pub fn failure_signature(error: Option<&str>) -> String {
    let cause = crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
        crate::cron_remediate::humanize_cron_cause(error.unwrap_or("cron run failed"))
    });
    problem_signature("failed", &cause).replace("<hex>", "#")
}

/// Why the breaker paused the job described by `payload`, if it did.
pub fn paused_reason(payload: &Value) -> Option<&str> {
    payload
        .get(PAUSED_REASON_KEY)
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
}

/// Why the breaker paused `job_id`, when it is paused now (disabled with a pause reason).
pub async fn job_paused(pool: &SqlitePool, job_id: &str) -> Result<Option<String>> {
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT payload_json, enabled FROM scheduled_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(payload_json, enabled)| {
        if enabled != 0 {
            return None;
        }
        let payload: Value = serde_json::from_str(&payload_json).ok()?;
        paused_reason(&payload).map(str::to_owned)
    }))
}

/// True when the job's last [`CRON_BREAKER_THRESHOLD`] finished runs all failed with
/// `signature`.
async fn breaker_tripped(pool: &SqlitePool, job_id: &str, signature: &str) -> Result<bool> {
    let runs: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT status, error FROM cron_runs
          WHERE job_id = ? AND status != 'running' AND finished_at IS NOT NULL
          ORDER BY julianday(finished_at) DESC, rowid DESC LIMIT ?",
    )
    .bind(job_id)
    .bind(i64::from(CRON_BREAKER_THRESHOLD))
    .fetch_all(pool)
    .await?;
    Ok(runs.len() == CRON_BREAKER_THRESHOLD as usize
        && runs.iter().all(|(status, error)| {
            status == "failed" && failure_signature(error.as_deref()) == signature
        }))
}

/// The hub route that re-enables a paused job (`dashboard_api::resume_cron_job`). A paused job
/// cannot be run by hand, so a pause alert names this as the one way back.
pub fn cron_resume_route(job_id: &str) -> String {
    format!("/api/cron/jobs/{job_id}/resume")
}

/// The owner item a pause opens: one per pause, so a later pause of the same job is news again.
fn paused_owner_item_id(job_id: &str, paused_at: &str) -> String {
    format!("cron:paused:{job_id}:{paused_at}")
}

/// Tells the owner once that the breaker paused `job_id`, or (`pending`) that a publishing job
/// will pause on its next same-cause failure: one owner item carrying the cause and the one thing
/// to do, which the owner alert sweep posts once and the digest lists until a clean run or a
/// resume closes it. It replaces the job's per-failure item, so a pause is one alert.
async fn notify_pause(
    pool: &SqlitePool,
    job_id: &str,
    reason: &str,
    pending: bool,
    cause: &str,
    paused_at: &str,
) -> Result<()> {
    let cause = crate::judge::scrub_for_external(&crate::cron_remediate::strip_ansi(cause));
    let cause = cause
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let excerpt: String = cause.chars().take(160).collect();
    let route = cron_resume_route(job_id);
    let (why, resume) = if pending {
        (
            crate::locale::text(
                &format!("같은 원인으로 {CRON_BREAKER_THRESHOLD}번 실패했습니다. 다음에 또 같은 원인으로 실패하면 멈춥니다"),
                &format!("it failed {CRON_BREAKER_THRESHOLD} times with the same cause; it pauses if it fails the same way again"),
            ),
            crate::locale::text(
                "원인을 고쳐 주세요. 작업은 아직 예정대로 실행되며, 다음 실행이 성공하면 멈춤 예정이 취소됩니다",
                "fix the cause; the job still runs on schedule, and its next successful run cancels the pending pause",
            ),
        )
    } else if reason == PAUSE_UNCERTAIN_PUBLISH {
        (
            crate::locale::text(
                "게시 결과를 확인할 수 없는 실패라 다시 실행하면 중복 게시될 수 있어 자동으로 멈췄습니다",
                "its publish outcome is uncertain and a rerun could publish twice, so it was paused",
            ),
            crate::locale::text(
                &format!("실제로 게시된 항목을 확인·정리한 뒤 대시보드에서 작업을 다시 켜면(resume, POST {route}) 재개됩니다"),
                &format!("reconcile what was actually published, then resume the job from the dashboard (POST {route}) to run it again"),
            ),
        )
    } else {
        (
            crate::locale::text(
                &format!("같은 오류로 {CRON_BREAKER_THRESHOLD}회 연속 실패해 자동으로 멈췄습니다"),
                &format!("it failed {CRON_BREAKER_THRESHOLD} times in a row with the same error, so it was paused"),
            ),
            crate::locale::text(
                &format!("원인을 고친 뒤 대시보드에서 작업을 다시 켜(resume, POST {route}) 주세요. 다시 켜면 실패 횟수가 초기화되고 일정이 재개됩니다"),
                &format!("fix the cause, then resume the job from the dashboard (POST {route}); resuming restarts its failure count and its schedule"),
            ),
        )
    };
    // The digest groups cron items by the text before ": 확인 필요" / ": needs you".
    let title = if pending {
        crate::locale::text(
            &format!("{job_id}: 확인 필요 - 일시 중지 예정({reason}): {why}"),
            &format!("{job_id}: needs you - pause pending ({reason}): {why}"),
        )
    } else {
        crate::locale::text(
            &format!("{job_id}: 확인 필요 - 일시 중지({reason}): {why}"),
            &format!("{job_id}: needs you - paused ({reason}): {why}"),
        )
    };
    let action = crate::locale::text(
        &format!("{why}. 오류 요약: {excerpt}. {resume}."),
        &format!("{why}. Failure: {excerpt}. Next: {resume}."),
    );
    let id = paused_owner_item_id(job_id, paused_at);
    let mut tx = pool.begin_write().await?;
    sqlx::query("UPDATE inbox_decisions SET status = 'done' WHERE status = 'open' AND item_id = ?")
        .bind(cron_owner_item_id(job_id))
        .execute(&mut *tx)
        .await?;
    upsert_owner_item_with_id(
        &mut tx,
        &id,
        &CronOwnerItem {
            job_id,
            title: &title,
            action: &action,
            reason: PAUSED_INCIDENT_KIND,
            lane_key: None,
            at: paused_at,
        },
    )
    .await?;
    tx.commit().await?;
    let log = crate::locale::text(
        &format!("[크론 {job_id}] {action}"),
        &format!("[cron {job_id}] {action}"),
    );
    if let Err(error) = crate::runtime_signals::record_log(pool, "error", &log).await {
        tracing::warn!(%error, %job_id, "cron pause was not written to the activity log");
    }
    Ok(())
}

/// Drops the pause fields of `job_id` and settles what the pause opened (its incident and
/// owner item). `reenable` also schedules a job the pause left disabled.
async fn clear_pause(
    pool: &SqlitePool,
    job_id: &str,
    reenable: bool,
    now: DateTime<Utc>,
) -> Result<()> {
    let row: Option<(String, String, i64)> =
        sqlx::query_as("SELECT expression, payload_json, enabled FROM scheduled_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(pool)
            .await?;
    let Some((expression, payload_json, enabled)) = row else {
        return Ok(());
    };
    let mut payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
    let Some(obj) = payload.as_object_mut() else {
        return Ok(());
    };
    for key in [
        PAUSED_REASON_KEY,
        PAUSED_AT_KEY,
        PAUSED_SIGNATURE_KEY,
        PAUSE_PENDING_AT_KEY,
        PAUSE_PENDING_SIGNATURE_KEY,
    ] {
        obj.remove(key);
    }
    let text = serde_json::to_string(&payload).unwrap_or(payload_json);
    if reenable && enabled == 0 {
        let expression = job_expression(&expression, &payload);
        let next = next_run_tz(&expression, now, payload_timezone(&payload)).ok();
        sqlx::query(
            "UPDATE scheduled_jobs SET payload_json = ?, consecutive_failures = 0, enabled = ?, next_run_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&text)
        .bind(i64::from(next.is_some()))
        .bind(next.map(|at| at.to_rfc3339()))
        .bind(now.to_rfc3339())
        .bind(job_id)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            "UPDATE scheduled_jobs SET payload_json = ?, consecutive_failures = 0, updated_at = ? WHERE id = ?",
        )
        .bind(&text)
        .bind(now.to_rfc3339())
        .bind(job_id)
        .execute(pool)
        .await?;
    }
    sqlx::query(
        "UPDATE cron_incidents SET status = 'resolved', resolved_at = ? WHERE job_id = ? AND kind = ? AND status = 'open'",
    )
    .bind(now.to_rfc3339())
    .bind(job_id)
    .bind(PAUSED_INCIDENT_KIND)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE inbox_decisions SET status = 'done' WHERE status = 'open' AND instr(item_id, ?) = 1",
    )
    .bind(format!("cron:paused:{job_id}:"))
    .execute(pool)
    .await?;
    Ok(())
}

/// The owner re-enabled a job the breaker paused: its pause fields go, its failure count
/// restarts (so the breaker needs [`CRON_BREAKER_THRESHOLD`] new failures), and the pause
/// incident and owner item settle. Returns how many jobs were resumed.
pub async fn clear_resumed_pauses(pool: &SqlitePool, now: DateTime<Utc>) -> Result<usize> {
    let jobs: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM scheduled_jobs
          WHERE enabled = 1 AND json_valid(payload_json)
            AND json_extract(payload_json, '$.paused_reason') IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    for job_id in &jobs {
        tracing::info!(%job_id, "paused cron job was re-enabled; pause cleared");
        clear_pause(pool, job_id, false, now).await?;
    }
    Ok(jobs.len())
}

/// The owner re-enabled a retired job: its retirement mark goes, and the skips it made before
/// `now` no longer count toward retiring it again. Returns how many jobs were un-retired.
pub async fn clear_resumed_retirements(pool: &SqlitePool, now: DateTime<Utc>) -> Result<u64> {
    let cleared = sqlx::query(
        "UPDATE scheduled_jobs
            SET payload_json = json_set(json_remove(payload_json, '$.retired_at'), '$.retire_resumed_at', ?)
          WHERE enabled = 1 AND json_valid(payload_json)
            AND json_extract(payload_json, '$.retired_at') IS NOT NULL",
    )
    .bind(now.to_rfc3339())
    .execute(pool)
    .await?
    .rows_affected();
    if cleared > 0 {
        tracing::info!(
            cleared,
            "retired cron jobs were re-enabled; retirement cleared"
        );
    }
    Ok(cleared)
}

/// A clean run finished at `at` (a forced run the owner started by hand included) clears a
/// pause, or a pause still waiting for its alert, recorded no later than `at`, and re-enables a
/// job the pause disabled.
async fn clear_pause_after_success(pool: &SqlitePool, job_id: &str, at: &str) -> Result<()> {
    let payload_json: Option<String> =
        sqlx::query_scalar("SELECT payload_json FROM scheduled_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(pool)
            .await?;
    let Some(payload_json) = payload_json else {
        return Ok(());
    };
    let payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
    let pending = payload.get(PAUSE_PENDING_AT_KEY).and_then(Value::as_str);
    if paused_reason(&payload).is_none() && pending.is_none() {
        return Ok(());
    }
    let paused_at = payload
        .get(PAUSED_AT_KEY)
        .and_then(Value::as_str)
        .or(pending)
        .and_then(parse_instant);
    let at = parse_instant(at).unwrap_or_else(Utc::now);
    if paused_at.is_some_and(|paused| paused > at) {
        return Ok(());
    }
    clear_pause(pool, job_id, true, Utc::now()).await
}

/// Payload keys an owner directive never sets: the breaker owns the pause fields (a pause is
/// cleared by resuming the job), and what a job runs changes only through `cron.run`.
const DIRECTIVE_LOCKED_KEYS: &[&str] = &[
    PAUSED_REASON_KEY,
    PAUSED_AT_KEY,
    PAUSED_SIGNATURE_KEY,
    "command",
    "script",
    "shell",
];

/// RFC 7396 merge: a `null` removes the key, an object merges into an object, anything else
/// replaces the value.
fn merge_patch(target: &mut Value, patch: &Value) {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeRequest {
    Run {
        id: String,
        force: bool,
        /// Who asked for the run, recorded on its `cron_runs.started_by`: `run-now` unless the
        /// caller names itself (`verifier:<goal_id>` for a cron goal's verifier).
        started_by: String,
    },
    Approve {
        problem_id: i64,
        owner_token: String,
    },
}

/// Run-now caller recorded when the request names none.
pub const STARTED_BY_RUN_NOW: &str = "run-now";
/// Caller recorded on a run the scheduler started for a due occurrence.
pub const STARTED_BY_SCHEDULED: &str = "scheduled";
/// Caller recorded on a rerun cron remediation started itself (a verified or owner-approved rerun).
pub const STARTED_BY_REMEDIATION: &str = "remediation";
/// Prefix of the caller a cron goal's verifier records: `verifier:<goal_id>`.
pub const STARTED_BY_VERIFIER_PREFIX: &str = "verifier:";

/// Longest `startedBy` a run-now request may carry.
const STARTED_BY_MAX_CHARS: usize = 120;

/// One JSON line. A job id is a JSON string. An approval is an object.
/// `{"id":"...","startedBy":"..."}` is accepted for the ferryx helper (`ferryx hub cron
/// run-now`); `startedBy` defaults to [`STARTED_BY_RUN_NOW`].
pub fn parse_native_request(line: &str) -> Result<NativeRequest> {
    let value: Value = serde_json::from_str(line.trim())
        .map_err(|error| HubError::message(format!("cron socket: {error}")))?;
    if let Some(id) = value.as_str() {
        if id.is_empty() {
            return Err(HubError::message("cron socket job id is empty"));
        }
        return Ok(NativeRequest::Run {
            id: id.to_owned(),
            force: false,
            started_by: STARTED_BY_RUN_NOW.to_owned(),
        });
    }
    if let Some(problem_id) = value.get("approve_problem").and_then(Value::as_i64) {
        let owner_token = value
            .get("owner_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if owner_token.is_empty() {
            return Err(HubError::message("cron approval needs an owner token"));
        }
        return Ok(NativeRequest::Approve {
            problem_id,
            owner_token,
        });
    }
    if let Some(id) = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        let force = value.get("force").and_then(Value::as_bool) == Some(true);
        let started_by = match value.get("startedBy") {
            None | Some(Value::Null) => STARTED_BY_RUN_NOW.to_owned(),
            Some(Value::String(caller))
                if !caller.trim().is_empty()
                    && caller.trim() == caller
                    && caller.chars().count() <= STARTED_BY_MAX_CHARS
                    && !caller.chars().any(char::is_control) =>
            {
                caller.clone()
            }
            Some(_) => {
                return Err(HubError::message(
                    "cron socket startedBy must be a short non-empty string",
                ))
            }
        };
        return Ok(NativeRequest::Run {
            id: id.to_owned(),
            force,
            started_by,
        });
    }
    Err(HubError::message(
        "cron socket expected a job id string or an approval",
    ))
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct RunReceipt {
    pub job_id: String,
    pub run_id: String,
    pub status: String,
    pub output: Option<String>,
    pub last_delivery_error: Option<String>,
    pub error: Option<String>,
}

pub fn script_from_payload(payload: &Value) -> Option<String> {
    ["command", "script", "shell"].iter().find_map(|key| {
        payload
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    })
}

pub async fn health_lines(pool: &SqlitePool) -> Result<Vec<String>> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, expression, next_run_at FROM scheduled_jobs WHERE enabled = 1 ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    let mut lines: Vec<String> = rows
        .into_iter()
        .map(|(id, expression, next)| {
            format!(
                "• `{id}`: `{expression}` (Next: `{}`)",
                next.unwrap_or_else(|| "paused".into())
            )
        })
        .collect();
    // The supervisor's last seven UTC days: the table `docs/supervisor/measurements.md`
    // explains. Cron lines above keep their `•` prefix; these are grouped under one header.
    let measured = crate::supervisor::measurements::last_n_days(pool, 7).await?;
    lines.push("supervisor measurements (last 7 UTC days):".to_owned());
    lines.extend(
        crate::supervisor::measurements::format_health_table(&measured)
            .lines()
            .map(str::to_owned),
    );
    Ok(lines)
}

/// Runs one scheduled job and writes a `cron_runs` row. A publishing job is refused
/// until `approve` has matched its owner token. A disabled job is refused unless
/// `force` is set. A successful run is delivered the same way a scheduled run is.
pub async fn run_native_job(
    pool: &SqlitePool,
    job_id: &str,
    approved: bool,
    force: bool,
    started_by: &str,
) -> Result<RunReceipt> {
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT payload_json, enabled FROM scheduled_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(pool)
            .await?;
    let Some((payload_json, enabled)) = row else {
        return Ok(RunReceipt {
            job_id: job_id.to_owned(),
            run_id: String::new(),
            status: "failed".into(),
            output: None,
            last_delivery_error: None,
            error: Some(format!("cron job {job_id} not found")),
        });
    };
    if let Some(refusal) = crate::cron_pin::refusal_for(pool, job_id).await? {
        return Ok(RunReceipt {
            job_id: job_id.to_owned(),
            run_id: String::new(),
            status: "failed".into(),
            output: None,
            last_delivery_error: None,
            error: Some(refusal),
        });
    }
    let payload: Value = serde_json::from_str(&payload_json)
        .map_err(|error| HubError::message(format!("invalid cron payload: {error}")))?;
    if enabled != 1 && !force {
        return Ok(RunReceipt {
            job_id: job_id.to_owned(),
            run_id: String::new(),
            status: "failed".into(),
            output: None,
            last_delivery_error: None,
            error: Some(format!(
                "cron job {job_id} is disabled; pass force to run it"
            )),
        });
    }
    if publishing(job_id, &payload) && !approved {
        return Ok(RunReceipt {
            job_id: job_id.to_owned(),
            run_id: String::new(),
            status: "failed".into(),
            output: None,
            last_delivery_error: None,
            error: Some("publishing rerun requires owner approval through remediation".into()),
        });
    }
    let run_id = uuid::Uuid::new_v4().to_string();
    let started = now_rfc3339();
    sqlx::query(
        "INSERT INTO cron_runs(id, job_id, status, started_at, output, started_by, owner_pid) VALUES(?,?, 'running', ?, '', ?, ?)",
    )
    .bind(&run_id)
    .bind(job_id)
    .bind(&started)
    .bind(started_by)
    .bind(i64::from(std::process::id()))
    .execute(pool)
    .await?;
    let model = crate::supervisor::restricted::JobModel;
    let skills = skills_root_from_env();
    let work = Box::pin(crate::cron_exec::with_run(
        &run_id,
        crate::cron_exec::run_payload(pool, job_id, &payload, &model, skills.as_deref()),
    ));
    let outcome = until_stopped(pool, work).await;
    if let Ok(executed) = &outcome {
        if let Some(hash) = &executed.monitor_hash {
            let _ = crate::cron_exec::commit_monitor(pool, job_id, hash).await;
        }
    }
    let (status, output, error, deliver) = match outcome {
        Ok(executed) => ("succeeded", Some(executed.output), None, executed.deliver),
        Err(error) => ("failed", None, Some(error.to_string()), false),
    };
    sqlx::query(
        "UPDATE cron_runs SET status = ?, finished_at = ?, output = ?, error = ? WHERE id = ?",
    )
    .bind(status)
    .bind(now_rfc3339())
    .bind(output.clone().unwrap_or_default())
    .bind(error.clone())
    .bind(&run_id)
    .execute(pool)
    .await?;
    if let Some(why) = error
        .as_deref()
        .and_then(|error| error.strip_prefix(crate::supervisor::restricted::JOB_CUT))
    {
        crate::spend_guard::tell_job_cut_short(pool, job_id, &run_id, why).await?;
    }
    let explicit = if status == "succeeded" {
        run_delivery(pool, &run_id).await.unwrap_or(None)
    } else {
        None
    };
    let last_delivery_error = if let Some(explicit) = explicit {
        explicit.error
    } else if status == "succeeded" && deliver {
        match output.as_deref() {
            Some(text) if should_deliver(text) => {
                deliver_run_output(pool, job_id, &payload, text).await
            }
            _ => None,
        }
    } else {
        None
    };
    // A run-now or remediation rerun that succeeded and delivered settles the job like a
    // scheduled clean run does, including the failure streak and last error the owner brief
    // reads (2026-12-17: a job fixed by a run-now kept reporting "5 consecutive failures").
    if status == "succeeded"
        && last_delivery_error.is_none()
        && expected_output_miss(&payload, output.as_deref().unwrap_or("")).is_none()
    {
        sqlx::query(
            "UPDATE scheduled_jobs SET consecutive_failures = 0,
                    payload_json = json_set(payload_json, '$.last_status', 'succeeded',
                                            '$.last_error', json('null'),
                                            '$.last_delivery_error', json('null')),
                    updated_at = ?
              WHERE id = ?",
        )
        .bind(now_rfc3339())
        .bind(job_id)
        .execute(pool)
        .await?;
        resolve_after_success(pool, job_id, &now_rfc3339(), Some(run_id.as_str())).await?;
    }
    Ok(RunReceipt {
        job_id: job_id.to_owned(),
        run_id,
        status: status.into(),
        output,
        last_delivery_error,
        error,
    })
}

/// Why a job was ended by the owner's "stop everything".
const OWNER_STOP: &str = "the owner stopped everything";

/// Whether `error` is that of a run the owner's stop ended.
fn cut_by_owner(error: Option<&str>) -> bool {
    error.and_then(|error| error.strip_prefix(crate::supervisor::restricted::JOB_CUT))
        == Some(OWNER_STOP)
}

/// How often a running job reads the stop without being told: it may be said to another process,
/// such as the daemon that took over the hub while this one finishes its jobs.
const STOP_RECHECK: Duration = Duration::from_secs(5);

/// Runs the `work` of a started job until the owner stops everything. Dropping it kills the
/// process tree of its script and stops its agent's turn in the harness.
async fn until_stopped<T>(
    pool: &SqlitePool,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    use crate::supervisor::owner_commands::{is_stopped, stop_changes};
    use crate::supervisor::restricted::{JOB_CUT, JOB_HELD};
    use crate::supervisor::usage_limits::STOPPED;
    let mut changes = stop_changes();
    if is_stopped(pool).await? {
        return Err(HubError::message(format!("{JOB_HELD}{STOPPED}")));
    }
    // Polled beside the work, which may hold the connection the read waits for.
    let stopped = async {
        loop {
            tokio::select! {
                _ = changes.changed() => {}
                () = tokio::time::sleep(STOP_RECHECK) => {}
            }
            match is_stopped(pool).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => tracing::warn!(%error, "a running job did not read the stop"),
            }
        }
    };
    tokio::select! {
        biased;
        done = work => done,
        () = stopped => Err(HubError::message(format!("{JOB_CUT}{OWNER_STOP}"))),
    }
}

/// How many started jobs run on this computer now, in this process or another. Only those of jobs
/// `pinning` owns: a run of another machine was copied here with that machine's pid.
pub(crate) async fn running_jobs(
    pool: &SqlitePool,
    pinning: &crate::cron_pin::Pinning,
) -> Result<usize> {
    let owners: Vec<i64> = sqlx::query_scalar(&format!(
        "SELECT owner_pid FROM cron_runs
          WHERE status = 'running' AND unstarted_occurrence IS NULL AND owner_pid IS NOT NULL
            AND job_id IN (SELECT id FROM scheduled_jobs WHERE {OWNED_JOB})"
    ))
    .bind(&pinning.machine)
    .fetch_all(pool)
    .await?;
    Ok(owners
        .into_iter()
        .filter(|pid| u32::try_from(*pid).is_ok_and(process_alive))
        .count())
}

async fn run_shell(script: &str) -> Result<String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        crate::child_env::command("sh")
            .arg("-c")
            .arg(script)
            .output(),
    )
    .await
    .map_err(|_| HubError::message("cron script timed out"))?
    .map_err(|error| HubError::message(error.to_string()))?;
    if !output.status.success() {
        return Err(HubError::message(format!(
            "cron script failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub async fn approve_problem(
    pool: &SqlitePool,
    problem_id: i64,
    token: &str,
) -> Result<RunReceipt> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT job_id, owner_token FROM cron_problems WHERE id = ?")
            .bind(problem_id.to_string())
            .fetch_optional(pool)
            .await?;
    let Some((job_id, stored)) = row else {
        return Ok(failed_receipt(
            "",
            &format!("problem {problem_id} not found"),
        ));
    };
    // A problem the remediator escalated carries only its token's hash. The remediator spends
    // the token, grants one more verified rerun, and settles the problem.
    if crate::cron_remediate::installed().is_some() && stored.is_none() {
        return match crate::cron_remediate::approve_rerun(problem_id, token).await {
            Ok(receipt) => Ok(receipt),
            Err(error) => Ok(failed_receipt(&job_id, &error.to_string())),
        };
    }
    if stored.as_deref() != Some(token) {
        return Ok(failed_receipt(&job_id, "owner token does not match"));
    }
    sqlx::query("UPDATE cron_problems SET status = 'approved' WHERE id = ?")
        .bind(problem_id.to_string())
        .execute(pool)
        .await?;
    // Approval does not override `enabled`. A disabled job stays unrun until
    // someone passes force on the cron socket.
    run_native_job(pool, &job_id, true, false, STARTED_BY_REMEDIATION).await
}

fn failed_receipt(job_id: &str, error: &str) -> RunReceipt {
    RunReceipt {
        job_id: job_id.to_owned(),
        run_id: String::new(),
        status: "failed".into(),
        output: None,
        last_delivery_error: None,
        error: Some(error.to_owned()),
    }
}

pub async fn handle_native_line(pool: &SqlitePool, line: &str) -> String {
    let response = match parse_native_request(line) {
        Ok(NativeRequest::Run {
            id,
            force,
            started_by,
        }) => run_native_job(pool, &id, false, force, &started_by).await,
        Ok(NativeRequest::Approve {
            problem_id,
            owner_token,
        }) => approve_problem(pool, problem_id, &owner_token).await,
        Err(error) => Ok(failed_receipt("", &error.to_string())),
    };
    match response {
        Ok(receipt) => serde_json::to_string(&receipt).unwrap_or_else(|_| {
            "{\"status\":\"failed\",\"error\":\"receipt encoding failed\"}".into()
        }),
        Err(error) => serde_json::json!({"status":"failed","error":error.to_string()}).to_string(),
    }
}

/// Binds one socket. A live peer means another gateway owns it and this process leaves it alone.
#[cfg(unix)]
pub async fn bind_native_socket(path: &std::path::Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
    }
    if tokio::fs::try_exists(path).await.unwrap_or(false) {
        if tokio::net::UnixStream::connect(path).await.is_ok() {
            return Err(HubError::message(format!(
                "cron socket {} is already owned",
                path.display()
            )));
        }
        let _ = tokio::fs::remove_file(path).await;
    }
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let compact = uuid::Uuid::new_v4().to_string().replace('-', "");
    let staging = parent.join(format!(".cs{}", &compact[..8]));
    tokio::fs::create_dir(&staging)
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    let staged = staging.join("s");
    let bound = async {
        tokio::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o700)).await?;
        let listener = tokio::net::UnixListener::bind(&staged)?;
        tokio::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).await?;
        tokio::fs::rename(&staged, path).await?;
        std::io::Result::Ok(listener)
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&staging).await;
    bound.map_err(|error| HubError::message(error.to_string()))
}

/// Answers run-now and approve requests on `path`. Each request is one of `runs`: it outlives this
/// listener, but not the hub that owns `pool`, whose end the caller is told.
#[cfg(unix)]
pub async fn serve_native_socket(
    path: std::path::PathBuf,
    pool: SqlitePool,
    runs: &'static crate::runs::Runs,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let listener = bind_native_socket(&path).await?;
    loop {
        tokio::select! {
            changed = stop.changed() => {
                // A dropped sender is a stop. `changed()` is ready on every poll after the
                // sender is gone, so waiting for `true` here would spin a worker thread.
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        tracing::warn!(%error, "cron socket accept failed");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let pool = pool.clone();
                runs.start(|ended| async move {
                    let mut stream = tokio::io::BufReader::new(stream);
                    let mut line = String::new();
                    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
                    let read = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        stream.read_line(&mut line),
                    )
                    .await;
                    if !matches!(read, Ok(Ok(_))) {
                        return;
                    }
                    let response = tokio::select! {
                        response = handle_native_line(&pool, &line) => response,
                        () = ended.wait() => serde_json::json!({
                            "status": "failed",
                            "error": INTERRUPTED_ERROR,
                        })
                        .to_string(),
                    };
                    let _ = stream.get_mut().write_all(format!("{response}\n").as_bytes()).await;
                });
            }
        }
    }
    let _ = tokio::fs::remove_file(&path).await;
    Ok(())
}

pub fn parse_run_now(line: &str) -> Result<String> {
    let value: Value = serde_json::from_str(line)
        .map_err(|error| HubError::message(format!("cron-run-now: {error}")))?;
    value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| HubError::message("cron-run-now needs an id"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedJob {
    pub id: String,
    /// `next_run_at` captured before the claim clears it. That instant is `last_occurrence`.
    pub occurrence: Option<String>,
    /// The `cron_runs` row this claim opened. The run is finished by this id only.
    pub run_id: String,
}

pub const LEASE_EXPIRED_ERROR: &str = "lease expired before completion";

/// The error of a run whose hub closed, or whose batch was dropped, before it finished.
pub const INTERRUPTED_ERROR: &str =
    "interrupted: the hub that ran this job closed before it finished";

/// Payload flag: a run interrupted by a lost owner (daemon restart, crash) is run again at
/// once instead of waiting for the next occurrence. Only for jobs that are safe to repeat.
pub const RETRY_INTERRUPTED_KEY: &str = "retry_interrupted";
/// How long the scheduler sleeps at most while another process runs one of its jobs: that process
/// may exit or give the occurrence back, and neither wakes this one.
const OTHER_OWNER_RECHECK: TimeDelta = TimeDelta::minutes(1);
/// How often a running batch pushes its leases forward.
pub const LEASE_RENEW_EVERY: Duration = Duration::from_secs(60);

/// The runs this process is driving right now, so a batch that is dropped (handover, setup
/// restart, panic) can be told apart from one that is still alive. Ownership of a `cron_runs`
/// row is only a pid, and a daemon that retired its hub outlives the runs it abandoned, so a
/// pid cannot answer this question: `is_alive` says true for a generation that is already
/// gone. Membership in this set can.
static IN_FLIGHT: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn in_flight(run_id: &str) -> bool {
    IN_FLIGHT
        .lock()
        .map(|set| set.contains(run_id))
        .unwrap_or(false)
}

/// The settle tasks an abandoned batch spawned, so a test can await them instead of sleeping.
/// `SETTLE_GATE` serializes every test that can spawn or await one: a test must never await a
/// task another test spawned, or its own assertion could run before its row was settled.
#[cfg(test)]
static SETTLE_TASKS: Mutex<Vec<tokio::task::JoinHandle<()>>> = Mutex::new(Vec::new());

#[cfg(test)]
static SETTLE_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Awaits every settle task spawned so far and reports how many there were.
#[cfg(test)]
async fn settle_spawned() -> usize {
    let handles: Vec<_> = SETTLE_TASKS
        .lock()
        .map(|mut handles| handles.drain(..).collect())
        .unwrap_or_default();
    let count = handles.len();
    for handle in handles {
        let _ = handle.await;
    }
    count
}

/// Starts the settle task for an abandoned batch. In a test the handle is kept so the row can
/// be asserted as soon as it is settled, without waiting on a timer.
fn launch_settle(pool: SqlitePool, run_ids: Vec<String>) {
    // A drop can land while the runtime is already tearing down; there is nothing left to
    // settle then, and the row's dead pid lets a later scheduler reclaim it at once.
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let task = crate::running_bot::spawn(async move {
        if let Err(error) = settle_abandoned_runs(&pool, &run_ids).await {
            tracing::warn!(%error, "could not settle abandoned cron runs");
        }
    });
    #[cfg(test)]
    {
        let _ = SETTLE_TASKS.lock().map(|mut handles| handles.push(task));
    }
    #[cfg(not(test))]
    drop(task);
}

/// Called the moment a run's row is settled, so the batch guard leaves it alone.
fn leave_in_flight(run_id: &str) {
    if let Ok(mut set) = IN_FLIGHT.lock() {
        set.remove(run_id);
    }
}

/// Removes a batch's runs from `IN_FLIGHT` when the batch ends, however it ends. A batch that
/// is aborted or dropped never reaches its `finish_run`, so its rows would stay `running` with
/// this process's pid until the stale-lease net gave up on them.
struct InFlight {
    pool: SqlitePool,
    run_ids: Vec<String>,
}

impl InFlight {
    fn new(pool: SqlitePool, run_ids: &[String]) -> Self {
        if let Ok(mut set) = IN_FLIGHT.lock() {
            set.extend(run_ids.iter().cloned());
        }
        Self {
            pool,
            run_ids: run_ids.to_vec(),
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let unsettled = match IN_FLIGHT.lock() {
            Ok(mut set) => self
                .run_ids
                .iter()
                .filter(|run_id| set.remove(*run_id))
                .cloned()
                .collect::<Vec<String>>(),
            Err(_) => return,
        };
        if unsettled.is_empty() {
            return;
        }
        // Dropped while still in flight means the batch was abandoned, not finished.
        // `finish_run` leaves the set only when it settled the row itself.
        launch_settle(self.pool.clone(), unsettled);
    }
}

/// Records every run of this process in `pool` as interrupted, once the closing hub ended them
/// ([`crate::runs::Runs::end`]) and before its database closes.
pub async fn settle_ended_runs(pool: &SqlitePool) -> Result<()> {
    let run_ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM cron_runs WHERE status = 'running' AND owner_pid = ?")
            .bind(i64::from(std::process::id()))
            .fetch_all(pool)
            .await?;
    if run_ids.is_empty() {
        return Ok(());
    }
    settle_abandoned_runs(pool, &run_ids).await
}

/// Fails the runs of a dropped batch and reschedules their jobs. Each row is settled only
/// while it is still running under this process's pid, so a row another owner already
/// recovered is left alone. A claim whose job never started is due again.
///
/// The occurrence of a started job is not replayed even when the interrupt was clean: the job
/// gets its next future occurrence, exactly as a lease that ran out does. The script's process
/// tree was killed with the batch and an agent's turn is stopped in its harness, but either may
/// already have done part of its work; running it again now could double that side effect.
async fn settle_abandoned_runs(pool: &SqlitePool, run_ids: &[String]) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    let now = Utc::now();
    for run_id in run_ids {
        let row: Option<(String, Option<i64>)> = sqlx::query_as(
            "SELECT job_id, owner_pid FROM cron_runs WHERE id = ? AND status = 'running'",
        )
        .bind(run_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((job_id, owner_pid)) = row else {
            continue;
        };
        let owner = owner_pid.and_then(|pid| u32::try_from(pid).ok());
        if owner != Some(std::process::id()) {
            continue;
        }
        if fail_run_and_reschedule(&mut tx, run_id, &job_id, None, INTERRUPTED_ERROR, now).await? {
            tracing::warn!(%job_id, %run_id, "cron run was abandoned; settled and rescheduled");
        }
    }
    tx.commit().await?;
    // The scheduler may be asleep until these rows' leases end.
    poke_scheduler();
    Ok(())
}

/// Gives back every claim of this process that has not started, for a scheduler that begins: a
/// pass cut off between a claim and its run task, or a claim no rollback could record. A task
/// that still waits with such a claim does not start it ([`start_claim`]).
pub async fn restore_unstarted_claims(pool: &SqlitePool) -> Result<()> {
    let run_ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM cron_runs
         WHERE status = 'running' AND owner_pid = ? AND unstarted_occurrence IS NOT NULL",
    )
    .bind(i64::from(std::process::id()))
    .fetch_all(pool)
    .await?;
    if run_ids.is_empty() {
        return Ok(());
    }
    settle_abandoned_runs(pool, &run_ids).await
}

/// Whether a process with this pid currently exists. A direct, non-blocking OS query (no
/// child process, no shell), safe to call on the async runtime. pid 0 is never live.
/// An answer the OS cannot give errs toward live: a lease holder is never abandoned on a guess.
///
/// Unix: signal 0 tests existence without delivering a signal. EPERM means the pid exists
/// but belongs to another user, which is still a live owner; any other failure is gone.
///
/// Windows: the process object is opened for `SYNCHRONIZE` and waited on with a zero timeout:
/// live while unsignaled, gone once signaled (it exited; the object outlives the exit while any
/// handle is open). `OpenProcess` failing with `ERROR_INVALID_PARAMETER` means no such pid;
/// every other failure (`ERROR_ACCESS_DENIED`: another account's process) is reported live.
///
/// Other targets have no query and report every pid gone.
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: kill with signal 0 performs only the existence and permission check.
        let result = unsafe { sys::kill(pid, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
    #[cfg(windows)]
    {
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const ERROR_INVALID_PARAMETER: u32 = 87;
        const WAIT_OBJECT_0: u32 = 0;
        // SAFETY: OpenProcess returns a handle or null; it is closed exactly once below and
        // never escapes this block.
        let handle = unsafe { sys::OpenProcess(SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            // SAFETY: reads this thread's last error right after the failed call.
            return unsafe { sys::GetLastError() } != ERROR_INVALID_PARAMETER;
        }
        // SAFETY: a zero timeout never blocks; the handle is valid until CloseHandle.
        let signaled = unsafe { sys::WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0;
        // SAFETY: closes the handle opened above.
        unsafe { sys::CloseHandle(handle) };
        !signaled
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

#[cfg(unix)]
mod sys {
    unsafe extern "C" {
        pub fn kill(pid: i32, sig: i32) -> i32;
    }
}

#[cfg(windows)]
mod sys {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        pub fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        pub fn CloseHandle(handle: *mut c_void) -> i32;
        pub fn GetLastError() -> u32;
    }
}

fn parse_instant(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

fn warn_unparseable_next_run_at_once(job_id: &str, next_run_at: &str) {
    static WARNED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    > = std::sync::OnceLock::new();
    let set = WARNED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    if let Ok(mut guard) = set.lock() {
        if guard.len() >= 1024 {
            guard.clear();
        }
        if guard.insert((job_id.to_owned(), next_run_at.to_owned())) {
            tracing::warn!(
                job_id = %job_id,
                next_run_at = %next_run_at,
                "scheduled job has unparseable next_run_at and will not fire"
            );
        }
    }
}

/// Fails every `running` row whose lease expired and whose owner is gone (dead pid, or past
/// `STALE_LEASE`), plus every expired row this process owns but is no longer driving. A daemon
/// that died or handed over mid-batch left those rows behind with the job's `next_run_at`
/// cleared, so the job never ran again.
/// The job gets its next FUTURE occurrence: the missed one is never replayed, because a
/// script may already have had external effects. A claim whose job never started had none: its
/// occurrence is due again as soon as the lease ends, whoever owns it. A disabled job stays
/// disabled and a job someone rescheduled keeps its newer `next_run_at`. Returns the number of
/// recovered runs.
pub async fn recover_stale_runs<F>(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    is_alive: F,
) -> Result<u64>
where
    F: Fn(u32) -> bool,
{
    let rows: Vec<(String, String, Option<i64>, String, bool)> = sqlx::query_as(
        "SELECT id, job_id, owner_pid, lease_until, unstarted_occurrence IS NOT NULL
         FROM cron_runs WHERE status = 'running' AND lease_until IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    let stale: Vec<_> = rows
        .into_iter()
        .filter(|(run_id, _, owner_pid, lease_until, unstarted)| {
            let Some(lease) = parse_instant(lease_until) else {
                return false;
            };
            if lease > now {
                return false;
            }
            if *unstarted {
                return true;
            }
            let owner = owner_pid.and_then(|pid| u32::try_from(pid).ok());
            // Our own pid but not in flight: this process dropped the batch (handover, setup
            // restart, panic). The expired lease is proof enough. Holding these for
            // `STALE_LEASE` is what kept interrupted runs unscheduled for two hours.
            if owner == Some(std::process::id()) && !in_flight(run_id) {
                return true;
            }
            should_reclaim(owner, true, now - lease, &is_alive)
        })
        .map(|(run_id, job_id, owner_pid, lease_until, _)| (run_id, job_id, owner_pid, lease_until))
        .collect();
    fail_leased_runs(pool, stale, LEASE_EXPIRED_ERROR, now).await
}

/// Fails the `running` rows whose owner process is gone without waiting for their lease: a daemon
/// that crashed, or an older one that exited after a handover without recording its runs. Only for
/// jobs `pinning` owns: the runs of another machine's job were copied here with that machine's
/// pid. Returns the number of recovered runs.
async fn recover_dead_owner_runs<F>(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    pinning: &crate::cron_pin::Pinning,
    is_alive: F,
) -> Result<u64>
where
    F: Fn(u32) -> bool,
{
    let rows: Vec<(String, String, Option<i64>, String)> = sqlx::query_as(&format!(
        "SELECT id, job_id, owner_pid, lease_until FROM cron_runs
         WHERE status = 'running' AND lease_until IS NOT NULL
           AND job_id IN (SELECT id FROM scheduled_jobs WHERE {OWNED_JOB})"
    ))
    .bind(&pinning.machine)
    .fetch_all(pool)
    .await?;
    let orphaned: Vec<_> = rows
        .into_iter()
        .filter(|(_, _, owner_pid, _)| {
            owner_pid
                .and_then(|pid| u32::try_from(pid).ok())
                .is_some_and(|pid| pid != std::process::id() && !is_alive(pid))
        })
        .collect();
    fail_leased_runs(pool, orphaned, INTERRUPTED_ERROR, now).await
}

/// Fails each of `runs` (id, job, owner, lease) that still holds the lease it was judged by.
async fn fail_leased_runs(
    pool: &SqlitePool,
    runs: Vec<(String, String, Option<i64>, String)>,
    error: &str,
    now: DateTime<Utc>,
) -> Result<u64> {
    if runs.is_empty() {
        return Ok(0);
    }
    let mut failed = 0;
    let mut tx = pool.begin_write().await?;
    for (run_id, job_id, _, lease_until) in runs {
        let lease = Some(lease_until.as_str());
        if fail_run_and_reschedule(&mut tx, &run_id, &job_id, lease, error, now).await? {
            failed += 1;
            tracing::warn!(%job_id, %run_id, error, "cron run lost its owner; settled and rescheduled");
        }
    }
    tx.commit().await?;
    Ok(failed)
}

/// Fails one running row and gives its job its next occurrence. `lease_until` pins the exact
/// lease that was judged, so a renewal or a finish that landed in between wins. A job another
/// scheduler claimed meanwhile is left to that run. A claim whose job never started is rolled
/// back instead, and its own occurrence is due again. Returns false when the row had already moved.
async fn fail_run_and_reschedule(
    tx: &mut sqlx::Transaction<'static, sqlx::Sqlite>,
    run_id: &str,
    job_id: &str,
    lease_until: Option<&str>,
    error: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let now_text = now.to_rfc3339();
    let unstarted: Option<String> = sqlx::query_scalar(
        "SELECT unstarted_occurrence FROM cron_runs
         WHERE id = ?1 AND status = 'running' AND (?2 IS NULL OR lease_until = ?2)
           AND unstarted_occurrence IS NOT NULL",
    )
    .bind(run_id)
    .bind(lease_until)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(occurrence) = unstarted {
        if roll_back_claim(tx, job_id, run_id, &occurrence, &now_text).await? {
            return Ok(true);
        }
    }
    let changed = match lease_until {
        Some(lease) => sqlx::query(
            "UPDATE cron_runs SET status = 'failed', finished_at = ?, error = ? WHERE id = ? AND status = 'running' AND lease_until = ?",
        )
        .bind(&now_text)
        .bind(error)
        .bind(run_id)
        .bind(lease)
        .execute(&mut **tx)
        .await?
        .rows_affected(),
        None => sqlx::query(
            "UPDATE cron_runs SET status = 'failed', finished_at = ?, error = ? WHERE id = ? AND status = 'running'",
        )
        .bind(&now_text)
        .bind(error)
        .bind(run_id)
        .execute(&mut **tx)
        .await?
        .rows_affected(),
    };
    if changed == 0 {
        return Ok(false);
    }
    let job: Option<(String, String)> = sqlx::query_as(
        "SELECT expression, payload_json FROM scheduled_jobs
         WHERE id = ? AND enabled = 1 AND next_run_at IS NULL
           AND NOT EXISTS(SELECT 1 FROM cron_runs WHERE job_id = scheduled_jobs.id
                          AND status = 'running' AND lease_until IS NOT NULL)",
    )
    .bind(job_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((expression, payload_json)) = job else {
        return Ok(true);
    };
    let payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
    // A job that opted in runs the interrupted occurrence again at once; others (publishers
    // whose side effects may already have happened) wait for their next occurrence.
    let retry = payload.get(RETRY_INTERRUPTED_KEY).and_then(Value::as_bool) == Some(true);
    let expression = job_expression(&expression, &payload);
    let next = match next_run_tz(&expression, now, payload_timezone(&payload)) {
        Ok(_) if retry => now,
        Ok(next) if next > now => next,
        Ok(_) | Err(_) => {
            tracing::warn!(%job_id, "recovered cron job has no future occurrence; left unscheduled");
            return Ok(true);
        }
    };
    sqlx::query(
        "UPDATE scheduled_jobs SET next_run_at = ?, updated_at = ? WHERE id = ? AND enabled = 1 AND next_run_at IS NULL",
    )
    .bind(next.to_rfc3339())
    .bind(&now_text)
    .bind(job_id)
    .execute(&mut **tx)
    .await?;
    Ok(true)
}

/// Pushes the lease of every still-running run in `run_ids` to `now + LEASE`.
pub async fn renew_leases(
    pool: &SqlitePool,
    run_ids: &[String],
    now: DateTime<Utc>,
) -> Result<u64> {
    let lease = (now + LEASE).to_rfc3339();
    let mut renewed = 0;
    for run_id in run_ids {
        renewed +=
            sqlx::query("UPDATE cron_runs SET lease_until = ? WHERE id = ? AND status = 'running'")
                .bind(&lease)
                .bind(run_id)
                .execute(pool)
                .await?
                .rows_affected();
    }
    Ok(renewed)
}

/// Claims every due job for `owner_pid`. A job is claimed by one conditional UPDATE that
/// clears `next_run_at` only while it still holds the occurrence this scheduler read, so two
/// schedulers on one database (a draining predecessor next to its successor) never both run
/// the same occurrence: the loser's UPDATE changes no row and it opens no run.
/// Stale runs a dead or handed-over owner left behind are recovered first. Only jobs pinned to
/// this process's machine are claimed ([`crate::cron_pin::current`]).
pub async fn claim_due(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    owner_pid: u32,
) -> Result<Vec<ClaimedJob>> {
    claim_due_as(pool, now, owner_pid, &crate::cron_pin::current()).await
}

/// [`claim_due`] for the jobs `pinning` owns. Occurrences the job's machine let pass while
/// its scheduler was not running are recorded in `cron_missed`; only the latest runs.
pub async fn claim_due_as(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    owner_pid: u32,
    pinning: &crate::cron_pin::Pinning,
) -> Result<Vec<ClaimedJob>> {
    claim_due_with(pool, now, owner_pid, pinning, true).await
}

/// [`claim_due_as`]; without `core_up`, a job that needs a turn on the supervisor core stays due.
async fn claim_due_with(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    owner_pid: u32,
    pinning: &crate::cron_pin::Pinning,
    core_up: bool,
) -> Result<Vec<ClaimedJob>> {
    recover_stale_runs(pool, now, process_alive).await?;
    recover_dead_owner_runs(pool, now, pinning, process_alive).await?;
    clear_resumed_pauses(pool, now).await?;
    clear_resumed_retirements(pool, now).await?;
    // Held while the owner has everything stopped; the jobs stay due.
    if crate::supervisor::owner_commands::is_stopped(pool).await? {
        return Ok(Vec::new());
    }
    // Compare parsed UTC instants rather than raw RFC3339 strings so jobs stored with non-UTC
    // offsets (e.g. `+09:00`) or `Z` suffixes agree with `next_wait` and never cause a 0ms spin.
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(&format!(
        "SELECT id, next_run_at, expression, payload_json FROM scheduled_jobs
         WHERE enabled = 1 AND next_run_at IS NOT NULL AND {OWNED_JOB}"
    ))
    .bind(&pinning.machine)
    .fetch_all(pool)
    .await?;
    let mut due_rows: Vec<DueRow> = rows
        .into_iter()
        .filter_map(
            |(id, observed, expression, payload)| match parse_instant(&observed) {
                Some(at) => (at <= now && (core_up || !needs_core(&id, &payload)))
                    .then_some((at, id, observed, expression, payload)),
                None => {
                    warn_unparseable_next_run_at_once(&id, &observed);
                    None
                }
            },
        )
        .collect();
    due_rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut claimed = Vec::new();
    for due in due_rows {
        match claim_occurrence(pool, &due, now, owner_pid, pinning).await {
            Ok(Some(job)) => claimed.push(job),
            Ok(None) => {}
            // The jobs claimed so far still run; this one stays due.
            Err(error) if !claimed.is_empty() => {
                tracing::warn!(%error, job_id = %due.1, "cron occurrence was not claimed");
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(claimed)
}

/// Whether a run of the job takes a turn on the supervisor core.
fn needs_core(job_id: &str, payload_json: &str) -> bool {
    serde_json::from_str::<Value>(payload_json)
        .is_ok_and(|payload| crate::cron_exec::needs_agent(job_id, &payload))
}

/// A due job: its instant, id, `next_run_at` as read, expression and payload.
type DueRow = (DateTime<Utc>, String, String, String, String);

/// Claims one due occurrence for `owner_pid`. Its row keeps the occurrence until the job starts
/// ([`start_claim`]). `None` when another scheduler claimed it.
async fn claim_occurrence(
    pool: &SqlitePool,
    due: &DueRow,
    now: DateTime<Utc>,
    owner_pid: u32,
    pinning: &crate::cron_pin::Pinning,
) -> Result<Option<ClaimedJob>> {
    let (at, id, observed, expression, payload_json) = due;
    let now_text = now.to_rfc3339();
    let lease = (now + LEASE).to_rfc3339();
    let mut tx = pool.begin_write().await?;
    let won = sqlx::query(
        "UPDATE scheduled_jobs SET next_run_at = NULL, updated_at = ? WHERE id = ? AND enabled = 1 AND next_run_at = ?",
    )
    .bind(&now_text)
    .bind(id)
    .bind(observed)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !won {
        tx.rollback().await?;
        tracing::debug!(job_id = %id, "cron occurrence was claimed by another scheduler");
        return Ok(None);
    }
    let run_id = uuid::Uuid::new_v4().to_string();
    record_missed(&mut tx, id, pinning, *at, expression, payload_json, now).await?;
    sqlx::query("INSERT INTO cron_runs(id, job_id, status, owner_pid, lease_until, started_at, started_by, unstarted_occurrence) VALUES(?,?, 'running', ?, ?, ?, ?, ?)")
        .bind(&run_id)
        .bind(id)
        .bind(owner_pid)
        .bind(&lease)
        .bind(&now_text)
        .bind(STARTED_BY_SCHEDULED)
        .bind(observed)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(ClaimedJob {
        id: id.clone(),
        occurrence: Some(observed.clone()),
        run_id,
    }))
}

/// Records that the job of a claim starts now, before its first effect. False when the claim was
/// given back meanwhile or the owner stopped everything: the job must not run then, and the caller
/// gives the claim back ([`rollback_unstarted_claim`] leaves one already given back alone). On an
/// error the claim still counts as not started. The lease starts over, because the claim may have
/// outlived its own while it waited: a recovery that judged the row by the old lease leaves the
/// started run alone.
pub async fn start_claim(pool: &SqlitePool, run_id: &str) -> Result<bool> {
    let started = sqlx::query(
        "UPDATE cron_runs SET unstarted_occurrence = NULL, lease_until = ?
         WHERE id = ? AND status = 'running'
           AND NOT EXISTS(SELECT 1 FROM supervisor_stop)",
    )
    .bind((Utc::now() + LEASE).to_rfc3339())
    .bind(run_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(started == 1)
}

/// Maximum window (in seconds) a claimed cron job waits/retries for a busy lane before
/// settling as `skipped` and advancing to its next future occurrence.
pub const BUSY_RETRY_WINDOW_SECS: i64 = 600;

/// Payload keys recorded while a claimed run is waiting in the busy-retry window.
pub use crate::runtime_signals::{BUSY_RETRY_ATTEMPTS_KEY, BUSY_RETRY_CLAIMED_AT_KEY};

/// Outcome of an atomic once-only delivery claim on a running `cron_runs` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryClaimOutcome {
    Claimed {
        job_id: String,
        payload_json: String,
    },
    AlreadyDelivered,
    NotRunningOrMissing,
}

/// Atomically claims the single explicit `deliver_output` delivery slot for a running cron run.
///
/// Executes inside `BEGIN IMMEDIATE` so concurrent callers across processes can never deliver
/// output more than once for the same run. The caller then records the outcome with
/// [`settle_cron_run_delivery`] or [`release_cron_run_delivery`].
pub async fn claim_cron_run_delivery(
    pool: &SqlitePool,
    run_id: &str,
    now: DateTime<Utc>,
) -> Result<DeliveryClaimOutcome> {
    let run_id = run_id.trim();
    if run_id.is_empty() {
        return Ok(DeliveryClaimOutcome::NotRunningOrMissing);
    }
    let now_text = now.to_rfc3339();
    let mut tx = pool.begin_write().await?;
    let updated = sqlx::query(
        "UPDATE cron_runs SET delivered_at = ?, delivery_deadline = ?, delivery_error = NULL \
          WHERE id = ? AND status = 'running' AND delivered_at IS NULL",
    )
    .bind(&now_text)
    .bind((now + DELIVERY_DECISION_LIMIT).to_rfc3339())
    .bind(run_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if updated == 1 {
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT r.job_id, j.payload_json \
               FROM cron_runs r \
               LEFT JOIN scheduled_jobs j ON j.id = r.job_id \
              WHERE r.id = ?",
        )
        .bind(run_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some((job_id, payload_json)) = row else {
            return Ok(DeliveryClaimOutcome::NotRunningOrMissing);
        };
        return Ok(DeliveryClaimOutcome::Claimed {
            job_id,
            payload_json: payload_json.unwrap_or_else(|| "{}".to_owned()),
        });
    }

    let existing: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT status, delivered_at FROM cron_runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(match existing {
        Some((_, Some(_))) => DeliveryClaimOutcome::AlreadyDelivered,
        _ => DeliveryClaimOutcome::NotRunningOrMissing,
    })
}

/// Gives back the slot [`claim_cron_run_delivery`] took at `claimed_at`, for a delivery that
/// certainly reached nobody: the run may deliver again, or its end delivers the output. The run
/// may have ended meanwhile, so its status does not matter.
pub async fn release_cron_run_delivery(
    pool: &SqlitePool,
    run_id: &str,
    claimed_at: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        "UPDATE cron_runs SET delivered_at = NULL, delivery_deadline = NULL \
          WHERE id = ? AND delivered_at = ?",
    )
    .bind(run_id)
    .bind(claimed_at.to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Keeps the slot taken at `claimed_at`. `error` says why the message did not certainly reach
/// every target.
pub async fn settle_cron_run_delivery(
    pool: &SqlitePool,
    run_id: &str,
    claimed_at: DateTime<Utc>,
    error: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "UPDATE cron_runs SET delivery_deadline = NULL, delivery_error = ? \
          WHERE id = ? AND delivered_at = ?",
    )
    .bind(error)
    .bind(run_id)
    .bind(claimed_at.to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Longest an explicit delivery may take; past it the outcome counts as unknown.
pub const CRON_DELIVERY_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

/// How long after the claim a delivery whose daemon never recorded an outcome counts as in flight.
const DELIVERY_DECISION_LIMIT: TimeDelta = TimeDelta::seconds(135);

/// An explicit delivery of a run that keeps its once-only slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunDelivery {
    /// Why the message did not certainly reach every target.
    pub error: Option<String>,
}

/// The explicit delivery of `run_id`, if it made one. One still in flight is waited for, as it
/// may turn out to have reached nobody; it may run in another process than this one, so its state
/// is read from the database.
pub async fn run_delivery(pool: &SqlitePool, run_id: &str) -> Result<Option<RunDelivery>> {
    loop {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT delivered_at, delivery_deadline, delivery_error FROM cron_runs WHERE id = ?",
        )
        .bind(run_id)
        .fetch_optional(pool)
        .await?;
        let Some((Some(_), deadline, error)) = row else {
            return Ok(None);
        };
        let Some(deadline) = deadline else {
            return Ok(Some(RunDelivery { error }));
        };
        let in_flight = DateTime::parse_from_rfc3339(&deadline).is_ok_and(|end| Utc::now() < end);
        if !in_flight {
            let error = "the delivery ended without a recorded outcome".to_owned();
            return Ok(Some(RunDelivery { error: Some(error) }));
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// Rolls back a claimed cron occurrence that failed to dispatch before execution started.
///
/// Inside a single `BEGIN IMMEDIATE` transaction, marks the still-`running` `cron_runs` row
/// `'rolled_back'` (only while `status = 'running'` and `delivered_at IS NULL`) and restores
/// `scheduled_jobs.next_run_at = original_occurrence` when `enabled = 1 AND next_run_at IS NULL`.
pub async fn rollback_unstarted_claim(
    pool: &SqlitePool,
    job_id: &str,
    run_id: &str,
    original_occurrence: DateTime<Utc>,
) -> Result<bool> {
    let now_text = Utc::now().to_rfc3339();
    let occurrence = original_occurrence.to_rfc3339();
    let mut tx = pool.begin_write().await?;
    let rolled_back = roll_back_claim(&mut tx, job_id, run_id, &occurrence, &now_text).await?;
    tx.commit().await?;
    if rolled_back {
        leave_in_flight(run_id);
        poke_scheduler();
    }
    Ok(rolled_back)
}

/// [`rollback_unstarted_claim`] inside `tx`.
async fn roll_back_claim(
    tx: &mut sqlx::Transaction<'static, sqlx::Sqlite>,
    job_id: &str,
    run_id: &str,
    occurrence: &str,
    now_text: &str,
) -> Result<bool> {
    let changed = sqlx::query(
        "UPDATE cron_runs \
            SET status = 'rolled_back', finished_at = ?, error = 'rolled back before execution started' \
          WHERE id = ? AND job_id = ? AND status = 'running' AND delivered_at IS NULL",
    )
    .bind(now_text)
    .bind(run_id)
    .bind(job_id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if changed == 0 {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE scheduled_jobs \
            SET next_run_at = ?, updated_at = ? \
          WHERE id = ? AND enabled = 1 AND next_run_at IS NULL",
    )
    .bind(occurrence)
    .bind(now_text)
    .bind(job_id)
    .execute(&mut **tx)
    .await?;
    Ok(true)
}

/// Settles a claimed cron run that did not start, because its lane stayed busy past the
/// busy-retry window or a stop, a limit or a fence held it: marks `cron_runs.status = 'skipped'`
/// and reschedules `scheduled_jobs.next_run_at` to the next future occurrence without
/// incrementing `consecutive_failures`. A job that runs once has no later occurrence and never
/// started, so it stays due: it is tried again after [`SKIPPED_ONCE_RETRY`], unless it expires
/// before that. The owner is told: of a job that waits by the computer that holds the bot, as long
/// as it does ([`held_once_jobs`]); of a run that is lost, and from a computer that has only events
/// to hand over, by a line kept here.
pub async fn settle_busy_skipped_run(
    pool: &SqlitePool,
    job_id: &str,
    run_id: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let after = after_hold(pool, job_id, now).await?;
    if after != AfterHold::Waits || !crate::holder::is_holder_now() {
        let again = after != AfterHold::Over;
        crate::spend_guard::tell_job_held(pool, job_id, reason, again).await?;
    }
    let now_text = now.to_rfc3339();
    let mut tx = pool.begin_write().await?;
    let changed = sqlx::query(
        "UPDATE cron_runs \
            SET status = 'skipped', finished_at = ?, error = ? \
          WHERE id = ? AND job_id = ? AND status = 'running'",
    )
    .bind(&now_text)
    .bind(reason)
    .bind(run_id)
    .bind(job_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 0 {
        tx.commit().await?;
        leave_in_flight(run_id);
        return Ok(());
    }
    let job: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT expression, payload_json, enabled \
           FROM scheduled_jobs \
          WHERE id = ? AND next_run_at IS NULL",
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((expression, payload_json, enabled)) = job {
        let mut payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
        let expression = job_expression(&expression, &payload);
        let tz = payload_timezone(&payload).map(str::to_owned);
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "last_status".to_owned(),
                Value::String("skipped".to_owned()),
            );
            obj.insert("last_run_at".to_owned(), Value::String(now_text.clone()));
            obj.insert("last_error".to_owned(), Value::String(reason.to_owned()));
            obj.remove(BUSY_RETRY_CLAIMED_AT_KEY);
            obj.remove(BUSY_RETRY_ATTEMPTS_KEY);
        }
        let next = if enabled != 1 {
            None
        } else if runs_once(&expression, &payload) {
            once_retry(&payload, now)
        } else {
            next_run_tz(&expression, now, tz.as_deref())
                .ok()
                .filter(|next| *next > now)
        };
        let next_enabled = if next.is_none() { 0_i64 } else { enabled };
        let updated_payload = serde_json::to_string(&payload).unwrap_or(payload_json);
        sqlx::query(
            "UPDATE scheduled_jobs \
                SET next_run_at = ?, enabled = ?, payload_json = ?, updated_at = ? \
              WHERE id = ? AND next_run_at IS NULL",
        )
        .bind(next.map(|t| t.to_rfc3339()))
        .bind(next_enabled)
        .bind(updated_payload)
        .bind(&now_text)
        .bind(job_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    leave_in_flight(run_id);
    poke_scheduler();
    Ok(())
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

/// SQL predicate over `scheduled_jobs` binding this machine's id: a job pinned to it. An
/// unpinned row is claimed by no enrolled machine until the lease settles its pin; only a
/// machine without an account machine id (nothing to pin to) runs its unpinned rows
/// ([`crate::cron_pin::Pinning::owns`]).
const OWNED_JOB: &str = "machine_id IS ?";

/// Most missed occurrences counted for one late claim, so a minutely job whose machine was
/// away for months costs a bounded loop.
const MISSED_COUNT_CAP: i64 = 10_000;

/// Records the occurrences of `job_id` that fell after the one claimed now (`due_at`) and are
/// already past: its machine was offline or its scheduler was not running, so they were missed.
/// They are not replayed and no other machine ran them.
async fn record_missed(
    tx: &mut sqlx::Transaction<'static, sqlx::Sqlite>,
    job_id: &str,
    pinning: &crate::cron_pin::Pinning,
    due_at: DateTime<Utc>,
    expression: &str,
    payload_json: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let payload: Value = serde_json::from_str(payload_json).unwrap_or(Value::Null);
    let expression = job_expression(expression, &payload);
    let timezone = payload_timezone(&payload);
    let (mut missed, mut first, mut at) = (0_i64, None, due_at);
    while missed < MISSED_COUNT_CAP {
        let Ok(next) = next_run_tz(&expression, at, timezone) else {
            break;
        };
        if next > now || next <= at {
            break;
        }
        first.get_or_insert(next);
        missed += 1;
        at = next;
    }
    let Some(first) = first else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO cron_missed(id, job_id, machine_id, first_missed_at, last_missed_at, missed, recorded_at)
         VALUES(?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(job_id)
    .bind(&pinning.machine)
    .bind(first.to_rfc3339())
    .bind(at.to_rfc3339())
    .bind(missed)
    .bind(now.to_rfc3339())
    .execute(&mut **tx)
    .await?;
    tracing::info!(%job_id, missed, "cron occurrences were missed while this machine's scheduler was not running");
    Ok(())
}

fn job_expression(column: &str, payload: &Value) -> String {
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

/// How long after a job that runs once was skipped it is tried again.
const SKIPPED_ONCE_RETRY: TimeDelta = TimeDelta::minutes(10);

/// When a job that runs once and was skipped at `now` is tried again: never when it expires first.
fn once_retry(payload: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let retry = now + SKIPPED_ONCE_RETRY;
    (!expired_by(payload, retry)).then_some(retry)
}

/// How a run that was held at `now` leaves its job.
#[derive(Clone, Copy, PartialEq)]
enum AfterHold {
    /// It has no later run.
    Over,
    /// The run is skipped and the job has a later one.
    Skipped,
    /// The job runs once, and that run is tried again.
    Waits,
}

async fn after_hold(pool: &SqlitePool, job_id: &str, now: DateTime<Utc>) -> Result<AfterHold> {
    let job: Option<(String, String, bool)> =
        sqlx::query_as("SELECT expression, payload_json, enabled FROM scheduled_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(pool)
            .await?;
    let Some((expression, payload, true)) = job else {
        return Ok(AfterHold::Over);
    };
    let payload = serde_json::from_str(&payload).unwrap_or(Value::Null);
    Ok(
        if !runs_once(&job_expression(&expression, &payload), &payload) {
            AfterHold::Skipped
        } else if once_retry(&payload, now).is_some() {
            AfterHold::Waits
        } else {
            AfterHold::Over
        },
    )
}

/// The jobs this computer runs once whose run was skipped and is to be tried again, each with why.
/// One that was moved to a later date since waits for that date, not for what held it.
pub async fn held_once_jobs(conn: &mut sqlx::SqliteConnection) -> Result<Vec<(String, String)>> {
    use crate::supervisor::restricted::JOB_HELD;
    let jobs: Vec<(String, String, String, String)> = sqlx::query_as(&format!(
        "SELECT id, expression, payload_json, next_run_at FROM scheduled_jobs
          WHERE enabled = 1 AND next_run_at IS NOT NULL AND {OWNED_JOB}
            AND instr(payload_json, '\"skipped\"') > 0"
    ))
    .bind(crate::cron_pin::current().machine)
    .fetch_all(conn)
    .await?;
    Ok(jobs
        .into_iter()
        .filter_map(|(id, expression, payload, next)| {
            let payload: Value = serde_json::from_str(&payload).ok()?;
            let skipped = DateTime::parse_from_rfc3339(payload["last_run_at"].as_str()?).ok()?;
            let next = DateTime::parse_from_rfc3339(&next).ok()?;
            let why = payload["last_error"].as_str()?;
            let why = why.strip_prefix(JOB_HELD).unwrap_or(why);
            let held = payload["last_status"] == "skipped"
                && next <= skipped + SKIPPED_ONCE_RETRY
                && runs_once(&job_expression(&expression, &payload), &payload);
            held.then(|| (id, why.to_owned()))
        })
        .collect())
}

/// Whether the job ends with its first run.
fn runs_once(expression: &str, payload: &Value) -> bool {
    expression.starts_with("once:")
        || payload.get("one_shot").and_then(Value::as_bool) == Some(true)
}

/// Whether the payload's `expires_at` is reached at `at`.
fn expired_by(payload: &Value, at: DateTime<Utc>) -> bool {
    payload
        .get("expires_at")
        .and_then(Value::as_str)
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .is_some_and(|expiry| expiry.with_timezone(&Utc) <= at)
}

fn should_disable_after(completed: u64, times: Option<u64>) -> bool {
    matches!(times, Some(limit) if limit > 0 && completed >= limit)
}

/// Bumps `repeat.completed` the way omo does, creating `repeat` when the payload has none.
fn increment_repeat_completed(payload: &mut Value) -> (Option<u64>, u64) {
    if let Some(repeat) = payload.get_mut("repeat") {
        if let Some(obj) = repeat.as_object_mut() {
            let times = obj.get("times").and_then(Value::as_u64);
            let completed = obj.get("completed").and_then(Value::as_u64).unwrap_or(0) + 1;
            obj.insert("completed".to_owned(), Value::from(completed));
            return (times, completed);
        }
    }
    let times = payload.get("times").and_then(Value::as_u64);
    let completed = payload
        .get("completed")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    if let Some(obj) = payload.as_object_mut() {
        if times.is_some() {
            obj.insert("completed".to_owned(), Value::from(completed));
        } else {
            let mut repeat_obj = serde_json::Map::new();
            repeat_obj.insert("completed".to_owned(), Value::from(completed));
            obj.insert("repeat".to_owned(), Value::Object(repeat_obj));
        }
    }
    (times, completed)
}

/// Finishes a run this scheduler still owns. Returns `Ok(false)` without touching the job
/// when the run is no longer `running` (stale recovery already failed it): a late finish
/// from an old owner must not re-enable, reschedule, or relabel anything.
pub async fn finish_run(
    pool: &SqlitePool,
    job_id: &str,
    run_id: &str,
    ok: bool,
    error: Option<&str>,
    output: &str,
    occurrence: Option<&str>,
) -> Result<bool> {
    let now = Utc::now();
    // A run that a stop, a limit or a fence kept from starting is skipped, not failed: it never
    // counts toward the breaker.
    if let Some(why) =
        error.filter(|error| error.starts_with(crate::supervisor::restricted::JOB_HELD))
    {
        settle_busy_skipped_run(pool, job_id, run_id, why, now).await?;
        return Ok(false);
    }
    let status = if ok { "succeeded" } else { "failed" };
    let owner_stopped = cut_by_owner(error);
    let changed = sqlx::query(
        "UPDATE cron_runs SET status = ?, finished_at = ?, error = ?, output = ? WHERE id = ? AND job_id = ? AND status = 'running'",
    )
    .bind(status)
    .bind(now.to_rfc3339())
    .bind(error)
    .bind(output)
    .bind(run_id)
    .bind(job_id)
    .execute(pool)
    .await?
    .rows_affected();
    // The row has a verdict now, either from this call or from an earlier recovery.
    leave_in_flight(run_id);
    if changed == 0 {
        tracing::warn!(%job_id, %run_id, "cron run was already settled; late finish ignored");
        return Ok(false);
    }
    let row: Option<(String, i64, String, i64)> = sqlx::query_as(
        "SELECT expression, consecutive_failures, payload_json, enabled FROM scheduled_jobs WHERE id = ?",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?;
    let Some((expression, failures, payload_json, job_enabled)) = row else {
        return Ok(true);
    };
    let mut payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
    let expression = job_expression(&expression, &payload);
    let tz = payload_timezone(&payload).map(str::to_owned);
    let (times, completed) = increment_repeat_completed(&mut payload);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("last_status".to_owned(), Value::String(status.to_owned()));
        obj.insert("last_run_at".to_owned(), Value::String(now.to_rfc3339()));
        if let Some(occurrence) = occurrence {
            obj.insert(
                "last_occurrence".to_owned(),
                Value::String(occurrence.to_owned()),
            );
        }
        if ok {
            obj.insert("last_error".to_owned(), Value::Null);
            obj.insert("last_delivery_error".to_owned(), Value::Null);
            obj.remove("retry_at");
        } else {
            let err = error.unwrap_or("cron run failed").to_owned();
            let lower = err.to_lowercase();
            obj.insert("last_error".to_owned(), Value::String(err.clone()));
            if lower.contains("deliver")
                || ADAPTERS.iter().any(|adapter| lower.contains(adapter.id()))
            {
                obj.insert("last_delivery_error".to_owned(), Value::String(err));
            } else {
                obj.insert("last_delivery_error".to_owned(), Value::Null);
            }
        }
    }
    let limit_reached = should_disable_after(completed, times);
    let once = runs_once(&expression, &payload);
    let expired = expired_by(&payload, now);
    let (mut next, consecutive, mut enabled) = if job_enabled == 0 {
        // Disabled while it ran: stays disabled and unscheduled.
        (
            None,
            if ok {
                0_i64
            } else {
                failures.saturating_add(1)
            },
            0_i64,
        )
    } else if once || expired || limit_reached {
        (
            None,
            if ok {
                0_i64
            } else {
                failures.saturating_add(1)
            },
            0_i64,
        )
    } else if ok {
        match next_run_tz(&expression, now, tz.as_deref()) {
            Ok(next) => (Some(next), 0_i64, 1_i64),
            Err(_) => (None, 0_i64, 0_i64),
        }
    } else if owner_stopped {
        // The stop says nothing about the job: no failure is counted and no run is put off.
        (
            Some(next_run_tz(&expression, now, tz.as_deref())?),
            failures,
            1_i64,
        )
    } else {
        let consecutive = failures.saturating_add(1);
        (
            next_run_after_failure(&expression, now, consecutive as u32, tz.as_deref())?,
            consecutive,
            1_i64,
        )
    };
    // The circuit breaker: a publish whose outcome is unknown pauses at once (a rerun could
    // publish twice); a recurring job whose last CRON_BREAKER_THRESHOLD runs failed the same
    // way pauses instead of retrying forever. An already paused job is not paused again.
    let signature = failure_signature(error);
    let pause_pending = payload
        .get(PAUSE_PENDING_AT_KEY)
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut pause = if ok || owner_stopped || paused_reason(&payload).is_some() {
        None
    } else if uncertain_publish(job_id, &payload, error, output) {
        Some(PAUSE_UNCERTAIN_PUBLISH)
    } else if enabled == 1
        && consecutive >= i64::from(CRON_BREAKER_THRESHOLD)
        && breaker_tripped(pool, job_id, &signature).await?
    {
        Some(PAUSE_REPEATED_FAILURE)
    } else {
        None
    };
    let mut paused_at = now.to_rfc3339();
    // The owner hears about a pause once: when it happens, or, for a publishing job, when the
    // breaker first trips. A publishing job then keeps its schedule (the pause is pending) until
    // that alert was delivered, so it never stops publishing without the owner knowing; its next
    // same-cause failure after the delivery pauses it under the same owner item. A failure with
    // another cause drops the pending pause and is escalated like any first failure.
    let mut notice = pause.map(|reason| (reason, false));
    let mut incident = pause;
    let mut pending_kept = false;
    if let Some(pending) = pause_pending.as_deref().filter(|_| !ok && !owner_stopped) {
        let pending_signature = payload
            .get(PAUSE_PENDING_SIGNATURE_KEY)
            .and_then(Value::as_str);
        let same_cause = pending_signature == Some(signature.as_str());
        if same_cause && pause == Some(PAUSE_REPEATED_FAILURE) {
            pending_kept = true;
            notice = None;
            let item = paused_owner_item_id(job_id, pending);
            if crate::owner_alert::delivered(pool, &item).await? {
                paused_at = pending.to_owned();
            } else {
                pause = None;
                incident = None;
            }
        } else {
            if let Some(obj) = payload.as_object_mut() {
                obj.remove(PAUSE_PENDING_AT_KEY);
                obj.remove(PAUSE_PENDING_SIGNATURE_KEY);
            }
            sqlx::query(
                "UPDATE inbox_decisions SET status = 'done' WHERE status = 'open' AND item_id = ?",
            )
            .bind(paused_owner_item_id(job_id, pending))
            .execute(pool)
            .await?;
        }
    } else if pause == Some(PAUSE_REPEATED_FAILURE) && publishing(job_id, &payload) {
        pause = None;
        incident = None;
        notice = Some((PAUSE_REPEATED_FAILURE, true));
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                PAUSE_PENDING_AT_KEY.to_owned(),
                Value::String(paused_at.clone()),
            );
            obj.insert(
                PAUSE_PENDING_SIGNATURE_KEY.to_owned(),
                Value::String(signature.clone()),
            );
        }
        // The signature keeps the error's words; a token or code in it is masked in the log.
        let logged = crate::outbound_redact::redact(&signature);
        tracing::warn!(%job_id, signature = %logged, "breaker tripped; pause waits for its alert");
    }
    if let Some(reason) = pause {
        next = None;
        enabled = 0;
        if let Some(obj) = payload.as_object_mut() {
            obj.remove("retry_at");
            obj.remove(PAUSE_PENDING_AT_KEY);
            obj.remove(PAUSE_PENDING_SIGNATURE_KEY);
            obj.insert(
                PAUSED_REASON_KEY.to_owned(),
                Value::String(reason.to_owned()),
            );
            obj.insert(PAUSED_AT_KEY.to_owned(), Value::String(paused_at.clone()));
            obj.insert(
                PAUSED_SIGNATURE_KEY.to_owned(),
                Value::String(signature.clone()),
            );
        }
        let logged = crate::outbound_redact::redact(&signature);
        tracing::warn!(%job_id, %reason, signature = %logged, "cron circuit breaker paused the job");
    }
    // A job that keeps skipping because its active window is over is retired: disabled, with
    // one line in the activity log instead of a skip notice on every run.
    let retired = pause.is_none()
        && enabled == 1
        && outside_window_skip(output)
        && kept_skipping(
            pool,
            job_id,
            payload.get(RETIRE_RESUMED_AT_KEY).and_then(Value::as_str),
        )
        .await?;
    if retired {
        next = None;
        enabled = 0;
        if let Some(obj) = payload.as_object_mut() {
            obj.remove("retry_at");
            obj.remove(RETIRE_RESUMED_AT_KEY);
            obj.insert(RETIRED_AT_KEY.to_owned(), Value::String(now.to_rfc3339()));
        }
    }
    if !ok {
        if let Some(next) = next {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("retry_at".to_owned(), Value::String(next.to_rfc3339()));
            }
        }
    }
    let payload_json = serde_json::to_string(&payload).unwrap_or(payload_json);
    sqlx::query("UPDATE scheduled_jobs SET next_run_at = ?, consecutive_failures = ?, enabled = ?, payload_json = ?, updated_at = ? WHERE id = ?")
        .bind(next.map(|t| t.to_rfc3339()))
        .bind(consecutive)
        .bind(enabled)
        .bind(payload_json)
        .bind(now_rfc3339())
        .bind(job_id)
        .execute(pool)
        .await?;
    // A run cut short by a limit is told to the owner once by [`note_run_health`], not repaired.
    let lead = crate::supervisor::restricted::JOB_CUT;
    let cut = error.is_some_and(|error| error.starts_with(lead));
    if let Some((kind, detail)) = incident_kind(status, error, false).filter(|_| !cut) {
        if remediation_due(consecutive as u32, false) || !ok {
            let incident = uuid::Uuid::new_v4().to_string();
            sqlx::query("INSERT INTO cron_incidents(id, job_id, kind, detail, status, created_at) VALUES(?,?,?,?, 'open', ?)")
                .bind(&incident)
                .bind(job_id)
                .bind(kind)
                .bind(&detail)
                .bind(now.to_rfc3339())
                .execute(pool)
                .await?;
            // With a remediator running, the failure is triaged first: an auto-fix is only
            // reported in the home channel, and the remediator itself escalates to the owner
            // when it cannot fix the job. Without one, the owner is told at once. A failure
            // that paused the job, or whose pause waits on its alert, is told once, by the pause
            // notice below.
            if crate::cron_remediate::installed().is_none()
                && pause.is_none()
                && notice.is_none()
                && !pending_kept
            {
                escalate_incident(pool, job_id, kind, &detail, now).await?;
            }
        }
    }
    if let Some(reason) = incident {
        sqlx::query("INSERT INTO cron_incidents(id, job_id, kind, detail, status, created_at) VALUES(?,?,?,?, 'open', ?)")
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(job_id)
            .bind(PAUSED_INCIDENT_KIND)
            .bind(format!("{reason}: {signature}"))
            .bind(&paused_at)
            .execute(pool)
            .await?;
    }
    if let Some((reason, pending)) = notice {
        let cause = error.unwrap_or(&signature);
        notify_pause(pool, job_id, reason, pending, cause, &paused_at).await?;
    }
    if retired {
        tracing::info!(%job_id, "cron job kept skipping outside its window; retired");
        let line = crate::locale::text(
            &format!("[크론 {job_id}] 실행 기간이 끝난 뒤 {RETIRE_AFTER_SKIPS}회 연속 건너뛰어 은퇴 처리하고 껐습니다."),
            &format!("[cron {job_id}] skipped outside its window {RETIRE_AFTER_SKIPS} runs in a row, so it was retired and disabled."),
        );
        if let Err(error) = crate::runtime_signals::record_log(pool, "info", &line).await {
            tracing::warn!(%error, %job_id, "cron retirement was not written to the activity log");
        }
    }
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueDelivery {
    pub job_id: String,
    pub text: String,
    pub targets: Vec<Delivery>,
    /// Run after every target was posted. Empty when the scheduler is not delivering.
    pub ack: Option<String>,
}

/// Same fault with different pids, timestamps, or hex ids shares one signature.
pub fn problem_signature(kind: &str, detail: &str) -> String {
    fn normalize(line: &str) -> String {
        static UUID_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        static HEX_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        static DIGITS_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let uuid = UUID_RE.get_or_init(|| {
            regex::Regex::new(r"\b[0-9a-fA-F]{8}-(?:[0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}\b").unwrap()
        });
        let hex = HEX_RE.get_or_init(|| regex::Regex::new(r"\b[0-9a-fA-F]{8,}\b").unwrap());
        let digits = DIGITS_RE.get_or_init(|| regex::Regex::new(r"[0-9]+").unwrap());
        let line = uuid.replace_all(line.trim(), "<uuid>");
        let line = hex.replace_all(&line, "<hex>");
        let line = digits.replace_all(&line, "#");
        // Runs before 2026-12 recorded the exit status as `Some(N)`/`None`; keep their
        // problems matching the same failure recorded as `exit code N`/`signal`.
        let line = line
            .replace(" with Some(#):", " with exit code #:")
            .replace(" with None:", " with signal:");
        line.to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(160)
            .collect()
    }
    let mut lines = detail
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let first = lines.next().map(normalize).unwrap_or_default();
    match lines.next_back().map(normalize) {
        Some(last) if last != first => format!("{kind}:{first} | {last}"),
        _ => format!("{kind}:{first}"),
    }
}

pub use crate::runtime_signals::{poke_scheduler, scheduler_wake};

/// How long the scheduler sleeps while the owner has everything stopped.
const STOPPED_RESCAN: Duration = Duration::from_secs(60);

pub async fn next_wait(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Duration> {
    next_wait_as(pool, now, &crate::cron_pin::current()).await
}

/// [`next_wait`] over the jobs `pinning` owns: a due job pinned to another machine is never
/// claimed here, so waking for it would spin the scheduler.
pub async fn next_wait_as(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    pinning: &crate::cron_pin::Pinning,
) -> Result<Duration> {
    next_wait_with(pool, now, pinning, true).await
}

/// [`next_wait_as`]; without `core_up`, a due job that needs the supervisor core is not claimed,
/// so it does not wake the scheduler. The core's start does.
async fn next_wait_with(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    pinning: &crate::cron_pin::Pinning,
    core_up: bool,
) -> Result<Duration> {
    // Nothing is claimed under a stop, so a due job must not wake the scheduler at once; resume
    // pokes it.
    if crate::supervisor::owner_commands::is_stopped(pool).await? {
        return Ok(STOPPED_RESCAN);
    }
    let scheduled_rows: Vec<(String, String, String)> = sqlx::query_as(&format!(
        "SELECT id, next_run_at, payload_json FROM scheduled_jobs
         WHERE enabled = 1 AND next_run_at IS NOT NULL AND {OWNED_JOB}"
    ))
    .bind(&pinning.machine)
    .fetch_all(pool)
    .await?;
    // A running row becomes reclaimable when its lease expires (dead owner, or an expired
    // lease of our own that we are no longer driving) and, at the latest, `STALE_LEASE` after
    // that (a live owner still renewing). The scheduler wakes for that instant so a database
    // whose only jobs are stuck behind orphan runs is repaired in minutes.
    // An expired lease this process already abandoned is reclaimable this instant: sleeping
    // on it would re-create the two-hour delay the settle path exists to remove. The same holds
    // for a claim whose job never started.
    let running_leases: Vec<(String, Option<i64>, String, i64, bool)> = sqlx::query_as(&format!(
        "SELECT id, owner_pid, lease_until,
                EXISTS(SELECT 1 FROM scheduled_jobs WHERE id = cron_runs.job_id AND {OWNED_JOB}),
                unstarted_occurrence IS NOT NULL
         FROM cron_runs WHERE status = 'running' AND lease_until IS NOT NULL"
    ))
    .bind(&pinning.machine)
    .fetch_all(pool)
    .await?;
    let self_pid = std::process::id();
    let mut recovery: Option<DateTime<Utc>> = None;
    for (run_id, owner_pid, lease_until, owned_job, unstarted) in &running_leases {
        let Some(lease) = parse_instant(lease_until) else {
            continue;
        };
        let owner = owner_pid.and_then(|pid| u32::try_from(pid).ok());
        let abandoned = owner == Some(self_pid) && !in_flight(run_id);
        if (*unstarted || abandoned) && lease <= now {
            return Ok(Duration::ZERO);
        }
        let mut candidate = if lease > now {
            lease
        } else {
            lease + STALE_LEASE
        };
        if *owned_job != 0 && owner.is_some_and(|pid| pid != self_pid) {
            candidate = candidate.min(now + OTHER_OWNER_RECHECK);
        }
        recovery = Some(recovery.map_or(candidate, |cur| cur.min(candidate)));
    }
    // Ignore unparseable `next_run_at` values (after warning once) rather than clamping them to
    // `now`, which would spin the scheduler loop at Duration::ZERO because `claim_due` skips them.
    let scheduled = scheduled_rows
        .iter()
        .filter_map(|(id, text, payload)| match parse_instant(text) {
            Some(at) => (at > now || core_up || !needs_core(id, payload)).then_some(at),
            None => {
                warn_unparseable_next_run_at_once(id, text);
                None
            }
        })
        .min();
    let Some(when) = [scheduled, recovery].into_iter().flatten().min() else {
        return Ok(Duration::from_secs(24 * 60 * 60));
    };
    let delta = when.signed_duration_since(now);
    if delta <= TimeDelta::zero() {
        return Ok(Duration::ZERO);
    }
    Ok(delta.to_std().unwrap_or(Duration::from_secs(24 * 60 * 60)))
}

fn should_deliver(output: &str) -> bool {
    let trimmed = output.trim();
    !trimmed.is_empty()
        && crate::cron::parse_wake_gate(trimmed)
        && !crate::cron::is_cron_silence_response(trimmed)
}

fn expected_output_miss(payload: &Value, output: &str) -> Option<String> {
    let pattern = payload
        .pointer("/expect/output_regex")
        .and_then(Value::as_str)?;
    let regex = regex::Regex::new(pattern).ok()?;
    (!regex.is_match(output)).then(|| format!("output did not match expected regex: {pattern}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveOutcome {
    /// Number of due job occurrences claimed and executed in this pass, including silent runs
    /// (`HEARTBEAT_OK` or `wakeAgent: false`) that produce no outbound delivery.
    pub claimed: usize,
    pub deliveries: Vec<DueDelivery>,
}

/// Claims every due job, runs its command, and returns the texts that should be posted.
/// Silence and `wakeAgent: false` stay in the run row and are not delivered.
pub async fn drive_due_now(pool: &SqlitePool) -> Result<Vec<DueDelivery>> {
    Ok(drive_due_now_outcome(pool).await?.deliveries)
}

/// Like [`drive_due_now`], also reporting how many jobs were claimed so callers can distinguish
/// a silent job execution from an unproductive empty pass.
pub async fn drive_due_now_outcome(pool: &SqlitePool) -> Result<DriveOutcome> {
    let model = crate::supervisor::restricted::JobModel;
    let skills = skills_root_from_env();
    drive_due_outcome_with(pool, Utc::now(), &model, skills.as_deref()).await
}

fn skills_root_from_env() -> Option<std::path::PathBuf> {
    if let Some(root) = crate::hub_env::var_os("HERMES_HOME") {
        return Some(std::path::PathBuf::from(root).join("skills"));
    }
    crate::hub_env::var_os("HOME").map(|home| {
        std::path::PathBuf::from(home)
            .join(".hermes")
            .join("skills")
    })
}

pub async fn next_wait_now(pool: &SqlitePool) -> Result<Duration> {
    next_wait(pool, Utc::now()).await
}

/// [`next_wait_now`] over the jobs `pinning` owns.
pub async fn next_wait_now_as(
    pool: &SqlitePool,
    pinning: &crate::cron_pin::Pinning,
) -> Result<Duration> {
    let core_up = crate::supervisor::core_agent::for_jobs().is_some();
    next_wait_with(pool, Utc::now(), pinning, core_up).await
}

pub async fn drive_due(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Vec<DueDelivery>> {
    drive_due_with(
        pool,
        now,
        &crate::cron_exec::StaticModel(String::new()),
        None,
    )
    .await
}

pub async fn drive_due_with(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    model: &dyn crate::lanes::kibitzer::ModelTurn,
    skills_root: Option<&std::path::Path>,
) -> Result<Vec<DueDelivery>> {
    Ok(drive_due_outcome_with(pool, now, model, skills_root)
        .await?
        .deliveries)
}

pub async fn drive_due_outcome_with(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    model: &dyn crate::lanes::kibitzer::ModelTurn,
    skills_root: Option<&std::path::Path>,
) -> Result<DriveOutcome> {
    if let Err(error) = confirm_due_outages(pool, now).await {
        tracing::warn!(%error, "due cron outages were not confirmed");
    }
    let claimed = claim_due(pool, now, std::process::id()).await?;
    let claimed_count = claimed.len();
    if claimed.is_empty() {
        return Ok(DriveOutcome {
            claimed: 0,
            deliveries: Vec::new(),
        });
    }
    // The batch runs its jobs one after another; meanwhile every still-running run of the
    // batch has its lease pushed forward, so a long batch never looks stale while alive.
    let run_ids: Vec<String> = claimed.iter().map(|job| job.run_id.clone()).collect();
    let _in_flight = InFlight::new(pool.clone(), &run_ids);
    let batch = run_claimed(pool, claimed, model, skills_root);
    tokio::pin!(batch);
    let mut renew = tokio::time::interval_at(
        tokio::time::Instant::now() + LEASE_RENEW_EVERY,
        LEASE_RENEW_EVERY,
    );
    renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            result = &mut batch => {
                return Ok(DriveOutcome {
                    claimed: claimed_count,
                    deliveries: result?,
                });
            }
            _ = renew.tick() => {
                if let Err(error) = renew_leases(pool, &run_ids, Utc::now()).await {
                    tracing::warn!(%error, "cron lease renewal failed");
                }
            }
        }
    }
}

/// Confirms due outages and claims every due job for immediate dispatch.
pub async fn claim_due_now(pool: &SqlitePool) -> Result<Vec<ClaimedJob>> {
    claim_due_now_as(pool, &crate::cron_pin::current()).await
}

/// [`claim_due_now`] for the jobs `pinning` owns. A job that needs the supervisor core stays due
/// until this machine's core is up.
pub async fn claim_due_now_as(
    pool: &SqlitePool,
    pinning: &crate::cron_pin::Pinning,
) -> Result<Vec<ClaimedJob>> {
    let now = Utc::now();
    if let Err(error) = confirm_due_outages(pool, now).await {
        tracing::warn!(%error, "due cron outages were not confirmed");
    }
    let core_up = crate::supervisor::core_agent::for_jobs().is_some();
    claim_due_with(pool, now, std::process::id(), pinning, core_up).await
}

/// Classifies long-running or agent-backed jobs so the scheduler can isolate them
/// from fast `no_agent` polling/alert jobs in separate concurrency tiers.
pub async fn is_long_running_job(pool: &SqlitePool, job_id: &str) -> bool {
    let payload_json: Option<String> =
        sqlx::query_scalar("SELECT payload_json FROM scheduled_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    let Some(payload_json) = payload_json else {
        return false;
    };
    let payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
    let timeout_secs = payload
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if timeout_secs > 600 {
        return true;
    }
    crate::cron_exec::needs_agent(job_id, &payload)
}

/// Executes a single previously claimed job, already started by [`start_claim`], with its own
/// in-flight tracker and lease renewal loop, then wakes the scheduler so the newly computed
/// `next_run_at` is armed.
pub async fn execute_claimed_now(
    pool: &SqlitePool,
    claimed: ClaimedJob,
) -> Result<Option<DueDelivery>> {
    let model = crate::supervisor::restricted::JobModel;
    let skills = skills_root_from_env();
    let run_ids = vec![claimed.run_id.clone()];
    let _in_flight = InFlight::new(pool.clone(), &run_ids);
    let work = run_one_claimed(pool, claimed, &model, skills.as_deref());
    tokio::pin!(work);
    let mut renew = tokio::time::interval_at(
        tokio::time::Instant::now() + LEASE_RENEW_EVERY,
        LEASE_RENEW_EVERY,
    );
    renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let result = loop {
        tokio::select! {
            res = &mut work => break res,
            _ = renew.tick() => {
                if let Err(error) = renew_leases(pool, &run_ids, Utc::now()).await {
                    tracing::warn!(%error, "cron lease renewal failed");
                }
            }
        }
    };
    scheduler_wake().notify_one();
    result
}

async fn run_claimed(
    pool: &SqlitePool,
    claimed: Vec<ClaimedJob>,
    model: &dyn crate::lanes::kibitzer::ModelTurn,
    skills_root: Option<&std::path::Path>,
) -> Result<Vec<DueDelivery>> {
    let mut deliveries = Vec::new();
    for job in claimed {
        if !start_claim(pool, &job.run_id).await? {
            if let Some(occurrence) = job.occurrence.as_deref().and_then(parse_instant) {
                rollback_unstarted_claim(pool, &job.id, &job.run_id, occurrence).await?;
            }
            continue;
        }
        if let Some(delivery) = run_one_claimed(pool, job, model, skills_root).await? {
            deliveries.push(delivery);
        }
    }
    Ok(deliveries)
}

async fn run_one_claimed(
    pool: &SqlitePool,
    claimed: ClaimedJob,
    model: &dyn crate::lanes::kibitzer::ModelTurn,
    skills_root: Option<&std::path::Path>,
) -> Result<Option<DueDelivery>> {
    let ClaimedJob {
        id: job_id,
        occurrence,
        run_id,
    } = claimed;
    let payload_json: Option<String> =
        sqlx::query_scalar("SELECT payload_json FROM scheduled_jobs WHERE id = ?")
            .bind(&job_id)
            .fetch_optional(pool)
            .await?;
    let Some(payload_json) = payload_json else {
        return Ok(None);
    };
    let payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
    let work = Box::pin(crate::cron_exec::with_run(
        &run_id,
        crate::cron_exec::run_payload(pool, &job_id, &payload, model, skills_root),
    ));
    let executed = until_stopped(pool, work).await;
    let (ok, output, error, deliver, monitor_hash) = match executed {
        Ok(executed) => (
            true,
            executed.output,
            None,
            executed.deliver,
            executed.monitor_hash,
        ),
        Err(error) => (false, String::new(), Some(error.to_string()), false, None),
    };
    if ok {
        if let Some(hash) = monitor_hash.as_deref() {
            crate::cron_exec::commit_monitor(pool, &job_id, hash).await?;
        }
    }
    let owned = finish_run(
        pool,
        &job_id,
        &run_id,
        ok,
        error.as_deref(),
        &output,
        occurrence.as_deref(),
    )
    .await?;
    if !owned {
        // Stale recovery already failed this run and rescheduled the job; its output
        // is not delivered and its health is not recorded twice.
        return Ok(None);
    }
    note_run_health(
        pool,
        &job_id,
        &run_id,
        if ok { "succeeded" } else { "failed" },
        &output,
        error.as_deref(),
        &payload,
    )
    .await?;
    let explicit = if ok {
        run_delivery(pool, &run_id).await?
    } else {
        None
    };
    if let Some(RunDelivery { error: Some(error) }) = &explicit {
        // Like a normal delivery that missed a target: reported, and not acknowledged.
        remember_delivery(pool, &job_id, Some(error)).await?;
        return Ok(None);
    }
    if ok && explicit.is_none() && deliver && should_deliver(&output) {
        let targets = targets_for_job(pool, &job_id, &payload).await?;
        if !targets.is_empty() {
            return Ok(Some(DueDelivery {
                job_id,
                text: output,
                targets,
                ack: ack_command(&payload),
            }));
        } else if let Some(ack) = ack_command(&payload) {
            let _ = run_ack(&ack).await;
        }
    } else if ok {
        if let Some(ack) = ack_command(&payload) {
            let _ = run_ack(&ack).await;
        }
    }
    Ok(None)
}

pub fn ack_command(payload: &Value) -> Option<String> {
    payload
        .get("ack_command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// `ferryx hub cron run-now` where the hub serves no run-now socket (non-unix targets): runs
/// `job` once in this process on the hub database at `database`, as the socket would, recording
/// `started_by` on its `cron_runs` row. A missing database is an error, never created here.
pub async fn run_now_in_process(
    database: &std::path::Path,
    job: &str,
    started_by: &str,
) -> Result<RunReceipt> {
    if !database.exists() {
        return Err(HubError::message(format!(
            "hub database not found at {}",
            database.display()
        )));
    }
    let pool = crate::storage::connect(database).await?;
    let receipt = run_native_job(&pool, job, false, false, started_by).await;
    pool.close().await;
    receipt
}

pub async fn run_ack(command: &str) -> Result<()> {
    run_shell(command).await.map(|_| ())
}

pub async fn note_run_health(
    pool: &SqlitePool,
    job_id: &str,
    run_id: &str,
    status: &str,
    output: &str,
    error: Option<&str>,
    payload: &Value,
) -> Result<()> {
    let problem = match status {
        "failed" if error == Some("lease expired before completion") => {
            Some(("stuck", "lease expired before completion".to_owned()))
        }
        "failed" => Some(("failed", error.unwrap_or("cron run failed").to_owned())),
        "succeeded" => {
            expected_output_miss(payload, output).map(|detail| ("empty_success", detail))
        }
        _ => None,
    };
    // No rerun or repair: it may have done part of its work, and the limit that ended it is the
    // owner's to lift. A held run never gets here ([`finish_run`]).
    if let Some(("failed", detail)) = &problem {
        if let Some(why) = detail.strip_prefix(crate::supervisor::restricted::JOB_CUT) {
            return crate::spend_guard::tell_job_cut_short(pool, job_id, run_id, why).await;
        }
    }
    // A job refused for lack of a proven limit cannot be remediated: the owner is told once,
    // and again only after a clean run or a changed reason. `payload` is the job before this run.
    if let Some(("failed", detail)) = &problem {
        if detail.starts_with(crate::supervisor::restricted::JOB_REFUSED) {
            if payload.get("last_error").and_then(Value::as_str) != Some(detail.as_str()) {
                announce_cron_failure(pool, job_id, detail, false).await;
            }
            return Ok(());
        }
    }
    let Some((kind, detail)) = problem else {
        // A clean run ends the job's known outage: the owner hears "recovered" once.
        // The outage key is the failure signature, which is not prose, so the text is built here.
        if crate::outages::observe(pool, job_id, "", false, Utc::now())
            .await?
            .is_some()
        {
            let recovered =
                crate::locale::text("다시 정상적으로 실행됐습니다.", "runs normally again.");
            announce_cron_failure(pool, job_id, &recovered, false).await;
        }
        return resolve_after_success(pool, job_id, &now_rfc3339(), Some(run_id)).await;
    };
    // A paused job, or a publish whose outcome is unknown, opens no problem: no remediation
    // lane, goal, brief or rerun could help, and a rerun could publish twice. The pause
    // notice ([`notify_pause`]) is what the owner hears.
    if status == "failed"
        && (uncertain_publish(job_id, payload, error, output)
            || job_paused(pool, job_id).await?.is_some())
    {
        return Ok(());
    }
    let signature = problem_signature(kind, &detail);
    record_problem(pool, job_id, run_id, kind, &signature, &detail).await?;
    if crate::cron_exec::EnvironmentFault::parse(&detail).is_some() {
        // A host/environment fault is one incident for every job it fails: its one owner item
        // (remediation or `escalate_incident`) tells the owner, not a per-job outage notice.
        return Ok(());
    }
    // The outage row, keyed by the failure signature, decides whether the owner hears about
    // this failure: once it held for two runs, never while it repeats or flaps, again only on a
    // new cause. It is confirmed on a later run than the one that opened the problem.
    // A job with no next run (a one-shot, or one past its retry limit) is never observed again,
    // so its failure is confirmed now.
    const NO_NEXT_RUN: &str = "SELECT next_run_at IS NULL FROM scheduled_jobs WHERE id = ?";
    let last = sqlx::query_scalar::<_, bool>(NO_NEXT_RUN)
        .bind(job_id)
        .fetch_optional(pool)
        .await?
        .unwrap_or(false);
    let notice =
        crate::outages::observe_final(pool, job_id, &signature, true, last, Utc::now()).await?;
    if notice.is_some() {
        announce_outage(pool, job_id, &detail).await;
    }
    Ok(())
}

/// Announces a confirmed cron outage with the failure's detail.
async fn announce_outage(pool: &SqlitePool, job_id: &str, detail: &str) {
    // omo-gateway triages every new problem (cron_remediate via the queued event), so
    // the announcement says remediation is under way when a remediator is running.
    let remediating = crate::cron_remediate::installed().is_some();
    let detail = crate::cron_remediate::strip_ansi(detail);
    let text = crate::locale::text(
        &format!("실행이 실패했습니다. 오류: {detail}\n같은 원인으로 반복되는 동안은 다시 알리지 않고, 복구되면 알려드립니다."),
        &format!("failed. Error: {detail}\nI will not repeat this while the same cause continues, and will tell you when it recovers."),
    );
    announce_cron_failure(pool, job_id, &text, remediating).await;
}

/// The scheduler tick's half of the outage hysteresis: a cron failure 10 minutes old is
/// announced although its job has not run again, and a recovery clean as long is reported. Only
/// enabled cron jobs are swept: another subject (the PR lane) is no cron job, and a paused or
/// deleted job runs no more, so neither is announced as a cron outage here.
pub async fn confirm_due_outages(pool: &SqlitePool, now: DateTime<Utc>) -> Result<()> {
    let jobs: Vec<String> = sqlx::query_scalar("SELECT id FROM scheduled_jobs WHERE enabled = 1")
        .fetch_all(pool)
        .await?;
    for (job_id, cause, notice) in crate::outages::confirm_due(pool, &jobs, now).await? {
        let detail: Option<String> = sqlx::query_scalar(
            "SELECT detail FROM cron_problems WHERE job_id = ? AND signature = ?
              ORDER BY COALESCE(updated_at, created_at) DESC LIMIT 1",
        )
        .bind(&job_id)
        .bind(&cause)
        .fetch_optional(pool)
        .await?
        .flatten();
        match notice.state {
            crate::outages::OutageState::Active => {
                announce_outage(pool, &job_id, detail.as_deref().unwrap_or(&cause)).await
            }
            crate::outages::OutageState::Recovered => {
                let recovered =
                    crate::locale::text("다시 정상적으로 실행됐습니다.", "runs normally again.");
                announce_cron_failure(pool, &job_id, &recovered, false).await;
            }
        }
    }
    Ok(())
}

/// Resolves the job's open incidents and fixes its open, remediating, and owner-waiting
/// problems recorded no later than `at`, the finish of a clean run.
async fn settle_failures_before(pool: &SqlitePool, job_id: &str, at: &str) -> Result<()> {
    sqlx::query(
        "UPDATE cron_incidents SET status = 'resolved', resolved_at = ?
          WHERE job_id = ? AND status = 'open' AND julianday(created_at) <= julianday(?)",
    )
    .bind(now_rfc3339())
    .bind(job_id)
    .bind(at)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE cron_problems SET status = 'fixed', updated_at = ?
          WHERE job_id = ? AND status IN ('open', 'remediating', 'needs_owner')
            AND julianday(COALESCE(updated_at, created_at)) <= julianday(?)",
    )
    .bind(now_rfc3339())
    .bind(job_id)
    .bind(at)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE inbox_decisions SET status = 'done' WHERE status = 'open' AND item_id IN (SELECT 'cron:' || CAST(id AS INTEGER) FROM cron_problems WHERE job_id = ? AND status = 'fixed')")
        .bind(job_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// A clean run of a job settles every failure it recorded before `at`: its open incidents are
/// resolved, its open, remediating, and owner-waiting problems are fixed, and its owner items
/// and remediation lanes close. Every path that records a succeeded run ends here. `run_id` is
/// that clean run, when known: who started it decides whether a cron goal counts it as a
/// natural recovery ([`crate::cron_remediate::reconcile_fixed`]).
pub async fn resolve_after_success(
    pool: &SqlitePool,
    job_id: &str,
    at: &str,
    run_id: Option<&str>,
) -> Result<()> {
    settle_failures_before(pool, job_id, at).await?;
    close_cron_owner_items(pool, job_id).await?;
    clear_pause_after_success(pool, job_id, at).await?;
    // A run is recorded with no generation context at hand (cron recovery, a rerun, the native
    // socket), so a recovered goal is cancelled through the running generation's runtime: its
    // typing fence refuses a claimed send and its wakes fire. Outside a daemon generation (the
    // CLI) that is the fallback runtime, and the claim re-check reads the cancel from the store.
    let runtime = crate::supervisor::SupervisorRuntime::current();
    crate::cron_remediate::reconcile_fixed(pool, &runtime, job_id, run_id).await?;
    // A clean run after an environment fault whose path is back closes the fault's one item and
    // reports its one recovery result.
    crate::cron_remediate::settle_environment_faults(pool, job_id).await?;
    Ok(())
}

/// Earlier builds left a job's incidents open after a later clean run (only problems were
/// fixed), and runs through the cron sockets settled nothing, so owner items kept returning to
/// the digest (2026-10-28: 85 open incidents, most for jobs that had succeeded since). For each
/// job with a clean run, settles the failures recorded before its latest one; when that run is
/// also the job's latest finished run, the owner item and lanes close too. Idempotent; returns
/// how many jobs it touched.
pub async fn reconcile_resolved_cron_failures(pool: &SqlitePool) -> Result<u64> {
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT s.job_id, s.at,
                NOT EXISTS (SELECT 1 FROM cron_runs later
                             WHERE later.job_id = s.job_id AND later.status != 'succeeded'
                               AND later.finished_at IS NOT NULL
                               AND julianday(later.finished_at) > julianday(s.at))
           FROM (SELECT job_id, MAX(finished_at) AS at FROM cron_runs
                  WHERE status = 'succeeded' AND finished_at IS NOT NULL GROUP BY job_id) s
          WHERE EXISTS (SELECT 1 FROM cron_incidents i WHERE i.job_id = s.job_id AND i.status = 'open'
                          AND julianday(i.created_at) <= julianday(s.at))
             OR EXISTS (SELECT 1 FROM cron_problems p WHERE p.job_id = s.job_id
                          AND p.status IN ('open', 'remediating', 'needs_owner')
                          AND julianday(COALESCE(p.updated_at, p.created_at)) <= julianday(s.at))",
    )
    .fetch_all(pool)
    .await?;
    let mut settled = 0;
    for (job_id, at, latest) in rows {
        if latest != 0 {
            resolve_after_success(pool, &job_id, &at, None).await?;
        } else {
            settle_failures_before(pool, &job_id, &at).await?;
        }
        settled += 1;
    }
    Ok(settled)
}

async fn announce_cron_failure(
    pool: &SqlitePool,
    job_id: &str,
    notice: &str,
    remediation_opened: bool,
) {
    let mut text = crate::locale::text(
        &format!("[크론 {job_id}] {notice}"),
        &format!("[cron {job_id}] {notice}"),
    );
    if remediation_opened {
        text.push('\n');
        text.push_str(&crate::locale::text(
            "원인 분석과 자동 복구를 시작했습니다.",
            "I started diagnosing the cause and repairing it automatically.",
        ));
    }
    if let Err(error) = crate::runtime_signals::record_log(pool, "error", &text).await {
        tracing::warn!(%error, %job_id, "cron failure was not written to the activity log");
    }
    // The remediator either verifies a repair or escalates a concrete owner action. Do not
    // send its input error first, nor a recovery for an outage the owner never had to handle.
    // A refusal has nothing to repair, so it always reaches him.
    let refused = notice.starts_with(crate::supervisor::restricted::JOB_REFUSED);
    if !refused && (remediation_opened || crate::cron_remediate::installed().is_some()) {
        return;
    }
    let mode = crate::sessions::watch::effective_notify_mode(pool)
        .await
        .unwrap_or(crate::sessions::watch::NotifyMode::Actionable);
    if !crate::sessions::watch::owner_post(mode, "failure") {
        return;
    }
    let (adapter, channel) = match imported_home(pool).await {
        Ok(Some(home)) => home,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, %job_id, "cron failure has no home channel to post to");
            return;
        }
    };
    let session = crate::chat::session::SessionKey::new(
        adapter.id(),
        None::<String>,
        channel,
        None::<String>,
        "owner",
    );
    let report = crate::report_gate::Report::new(
        uuid::Uuid::new_v4().to_string(),
        "cron",
        crate::outages::alert_topic(job_id),
        crate::report_gate::Salience::Action,
        text,
    )
    .with_state(&problem_signature("notice", notice));
    if let Err(error) =
        crate::owner_alert::notify_report(pool, &session.storage_key(), &report).await
    {
        tracing::warn!(%error, %job_id, "cron failure was logged but not posted");
    }
}

async fn record_problem(
    pool: &SqlitePool,
    job_id: &str,
    run_id: &str,
    kind: &str,
    signature: &str,
    detail: &str,
) -> Result<Option<i64>> {
    type ProblemRow = (i64, String, Option<String>, Option<String>, Option<String>);
    let existing: Option<ProblemRow> = sqlx::query_as(
        "SELECT CAST(id AS INTEGER), status, run_id, updated_at, lane_key FROM cron_problems WHERE job_id = ? AND kind = ? AND signature = ?",
    )
    .bind(job_id)
    .bind(kind)
    .bind(signature)
    .fetch_optional(pool)
    .await?;
    if let Some((id, status, last_run, updated, lane)) = existing {
        // omo reopens a fixed or ignored problem, or one stranded in remediating with no
        // live lane, when a different run fails the same way. Anything else is a duplicate.
        let stale = status == "remediating"
            && updated
                .as_deref()
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .is_some_and(|at| {
                    Utc::now() - at.with_timezone(&Utc)
                        > chrono::TimeDelta::seconds(crate::cron_remediate::STALE_REMEDIATING_SECS)
                });
        let live_lane = match &lane {
            Some(key) => sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM lanes WHERE key = ? AND status NOT IN ('verified_done','closed')",
            )
            .bind(key)
            .fetch_one(pool)
            .await? > 0,
            None => false,
        };
        let reopen = matches!(status.as_str(), "fixed" | "ignored") || (stale && !live_lane);
        if !reopen || last_run.as_deref() == Some(run_id) {
            return Ok(None);
        }
        let now = now_rfc3339();
        sqlx::query("UPDATE cron_problems SET status = 'open', run_id = ?, detail = ?, summary = ?, lane_key = NULL, created_at = ?, updated_at = ? WHERE CAST(id AS INTEGER) = ?")
            .bind(run_id)
            .bind(detail)
            .bind(detail)
            .bind(&now)
            .bind(&now)
            .bind(id)
            .execute(pool)
            .await?;
        enqueue_problem(pool, id, job_id, kind, run_id, detail).await?;
        return Ok(Some(id));
    }
    let id: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(CAST(id AS INTEGER)), 0) + 1 FROM cron_problems")
            .fetch_one(pool)
            .await?;
    let now = now_rfc3339();
    sqlx::query(
        "INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, run_id, updated_at) VALUES(?,?,?,?, 'open', ?,?,?,?,?)",
    )
    .bind(id.to_string())
    .bind(job_id)
    .bind(detail)
    .bind(&now)
    .bind(kind)
    .bind(signature)
    .bind(detail)
    .bind(run_id)
    .bind(&now)
    .execute(pool)
    .await?;
    enqueue_problem(pool, id, job_id, kind, run_id, detail).await?;
    Ok(Some(id))
}

async fn enqueue_problem(
    pool: &SqlitePool,
    id: i64,
    job_id: &str,
    kind: &str,
    run_id: &str,
    detail: &str,
) -> Result<()> {
    let lead = crate::lanes::lead::default_lead_or("meta");
    let body = serde_json::json!({"problem_id": id, "job_id": job_id, "kind": kind, "run_id": run_id, "detail": detail}).to_string();
    let event_id =
        crate::lanes::dispatch::enqueue(pool, job_id, &lead, "cron_problem", &body).await?;
    let cause = crate::schedule::problem_signature(kind, detail);
    sqlx::query(
        "UPDATE lane_events SET subject_id = ?, state_id = ?, wake_policy = 'wake' WHERE id = ?",
    )
    .bind(format!("cron_problem:{job_id}:{cause}"))
    .bind(id.to_string())
    .bind(event_id)
    .execute(pool)
    .await?;
    Ok(())
}

fn deliver_wants_home(payload: &Value) -> bool {
    let parts: Vec<&str> = match payload.get("deliver") {
        Some(Value::String(text)) => text
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect(),
        _ => return false,
    };
    parts.iter().any(|part| {
        matches!(*part, "origin" | "all")
            || ADAPTERS
                .iter()
                .any(|adapter| adapter.id() == *part && adapter.has_home_channel())
    })
}

/// Concrete `deliver` targets, then the stored delivery column, then the home channel copied at
/// import when the job asked for origin, all, or a messenger with home channels and named no
/// chat.
pub async fn targets_for_job(
    pool: &SqlitePool,
    job_id: &str,
    payload: &Value,
) -> Result<Vec<Delivery>> {
    let mut targets = delivery_targets(payload);
    if targets.is_empty() {
        if let Ok(delivery_json) =
            sqlx::query_scalar::<_, String>("SELECT delivery_json FROM scheduled_jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(pool)
                .await
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(&delivery_json) {
                targets = delivery_targets(&parsed);
            }
        }
    }
    if targets.is_empty() && deliver_wants_home(payload) {
        if let Some((adapter, home)) = imported_home(pool).await? {
            let chat = home.trim().trim_start_matches('#').to_owned();
            if !chat.is_empty() {
                targets.push(Delivery {
                    platform: adapter.id().into(),
                    chat_id: chat,
                    thread_id: None,
                });
            }
        }
    }
    Ok(targets)
}

/// Cron producers may supply a stable state (for example a recommendation id), independent
/// of a run timestamp or wording. Ordinary scheduled information is collected in the digest.
pub fn cron_report(job_id: &str, payload: &Value, text: &str) -> crate::report_gate::Report {
    use crate::report_gate::{Report, Salience};
    let salience = match payload.get("report_salience").and_then(Value::as_str) {
        Some("action") => Salience::Action,
        Some("decision") => Salience::Decision,
        Some("result") => Salience::Result,
        Some("internal") => Salience::Internal,
        Some("fyi") => Salience::Fyi,
        _ => Salience::Action,
    };
    let empty_benchmark =
        text.contains("채택 0") && text.contains("보류 0") && text.contains("새 PR 없음");
    let mut report = Report::new(
        uuid::Uuid::new_v4().to_string(),
        "cron",
        format!("cron:{job_id}"),
        salience,
        if empty_benchmark { "" } else { text },
    );
    if let Some(state) = payload.get("report_state").and_then(Value::as_str) {
        report = report.with_state(state);
    }
    report
}

async fn deliver_run_output(
    pool: &SqlitePool,
    job_id: &str,
    payload: &Value,
    text: &str,
) -> Option<String> {
    let targets = match targets_for_job(pool, job_id, payload).await {
        Ok(targets) => targets,
        Err(error) => return Some(error.to_string()),
    };
    if targets.is_empty() {
        return match ack_command(payload) {
            Some(ack) => run_ack(&ack).await.err().map(|error| error.to_string()),
            None => None,
        };
    }
    let mut report = cron_report(job_id, payload, text);
    if payload.get("report_salience").is_none()
        && !crate::report_gate::is_empty_body(&report.body)
        && !crate::report_gate::is_leak(&report.body)
    {
        report.salience = crate::report_gate::classify_salience(&report);
    }
    let mut errors = Vec::new();
    let mut delivered = Vec::new();
    for target in &targets {
        let mut report = report.clone();
        report.topic_key = format!(
            "{}:{}:{}:{}",
            report.topic_key,
            target.platform,
            target.chat_id,
            target.thread_id.as_deref().unwrap_or("")
        );
        if let Some(adapter) =
            adapter_for(&target.platform).filter(|adapter| adapter.delivers_through_outbox())
        {
            let session = crate::chat::session::SessionKey::new(
                adapter.id(),
                None::<String>,
                &target.chat_id,
                target.thread_id.clone(),
                "cron",
            );
            match crate::report_gate::queue(pool, &session.storage_key(), &report, false).await {
                Ok((_, Some(id))) => {
                    match crate::chat::reply::deliver_stored_posted(
                        pool,
                        id,
                        &session.storage_key(),
                        &report.body,
                    )
                    .await
                    {
                        Ok(Some(posted)) => {
                            delivered.push(target);
                            if let Err(error) =
                                crate::report_feedback::posted_from_outbox(pool, id, &posted).await
                            {
                                errors.push(error.to_string());
                            }
                        }
                        Ok(None) => errors.push(format!(
                            "{} delivery has no receipt yet; queued for retry",
                            adapter.label().1
                        )),
                        Err(error) => errors.push(error.to_string()),
                    }
                }
                Ok((_, None)) => {}
                Err(error) => errors.push(error.to_string()),
            }
        } else {
            match crate::report_gate::submit(pool, &report).await {
                Ok(crate::report_gate::Decision::Sent) => {
                    let missed = post_targets(std::slice::from_ref(target), text).await;
                    if missed.is_empty() {
                        delivered.push(target);
                    }
                    errors.extend(missed.into_iter().map(|miss| miss.error));
                }
                Ok(_) => {}
                Err(error) => errors.push(error.to_string()),
            }
        }
    }
    let error = (!errors.is_empty()).then(|| errors.join("; "));
    // A digest the report gate held back (not Sent) reached nobody: it is not acknowledged.
    let sent = error.is_none() && !delivered.is_empty();
    // omo's attach_to_session (default on): what the job posted joins that conversation.
    if payload
        .get("attach_to_session")
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        for target in delivered {
            if let Err(mirror) = crate::mirror::mirror_cron_delivery(
                pool,
                job_id,
                &target.platform,
                &target.chat_id,
                target.thread_id.as_deref(),
                text,
            )
            .await
            {
                tracing::warn!(job_id, error = %mirror, "cron delivery was not mirrored into its session");
            }
        }
    }
    if let Err(record) = record_delivery(pool, job_id, error.as_deref(), sent).await {
        return Some(record.to_string());
    }
    if error.is_none() {
        if let Some(ack) = ack_command(payload) {
            if let Err(ack_error) = run_ack(&ack).await {
                return Some(ack_error.to_string());
            }
        }
    }
    error
}

/// A target a posted text did not reach, or may not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissedTarget {
    pub target: Delivery,
    pub error: String,
    /// Nothing was posted there for certain, so posting again cannot duplicate it.
    pub unsent: bool,
}

impl MissedTarget {
    /// `None` when `posted` says the text reached `target`.
    pub fn of(target: &Delivery, posted: Result<bool>) -> Option<Self> {
        let (error, unsent) = match posted {
            Ok(true) => return None,
            Ok(false) => (
                format!("unconfigured delivery transport: {}", target.platform),
                true,
            ),
            Err(error) => (error.to_string(), error.certainly_unsent()),
        };
        Some(Self {
            target: target.clone(),
            error,
            unsent,
        })
    }
}

/// Posts `text` to every target and returns the ones it missed.
pub async fn post_targets(targets: &[Delivery], text: &str) -> Vec<MissedTarget> {
    let mut missed = Vec::new();
    for target in targets {
        let posted = match adapter_for(&target.platform) {
            Some(adapter) => {
                adapter
                    .deliver(&target.chat_id, target.thread_id.as_deref(), text)
                    .await
            }
            None => Ok(false),
        };
        missed.extend(MissedTarget::of(target, posted));
    }
    missed
}

pub async fn remember_delivery(pool: &SqlitePool, job_id: &str, error: Option<&str>) -> Result<()> {
    record_delivery(pool, job_id, error, error.is_none()).await
}

/// [`remember_delivery`]; `sent` says the output reached the owner, so a digest is
/// acknowledged only then.
async fn record_delivery(
    pool: &SqlitePool,
    job_id: &str,
    error: Option<&str>,
    sent: bool,
) -> Result<()> {
    if sent && job_id == crate::inbox::DIGEST_JOB_ID {
        crate::cron_remediate::acknowledge_digest(pool).await?;
        crate::inbox::acknowledge_digest_items(pool).await?;
    }
    let payload_json: Option<String> =
        sqlx::query_scalar("SELECT payload_json FROM scheduled_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(pool)
            .await?;
    let Some(payload_json) = payload_json else {
        return Ok(());
    };
    let mut payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
    if let Some(object) = payload.as_object_mut() {
        match error {
            Some(text) => {
                object.insert("last_delivery_error".into(), Value::String(text.to_owned()));
            }
            None => {
                object.insert("last_delivery_error".into(), Value::Null);
            }
        }
    }
    sqlx::query("UPDATE scheduled_jobs SET payload_json = ?, updated_at = ? WHERE id = ?")
        .bind(payload.to_string())
        .bind(now_rfc3339())
        .bind(job_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub fn report(jobs: &[(String, String, bool)]) -> String {
    let mut lines = vec!["# cron".to_owned()];
    for (id, expression, enabled) in jobs {
        lines.push(format!("- {id} {expression} enabled={enabled}"));
    }
    lines.join("\n")
}

fn normalize_cron_expression(expression: &str) -> String {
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

fn unix_day_of_week_to_crate(field: &str) -> String {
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

fn parse_interval(expression: &str) -> Result<Option<Duration>> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(unix, windows))]
    #[test]
    fn process_alive_sees_this_process_and_never_pid_zero() {
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(0));
    }

    /// The Child keeps its process handle open, so the exited pid cannot be reused while this
    /// test still asks about it. (On Unix a reaped pid may be reused at once, so no such test.)
    #[cfg(windows)]
    #[test]
    fn process_alive_reports_an_exited_windows_process_gone() {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!process_alive(pid));
    }

    #[tokio::test]
    async fn cron_output_is_deferred_with_content_and_empty_runs_are_suppressed() {
        let pool = crate::storage::memory().await.unwrap();
        let payload = serde_json::json!({"deliver":"slack:D1", "report_salience":"fyi"});
        let body = "새 게시글을 발행했습니다.";
        assert!(deliver_run_output(&pool, "publish", &payload, body)
            .await
            .is_none());
        let pending: String = sqlx::query_scalar("SELECT body FROM report_digest_pending")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(pending, body);
        let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(queued, 0);
        let report = cron_report(
            "benchmark",
            &payload,
            "판정 4건: 채택 0 · 보류 0 · 제외 4 새 PR 없음",
        );
        assert_eq!(
            crate::report_gate::decide(&report, None, None, false),
            crate::report_gate::Decision::Empty
        );
    }

    #[tokio::test]
    async fn a_refused_job_loads_and_reaches_the_owner_once() {
        struct Refused;
        #[async_trait::async_trait]
        impl crate::lanes::kibitzer::ModelTurn for Refused {
            async fn complete(&self, _: &str) -> Result<String> {
                Err(HubError::message(format!(
                    "{}no proven limit",
                    crate::supervisor::restricted::JOB_REFUSED
                )))
            }
        }
        let pool = crate::storage::memory().await.unwrap();
        // A stored job as earlier builds wrote it, legacy toolsets included.
        let payload = serde_json::json!({
            "prompt": "check status",
            "enabled_toolsets": ["terminal", "file"],
        });
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('refused', 'every 10m', ?, 1)",
        )
        .bind(payload.to_string())
        .execute(&pool)
        .await
        .unwrap();
        for _ in 0..2 {
            let now = Utc::now();
            sqlx::query("UPDATE scheduled_jobs SET next_run_at = ? WHERE id = 'refused'")
                .bind((now - TimeDelta::seconds(5)).to_rfc3339())
                .execute(&pool)
                .await
                .unwrap();
            let claimed = claim_due_as(
                &pool,
                now,
                std::process::id(),
                &crate::cron_pin::Pinning::default(),
            )
            .await
            .unwrap();
            run_one_claimed(&pool, claimed[0].clone(), &Refused, None)
                .await
                .unwrap();
        }
        let told: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM hub_log WHERE level = 'error' AND message LIKE '%job refused:%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(told, 1);
    }

    #[test]
    fn cron_recommendation_identity_does_not_depend_on_wording() {
        let payload = serde_json::json!({"report_state":"recommendation:58"});
        let first = cron_report("recommend", &payload, "새 글 추천입니다.");
        let second = cron_report("recommend", &payload, "이 글을 읽어 보세요.");
        assert_eq!(first.topic_key, second.topic_key);
        assert_eq!(first.state_hash, second.state_hash);
    }

    #[test]
    fn leases_retries_and_slack_threads_follow_the_gateway() {
        assert!(!should_reclaim(
            Some(4),
            false,
            TimeDelta::minutes(1),
            |_| true
        ));
        assert!(should_reclaim(Some(4), true, TimeDelta::minutes(1), |_| {
            false
        }));
        assert!(!should_reclaim(
            Some(4),
            true,
            TimeDelta::minutes(1),
            |_| true
        ));
        assert!(should_reclaim(None, true, TimeDelta::minutes(1), |_| true));
        assert!(should_reclaim(
            Some(4),
            true,
            TimeDelta::minutes(121),
            |_| true
        ));
        assert_eq!(failure_backoff(1), Duration::from_secs(10));
        assert_eq!(failure_backoff(2), Duration::from_secs(20));
        assert_eq!(failure_backoff(20), Duration::from_secs(3600));
        let targets = delivery_targets(
            &serde_json::json!({"deliver": "slack:C0WORK:1700.0001, discord:42, local"}),
        );
        assert_eq!(targets[0].platform, "slack");
        assert_eq!(targets[0].thread_id.as_deref(), Some("1700.0001"));
        assert_eq!(
            targets[1],
            Delivery {
                platform: "discord".into(),
                chat_id: "42".into(),
                thread_id: None
            }
        );
        let (_, delivery) = map_payload(r#"{"deliver":"slack:C1"}"#).unwrap();
        assert!(delivery.contains("C1"));
        assert_eq!(
            incident_kind("failed", Some("lease expired before completion"), false)
                .unwrap()
                .0,
            "stuck"
        );
        assert_eq!(
            incident_kind(
                "failed",
                Some("LOGIN_REQUIRED: google accountchooser"),
                false
            )
            .unwrap()
            .0,
            "auth_required"
        );
        assert_eq!(
            incident_kind("failed", Some("PASSKEY_REQUIRED"), false)
                .unwrap()
                .0,
            "auth_required"
        );
        assert!(remediation_due(3, false));
        assert!(!remediation_due(3, true));
        assert_eq!(parse_run_now(r#"{"id":"job-1"}"#).unwrap(), "job-1");
    }

    #[test]
    fn five_field_cron_and_intervals_schedule() {
        let saturday = DateTime::parse_from_rfc3339("2026-10-10T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = next_run("0 9 * * 1", saturday).unwrap();
        assert!(next > saturday);
        let interval = next_run("every 15m", saturday).unwrap();
        assert_eq!(interval, saturday + TimeDelta::minutes(15));
        let report = report(&[("daily".into(), "0 9 * * *".into(), true)]);
        assert!(report.contains("daily"));
    }

    #[tokio::test]
    async fn two_schedulers_on_one_database_claim_an_occurrence_once() {
        let dir = std::env::temp_dir().join(format!(
            "ferryx-claim-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.sqlite");
        let first = crate::storage::connect(&path).await.unwrap();
        let second = crate::storage::connect(&path).await.unwrap();
        for round in 0..20 {
            let due = (Utc::now() - TimeDelta::minutes(1)).to_rfc3339();
            sqlx::query("INSERT OR REPLACE INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('job','every 5m','{}',1,?, '[]')")
                .bind(&due)
                .execute(&first)
                .await
                .unwrap();
            let now = Utc::now();
            let pid = std::process::id();
            let (a, b) = tokio::join!(claim_due(&first, now, pid), claim_due(&second, now, pid));
            let total = a.unwrap().len() + b.unwrap().len();
            assert_eq!(
                total, 1,
                "round {round}: one scheduler claims the occurrence"
            );
        }
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cron_runs WHERE job_id = 'job'")
            .fetch_one(&first)
            .await
            .unwrap();
        assert_eq!(runs, 20);
        first.close().await;
        second.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn finishing_a_run_updates_only_that_run() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('job','every 5m','{}',1,NULL, '[]')")
            .execute(&pool)
            .await
            .unwrap();
        for (id, pid) in [("mine", 1_i64), ("theirs", 2)] {
            sqlx::query("INSERT INTO cron_runs(id, job_id, status, owner_pid, started_at) VALUES(?, 'job', 'running', ?, ?)")
                .bind(id)
                .bind(pid)
                .bind(Utc::now().to_rfc3339())
                .execute(&pool)
                .await
                .unwrap();
        }
        finish_run(&pool, "job", "mine", true, None, "done", None)
            .await
            .unwrap();
        let rows: Vec<(String, String, Option<String>)> =
            sqlx::query_as("SELECT id, status, output FROM cron_runs ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            rows[0],
            ("mine".into(), "succeeded".into(), Some("done".into()))
        );
        assert_eq!(rows[1].0, "theirs");
        assert_eq!(rows[1].1, "running");
    }

    #[tokio::test]
    async fn a_due_job_is_claimed_once_and_a_failure_opens_an_incident() {
        // This failure ("[크론 job] ... 오류: boom") once reached the owner's live Slack channel
        // through the hub env file. Any post it makes now lands on the mock Slack instead.
        #[cfg(feature = "hub-slack")]
        {
            let (base, calls) = crate::chat::slack_web::mock::serve("B1").await;
            crate::chat::slack::with_test_api(
                base,
                "xoxb-test".into(),
                a_due_job_failure_opens_an_incident(),
            )
            .await;
            let calls = calls.lock().unwrap().clone();
            eprintln!("mock slack captured after the boom failure: {calls:?}");
            assert!(
                calls.is_empty(),
                "no stored home channel, so nothing is posted: {calls:?}"
            );
        }
        #[cfg(not(feature = "hub-slack"))]
        a_due_job_failure_opens_an_incident().await;
    }

    async fn a_due_job_failure_opens_an_incident() {
        let pool = crate::storage::memory().await.unwrap();
        let due = (Utc::now() - TimeDelta::minutes(1)).to_rfc3339();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('job','every 10m','{\"deliver\":\"slack:C1\"}',1,?, '[]')")
            .bind(&due)
            .execute(&pool)
            .await
            .unwrap();
        let pid = std::process::id();
        let claimed = claim_due(&pool, Utc::now(), pid).await.unwrap();
        assert_eq!(
            claimed
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>(),
            vec!["job"]
        );
        let occurrence = claimed[0].occurrence.clone();
        assert_eq!(occurrence.as_deref(), Some(due.as_str()));
        assert!(claim_due(&pool, Utc::now(), pid).await.unwrap().is_empty());
        finish_run(
            &pool,
            "job",
            &claimed[0].run_id,
            false,
            Some("boom"),
            "",
            occurrence.as_deref(),
        )
        .await
        .unwrap();
        let incidents: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM cron_incidents WHERE job_id = 'job'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(incidents, 1);
        // As omo's needs_owner: the failure becomes an owner item the alert sweep posts.
        let alerts = crate::owner_alert::pending_alerts(&pool, Utc::now())
            .await
            .unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].item_id, cron_owner_item_id("job"));
        assert_eq!(
            crate::owner_alert::alert_line(&alerts[0]),
            "📬 [크론] job — job: 확인 필요 - failed: boom"
        );
        let failures: i64 =
            sqlx::query_scalar("SELECT consecutive_failures FROM scheduled_jobs WHERE id = 'job'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(failures, 1);
        let payload: String =
            sqlx::query_scalar("SELECT payload_json FROM scheduled_jobs WHERE id = 'job'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["last_status"], "failed");
        assert_eq!(payload["last_error"], "boom");
        assert!(payload["last_delivery_error"].is_null());
        assert_eq!(payload["last_occurrence"], due);
        assert_eq!(payload["repeat"]["completed"], 1);
        assert!(payload["retry_at"].as_str().is_some());
    }

    #[test]
    fn seoul_cron_wall_clock_is_midnight_utc_and_a_missing_zone_stays_utc() {
        let after = DateTime::parse_from_rfc3339("2026-10-22T00:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let seoul = next_run_tz("0 9 * * *", after, Some("Asia/Seoul")).unwrap();
        assert_eq!(
            seoul,
            DateTime::parse_from_rfc3339("2026-10-23T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        let utc = next_run_tz("0 9 * * *", after, None).unwrap();
        assert_eq!(
            utc,
            DateTime::parse_from_rfc3339("2026-10-22T09:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        let mut payload = serde_json::json!({"schedule": {"timezone": "Asia/Seoul"}});
        assert_eq!(payload_timezone(&payload), Some("Asia/Seoul"));
        payload = serde_json::json!({"timezone": "UTC"});
        assert_eq!(payload_timezone(&payload), Some("UTC"));
    }

    #[test]
    fn the_native_socket_speaks_the_gateway_line() {
        assert_eq!(
            parse_native_request("\"job-1\"\n").unwrap(),
            NativeRequest::Run {
                id: "job-1".into(),
                force: false,
                started_by: STARTED_BY_RUN_NOW.into(),
            }
        );
        assert_eq!(
            parse_native_request(r#"{"id":"job-1","force":true}"#).unwrap(),
            NativeRequest::Run {
                id: "job-1".into(),
                force: true,
                started_by: STARTED_BY_RUN_NOW.into(),
            }
        );
        assert_eq!(
            parse_native_request(r#"{"approve_problem":4,"owner_token":"tok"}"#).unwrap(),
            NativeRequest::Approve {
                problem_id: 4,
                owner_token: "tok".into()
            }
        );
        assert!(publishing(
            "omon-playstore-daily-publish",
            &serde_json::json!({})
        ));
        assert!(publishing(
            "other",
            &serde_json::json!({"external_effect": true})
        ));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_native_socket_whose_stop_sender_is_dropped_returns_instead_of_spinning() {
        // A dropped sender makes `changed()` ready on every poll. The 1022.5 daemon kept the
        // listener alive in that state and burned a full core (37 CPU minutes in 40).
        let pool = crate::storage::memory().await.unwrap();
        // Short by construction: a unix socket path is capped at 104 bytes on macOS.
        let dir = crate::test_dirs::ShortDir::new("cron-drop");
        let path = dir.join("run.sock");
        let (tx, rx) = tokio::sync::watch::channel(false);
        drop(tx);
        let server = tokio::spawn(serve_native_socket(
            path.clone(),
            pool,
            Box::leak(Box::default()),
            rx,
        ));
        let finished = tokio::time::timeout(std::time::Duration::from_secs(5), server).await;
        assert!(
            matches!(finished, Ok(Ok(Ok(())))),
            "serve_native_socket kept running after its stop sender was dropped"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_native_socket_stops_when_true_is_sent() {
        let pool = crate::storage::memory().await.unwrap();
        // Short by construction: a unix socket path is capped at 104 bytes on macOS.
        let dir = crate::test_dirs::ShortDir::new("cron-stop");
        let path = dir.join("run.sock");
        let (tx, rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(serve_native_socket(
            path.clone(),
            pool,
            Box::leak(Box::default()),
            rx,
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !path.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // Still serving while the sender is alive and false.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!server.is_finished());
        tx.send(true).unwrap();
        let finished = tokio::time::timeout(std::time::Duration::from_secs(5), server).await;
        let gone = !path.exists();
        assert!(matches!(finished, Ok(Ok(Ok(())))));
        assert!(gone, "a clean stop removes the socket file");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_native_client_runs_a_job_and_gets_a_receipt() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json) VALUES('job-1','every 1m','{\"command\":\"printf hi\"}')")
            .execute(&pool)
            .await
            .unwrap();
        // Short by construction: a unix socket path is capped at 104 bytes on macOS.
        let dir = crate::test_dirs::ShortDir::new("cron-run");
        let path = dir.join("run.sock");
        let (tx, rx) = tokio::sync::watch::channel(false);
        let server_pool = pool.clone();
        let server_path = path.clone();
        let server = tokio::spawn(async move {
            serve_native_socket(server_path, server_pool, Box::leak(Box::default()), rx)
                .await
                .unwrap();
        });
        let mut client = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Ok(stream) = tokio::net::UnixStream::connect(&path).await {
                    return stream;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        client.write_all(b"\"job-1\"\n").await.unwrap();
        let mut line = String::new();
        tokio::io::BufReader::new(client)
            .read_line(&mut line)
            .await
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(receipt["status"], "succeeded");
        assert_eq!(receipt["job_id"], "job-1");
        assert_eq!(receipt["output"], "hi");
        assert!(receipt["last_delivery_error"].is_null());
        let noisy = problem_signature(
            "failed",
            "cron script failed with Some(1): 2026-10-13T01:02:03Z pid 4242 req 9f8e7d6c5b4a connect refused",
        );
        let again = problem_signature(
            "failed",
            "cron script failed with exit code 1: 2026-10-14T11:12:13Z pid 17 req 00112233aabb connect refused",
        );
        assert_eq!(noisy, again);
        tx.send(true).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_due_job_delivers_and_the_third_failure_opens_a_lane() {
        let pool = crate::storage::memory().await.unwrap();
        let due = (Utc::now() - TimeDelta::minutes(1)).to_rfc3339();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('daily','every 10m',?,1,?, '[]')")
            .bind(r#"{"command":"printf hi","deliver":"slack:C1:1700.1"}"#)
            .bind(&due)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('quiet','every 10m',?,1,?, '[]')")
            .bind(r#"{"command":"printf '[SILENT]'","deliver":"slack:C1"}"#)
            .bind(&due)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json, consecutive_failures) VALUES('broken','every 10m',?,1,?, '[]', 2)")
            .bind(r#"{"command":"exit 1","deliver":"slack:C9"}"#)
            .bind(&due)
            .execute(&pool)
            .await
            .unwrap();
        let deliveries = drive_due(&pool, Utc::now()).await.unwrap();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].job_id, "daily");
        assert_eq!(deliveries[0].text, "hi");
        assert_eq!(deliveries[0].targets[0].chat_id, "C1");
        assert_eq!(
            deliveries[0].targets[0].thread_id.as_deref(),
            Some("1700.1")
        );
        let kind: String =
            sqlx::query_scalar("SELECT kind FROM cron_problems WHERE job_id = 'broken'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kind, "failed");
        // The remediator (cron_remediate) triages the queued problem; the scheduler opens
        // no lane on its own any more.
        let (state, lane): (String, Option<String>) =
            sqlx::query_as("SELECT status, lane_key FROM cron_problems WHERE job_id = 'broken'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((state.as_str(), lane), ("open", None));
        let event: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = 'cron_problem'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(event, 1);
        remember_delivery(
            &pool,
            "daily",
            Some("unconfigured delivery transport: slack"),
        )
        .await
        .unwrap();
        let stored: String =
            sqlx::query_scalar("SELECT payload_json FROM scheduled_jobs WHERE id = 'daily'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(stored.contains("unconfigured delivery transport: slack"));
        let wait = next_wait(&pool, Utc::now()).await.unwrap();
        assert!(wait > Duration::ZERO);
    }

    #[tokio::test]
    async fn a_disabled_job_does_not_run_unless_forced() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('job-1','every 1m','{\"command\":\"printf hi\"}',0)")
            .execute(&pool)
            .await
            .unwrap();
        let refused = run_native_job(&pool, "job-1", false, false, STARTED_BY_RUN_NOW)
            .await
            .unwrap();
        assert_eq!(refused.status, "failed");
        assert_eq!(
            refused.error.as_deref(),
            Some("cron job job-1 is disabled; pass force to run it")
        );
        assert!(refused.run_id.is_empty());
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cron_runs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(runs, 0);
        let forced = run_native_job(&pool, "job-1", false, true, STARTED_BY_RUN_NOW)
            .await
            .unwrap();
        assert_eq!(forced.status, "succeeded");
        assert_eq!(forced.output.as_deref(), Some("hi"));
    }

    /// The non-unix `ferryx hub cron run-now` path: the job runs in-process on the hub database
    /// and its run records the caller. (Unix uses the socket, tested above and in src-tauri.)
    #[cfg(not(unix))]
    #[tokio::test]
    async fn run_now_without_a_socket_runs_in_process_and_records_the_caller() {
        let dir = std::env::temp_dir().join(format!("fx-run-now-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("hub.sqlite");
        assert!(run_now_in_process(&database, "nightly", "verifier:g1")
            .await
            .is_err());
        let pool = crate::storage::connect(&database).await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('nightly','every 1h','{\"command\":\"echo ok\"}',1)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        let receipt = run_now_in_process(&database, "nightly", "verifier:g1")
            .await
            .unwrap();
        assert!(!receipt.run_id.is_empty(), "{receipt:?}");
        let pool = crate::storage::connect(&database).await.unwrap();
        let by: Option<String> =
            sqlx::query_scalar("SELECT started_by FROM cron_runs WHERE id = ?")
                .bind(&receipt.run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(by.as_deref(), Some("verifier:g1"));
    }

    #[tokio::test]
    async fn every_run_records_who_started_it() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at) VALUES('job-1','every 1m','{\"command\":\"printf hi\"}',1,'2000-01-01T00:00:00+00:00')")
            .execute(&pool)
            .await
            .unwrap();
        // `ferryx hub cron run-now job-1 --started-by verifier:g1` sends this line.
        let line = handle_native_line(&pool, r#"{"id":"job-1","startedBy":"verifier:g1"}"#).await;
        let receipt: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(receipt["status"], "succeeded", "{line}");
        let plain = handle_native_line(&pool, r#"{"id":"job-1"}"#).await;
        let plain: Value = serde_json::from_str(&plain).unwrap();
        let by = |run: &Value| {
            let pool = pool.clone();
            let run = run["run_id"].as_str().unwrap().to_owned();
            async move {
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT started_by FROM cron_runs WHERE id = ?",
                )
                .bind(run)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(by(&receipt).await.as_deref(), Some("verifier:g1"));
        assert_eq!(by(&plain).await.as_deref(), Some(STARTED_BY_RUN_NOW));
        let claimed = claim_due(&pool, Utc::now(), std::process::id())
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        let scheduled: Option<String> =
            sqlx::query_scalar("SELECT started_by FROM cron_runs WHERE id = ?")
                .bind(&claimed[0].run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(scheduled.as_deref(), Some(STARTED_BY_SCHEDULED));
        assert!(parse_native_request(r#"{"id":"job-1","startedBy":""}"#).is_err());
        assert!(parse_native_request(r#"{"id":"job-1","startedBy":7}"#).is_err());
    }

    #[tokio::test]
    async fn run_now_posts_an_originless_job_to_the_imported_home_channel() {
        assert!(
            crate::chat::slack::bot_token().is_none(),
            "refusing to post a run-now delivery while a Slack token is configured"
        );
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES('slack_home_channel', 'C0HOME')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('job-1','every 1m',?,1)")
            .bind(r#"{"command":"printf 확인해주세요","deliver":"origin","report_salience":"action"}"#)
            .execute(&pool)
            .await
            .unwrap();
        let receipt = run_native_job(&pool, "job-1", false, false, STARTED_BY_RUN_NOW)
            .await
            .unwrap();
        assert_eq!(receipt.status, "succeeded");
        assert_eq!(receipt.output.as_deref(), Some("확인해주세요"));
        assert_eq!(
            receipt.last_delivery_error.as_deref(),
            Some("Slack delivery has no receipt yet; queued for retry")
        );
        let stored: String =
            sqlx::query_scalar("SELECT payload_json FROM scheduled_jobs WHERE id = 'job-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(stored.contains("Slack delivery has no receipt yet; queued for retry"));
    }

    #[tokio::test]
    async fn a_due_originless_job_targets_the_imported_home_channel() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES('slack_home_channel', 'C0HOME')")
            .execute(&pool)
            .await
            .unwrap();
        let due = (Utc::now() - TimeDelta::minutes(1)).to_rfc3339();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('home','every 10m',?,1,?, '[]')")
            .bind(r#"{"command":"printf hi","deliver":"origin"}"#)
            .bind(&due)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('local','every 10m',?,1,?, '[]')")
            .bind(r#"{"command":"printf hi","deliver":"local"}"#)
            .bind(&due)
            .execute(&pool)
            .await
            .unwrap();
        let deliveries = drive_due(&pool, Utc::now()).await.unwrap();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].job_id, "home");
        assert_eq!(deliveries[0].targets[0].platform, "slack");
        assert_eq!(deliveries[0].targets[0].chat_id, "C0HOME");
    }

    #[tokio::test]
    async fn approving_a_problem_does_not_run_a_disabled_job() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('paused','every 1m','{\"command\":\"printf hi\"}',0), ('live','every 1m','{\"command\":\"printf hi\"}',1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, owner_token, status) VALUES('7','paused','boom','2020-01-01T00:00:00Z','tok','open'), ('8','live','boom','2020-01-01T00:00:00Z','tok','open')")
            .execute(&pool)
            .await
            .unwrap();
        let refused = approve_problem(&pool, 7, "tok").await.unwrap();
        assert_eq!(refused.status, "failed");
        assert_eq!(
            refused.error.as_deref(),
            Some("cron job paused is disabled; pass force to run it")
        );
        let runs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM cron_runs WHERE job_id = 'paused'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(runs, 0);
        let allowed = approve_problem(&pool, 8, "tok").await.unwrap();
        assert_eq!(allowed.status, "succeeded");
        assert_eq!(allowed.output.as_deref(), Some("hi"));
    }

    #[tokio::test]
    async fn a_new_cron_failure_is_logged_and_posted_only_to_a_stored_home_channel() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, consecutive_failures) VALUES('broken','every 1m','{}',1,3)")
            .execute(&pool)
            .await
            .unwrap();
        // A failure is announced once it held for two runs.
        for run in ["run-1", "run-2"] {
            note_run_health(
                &pool,
                "broken",
                run,
                "failed",
                "",
                Some("disk full"),
                &serde_json::json!({}),
            )
            .await
            .unwrap();
        }
        let logged: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM hub_log WHERE message LIKE '[크론 broken]%'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(logged, 1);
        let message: String = sqlx::query_scalar("SELECT message FROM hub_log")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            message.starts_with("[크론 broken] 실행이 실패했습니다. 오류: disk full"),
            "{message}"
        );
        let outbox: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(outbox, 0);
        note_run_health(
            &pool,
            "broken",
            "run-2",
            "failed",
            "",
            Some("disk full"),
            &serde_json::json!({}),
        )
        .await
        .unwrap();
        let logged: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM hub_log WHERE message LIKE '[크론 broken]%'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(logged, 1, "a duplicate problem is not announced again");
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES('slack_home_channel', 'CHOME')")
            .execute(&pool)
            .await
            .unwrap();
        for run in ["run-3", "run-4"] {
            note_run_health(
                &pool,
                "broken",
                run,
                "failed",
                "",
                Some("socket refused"),
                &serde_json::json!({}),
            )
            .await
            .unwrap();
        }
        let queued: Vec<(String, String)> =
            sqlx::query_as("SELECT session_key, text FROM chat_outbox")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(queued.len(), 1, "{queued:?}");
        assert!(queued[0].1.contains("오류: socket refused"), "{queued:?}");
        let session = crate::chat::session::SessionKey::from_storage_key(&queued[0].0).unwrap();
        assert_eq!(session.channel_id, "CHOME");
    }

    /// A one-shot job is never observed again, so its failure is announced at once; a daily job
    /// that failed once is announced by the scheduler tick 10 minutes later, not a day late.
    #[tokio::test]
    async fn a_one_shot_failure_is_announced_at_once_and_a_daily_one_after_ten_minutes() {
        let pool = crate::storage::memory().await.unwrap();
        let tomorrow = (Utc::now() + chrono::Duration::days(1)).to_rfc3339();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at) VALUES('once-job','once:2026-12-08T00:00:00Z','{}',1,NULL), ('daily','0 9 * * *','{}',1,?)")
            .bind(&tomorrow)
            .execute(&pool)
            .await
            .unwrap();
        let logged = |pool: SqlitePool| async move {
            sqlx::query_scalar::<_, String>("SELECT message FROM hub_log ORDER BY rowid")
                .fetch_all(&pool)
                .await
                .unwrap()
        };
        for job in ["once-job", "daily"] {
            note_run_health(
                &pool,
                job,
                "run-1",
                "failed",
                "",
                Some("disk full"),
                &serde_json::json!({}),
            )
            .await
            .unwrap();
        }
        // A PR-lane outage, a paused job and a deleted job each fail once: the sweep is for
        // enabled cron jobs only, so none of them is announced as a cron outage.
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at) VALUES('paused','0 9 * * *','{}',0,?)")
            .bind(&tomorrow)
            .execute(&pool)
            .await
            .unwrap();
        for subject in ["GitHub pull requests", "paused", "gone"] {
            crate::outages::observe(&pool, subject, "boom", true, Utc::now())
                .await
                .unwrap();
        }
        let lines = logged(pool.clone()).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with("[크론 once-job] 실행이 실패했습니다"),
            "{lines:?}"
        );
        confirm_due_outages(&pool, Utc::now() + chrono::Duration::minutes(5))
            .await
            .unwrap();
        assert_eq!(logged(pool.clone()).await.len(), 1, "not yet 10 minutes");
        confirm_due_outages(&pool, Utc::now() + chrono::Duration::minutes(11))
            .await
            .unwrap();
        let lines = logged(pool.clone()).await;
        eprintln!("hub_log after the 10-minute sweep: {lines:?}");
        for line in &lines {
            for word in ["GitHub", "paused", "gone"] {
                assert!(
                    !line.contains(word),
                    "only enabled cron jobs are swept: {lines:?}"
                );
            }
        }
        const UNREPORTED: &str = "SELECT subject FROM outages WHERE reported_at IS NULL ORDER BY 1";
        let unreported: Vec<String> = sqlx::query_scalar(UNREPORTED)
            .fetch_all(&pool)
            .await
            .expect("unreported outages");
        assert_eq!(unreported, vec!["GitHub pull requests", "gone", "paused"]);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[1].starts_with("[크론 daily] 실행이 실패했습니다. 오류: disk full"),
            "{lines:?}"
        );
    }

    /// A failing job is one outage: one notice once it failed two runs in a row, nothing while
    /// the same cause repeats on new runs, one notice when two clean runs recover it, and nothing
    /// after that. A relapse past the flap window is a new outage, confirmed the same way.
    #[tokio::test]
    async fn a_repeating_cron_failure_is_reported_once_and_its_recovery_once() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, consecutive_failures) VALUES('collect','every 1m','{}',1,3)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES('slack_home_channel', 'CHOME')")
            .execute(&pool)
            .await
            .unwrap();
        let fail = |run: &'static str| {
            let pool = pool.clone();
            async move {
                note_run_health(
                    &pool,
                    "collect",
                    run,
                    "failed",
                    "",
                    Some("LOGIN_FAILED Error: CDP command timeout: Page.navigate"),
                    &serde_json::json!({}),
                )
                .await
                .unwrap();
            }
        };
        let posted = |pool: SqlitePool| async move {
            sqlx::query_scalar::<_, String>("SELECT text FROM chat_outbox ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap()
        };
        fail("run-1").await;
        // The problem row is fixed by a later clean run in production; here the same cause
        // keeps failing on new runs: the second run confirms the outage, the third posts nothing.
        sqlx::query("UPDATE cron_problems SET status = 'fixed'")
            .execute(&pool)
            .await
            .unwrap();
        fail("run-2").await;
        fail("run-3").await;
        assert_eq!(
            posted(pool.clone()).await.len(),
            1,
            "{:?}",
            posted(pool.clone()).await
        );
        let succeed = |run: &'static str| {
            let pool = pool.clone();
            async move {
                note_run_health(
                    &pool,
                    "collect",
                    run,
                    "succeeded",
                    "ok",
                    None,
                    &serde_json::json!({}),
                )
                .await
                .unwrap();
            }
        };
        succeed("run-4").await;
        succeed("run-5").await;
        let texts = posted(pool.clone()).await;
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(
            texts[1].contains("다시 정상적으로 실행됐습니다"),
            "{texts:?}"
        );
        // The flap window has passed since the recovery was reported.
        sqlx::query(
            "UPDATE outages SET reported_at = '2000-01-01T00:00:00Z' WHERE subject = 'collect'",
        )
        .execute(&pool)
        .await
        .unwrap();
        fail("run-6").await;
        fail("run-7").await;
        assert_eq!(
            posted(pool.clone()).await.len(),
            3,
            "a recovered job that fails again is new"
        );
    }

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    async fn insert_job(
        pool: &SqlitePool,
        id: &str,
        enabled: i64,
        next_run_at: Option<DateTime<Utc>>,
    ) {
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES(?, 'every 10m', '{\"command\":\"printf hi\"}', ?, ?, '[]')")
            .bind(id)
            .bind(enabled)
            .bind(next_run_at.map(|t| t.to_rfc3339()))
            .execute(pool)
            .await
            .unwrap();
    }

    async fn insert_running(
        pool: &SqlitePool,
        run_id: &str,
        job_id: &str,
        owner_pid: i64,
        lease_until: DateTime<Utc>,
    ) {
        sqlx::query("INSERT INTO cron_runs(id, job_id, status, owner_pid, lease_until, started_at) VALUES(?, ?, 'running', ?, ?, ?)")
            .bind(run_id)
            .bind(job_id)
            .bind(owner_pid)
            .bind(lease_until.to_rfc3339())
            .bind((lease_until - LEASE).to_rfc3339())
            .execute(pool)
            .await
            .unwrap();
    }

    async fn run_row(pool: &SqlitePool, run_id: &str) -> (String, Option<String>, Option<String>) {
        sqlx::query_as("SELECT status, finished_at, error FROM cron_runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn job_row(pool: &SqlitePool, id: &str) -> (i64, Option<String>) {
        sqlx::query_as("SELECT enabled, next_run_at FROM scheduled_jobs WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_orphan_run_of_a_dead_owner_is_recovered_without_replaying_the_occurrence() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        insert_job(&pool, "omocat", 1, None).await;
        insert_running(
            &pool,
            "orphan",
            "omocat",
            69535,
            now - TimeDelta::minutes(5),
        )
        .await;
        let recovered = recover_stale_runs(&pool, now, |_| false).await.unwrap();
        assert_eq!(recovered, 1);
        let (status, finished, error) = run_row(&pool, "orphan").await;
        assert_eq!(status, "failed");
        assert_eq!(finished.as_deref(), Some(now.to_rfc3339().as_str()));
        assert_eq!(error.as_deref(), Some("lease expired before completion"));
        let (enabled, next) = job_row(&pool, "omocat").await;
        assert_eq!(enabled, 1);
        let next = at(&next.expect("the job is rescheduled"));
        assert!(next > now, "the next run is in the future: {next}");
        // The missed occurrence is not replayed: nothing is due at `now`.
        assert!(claim_due(&pool, now, 1).await.unwrap().is_empty());
        let runs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM cron_runs WHERE job_id = 'omocat'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(runs, 1);
    }

    /// A model turn that parks forever, so the batch can be aborted while the run is genuinely
    /// in flight. `entered` is armed once the turn is reached; nothing releases it.
    struct ParkedTurn {
        entered: std::sync::Arc<tokio::sync::Semaphore>,
        release: std::sync::Arc<tokio::sync::Semaphore>,
    }

    #[async_trait::async_trait]
    impl crate::lanes::kibitzer::ModelTurn for ParkedTurn {
        async fn complete(&self, _prompt: &str) -> Result<String> {
            self.entered.add_permits(1);
            let _ = self.release.acquire().await;
            Ok(String::new())
        }
    }

    #[tokio::test]
    async fn an_aborted_batch_settles_its_own_rows_without_advancing_time() {
        let _gate = SETTLE_GATE.lock().await;
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('agent','every 10m','{\"prompt\":\"what shipped\"}',1,?,'[]')")
            .bind((now - TimeDelta::minutes(1)).to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        let model = ParkedTurn {
            entered: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
            release: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
        };
        let entered = model.entered.clone();
        let driving = tokio::spawn({
            let pool = pool.clone();
            async move { drive_due_with(&pool, now, &model, None).await }
        });
        // Armed by the turn itself: the batch is mid-run, not merely spawned.
        entered.acquire().await.unwrap().forget();
        let run_id: String =
            sqlx::query_scalar("SELECT id FROM cron_runs WHERE status = 'running'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(in_flight(&run_id), "a live batch must hold its runs");
        // The abort paths (handover retire, setup restart, panic) drop the batch future.
        driving.abort();
        let _ = driving.await;
        assert_eq!(
            settle_spawned().await,
            1,
            "the drop settles the batch itself"
        );
        assert!(!in_flight(&run_id));
        let (status, _, error) = run_row(&pool, &run_id).await;
        assert_eq!(status, "failed");
        assert_eq!(error.as_deref(), Some(INTERRUPTED_ERROR));
        let (_, next) = job_row(&pool, "agent").await;
        assert!(
            at(&next.expect("the job is rescheduled")) > now,
            "an interrupted occurrence is not replayed"
        );
    }

    #[tokio::test]
    async fn an_expired_run_of_this_process_that_is_not_in_flight_is_reclaimed_at_once() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        insert_job(&pool, "handed-over", 1, None).await;
        // One minute past the lease: the old rule held this for STALE_LEASE (another 119
        // minutes) because the daemon that abandoned it is still a live pid.
        insert_running(
            &pool,
            "abandoned",
            "handed-over",
            std::process::id() as i64,
            now - TimeDelta::minutes(1),
        )
        .await;
        assert_eq!(recover_stale_runs(&pool, now, |_| true).await.unwrap(), 1);
        let (status, _, error) = run_row(&pool, "abandoned").await;
        assert_eq!(status, "failed");
        assert_eq!(error.as_deref(), Some(LEASE_EXPIRED_ERROR));
        let (_, next) = job_row(&pool, "handed-over").await;
        assert!(at(&next.expect("the job is rescheduled")) > now);
    }

    #[tokio::test]
    async fn a_run_of_this_process_still_in_flight_keeps_its_lease() {
        let _gate = SETTLE_GATE.lock().await;
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        insert_job(&pool, "busy", 1, None).await;
        insert_running(
            &pool,
            "driving",
            "busy",
            std::process::id() as i64,
            now - TimeDelta::minutes(1),
        )
        .await;
        let guard = InFlight::new(pool.clone(), &["driving".to_owned()]);
        assert_eq!(recover_stale_runs(&pool, now, |_| true).await.unwrap(), 0);
        assert_eq!(run_row(&pool, "driving").await.0, "running");
        // The batch finishes normally: `finish_run` settles the row and clears the claim.
        assert!(finish_run(&pool, "busy", "driving", true, None, "ok", None)
            .await
            .unwrap());
        assert!(!in_flight("driving"));
        drop(guard);
        assert_eq!(
            settle_spawned().await,
            0,
            "a settled run must not be re-reported as abandoned"
        );
        assert_eq!(run_row(&pool, "driving").await.0, "succeeded");
    }

    #[tokio::test]
    async fn a_batch_dropped_mid_run_settles_its_own_rows() {
        let _gate = SETTLE_GATE.lock().await;
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        insert_job(&pool, "digest", 1, None).await;
        insert_running(
            &pool,
            "interrupted",
            "digest",
            std::process::id() as i64,
            now + LEASE,
        )
        .await;
        {
            let _guard = InFlight::new(pool.clone(), &["interrupted".to_owned()]);
            assert!(in_flight("interrupted"));
        }
        assert_eq!(
            settle_spawned().await,
            1,
            "the drop settles the batch itself"
        );
        let (status, finished, error) = run_row(&pool, "interrupted").await;
        assert_eq!(status, "failed");
        assert!(
            finished.is_some(),
            "the interruption is settled, not left running"
        );
        assert_eq!(error.as_deref(), Some(INTERRUPTED_ERROR));
        // The missed occurrence is not replayed: the job is scheduled for its next future run.
        let (_, next) = job_row(&pool, "digest").await;
        assert!(at(&next.expect("the job is rescheduled")) > now);
    }

    #[tokio::test]
    async fn an_interrupted_run_of_a_retry_job_runs_again_at_once() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('digest', '0 9 * * *', '{\"command\":\"printf hi\",\"retry_interrupted\":true}', 1, NULL, '[]')")
            .execute(&pool)
            .await
            .unwrap();
        insert_running(&pool, "cut", "digest", 69535, now - TimeDelta::minutes(5)).await;
        assert_eq!(recover_stale_runs(&pool, now, |_| false).await.unwrap(), 1);
        let (_, next) = job_row(&pool, "digest").await;
        assert_eq!(at(&next.expect("the job is rescheduled")), now);
        let due = claim_due(&pool, now, 1).await.unwrap();
        assert_eq!(due.len(), 1, "the interrupted occurrence is due again now");
    }

    #[tokio::test]
    async fn a_fresh_lease_of_a_live_owner_is_not_reclaimed() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        insert_job(&pool, "busy", 1, None).await;
        insert_running(&pool, "fresh", "busy", 4242, now + TimeDelta::minutes(20)).await;
        insert_job(&pool, "slow", 1, None).await;
        insert_running(
            &pool,
            "expired-live",
            "slow",
            4243,
            now - TimeDelta::minutes(5),
        )
        .await;
        let recovered = recover_stale_runs(&pool, now, |_| true).await.unwrap();
        assert_eq!(recovered, 0);
        assert_eq!(run_row(&pool, "fresh").await.0, "running");
        assert_eq!(run_row(&pool, "expired-live").await.0, "running");
        assert_eq!(job_row(&pool, "busy").await, (1, None));
        // Past the stale-lease safety net even a live owner is reclaimed.
        let later = now + STALE_LEASE;
        assert_eq!(recover_stale_runs(&pool, later, |_| true).await.unwrap(), 1);
        assert_eq!(run_row(&pool, "expired-live").await.0, "failed");
        assert_eq!(run_row(&pool, "fresh").await.0, "running");
    }

    #[tokio::test]
    async fn recovery_keeps_a_disabled_job_disabled_and_a_newer_next_run() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        let newer = now + TimeDelta::hours(5);
        insert_job(&pool, "paused", 0, None).await;
        insert_running(&pool, "r-paused", "paused", 1, now - TimeDelta::minutes(1)).await;
        insert_job(&pool, "moved", 1, Some(newer)).await;
        insert_running(&pool, "r-moved", "moved", 1, now - TimeDelta::minutes(1)).await;
        assert_eq!(recover_stale_runs(&pool, now, |_| false).await.unwrap(), 2);
        assert_eq!(job_row(&pool, "paused").await, (0, None));
        assert_eq!(job_row(&pool, "moved").await, (1, Some(newer.to_rfc3339())));
        assert_eq!(run_row(&pool, "r-paused").await.0, "failed");
        assert_eq!(run_row(&pool, "r-moved").await.0, "failed");
    }

    #[tokio::test]
    async fn recovery_is_idempotent() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        insert_job(&pool, "job", 1, None).await;
        insert_running(&pool, "orphan", "job", 55197, now - TimeDelta::minutes(1)).await;
        assert_eq!(recover_stale_runs(&pool, now, |_| false).await.unwrap(), 1);
        let first = job_row(&pool, "job").await;
        let later = now + TimeDelta::minutes(1);
        assert_eq!(
            recover_stale_runs(&pool, later, |_| false).await.unwrap(),
            0
        );
        assert_eq!(job_row(&pool, "job").await, first);
        let (_, finished, _) = run_row(&pool, "orphan").await;
        assert_eq!(finished.as_deref(), Some(now.to_rfc3339().as_str()));
    }

    #[tokio::test]
    async fn a_late_finish_after_recovery_changes_nothing() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        insert_job(&pool, "job", 1, None).await;
        insert_running(&pool, "orphan", "job", 60118, now - TimeDelta::minutes(1)).await;
        assert_eq!(recover_stale_runs(&pool, now, |_| false).await.unwrap(), 1);
        // The owner disables the job after recovery; the late finish must not re-enable it.
        sqlx::query("UPDATE scheduled_jobs SET enabled = 0 WHERE id = 'job'")
            .execute(&pool)
            .await
            .unwrap();
        let job_before: (i64, Option<String>, i64, String) = sqlx::query_as(
            "SELECT enabled, next_run_at, consecutive_failures, payload_json FROM scheduled_jobs WHERE id = 'job'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let run_before = run_row(&pool, "orphan").await;
        let accepted = finish_run(&pool, "job", "orphan", true, None, "late", None)
            .await
            .unwrap();
        assert!(!accepted);
        let job_after: (i64, Option<String>, i64, String) = sqlx::query_as(
            "SELECT enabled, next_run_at, consecutive_failures, payload_json FROM scheduled_jobs WHERE id = 'job'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(job_after, job_before);
        assert_eq!(run_row(&pool, "orphan").await, run_before);
        let incidents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cron_incidents")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(incidents, 0);
    }

    #[tokio::test]
    async fn a_job_disabled_while_running_stays_disabled_after_finish() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        insert_job(&pool, "job", 0, None).await;
        insert_running(&pool, "run", "job", 1, now + LEASE).await;
        let accepted = finish_run(&pool, "job", "run", true, None, "done", None)
            .await
            .unwrap();
        assert!(accepted);
        assert_eq!(run_row(&pool, "run").await.0, "succeeded");
        assert_eq!(job_row(&pool, "job").await, (0, None));
    }

    #[tokio::test]
    async fn next_wait_wakes_for_a_stale_run_when_no_job_is_scheduled() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        insert_job(&pool, "job", 1, None).await;
        insert_running(&pool, "orphan", "job", 55197, now - TimeDelta::minutes(10)).await;
        let wait = next_wait(&pool, now).await.unwrap();
        assert!(wait < Duration::from_secs(3 * 60 * 60), "{wait:?}");
        assert!(
            wait > Duration::ZERO,
            "a live-owner row must not spin the loop"
        );
        // Another process may end its run, or give it back, long before the lease runs out.
        let pool = crate::storage::memory().await.unwrap();
        insert_job(&pool, "other", 1, None).await;
        insert_running(&pool, "fresh", "other", 1, now + TimeDelta::minutes(7)).await;
        let wait = next_wait(&pool, now).await.unwrap();
        assert_eq!(wait, Duration::from_secs(60));
        // A run of this process only wakes for its lease.
        let own = i64::from(std::process::id());
        sqlx::query("UPDATE cron_runs SET owner_pid = ?")
            .bind(own)
            .execute(&pool)
            .await
            .unwrap();
        let wait = next_wait(&pool, now).await.unwrap();
        assert_eq!(wait, Duration::from_secs(7 * 60));
    }

    #[tokio::test]
    async fn a_run_of_a_dead_process_is_recovered_before_its_lease_runs_out() {
        use crate::cron_pin::Pinning;

        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        for id in ["crashed", "alive", "mine", "elsewhere"] {
            insert_job(&pool, id, 1, None).await;
        }
        sqlx::query("UPDATE scheduled_jobs SET machine_id = iif(id = 'elsewhere', 'b', 'a')")
            .execute(&pool)
            .await
            .unwrap();
        let own = i64::from(std::process::id());
        for (id, pid) in [
            ("crashed", 69535),
            ("alive", 1),
            ("mine", own),
            ("elsewhere", 69535),
        ] {
            insert_running(&pool, id, id, pid, now + TimeDelta::minutes(20)).await;
        }
        let here = Pinning::of(Some("a"));
        let recover = || recover_dead_owner_runs(&pool, now, &here, |pid| pid == 1);
        assert_eq!(recover().await.unwrap(), 1);
        let (status, _, error) = run_row(&pool, "crashed").await;
        assert_eq!(status, "failed");
        assert_eq!(error.as_deref(), Some(INTERRUPTED_ERROR));
        let (_, next) = job_row(&pool, "crashed").await;
        assert!(at(&next.expect("the job is rescheduled")) > now);
        for id in ["alive", "mine", "elsewhere"] {
            assert_eq!(run_row(&pool, id).await.0, "running", "{id}");
            assert_eq!(job_row(&pool, id).await, (1, None), "{id}");
        }
        assert_eq!(recover().await.unwrap(), 0);
    }

    /// Two machines each run a job under the same pid; a stop here counts only the one here.
    #[tokio::test]
    async fn a_run_of_another_machine_with_the_same_pid_is_not_counted_here() {
        use crate::cron_pin::Pinning;

        let pool = crate::storage::memory().await.unwrap();
        let until = Utc::now() + TimeDelta::minutes(20);
        for (id, machine) in [("here", "a"), ("elsewhere", "b")] {
            insert_job(&pool, id, 1, None).await;
            sqlx::query("UPDATE scheduled_jobs SET machine_id = ? WHERE id = ?")
                .bind(machine)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            insert_running(&pool, id, id, i64::from(std::process::id()), until).await;
        }
        let here = Pinning::of(Some("a"));
        assert_eq!(running_jobs(&pool, &here).await.unwrap(), 1);
        let third = Pinning::of(Some("c"));
        assert_eq!(running_jobs(&pool, &third).await.unwrap(), 0);
    }

    /// Claims every due job as `owner_pid` and returns the runs, oldest occurrence first.
    async fn claim_as(pool: &SqlitePool, now: DateTime<Utc>, owner_pid: u32) -> Vec<ClaimedJob> {
        claim_due_as(pool, now, owner_pid, &crate::cron_pin::Pinning::of(None))
            .await
            .unwrap()
    }

    /// The daemon dies with one claim started and one still waiting for its lane, both of
    /// `once:` jobs whose instant is long past.
    #[tokio::test]
    async fn a_dead_owners_unstarted_claim_is_due_again_and_a_started_one_is_not() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        let started_at = now - TimeDelta::hours(2);
        let waiting_at = now - TimeDelta::hours(1);
        for (id, due) in [("started", started_at), ("waiting", waiting_at)] {
            insert_job(&pool, id, 1, Some(due)).await;
            sqlx::query("UPDATE scheduled_jobs SET expression = ? WHERE id = ?")
                .bind(format!("once:{}", due.to_rfc3339()))
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        let claimed = claim_as(&pool, now, 69535).await;
        assert_eq!(claimed.len(), 2);
        assert!(start_claim(&pool, &claimed[0].run_id).await.unwrap());

        let here = crate::cron_pin::Pinning::of(None);
        let recovered = recover_dead_owner_runs(&pool, now, &here, |_| false)
            .await
            .unwrap();
        assert_eq!(recovered, 2);
        assert_eq!(run_row(&pool, &claimed[0].run_id).await.0, "failed");
        assert_eq!(job_row(&pool, "started").await, (1, None));
        assert_eq!(run_row(&pool, &claimed[1].run_id).await.0, "rolled_back");
        assert_eq!(
            job_row(&pool, "waiting").await,
            (1, Some(waiting_at.to_rfc3339()))
        );
        let again = claim_as(&pool, now, 1).await;
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].id, "waiting");
    }

    /// A claim nobody gave back, of a process that lives on, is due again when its lease ends, and
    /// the task that still held it does not start the job.
    #[tokio::test]
    async fn an_unstarted_claim_of_a_live_owner_is_due_again_when_its_lease_ends() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        insert_job(&pool, "job", 1, Some(now)).await;
        let run_id = claim_as(&pool, now, 1).await.remove(0).run_id;
        assert_eq!(recover_stale_runs(&pool, now, |_| true).await.unwrap(), 0);

        let later = now + LEASE;
        assert_eq!(next_wait(&pool, later).await.unwrap(), Duration::ZERO);
        assert_eq!(recover_stale_runs(&pool, later, |_| true).await.unwrap(), 1);
        assert_eq!(run_row(&pool, &run_id).await.0, "rolled_back");
        assert_eq!(job_row(&pool, "job").await, (1, Some(now.to_rfc3339())));
        assert!(!start_claim(&pool, &run_id).await.unwrap());
    }

    /// A claim waits past its lease, and its job starts after a recovery read the row but before
    /// that recovery writes.
    #[tokio::test]
    async fn a_job_started_on_an_expired_lease_is_not_failed_by_a_recovery_in_progress() {
        let pool = crate::storage::memory().await.unwrap();
        let claimed_at = Utc::now() - LEASE - TimeDelta::minutes(1);
        insert_job(&pool, "job", 1, Some(claimed_at)).await;
        let own = std::process::id();
        let run_id = claim_as(&pool, claimed_at, own).await.remove(0).run_id;
        let judged: Vec<(String, String, Option<i64>, String)> =
            sqlx::query_as("SELECT id, job_id, owner_pid, lease_until FROM cron_runs")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(judged.len(), 1);

        assert!(start_claim(&pool, &run_id).await.unwrap());
        let now = Utc::now();
        let failed = fail_leased_runs(&pool, judged, LEASE_EXPIRED_ERROR, now)
            .await
            .unwrap();
        assert_eq!(failed, 0);
        assert_eq!(recover_stale_runs(&pool, now, |_| true).await.unwrap(), 0);
        assert_eq!(run_row(&pool, &run_id).await.0, "running");
        assert_eq!(job_row(&pool, "job").await, (1, None));
    }

    /// Both the end of a hub and the start of its next scheduler give back what never started.
    #[tokio::test]
    async fn this_process_gives_back_its_unstarted_claims_when_it_ends_or_starts_again() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        insert_job(&pool, "job", 1, Some(now)).await;
        insert_job(&pool, "running", 1, None).await;
        let own = std::process::id();
        insert_running(&pool, "live", "running", i64::from(own), now + LEASE).await;

        let first = claim_as(&pool, now, own).await.remove(0).run_id;
        restore_unstarted_claims(&pool).await.unwrap();
        assert_eq!(run_row(&pool, &first).await.0, "rolled_back");
        assert_eq!(run_row(&pool, "live").await.0, "running");
        assert_eq!(job_row(&pool, "job").await, (1, Some(now.to_rfc3339())));

        let second = claim_as(&pool, now, own).await.remove(0).run_id;
        settle_ended_runs(&pool).await.unwrap();
        assert_eq!(run_row(&pool, &second).await.0, "rolled_back");
        assert_eq!(run_row(&pool, "live").await.0, "failed");
        assert_eq!(job_row(&pool, "job").await, (1, Some(now.to_rfc3339())));
    }

    /// A job that another scheduler claimed again is not made due beside that run.
    #[tokio::test]
    async fn a_recovered_run_leaves_a_job_that_runs_again_alone() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        insert_job(&pool, "job", 1, None).await;
        insert_running(&pool, "old", "job", 69535, now - TimeDelta::minutes(5)).await;
        insert_running(&pool, "new", "job", 1, now + LEASE).await;
        assert_eq!(
            recover_stale_runs(&pool, now, |pid| pid == 1)
                .await
                .unwrap(),
            1
        );
        assert_eq!(run_row(&pool, "old").await.0, "failed");
        assert_eq!(run_row(&pool, "new").await.0, "running");
        assert_eq!(job_row(&pool, "job").await, (1, None));
    }

    #[tokio::test]
    async fn next_wait_does_not_sleep_through_a_row_of_this_process_it_abandoned() {
        let _gate = SETTLE_GATE.lock().await;
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        insert_job(&pool, "job", 1, None).await;
        insert_running(
            &pool,
            "dropped",
            "job",
            std::process::id() as i64,
            now - TimeDelta::minutes(1),
        )
        .await;
        // The settle of the drop is what repairs the row; the sleep must not skip over it and
        // wait out STALE_LEASE (that was the two-hour delay in another costume).
        assert_eq!(next_wait(&pool, now).await.unwrap(), Duration::ZERO);
        // A row this process is still driving keeps the ordinary `lease + STALE_LEASE` wake,
        // so a starved renewal cannot turn the loop into a spin.
        let driving = InFlight::new(pool.clone(), &["dropped".to_owned()]);
        let wait = next_wait(&pool, now).await.unwrap();
        assert!(wait > Duration::from_secs(100 * 60), "{wait:?}");
        drop(driving);
        assert_eq!(settle_spawned().await, 1);
    }

    #[tokio::test]
    async fn renewing_leases_extends_only_running_runs_of_the_batch() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-10-26T01:00:00Z");
        insert_job(&pool, "job", 1, None).await;
        insert_running(&pool, "mine", "job", 1, now + TimeDelta::minutes(1)).await;
        insert_running(&pool, "other", "job", 2, now + TimeDelta::minutes(1)).await;
        let renewed = renew_leases(&pool, &["mine".to_owned()], now)
            .await
            .unwrap();
        assert_eq!(renewed, 1);
        let lease: String =
            sqlx::query_scalar("SELECT lease_until FROM cron_runs WHERE id = 'mine'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(at(&lease), now + LEASE);
        let other: String =
            sqlx::query_scalar("SELECT lease_until FROM cron_runs WHERE id = 'other'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(at(&other), now + TimeDelta::minutes(1));
    }

    async fn owner_items(pool: &SqlitePool) -> Vec<(String, String, String)> {
        sqlx::query_as("SELECT item_id, status, decided_at FROM inbox_decisions WHERE item_id LIKE 'cron:%' ORDER BY item_id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn repeat_failures_of_a_job_refresh_one_open_owner_item() {
        let pool = crate::storage::memory().await.unwrap();
        let first = Utc::now() - TimeDelta::minutes(10);
        escalate_incident(&pool, "job", "failed", "boom", first)
            .await
            .unwrap();
        escalate_incident(&pool, "job", "stuck", "again", Utc::now())
            .await
            .unwrap();
        let items = owner_items(&pool).await;
        assert_eq!(
            items,
            vec![(
                cron_owner_item_id("job"),
                "open".to_owned(),
                first.to_rfc3339()
            )]
        );
        let (title, reason): (String, String) = sqlx::query_as(
            "SELECT i.title, d.reason FROM inbox_items i JOIN inbox_decisions d ON d.item_id = i.id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(title, "job: 확인 필요 - stuck: again");
        assert_eq!(reason, "stuck");
    }

    /// Without a remediator, one missing path is one owner item naming every job it fails, and
    /// a job's own clean run does not close it while the path is still missing.
    #[tokio::test]
    async fn an_environment_fault_holds_one_owner_item_for_all_its_jobs() {
        let pool = crate::storage::memory().await.unwrap();
        let root = std::env::temp_dir().join(format!("fx-env-{}", uuid::Uuid::new_v4().simple()));
        let fault = crate::cron_exec::EnvironmentFault {
            missing: crate::cron_exec::MissingKind::WorkingDirectory,
            path: root.to_string_lossy().into_owned(),
        };
        for job in ["alerts", "collect"] {
            sqlx::query("INSERT INTO cron_incidents(id, job_id, kind, detail, status, created_at) VALUES(?, ?, 'failed', ?, 'open', ?)")
                .bind(uuid::Uuid::new_v4().to_string())
                .bind(job)
                .bind(fault.message())
                .bind(Utc::now().to_rfc3339())
                .execute(&pool)
                .await
                .unwrap();
            escalate_incident(&pool, job, "failed", &fault.message(), Utc::now())
                .await
                .unwrap();
        }
        let items = owner_items(&pool).await;
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(
            items[0].0,
            crate::cron_remediate::environment_item_id(&fault)
        );
        let title: String = sqlx::query_scalar("SELECT title FROM inbox_items")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            title.contains("크론 2개가 실행되지 못했습니다: alerts, collect"),
            "{title}"
        );
        assert!(!title.contains("확인 필요 - failed"), "{title}");
        close_cron_owner_items(&pool, "alerts").await.unwrap();
        assert_eq!(owner_items(&pool).await[0].1, "open");
    }

    #[tokio::test]
    async fn an_english_owner_reads_cron_failure_texts_in_english() {
        crate::locale::scope(crate::locale::OwnerLocale::english_utc(), async {
            let pool = crate::storage::memory().await.unwrap();
            escalate_incident(&pool, "job", "failed", "\u{1b}[31mboom\u{1b}[0m", Utc::now()).await.unwrap();
            let title: String = sqlx::query_scalar("SELECT title FROM inbox_items")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(title, "job: needs you - failed: boom");
            sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('broken','every 1m','{}',1)")
                .execute(&pool)
                .await
                .unwrap();
            for run in ["run-1", "run-2"] {
                note_run_health(&pool, "broken", run, "failed", "", Some("disk full"), &serde_json::json!({}))
                    .await
                    .unwrap();
            }
            let logged: String = sqlx::query_scalar("SELECT message FROM hub_log")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert!(logged.starts_with("[cron broken] failed. Error: disk full"), "{logged}");
            assert!(!logged.chars().any(crate::locale::is_hangul), "{logged}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_succeeded_run_closes_the_jobs_owner_item() {
        let pool = crate::storage::memory().await.unwrap();
        escalate_incident(&pool, "job", "failed", "boom", Utc::now())
            .await
            .unwrap();
        escalate_incident(&pool, "other", "failed", "boom", Utc::now())
            .await
            .unwrap();
        note_run_health(
            &pool,
            "job",
            "r1",
            "succeeded",
            "ok",
            None,
            &serde_json::json!({}),
        )
        .await
        .unwrap();
        let states: Vec<(String, String)> = owner_items(&pool)
            .await
            .into_iter()
            .map(|(id, state, _)| (id, state))
            .collect();
        assert_eq!(
            states,
            vec![
                (cron_owner_item_id("job"), "done".to_owned()),
                (cron_owner_item_id("other"), "open".to_owned()),
            ]
        );
    }

    async fn incident_states(pool: &SqlitePool) -> Vec<(String, String, bool)> {
        sqlx::query_as::<_, (String, String, Option<String>)>(
            "SELECT job_id, status, resolved_at FROM cron_incidents ORDER BY job_id, created_at",
        )
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(job, status, at)| (job, status, at.is_some()))
        .collect()
    }

    async fn seed_failed_job(pool: &SqlitePool, job: &str) {
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES(?, 'every 1h', '{\"command\":\"printf ok\"}', 1)")
            .bind(job)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO cron_runs(id, job_id, status, started_at, output) VALUES(?, ?, 'running', ?, '')")
            .bind(format!("{job}-fail"))
            .bind(job)
            .bind(now_rfc3339())
            .execute(pool)
            .await
            .unwrap();
        finish_run(
            pool,
            job,
            &format!("{job}-fail"),
            false,
            Some("boom"),
            "",
            None,
        )
        .await
        .unwrap();
        note_run_health(
            pool,
            job,
            &format!("{job}-fail"),
            "failed",
            "",
            Some("boom"),
            &serde_json::json!({}),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE cron_problems SET status = 'needs_owner' WHERE job_id = ?")
            .bind(job)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_later_clean_run_resolves_incidents_problems_and_the_owner_item() {
        let pool = crate::storage::memory().await.unwrap();
        seed_failed_job(&pool, "job").await;
        seed_failed_job(&pool, "other").await;
        assert_eq!(
            incident_states(&pool).await,
            vec![
                ("job".to_owned(), "open".to_owned(), false),
                ("other".to_owned(), "open".to_owned(), false),
            ]
        );
        // A run-now through the cron socket is a later run of the same job.
        let receipt = run_native_job(&pool, "job", false, false, STARTED_BY_RUN_NOW)
            .await
            .unwrap();
        assert_eq!(receipt.status, "succeeded");
        assert_eq!(
            incident_states(&pool).await,
            vec![
                ("job".to_owned(), "resolved".to_owned(), true),
                ("other".to_owned(), "open".to_owned(), false),
            ]
        );
        let problems: Vec<(String, String)> =
            sqlx::query_as("SELECT job_id, status FROM cron_problems ORDER BY job_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            problems,
            vec![
                ("job".to_owned(), "fixed".to_owned()),
                ("other".to_owned(), "needs_owner".to_owned()),
            ]
        );
        let states: Vec<(String, String)> = owner_items(&pool)
            .await
            .into_iter()
            .map(|(id, state, _)| (id, state))
            .collect();
        assert_eq!(
            states,
            vec![
                (cron_owner_item_id("job"), "done".to_owned()),
                (cron_owner_item_id("other"), "open".to_owned()),
            ]
        );
        let streaks: Vec<(String, i64, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT id, consecutive_failures, json_extract(payload_json, '$.last_status'),
                    json_extract(payload_json, '$.last_error')
               FROM scheduled_jobs ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            streaks,
            vec![
                ("job".to_owned(), 0, Some("succeeded".to_owned()), None),
                (
                    "other".to_owned(),
                    1,
                    Some("failed".to_owned()),
                    Some("boom".to_owned())
                ),
            ]
        );
    }

    #[tokio::test]
    async fn the_backlog_of_failures_a_later_success_resolved_is_reconciled_once() {
        let pool = crate::storage::memory().await.unwrap();
        let at = |minutes: i64| (Utc::now() - TimeDelta::minutes(minutes)).to_rfc3339();
        // healed: failed, then succeeded (as the pre-fix build left it). still: succeeded long
        // ago, failing since. never: no success at all.
        for (job, run, status, finished) in [
            ("healed", "h1", "failed", at(60)),
            ("healed", "h2", "succeeded", at(30)),
            ("still", "s1", "succeeded", at(90)),
            ("still", "s2", "failed", at(20)),
            ("never", "n1", "failed", at(20)),
        ] {
            sqlx::query("INSERT INTO cron_runs(id, job_id, status, started_at, finished_at, output) VALUES(?,?,?,?,?, '')")
                .bind(run)
                .bind(job)
                .bind(status)
                .bind(&finished)
                .bind(&finished)
                .execute(&pool)
                .await
                .unwrap();
        }
        for (id, job, created) in [
            ("i1", "healed", at(61)),
            ("i2", "healed", at(59)),
            ("i3", "still", at(100)),
            ("i4", "still", at(21)),
            ("i5", "never", at(21)),
        ] {
            sqlx::query("INSERT INTO cron_incidents(id, job_id, kind, detail, status, created_at) VALUES(?,?, 'failed', 'boom', 'open', ?)")
                .bind(id)
                .bind(job)
                .bind(&created)
                .execute(&pool)
                .await
                .unwrap();
        }
        for (id, job, updated) in [("134", "healed", at(59)), ("135", "still", at(21))] {
            sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, updated_at) VALUES(?,?, 'boom', ?, 'needs_owner', 'failed', 'sig', 'boom', ?)")
                .bind(id)
                .bind(job)
                .bind(&updated)
                .bind(&updated)
                .execute(&pool)
                .await
                .unwrap();
        }
        for job in ["healed", "still", "never"] {
            escalate_incident(
                &pool,
                job,
                "failed",
                "boom",
                Utc::now() - TimeDelta::minutes(59),
            )
            .await
            .unwrap();
        }

        assert_eq!(reconcile_resolved_cron_failures(&pool).await.unwrap(), 2);
        assert_eq!(
            reconcile_resolved_cron_failures(&pool).await.unwrap(),
            0,
            "idempotent"
        );

        let incidents: Vec<(String, String)> =
            sqlx::query_as("SELECT id, status FROM cron_incidents ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            incidents,
            vec![
                ("i1".to_owned(), "resolved".to_owned()),
                ("i2".to_owned(), "resolved".to_owned()),
                ("i3".to_owned(), "resolved".to_owned()),
                ("i4".to_owned(), "open".to_owned()),
                ("i5".to_owned(), "open".to_owned()),
            ]
        );
        let problems: Vec<(String, String)> =
            sqlx::query_as("SELECT id, status FROM cron_problems ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            problems,
            vec![
                ("134".to_owned(), "fixed".to_owned()),
                ("135".to_owned(), "needs_owner".to_owned()),
            ]
        );
        let states: Vec<(String, String)> = owner_items(&pool)
            .await
            .into_iter()
            .map(|(id, state, _)| (id, state))
            .collect();
        assert_eq!(
            states,
            vec![
                (cron_owner_item_id("healed"), "done".to_owned()),
                (cron_owner_item_id("never"), "open".to_owned()),
                (cron_owner_item_id("still"), "open".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn a_failure_after_a_close_reopens_the_item_and_clears_its_alert() {
        let pool = crate::storage::memory().await.unwrap();
        let obligation = format!(
            "{}{}",
            crate::owner_alert::OBLIGATION_PREFIX,
            cron_owner_item_id("job")
        );
        let first = Utc::now() - TimeDelta::minutes(10);
        escalate_incident(&pool, "job", "failed", "boom", first)
            .await
            .unwrap();
        sqlx::query("INSERT INTO delivery_obligations(id, state, body, updated_at) VALUES(?, 'delivered', 'told', ?)")
            .bind(&obligation)
            .bind(now_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        note_run_health(
            &pool,
            "job",
            "r1",
            "succeeded",
            "ok",
            None,
            &serde_json::json!({}),
        )
        .await
        .unwrap();
        let later = Utc::now();
        escalate_incident(&pool, "job", "failed", "boom", later)
            .await
            .unwrap();
        assert_eq!(
            owner_items(&pool).await,
            vec![(
                cron_owner_item_id("job"),
                "open".to_owned(),
                later.to_rfc3339()
            )]
        );
        let kept: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM delivery_obligations WHERE id = ?")
                .bind(&obligation)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kept, 0);
        let alerts = crate::owner_alert::pending_alerts(&pool, Utc::now())
            .await
            .unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].item_id, cron_owner_item_id("job"));
    }

    #[tokio::test]
    async fn reconcile_collapses_legacy_cron_owner_items_once() {
        let pool = crate::storage::memory().await.unwrap();
        for (n, minutes) in [(1, 30_i64), (2, 10), (3, 20)] {
            let at = (Utc::now() - TimeDelta::minutes(minutes)).to_rfc3339();
            let id = format!("cron:legacy-{n}");
            sqlx::query("INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, raw_hash, collected_at) VALUES(?, 'cron', ?, 'job', ?, ?, ?, 'cron', ?)")
                .bind(&id)
                .bind(&id)
                .bind(format!("job: needs you - failed: boom {n}"))
                .bind(format!("boom {n}"))
                .bind(&at)
                .bind(&at)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO inbox_decisions(item_id, class, reason, proposed_action, status, decided_at) VALUES(?, 'owner', 'failed', ?, 'open', ?)")
                .bind(&id)
                .bind(format!("boom {n}"))
                .bind(&at)
                .execute(&pool)
                .await
                .unwrap();
        }
        assert_eq!(reconcile_cron_owner_items(&pool).await.unwrap(), 3);
        let states: Vec<(String, String)> = owner_items(&pool)
            .await
            .into_iter()
            .map(|(id, state, _)| (id, state))
            .collect();
        assert_eq!(
            states,
            vec![
                (cron_owner_item_id("job"), "open".to_owned()),
                ("cron:legacy-1".to_owned(), "dismissed".to_owned()),
                ("cron:legacy-2".to_owned(), "dismissed".to_owned()),
                ("cron:legacy-3".to_owned(), "dismissed".to_owned()),
            ]
        );
        let (title, action): (String, String) = sqlx::query_as(
            "SELECT i.title, d.proposed_action FROM inbox_items i JOIN inbox_decisions d ON d.item_id = i.id WHERE i.id = ?",
        )
        .bind(cron_owner_item_id("job"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(title, "job: needs you - failed: boom 2");
        assert_eq!(action, "boom 2");
        let obligation: String =
            sqlx::query_scalar("SELECT state FROM delivery_obligations WHERE id = ?")
                .bind(format!(
                    "{}{}",
                    crate::owner_alert::OBLIGATION_PREFIX,
                    cron_owner_item_id("job")
                ))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(obligation, "delivered");
        assert!(crate::owner_alert::pending_alerts(&pool, Utc::now())
            .await
            .unwrap()
            .is_empty());
        assert_eq!(reconcile_cron_owner_items(&pool).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn reconcile_takes_the_job_of_an_authorless_problem_item_from_its_problem_row() {
        let pool = crate::storage::memory().await.unwrap();
        let at = Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO cron_problems(id, job_id, created_at) VALUES('40', 'job', ?)")
            .bind(&at)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO inbox_items(id, source, source_ref, title, snippet, received_at, raw_hash, collected_at) VALUES('cron:40', 'cron', '40', 'job', 'boom', ?, 'cron', ?)")
            .bind(&at)
            .bind(&at)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES('cron:40', 'owner', 'failed', 'open', ?)")
            .bind(&at)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(reconcile_cron_owner_items(&pool).await.unwrap(), 1);
        let states: Vec<(String, String)> = owner_items(&pool)
            .await
            .into_iter()
            .map(|(id, state, _)| (id, state))
            .collect();
        assert_eq!(
            states,
            vec![
                ("cron:40".to_owned(), "dismissed".to_owned()),
                (cron_owner_item_id("job"), "open".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn claim_due_matches_next_wait_for_non_utc_offsets_and_ignores_unparseable_timestamps() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-12-01T02:00:00Z");

        // 2026-12-01T10:00:00+09:00 is 01:00:00Z (due 1h ago), even though its raw string
        // sorts lexicographically after 2026-12-01T02:00:00+00:00.
        insert_job(&pool, "kst-due", 1, Some(now - TimeDelta::hours(1))).await;
        sqlx::query("UPDATE scheduled_jobs SET next_run_at = ? WHERE id = ?")
            .bind("2026-12-01T10:00:00+09:00")
            .bind("kst-due")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(next_wait(&pool, now).await.unwrap(), Duration::ZERO);
        let claimed = claim_due(&pool, now, std::process::id()).await.unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, "kst-due");

        // An unparseable next_run_at must not pin next_wait at Duration::ZERO forever.
        insert_job(&pool, "corrupt", 1, Some(now + TimeDelta::hours(1))).await;
        sqlx::query("UPDATE scheduled_jobs SET next_run_at = ? WHERE id = ?")
            .bind("not-a-timestamp")
            .bind("corrupt")
            .execute(&pool)
            .await
            .unwrap();
        let wait = next_wait(&pool, now).await.unwrap();
        assert!(
            wait > Duration::ZERO,
            "unparseable next_run_at must not spin the cron loop: {wait:?}"
        );

        // A silent job (`HEARTBEAT_OK`) produces zero deliveries yet still counts as claimed work.
        insert_job(&pool, "silent-due", 1, Some(now - TimeDelta::minutes(1))).await;
        sqlx::query("UPDATE scheduled_jobs SET payload_json = ? WHERE id = ?")
            .bind(r#"{"prompt":"check"}"#)
            .bind("silent-due")
            .execute(&pool)
            .await
            .unwrap();
        let outcome = drive_due_outcome_with(
            &pool,
            now,
            &crate::cron_exec::StaticModel("HEARTBEAT_OK".to_owned()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(outcome.claimed, 1);
        assert!(outcome.deliveries.is_empty());
    }

    /// One scheduled failure of `job`, booked the way `run_claimed` books it.
    async fn fail_run(pool: &SqlitePool, job: &str, run: &str, error: &str) {
        insert_running(pool, run, job, 1, Utc::now() + LEASE).await;
        let payload: Value = serde_json::from_str(
            &sqlx::query_scalar::<_, String>(
                "SELECT payload_json FROM scheduled_jobs WHERE id = ?",
            )
            .bind(job)
            .fetch_one(pool)
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(finish_run(pool, job, run, false, Some(error), "", None)
            .await
            .unwrap());
        note_run_health(pool, job, run, "failed", "", Some(error), &payload)
            .await
            .unwrap();
    }

    async fn job_payload_of(pool: &SqlitePool, job: &str) -> Value {
        serde_json::from_str(
            &sqlx::query_scalar::<_, String>(
                "SELECT payload_json FROM scheduled_jobs WHERE id = ?",
            )
            .bind(job)
            .fetch_one(pool)
            .await
            .unwrap(),
        )
        .unwrap()
    }

    async fn paused_incidents(pool: &SqlitePool, job: &str, status: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM cron_incidents WHERE job_id = ? AND kind = 'paused' AND status = ?")
            .bind(job)
            .bind(status)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn open_pause_items(pool: &SqlitePool, job: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM inbox_decisions WHERE status = 'open' AND class = 'owner' AND instr(item_id, ?) = 1",
        )
        .bind(format!("cron:paused:{job}:"))
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// The same failure as it recurs: a new run id, timestamp, duration and count each time.
    fn same_failure(n: u32) -> String {
        format!(
            "publish run 20261210-1{n}0002-86{n}5 failed after {n}.5s at 2026-12-10T1{n}:00:02Z (exit 1)\nTraceback: {n} items left"
        )
    }

    #[test]
    fn a_failure_signature_ignores_run_ids_timestamps_and_durations() {
        assert_eq!(
            failure_signature(Some(&same_failure(1))),
            failure_signature(Some(&same_failure(7)))
        );
        assert_ne!(
            failure_signature(Some("disk full")),
            failure_signature(Some("network unreachable"))
        );
    }

    #[test]
    fn a_failure_signature_ignores_the_exit_code_format() {
        assert_eq!(
            failure_signature(Some(
                "cron script failed with Some(3): GUARD_BLOCK: MIN_GAP"
            )),
            failure_signature(Some(
                "cron script failed with exit code 3: GUARD_BLOCK: MIN_GAP"
            ))
        );
        assert_eq!(
            failure_signature(Some("cron script failed with Some(1): ")),
            failure_signature(Some(
                "cron script failed with exit code 1: (no stderr/stdout output)"
            ))
        );
        assert_ne!(
            failure_signature(Some(
                "cron script failed with exit code 3: GUARD_BLOCK: MIN_GAP"
            )),
            failure_signature(Some("cron script failed with exit code 3: disk full"))
        );
    }

    #[tokio::test]
    async fn three_identical_failures_pause_the_job_with_one_alert_and_two_do_not() {
        let pool = crate::storage::memory().await.unwrap();
        insert_job(&pool, "job", 1, Some(Utc::now())).await;
        for n in 1..CRON_BREAKER_THRESHOLD {
            fail_run(&pool, "job", &format!("run-{n}"), &same_failure(n)).await;
        }
        let (enabled, next) = job_row(&pool, "job").await;
        assert_eq!(enabled, 1, "two failures do not pause");
        assert!(next.is_some());
        assert!(paused_reason(&job_payload_of(&pool, "job").await).is_none());
        assert_eq!(paused_incidents(&pool, "job", "open").await, 0);

        fail_run(&pool, "job", "run-3", &same_failure(3)).await;
        assert_eq!(job_row(&pool, "job").await, (0, None));
        let payload = job_payload_of(&pool, "job").await;
        assert_eq!(payload[PAUSED_REASON_KEY], PAUSE_REPEATED_FAILURE);
        assert!(payload[PAUSED_AT_KEY].as_str().is_some());
        assert_eq!(
            payload[PAUSED_SIGNATURE_KEY].as_str(),
            Some(failure_signature(Some(&same_failure(3))).as_str())
        );
        assert!(payload.get("retry_at").is_none());
        assert_eq!(paused_incidents(&pool, "job", "open").await, 1);
        assert_eq!(
            open_pause_items(&pool, "job").await,
            1,
            "the owner is told once"
        );
        // The pause replaces the per-failure item: the alert sweep has exactly one line to post,
        // and it carries the failure's own first line, not its normalized signature.
        let alerts = job_alerts(&pool, "job").await;
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert!(
            alerts[0].item_id.starts_with("cron:paused:job:"),
            "{alerts:?}"
        );
        assert!(
            alerts[0].snippet.contains("failed after 3.5s"),
            "{alerts:?}"
        );
        // Its next action is the resume route, the one way a paused job comes back.
        assert!(
            alerts[0].snippet.contains(&cron_resume_route("job")),
            "{alerts:?}"
        );
        // A paused job opens no new remediation: only the first failure's problem was queued.
        let events: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = 'cron_problem'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(events, 1);
        // A forced run that fails again while paused does not pause or notify a second time.
        fail_run(&pool, "job", "run-6", &same_failure(6)).await;
        assert_eq!(paused_incidents(&pool, "job", "open").await, 1);
        assert_eq!(open_pause_items(&pool, "job").await, 1);
    }

    #[tokio::test]
    async fn failures_with_differing_signatures_do_not_pause() {
        let pool = crate::storage::memory().await.unwrap();
        insert_job(&pool, "job", 1, Some(Utc::now())).await;
        for n in 1..CRON_BREAKER_THRESHOLD {
            fail_run(&pool, "job", &format!("run-{n}"), "disk full").await;
        }
        fail_run(&pool, "job", "run-last", "network unreachable").await;
        assert_eq!(job_row(&pool, "job").await.0, 1);
        assert!(paused_reason(&job_payload_of(&pool, "job").await).is_none());
        assert_eq!(paused_incidents(&pool, "job", "open").await, 0);
    }

    #[tokio::test]
    async fn an_uncertain_publish_pauses_on_the_first_failure_without_remediation() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('pub', '0 */2 * * *', '{\"command\":\"publish\",\"external_effect\":true}', 1, ?, '[]')")
            .bind(Utc::now().to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        fail_run(
            &pool,
            "pub",
            "run-1",
            "item 3: PUBLISH_UNCERTAIN (timeout after 30s)",
        )
        .await;
        assert_eq!(job_row(&pool, "pub").await, (0, None));
        let payload = job_payload_of(&pool, "pub").await;
        assert_eq!(payload[PAUSED_REASON_KEY], PAUSE_UNCERTAIN_PUBLISH);
        assert_eq!(paused_incidents(&pool, "pub", "open").await, 1);
        assert_eq!(open_pause_items(&pool, "pub").await, 1);
        let alerts = job_alerts(&pool, "pub").await;
        assert_eq!(alerts.len(), 1, "one owner alert");
        assert!(
            alerts[0].snippet.contains(&cron_resume_route("pub")),
            "{alerts:?}"
        );
        let problems: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM cron_problems WHERE job_id = 'pub'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let events: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = 'cron_problem'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            (problems, events),
            (0, 0),
            "an uncertain publish opens no remediation"
        );
        // The generic marker pauses a publishing job too; a job without an external effect
        // that prints it is an ordinary failure.
        assert!(uncertain_publish(
            "x",
            &serde_json::json!({"external_effect": true}),
            None,
            "FERRYX_CRON_UNCERTAIN"
        ));
        assert!(!uncertain_publish(
            "x",
            &serde_json::json!({}),
            Some("PUBLISH_UNCERTAIN"),
            ""
        ));
    }

    #[tokio::test]
    async fn a_success_clears_the_pause_and_reenables_the_job() {
        let pool = crate::storage::memory().await.unwrap();
        insert_job(&pool, "job", 1, Some(Utc::now())).await;
        for n in 1..=CRON_BREAKER_THRESHOLD {
            fail_run(&pool, "job", &format!("run-{n}"), &same_failure(n)).await;
        }
        assert_eq!(job_row(&pool, "job").await.0, 0);
        insert_running(&pool, "ok", "job", 1, Utc::now() + LEASE).await;
        let payload = job_payload_of(&pool, "job").await;
        assert!(finish_run(&pool, "job", "ok", true, None, "done", None)
            .await
            .unwrap());
        note_run_health(&pool, "job", "ok", "succeeded", "done", None, &payload)
            .await
            .unwrap();
        let payload = job_payload_of(&pool, "job").await;
        for key in [PAUSED_REASON_KEY, PAUSED_AT_KEY, PAUSED_SIGNATURE_KEY] {
            assert!(payload.get(key).is_none(), "{key} cleared");
        }
        let (enabled, next) = job_row(&pool, "job").await;
        assert_eq!(enabled, 1);
        assert!(next.is_some());
        assert_eq!(paused_incidents(&pool, "job", "open").await, 0);
        assert_eq!(open_pause_items(&pool, "job").await, 0);
    }

    #[tokio::test]
    async fn reenabling_a_paused_job_clears_the_pause_and_restarts_the_count() {
        let pool = crate::storage::memory().await.unwrap();
        insert_job(&pool, "job", 1, Some(Utc::now())).await;
        for n in 1..=CRON_BREAKER_THRESHOLD {
            fail_run(&pool, "job", &format!("run-{n}"), &same_failure(n)).await;
        }
        assert_eq!(job_row(&pool, "job").await.0, 0);
        // The owner resumes the job (the dashboard sets enabled and a next run).
        sqlx::query("UPDATE scheduled_jobs SET enabled = 1, next_run_at = ? WHERE id = 'job'")
            .bind((Utc::now() + TimeDelta::hours(1)).to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        claim_due(&pool, Utc::now(), 1).await.unwrap();
        let payload = job_payload_of(&pool, "job").await;
        assert!(paused_reason(&payload).is_none());
        let failures: i64 =
            sqlx::query_scalar("SELECT consecutive_failures FROM scheduled_jobs WHERE id = 'job'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(failures, 0);
        assert_eq!(paused_incidents(&pool, "job", "open").await, 0);
        assert_eq!(open_pause_items(&pool, "job").await, 0);
        // One more identical failure after the resume does not pause again at once.
        fail_run(&pool, "job", "run-after", &same_failure(8)).await;
        assert_eq!(job_row(&pool, "job").await.0, 1);
    }

    /// The owner alerts the sweep would post now for `job`.
    async fn job_alerts(pool: &SqlitePool, job: &str) -> Vec<crate::owner_alert::PendingAlert> {
        crate::owner_alert::pending_alerts(pool, Utc::now())
            .await
            .unwrap()
            .into_iter()
            .filter(|alert| alert.author.as_deref() == Some(job))
            .collect()
    }

    #[tokio::test]
    async fn alternating_causes_never_trip_the_breaker() {
        let pool = crate::storage::memory().await.unwrap();
        insert_job(&pool, "job", 1, Some(Utc::now())).await;
        for n in 1..=3 * CRON_BREAKER_THRESHOLD {
            let cause = if n % 2 == 0 {
                "LOGIN_FAILED kmong"
            } else {
                "disk full"
            };
            fail_run(&pool, "job", &format!("run-{n}"), cause).await;
            assert_eq!(
                job_row(&pool, "job").await.0,
                1,
                "run {n} keeps the job scheduled"
            );
        }
        assert!(paused_reason(&job_payload_of(&pool, "job").await).is_none());
        assert_eq!(paused_incidents(&pool, "job", "open").await, 0);
        assert_eq!(open_pause_items(&pool, "job").await, 0);
    }

    #[tokio::test]
    async fn a_publishing_job_pauses_only_after_its_pause_alert_was_delivered() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('pub', 'every 10m', '{\"command\":\"publish\",\"external_effect\":true}', 1, ?, '[]')")
            .bind(Utc::now().to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        for n in 1..=CRON_BREAKER_THRESHOLD {
            fail_run(&pool, "pub", &format!("run-{n}"), &same_failure(n)).await;
        }
        // The breaker tripped: the owner is told the pause is pending, the job keeps its
        // schedule, and no pause incident is open while it is still enabled.
        assert_eq!(
            job_row(&pool, "pub").await.0,
            1,
            "not paused before the alert is out"
        );
        let payload = job_payload_of(&pool, "pub").await;
        assert!(paused_reason(&payload).is_none());
        let pending = payload[PAUSE_PENDING_AT_KEY].as_str().unwrap().to_owned();
        let alerts = job_alerts(&pool, "pub").await;
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].item_id, paused_owner_item_id("pub", &pending));
        // The job is still scheduled, so the pending notice does not send the owner to resume it.
        assert!(
            !alerts[0].snippet.contains(&cron_resume_route("pub")),
            "{alerts:?}"
        );
        assert_eq!(paused_incidents(&pool, "pub", "open").await, 0);
        // Another same-cause failure while the alert is undelivered neither pauses nor re-alerts.
        fail_run(&pool, "pub", "run-undelivered", &same_failure(7)).await;
        assert_eq!(job_row(&pool, "pub").await.0, 1);
        assert_eq!(open_pause_items(&pool, "pub").await, 1);
        assert_eq!(job_alerts(&pool, "pub").await.len(), 1);
        assert_eq!(paused_incidents(&pool, "pub", "open").await, 0);
        // Once the alert is delivered, the next same-cause failure pauses under that alert.
        sqlx::query("INSERT INTO delivery_obligations(id, state, body, updated_at) VALUES(?, 'delivered', 'sent', ?)")
            .bind(format!(
                "{}{}",
                crate::owner_alert::OBLIGATION_PREFIX,
                paused_owner_item_id("pub", &pending)
            ))
            .bind(Utc::now().to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        fail_run(&pool, "pub", "run-delivered", &same_failure(8)).await;
        assert_eq!(job_row(&pool, "pub").await, (0, None));
        let payload = job_payload_of(&pool, "pub").await;
        assert_eq!(payload[PAUSED_REASON_KEY], PAUSE_REPEATED_FAILURE);
        assert_eq!(payload[PAUSED_AT_KEY].as_str(), Some(pending.as_str()));
        assert!(payload.get(PAUSE_PENDING_AT_KEY).is_none());
        assert!(payload.get(PAUSE_PENDING_SIGNATURE_KEY).is_none());
        assert_eq!(open_pause_items(&pool, "pub").await, 1, "still one alert");
        assert_eq!(paused_incidents(&pool, "pub", "open").await, 1);
    }

    #[tokio::test]
    async fn a_different_cause_drops_a_pending_pause_and_is_escalated() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('pub', 'every 10m', '{\"command\":\"publish\",\"external_effect\":true}', 1, ?, '[]')")
            .bind(Utc::now().to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        for n in 1..=CRON_BREAKER_THRESHOLD {
            fail_run(&pool, "pub", &format!("run-{n}"), &same_failure(n)).await;
        }
        assert!(job_payload_of(&pool, "pub").await[PAUSE_PENDING_AT_KEY].is_string());
        fail_run(&pool, "pub", "run-other", "LOGIN_FAILED: session expired").await;
        let payload = job_payload_of(&pool, "pub").await;
        assert!(payload.get(PAUSE_PENDING_AT_KEY).is_none());
        assert!(payload.get(PAUSE_PENDING_SIGNATURE_KEY).is_none());
        assert_eq!(job_row(&pool, "pub").await.0, 1);
        assert_eq!(
            open_pause_items(&pool, "pub").await,
            0,
            "the pending notice is settled"
        );
        assert_eq!(paused_incidents(&pool, "pub", "open").await, 0);
        // The new cause is escalated like a first failure: one owner item naming it.
        let alerts = job_alerts(&pool, "pub").await;
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].item_id, "cron:job:pub");
        assert!(alerts[0].snippet.contains("LOGIN_FAILED"), "{alerts:?}");
    }

    async fn finish_with_output(pool: &SqlitePool, job: &str, run: &str, output: &str) {
        insert_running(pool, run, job, 1, Utc::now() + LEASE).await;
        assert!(finish_run(pool, job, run, true, None, output, None)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn a_job_that_keeps_skipping_outside_its_window_is_retired() {
        let pool = crate::storage::memory().await.unwrap();
        insert_job(&pool, "gtm", 1, Some(Utc::now())).await;
        let skip = "day 51: Outside the campaign window, skipping.";
        finish_with_output(&pool, "gtm", "run-1", skip).await;
        finish_with_output(&pool, "gtm", "run-2", "posted 3 items").await;
        finish_with_output(&pool, "gtm", "run-3", skip).await;
        finish_with_output(&pool, "gtm", "run-4", skip).await;
        assert_eq!(
            job_row(&pool, "gtm").await.0,
            1,
            "a real run breaks the streak"
        );
        finish_with_output(&pool, "gtm", "run-5", skip).await;
        assert_eq!(job_row(&pool, "gtm").await, (0, None));
        let payload = job_payload_of(&pool, "gtm").await;
        assert!(payload[RETIRED_AT_KEY].as_str().is_some());
        let lines: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM hub_log WHERE message LIKE '[크론 gtm]%'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(lines, 1, "retirement is one line");
        assert!(!outside_window_skip("window resized; skipping nothing"));

        // The owner re-enables it: the mark goes and the skips before the re-enable no longer
        // count, so it takes three new skips to retire it again.
        sqlx::query(
            "UPDATE cron_runs SET finished_at = '2026-01-01T00:00:00Z' WHERE job_id = 'gtm'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE scheduled_jobs SET enabled = 1, next_run_at = ? WHERE id = 'gtm'")
            .bind((Utc::now() + TimeDelta::hours(1)).to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        claim_due(&pool, Utc::now() - TimeDelta::seconds(1), 1)
            .await
            .unwrap();
        let payload = job_payload_of(&pool, "gtm").await;
        assert!(payload.get(RETIRED_AT_KEY).is_none());
        assert!(payload[RETIRE_RESUMED_AT_KEY].is_string());
        finish_with_output(&pool, "gtm", "run-6", skip).await;
        finish_with_output(&pool, "gtm", "run-7", skip).await;
        assert_eq!(job_row(&pool, "gtm").await.0, 1, "old skips do not count");
        finish_with_output(&pool, "gtm", "run-8", skip).await;
        assert_eq!(job_row(&pool, "gtm").await.0, 0);
        let payload = job_payload_of(&pool, "gtm").await;
        assert!(payload[RETIRED_AT_KEY].is_string());
        assert!(payload.get(RETIRE_RESUMED_AT_KEY).is_none());
    }

    #[test]
    fn the_backoff_ceiling_of_a_two_hour_job_exceeds_one_hour() {
        let now = at("2026-12-10T13:00:02Z");
        let ceiling = failure_backoff_ceiling("0 */2 * * *", now, None);
        assert_eq!(ceiling, Duration::from_secs(7200));
        assert!(failure_backoff_capped(20, ceiling) > Duration::from_secs(3600));
        let next = next_run_after_failure("0 */2 * * *", now, 20, None)
            .unwrap()
            .unwrap();
        assert!(next - now > TimeDelta::hours(1));
        // A job more frequent than hourly keeps the 1 h ceiling.
        assert_eq!(
            failure_backoff_ceiling("every 10m", now, None),
            Duration::from_secs(3600)
        );
    }

    /// A digest the report gate held back reached nobody: its listed inbox items stay pending
    /// and uncounted. Once a digest is sent, they are acknowledged.
    #[tokio::test]
    async fn a_digest_held_back_by_the_report_gate_is_not_acknowledged() {
        let pool = crate::storage::memory().await.unwrap();
        let at = "2026-12-14T00:00:00+00:00";
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash, collected_at)
             VALUES('i1', 'mail', 'i1', 'sign', ?, 'i1', ?)",
        )
        .bind(at)
        .bind(at)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at, digest_pending_key)
             VALUES('i1', 'owner', 'r', 'open', ?, 'k')",
        )
        .bind(at)
        .execute(&pool)
        .await
        .unwrap();
        let state = || async {
            sqlx::query_as::<_, (Option<String>, i64, Option<String>)>(
                "SELECT digest_pending_key, digest_listed, digest_seen_at FROM inbox_decisions",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        record_delivery(&pool, crate::inbox::DIGEST_JOB_ID, None, false)
            .await
            .unwrap();
        assert_eq!(state().await, (Some("k".into()), 0, None));
        record_delivery(&pool, crate::inbox::DIGEST_JOB_ID, None, true)
            .await
            .unwrap();
        let (pending, listed, seen) = state().await;
        assert_eq!((pending, listed), (None, 1));
        assert!(seen.is_some());
    }

    #[tokio::test]
    async fn concurrent_claimed_jobs_do_not_head_of_line_block() {
        let pool = crate::storage::memory().await.unwrap();
        let past = (Utc::now() - TimeDelta::minutes(5)).to_rfc3339();
        let slow_payload = serde_json::json!({
            "script": "sleep 1; echo slow",
            "no_agent": true,
            "timeout_secs": 7200
        })
        .to_string();
        let fast_payload = serde_json::json!({
            "script": "echo fast",
            "no_agent": true,
            "timeout_secs": 120
        })
        .to_string();
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, created_at, updated_at) VALUES('slow-job', '*/15 * * * *', ?, 1, ?, ?, ?)",
        )
        .bind(&slow_payload)
        .bind(&past)
        .bind(&past)
        .bind(&past)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, created_at, updated_at) VALUES('fast-job', '*/15 * * * *', ?, 1, ?, ?, ?)",
        )
        .bind(&fast_payload)
        .bind(&past)
        .bind(&past)
        .bind(&past)
        .execute(&pool)
        .await
        .unwrap();

        assert!(is_long_running_job(&pool, "slow-job").await);
        assert!(!is_long_running_job(&pool, "fast-job").await);

        let claimed = claim_due_now(&pool).await.unwrap();
        assert_eq!(claimed.len(), 2);

        let mut set = tokio::task::JoinSet::new();
        for job in claimed {
            let p = pool.clone();
            set.spawn(async move { execute_claimed_now(&p, job).await });
        }
        while let Some(res) = set.join_next().await {
            res.unwrap().unwrap();
        }

        let slow_finished: String = sqlx::query_scalar(
            "SELECT finished_at FROM cron_runs WHERE job_id = 'slow-job' AND status = 'succeeded'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let fast_finished: String = sqlx::query_scalar(
            "SELECT finished_at FROM cron_runs WHERE job_id = 'fast-job' AND status = 'succeeded'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            fast_finished < slow_finished,
            "fast-job ({fast_finished}) must finish before slow-job ({slow_finished})"
        );
    }

    async fn pinned_job(pool: &SqlitePool, id: &str, machine: Option<&str>, next: DateTime<Utc>) {
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json, machine_id) VALUES(?, 'every 10m', '{}', 1, ?, '[]', ?)")
            .bind(id)
            .bind(next.to_rfc3339())
            .bind(machine)
            .execute(pool)
            .await
            .unwrap();
    }

    /// Each machine claims only its own jobs, whatever its lease role: a job pinned to another
    /// machine is never claimed and never wakes this scheduler.
    #[tokio::test]
    async fn a_machine_claims_only_the_jobs_pinned_to_it() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        pinned_job(&pool, "mine", Some("m-a"), now - TimeDelta::seconds(1)).await;
        pinned_job(&pool, "theirs", Some("m-b"), now - TimeDelta::seconds(1)).await;
        pinned_job(&pool, "legacy", None, now - TimeDelta::seconds(1)).await;
        let here = crate::cron_pin::Pinning::of(Some("m-a"));

        let claimed = claim_due_as(&pool, now, std::process::id(), &here)
            .await
            .unwrap();
        let mut ids: Vec<_> = claimed.iter().map(|job| job.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            ["mine"],
            "an unpinned row waits for the lease to settle it"
        );
        let theirs: Option<String> =
            sqlx::query_scalar("SELECT next_run_at FROM scheduled_jobs WHERE id = 'theirs'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            theirs.is_some(),
            "the other machine's occurrence is left alone"
        );
        let runs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM cron_runs WHERE job_id = 'theirs'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(runs, 0);
        assert!(
            next_wait_as(&pool, now, &here).await.unwrap() > Duration::ZERO,
            "a due job pinned elsewhere does not spin this scheduler"
        );

        let there = crate::cron_pin::Pinning::of(Some("m-b"));
        let claimed = claim_due_as(&pool, now, std::process::id(), &there)
            .await
            .unwrap();
        assert_eq!(
            claimed
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>(),
            ["theirs"],
            "each occurrence is claimed once, by its own machine"
        );
        let unenrolled = claim_due_as(
            &pool,
            now,
            std::process::id(),
            &crate::cron_pin::Pinning::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            unenrolled
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>(),
            ["legacy"],
            "a machine with no machine id runs its unpinned rows"
        );
    }

    /// A machine back from being offline runs its overdue occurrence once and records the ones
    /// it let pass as missed; nothing ran them elsewhere.
    #[tokio::test]
    async fn occurrences_a_machine_let_pass_are_recorded_missed() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        pinned_job(&pool, "mine", Some("m-a"), now - TimeDelta::minutes(35)).await;
        let here = crate::cron_pin::Pinning::of(Some("m-a"));

        let claimed = claim_due_as(&pool, now, std::process::id(), &here)
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        let (missed, machine): (i64, Option<String>) =
            sqlx::query_as("SELECT missed, machine_id FROM cron_missed WHERE job_id = 'mine'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((missed, machine.as_deref()), (3, Some("m-a")));
    }

    /// A run that ends while its explicit delivery is still being posted waits for the outcome,
    /// so a delivery that reached nobody leaves the output to the run's end.
    #[tokio::test]
    async fn a_run_end_waits_for_a_delivery_in_flight() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO cron_runs(id, job_id, status, started_at) \
             VALUES('in-flight', 'job', 'running', '2026-12-25T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let claimed_at = Utc::now();
        let claim = claim_cron_run_delivery(&pool, "in-flight", claimed_at)
            .await
            .unwrap();
        assert!(matches!(claim, DeliveryClaimOutcome::Claimed { .. }));

        let (delivered, ()) = tokio::join!(run_delivery(&pool, "in-flight"), async {
            release_cron_run_delivery(&pool, "in-flight", claimed_at)
                .await
                .unwrap();
        });
        assert_eq!(delivered.unwrap(), None);
    }

    /// The source item is acknowledged only when the explicit delivery reached every target; a
    /// kept delivery that failed stays visible on the job after the run ended well.
    #[tokio::test]
    async fn an_incomplete_explicit_delivery_is_reported_and_not_acknowledged() {
        struct Delivering(SqlitePool, Option<&'static str>);

        #[async_trait::async_trait]
        impl crate::lanes::kibitzer::ModelTurn for Delivering {
            async fn complete(&self, _prompt: &str) -> Result<String> {
                let run_id = crate::cron_exec::exported_run().expect("run id exported");
                let at = Utc::now();
                claim_cron_run_delivery(&self.0, &run_id, at).await?;
                settle_cron_run_delivery(&self.0, &run_id, at, self.1).await?;
                Ok("final summary".to_owned())
            }
        }

        for error in [None, Some("one target timed out")] {
            let pool = crate::storage::memory().await.unwrap();
            let acked = std::env::temp_dir().join(format!("ack-{}", uuid::Uuid::new_v4()));
            let now = Utc::now();
            let payload = serde_json::json!({
                "prompt": "check status",
                "deliver": "slack:C123",
                "ack_command": format!("touch '{}'", acked.display()),
            });
            sqlx::query(
                "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at) \
                 VALUES('acked', 'every 10m', ?, 1, ?)",
            )
            .bind(payload.to_string())
            .bind((now - TimeDelta::seconds(5)).to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
            let pinning = crate::cron_pin::Pinning::default();
            let claimed = claim_due_as(&pool, now, std::process::id(), &pinning)
                .await
                .unwrap();
            let model = Delivering(pool.clone(), error);
            let due = run_one_claimed(&pool, claimed[0].clone(), &model, None)
                .await
                .unwrap();
            assert!(due.is_none());
            assert_eq!(acked.exists(), error.is_none(), "{error:?}");
            let _ = std::fs::remove_file(&acked);
            let shown: Option<String> = sqlx::query_scalar(
                "SELECT json_extract(payload_json, '$.last_delivery_error') FROM scheduled_jobs",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(shown.as_deref(), error);
        }
    }

    #[tokio::test]
    async fn claim_cron_run_delivery_allows_once_and_suppresses_due_delivery() {
        struct DeliveringModel {
            pool: SqlitePool,
        }

        #[async_trait::async_trait]
        impl crate::lanes::kibitzer::ModelTurn for DeliveringModel {
            async fn complete(&self, _prompt: &str) -> Result<String> {
                let run_id = crate::cron_exec::exported_run().expect("run id exported");
                let claimed_at = Utc::now();
                let first = claim_cron_run_delivery(&self.pool, &run_id, claimed_at)
                    .await
                    .unwrap();
                settle_cron_run_delivery(&self.pool, &run_id, claimed_at, None)
                    .await
                    .unwrap();
                assert!(matches!(first, DeliveryClaimOutcome::Claimed { .. }));
                let second = claim_cron_run_delivery(&self.pool, &run_id, Utc::now())
                    .await
                    .unwrap();
                assert_eq!(second, DeliveryClaimOutcome::AlreadyDelivered);
                Ok("final summary".to_owned())
            }
        }

        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        let payload = serde_json::json!({
            "prompt": "check status",
            "deliver": "slack:C123, telegram:4242"
        })
        .to_string();
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at) \
             VALUES('deliver-once', 'every 10m', ?, 1, ?)",
        )
        .bind(&payload)
        .bind((now - TimeDelta::seconds(5)).to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();

        let claimed = claim_due_as(
            &pool,
            now,
            std::process::id(),
            &crate::cron_pin::Pinning::default(),
        )
        .await
        .unwrap();
        assert_eq!(claimed.len(), 1);
        let run_id = claimed[0].run_id.clone();
        assert_eq!(run_delivery(&pool, &run_id).await.unwrap(), None);

        let model = DeliveringModel { pool: pool.clone() };
        let due = run_one_claimed(&pool, claimed[0].clone(), &model, None)
            .await
            .unwrap();
        assert!(
            due.is_none(),
            "DueDelivery must be suppressed after explicit claim_cron_run_delivery"
        );
        assert!(run_delivery(&pool, &run_id).await.unwrap().is_some());

        // Missing or non-running undelivered run returns NotRunningOrMissing.
        assert_eq!(
            claim_cron_run_delivery(&pool, "no-such-run", Utc::now())
                .await
                .unwrap(),
            DeliveryClaimOutcome::NotRunningOrMissing
        );
        sqlx::query(
            "INSERT INTO cron_runs(id, job_id, status, started_at, finished_at) \
             VALUES('done-no-deliver', 'deliver-once', 'succeeded', ?, ?)",
        )
        .bind(now.to_rfc3339())
        .bind(now.to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            claim_cron_run_delivery(&pool, "done-no-deliver", Utc::now())
                .await
                .unwrap(),
            DeliveryClaimOutcome::NotRunningOrMissing
        );

        // Telegram target parsing works in delivery_targets.
        let targets = delivery_targets(&serde_json::json!({
            "deliver": "telegram:4242, origin",
            "origin": { "platform": "telegram", "chat_id": "9999" }
        }));
        assert_eq!(
            targets,
            vec![
                Delivery {
                    platform: "telegram".into(),
                    chat_id: "4242".into(),
                    thread_id: None
                },
                Delivery {
                    platform: "telegram".into(),
                    chat_id: "9999".into(),
                    thread_id: None
                },
            ]
        );
    }

    #[tokio::test]
    async fn rollback_unstarted_claim_restores_occurrence_and_guards_delivered_runs() {
        let pool = crate::storage::memory().await.unwrap();
        let occ = DateTime::parse_from_rfc3339("2026-12-25T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at) \
             VALUES('rb-job', 'every 15m', '{\"command\":\"true\"}', 1, ?)",
        )
        .bind(occ.to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();

        let claimed = claim_due_as(
            &pool,
            occ + TimeDelta::seconds(1),
            std::process::id(),
            &crate::cron_pin::Pinning::default(),
        )
        .await
        .unwrap();
        assert_eq!(claimed.len(), 1);
        let run_id = claimed[0].run_id.clone();

        assert!(rollback_unstarted_claim(&pool, "rb-job", &run_id, occ)
            .await
            .unwrap());
        let restored: Option<String> =
            sqlx::query_scalar("SELECT next_run_at FROM scheduled_jobs WHERE id = 'rb-job'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(restored.as_deref(), Some(occ.to_rfc3339().as_str()));
        let run_status: String = sqlx::query_scalar("SELECT status FROM cron_runs WHERE id = ?")
            .bind(&run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(run_status, "rolled_back");

        // Second rollback on already rolled-back run is a no-op (returns false).
        assert!(!rollback_unstarted_claim(&pool, "rb-job", &run_id, occ)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn settle_busy_skipped_run_marks_skipped_and_reschedules_future_occurrence() {
        let pool = crate::storage::memory().await.unwrap();
        let now = DateTime::parse_from_rfc3339("2026-12-25T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let payload = serde_json::json!({
            "command": "true",
            BUSY_RETRY_CLAIMED_AT_KEY: now.to_rfc3339(),
            BUSY_RETRY_ATTEMPTS_KEY: 5
        })
        .to_string();
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, consecutive_failures) \
             VALUES('busy-job', 'every 10m', ?, 1, ?, 0)",
        )
        .bind(&payload)
        .bind((now - TimeDelta::seconds(5)).to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();

        let claimed = claim_due_as(
            &pool,
            now,
            std::process::id(),
            &crate::cron_pin::Pinning::default(),
        )
        .await
        .unwrap();
        assert_eq!(claimed.len(), 1);
        let run_id = claimed[0].run_id.clone();

        let settle_at = now + TimeDelta::seconds(BUSY_RETRY_WINDOW_SECS);
        settle_busy_skipped_run(
            &pool,
            "busy-job",
            &run_id,
            "lane remained busy for 600s",
            settle_at,
        )
        .await
        .unwrap();

        let (run_status, run_error): (String, Option<String>) =
            sqlx::query_as("SELECT status, error FROM cron_runs WHERE id = ?")
                .bind(&run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(run_status, "skipped");
        assert_eq!(run_error.as_deref(), Some("lane remained busy for 600s"));

        let (next_run_at, failures, updated_payload): (Option<String>, i64, String) =
            sqlx::query_as(
                "SELECT next_run_at, consecutive_failures, payload_json \
                   FROM scheduled_jobs WHERE id = 'busy-job'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(failures, 0, "busy skip must not increment failure counter");
        let next = parse_instant(next_run_at.as_deref().unwrap()).unwrap();
        assert!(
            next > settle_at,
            "rescheduled occurrence must be in the future"
        );
        let parsed: Value = serde_json::from_str(&updated_payload).unwrap();
        assert_eq!(parsed["last_status"], serde_json::json!("skipped"));
        assert!(parsed.get(BUSY_RETRY_CLAIMED_AT_KEY).is_none());
        assert!(parsed.get(BUSY_RETRY_ATTEMPTS_KEY).is_none());
        // The run is lost, whatever kept it from starting.
        let told = crate::spend_guard::waiting_notices(&pool).await.unwrap();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].0.starts_with("held-job:busy-job:"), "{told:?}");
    }

    async fn insert_payload(pool: &SqlitePool, id: &str, payload: Value, due: DateTime<Utc>) {
        insert_job(pool, id, 1, Some(due)).await;
        sqlx::query("UPDATE scheduled_jobs SET expression = ?, payload_json = ? WHERE id = ?")
            .bind(format!("once:{}", due.to_rfc3339()))
            .bind(payload.to_string())
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    fn a_bot() -> crate::running_bot::BotScope {
        crate::running_bot::BotScope::open(Default::default(), None)
    }

    #[tokio::test]
    async fn a_once_job_whose_lane_stayed_busy_runs_later() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-12-25T10:00:00Z");
        insert_payload(&pool, "once", serde_json::json!({"command": "true"}), now).await;
        let run_id = claim_as(&pool, now, 1).await.remove(0).run_id;

        settle_busy_skipped_run(&pool, "once", &run_id, "busy", now)
            .await
            .unwrap();
        assert_eq!(run_row(&pool, &run_id).await.0, "skipped");
        assert!(claim_as(&pool, now, 1).await.is_empty());
        assert_eq!(claim_as(&pool, now + SKIPPED_ONCE_RETRY, 1).await.len(), 1);
    }

    /// Cron starts before the hub's core, and a standby never gets the hub's core: the job waits
    /// for this machine's job core and then runs once.
    #[tokio::test]
    async fn an_agent_job_stays_due_until_the_job_core_is_up_and_then_runs_once() {
        let pool = crate::storage::memory().await.unwrap();
        let (core, host, _data) =
            crate::supervisor::fake_core_host::core_on(&pool, "omo-compatible").await;
        let due = Utc::now() - TimeDelta::minutes(1);
        insert_payload(&pool, "agent", serde_json::json!({"prompt": "report"}), due).await;
        insert_payload(&pool, "script", serde_json::json!({"command": "true"}), due).await;
        a_bot()
            .scope(async {
                let claimed = claim_due_now(&pool).await.unwrap();
                let ids: Vec<&str> = claimed.iter().map(|job| job.id.as_str()).collect();
                assert_eq!(ids, ["script"]);
                assert_eq!(
                    job_row(&pool, "agent").await,
                    (1, Some(due.to_rfc3339())),
                    "still due"
                );
                let here = crate::cron_pin::current();
                assert!(next_wait_now_as(&pool, &here).await.unwrap() > Duration::ZERO);

                crate::supervisor::core_agent::install_for_jobs(core);
                assert_eq!(
                    next_wait_now_as(&pool, &here).await.unwrap(),
                    Duration::ZERO
                );
                let job = claim_due_now(&pool).await.unwrap().remove(0);
                let run_id = job.run_id.clone();
                assert!(start_claim(&pool, &run_id).await.unwrap());
                execute_claimed_now(&pool, job).await.unwrap();
                assert_eq!(run_row(&pool, &run_id).await.0, "succeeded");
                assert_eq!(host.runs().len(), 1);
                assert!(claim_due_now(&pool).await.unwrap().is_empty());
            })
            .await;
    }

    #[tokio::test]
    async fn a_once_job_over_the_usage_limit_is_kept_and_its_script_does_not_run() {
        let pool = crate::storage::memory().await.unwrap();
        let (core, host, _data) =
            crate::supervisor::fake_core_host::core_on(&pool, "omo-compatible").await;
        crate::supervisor::usage_limits::use_up_today(&pool).await;
        let due = Utc::now() - TimeDelta::minutes(1);
        // The script fails, so a run that reached it would be a failed one.
        let payload = serde_json::json!({"command": "exit 3", "prompt": "report"});
        insert_payload(&pool, "once", payload, due).await;
        a_bot()
            .scope(async {
                crate::supervisor::core_agent::install_for_jobs(core);
                let job = claim_due_now(&pool).await.unwrap().remove(0);
                let run_id = job.run_id.clone();
                assert!(start_claim(&pool, &run_id).await.unwrap());
                execute_claimed_now(&pool, job).await.unwrap();

                assert_eq!(run_row(&pool, &run_id).await.0, "skipped");
                assert!(host.runs().is_empty());
                let (enabled, next) = job_row(&pool, "once").await;
                assert_eq!(enabled, 1);
                assert!(at(&next.expect("the job is due again")) > Utc::now());
            })
            .await;
    }

    /// Fires `stop` once the claimed job `id` is under way and returns its run id, when it ended.
    async fn stopped_while_it_runs(
        pool: &SqlitePool,
        id: &str,
        under_way: impl std::future::Future<Output = ()>,
    ) -> String {
        let job = claim_due_now(pool).await.unwrap().remove(0);
        assert_eq!(job.id, id);
        let run_id = job.run_id.clone();
        assert!(start_claim(pool, &run_id).await.unwrap());
        let stop = async {
            under_way.await;
            let outcome = crate::supervisor::owner_commands::stop_all(pool)
                .await
                .unwrap();
            assert_eq!(outcome.stopped, 1);
        };
        let run = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::join!(execute_claimed_now(pool, job), stop)
        });
        run.await.expect("the stop ends the job").0.unwrap();
        run_id
    }

    /// The run failed as cut short, the owner is told, and it counts as no failure of the job.
    async fn assert_cut_by_the_owner(pool: &SqlitePool, id: &str, run_id: &str) {
        let (status, _, error) = run_row(pool, run_id).await;
        assert_eq!(status, "failed");
        assert!(cut_by_owner(error.as_deref()), "{error:?}");
        let told = crate::spend_guard::waiting_notices(pool).await.unwrap();
        let cut = format!("cut-job:{id}:{run_id}");
        assert!(told.iter().any(|(key, _)| *key == cut));
        let failures: i64 =
            sqlx::query_scalar("SELECT consecutive_failures FROM scheduled_jobs WHERE id = ?")
                .bind(id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(failures, 0);
        let (enabled, next) = job_row(pool, id).await;
        assert_eq!(enabled, 1);
        assert!(at(&next.expect("the next occurrence is kept")) > Utc::now());
    }

    async fn make_recurring(pool: &SqlitePool) {
        sqlx::query("UPDATE scheduled_jobs SET expression = 'every 1h'")
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_owners_stop_ends_a_running_agent_job_in_its_harness() {
        let pool = crate::storage::memory().await.unwrap();
        let (core, host, _data) =
            crate::supervisor::fake_core_host::core_on(&pool, "omo-compatible").await;
        host.hold("report");
        let due = Utc::now() - TimeDelta::minutes(1);
        insert_payload(&pool, "agent", serde_json::json!({"prompt": "report"}), due).await;
        make_recurring(&pool).await;
        a_bot()
            .scope(async {
                crate::supervisor::core_agent::install_for_jobs(core);
                let runs = crate::lifecycle::Runs::default();
                let (db, asked) = (pool.clone(), host.clone());
                let task = runs.start(|_ended| {
                    crate::running_bot::carry(async move {
                        let under_way = async {
                            asked.asked().await;
                            asked.start_held();
                        };
                        let run_id = stopped_while_it_runs(&db, "agent", under_way).await;
                        assert_cut_by_the_owner(&db, "agent", &run_id).await;
                    })
                });
                task.await.unwrap();
                // Waits for the harness to be told.
                runs.end().await;
                assert_eq!(host.stopped(), ["held"]);
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_owners_stop_ends_a_running_script_job() {
        use tokio::io::AsyncReadExt;
        let pool = crate::storage::memory().await.unwrap();
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let [up, never] = ["up", "never"].map(|name| dir.join(name));
        for path in [&up, &never] {
            let made = std::process::Command::new("mkfifo").arg(path).status();
            assert!(made.unwrap().success());
        }
        let mut started = tokio::net::unix::pipe::OpenOptions::new()
            .read_write(true)
            .open_receiver(&up)
            .unwrap();
        let (up, never) = (up.display(), never.display());
        let script = format!("echo up > '{up}'; read line < '{never}'");
        let payload = serde_json::json!({"command": script, "no_agent": true});
        let due = Utc::now() - TimeDelta::minutes(1);
        insert_payload(&pool, "script", payload, due).await;
        make_recurring(&pool).await;
        let under_way = async {
            started.read_exact(&mut [0; 3]).await.unwrap();
        };
        let run_id = stopped_while_it_runs(&pool, "script", under_way).await;
        assert_cut_by_the_owner(&pool, "script", &run_id).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A claim that waited for its lane does not start under a stop: it is given back and runs
    /// once after "resume".
    #[tokio::test]
    async fn a_claim_does_not_start_under_the_owners_stop_and_is_due_after_resume() {
        use crate::supervisor::owner_commands::{resume, stop_all};
        let pool = crate::storage::memory().await.unwrap();
        let due = Utc::now() - TimeDelta::minutes(1);
        let payload = serde_json::json!({"command": "true", "no_agent": true});
        insert_payload(&pool, "once", payload, due).await;
        let job = claim_due_now(&pool).await.unwrap().remove(0);
        assert_eq!(stop_all(&pool).await.unwrap().stopped, 0, "nothing runs");
        let model = crate::cron_exec::StaticModel(String::new());
        run_claimed(&pool, vec![job.clone()], &model, None)
            .await
            .unwrap();
        assert_eq!(run_row(&pool, &job.run_id).await.0, "rolled_back");
        assert!(claim_due_now(&pool).await.unwrap().is_empty());

        assert!(resume(&pool).await.unwrap());
        let job = claim_due_now(&pool).await.unwrap().remove(0);
        let run_id = job.run_id.clone();
        assert!(start_claim(&pool, &run_id).await.unwrap());
        execute_claimed_now(&pool, job).await.unwrap();
        assert_eq!(run_row(&pool, &run_id).await.0, "succeeded");
        assert!(claim_due_now(&pool).await.unwrap().is_empty());
    }

    /// The quota runs out during the turn. Only a turn that did nothing is tried again; one that
    /// called a tool, or whose job ran a script before it, failed and the owner reads why.
    #[tokio::test]
    async fn a_once_job_cut_short_is_repeated_only_when_it_did_nothing() {
        for (payload, status) in [
            (serde_json::json!({"prompt": "OVER_QUOTA"}), "skipped"),
            (
                serde_json::json!({"prompt": "DECLINE_ME OVER_QUOTA"}),
                "failed",
            ),
            (
                serde_json::json!({"command": "echo done", "prompt": "OVER_QUOTA"}),
                "failed",
            ),
        ] {
            let pool = crate::storage::memory().await.unwrap();
            let (core, host, _data) =
                crate::supervisor::fake_core_host::core_on(&pool, "omo-compatible").await;
            let due = Utc::now() - TimeDelta::minutes(1);
            insert_payload(&pool, "once", payload, due).await;
            a_bot()
                .scope(async {
                    crate::supervisor::core_agent::install_for_jobs(core);
                    let job = claim_due_now(&pool).await.unwrap().remove(0);
                    let run_id = job.run_id.clone();
                    assert!(start_claim(&pool, &run_id).await.unwrap());
                    execute_claimed_now(&pool, job).await.unwrap();

                    assert_eq!(host.runs().len(), 1);
                    assert_eq!(run_row(&pool, &run_id).await.0, status);
                    let repeats = status == "skipped";
                    let (enabled, next) = job_row(&pool, "once").await;
                    assert_eq!((enabled == 1, next.is_some()), (repeats, repeats));
                    let cut = format!("cut-job:once:{run_id}");
                    let told = crate::spend_guard::waiting_notices(&pool).await.unwrap();
                    assert_eq!(told.iter().any(|(key, _)| *key == cut), !repeats);
                })
                .await;
        }
    }

    /// A one-time job that a limit, a stop or a busy lane kept from starting is not lost: it is
    /// tried again, and only a run that started ends it.
    #[tokio::test]
    async fn a_held_one_time_job_is_tried_again_until_it_expires() {
        let pool = crate::storage::memory().await.unwrap();
        let held = format!("{}limit", crate::supervisor::restricted::JOB_HELD);
        let soon = (Utc::now() + TimeDelta::minutes(1)).to_rfc3339();
        for (id, expression, payload) in [
            ("once", "once:2026-12-08T00:00:00Z", serde_json::json!({})),
            ("shot", "every 1h", serde_json::json!({"one_shot": true})),
            (
                "expiring",
                "once:2026-12-08T00:00:00Z",
                serde_json::json!({"expires_at": soon}),
            ),
        ] {
            sqlx::query(
                "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at)
                 VALUES(?, ?, ?, 1, '2026-12-08T00:00:00+00:00')",
            )
            .bind(id)
            .bind(expression)
            .bind(payload.to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
        let pinning = crate::cron_pin::Pinning::default();
        let claimed = claim_due_as(&pool, Utc::now(), std::process::id(), &pinning)
            .await
            .unwrap();
        assert_eq!(claimed.len(), 3);
        for job in &claimed {
            finish_run(&pool, &job.id, &job.run_id, false, Some(&held), "", None)
                .await
                .unwrap();
        }
        let left: Vec<(String, i64, Option<String>)> =
            sqlx::query_as("SELECT id, enabled, next_run_at FROM scheduled_jobs ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!((left[0].1, left[0].2.as_deref()), (0, None), "expired");
        assert!(left[1..].iter().all(|job| job.1 == 1 && job.2.is_some()));
        // The two that are tried again wait; that the third has no run any more is an event.
        let events = crate::spend_guard::waiting_notices(&pool).await.unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(events[0].0.starts_with("held-job:expiring:"), "{events:?}");
        let mut conn = pool.acquire().await.unwrap();
        let mut waiting = held_once_jobs(&mut conn).await.unwrap();
        waiting.sort_unstable();
        let expected = ["once", "shot"].map(|id| (id.to_owned(), "limit".to_owned()));
        assert_eq!(waiting, expected);
        drop(conn);

        let later = Utc::now() + SKIPPED_ONCE_RETRY + TimeDelta::seconds(1);
        let again = claim_due_as(&pool, later, std::process::id(), &pinning)
            .await
            .unwrap();
        assert_eq!(again.len(), 2);
        for job in &again {
            finish_run(&pool, &job.id, &job.run_id, true, None, "", None)
                .await
                .unwrap();
        }
        let enabled: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM scheduled_jobs WHERE enabled = 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(enabled, 0);
        let mut conn = pool.acquire().await.unwrap();
        assert!(held_once_jobs(&mut conn).await.unwrap().is_empty());
    }

    /// An edit keeps what the scheduler wrote about the last run: a held job that is moved to a
    /// later date waits for that date and is not told as held until it is held again.
    #[tokio::test]
    async fn a_held_one_time_job_moved_to_a_later_date_no_longer_waits() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at)
             VALUES('once', 'once:2026-12-08T00:00:00Z', '{}', 1, '2026-12-08T00:00:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let held = format!("{}limit", crate::supervisor::restricted::JOB_HELD);
        let pinning = crate::cron_pin::Pinning::default();
        let job = claim_due_as(&pool, Utc::now(), std::process::id(), &pinning)
            .await
            .unwrap()
            .remove(0);
        finish_run(&pool, &job.id, &job.run_id, false, Some(&held), "", None)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(held_once_jobs(&mut conn).await.unwrap().len(), 1);
        let later = (Utc::now() + TimeDelta::days(7)).to_rfc3339();
        sqlx::query("UPDATE scheduled_jobs SET expression = 'once:' || ?1, next_run_at = ?1")
            .bind(&later)
            .execute(&mut *conn)
            .await
            .unwrap();
        assert!(held_once_jobs(&mut conn).await.unwrap().is_empty());
    }

    /// Each computer runs its own jobs, also a standby, whose waits nobody else sees: it hands over
    /// one event a day. Whichever computer holds the bot in between, the owner reads it once.
    #[tokio::test]
    async fn a_one_time_job_held_on_a_standby_is_told_once() {
        use crate::spend_guard::{notice_sent, send_notices, waiting_notices};
        for told_as_holder in [false, true] {
            let pool = crate::storage::memory().await.unwrap();
            sqlx::query(
                "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at)
                 VALUES('once', 'once:2026-12-08T00:00:00Z', '{}', 1, '2026-12-08T00:00:00+00:00')",
            )
            .execute(&pool)
            .await
            .unwrap();
            let held = format!("{}limit", crate::supervisor::restricted::JOB_HELD);
            let pinning = crate::cron_pin::Pinning::default();
            let hold = async |holder: bool, tries: i32| {
                let at = Utc::now() + SKIPPED_ONCE_RETRY * tries + TimeDelta::minutes(tries.into());
                let due = claim_due_as(&pool, at, std::process::id(), &pinning).await;
                let job = due.unwrap().remove(0);
                let ended = finish_run(&pool, &job.id, &job.run_id, false, Some(&held), "", None);
                crate::holder::scope(std::sync::Arc::new(move || holder), ended)
                    .await
                    .unwrap();
            };
            let day = Utc::now().date_naive();
            hold(told_as_holder, 0).await;
            let events = waiting_notices(&pool).await.unwrap();
            assert_eq!(events.len(), usize::from(!told_as_holder), "{events:?}");
            if told_as_holder {
                assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1);
                sqlx::query("UPDATE chat_outbox SET delivered_at = 'x'")
                    .execute(&pool)
                    .await
                    .unwrap();
            } else {
                notice_sent(&pool, &events[0].0).await.unwrap();
            }
            hold(false, 1).await;
            // This computer holds the bot again, and the job still waits.
            let again = waiting_notices(&pool).await.unwrap();
            let sent = send_notices(&pool, "slack:C:U").await.unwrap();
            // Midnight may fall in between.
            if Utc::now().date_naive() == day {
                assert!(again.is_empty(), "{again:?}");
                assert_eq!(sent, 0, "{told_as_holder}");
            }
            let mut conn = pool.acquire().await.unwrap();
            assert_eq!(held_once_jobs(&mut conn).await.unwrap().len(), 1);
        }
    }

    /// A recurring job does not wait: its skipped run is an event, which stays after a later run.
    #[tokio::test]
    async fn a_skipped_run_of_a_recurring_job_stays_an_event() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at)
             VALUES('digest', 'every 10m', '{}', 1, '2026-12-08T00:00:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let held = format!("{}limit", crate::supervisor::restricted::JOB_HELD);
        let pinning = crate::cron_pin::Pinning::default();
        for (after, error) in [(0, Some(held.as_str())), (11, None)] {
            let at = Utc::now() + TimeDelta::minutes(after);
            let job = claim_due_as(&pool, at, std::process::id(), &pinning)
                .await
                .unwrap()
                .remove(0);
            let ok = error.is_none();
            finish_run(&pool, &job.id, &job.run_id, ok, error, "", None)
                .await
                .unwrap();
            let events = crate::spend_guard::waiting_notices(&pool).await.unwrap();
            assert_eq!(events.len(), 1, "{events:?}");
            let mut conn = pool.acquire().await.unwrap();
            assert!(held_once_jobs(&mut conn).await.unwrap().is_empty());
        }
    }
}
