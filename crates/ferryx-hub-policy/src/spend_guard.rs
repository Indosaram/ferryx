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
use crate::runtime_signals::{announce_stop_change, stop_changes};
use crate::storage::WriteTx;
use crate::supervisor::owner_decision::{self, OwnerDecision};
use crate::supervisor::usage_limits::STOPPED;
use crate::supervisor::RUN_HELD;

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
    // D-3: an amount or a qualifier may stand between the verb and the credits ("Buy $20 of
    // usage credits now?"): a buying verb and credits in one sentence offer a purchase when the
    // sentence also names money or what the credits pay for. "Add a Credits section" does not.
    // "Top up" is a phrase, matched above.
    const BUYING: [&str; 3] = ["buy", "purchase", "add"];
    const PAID: [&str; 7] = [
        "usage", "extra", "account", "balance", "billing", "prepaid", "api",
    ];
    let purchase = lower.split(['\n', '.', '?', '!', ';']).any(|sentence| {
        let words: Vec<&str> = sentence
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        let money = sentence.contains(['$', '€', '£', '¥', '₩'])
            || words.iter().any(|word| {
                matches!(*word, "usd" | "eur" | "dollars" | "dollar") || PAID.contains(word)
            });
        sentence.contains("credit") && money && words.iter().any(|word| BUYING.contains(word))
    });
    purchase.then_some(Refusal::CreditPurchase)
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
    crate::lane_state::stop_clocks_in(&mut tx, lane, now_ms).await?;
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

/// The spend-guard session of `harness`, keyed by the pane agent it runs as: a fence raised on an
/// earlier host id (`claude-acp`) and one raised on the agent (`claude`) are the same agent's.
pub fn harness_session(harness: &str) -> String {
    format!(
        "{HARNESS_SESSION}{}",
        ferryx_hub_proto::harness::pane_agent(harness)
    )
}

