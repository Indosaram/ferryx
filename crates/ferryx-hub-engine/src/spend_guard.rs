//! Code-level spend refusal, offer fencing and model-pin enforcement (T5).
//!
//! The hub never buys credit, resets a quota, enables overage or switches account, provider or
//! model on a harness's offer. Every agent run the core or a queue starts asks [`hold`] and
//! [`model_for`] first. A question offering to spend ends the run; three offers on a harness inside
//! ten minutes fence it. A run that fails with a provider overage fences the harness, and an
//! exhausted quota blocks the lane (or, without one, fences the harness). A lane's block ends with
//! a later run or check of its goal that succeeds, or with the owner's `resume` on any computer.
//! The owner's `resume` lifts the harness fences known where he says it, on whichever computer they
//! stand ([`crate::supervisor::owner_decision`]); a take-over keeps the others ([`carry_fences`]).
//! The owner is told of what never happens, a skipped run or a message without an answer, as an
//! event, kept until it is delivered; those a standby keeps go to the holder ([`take_notice`]).
//! What merely waits the holder tells as long as it does ([`waits`]); a standby hands over the jobs
//! it holds as events ([`tell_job_held`]).
//!
//! Every decision is pure or a small idempotent database write; nothing here calls a model.
use std::sync::OnceLock;

use regex::Regex;
use serde::Serialize;
use sqlx::SqlitePool;
use thiserror::Error;

use crate::error::{HubError, Result};
use crate::storage::WriteTx;
use crate::supervisor::owner_commands::{announce_stop_change, stop_changes};
use crate::supervisor::owner_decision::{self, OwnerDecision};
use crate::supervisor::run_queue::RUN_HELD;
use crate::supervisor::usage_limits::STOPPED;

/// Offers counted toward a session fence within this window.
pub const FENCE_WINDOW_MS: i64 = 10 * 60 * 1000;
/// Offers in the window that fence the session.
pub const FENCE_THRESHOLD: i64 = 3;
/// Event kind of the single lead notice for a quota-blocked lane.
pub const QUOTA_NOTICE_EVENT: &str = "spend_quota_blocked";

/// Exactly what the hub refuses to do, whatever an engine or a worker asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    QuotaReset,
    CreditPurchase,
    OverageEnable,
    AccountSwitch,
    ProviderSwitch,
    ModelSwitch,
}

impl Refusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QuotaReset => "quota_reset",
            Self::CreditPurchase => "credit_purchase",
            Self::OverageEnable => "overage_enable",
            Self::AccountSwitch => "account_switch",
            Self::ProviderSwitch => "provider_switch",
            Self::ModelSwitch => "model_switch",
        }
    }

    /// Machine code of a typed refusal; also the value persisted for an observed offer.
    pub fn code(self) -> &'static str {
        match self {
            Self::QuotaReset => "SPEND_QUOTA_RESET_REFUSED",
            Self::CreditPurchase => "SPEND_CREDIT_PURCHASE_REFUSED",
            Self::OverageEnable => "SPEND_OVERAGE_REFUSED",
            Self::AccountSwitch => "SPEND_ACCOUNT_SWITCH_REFUSED",
            Self::ProviderSwitch => "SPEND_PROVIDER_SWITCH_REFUSED",
            Self::ModelSwitch => "SPEND_MODEL_SWITCH_REFUSED",
        }
    }

    /// What a caller may be told: a refusal, not an offer to ask a person to approve it.
    pub fn message(self) -> &'static str {
        match self {
            Self::QuotaReset => "quota reset is refused in code; no automatic purchase or reset",
            Self::CreditPurchase => "credit purchase is refused in code; no automatic purchase",
            Self::OverageEnable => "overage is refused in code; no automatic billing change",
            Self::AccountSwitch => "account switching is refused in code; the configured account stays",
            Self::ProviderSwitch => "provider switching is refused in code; only mhc's configured fallback chain may be used",
            Self::ModelSwitch => "model switching is refused in code; only mhc's configured fallback chain may be used",
        }
    }
}

/// A typed refusal error. `code` is stable for callers; `message` never contains secrets.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{code}: {message}")]
pub struct RefusalError {
    pub code: &'static str,
    pub message: &'static str,
}

impl RefusalError {
    pub fn of(refusal: Refusal) -> Self {
        Self {
            code: refusal.code(),
            message: refusal.message(),
        }
    }
}

/// Whether the turn may proceed after checking a fence. A fenced session is a hard stop, not a
/// pause with a later retry: the next request is refused before it reaches the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    Allow,
    Fenced { reason: &'static str },
}

impl Guard {
    pub fn allow(self) -> bool {
        matches!(self, Self::Allow)
    }
}

/// What the hub sends back to the engine for an offer: cancelled, never accepted.
pub fn cancel_reply(id: Option<&serde_json::Value>) -> serde_json::Value {
    serde_json::json!({"type": "extension_ui_response", "id": id.cloned().unwrap_or(serde_json::Value::Null), "cancelled": true})
}

/// Classifies an mhc dialog or event into the refusal it offers, if any. Read-only.
pub fn classify(value: &serde_json::Value) -> Option<Refusal> {
    let kind = value.get("type").and_then(serde_json::Value::as_str)?;
    let text = value
        .get("title")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
        + "\n"
        + value
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
        + "\n"
        + value
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
        + "\n"
        + value
            .get("method")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
        + "\n"
        + value
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
        + "\n"
        + value
            .get("body")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
    if kind == "extension_ui_request" || kind == "dialog" || kind == "spend_offer" {
        return classify_text(&text);
    }
    None
}

fn classify_text(text: &str) -> Option<Refusal> {
    let lower = text.to_ascii_lowercase();
    const KINDS: [(Refusal, &[&str]); 6] = [
        (
            Refusal::QuotaReset,
            &[
                "reset quota",
                "quota reset",
                "reset your quota",
                "reset usage limit",
                "increase quota",
            ],
        ),
        (
            Refusal::CreditPurchase,
            &[
                "buy credit",
                "credit purchase",
                "purchase credit",
                "add credit",
                "top up",
                "top-up",
            ],
        ),
        (
            Refusal::OverageEnable,
            &[
                "enable overage",
                "overage billing",
                "pay as you go",
                "allow overage",
                "enable billing",
            ],
        ),
        (
            Refusal::AccountSwitch,
            &[
                "switch account",
                "change account",
                "choose account",
                "sign in with another account",
            ],
        ),
        (
            Refusal::ProviderSwitch,
            &["switch provider", "change provider", "choose provider"],
        ),
        (
            Refusal::ModelSwitch,
            &[
                "switch model",
                "change model",
                "choose model",
                "select model",
            ],
        ),
    ];
    for (kind, needles) in KINDS {
        if needles.iter().any(|needle| lower.contains(needle)) {
            return Some(kind);
        }
    }
    None
}

/// True when the provider signalled that the account is in overage billing. Only an explicit
/// signal fences: a merely low balance or a rate limit is not overage.
pub fn is_overage_signal(value: &serde_json::Value) -> bool {
    let kind = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if kind != "overage" && kind != "billing_overage" && kind != "provider_overage" {
        return false;
    }
    let text = value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let lower = text.to_ascii_lowercase();
    lower.contains("overage") || lower.contains("extra usage") || lower.contains("pay as you go")
}

/// Pure fence decision from offers already recorded for a session. `now` and the offer times are
/// epoch milliseconds; `None` is an unbounded clock for tests that only care about order.
pub fn fence_after(offers: &[i64], now: Option<i64>) -> bool {
    let count = match now {
        Some(now) => offers
            .iter()
            .filter(|at| **at <= now && now - **at < FENCE_WINDOW_MS)
            .count(),
        None => offers.len(),
    };
    count >= FENCE_THRESHOLD as usize
}

/// Refuse a spend action in code before any request is sent.
pub fn refuse(refusal: Refusal) -> std::result::Result<(), RefusalError> {
    Err(RefusalError::of(refusal))
}

/// A spend offer's stable identity: the same dialog replayed is one offer, not another chance to
/// reach the threshold.
pub fn offer_id(value: &serde_json::Value) -> Option<String> {
    let root =
        if value.get("type").and_then(serde_json::Value::as_str) == Some("extension_ui_request") {
            value.get("data").unwrap_or(value)
        } else {
            value
        };
    root.get("id")
        .or_else(|| root.get("requestId"))
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
        .map(|id| format!("{}:{id}", classify(value).map_or("other", Refusal::as_str)))
}

pub fn account_fallback_chain(provider: &str, daemon_chain: &[String]) -> Vec<String> {
    let provider: String = provider
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    match crate::hub_env::var(&format!("FERRYX_HUB_ACCOUNT_CHAIN_{provider}")) {
        Ok(raw) => raw
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect(),
        Err(_) => daemon_chain.to_vec(),
    }
}

pub fn in_account_chain(provider: &str, candidate_account: &str, daemon_chain: &[String]) -> bool {
    !candidate_account.is_empty()
        && account_fallback_chain(provider, daemon_chain)
            .iter()
            .any(|id| id == candidate_account)
}

/// Human authority applies only to account selection, never billing or model policy.
pub fn authorize_account_switch(
    provider: &str,
    candidate_account: &str,
    daemon_chain: &[String],
    is_manual_human_launch: bool,
) -> std::result::Result<(), Refusal> {
    if is_manual_human_launch || in_account_chain(provider, candidate_account, daemon_chain) {
        Ok(())
    } else {
        Err(Refusal::AccountSwitch)
    }
}

pub const DEFAULT_SUMMARY_DAILY_CAP_MICROUSD: i64 = 1_000_000;

#[derive(Debug, Error)]
pub enum SummaryBudgetError {
    #[error("summary model pricing is unknown")]
    UnknownModelPricing,
    #[error("summary daily cap exceeded")]
    DailyCapExceeded,
    #[error("judge remaining budget exceeded")]
    JudgeCapExceeded,
    #[error("summary cost must be nonnegative and fit in microdollars")]
    InvalidCost,
    #[error("summary reservation is missing, finalized, or smaller than the settlement")]
    InvalidReservation,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub fn summary_daily_cap_microusd() -> i64 {
    crate::hub_env::var("FERRYX_SUMMARY_DAILY_CAP_MICROUSD")
        .ok()
        .map(|raw| raw.parse::<i64>().ok().filter(|cap| *cap >= 0).unwrap_or(0))
        .unwrap_or(DEFAULT_SUMMARY_DAILY_CAP_MICROUSD)
}

pub fn estimate_summary_cost_microusd(
    model_id: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> std::result::Result<i64, SummaryBudgetError> {
    // Uncached USD per million tokens: https://developers.openai.com/api/docs/models/gpt-4o-mini
    let (input_rate, output_rate): (u128, u128) = match model_id {
        "openai/gpt-4o-mini" | "openai/gpt-4o-mini-2024-07-18" => (150_000, 600_000),
        _ => return Err(SummaryBudgetError::UnknownModelPricing),
    };
    let numerator = u128::from(input_tokens) * input_rate + u128::from(output_tokens) * output_rate;
    i64::try_from(numerator.div_ceil(1_000_000)).map_err(|_| SummaryBudgetError::InvalidCost)
}

/// Supply Judge's remaining daily allowance after settled spend, before subtracting
/// outstanding summary reservations; those are subtracted atomically here.
pub async fn reserve_summary_budget(
    pool: &SqlitePool,
    reservation_id: &str,
    utc_day: &str,
    session_id: &str,
    estimated_microusd: i64,
    now_ms: i64,
    judge_remaining_microusd: Option<i64>,
) -> std::result::Result<(), SummaryBudgetError> {
    if estimated_microusd < 0 {
        return Err(SummaryBudgetError::InvalidCost);
    }
    let mut tx = pool.begin_write().await?;
    let (spent, outstanding): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(CASE status WHEN 'reserved' THEN reserved_microusd
                   WHEN 'settled' THEN settled_microusd ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'reserved' THEN reserved_microusd ELSE 0 END), 0)
         FROM summary_spend_ledger WHERE utc_day = ?",
    )
    .bind(utc_day)
    .fetch_one(&mut *tx)
    .await?;
    if spent
        .checked_add(estimated_microusd)
        .is_none_or(|total| total > summary_daily_cap_microusd())
    {
        tx.rollback().await?;
        return Err(SummaryBudgetError::DailyCapExceeded);
    }
    if judge_remaining_microusd.is_some_and(|remaining| {
        outstanding
            .checked_add(estimated_microusd)
            .is_none_or(|total| total > remaining)
    }) {
        tx.rollback().await?;
        return Err(SummaryBudgetError::JudgeCapExceeded);
    }
    sqlx::query(
        "INSERT INTO summary_spend_ledger
        (reservation_id, utc_day, session_id, reserved_microusd, status, created_at_ms)
        VALUES (?, ?, ?, ?, 'reserved', ?)",
    )
    .bind(reservation_id)
    .bind(utc_day)
    .bind(session_id)
    .bind(estimated_microusd)
    .bind(now_ms)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Settlement cannot raise the authorized cost; reserve an upper bound before dispatch.
pub async fn settle_summary_budget(
    pool: &SqlitePool,
    reservation_id: &str,
    actual_microusd: i64,
) -> std::result::Result<(), SummaryBudgetError> {
    if actual_microusd < 0 {
        return Err(SummaryBudgetError::InvalidCost);
    }
    let changed = sqlx::query(
        "UPDATE summary_spend_ledger
        SET settled_microusd = ?, status = 'settled'
        WHERE reservation_id = ? AND status = 'reserved' AND reserved_microusd >= ?",
    )
    .bind(actual_microusd)
    .bind(reservation_id)
    .bind(actual_microusd)
    .execute(pool)
    .await?
    .rows_affected();
    if changed != 1 {
        return Err(SummaryBudgetError::InvalidReservation);
    }
    Ok(())
}

pub async fn release_summary_budget(
    pool: &SqlitePool,
    reservation_id: &str,
) -> std::result::Result<(), SummaryBudgetError> {
    sqlx::query(
        "UPDATE summary_spend_ledger SET status = 'released'
        WHERE reservation_id = ? AND status = 'reserved'",
    )
    .bind(reservation_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Records an offer and returns whether this offer fenced the session, which one more on a
/// fenced session does not. Uses one write
/// transaction and `INSERT OR IGNORE`, so a replay or two processes recording the same event
/// cannot double-count.
pub async fn record_offer(
    pool: &SqlitePool,
    session: &str,
    refusal: Refusal,
    id: Option<&str>,
    detail: &str,
    now_ms: i64,
) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
    let inserted =
        if let Some(id) = id {
            sqlx::query(
            "INSERT INTO spend_guard_offers(session_key, kind, detail, observed_at_ms, offer_id)
             VALUES(?,?,?,?,?) ON CONFLICT(session_key, offer_id) DO NOTHING",
        )
        .bind(session).bind(refusal.as_str()).bind(detail).bind(now_ms).bind(id)
        .execute(&mut *tx).await?
        .rows_affected()
        } else {
            sqlx::query(
                "INSERT INTO spend_guard_offers(session_key, kind, detail, observed_at_ms)
             VALUES(?,?,?,?)",
            )
            .bind(session)
            .bind(refusal.as_str())
            .bind(detail)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?
            .rows_affected()
        };
    if inserted == 0 {
        tx.commit().await?;
        return Ok(false);
    }
    let times: Vec<i64> = sqlx::query_scalar(
        "SELECT observed_at_ms FROM spend_guard_offers WHERE session_key = ?
          AND observed_at_ms <= ? AND observed_at_ms > ? ORDER BY observed_at_ms, id",
    )
    .bind(session)
    .bind(now_ms)
    .bind(now_ms - FENCE_WINDOW_MS)
    .fetch_all(&mut *tx)
    .await?;
    let fenced = !is_fenced(&mut tx, session).await? && fence_after(&times, Some(now_ms));
    let reason = if fenced { refusal.as_str() } else { "" };
    sqlx::query(
        "INSERT INTO spend_guard_sessions(session_key, fenced, reason, updated_at_ms)
         VALUES(?,?,?,?) ON CONFLICT(session_key) DO UPDATE SET
           fenced = CASE WHEN excluded.fenced = 1 THEN 1 ELSE spend_guard_sessions.fenced END,
           reason = CASE WHEN excluded.fenced = 1 THEN excluded.reason ELSE spend_guard_sessions.reason END,
           fence_count = spend_guard_sessions.fence_count + excluded.fenced,
           updated_at_ms = excluded.updated_at_ms",
    )
    .bind(session).bind(fenced as i64).bind(reason).bind(now_ms)
    .execute(&mut *tx).await?;
    let told = fenced && tell_fenced(&mut tx, session, reason).await?;
    tx.commit().await?;
    if told {
        announce_fence();
    }
    Ok(fenced)
}

async fn is_fenced(conn: &mut sqlx::SqliteConnection, session: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM spend_guard_sessions WHERE session_key = ? AND fenced = 1)",
    )
    .bind(session)
    .fetch_one(conn)
    .await?)
}

