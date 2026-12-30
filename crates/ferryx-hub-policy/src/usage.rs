//! omo-gateway's usage report (usage.rs): judge calls, fallbacks and caps from `judge_calls`,
//! inbox items collected against those that passed the prefilter. omo's `omon usage --since
//! Nm|Nh|Nd [--json]` is `GET /api/usage?since=..&json=1` on the hub, and the daily digest
//! carries yesterday's line.
pub use crate::archive::sha256_hex;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::SqlitePool;

use crate::error::{HubError, Result};

#[derive(Debug, Serialize, PartialEq)]
pub struct Report {
    pub judge_calls: i64,
    pub fallback_calls: i64,
    pub fallback_rate: f64,
    pub cap_reached: bool,
    pub inbox_collected: i64,
    pub inbox_passed: i64,
}

/// The owner-local calendar day of `at`, as `inbox_filter_stats.day` stores it.
fn owner_day(at: DateTime<Utc>) -> String {
    crate::locale::current().local_date(at).to_string()
}

/// Judge calls and omo fallbacks in `[since, until)`. Rows of the retained mhc supervisor engine
/// (`mhc_` kinds, recorded with `used_fallback = 1`) count as judge calls but never as omo
/// fallback calls.
pub async fn report(
    pool: &SqlitePool,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Report> {
    let (attempts, fallback_calls, capped): (i64, i64, i64) = sqlx::query_as(
        "SELECT COALESCE(sum(used_fallback=0 OR substr(kind,1,4)='mhc_'),0),
                COALESCE(sum(used_fallback=1 AND substr(kind,1,4)<>'mhc_'),0),
                COALESCE(sum(outcome LIKE 'capped:%'),0)
           FROM judge_calls
          WHERE julianday(created_at) >= julianday(?) AND julianday(created_at) < julianday(?)",
    )
    .bind(since.to_rfc3339())
    .bind(until.to_rfc3339())
    .fetch_one(pool)
    .await?;
    let judge_calls = attempts + fallback_calls;
    let inbox_passed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inbox_items
          WHERE julianday(collected_at) >= julianday(?) AND julianday(collected_at) < julianday(?)",
    )
    .bind(since.to_rfc3339())
    .bind(until.to_rfc3339())
    .fetch_one(pool)
    .await?;
    let dropped: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(count),0) FROM inbox_filter_stats WHERE day >= ? AND day <= ?",
    )
    .bind(owner_day(since))
    .bind(owner_day(until))
    .fetch_one(pool)
    .await?;
    Ok(Report {
        judge_calls,
        fallback_calls,
        fallback_rate: if judge_calls == 0 {
            0.0
        } else {
            fallback_calls as f64 / judge_calls as f64
        },
        cap_reached: capped > 0,
        inbox_collected: inbox_passed + dropped,
        inbox_passed,
    })
}

impl Report {
    pub fn digest_line(&self) -> String {
        let (calls, fallbacks, capped, collected, passed) = (
            self.judge_calls,
            self.fallback_calls,
            self.cap_reached,
            self.inbox_collected,
            self.inbox_passed,
        );
        if crate::locale::current().is_korean() {
            format!(
                "어제: jev {calls}회(폴백 {fallbacks}, 상한 도달 {capped}), 인박스 수집 {collected}건 중 필터 통과 {passed}건"
            )
        } else {
            format!(
                "Yesterday: jev {calls} calls ({fallbacks} fallbacks, cap reached {capped}), inbox collected {collected}, {passed} passed the filter"
            )
        }
    }
}

/// omo `usage::render`: `since` is a positive Nm, Nh or Nd.
pub async fn render(
    pool: &SqlitePool,
    since: &str,
    json: bool,
    now: DateTime<Utc>,
) -> Result<String> {
    let start = since_start(since, now)?;
    let report = report(pool, start, now).await?;
    if json {
        serde_json::to_string(&report).map_err(|error| HubError::message(error.to_string()))
    } else {
        Ok(format!(
            "jev: {} calls, {} fallbacks, rate {:.3}, cap reached {}",
            report.judge_calls, report.fallback_calls, report.fallback_rate, report.cap_reached
        ))
    }
}