/// The fence that holds `harness`: its own session's, or one an earlier build raised under a
/// harness id that reads as the same pane agent. A store that cannot be read holds it.
async fn harness_guard(pool: &SqlitePool, harness: &str) -> Guard {
    let own = guard_request(pool, &harness_session(harness)).await;
    if !own.allow() {
        return own;
    }
    let agent = ferryx_hub_proto::harness::pane_agent(harness);
    let rows: std::result::Result<Vec<(String, String)>, _> = sqlx::query_as(
        "SELECT session_key, reason FROM spend_guard_sessions
          WHERE fenced = 1 AND session_key LIKE ?",
    )
    .bind(format!("{HARNESS_SESSION}%"))
    .fetch_all(pool)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(_) => {
            return Guard::Fenced {
                reason: leak("unreadable"),
            }
        }
    };
    rows.into_iter()
        .find(|(key, _)| {
            key.strip_prefix(HARNESS_SESSION)
                .is_some_and(|stored| ferryx_hub_proto::harness::pane_agent(stored) == agent)
        })
        .map_or(Guard::Allow, |(_, reason)| Guard::Fenced {
            reason: leak(&reason),
        })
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
    Ok(match harness_guard(pool, harness).await {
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

/// What a harness question offers to spend, without recording it. A request to run something
/// offers nothing, whatever words it holds.
pub fn spend_offer(prompt: &serde_json::Value) -> Option<Refusal> {
    if matches!(
        prompt["request_kind"].as_str(),
        Some("permission" | "approval")
    ) {
        return None;
    }
    let asked = serde_json::json!({
        "type": "dialog",
        "title": prompt["title"],
        "message": prompt["message"],
        "text": crate::supervisor::owner_text::question_text(prompt),
    });
    classify(&asked)
}

/// Records a harness question that offers to spend; the run that asked it must end with the
/// returned refusal. A request to run something offers nothing, whatever words it holds.
pub async fn observe_question(
    pool: &SqlitePool,
    harness: &str,
    request_id: &str,
    prompt: &serde_json::Value,
) -> Result<Option<Refusal>> {
    let Some(refusal) = spend_offer(prompt) else {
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
    if harness_guard(pool, harness).await.allow() {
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
    crate::runtime_signals::poke_scheduler();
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
        crate::runtime_signals::poke_scheduler();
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
pub fn undated(line: &str) -> &str {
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
        crate::usage::DIGEST_CAUSE | crate::usage::KIBITZER_CAUSE => {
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
pub async fn waits(conn: &mut sqlx::SqliteConnection) -> Result<Vec<(String, String)>> {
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
    for (job, why) in crate::ports::ports().held_once_jobs(conn).await? {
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
    Ok(why.contains(STOPPED) || crate::control_state::supervisor_stopped(pool).await?)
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
    if crate::control_state::supervisor_stopped(pool).await? {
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
    let why = why.strip_prefix(crate::supervisor::JOB_HELD).unwrap_or(why);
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

/// Tells the owner, once per run, that run `run_id` of scheduled job `job_id` waits on its agent's
/// own dialog `why` in its pane: nothing of the job ran, and it starts once he answers there.
pub async fn tell_job_dialog(
    pool: &SqlitePool,
    job_id: &str,
    run_id: &str,
    why: &str,
) -> Result<()> {
    tell_owner(
        pool,
        &format!("dialog-job:{job_id}:{run_id}"),
        &crate::locale::text(
            &format!("예약 작업 {job_id}이 에이전트의 질문에서 멈춰 아직 시작하지 않았습니다: {why}\n그 질문에 답하면 작업이 한 번 실행되고 결과가 옵니다."),
            &format!("Scheduled job {job_id} has not started: its agent waits on a question of its own: {why}\nOnce you answer it, the job runs once and its result comes to you."),
        ),
    )
    .await
}

/// Tells the owner, once per run, that run `run_id` of goal `goal_id` is held for him because
/// what became of it is not known (`why`, such as a daemon or hub that stopped under it): it is
/// never run again by itself, so it cannot run twice, and he decides what happens next.
pub async fn tell_run_unconfirmed(
    pool: &SqlitePool,
    goal_id: &str,
    run_id: &str,
    why: &str,
) -> Result<()> {
    tell_owner(
        pool,
        &format!("unconfirmed-run:{run_id}"),
        &crate::locale::text(
            &format!("목표 {goal_id}의 실행 {run_id}이 어떻게 끝났는지 알 수 없어 멈춰 두었습니다: {why}\n두 번 실행되지 않도록 저절로 다시 시작하지 않습니다. 작업 폴더나 패널을 확인한 뒤 앱에서 목표를 다시 시작하거나 취소하세요."),
            &format!("Run {run_id} of goal {goal_id} is held for you because what became of it is not known: {why}\nIt never starts again by itself, so it cannot run twice. Check its folder or pane, then resume or cancel the goal in the app."),
        ),
    )
    .await
}

/// Tells the owner, once per run, that the update to this version cut off run `run_id` of goal
/// `goal_id` while an earlier version worked on it, `asked` being what it was doing: it may be
/// partly done, so it never starts again by itself; approving the goal goes on with it once, and
/// cancelling drops it. `stopped` is false when its thread could not be stopped from here. The
/// key is the one of [`tell_run_unconfirmed`], so a run is told about once.
pub async fn tell_run_cut_off(
    pool: &SqlitePool,
    goal_id: &str,
    run_id: &str,
    asked: Option<&str>,
    stopped: bool,
) -> Result<()> {
    const QUOTED: usize = 200;
    let asked = asked.unwrap_or_default().trim();
    let mut quoted: String = asked.chars().take(QUOTED).collect();
    if asked.chars().count() > QUOTED {
        quoted.push_str("...");
    }
    let mut text = crate::locale::text(
        &format!("업데이트로 목표 {goal_id}의 작업 단계가 처리 도중 끊겼습니다. 요청: \"{quoted}\"\n일부만 처리됐을 수 있어 저절로 다시 시작하지 않습니다. 이어서 하려면 앱에서 이 목표를 승인하세요. 한 번 이어서 진행하며, 이미 된 부분부터 확인합니다. 필요 없으면 `cancel goal {goal_id}`로 취소하세요."),
        &format!("The update cut off a step of goal {goal_id} while it was handled. It asked: \"{quoted}\"\nIt may be partly done, so it never starts again by itself. To go on, approve the goal in the app: it continues once and checks first what is already done. If it is no longer needed, cancel it with `cancel goal {goal_id}`."),
    );
    if !stopped {
        text.push(' ');
        text.push_str(&crate::locale::text(
            "이전 버전의 작업자를 멈추지 못했으니, 아직 실행 중인지 먼저 확인하세요.",
            "Its worker in the earlier version could not be stopped from here, so check first that it no longer runs.",
        ));
    }
    tell_owner(pool, &format!("unconfirmed-run:{run_id}"), &text).await
}

/// Tells the owner, once a day per goal, that goal `goal_id` waits because this computer is short
/// of disk or memory; `why` names what is low and the free space it needs.
pub async fn tell_lane_resources(pool: &SqlitePool, goal_id: &str, why: &str) -> Result<()> {
    let day = chrono::Utc::now().date_naive();
    tell_owner(
        pool,
        &format!("lane-resources:{goal_id}:{day}"),
        &crate::locale::text(
            &format!("목표 {goal_id}이 자원이 부족해 시작을 기다립니다: {why}\n공간을 비우면 저절로 시작합니다. 기준은 FERRYX_HUB_LANE_MIN_FREE_DISK_GB와 FERRYX_HUB_LANE_MIN_FREE_MEMORY_PERCENT로 바꿀 수 있습니다."),
            &format!("Goal {goal_id} waits to start because this computer is short of room: {why}\nIt starts by itself once there is room. The bounds are set with FERRYX_HUB_LANE_MIN_FREE_DISK_GB and FERRYX_HUB_LANE_MIN_FREE_MEMORY_PERCENT."),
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
pub async fn is_delivered(pool: &SqlitePool, key: &str) -> Result<bool> {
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