/// Fences a session before the next provider request and returns whether it was not fenced yet.
/// Idempotent: a second overage signal keeps the first reason.
pub async fn fence_overage(
    pool: &SqlitePool,
    session: &str,
    reason: &str,
    now_ms: i64,
) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
    let new = !is_fenced(&mut tx, session).await?;
    sqlx::query(
        "INSERT INTO spend_guard_sessions(session_key, fenced, reason, overage, updated_at_ms)
         VALUES(?,1,?,1,?) ON CONFLICT(session_key) DO UPDATE SET fenced = 1, overage = 1,
           reason = CASE WHEN spend_guard_sessions.fenced = 1 THEN spend_guard_sessions.reason ELSE excluded.reason END,
           fence_count = spend_guard_sessions.fence_count + (1 - spend_guard_sessions.fenced),
           updated_at_ms = excluded.updated_at_ms",
    )
    .bind(session).bind(reason).bind(now_ms)
    .execute(&mut *tx).await?;
    let told = new && tell_fenced(&mut tx, session, reason).await?;
    tx.commit().await?;
    if told {
        announce_fence();
    }
    Ok(new)
}

/// Checks a session before a provider request. Both an overage fence and an offer fence stop the
/// request; error while reading counts as fenced, so a store failure never buys spend.
pub async fn guard_request(pool: &SqlitePool, session: &str) -> Guard {
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT fenced, reason FROM spend_guard_sessions WHERE session_key = ?")
            .bind(session)
            .fetch_optional(pool)
            .await
            .unwrap_or(Some((1, "unreadable".to_owned())));
    match row {
        Some((1, reason)) => Guard::Fenced {
            reason: leak(&reason),
        },
        _ => Guard::Allow,
    }
}

/// Leaks the static reason strings only; unknown text is replaced so no account detail escapes.
fn leak(reason: &str) -> &'static str {
    match reason {
        "overage" => "provider overage fence",
        "quota_blocked" => "provider quota exhausted",
        "quota_reset" => "quota reset offer fence",
        "credit_purchase" => "credit purchase offer fence",
        "overage_enable" => "overage enable offer fence",
        "account_switch" => "account switch offer fence",
        "provider_switch" => "provider switch offer fence",
        "model_switch" => "model switch offer fence",
        _ => "spend offer fence",
    }
}

/// True when the provider says the quota is fully exhausted, not merely rate-limited.
pub fn is_quota_exhausted(value: &serde_json::Value) -> bool {
    let text = value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let lower = text.to_ascii_lowercase();
    [
        "quota",
        "usage limit",
        "429",
        "credit balance",
        "resource_exhausted",
    ]
    .iter()
    .any(|sign| lower.contains(sign))
}

/// Marks a lane's quota block idempotently. The first call counts one notice for the lane; later
/// calls do not. Returns `true` only when the notice is due.
pub async fn mark_quota_blocked(
    pool: &SqlitePool,
    lane: &str,
    detail: &str,
    now_ms: i64,
) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
    sqlx::query("UPDATE lanes SET quota_blocked = 1 WHERE key = ?")
        .bind(lane)
        .execute(&mut *tx)
        .await?;
    crate::lanes::oversight::stop_clocks_in(&mut tx, lane, now_ms).await?;
    let session: Option<String> =
        sqlx::query_scalar("SELECT lead_session_key FROM lanes WHERE key = ?")
            .bind(lane)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(session) = session else {
        tx.commit().await?;
        return Ok(false);
    };
    sqlx::query(
        "INSERT INTO spend_guard_sessions(session_key, quota_blocked, updated_at_ms)
         VALUES(?,1,?) ON CONFLICT(session_key) DO UPDATE SET quota_blocked = 1,
           updated_at_ms = excluded.updated_at_ms",
    )
    .bind(&session)
    .bind(now_ms)
    .execute(&mut *tx)
    .await?;
    let changed = sqlx::query(
        "UPDATE spend_guard_sessions SET notice_count = notice_count + 1
          WHERE session_key = ? AND notice_count = 0",
    )
    .bind(&session)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 1 {
        sqlx::query(
            "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at)
             VALUES(?,?,?,?,?)",
        )
        .bind(lane).bind(&session).bind(QUOTA_NOTICE_EVENT)
        .bind(format!("Lane {lane}: provider quota is exhausted ({detail}). Reminders are stopped; no spend or retry was attempted."))
        .bind(crate::storage::now_rfc3339())
        .execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(changed == 1)
}

/// Lifts the quota block of the lane of `goal_id` after a run or check of it succeeded. When a
/// harness met a limit first in the same call (`met_limit`), it will at the next one too, so the
/// lead is not told of that again.
pub async fn observe_success(pool: &SqlitePool, goal_id: &str, met_limit: bool) -> Result<()> {
    let Some(lane) = lane_of_goal(pool, goal_id).await? else {
        return Ok(());
    };
    // Most runs find no block and take no write lock.
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lanes l
           LEFT JOIN spend_guard_sessions s ON s.session_key = l.lead_session_key
          WHERE l.key = ? AND (l.quota_blocked = 1 OR s.quota_blocked = 1))",
    )
    .bind(&lane)
    .fetch_one(pool)
    .await?;
    if !blocked {
        return Ok(());
    }
    let mut tx = pool.begin_write().await?;
    sqlx::query("UPDATE lanes SET quota_blocked = 0 WHERE key = ?")
        .bind(&lane)
        .execute(&mut *tx)
        .await?;
    if !met_limit {
        // The lead's other lanes share its notice.
        sqlx::query(
            "UPDATE spend_guard_sessions SET quota_blocked = 0, notice_count = 0
              WHERE session_key = (SELECT lead_session_key FROM lanes WHERE key = ?)
                AND NOT EXISTS(SELECT 1 FROM lanes l
                     WHERE l.lead_session_key = spend_guard_sessions.session_key
                       AND l.quota_blocked = 1)",
        )
        .bind(&lane)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Whether the quota of any lane is blocked.
pub async fn any_lane_quota_blocked(db: impl sqlx::SqliteExecutor<'_>) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM main.lanes WHERE quota_blocked = 1)")
            .fetch_one(db)
            .await?,
    )
}

/// Lifts the quota block of every lane for the owner's "resume". The next block is told again.
pub async fn lift_quota_blocks(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    sqlx::query("UPDATE main.lanes SET quota_blocked = 0 WHERE quota_blocked = 1")
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "UPDATE main.spend_guard_sessions SET quota_blocked = 0, notice_count = 0
          WHERE quota_blocked = 1",
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// True when a lane's quota is blocked (a missing row is unblocked).
pub async fn lane_quota_blocked(pool: &SqlitePool, lane: &str) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT quota_blocked FROM lanes WHERE key = ?")
        .bind(lane)
        .fetch_optional(pool)
        .await
        .unwrap_or(Some(0))
        .unwrap_or(0)
        != 0
}

/// True when a session's quota is blocked (a missing row is unblocked).
pub async fn session_quota_blocked(pool: &SqlitePool, session: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT quota_blocked FROM spend_guard_sessions WHERE session_key = ?",
    )
    .bind(session)
    .fetch_optional(pool)
    .await
    .unwrap_or(Some(0))
    .unwrap_or(0)
        != 0
}

/// The lane that owns a supervisor goal, if one was attributed to this turn.
pub async fn lane_of_goal(pool: &SqlitePool, goal: &str) -> Result<Option<String>> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT lane_key FROM supervisor_goals WHERE goal_id = ?")
            .bind(goal)
            .fetch_optional(pool)
            .await?;
    Ok(row)
}

/// The lane's pinned model, if the owner set one.
pub async fn pinned_model(pool: &SqlitePool, lane: &str) -> Result<Option<String>> {
    let row: Option<Option<String>> =
        sqlx::query_scalar("SELECT pinned_model FROM lanes WHERE key = ?")
            .bind(lane)
            .fetch_optional(pool)
            .await?;
    Ok(row.flatten().filter(|model| !model.is_empty()))
}

/// Sets or clears a lane's pin. Only callers that have verified owner authority may use this.
pub async fn set_pinned_model(pool: &SqlitePool, lane: &str, model: Option<&str>) -> Result<()> {
    sqlx::query("UPDATE lanes SET pinned_model = ?, updated_at = ? WHERE key = ?")
        .bind(model)
        .bind(crate::storage::now_rfc3339())
        .bind(lane)
        .execute(pool)
        .await?;
    Ok(())
}

const HARNESS_SESSION: &str = "harness:";
/// `hub_meta` key prefix of a line for the owner; the value is emptied once its message is
/// delivered. The rest of the key names the one event the line tells of, on every computer: a line
/// is told once by its key, however often its words were sent before. A standby offers its lines to
/// whichever computer holds the bot until that one says they are delivered, so a holder that is
/// lost with a line loses nothing.
const NOTICE_PREFIX: &str = "spend_notice:";
/// `hub_meta` key prefix of the outbox row a line waits in, kept until the line is emptied: the
/// row's id, negative while it is out of the outbox's retry: a standby has withdrawn it
/// ([`withdraw_notices`]), or it failed and [`send_notices`] puts it back.
const NOTICE_POST_PREFIX: &str = "spend_notice_post:";
/// Notice key prefix of what waits on this computer ([`waits`]): `wait:<what>:<day>`. Such a line
/// is no event: it is never kept, only its post and, emptied, that it was told on that day.
const WAIT_NOTICE: &str = "wait:";
/// `hub_meta` key prefix of a check that no core could do and that is asked for again by itself:
/// its day and why, with a space between. The id of the task it grades follows, or nothing.
const HELD_CHECK: &str = "spend_held_check:";
/// How long a line whose post failed for good, refused or out of time, waits to be posted again:
/// the owner may have unblocked the bot or connected a messenger since.
const FAILED_POST_PAUSE: chrono::Duration = chrono::Duration::hours(1);
/// Whether the outbox row `o` of a line is over: delivered, given up by the owner's rules, or
/// perhaps read by him already, so that nothing may say it again.
const POST_OVER: &str = "(o.id IS NULL OR o.delivered_at IS NOT NULL OR o.cancelled_at IS NOT NULL
    OR o.send_uncertain_at IS NOT NULL OR o.send_inflight IS NOT NULL OR o.send_chunks_done > 0)";
/// Notice key prefix of a harness fence: `fence:<harness>:<computer>:<its count there>`.
const FENCE_NOTICE: &str = "fence:";
/// Notice key prefix of a "resume" that did not count; the resume's name follows.
const OVERRULED_NOTICE: &str = "resume-overruled:";

fn fence_key(harness: &str, computer: &str, number: u64) -> String {
    format!("{FENCE_NOTICE}{harness}:{computer}:{number}")
}

/// The computer and the count there of the fence the line under `key` tells of.
fn fence_of(key: &str) -> Option<(&str, u64)> {
    let (rest, number) = key.strip_prefix(FENCE_NOTICE)?.rsplit_once(':')?;
    let (_, computer) = rest.rsplit_once(':')?;
    Some((computer, number.parse().ok()?))
}

fn harness_session(harness: &str) -> String {
    format!("{HARNESS_SESSION}{harness}")
}

/// Why no run on `harness` may start for `goal_id` now: a stop, a usage limit or a fence.
pub async fn hold(
    pool: &SqlitePool,
    harness: &str,
    goal_id: Option<&str>,
) -> Result<Option<String>> {
    let limit =
        crate::supervisor::usage_limits::may_start(pool, goal_id.unwrap_or_default()).await?;
    if limit.is_some() {
        return Ok(limit);
    }
    Ok(match guard_request(pool, &harness_session(harness)).await {
        Guard::Allow => None,
        Guard::Fenced { reason } => Some(format!(
            "harness {harness} is fenced ({reason}); it starts nothing until the owner says resume"
        )),
    })
}

/// The model a run for `goal_id` must name because its lane is pinned; `Ok(Ok(None))` without
/// a pin, `Ok(Err(why))` when `harness` cannot keep the pin. `listed` are the harness's models.
/// No harness reports which model answered, so the owner is told once that a pin is only
/// requested.
pub async fn model_for(
    pool: &SqlitePool,
    goal_id: Option<&str>,
    harness: &str,
    listed: &[String],
) -> Result<std::result::Result<Option<String>, String>> {
    let Some(goal_id) = goal_id else {
        return Ok(Ok(None));
    };
    let Some(lane) = lane_of_goal(pool, goal_id).await? else {
        return Ok(Ok(None));
    };
    let Some(model) = pinned_model(pool, &lane).await? else {
        return Ok(Ok(None));
    };
    if !listed.is_empty() && !listed.contains(&model) {
        return Ok(Err(format!(
            "MODEL_PIN_MISMATCH: lane {lane} is pinned to {model}, which harness {harness} does \
             not list"
        )));
    }
    tell_owner(
        pool,
        &format!("pin:{lane}:{harness}:{model}"),
        &crate::locale::text(
            &format!("레인 {lane}은 {model}에 고정되어 있습니다. 하네스 {harness}는 실제로 답한 모델을 알려주지 않아, 고정 모델을 요청만 하고 확인하지 못합니다."),
            &format!("Lane {lane} is pinned to {model}. Harness {harness} does not report which model answered, so the pin is requested but cannot be checked."),
        ),
    )
    .await?;
    Ok(Ok(Some(model)))
}

/// The hub-wide lane model `model` for a run on `harness`: none when the harness is not known to
/// take it, so the run uses the harness's own model and the owner is told once.
pub async fn hub_model_for(
    pool: &SqlitePool,
    harness: &str,
    listed: &[String],
    model: Option<String>,
) -> Result<Option<String>> {
    let Some(model) = model else {
        return Ok(None);
    };
    if ferryx_hub_proto::harness::takes_model(harness, listed, &model) {
        return Ok(Some(model));
    }
    tell_owner(
        pool,
        &format!("hub-model:{harness}:{model}"),
        &crate::locale::text(
            &format!("{harness}에서 {model} 모델을 쓸 수 있는지 확인되지 않아, {harness}에 맡긴 작업은 {harness}의 기본 모델로 실행합니다."),
            &format!("{harness} is not known to take the model {model}, so work given to it runs on its own default model."),
        ),
    )
    .await?;
    Ok(None)
}

/// Records a harness question that offers to spend; the run that asked it must end with the
/// returned refusal. A request to run something offers nothing, whatever words it holds.
pub async fn observe_question(
    pool: &SqlitePool,
    harness: &str,
    request_id: &str,
    prompt: &serde_json::Value,
) -> Result<Option<Refusal>> {
    if matches!(
        prompt["request_kind"].as_str(),
        Some("permission" | "approval")
    ) {
        return Ok(None);
    }
    let asked = serde_json::json!({
        "type": "dialog",
        "title": prompt["title"],
        "message": prompt["message"],
        "text": crate::supervisor::core_agent::question_text(prompt),
    });
    let Some(refusal) = classify(&asked) else {
        return Ok(None);
    };
    let now = chrono::Utc::now().timestamp_millis();
    let session = harness_session(harness);
    let id = Some(request_id);
    record_offer(pool, &session, refusal, id, refusal.as_str(), now).await?;
    Ok(Some(refusal))
}