/// The supervisor engine calls of the last `since` (Nm, Nh, Nd), as [`supervisor_calls`].
pub async fn render_supervisor_calls(
    pool: &SqlitePool,
    since: &str,
    now: DateTime<Utc>,
) -> Result<serde_json::Value> {
    let start = since_start(since, now)?;
    supervisor_calls(pool, start, now + chrono::Duration::seconds(1)).await
}

fn since_start(since: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let seconds = match since.chars().last() {
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 86_400,
        _ => return Err(HubError::message("--since requires positive Nm, Nh or Nd")),
    };
    let duration = since[..since.len() - 1]
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(seconds))
        .and_then(chrono::Duration::try_seconds)
        .ok_or_else(|| HubError::message("invalid --since duration"))?;
    now.checked_sub_signed(duration)
        .ok_or_else(|| HubError::message("--since out of range"))
}

/// omo `usage::yesterday`: the owner's previous local day, for the digest.
pub async fn yesterday(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Report> {
    let locale = crate::locale::current();
    let day = locale.local_date(now);
    let previous = day
        .pred_opt()
        .ok_or_else(|| HubError::message("invalid previous day"))?;
    let end = locale.day_start(day);
    let mut report = report(pool, locale.day_start(previous), end).await?;
    let dropped: i64 =
        sqlx::query_scalar("SELECT COALESCE(sum(count),0) FROM inbox_filter_stats WHERE day = ?")
            .bind(previous.to_string())
            .fetch_one(pool)
            .await?;
    report.inbox_collected = report.inbox_passed + dropped;
    Ok(report)
}

/// Separates a supervisor prompt's stable instruction prefix from its per-call delta payload.
/// Everything before the marker is identical across goals and calls of one purpose (so the
/// provider can reuse its cached prefix); everything after it is this call's data.
pub const DELTA_MARKER: &str = "\n<ferryx-delta>\n";

/// Splits `prompt` at [`DELTA_MARKER`]: `(prefix, delta)`. `None` when the prompt has none.
pub fn split_prompt(prompt: &str) -> Option<(&str, &str)> {
    prompt.split_once(DELTA_MARKER)
}

/// `prefix + DELTA_MARKER + delta`.
pub fn with_delta(prefix: &str, delta: &str) -> String {
    format!("{prefix}{DELTA_MARKER}{delta}")
}

/// Why a supervisor engine call happens. Set by the caller around the call with [`with_cause`]
/// (a wake turn, a goal pass, a conversation, an owner ingest); a call nobody attributed is
/// recorded as `unattributed`, never dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallCause {
    pub cause: String,
    pub purpose: Option<String>,
    pub goal_id: Option<String>,
    pub goal_revision: Option<i64>,
    pub wake_turn_id: Option<i64>,
    /// Event ids merged into this call (a wake batch), or the owner source id.
    pub merged_event_ids: Vec<String>,
}

impl CallCause {
    pub fn new(cause: impl Into<String>) -> Self {
        Self {
            cause: cause.into(),
            ..Self::default()
        }
    }

    pub fn goal(mut self, goal_id: &str, revision: Option<i64>) -> Self {
        self.goal_id = Some(goal_id.to_owned());
        self.goal_revision = revision;
        self
    }

    pub fn events(mut self, ids: impl IntoIterator<Item = String>) -> Self {
        self.merged_event_ids = ids.into_iter().collect();
        self
    }
}

tokio::task_local! {
    static CALL_CAUSE: CallCause;
}

/// Runs `future` with `cause` as the attribution of every supervisor engine call it makes.
pub async fn with_cause<F: std::future::Future>(cause: CallCause, future: F) -> F::Output {
    CALL_CAUSE.scope(cause, future).await
}

/// Runs `future` under the current cause with `purpose` set. A judge call no caller attributed
/// is attributed to its purpose (`judge:<purpose>`), never left unattributed.
pub async fn with_purpose<F: std::future::Future>(purpose: &str, future: F) -> F::Output {
    let mut cause = current_cause().unwrap_or_else(|| CallCause::new(format!("judge:{purpose}")));
    cause.purpose = Some(purpose.to_owned());
    CALL_CAUSE.scope(cause, future).await
}