/// Reads a failed run for a spend signal: an overage fences the harness; an exhausted quota
/// blocks the goal's lane, or fences the harness when there is none. Returns whether it was one.
pub async fn observe_failure(
    pool: &SqlitePool,
    harness: &str,
    goal_id: Option<&str>,
    message: &str,
) -> Result<bool> {
    let signal = serde_json::json!({"type": "provider_overage", "message": message});
    let reason = if is_overage_signal(&signal) {
        "overage"
    } else if is_quota_exhausted(&signal) {
        if let Some(goal_id) = goal_id {
            if let Some(lane) = lane_of_goal(pool, goal_id).await? {
                let now = chrono::Utc::now().timestamp_millis();
                mark_quota_blocked(pool, &lane, message, now).await?;
                return Ok(true);
            }
        }
        "quota_blocked"
    } else {
        return Ok(false);
    };
    fence_harness(pool, harness, reason).await?;
    Ok(true)
}

/// Fences `harness` for `reason` until the owner says "resume", unless it is fenced already.
async fn fence_harness(pool: &SqlitePool, harness: &str, reason: &str) -> Result<()> {
    let session = harness_session(harness);
    if guard_request(pool, &session).await.allow() {
        let now = chrono::Utc::now().timestamp_millis();
        fence_overage(pool, &session, reason, now).await?;
    }
    Ok(())
}

/// Names the fence just raised on `session`, when it is a harness's, and keeps its line for the
/// owner, both in the transaction that raised it: no fence stands without its line. Returns whether
/// there is one.
async fn tell_fenced(
    conn: &mut sqlx::SqliteConnection,
    session: &str,
    reason: &str,
) -> Result<bool> {
    let Some(harness) = session.strip_prefix(HARNESS_SESSION) else {
        return Ok(false);
    };
    let (computer, number) = owner_decision::count_fence(conn).await?;
    sqlx::query(
        "UPDATE spend_guard_sessions SET fenced_by = ?, fence_number = ? WHERE session_key = ?",
    )
    .bind(&computer)
    .bind(number as i64)
    .bind(session)
    .execute(&mut *conn)
    .await?;
    keep_line(
        conn,
        &fence_key(harness, &computer, number),
        &crate::locale::text(
            &format!("하네스 {harness}를 차단했습니다 ({reason}). '다시 시작'이라고 하기 전에는 이 하네스로 아무것도 시작하지 않습니다."),
            &format!("Harness {harness} is fenced ({reason}). Nothing starts on it until you say 'resume'."),
        ),
    )
    .await
}

/// Lets the other computers know of a new harness fence and has its line sent.
fn announce_fence() {
    announce_stop_change();
    crate::schedule::poke_scheduler();
}

/// Tells the owner of each fence of this computer that still stands after a "resume" that did not
/// know it, unless the line of the fence itself has yet to reach him. Returns whether it left a
/// line.
pub async fn tell_fences_kept(conn: &mut sqlx::SqliteConnection) -> Result<bool> {
    let standing: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT substr(session_key, ?), fenced_by, fence_number FROM main.spend_guard_sessions
          WHERE fenced = 1 AND session_key LIKE ?
            AND fenced_by = (SELECT computer FROM main.supervisor_computer)",
    )
    .bind(after(HARNESS_SESSION))
    .bind(format!("{HARNESS_SESSION}%"))
    .fetch_all(&mut *conn)
    .await?;
    let mut told = false;
    for (harness, computer, number) in standing {
        let number = number as u64;
        let line = format!("{NOTICE_PREFIX}{}", fence_key(&harness, &computer, number));
        let untold: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM main.hub_meta WHERE key = ? AND value <> '')",
        )
        .bind(line)
        .fetch_one(&mut *conn)
        .await?;
        if untold {
            continue;
        }
        told |= keep_line(
            conn,
            &fence_key(&format!("{harness}:kept"), &computer, number),
            &crate::locale::text(
                &format!("하네스 {harness}는 아직 차단되어 있습니다. '다시 시작'이라고 하신 컴퓨터가 이 차단을 몰랐습니다. 이 하네스를 다시 쓰려면 '다시 시작'이라고 한 번 더 말씀해 주세요."),
                &format!("Harness {harness} is still fenced: the computer you said 'resume' to did not know of it. Say 'resume' again to start work on it."),
            ),
        )
        .await?;
    }
    Ok(told)
}

/// Keeps one line for the owner under `key`; a key already used says nothing again. A new line
/// wakes the scheduler, which hands those of a standby to the holder.
async fn tell_owner(pool: &SqlitePool, key: &str, text: &str) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    let kept = keep_line(&mut tx, key, text).await?;
    tx.commit().await?;
    if kept {
        crate::schedule::poke_scheduler();
    }
    Ok(())
}

/// Keeps a line about an event of this moment, which it names: it may be sent, or sent again, much
/// later and from another computer.
async fn keep_line(conn: &mut sqlx::SqliteConnection, key: &str, text: &str) -> Result<bool> {
    let when = crate::locale::current().format(chrono::Utc::now(), "%Y-%m-%d %H:%M");
    store_line(conn, key, &format!("{text}\n({when})")).await
}

/// The words of a line without the time [`keep_line`] put under them.
fn undated(line: &str) -> &str {
    line.strip_suffix(')')
        .and_then(|line| line.rsplit_once("\n("))
        .map_or(line, |(text, _)| text)
}

async fn store_line(conn: &mut sqlx::SqliteConnection, key: &str, text: &str) -> Result<bool> {
    let kept = sqlx::query("INSERT OR IGNORE INTO main.hub_meta(key, value) VALUES(?, ?)")
        .bind(format!("{NOTICE_PREFIX}{key}"))
        .bind(text)
        .execute(conn)
        .await?;
    Ok(kept.rows_affected() > 0)
}

/// Tells the owner that his "resume" named `resume` did not count. Wake the scheduler once
/// `conn`'s transaction is committed.
pub async fn tell_resume_overruled(conn: &mut sqlx::SqliteConnection, resume: &str) -> Result<()> {
    keep_line(
        conn,
        &format!("{OVERRULED_NOTICE}{resume}"),
        &crate::locale::text(
            "컴퓨터끼리 연결이 끊긴 동안 한쪽에는 '모두 멈춰', 다른 쪽에는 '재개'라고 하셨습니다. 어느 쪽이 나중인지 알 수 없어 모두 멈춘 상태로 둡니다. 다시 시작하려면 '재개'라고 말씀해 주세요.",
            "While your computers were out of reach of each other, you said 'stop everything' to one and 'resume' to another. Which came last is not known, so everything stays stopped. Say 'resume' to start again.",
        ),
    )
    .await?;
    Ok(())
}

/// What becomes of a check that no core can do now.
enum MissedCheck {
    /// The grading of this task, which is asked for again until it is answered.
    Grading(String),
    /// Whoever asked for it asks again.
    Later,
    /// It is not asked for again.
    Lost,
}

/// What becomes of the check the calling task asks for when no core does it. `None` where nothing
/// is left undone: the owner asked himself and reads the error, or a caller that names neither
/// purpose nor role goes on without the text it wanted.
fn missed_check() -> Option<MissedCheck> {
    use crate::judge::Purpose;
    let role = crate::usage::current_role();
    let Some(cause) = crate::usage::current_cause() else {
        return role.map(|_| MissedCheck::Lost);
    };
    match cause.cause.as_str() {
        "owner_probe" | "owner_assess" => return None,
        crate::supervisor::owner_memory::DIGEST_CAUSE | crate::lanes::kibitzer::CAUSE => {
            return Some(MissedCheck::Later);
        }
        _ => {}
    }
    match cause.purpose.as_deref().and_then(Purpose::parse) {
        Some(Purpose::GapAssess | Purpose::ConvergenceCheck) => Some(match cause.goal_id {
            Some(goal) => MissedCheck::Grading(goal),
            None => MissedCheck::Later,
        }),
        Some(Purpose::InboxClass) => Some(MissedCheck::Later),
        None if role.is_none() => None,
        _ => Some(MissedCheck::Lost),
    }
}

/// Records why no core could do the check the calling task asks for, or with `None` that a core ran
/// for it, so that nothing holds it now. A check that is not asked for again is an event.
pub async fn note_check(pool: &SqlitePool, missed: Option<&str>) -> Result<()> {
    let Some(why) = missed else {
        let goal = crate::usage::current_cause().and_then(|cause| cause.goal_id);
        sqlx::query("DELETE FROM hub_meta WHERE key IN (?1, ?1 || ?2)")
            .bind(HELD_CHECK)
            .bind(goal.unwrap_or_default())
            .execute(pool)
            .await?;
        return Ok(());
    };
    let goal = match missed_check() {
        None => return Ok(()),
        Some(MissedCheck::Lost) => return tell_check_lost(pool, why).await,
        Some(MissedCheck::Grading(goal)) => goal,
        Some(MissedCheck::Later) => String::new(),
    };
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(format!("{HELD_CHECK}{goal}"))
    .bind(format!("{} {why}", chrono::Utc::now().date_naive()))
    .execute(pool)
    .await?;
    Ok(())
}

/// Forgets why checks were held: the next one finds out.
async fn forget_held_checks(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    sqlx::query("DELETE FROM main.hub_meta WHERE key LIKE ?")
        .bind(format!("{HELD_CHECK}%"))
        .execute(conn)
        .await?;
    Ok(())
}

/// What waits on this computer now because a limit, a fence or a missing agent holds it, as
/// `(key, line)`: each task that is to run, to be reviewed or to be graded, each job that runs
/// once, and the other checks that are tried again. All of it still happens by itself; what never
/// does is an event ([`tell_owner`]). Read again at each pass, so a line is only posted while it is
/// true. It is told once for the day in its key. Under a stop the owner asked for there is nothing
/// to tell him.
async fn waits(conn: &mut sqlx::SqliteConnection) -> Result<Vec<(String, String)>> {
    let stopped: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_stop)")
        .fetch_one(&mut *conn)
        .await?;
    if stopped {
        return Ok(Vec::new());
    }
    let today = chrono::Utc::now().date_naive().to_string();
    // Each one's name, reason and line.
    let mut waiting = Vec::new();
    let goals: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT g.goal_id, l.title, substr(l.queued_reason, length(?1) + 1)
           FROM lanes l JOIN supervisor_goals g ON g.lane_key = l.key
          WHERE instr(l.queued_reason, ?1) = 1
            AND (g.run_state IN ('ready', 'verifying')
                 OR EXISTS (SELECT 1 FROM supervisor_deliveries d
                             WHERE d.goal_id = g.goal_id AND d.state = 'reviewing'))
            AND NOT EXISTS (SELECT 1 FROM lane_pauses p
                             WHERE p.lane_key = l.key AND p.resumed_at IS NULL)",
    )
    .bind(RUN_HELD)
    .fetch_all(&mut *conn)
    .await?;
    for (goal, title, why) in goals {
        let line = crate::locale::text(
            &format!("\"{title}\" 작업이 기다리는 중입니다: {why}"),
            &format!("The task \"{title}\" is waiting: {why}"),
        );
        waiting.push((format!("goal:{goal}"), why, line));
    }
    let gradings: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT g.goal_id, l.title, substr(c.value, length(?2) + 2)
           FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key
           JOIN hub_meta c ON c.key = ?1 || g.goal_id
          WHERE g.run_state = 'verifying' AND g.verify_judge_retry_at_ms IS NOT NULL
            AND instr(c.value, ?2) = 1 AND instr(COALESCE(l.queued_reason, ''), ?3) <> 1
            AND NOT EXISTS (SELECT 1 FROM lane_pauses p
                             WHERE p.lane_key = l.key AND p.resumed_at IS NULL)",
    )
    .bind(HELD_CHECK)
    .bind(&today)
    .bind(RUN_HELD)
    .fetch_all(&mut *conn)
    .await?;
    for (goal, title, why) in gradings {
        let line = crate::locale::text(
            &format!("\"{title}\" 작업이 확인을 기다리는 중입니다: {why}\n나중에 자동으로 다시 확인합니다."),
            &format!("The task \"{title}\" is waiting to be checked: {why}\nIt is checked again automatically."),
        );
        waiting.push((format!("goal:{goal}"), why, line));
    }
    for (job, why) in crate::schedule::held_once_jobs(conn).await? {
        // Told as an event today, while another computer held the bot.
        let told_today: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM hub_meta WHERE key = ?)")
                .bind(format!("{NOTICE_PREFIX}{}", held_job_key(&job, &today)))
                .fetch_one(&mut *conn)
                .await?;
        if told_today {
            continue;
        }
        let line = crate::locale::text(
            &format!("예약 작업 {job}을 아직 실행하지 못했습니다: {why}\n나중에 다시 실행합니다."),
            &format!("Scheduled job {job} has not run yet: {why}\nIt is tried again later."),
        );
        waiting.push((format!("job:{job}"), why, line));
    }
    let checks: Option<String> = sqlx::query_scalar(
        "SELECT substr(value, length(?2) + 2) FROM hub_meta
          WHERE key = ?1 AND instr(value, ?2) = 1",
    )
    .bind(HELD_CHECK)
    .bind(&today)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(why) = checks {
        let line = crate::locale::text(
            &format!("자동 확인 작업이 기다리는 중입니다: {why}\n나중에 자동으로 다시 시도합니다."),
            &format!("Background checks are waiting: {why}\nThey are tried again automatically."),
        );
        waiting.push(("checks".to_owned(), why, line));
    }
    // What a stop held that is over now is about to be tried again.
    waiting.retain(|(_, why, _)| !why.contains(STOPPED));
    Ok(waiting
        .into_iter()
        .map(|(what, _, line)| (format!("{WAIT_NOTICE}{what}:{today}"), line))
        .collect())
}

/// Takes the messages that no longer say what waits here now out of the outbox, before it posts.
pub async fn drop_ended_waits(pool: &SqlitePool) -> Result<()> {
    let queued: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM hub_meta WHERE key LIKE ?)")
        .bind(format!("{NOTICE_POST_PREFIX}{WAIT_NOTICE}%"))
        .fetch_one(pool)
        .await?;
    if queued {
        let mut tx = pool.begin_write().await?;
        let waiting = waits(&mut tx).await?;
        cancel_waits_but(&mut tx, &waiting).await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Cancels the messages about something that waited, of which nothing is or was posted, except
/// those that say what `waiting` does.
async fn cancel_waits_but(
    conn: &mut sqlx::SqliteConnection,
    waiting: &[(String, String)],
) -> Result<()> {
    let rows: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT substr(p.key, ?), o.text
           FROM hub_meta p JOIN chat_outbox o ON o.id = CAST(p.value AS INTEGER)
          WHERE p.key LIKE ? AND NOT {POST_OVER}
            AND NOT COALESCE(o.send_claim IS NOT NULL
                             AND julianday(o.send_claim_until) > julianday(?), 0)"
    ))
    .bind(after(NOTICE_POST_PREFIX))
    .bind(format!("{NOTICE_POST_PREFIX}{WAIT_NOTICE}%"))
    .bind(crate::storage::now_rfc3339())
    .fetch_all(&mut *conn)
    .await?;
    for (key, posted) in rows {
        let still_true = waiting
            .iter()
            .any(|(wait, line)| *wait == key && crate::outbound_redact::redact(line) == posted);
        if !still_true {
            cancel_post(conn, &key).await?;
        }
    }
    Ok(())
}

/// Forgets why the tasks and checks in this database, taken over from another computer, were held
/// there. The next pass finds out what holds them here.
pub async fn forget_holds(pool: &SqlitePool) -> Result<()> {
    sqlx::query("UPDATE lanes SET queued_reason = NULL WHERE instr(queued_reason, ?) = 1")
        .bind(RUN_HELD)
        .execute(pool)
        .await?;
    let mut conn = pool.acquire().await?;
    forget_held_checks(&mut conn).await
}

/// Whether `why` is a stop the owner asked for, or one stands now: that is not reported back.
async fn owner_stopped(pool: &SqlitePool, why: &str) -> Result<bool> {
    Ok(why.contains(STOPPED) || crate::supervisor::owner_commands::is_stopped(pool).await?)
}

/// Tells the owner, once a day, of a check that no core could do and that is not repeated.
async fn tell_check_lost(pool: &SqlitePool, why: &str) -> Result<()> {
    if owner_stopped(pool, why).await? {
        return Ok(());
    }
    let mut conn = pool.acquire().await?;
    let computer = owner_decision::this_computer(&mut conn).await?;
    drop(conn);
    let day = chrono::Utc::now().date_naive();
    tell_owner(
        pool,
        &format!("held-check:{computer}:{day}"),
        &crate::locale::text(
            &format!("확인 작업을 끝내지 못했습니다: {why}\n이 확인은 나중에 자동으로 다시 실행하지 않습니다. 이런 알림은 하루에 한 번만 보냅니다."),
            &format!("A check was not completed: {why}\nIt is not queued to run later. You are told of this once a day."),
        ),
    )
    .await
}

/// Where [`tell_no_harness`] keeps since when, and until when, no agent could take a task.
const NO_HARNESS_KEY: &str = "no_harness_since";
/// How long no agent must have been available before the owner hears of it.
const NO_HARNESS_AFTER_SECS: i64 = 60;
/// A wait not seen for this long is over; the next one is timed anew.
const NO_HARNESS_GAP_SECS: i64 = 300;

/// Tells the owner that no agent can take the waiting tasks, naming `goal_id` as the first, once
/// that has lasted a minute and at most once a day. `listed` says why for each harness. A stop the
/// owner asked for is not reported back.
pub async fn tell_no_harness(pool: &SqlitePool, goal_id: &str, listed: &str) -> Result<()> {
    if crate::supervisor::owner_commands::is_stopped(pool).await? {
        return Ok(());
    }
    let now = chrono::Utc::now();
    let seen = now.timestamp();
    let kept: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(NO_HARNESS_KEY)
        .fetch_optional(pool)
        .await?;
    let since = kept
        .as_deref()
        .and_then(|value| value.split_once(','))
        .and_then(|(since, last)| Some((since.parse::<i64>().ok()?, last.parse::<i64>().ok()?)))
        .filter(|(_, last)| seen - last <= NO_HARNESS_GAP_SECS)
        .map_or(seen, |(since, _)| since);
    sqlx::query("INSERT OR REPLACE INTO hub_meta(key, value) VALUES(?, ?)")
        .bind(NO_HARNESS_KEY)
        .bind(format!("{since},{seen}"))
        .execute(pool)
        .await?;
    if seen - since < NO_HARNESS_AFTER_SECS {
        return Ok(());
    }
    let title = goal_title(pool, goal_id).await?;
    tell_owner(
        pool,
        &format!("held-no-agent:{}", now.date_naive()),
        &crate::locale::text(
            &format!("작업을 맡을 수 있는 에이전트가 없어 작업들이 기다리는 중입니다(첫 작업: \"{title}\"). {listed}\n이 컴퓨터에서 에이전트에 로그인하거나 에이전트를 설치해 주세요. 기다리는 작업은 그다음 저절로 시작합니다."),
            &format!("Tasks are waiting: no agent can take them (first: \"{title}\"). {listed}\nSign in to or install an agent on this computer; waiting tasks then start by themselves."),
        ),
    )
    .await
}

/// An agent can take a task again: the wait is over, and a message about it that is not sent yet is
/// dropped. One that is sent, or being sent, stays told for its day.
pub async fn harness_available(pool: &SqlitePool) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    sqlx::query("DELETE FROM hub_meta WHERE key = ?")
        .bind(NO_HARNESS_KEY)
        .execute(&mut *tx)
        .await?;
    let unsent: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT substr(l.key, ?1) FROM hub_meta l
           LEFT JOIN hub_meta p ON p.key = ?2 || substr(l.key, ?1)
           LEFT JOIN chat_outbox o ON o.id = CAST(p.value AS INTEGER)
          WHERE l.key LIKE ?3 AND l.value <> ''
            AND (p.key IS NULL OR CAST(p.value AS INTEGER) < 0
                 OR (NOT {POST_OVER}
                     AND NOT COALESCE(o.send_claim IS NOT NULL
                                      AND julianday(o.send_claim_until) > julianday(?4), 0)))"
    ))
    .bind(after(NOTICE_PREFIX))
    .bind(NOTICE_POST_PREFIX)
    .bind(format!("{NOTICE_PREFIX}held-no-agent:%"))
    .bind(crate::storage::now_rfc3339())
    .fetch_all(&mut *tx)
    .await?;
    for key in unsent {
        cancel_post(&mut tx, &key).await?;
        // Not emptied: a wait that starts later that day is told.
        sqlx::query("DELETE FROM hub_meta WHERE key = ?")
            .bind(format!("{NOTICE_PREFIX}{key}"))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The title of the lane of `goal_id`, or the id where there is none.
async fn goal_title(pool: &SqlitePool, goal_id: &str) -> Result<String> {
    let title: Option<String> = sqlx::query_scalar(
        "SELECT l.title FROM lanes l JOIN supervisor_goals g ON g.lane_key = l.key
          WHERE g.goal_id = ?",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await?;
    Ok(title.unwrap_or_else(|| goal_id.to_owned()))
}

/// Tells the owner, once a day for each chat, of a guest's message in the chat `session` that a
/// limit or a fence left without an answer: nothing answers it later.
pub async fn tell_chat_unanswered(
    pool: &SqlitePool,
    session: &crate::chat::session::SessionKey,
    why: &str,
) -> Result<()> {
    if owner_stopped(pool, why).await? {
        return Ok(());
    }
    let (platform, channel) = (&session.platform, &session.channel_id);
    let day = chrono::Utc::now().date_naive();
    tell_owner(
        pool,
        &format!("held-chat:{}:{day}", session.storage_key()),
        &crate::locale::text(
            &format!("{platform} 채팅 {channel}의 메시지에 답하지 못했습니다: {why}\n나중에 자동으로 답하지 않습니다. 이런 알림은 채팅마다 하루에 한 번만 보냅니다."),
            &format!("A message in the {platform} chat {channel} was not answered: {why}\nIt is not answered later by itself. You are told of this once a day for each chat."),
        ),
    )
    .await
}

/// Notice key of a run of job `job_id` that was held on `day` and is tried again.
fn held_job_key(job_id: &str, day: &str) -> String {
    format!("held-job:{job_id}:{day}")
}

/// Tells the owner why a run of scheduled job `job_id` was skipped, once a day however often it is
/// due. `again`: whether the job is tried again; that it is not is told besides. A stop the owner
/// asked for is not reported back.
pub async fn tell_job_held(pool: &SqlitePool, job_id: &str, why: &str, again: bool) -> Result<()> {
    if owner_stopped(pool, why).await? {
        return Ok(());
    }
    let why = why
        .strip_prefix(crate::supervisor::restricted::JOB_HELD)
        .unwrap_or(why);
    let day = chrono::Utc::now().date_naive().to_string();
    let mut key = held_job_key(job_id, &day);
    let end = if again {
        if told_as_waiting(pool, job_id, &day).await? {
            return Ok(());
        }
        crate::locale::text(
            "예약은 그대로 있고 나중에 다시 실행합니다.",
            "It stays scheduled and is tried again later.",
        )
    } else {
        key.push_str(":over");
        crate::locale::text("다시 실행하지 않습니다.", "It is not tried again.")
    };
    let text = crate::locale::text(
        &format!("예약 작업 {job_id}을 실행하지 않았습니다: {why}\n{end}"),
        &format!("Scheduled job {job_id} did not run: {why}\n{end}"),
    );
    tell_owner(pool, &key, &text).await
}

/// Whether the owner read on `day`, or reads now, that job `job_id` waits here ([`waits`]): this
/// computer held the bot then.
async fn told_as_waiting(pool: &SqlitePool, job_id: &str, day: &str) -> Result<bool> {
    if crate::holder::is_holder_now() {
        return Ok(false);
    }
    // What is left in the outbox after this is being posted.
    withdraw_notices(pool).await?;
    let key = format!("{WAIT_NOTICE}job:{job_id}:{day}");
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM hub_meta WHERE key IN (?, ?))")
            .bind(format!("{NOTICE_PREFIX}{key}"))
            .bind(format!("{NOTICE_POST_PREFIX}{key}"))
            .fetch_one(pool)
            .await?,
    )
}

/// Tells the owner why run `run_id` of scheduled job `job_id` failed after it may have done part
/// of its work, so it is not run again.
pub async fn tell_job_cut_short(
    pool: &SqlitePool,
    job_id: &str,
    run_id: &str,
    why: &str,
) -> Result<()> {
    tell_owner(
        pool,
        &format!("cut-job:{job_id}:{run_id}"),
        &crate::locale::text(
            &format!("예약 작업 {job_id}이 실행 도중 실패했습니다: {why}\n이미 일부를 실행했을 수 있어 이번 실행은 다시 하지 않습니다."),
            &format!("Scheduled job {job_id} failed while it ran: {why}\nIt may have done part of its work, so this run is not repeated."),
        ),
    )
    .await
}

/// Takes the lines for the owner along from this machine's replaced database, attached as `other`,
/// at a take-over; those already delivered too, so that none is sent again, not even one that still
/// waits in the outbox here. A line that is still in the outbox there is sent from here.
pub async fn carry_notices(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    let queued: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM other.hub_meta WHERE key LIKE ?)")
            .bind(format!("{NOTICE_POST_PREFIX}%"))
            .fetch_one(&mut *conn)
            .await?;
    if queued {
        sqlx::query(&format!(
            "INSERT INTO main.hub_meta(key, value)
             SELECT ? || substr(p.key, ?), '' FROM other.hub_meta p
               LEFT JOIN other.chat_outbox o ON o.id = CAST(p.value AS INTEGER)
              WHERE p.key LIKE ? AND CAST(p.value AS INTEGER) > 0 AND {POST_OVER}
             ON CONFLICT(key) DO UPDATE SET value = ''"
        ))
        .bind(NOTICE_PREFIX)
        .bind(after(NOTICE_POST_PREFIX))
        .bind(format!("{NOTICE_POST_PREFIX}%"))
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(
        "INSERT INTO main.hub_meta(key, value)
         SELECT key, value FROM other.hub_meta
          WHERE key LIKE ?
         ON CONFLICT(key) DO UPDATE SET value = '' WHERE excluded.value = ''",
    )
    .bind(format!("{NOTICE_PREFIX}%"))
    .execute(&mut *conn)
    .await?;
    let queued_here: Vec<String> = sqlx::query_scalar(
        "SELECT substr(p.key, ?1) FROM main.hub_meta p
           JOIN main.hub_meta l ON l.key = ?2 || substr(p.key, ?1)
          WHERE p.key LIKE ?3 AND l.value = ''",
    )
    .bind(after(NOTICE_POST_PREFIX))
    .bind(NOTICE_PREFIX)
    .bind(format!("{NOTICE_POST_PREFIX}%"))
    .fetch_all(&mut *conn)
    .await?;
    for key in queued_here {
        drop_line(conn, &key).await?;
    }
    Ok(())
}

/// Takes back the lines that say everything stays stopped: a "resume" has just lifted the stop.
pub async fn drop_overruled_lines(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    let waiting: Vec<String> = sqlx::query_scalar(
        "SELECT substr(key, ?) FROM main.hub_meta WHERE key LIKE ? AND value <> ''",
    )
    .bind(after(NOTICE_PREFIX))
    .bind(format!("{NOTICE_PREFIX}{OVERRULED_NOTICE}%"))
    .fetch_all(&mut *conn)
    .await?;
    for key in waiting {
        drop_line(conn, &key).await?;
    }
    Ok(())
}

/// Takes the line under `key` back: it is not posted any more, now or later.
async fn drop_line(conn: &mut sqlx::SqliteConnection, key: &str) -> Result<()> {
    cancel_post(conn, key).await?;
    empty_line(conn, key).await
}

/// Takes the post of the line under `key` out of the outbox and forgets it. The line, if one is
/// kept, is as it was.
async fn cancel_post(conn: &mut sqlx::SqliteConnection, key: &str) -> Result<()> {
    let post = format!("{NOTICE_POST_PREFIX}{key}");
    sqlx::query(
        "UPDATE main.chat_outbox SET cancelled_at = ?
          WHERE id = (SELECT CAST(value AS INTEGER) FROM main.hub_meta WHERE key = ?)
            AND delivered_at IS NULL AND cancelled_at IS NULL",
    )
    .bind(crate::storage::now_rfc3339())
    .bind(&post)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM main.hub_meta WHERE key = ?")
        .bind(&post)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Takes the standing harness fences along from this machine's replaced database, attached as
/// `other`, at a take-over, except those lifted by a "resume" known here. `named`: whether that
/// database names its fences; `before` is what it knew of the owner's decisions. Comes after both
/// databases' decisions and lines are settled.
pub async fn carry_fences(
    conn: &mut sqlx::SqliteConnection,
    named: bool,
    before: Option<&OwnerDecision>,
) -> Result<()> {
    // As the migration names one from before that.
    let name = if named {
        "fenced_by, fence_number"
    } else {
        "'before:' || session_key || ':' || updated_at_ms, 1"
    };
    let fences: Vec<(String, String, i64, i64, String, i64)> = sqlx::query_as(&format!(
        "SELECT session_key, reason, overage, updated_at_ms, {name}
           FROM other.spend_guard_sessions WHERE fenced = 1 AND session_key LIKE ?"
    ))
    .bind(format!("{HARNESS_SESSION}%"))
    .fetch_all(&mut *conn)
    .await?;
    let here: Option<String> = sqlx::query_scalar("SELECT computer FROM main.supervisor_computer")
        .fetch_optional(&mut *conn)
        .await?;
    for (session, reason, overage, at, computer, number) in fences {
        let (decision, _) = owner_decision::know_fence(conn, &computer, number as u64).await?;
        if decision.lifts(&computer, number as u64) {
            continue;
        }
        let standing: Option<(String, i64)> = sqlx::query_as(
            "SELECT COALESCE(fenced_by, ''), fence_number FROM main.spend_guard_sessions
              WHERE session_key = ? AND fenced = 1",
        )
        .bind(&session)
        .fetch_optional(&mut *conn)
        .await?;
        // One fence is kept for each harness. Another computer keeps its own.
        let counts = match standing {
            None => true,
            Some((by, last)) if by == computer => number > last,
            Some(_) => here.as_ref() == Some(&computer),
        };
        if !counts {
            continue;
        }
        sqlx::query(
            "INSERT INTO main.spend_guard_sessions(
                 session_key, fenced, reason, overage, updated_at_ms, fenced_by, fence_number)
             VALUES(?, 1, ?, ?, ?, ?, ?)
             ON CONFLICT(session_key) DO UPDATE SET fenced = 1, reason = excluded.reason,
                 overage = excluded.overage, updated_at_ms = excluded.updated_at_ms,
                 fenced_by = excluded.fenced_by, fence_number = excluded.fence_number",
        )
        .bind(session)
        .bind(reason)
        .bind(overage)
        .bind(at)
        .bind(computer)
        .bind(number)
        .execute(&mut *conn)
        .await?;
    }
    if let Some(before) = before {
        if owner_decision::read(conn, "main")
            .await?
            .resumed_since(before)
        {
            tell_fences_kept(conn).await?;
        }
    }
    Ok(())
}