/// The cause of the calling task, if one was set.
pub fn current_cause() -> Option<CallCause> {
    CALL_CAUSE.try_with(Clone::clone).ok()
}

tokio::task_local! {
    static CALL_ROLE: &'static str;
}

/// Runs `future` with `role` as the role of the one-shot core calls it makes.
pub async fn with_role<F: std::future::Future>(role: &'static str, future: F) -> F::Output {
    CALL_ROLE.scope(role, future).await
}

/// The role the calling task set for its one-shot core calls.
pub fn current_role() -> Option<&'static str> {
    CALL_ROLE.try_with(|role| *role).ok()
}

/// Cause of a call no caller attributed.
pub const UNATTRIBUTED: &str = "unattributed";

/// Token counts of one call. `None` is unknown: the harness did not report it. Never summed as
/// zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    /// The run's whole usage, which is all a harness reports of a core call.
    pub total: Option<u64>,
}

/// One core call as recorded in `supervisor_model_calls`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCall {
    pub cause: CallCause,
    pub role: String,
    pub prompt_bytes: usize,
    pub prefix_sha256: Option<String>,
    pub prefix_bytes: Option<usize>,
    pub delta_bytes: Option<usize>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub usage: TokenUsage,
    /// `ok`, `failed`, `timeout` or `cancelled`.
    pub outcome: String,
    /// Why a failed call failed, as a short safe text the owner may read.
    pub error: Option<String>,
    pub ms: u64,
}

impl ModelCall {
    /// A call of `role` with `prompt`, attributed to the calling task's cause.
    pub fn start(role: &str, prompt: &str, cause: Option<CallCause>) -> Self {
        let split = split_prompt(prompt);
        Self {
            cause: cause.unwrap_or_else(|| CallCause::new(UNATTRIBUTED)),
            role: role.to_owned(),
            prompt_bytes: prompt.len(),
            prefix_sha256: split.map(|(prefix, _)| sha256_hex(prefix)),
            prefix_bytes: split.map(|(prefix, _)| prefix.len()),
            delta_bytes: split.map(|(_, delta)| delta.len()),
            provider: None,
            model: None,
            usage: TokenUsage::default(),
            outcome: String::new(),
            error: None,
            ms: 0,
        }
    }
}

fn to_i64(value: Option<u64>) -> Option<i64> {
    value.map(|value| i64::try_from(value).unwrap_or(i64::MAX))
}

fn positive_i64(value: Option<u64>) -> Option<i64> {
    value
        .filter(|&value| value > 0)
        .map(|value| i64::try_from(value).unwrap_or(i64::MAX))
}

/// Persists one supervisor engine call and observes its role's health against `roles`, the
/// observations of the hub generation that records it.
pub async fn record_call(
    pool: &SqlitePool,
    roles: &crate::supervisor::role_health::RoleObservations,
    call: &ModelCall,
) -> Result<()> {
    let merged = serde_json::to_string(&call.cause.merged_event_ids)
        .map_err(|error| HubError::message(error.to_string()))?;
    let size = |value: usize| i64::try_from(value).unwrap_or(i64::MAX);
    sqlx::query(
        "INSERT INTO supervisor_model_calls(cause, purpose, role, goal_id, goal_revision,
            wake_turn_id, merged_event_ids, prefix_sha256, prefix_bytes, delta_bytes, prompt_bytes,
            provider, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
            outcome, ms, created_at, total_tokens, error)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&call.cause.cause)
    .bind(&call.cause.purpose)
    .bind(&call.role)
    .bind(&call.cause.goal_id)
    .bind(call.cause.goal_revision)
    .bind(call.cause.wake_turn_id)
    .bind(merged)
    .bind(&call.prefix_sha256)
    .bind(call.prefix_bytes.map(size))
    .bind(call.delta_bytes.map(size))
    .bind(size(call.prompt_bytes))
    .bind(&call.provider)
    .bind(&call.model)
    .bind(positive_i64(call.usage.input))
    .bind(positive_i64(call.usage.output))
    .bind(positive_i64(call.usage.cache_read))
    .bind(positive_i64(call.usage.cache_write))
    .bind(&call.outcome)
    .bind(i64::try_from(call.ms).unwrap_or(i64::MAX))
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(to_i64(call.usage.total))
    .bind(&call.error)
    .execute(pool)
    .await?;
    // A role entering or leaving model failure is logged once; entering it wakes the owner alert
    // loop, which tells the owner (`role_health::alert_owner`).
    crate::supervisor::role_health::observe(pool, roles, &call.role).await;
    Ok(())
}