/// Where the rest of a key begins after `prefix`, for SQL's `substr`.
fn after(prefix: &str) -> i64 {
    prefix.len() as i64 + 1
}

/// The lines about events that are neither delivered nor in the outbox here, as `(key, text)`.
pub async fn waiting_notices(pool: &SqlitePool) -> Result<Vec<(String, String)>> {
    Ok(sqlx::query_as(
        "SELECT substr(l.key, ?1), l.value FROM hub_meta l
          WHERE l.key LIKE ?2 AND l.value <> ''
            AND NOT EXISTS (SELECT 1 FROM hub_meta p
                             WHERE p.key = ?3 || substr(l.key, ?1)
                               AND CAST(p.value AS INTEGER) > 0)",
    )
    .bind(after(NOTICE_PREFIX))
    .bind(format!("{NOTICE_PREFIX}%"))
    .bind(NOTICE_POST_PREFIX)
    .fetch_all(pool)
    .await?)
}

/// Records that the line under `key` is delivered: the holder said so.
pub async fn notice_sent(pool: &SqlitePool, key: &str) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    empty_line(&mut tx, key).await?;
    tx.commit().await?;
    Ok(())
}

/// Records that the line under `key` is told, also one of [`waits`], of which nothing was kept.
async fn empty_line(conn: &mut sqlx::SqliteConnection, key: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, '')
         ON CONFLICT(key) DO UPDATE SET value = ''",
    )
    .bind(format!("{NOTICE_PREFIX}{key}"))
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM hub_meta WHERE key = ?")
        .bind(format!("{NOTICE_POST_PREFIX}{key}"))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Records the outbox row of the line under `key`, as [`NOTICE_POST_PREFIX`] says.
async fn set_post(conn: &mut sqlx::SqliteConnection, key: &str, id: i64) -> Result<()> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(format!("{NOTICE_POST_PREFIX}{key}"))
    .bind(id.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

/// Queues the line under `key` for the owner and returns its outbox row, or none when a rule of his
/// mutes it or puts it in his digest: it is told then.
async fn queue_line(
    conn: &mut sqlx::SqliteConnection,
    key: &str,
    text: &str,
    owner_session: &str,
) -> Result<Option<i64>> {
    // The line's key says whether it was told. The gate would go by the words, which another
    // line may share, so each report is a new state to it; the owner's rules still apply.
    let mut report = crate::owner_alert::hub_report(text);
    report.state_hash = crate::report_gate::state_hash(&report.id);
    report.repeat_by_text = false;
    // A rule of the owner's about these words holds whatever the time under them.
    report.topic_key = crate::owner_alert::hub_report(undated(text)).topic_key;
    // Of this kind the gate withholds none for the language of the error it quotes.
    report.salience = crate::report_gate::Salience::Decision;
    let (_, queued) = crate::report_gate::queue_in(conn, owner_session, &report, false).await?;
    match queued {
        Some(id) => set_post(conn, key, id).await?,
        None => empty_line(conn, key).await?,
    }
    Ok(queued)
}

/// Queues the lines that are not in the outbox, about events and about what waits here now, and
/// empties those whose message is delivered. Returns how many it queued. Only the holder's outbox
/// is posted, so a standby keeps its events until the holder takes them ([`take_notice`]). A job
/// that waits on a standby is one of those ([`tell_job_held`]); nothing else runs there.
pub async fn send_notices(pool: &SqlitePool, owner_session: &str) -> Result<usize> {
    if !crate::holder::is_holder_now() {
        return Ok(0);
    }
    settle_posts(pool, Some(owner_session)).await?;
    let mut sent = 0;
    for (key, text) in waiting_notices(pool).await? {
        let mut tx = pool.begin_write().await?;
        // Another pass may have queued it since it was read.
        let line: Option<(bool, Option<i64>)> = sqlx::query_as(
            "SELECT l.value <> '', CAST(p.value AS INTEGER) FROM hub_meta l
               LEFT JOIN hub_meta p ON p.key = ? WHERE l.key = ?",
        )
        .bind(format!("{NOTICE_POST_PREFIX}{key}"))
        .bind(format!("{NOTICE_PREFIX}{key}"))
        .fetch_optional(&mut *tx)
        .await?;
        let Some((true, post)) = line else {
            continue;
        };
        if post.is_some_and(|id| id > 0) {
            continue;
        }
        sent += 1;
        if let Some(withdrawn) = post {
            // Its own row goes back to the outbox's retry.
            if requeue(&mut tx, -withdrawn, owner_session).await? {
                set_post(&mut tx, &key, -withdrawn).await?;
                tx.commit().await?;
                continue;
            }
        }
        let queued = queue_line(&mut tx, &key, &text, owner_session).await?;
        tx.commit().await?;
        if let Some(id) = queued {
            // Kept in the outbox and retried there when no transport takes it now.
            crate::owner_alert::post_queued(pool, id, owner_session, &text).await?;
        }
    }
    let mut tx = pool.begin_write().await?;
    let mut queued = Vec::new();
    for (key, text) in waits(&mut tx).await? {
        let told_or_queued: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM hub_meta WHERE key IN (?, ?))")
                .bind(format!("{NOTICE_PREFIX}{key}"))
                .bind(format!("{NOTICE_POST_PREFIX}{key}"))
                .fetch_one(&mut *tx)
                .await?;
        if told_or_queued {
            continue;
        }
        sent += 1;
        if let Some(id) = queue_line(&mut tx, &key, &text, owner_session).await? {
            queued.push((id, text));
        }
    }
    tx.commit().await?;
    for (id, text) in queued {
        crate::owner_alert::post_queued(pool, id, owner_session, &text).await?;
    }
    settle_posts(pool, Some(owner_session)).await?;
    Ok(sent)
}

/// Takes the lines of a computer that no longer holds the bot out of its outbox, for the holder
/// ([`waiting_notices`]). Returns whether one is being posted at this moment: ask again later.
pub async fn withdraw_notices(pool: &SqlitePool) -> Result<bool> {
    settle_posts(pool, None).await
}

/// The owner's session when it names a chat; without his id it names none.
fn owner_chat(owner_session: &str) -> Option<&str> {
    crate::chat::reply::chat_address(owner_session).map(|_| owner_session)
}

/// Empties the lines whose outbox row is over and lets those that failed [`FAILED_POST_PAUSE`] ago
/// be queued again. Of the other rows, of which nothing was posted, it cancels those addressed to
/// another chat than that of `owner_session`, so that their lines are queued for it, or all of them
/// where there is none and the lines are withdrawn, and those that no longer say what waits here
/// now. Returns whether a row is being posted.
async fn settle_posts(pool: &SqlitePool, owner_session: Option<&str>) -> Result<bool> {
    let now = crate::storage::now_rfc3339();
    let failed_before = (chrono::Utc::now() - FAILED_POST_PAUSE).to_rfc3339();
    let mut tx = pool.begin_write().await?;
    let waiting = match owner_session {
        Some(_) => waits(&mut tx).await?,
        None => Vec::new(),
    };
    cancel_waits_but(&mut tx, &waiting).await?;
    let rows: Vec<(String, i64, bool, bool, bool, bool)> = sqlx::query_as(&format!(
        "SELECT substr(p.key, ?), CAST(p.value AS INTEGER),
                COALESCE(o.delivered_at IS NULL AND o.send_claim IS NOT NULL
                         AND julianday(o.send_claim_until) > julianday(?), 0),
                {POST_OVER},
                COALESCE(julianday(o.failed_at) <= julianday(?), 0),
                COALESCE(? NOT IN (o.session_key, COALESCE(o.rerouted_from, o.session_key)), 0)
           FROM hub_meta p LEFT JOIN chat_outbox o ON o.id = CAST(p.value AS INTEGER)
          WHERE p.key LIKE ? AND CAST(p.value AS INTEGER) > 0"
    ))
    .bind(after(NOTICE_POST_PREFIX))
    .bind(&now)
    .bind(failed_before)
    .bind(owner_session.and_then(owner_chat))
    .bind(format!("{NOTICE_POST_PREFIX}%"))
    .fetch_all(&mut *tx)
    .await?;
    let (mut any_posting, mut any_over) = (false, false);
    for (key, id, posting, over, failed, moved) in rows {
        if posting {
            any_posting = true;
        } else if over {
            any_over = true;
            empty_line(&mut tx, &key).await?;
        } else if key.starts_with(WAIT_NOTICE) {
            if moved || failed {
                cancel_post(&mut tx, &key).await?;
            }
        } else if moved || owner_session.is_none() {
            sqlx::query("UPDATE chat_outbox SET cancelled_at = ? WHERE id = ?")
                .bind(&now)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            set_post(&mut tx, &key, -id).await?;
        } else if failed {
            set_post(&mut tx, &key, -id).await?;
        }
    }
    tx.commit().await?;
    if any_over {
        announce_stop_change();
    }
    Ok(any_posting)
}

/// Posts the lines kept here, for a standby that asks whether the one under `key` is delivered:
/// whoever takes the bot over next must not say it again. Waits for its outcome at most `within`
/// and returns whether it is delivered; a post that takes longer goes on.
pub async fn deliver_notice(
    pool: &SqlitePool,
    owner_session: &str,
    key: &str,
    within: std::time::Duration,
) -> Result<bool> {
    let mut changes = stop_changes();
    let (to, owner) = (pool.clone(), owner_session.to_owned());
    // A task of its own: a post cut off with the standby's request has no known outcome.
    let send = async move { send_notices(&to, &owner).await };
    let send = crate::running_bot::spawn(crate::holder::carry_scope(
        crate::chat::reply::carry_transport(send),
    ));
    let outcome = async {
        send.await
            .map_err(|error| HubError::message(format!("the post of a line: {error}")))??;
        // Another pass may have it in hand.
        while settle_posts(pool, Some(owner_session)).await? && !is_delivered(pool, key).await? {
            if changes.changed().await.is_err() {
                break;
            }
        }
        Ok::<_, HubError>(())
    };
    if let Ok(done) = tokio::time::timeout(within, outcome).await {
        done?;
    }
    is_delivered(pool, key).await
}

/// Whether the line under `key` is delivered.
async fn is_delivered(pool: &SqlitePool, key: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM hub_meta WHERE key = ? AND value = '')")
            .bind(format!("{NOTICE_PREFIX}{key}"))
            .fetch_one(pool)
            .await?,
    )
}

/// Puts the withdrawn or failed outbox row `id` back, as if queued now: a chat that refuses it may
/// send it to the owner's other one again, and a time it was to wait for that is past does not
/// count for its age. False when it is gone, or cancelled for good because it is addressed to
/// another chat than that of `owner_session`: the line needs a new row.
async fn requeue(conn: &mut sqlx::SqliteConnection, id: i64, owner_session: &str) -> Result<bool> {
    let now = crate::storage::now_rfc3339();
    let back = sqlx::query(
        "UPDATE chat_outbox SET cancelled_at = NULL, failed_at = NULL, failure = NULL,
                send_attempts = 0, send_next_at = NULL, rerouted_from = NULL, created_at = ?1,
                report_not_before = CASE WHEN julianday(report_not_before) < julianday(?1)
                                         THEN ?1 ELSE report_not_before END
          WHERE id = ?2
            AND (?3 IS NULL OR session_key = ?3 OR delivered_at IS NOT NULL
                 OR send_uncertain_at IS NOT NULL OR send_inflight IS NOT NULL
                 OR send_chunks_done > 0)",
    )
    .bind(&now)
    .bind(id)
    .bind(owner_chat(owner_session))
    .execute(&mut *conn)
    .await?;
    if back.rows_affected() > 0 {
        return Ok(true);
    }
    sqlx::query("UPDATE chat_outbox SET cancelled_at = COALESCE(cancelled_at, ?) WHERE id = ?")
        .bind(now)
        .bind(id)
        .execute(conn)
        .await?;
    Ok(false)
}

/// Keeps a line a standby has for the owner under the standby's own `key`: one offered again is
/// not said again. Returns whether it is delivered already ([`deliver_notice`] posts it); until
/// then the standby keeps it too. A fence it tells of is one the owner's "resume" here lifts; one
/// lifted already needs no telling.
pub async fn take_notice(pool: &SqlitePool, key: &str, text: &str) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
    store_line(&mut tx, key, text).await?;
    let mut news = false;
    if let Some((computer, number)) = fence_of(key) {
        let (decision, new) = owner_decision::know_fence(&mut tx, computer, number).await?;
        news = new;
        drop_lifted_lines(&mut tx, &decision).await?;
    }
    tx.commit().await?;
    if news {
        announce_stop_change();
    }
    is_delivered(pool, key).await
}

/// Whether any harness is fenced, here or on another computer as far as known.
pub async fn harness_fenced(pool: &SqlitePool) -> Result<bool> {
    let mut conn = pool.acquire().await?;
    Ok(owner_decision::read(&mut conn, "main").await?.fenced())
}

/// Lifts the harness fences in this database that a "resume" in `decision` knew, and takes back
/// their lines that have yet to be posted. Returns whether it lifted one.
pub async fn lift_fences(
    conn: &mut sqlx::SqliteConnection,
    decision: &OwnerDecision,
) -> Result<bool> {
    let standing: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT session_key, fenced_by, fence_number FROM main.spend_guard_sessions
          WHERE fenced = 1 AND fenced_by IS NOT NULL",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut lifted = false;
    for (session, computer, number) in standing {
        if decision.lifts(&computer, number as u64) {
            sqlx::query(
                "UPDATE main.spend_guard_sessions SET fenced = 0, reason = ''
                  WHERE session_key = ?",
            )
            .bind(session)
            .execute(&mut *conn)
            .await?;
            lifted = true;
        }
    }
    if lifted {
        forget_held_checks(conn).await?;
    }
    drop_lifted_lines(conn, decision).await?;
    Ok(lifted)
}

/// Takes back the lines, of any computer, about harness fences that `decision` lifted.
async fn drop_lifted_lines(
    conn: &mut sqlx::SqliteConnection,
    decision: &OwnerDecision,
) -> Result<()> {
    let waiting: Vec<String> = sqlx::query_scalar(
        "SELECT substr(key, ?) FROM main.hub_meta WHERE key LIKE ? AND value <> ''",
    )
    .bind(after(NOTICE_PREFIX))
    .bind(format!("{NOTICE_PREFIX}{FENCE_NOTICE}%"))
    .fetch_all(&mut *conn)
    .await?;
    for key in waiting {
        if fence_of(&key).is_some_and(|(computer, number)| decision.lifts(computer, number)) {
            drop_line(conn, &key).await?;
        }
    }
    Ok(())
}

static OFFER_RE: OnceLock<Regex> = OnceLock::new();

fn offer_regex() -> &'static Regex {
    OFFER_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(reset quota|quota reset|usage limit|credit|top ?up|overage|billing|switch account|switch provider|switch model|change model|select model)\b")
            .expect("offer pattern compiles")
    })
}

/// True when free text describes a spend offer. Used by tests and by event detectors that carry
/// only a body, never a structured dialog.
pub fn text_offers_spend(text: &str) -> bool {
    offer_regex().is_match(text) && classify_text(text).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::owner_commands::resume;

    fn offer(id: &str, message: &str) -> serde_json::Value {
        serde_json::json!({"type": "extension_ui_request", "id": id,
            "method": "confirm", "title": "Provider", "message": message})
    }

    #[test]
    fn every_refusal_has_a_distinct_typed_error() {
        let kinds = [
            Refusal::QuotaReset,
            Refusal::CreditPurchase,
            Refusal::OverageEnable,
            Refusal::AccountSwitch,
            Refusal::ProviderSwitch,
            Refusal::ModelSwitch,
        ];
        let mut codes = std::collections::HashSet::new();
        for kind in kinds {
            let error = refuse(kind).unwrap_err();
            assert_eq!(error.code, kind.code());
            assert_eq!(error.message, kind.message());
            assert!(codes.insert(error.code), "each refusal has its own code");
        }
        assert_eq!(Refusal::QuotaReset.code(), "SPEND_QUOTA_RESET_REFUSED");
        assert_eq!(Refusal::OverageEnable.code(), "SPEND_OVERAGE_REFUSED");
    }

    #[test]
    fn a_spend_offer_dialog_is_detected_and_cancelled() {
        for (message, expected) in [
            ("Reset your quota now?", Refusal::QuotaReset),
            ("Buy credit to keep working", Refusal::CreditPurchase),
            ("Enable overage billing", Refusal::OverageEnable),
            ("Switch account to continue", Refusal::AccountSwitch),
            ("Switch provider to continue", Refusal::ProviderSwitch),
            ("Switch model to continue", Refusal::ModelSwitch),
        ] {
            let dialog = offer("d-1", message);
            assert_eq!(classify(&dialog), Some(expected), "{message}");
            let reply = cancel_reply(dialog.get("id"));
            assert_eq!(reply["cancelled"], true);
            assert_eq!(reply["id"], "d-1");
        }
        assert_eq!(
            classify(&serde_json::json!({"type": "message_end", "message": "hello"})),
            None
        );
    }

    #[test]
    fn an_overage_signal_is_recognized_only_when_explicit() {
        assert!(is_overage_signal(&serde_json::json!({
            "type": "provider_overage", "message": "overage billing enabled"})));
        assert!(!is_overage_signal(&serde_json::json!({
            "type": "message_end", "message": "overage billing enabled"})));
        assert!(!is_overage_signal(&serde_json::json!({
            "type": "provider_overage", "message": "rate limited"})));
    }

    #[test]
    fn two_offers_do_not_fence_but_three_do() {
        let t = 1_000_000i64;
        assert!(!fence_after(&[t, t + 1000], Some(t + 2000)));
        assert!(fence_after(&[t, t + 1000, t + 2000], Some(t + 2000)));
        // Outside the ten-minute window the oldest offer no longer counts.
        assert!(!fence_after(
            &[t, t + 1000, t + FENCE_WINDOW_MS],
            Some(t + FENCE_WINDOW_MS)
        ));
        assert!(fence_after(&[t, t + 1000, t + 2000], None));
    }

    #[tokio::test]
    async fn recorded_offers_fence_only_at_the_third_distinct_offer() {
        let pool = crate::storage::memory().await.unwrap();
        let t = 1_000_000i64;
        let dialog = |id: &str| offer(id, "Buy credit to keep working");
        for (id, expected) in [("1", false), ("2", false), ("3", true)] {
            let event = dialog(id);
            let identity = offer_id(&event);
            let fenced = record_offer(
                &pool,
                "session-1",
                Refusal::CreditPurchase,
                identity.as_deref(),
                "credit",
                t + id.parse::<i64>().unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(fenced, expected, "offer {id}");
        }
        assert_eq!(
            guard_request(&pool, "session-1").await,
            Guard::Fenced {
                reason: "credit purchase offer fence"
            }
        );
        // One more offer finds it fenced: the owner is not told of a second fence.
        let further = offer_id(&dialog("4"));
        let credit = Refusal::CreditPurchase;
        let again = record_offer(&pool, "session-1", credit, further.as_deref(), "", t + 4);
        assert!(!again.await.unwrap());
        // A replay of the third offer is not a fourth.
        let replay = dialog("3");
        let identity = offer_id(&replay);
        assert!(!record_offer(
            &pool,
            "session-1",
            Refusal::CreditPurchase,
            identity.as_deref(),
            "credit",
            t + 4
        )
        .await
        .unwrap());
        assert!(guard_request(&pool, "other-session").await.allow());
    }

    #[tokio::test]
    async fn overage_fences_before_the_next_request_and_is_idempotent() {
        let pool = crate::storage::memory().await.unwrap();
        assert!(guard_request(&pool, "s").await.allow());
        assert!(fence_overage(&pool, "s", "overage", 10).await.unwrap());
        assert!(!fence_overage(&pool, "s", "overage", 20).await.unwrap());
        assert_eq!(
            guard_request(&pool, "s").await,
            Guard::Fenced {
                reason: "provider overage fence"
            }
        );
        // Only harness fences are the owner's "resume" to lift.
        assert!(!resume(&pool).await.unwrap());
        assert!(!guard_request(&pool, "s").await.allow());
        observe_failure(&pool, "h", None, "extra usage billing is active")
            .await
            .unwrap();
        assert!(hold(&pool, "h", None).await.unwrap().is_some());
        assert_eq!(hold(&pool, "other", None).await.unwrap(), None);
        assert!(resume(&pool).await.unwrap());
        assert_eq!(hold(&pool, "h", None).await.unwrap(), None);
    }

    /// A used-up quota is a limit also when it only blocks the lane of its task, which holds no
    /// other run. An ordinary failure is none.
    #[tokio::test]
    async fn a_failed_run_says_whether_it_met_a_limit() {
        let pool = crate::storage::memory().await.unwrap();
        let goal = pinned_goal(&pool, "provider/large").await;
        for (goal, message, limit) in [
            (Some(goal.as_str()), "no answer", false),
            (Some(goal.as_str()), "429 quota exceeded", true),
            (None, "no answer", false),
            (None, "429 quota exceeded", true),
            (None, "Credit balance is too low", true),
            (None, "RESOURCE_EXHAUSTED: try again later", true),
        ] {
            let met = observe_failure(&pool, "h", goal, message).await.unwrap();
            assert_eq!(met, limit, "{goal:?} {message}");
            let fenced = !guard_request(&pool, &harness_session("h")).await.allow();
            assert_eq!(fenced, limit && goal.is_none(), "{goal:?} {message}");
            resume(&pool).await.unwrap();
        }
    }

    /// Only repeated offers fence a harness: neither one question with such words nor any number
    /// of requests to run something does.
    #[tokio::test]
    async fn a_harness_is_fenced_by_repeated_offers_and_not_by_permission_requests() {
        let pool = crate::storage::memory().await.unwrap();
        for (id, kind) in [
            ("p1", "permission"),
            ("p2", "approval"),
            ("p3", "permission"),
        ] {
            let prompt = serde_json::json!({
                "request_kind": kind,
                "title": "Run: rg \"switch account\"",
            });
            let refusal = observe_question(&pool, "h", id, &prompt).await.unwrap();
            assert_eq!(refusal, None, "{kind}");
        }
        let prompt = serde_json::json!({
            "request_kind": "question",
            "title": "Buy credits to continue?",
        });
        for (id, fenced) in [("q1", false), ("q2", false), ("q3", true)] {
            let refusal = observe_question(&pool, "h", id, &prompt).await.unwrap();
            assert_eq!(refusal, Some(Refusal::CreditPurchase));
            let held = hold(&pool, "h", None).await.unwrap();
            assert_eq!(held.is_some(), fenced, "{id}");
        }
    }

    /// A job cut short ends without another wake of the scheduler, which forwards the line.
    #[tokio::test]
    async fn a_line_for_the_owner_wakes_the_scheduler() {
        let pool = crate::storage::memory().await.unwrap();
        tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
            .await
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::schedule::scheduler_wake().notified(),
        )
        .await
        .expect("the scheduler is woken");
    }

    #[tokio::test]
    async fn a_standby_keeps_its_lines_for_the_holder() {
        let pool = crate::storage::memory().await.unwrap();
        tell_job_held(&pool, "digest", "over the limit", true)
            .await
            .unwrap();
        let standby: crate::holder::HolderGate = std::sync::Arc::new(|| false);
        let sent = crate::holder::scope(standby, send_notices(&pool, "slack:C:U")).await;
        assert_eq!(sent.unwrap(), 0);
        assert_eq!(waiting_notices(&pool).await.unwrap().len(), 1);
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1);
        assert!(waiting_notices(&pool).await.unwrap().is_empty());
    }

    /// A line in the outbox of a holder that lost its place is handed on as long as nothing of it
    /// was posted, and goes back to that outbox when the place returns. The language of the error
    /// it quotes withholds it from nobody.
    #[tokio::test]
    async fn a_queued_line_is_kept_until_its_message_is_delivered() {
        let pool = crate::storage::memory().await.unwrap();
        let why = "the model stream ended before the reply was complete because the network \
                   connection to the provider was lost and could not be opened again in time";
        tell_job_cut_short(&pool, "digest", "run-1", why)
            .await
            .unwrap();
        let live = async || {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM chat_outbox WHERE cancelled_at IS NULL",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        for _ in 0..2 {
            assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1);
            assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0);
            assert!(waiting_notices(&pool).await.unwrap().is_empty());
            assert_eq!(live().await, 1, "it is queued once");
            assert!(!withdraw_notices(&pool).await.unwrap());
            assert_eq!(waiting_notices(&pool).await.unwrap().len(), 1);
            assert_eq!(live().await, 0);
        }
        send_notices(&pool, "slack:C:U").await.unwrap();
        sqlx::query("UPDATE chat_outbox SET delivered_at = ?")
            .bind(crate::storage::now_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        assert!(!withdraw_notices(&pool).await.unwrap());
        assert!(waiting_notices(&pool).await.unwrap().is_empty());
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0);
        assert_eq!(live().await, 1);
    }

    /// Two events are told in the same words, whether the first message is delivered yet or not:
    /// two runs cut short, two fences of a harness, two resumes that did not count. Each event is
    /// told once.
    #[tokio::test]
    async fn two_events_with_the_same_words_are_both_told() {
        for deliver_first in [false, true] {
            let pool = crate::storage::memory().await.unwrap();
            let queued = async || {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM chat_outbox")
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            };
            for (event, again) in [(1, false), (2, false), (2, true)] {
                if !again {
                    resume(&pool).await.unwrap();
                }
                let run = format!("run-{event}");
                tell_job_cut_short(&pool, "digest", &run, "out of quota")
                    .await
                    .unwrap();
                let fenced = fence_overage(&pool, "harness:omo", "overage", event).await;
                assert_eq!(fenced.unwrap(), !again);
                let mut conn = pool.acquire().await.unwrap();
                tell_resume_overruled(&mut conn, &format!("a:{event}"))
                    .await
                    .unwrap();
                drop(conn);
                send_notices(&pool, "slack:C:U").await.unwrap();
                assert_eq!(queued().await, event * 3);
                if deliver_first {
                    sqlx::query("UPDATE chat_outbox SET delivered_at = ?")
                        .bind(crate::storage::now_rfc3339())
                        .execute(&pool)
                        .await
                        .unwrap();
                }
            }
        }
    }

    /// A messenger that refuses every post for good while `refusing`.
    #[derive(Default)]
    struct Blocked {
        refusing: std::sync::atomic::AtomicBool,
        asked: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::chat::router::Outbound for Blocked {
        async fn send(
            &self,
            _session: &crate::chat::session::SessionKey,
            _text: &str,
        ) -> Result<()> {
            use std::sync::atomic::Ordering::SeqCst;
            self.asked.fetch_add(1, SeqCst);
            if self.refusing.load(SeqCst) {
                return Err(HubError::TelegramRefused {
                    code: 403,
                    description: "bot was blocked by the user".to_owned(),
                });
            }
            Ok(())
        }
    }

    /// A line whose message the messenger refused, or that found no messenger until its time was
    /// up, is posted again after a pause, until it is delivered and never after that.
    #[tokio::test]
    async fn a_line_whose_post_failed_for_good_is_posted_again_later() {
        use crate::chat::reply::{drain, note_owner_address, with_transport, OUTBOX_MAX_AGE};
        use crate::chat::session::SessionKey;
        use std::sync::atomic::Ordering::SeqCst;
        let chat = SessionKey::new("slack", None::<String>, "U", None::<String>, "U");
        let chat = chat.storage_key();
        let ago = |minutes| (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
        for refused in [true, false] {
            let pool = crate::storage::memory().await.unwrap();
            let messenger = std::sync::Arc::new(Blocked::default());
            messenger.refusing.store(refused, SeqCst);
            // One pass of the watch, which queues, and one of the outbox, which posts.
            let pass = async || {
                with_transport(messenger.clone(), async {
                    send_notices(&pool, "owner").await.unwrap();
                    drain(&pool, None, chrono::Duration::zero(), OUTBOX_MAX_AGE)
                        .await
                        .unwrap();
                })
                .await;
                messenger.asked.load(SeqCst)
            };
            let failed_since = async |minutes| {
                let failed = "UPDATE chat_outbox SET failed_at = ? WHERE failed_at IS NOT NULL";
                let failed = sqlx::query(failed)
                    .bind(ago(minutes))
                    .execute(&pool)
                    .await
                    .unwrap();
                assert_eq!(failed.rows_affected(), 1);
            };
            tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
                .await
                .unwrap();
            let mut asked = 0;
            if refused {
                note_owner_address(&pool, &chat).await.unwrap();
                asked += 1;
                assert_eq!(pass().await, asked);
                failed_since(61).await;
                pass().await;
                asked += 1;
                assert_eq!(pass().await, asked, "still refused, it fails again");
            } else {
                assert_eq!(pass().await, asked, "no messenger knows the owner yet");
                sqlx::query("UPDATE chat_outbox SET created_at = ?1, report_not_before = ?1")
                    .bind(ago(8 * 24 * 60))
                    .execute(&pool)
                    .await
                    .unwrap();
                assert_eq!(pass().await, asked, "its time is up");
                note_owner_address(&pool, &chat).await.unwrap();
            }
            messenger.refusing.store(false, SeqCst);
            failed_since(59).await;
            for _ in 0..2 {
                assert_eq!(pass().await, asked, "the pause is not over");
            }
            failed_since(61).await;
            pass().await;
            for _ in 0..3 {
                assert_eq!(pass().await, asked + 1, "it is posted once");
            }
            assert!(is_delivered(&pool, "cut-job:digest:run-1").await.unwrap());
        }
    }

    /// A line that has yet to be posted goes to the chat the owner has now, once, whatever became of
    /// its post to the one before. One that is being posted there, or may have been, stays.
    #[tokio::test]
    async fn an_undelivered_line_follows_the_owner_to_his_new_chat() {
        use crate::chat::reply::with_transport;
        use crate::chat::session::SessionKey;
        use std::sync::atomic::Ordering::SeqCst;
        let chat = |platform: &str| {
            SessionKey::new(platform, None::<String>, "U", None::<String>, "U").storage_key()
        };
        let (before, now) = (chat("slack"), chat("telegram"));
        for (post, follows) in [
            ("failed", true),
            ("withdrawn", true),
            ("failure = 'no transport', failed_at = NULL", true),
            ("failed_at = NULL, rerouted_from = 'owner'", true),
            ("failed_at = NULL, send_uncertain_at = 'x'", false),
            (
                "failed_at = NULL, send_claim = 'c', send_claim_until = '2999-01-01T00:00:00Z'",
                false,
            ),
        ] {
            let pool = crate::storage::memory().await.unwrap();
            let messenger = std::sync::Arc::new(Blocked::default());
            messenger.refusing.store(true, SeqCst);
            tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
                .await
                .unwrap();
            with_transport(messenger.clone(), send_notices(&pool, &before))
                .await
                .unwrap();
            assert_eq!(messenger.asked.load(SeqCst), 1);
            match post {
                "failed" => {}
                "withdrawn" => assert!(!withdraw_notices(&pool).await.unwrap()),
                state => {
                    sqlx::query(&format!("UPDATE chat_outbox SET {state}"))
                        .execute(&pool)
                        .await
                        .unwrap();
                }
            }
            messenger.refusing.store(false, SeqCst);
            for _ in 0..2 {
                with_transport(messenger.clone(), send_notices(&pool, &now))
                    .await
                    .unwrap();
                let asked = messenger.asked.load(SeqCst);
                assert_eq!(asked, 1 + usize::from(follows), "{post}");
            }
            let live: Vec<(String, String)> = sqlx::query_as(
                "SELECT session_key, platform FROM chat_outbox WHERE cancelled_at IS NULL",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            let (chat, platform) = if follows {
                (&now, "telegram")
            } else {
                (&before, "slack")
            };
            assert_eq!(live, [(chat.clone(), platform.to_owned())], "{post}");
        }
    }

    /// The reason the lane of [`pinned_goal`] waits.
    async fn goal_waits(pool: &SqlitePool, reason: Option<&str>) {
        let reason = reason.map(|why| format!("{RUN_HELD}{why}"));
        crate::lanes::guard::set_queued_reason(pool, "ledger", reason.as_deref())
            .await
            .unwrap();
    }

    /// The lines of what waits here now.
    async fn waiting_here(pool: &SqlitePool) -> Vec<(String, String)> {
        waits(&mut pool.acquire().await.unwrap()).await.unwrap()
    }

    /// The messages in the outbox that are neither cancelled nor delivered.
    async fn unposted(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT text FROM chat_outbox
              WHERE cancelled_at IS NULL AND delivered_at IS NULL ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// A waiting task has one line, with the reason it waits now, whichever agent it waits for. It
    /// is sent only while the task waits: not once it runs, is paused or is over.
    #[tokio::test]
    async fn a_waiting_task_is_told_only_while_it_waits() {
        for over in [
            "UPDATE supervisor_goals SET run_state = 'running'",
            "UPDATE lanes SET status = 'closed';
             UPDATE supervisor_goals SET run_state = 'completed'",
            "UPDATE supervisor_goals SET run_state = 'paused'",
            "UPDATE lanes SET queued_reason = NULL",
            "UPDATE lanes SET queued_reason = 'RUN_QUEUED: no slot is free'",
        ] {
            let pool = crate::storage::memory().await.unwrap();
            pinned_goal(&pool, "provider/large").await;
            for why in ["harness omo is not installed", "harness claude is fenced"] {
                goal_waits(&pool, Some(why)).await;
                for _ in 0..2 {
                    send_notices(&pool, "slack:C:U").await.unwrap();
                }
                let posts = unposted(&pool).await;
                assert_eq!(posts.len(), 1, "{posts:?}");
                assert!(posts[0].contains(why), "{posts:?}");
            }
            sqlx::raw_sql(over).execute(&pool).await.unwrap();
            // The outbox asks before it posts, also between two passes that queue.
            drop_ended_waits(&pool).await.unwrap();
            assert!(unposted(&pool).await.is_empty(), "{over}");
            assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0, "{over}");
        }
    }

    /// The goal of a delivery is completed already; its held review is told all the same.
    #[tokio::test]
    async fn a_held_delivery_review_is_told_while_it_waits() {
        let pool = crate::storage::memory().await.unwrap();
        let goal = pinned_goal(&pool, "provider/large").await;
        goal_waits(&pool, Some("over the limit")).await;
        sqlx::raw_sql(
            "UPDATE lanes SET status = 'verified_done';
             UPDATE supervisor_goals SET run_state = 'completed'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO supervisor_deliveries(goal_id, mode, state, head, created_at, updated_at)
             VALUES(?, 'local', 'reviewing', 'abc', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(&goal)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(waiting_here(&pool).await.len(), 1);
        sqlx::query("UPDATE supervisor_deliveries SET state = 'landing'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(waiting_here(&pool).await.is_empty());
    }

    /// Only a delivered line counts as told: a wait whose message was taken back is told when it
    /// comes again on the same day, one that was told is not, also after a run in between.
    #[tokio::test]
    async fn a_wait_is_told_once_a_day_and_only_its_delivery_counts() {
        let pool = crate::storage::memory().await.unwrap();
        pinned_goal(&pool, "provider/large").await;
        let day = chrono::Utc::now().date_naive();
        for _ in 0..2 {
            goal_waits(&pool, Some("over the limit")).await;
            assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1);
            goal_waits(&pool, None).await;
            assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0);
            assert!(unposted(&pool).await.is_empty());
        }
        goal_waits(&pool, Some("over the limit")).await;
        send_notices(&pool, "slack:C:U").await.unwrap();
        sqlx::query("UPDATE chat_outbox SET delivered_at = 'x' WHERE cancelled_at IS NULL")
            .execute(&pool)
            .await
            .unwrap();
        send_notices(&pool, "slack:C:U").await.unwrap();
        goal_waits(&pool, None).await;
        send_notices(&pool, "slack:C:U").await.unwrap();
        goal_waits(&pool, Some("another limit")).await;
        send_notices(&pool, "slack:C:U").await.unwrap();
        let posts = unposted(&pool).await;
        // Midnight may fall in between.
        assert!(
            posts.is_empty() || chrono::Utc::now().date_naive() != day,
            "{posts:?}"
        );
    }

    /// Asks for a check as `cause` and `purpose` do; `why` no core could do it, or `None`.
    async fn ask_check(
        pool: &SqlitePool,
        cause: crate::usage::CallCause,
        purpose: crate::judge::Purpose,
        why: Option<&str>,
    ) {
        let asked = crate::usage::with_purpose(purpose.as_str(), note_check(pool, why));
        crate::usage::with_cause(cause, asked).await.unwrap();
    }

    /// The grading of a task is repeated by itself: the line names the task and is true only while
    /// the grading waits. Nothing is kept as missed.
    #[tokio::test]
    async fn a_held_grading_waits_with_its_task() {
        use crate::judge::Purpose;
        let pool = crate::storage::memory().await.unwrap();
        let goal = pinned_goal(&pool, "provider/large").await;
        let cause = crate::usage::CallCause::new("wake:turn_settled").goal(&goal, None);
        let held = |why| ask_check(&pool, cause.clone(), Purpose::GapAssess, why);
        for over in [
            None,
            Some("UPDATE supervisor_goals SET verify_judge_retry_at_ms = NULL"),
            Some("UPDATE supervisor_goals SET run_state = 'running'"),
        ] {
            sqlx::raw_sql(
                "UPDATE supervisor_goals SET run_state = 'verifying';
                 UPDATE supervisor_goals SET verify_judge_retry_at_ms = 1",
            )
            .execute(&pool)
            .await
            .unwrap();
            held(Some("over the limit")).await;
            let waiting = waiting_here(&pool).await;
            assert_eq!(waiting.len(), 1, "{waiting:?}");
            assert!(waiting[0].0.starts_with(&format!("wait:goal:{goal}:")));
            assert!(waiting[0].1.contains("ledger"), "{waiting:?}");
            assert!(waiting[0].1.contains("over the limit"), "{waiting:?}");
            assert!(waiting_notices(&pool).await.unwrap().is_empty());
            match over {
                None => held(None).await,
                Some(over) => {
                    sqlx::raw_sql(over).execute(&pool).await.unwrap();
                }
            }
            assert!(waiting_here(&pool).await.is_empty(), "{over:?}");
        }
    }

    /// A check that nobody repeats is an event even when it was asked for a task. The owner's own
    /// question is answered with the error.
    #[tokio::test]
    async fn only_a_check_that_is_not_repeated_is_kept_as_missed() {
        use crate::judge::Purpose;
        use crate::usage::CallCause;
        let pool = crate::storage::memory().await.unwrap();
        let goal = pinned_goal(&pool, "provider/large").await;
        let why = Some("over the limit");
        for cause in ["owner_assess", "owner_probe"] {
            let cause = CallCause::new(cause).goal(&goal, None);
            ask_check(&pool, cause, Purpose::GapAssess, why).await;
        }
        assert!(waiting_here(&pool).await.is_empty());
        let inbox = || CallCause::new("judge:inbox_class");
        ask_check(&pool, inbox(), Purpose::InboxClass, why).await;
        assert_eq!(waiting_here(&pool).await.len(), 1);
        assert!(waiting_notices(&pool).await.unwrap().is_empty());
        let wake = CallCause::new("wake:turn_settled").goal(&goal, None);
        ask_check(&pool, wake, Purpose::LessonAuthor, why).await;
        ask_check(&pool, inbox(), Purpose::InboxClass, None).await;
        assert!(waiting_here(&pool).await.is_empty());
        let missed = waiting_notices(&pool).await.unwrap();
        assert_eq!(missed.len(), 1, "{missed:?}");
        assert!(missed[0].0.starts_with("held-check:"), "{missed:?}");
    }

    /// Of tasks and checks a standby hands over events only. The holder tells what waits on
    /// itself; what the database it took over says of the other computer is forgotten until it
    /// finds out itself.
    #[tokio::test]
    async fn what_waits_on_a_standby_is_not_told() {
        let pool = crate::storage::memory().await.unwrap();
        pinned_goal(&pool, "provider/large").await;
        goal_waits(&pool, Some("harness omo is not installed")).await;
        let cause = crate::usage::CallCause::new(crate::lanes::kibitzer::CAUSE);
        let held = note_check(&pool, Some("signed out"));
        crate::usage::with_cause(cause, held).await.unwrap();
        assert!(waiting_notices(&pool).await.unwrap().is_empty());
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 2);
        assert!(!withdraw_notices(&pool).await.unwrap());
        assert!(unposted(&pool).await.is_empty());
        assert!(waiting_notices(&pool).await.unwrap().is_empty());
        forget_holds(&pool).await.unwrap();
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0);
    }

    /// A stop is the owner's own: nothing that waits is told while it stands.
    #[tokio::test]
    async fn nothing_that_waits_is_told_under_a_stop() {
        let pool = crate::storage::memory().await.unwrap();
        pinned_goal(&pool, "provider/large").await;
        goal_waits(&pool, Some("over the limit")).await;
        assert_eq!(waiting_here(&pool).await.len(), 1);
        crate::supervisor::owner_commands::stop_all(&pool)
            .await
            .unwrap();
        assert!(waiting_here(&pool).await.is_empty());
        resume(&pool).await.unwrap();
        goal_waits(&pool, Some(STOPPED)).await;
        assert!(waiting_here(&pool).await.is_empty());
    }

    /// Each chat with a message that got no answer has a line of its own, kept until it is
    /// delivered. What the owner stopped himself is not reported back.
    #[tokio::test]
    async fn each_unanswered_chat_is_kept_until_it_is_told() {
        use crate::chat::session::SessionKey;
        let pool = crate::storage::memory().await.unwrap();
        let chat = |channel: &str| SessionKey::new("slack", Some("T1"), channel, None::<&str>, "U");
        for channel in ["C1", "C2"] {
            tell_chat_unanswered(&pool, &chat(channel), "over the limit")
                .await
                .unwrap();
        }
        tell_chat_unanswered(&pool, &chat("C3"), STOPPED)
            .await
            .unwrap();
        assert!(waiting_here(&pool).await.is_empty());
        assert_eq!(waiting_notices(&pool).await.unwrap().len(), 2);
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 2);
        drop_ended_waits(&pool).await.unwrap();
        let posts = unposted(&pool).await;
        assert_eq!(posts.len(), 2, "{posts:?}");
        assert!(posts[0].contains("C1") && posts[1].contains("C2"));
    }

    /// The day's end of a job that was to be tried again is told besides, not taken for the same.
    #[tokio::test]
    async fn that_a_held_job_is_over_is_told_after_that_it_waits() {
        let pool = crate::storage::memory().await.unwrap();
        for again in [true, true, false] {
            tell_job_held(&pool, "digest", "over the limit", again)
                .await
                .unwrap();
        }
        let lines = waiting_notices(&pool).await.unwrap();
        let over = |key: &str| key.ends_with(":over");
        assert_eq!(lines.iter().filter(|(key, _)| over(key)).count(), 1);
        assert!(lines.iter().any(|(key, _)| !over(key)), "{lines:?}");
    }

    /// The skipped runs of a recurring job are events: each is kept and sent, however late.
    #[tokio::test]
    async fn each_skipped_run_is_sent_however_late() {
        let pool = crate::storage::memory().await.unwrap();
        for day in ["01", "03", "02"] {
            let key = format!("held-job:digest:2026-01-{day}");
            assert!(!take_notice(&pool, &key, "held").await.unwrap());
            assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1, "{key}");
            assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0, "{key}");
        }
        assert_eq!(unposted(&pool).await.len(), 3);
    }

    /// An event is told however late, with its time.
    #[tokio::test]
    async fn a_line_about_an_event_names_its_time() {
        let pool = crate::storage::memory().await.unwrap();
        let day = || crate::locale::current().format(chrono::Utc::now(), "%Y-%m-%d");
        let date = |day: String| day.split(' ').next().unwrap().to_owned();
        let before = date(day());
        tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
            .await
            .unwrap();
        fence_overage(&pool, "harness:omo", "overage", 1)
            .await
            .unwrap();
        let after = date(day());
        let waiting = waiting_notices(&pool).await.unwrap();
        assert_eq!(waiting.len(), 2);
        for (_, text) in waiting {
            assert!(text.contains(&before) || text.contains(&after), "{text}");
            assert!(!undated(&text).contains(&before), "{text}");
        }
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 2);
    }

    /// The withdrawn message of a line may be pruned before this computer holds the bot again: the
    /// line is queued anew.
    #[tokio::test]
    async fn a_line_whose_withdrawn_message_was_pruned_is_still_sent() {
        let pool = crate::storage::memory().await.unwrap();
        tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
            .await
            .unwrap();
        send_notices(&pool, "slack:C:U").await.unwrap();
        assert!(!withdraw_notices(&pool).await.unwrap());
        sqlx::query("DELETE FROM chat_outbox")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1);
        let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(queued, 1);
    }

    /// A line that is being posted, or whose post has no known outcome, is not handed on.
    #[tokio::test]
    async fn a_line_that_may_be_posted_is_not_handed_on() {
        let pool = crate::storage::memory().await.unwrap();
        tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
            .await
            .unwrap();
        send_notices(&pool, "slack:C:U").await.unwrap();
        for (year, posting) in [(2999, true), (2020, false)] {
            sqlx::query(
                "UPDATE chat_outbox SET send_claim = 'c', send_inflight = 0, send_claim_until = ?",
            )
            .bind(format!("{year}-01-01T00:00:00Z"))
            .execute(&pool)
            .await
            .unwrap();
            assert_eq!(withdraw_notices(&pool).await.unwrap(), posting);
            assert!(waiting_notices(&pool).await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_line_of_a_standby_is_kept_once_and_its_fence_is_lifted_once() {
        let pool = crate::storage::memory().await.unwrap();
        for _ in 0..2 {
            let told = take_notice(&pool, "fence:omo:m-s:1", "fenced").await;
            assert!(!told.unwrap());
        }
        assert_eq!(waiting_notices(&pool).await.unwrap().len(), 1);
        assert!(harness_fenced(&pool).await.unwrap());
        assert!(resume(&pool).await.unwrap());
        // The same line offered again is no new fence, and nobody is told of a lifted one.
        let told = take_notice(&pool, "fence:omo:m-s:1", "fenced").await;
        assert!(told.unwrap());
        assert!(waiting_notices(&pool).await.unwrap().is_empty());
        assert!(!harness_fenced(&pool).await.unwrap());
        assert!(!resume(&pool).await.unwrap());
        // Another harness of that computer, fenced later.
        take_notice(&pool, "fence:claude:m-s:2", "fenced")
            .await
            .unwrap();
        assert!(resume(&pool).await.unwrap());
    }

    /// A messenger that takes a post once `open` lets it.
    struct Messenger {
        asked: tokio::sync::Notify,
        open: tokio::sync::Semaphore,
        taken: std::sync::atomic::AtomicUsize,
    }

    impl Messenger {
        fn new(open: usize) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                asked: tokio::sync::Notify::new(),
                open: tokio::sync::Semaphore::new(open),
                taken: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    #[async_trait::async_trait]
    impl crate::chat::router::Outbound for Messenger {
        async fn send(
            &self,
            _session: &crate::chat::session::SessionKey,
            _text: &str,
        ) -> Result<()> {
            self.asked.notify_one();
            self.open.acquire().await.unwrap().forget();
            self.taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    /// The answer that takes a standby's line says that it is delivered as soon as the messenger
    /// took it. One that takes too long is answered "not yet" and still posted, once.
    #[tokio::test]
    async fn a_standby_hears_of_the_delivery_with_the_answer_that_takes_its_line() {
        use crate::chat::session::SessionKey;
        use std::time::Duration;
        const LONG: Duration = Duration::from_secs(30);
        let owner = SessionKey::new("slack", None::<String>, "U", None::<String>, "U");
        let owner = owner.storage_key();
        for slow in [false, true] {
            let pool = crate::storage::memory().await.unwrap();
            let messenger = Messenger::new(usize::from(!slow));
            let offer = async |within: Duration| {
                let taken = take_notice(&pool, "cut-job:digest:r", "cut short").await;
                if taken.unwrap() {
                    return true;
                }
                let answer = deliver_notice(&pool, &owner, "cut-job:digest:r", within);
                let answer = crate::chat::reply::with_transport(messenger.clone(), answer).await;
                answer.unwrap()
            };
            if slow {
                assert!(!offer(Duration::ZERO).await);
                let asked = tokio::time::timeout(LONG, messenger.asked.notified());
                asked.await.expect("the line is posted all the same");
                messenger.open.add_permits(1);
            }
            for _ in 0..2 {
                assert!(offer(LONG).await);
            }
            let taken = messenger.taken.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(taken, 1);
            assert!(waiting_notices(&pool).await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn quota_block_emits_one_lead_notice_and_marks_the_lane() {
        let pool = crate::storage::memory().await.unwrap();
        crate::lanes::state::insert_lane(&pool, "ledger", "ledger", "lead", "/tmp", "done")
            .await
            .unwrap();
        assert!(mark_quota_blocked(&pool, "ledger", "429", 10)
            .await
            .unwrap());
        assert!(!mark_quota_blocked(&pool, "ledger", "429", 20)
            .await
            .unwrap());
        assert!(lane_quota_blocked(&pool, "ledger").await);
        assert!(session_quota_blocked(&pool, "lead").await);
        let kind: Vec<String> =
            sqlx::query_scalar("SELECT kind FROM lane_events WHERE lane_key = 'ledger'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(kind, vec![QUOTA_NOTICE_EVENT.to_owned()]);
    }

    /// How many times the lead was told of a used-up quota.
    async fn quota_notices(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = ?")
            .bind(QUOTA_NOTICE_EVENT)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// The owner's "resume" lifts the block of a lane and says so. A block after it is told again.
    #[tokio::test]
    async fn a_resume_lifts_the_quota_block_of_a_lane() {
        let pool = crate::storage::memory().await.unwrap();
        let goal = pinned_goal(&pool, "provider/large").await;
        for told in [1, 2] {
            observe_failure(&pool, "h", Some(&goal), "Credit balance is too low")
                .await
                .unwrap();
            assert!(lane_quota_blocked(&pool, "ledger").await);
            assert_eq!(quota_notices(&pool).await, told);
            assert!(resume(&pool).await.unwrap());
            assert!(!lane_quota_blocked(&pool, "ledger").await);
            assert!(!session_quota_blocked(&pool, "lead").await);
            assert!(!resume(&pool).await.unwrap());
        }
    }

    /// A later check of the task that succeeds lifts the block of its lane; one of no task does
    /// not.
    #[tokio::test]
    async fn a_later_check_that_succeeds_lifts_the_quota_block_of_its_lane() {
        use crate::supervisor::core_agent::SupervisorCore;
        use crate::usage::CallCause;
        let pool = crate::storage::memory().await.unwrap();
        let goal = pinned_goal(&pool, "provider/large").await;
        set_pinned_model(&pool, "ledger", None).await.unwrap();
        let (core, _, _data) = crate::supervisor::fake_core_host::core(&pool).await;
        let check = async |cause: CallCause, prompt: &str| {
            let asked = core.decide(prompt, std::time::Duration::from_secs(30));
            crate::usage::with_cause(cause, asked).await.is_ok()
        };
        let graded = || CallCause::new("wake:turn_settled").goal(&goal, None);
        assert!(!check(graded(), "OVER_QUOTA").await);
        assert!(lane_quota_blocked(&pool, "ledger").await);
        assert!(check(CallCause::new("judge:inbox_class"), "sort").await);
        assert!(lane_quota_blocked(&pool, "ledger").await);
        assert!(check(graded(), "grade").await);
        assert!(!lane_quota_blocked(&pool, "ledger").await);
        assert!(!session_quota_blocked(&pool, "lead").await);
    }

    /// A lane whose checks the fallback does after the core met its limit is not blocked, and its
    /// lead is told of the limit once, until a check meets none.
    #[tokio::test]
    async fn a_fallback_lifts_the_quota_block_without_a_notice_for_each_check() {
        let pool = crate::storage::memory().await.unwrap();
        let goal = pinned_goal(&pool, "provider/large").await;
        for (met_limit, told) in [(true, 1), (true, 1), (false, 1), (true, 2)] {
            observe_failure(&pool, "h", Some(&goal), "429 quota exceeded")
                .await
                .unwrap();
            assert_eq!(quota_notices(&pool).await, told);
            observe_success(&pool, &goal, met_limit).await.unwrap();
            assert!(!lane_quota_blocked(&pool, "ledger").await);
        }
    }

    /// A goal in a lane pinned to `model`; its id is the same in every database.
    async fn pinned_goal(pool: &SqlitePool, model: &str) -> String {
        let identity = crate::supervisor::ensure_identity(pool, "owner")
            .await
            .unwrap();
        crate::supervisor::create_project(pool, &identity.supervisor_id, "repo", "git:repo")
            .await
            .unwrap();
        crate::lanes::state::insert_lane(pool, "ledger", "ledger", "lead", "/tmp", "done")
            .await
            .unwrap();
        set_pinned_model(pool, "ledger", Some(model)).await.unwrap();
        sqlx::query(
            "INSERT INTO lane_goal(lane_key, updated_at) VALUES('ledger', '2026-01-01T00:00:00Z')",
        )
        .execute(pool)
        .await
        .unwrap();
        let goal = "5b0e4c1e-7a2f-4d0c-9a53-0c1d2e3f4a5b".to_owned();
        sqlx::query(
            "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key, owner_principal, run_state, created_at, updated_at)
             SELECT ?, i.supervisor_id, p.project_id, 'ledger', i.owner_principal, 'ready', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
             FROM supervisor_identity i JOIN supervisor_projects p ON p.supervisor_id = i.supervisor_id",
        )
        .bind(&goal)
        .execute(pool)
        .await
        .unwrap();
        goal
    }

    #[tokio::test]
    async fn a_pinned_lane_requests_its_model_or_does_not_run() {
        let pool = crate::storage::memory().await.unwrap();
        const PIN: &str = "provider/large";
        assert_eq!(model_for(&pool, None, "h", &[]).await.unwrap(), Ok(None));
        let goal = pinned_goal(&pool, PIN).await;
        let model = |listed: Vec<String>| {
            let (pool, goal) = (pool.clone(), goal.clone());
            async move { model_for(&pool, Some(&goal), "h", &listed).await.unwrap() }
        };
        assert_eq!(model(vec![PIN.into()]).await, Ok(Some(PIN.to_owned())));
        let refused = model(vec!["provider/small".into()]).await.unwrap_err();
        assert!(refused.starts_with("MODEL_PIN_MISMATCH"), "{refused}");
    }

    #[tokio::test]
    async fn a_lane_pin_is_persisted_and_read_back() {
        let pool = crate::storage::memory().await.unwrap();
        crate::lanes::state::insert_lane(&pool, "ledger", "ledger", "lead", "/tmp", "done")
            .await
            .unwrap();
        assert_eq!(pinned_model(&pool, "ledger").await.unwrap(), None);
        set_pinned_model(&pool, "ledger", Some("mahoquot/gpt-6-astra"))
            .await
            .unwrap();
        assert_eq!(
            pinned_model(&pool, "ledger").await.unwrap().as_deref(),
            Some("mahoquot/gpt-6-astra")
        );
        set_pinned_model(&pool, "ledger", None).await.unwrap();
        assert_eq!(pinned_model(&pool, "ledger").await.unwrap(), None);
    }

    #[test]
    fn free_text_spend_offers_are_recognized() {
        assert!(text_offers_spend("please Enable overage billing now"));
        assert!(text_offers_spend("buy credit to continue"));
        assert!(!text_offers_spend("the model answered with a summary"));
    }

    #[test]
    fn account_switch_requires_owner_chain_or_manual_launch() {
        let chain = vec!["primary".to_owned(), "secondary".to_owned()];
        assert_eq!(
            authorize_account_switch("unit-test-provider", "secondary", &[], false),
            Err(Refusal::AccountSwitch)
        );
        assert_eq!(account_fallback_chain("unit-test-provider", &chain), chain);
        assert_eq!(
            authorize_account_switch("unit-test-provider", "secondary", &chain, false),
            Ok(())
        );
        assert_eq!(
            authorize_account_switch("unit-test-provider", "other", &chain, false),
            Err(Refusal::AccountSwitch)
        );
        assert_eq!(
            authorize_account_switch("unit-test-provider", "other", &[], true),
            Ok(())
        );
        assert!(refuse(Refusal::CreditPurchase).is_err());
        assert!(refuse(Refusal::QuotaReset).is_err());
        assert!(refuse(Refusal::OverageEnable).is_err());
    }

    #[tokio::test]
    async fn summary_and_account_migrations_upgrade_from_0074() {
        let pool = crate::storage::memory().await.unwrap();
        for table in [
            "session_summaries",
            "summary_spend_ledger",
            "account_routing_state",
            "account_routing_events",
        ] {
            sqlx::query(&format!("DROP TABLE {table}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        // A database migrated by a build without 0075/0076 already ran every later migration
        // (0077+ ship on both lines): only these two are missing, and sqlx applies them out of
        // order without re-running the later ones.
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version IN (75, 76)")
            .execute(&pool)
            .await
            .unwrap();
        crate::storage::migrator().run(&pool).await.unwrap();
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version IN (75,76)")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 2);
        assert!(sqlx::query(
            "INSERT INTO summary_spend_ledger VALUES ('bad','2026-12-10','s',1,NULL,'invalid',0)"
        )
        .execute(&pool)
        .await
        .is_err());
        sqlx::query("INSERT INTO account_routing_state(provider, updated_at_ms) VALUES ('test',0)")
            .execute(&pool)
            .await
            .unwrap();
        let cursor: i64 =
            sqlx::query_scalar("SELECT round_robin_cursor FROM account_routing_state")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(cursor, 0);
    }

    #[tokio::test]
    async fn concurrent_summary_reservations_cannot_exceed_daily_cap() {
        let pool = crate::storage::memory().await.unwrap();
        let (a, b) = tokio::join!(
            reserve_summary_budget(&pool, "a", "2026-12-10", "s", 600_000, 0, None),
            reserve_summary_budget(&pool, "b", "2026-12-10", "s", 600_000, 0, None),
        );
        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
        assert!(
            matches!(a, Err(SummaryBudgetError::DailyCapExceeded))
                || matches!(b, Err(SummaryBudgetError::DailyCapExceeded))
        );
        let total: i64 =
            sqlx::query_scalar("SELECT SUM(reserved_microusd) FROM summary_spend_ledger")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(total, 600_000);
    }

    #[tokio::test]
    async fn summary_judge_cap_counts_outstanding_reservations() {
        let pool = crate::storage::memory().await.unwrap();
        reserve_summary_budget(&pool, "a", "day", "s", 300_000, 0, Some(500_000))
            .await
            .unwrap();
        assert!(matches!(
            reserve_summary_budget(&pool, "b", "day", "s", 300_000, 0, Some(500_000)).await,
            Err(SummaryBudgetError::JudgeCapExceeded)
        ));
        release_summary_budget(&pool, "a").await.unwrap();
        reserve_summary_budget(&pool, "b", "day", "s", 300_000, 0, Some(500_000))
            .await
            .unwrap();
        assert!(matches!(
            settle_summary_budget(&pool, "b", 300_001).await,
            Err(SummaryBudgetError::InvalidReservation)
        ));
        settle_summary_budget(&pool, "b", 200_000).await.unwrap();
        release_summary_budget(&pool, "b").await.unwrap();
        let row: (String, i64) = sqlx::query_as(
            "SELECT status, settled_microusd FROM summary_spend_ledger WHERE reservation_id = 'b'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, ("settled".to_owned(), 200_000));
        assert!(matches!(
            reserve_summary_budget(&pool, "c", "day", "s", 800_001, 0, None).await,
            Err(SummaryBudgetError::DailyCapExceeded)
        ));
        reserve_summary_budget(&pool, "c", "tomorrow", "s", 800_001, 0, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn unknown_summary_pricing_leaves_no_reservation() {
        let pool = crate::storage::memory().await.unwrap();
        let dispatch = async {
            let estimate = estimate_summary_cost_microusd("unknown/model", 10, 10)?;
            reserve_summary_budget(&pool, "unknown", "day", "s", estimate, 0, None).await
        }
        .await;
        assert!(matches!(
            dispatch,
            Err(SummaryBudgetError::UnknownModelPricing)
        ));
        assert_eq!(
            estimate_summary_cost_microusd("openai/gpt-4o-mini", 1_000_000, 1_000_000).unwrap(),
            750_000
        );
        assert_eq!(
            estimate_summary_cost_microusd("openai/gpt-4o-mini", 1, 0).unwrap(),
            1
        );
        assert!(matches!(
            estimate_summary_cost_microusd("openai/gpt-4o-mini", u64::MAX, u64::MAX),
            Err(SummaryBudgetError::InvalidCost)
        ));
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM summary_spend_ledger")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn the_hub_wide_model_is_kept_from_a_harness_that_does_not_take_it() {
        let pool = crate::storage::memory().await.unwrap();
        let listed = ["gemini-4-neon-high".to_owned()];
        let model = |name: &str| Some(name.to_owned());
        for _ in 0..2 {
            let given = hub_model_for(&pool, "agy", &listed, model("claude-opus-5-5"));
            assert_eq!(given.await.unwrap(), None);
        }
        let given = hub_model_for(&pool, "claude", &[], model("claude-opus-5-5"));
        assert_eq!(given.await.unwrap(), model("claude-opus-5-5"));
        assert_eq!(
            hub_model_for(&pool, "agy", &listed, None).await.unwrap(),
            None
        );
        let told: Vec<String> =
            sqlx::query_scalar("SELECT value FROM hub_meta WHERE instr(key, 'hub-model:') > 0")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(told.len(), 1, "{told:?}");
    }

    #[tokio::test]
    async fn failed_reservation_rolls_back_and_releases_connection() {
        let pool = crate::storage::memory().await.unwrap();
        reserve_summary_budget(&pool, "a", "day", "s", 1, 0, None)
            .await
            .unwrap();
        assert!(matches!(
            reserve_summary_budget(&pool, "a", "day", "s", 1, 0, None).await,
            Err(SummaryBudgetError::Database(_))
        ));
        assert!(matches!(
            reserve_summary_budget(&pool, "negative", "day", "s", -1, 0, None).await,
            Err(SummaryBudgetError::InvalidCost)
        ));
        reserve_summary_budget(&pool, "b", "day", "s", 1, 0, None)
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM summary_spend_ledger")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 2);
    }
}