/// Supervisor engine calls in `[since, until)`, newest last, each with its cause, prefix hash
/// and usage. Unknown counts are `null`; the totals count only known values and say how many
/// calls left each unknown.
pub async fn supervisor_calls(
    pool: &SqlitePool,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<serde_json::Value> {
    use sqlx::Row as _;
    let rows = sqlx::query(
        "SELECT id, cause, purpose, role, goal_id, goal_revision, wake_turn_id, merged_event_ids,
                prefix_sha256, prefix_bytes, delta_bytes, prompt_bytes, provider, model,
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, outcome, ms,
                created_at, total_tokens
           FROM supervisor_model_calls
          WHERE julianday(created_at) >= julianday(?) AND julianday(created_at) < julianday(?)
          ORDER BY id",
    )
    .bind(since.to_rfc3339())
    .bind(until.to_rfc3339())
    .fetch_all(pool)
    .await?;
    let mut known = [0i64; 4];
    let mut unknown = [0i64; 4];
    let mut calls = Vec::with_capacity(rows.len());
    for row in &rows {
        let tokens: [Option<i64>; 4] = [
            row.try_get(14)?,
            row.try_get(15)?,
            row.try_get(16)?,
            row.try_get(17)?,
        ];
        for (index, value) in tokens.into_iter().enumerate() {
            match value {
                Some(value) => known[index] += value,
                None => unknown[index] += 1,
            }
        }
        let merged: String = row.try_get(7)?;
        calls.push(serde_json::json!({
            "id": row.try_get::<i64, _>(0)?,
            "cause": row.try_get::<String, _>(1)?,
            "purpose": row.try_get::<Option<String>, _>(2)?,
            "role": row.try_get::<String, _>(3)?,
            "goalId": row.try_get::<Option<String>, _>(4)?,
            "goalRevision": row.try_get::<Option<i64>, _>(5)?,
            "wakeTurnId": row.try_get::<Option<i64>, _>(6)?,
            "mergedEventIds": serde_json::from_str::<serde_json::Value>(&merged).unwrap_or(serde_json::Value::Null),
            "prefixSha256": row.try_get::<Option<String>, _>(8)?,
            "prefixBytes": row.try_get::<Option<i64>, _>(9)?,
            "deltaBytes": row.try_get::<Option<i64>, _>(10)?,
            "promptBytes": row.try_get::<i64, _>(11)?,
            "provider": row.try_get::<Option<String>, _>(12)?,
            "model": row.try_get::<Option<String>, _>(13)?,
            "usage": {"input": tokens[0], "output": tokens[1], "cacheRead": tokens[2], "cacheWrite": tokens[3], "total": row.try_get::<Option<i64>, _>(21)?},
            "outcome": row.try_get::<String, _>(18)?,
            "ms": row.try_get::<i64, _>(19)?,
            "createdAt": row.try_get::<String, _>(20)?,
        }));
    }
    let field =
        |index: usize| serde_json::json!({"known": known[index], "callsUnknown": unknown[index]});
    Ok(serde_json::json!({
        "calls": calls,
        "totals": {"input": field(0), "output": field(1), "cacheRead": field(2), "cacheWrite": field(3)},
    }))
}

/// Call cause of a digest turn, so its cost is attributable in `supervisor_model_calls`.
pub const DIGEST_CAUSE: &str = "owner_memory_digest";

/// The cause of a kibitzer turn.
pub const KIBITZER_CAUSE: &str = "kibitzer";
