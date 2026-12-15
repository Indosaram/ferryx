//! Opt-in rolling session summaries (T24).
//!
//! Strictly default OFF. A live summary turn runs only when `FERRYX_HUB_SESSION_SUMMARIES` is
//! `1`/`true` AND the owner has run [`Summarizer::dry_run_summary_estimate`] at least once, which
//! persists `dry_run_completed_at_ms` in `session_summaries`. Every other gate is checked before a
//! model is touched: at least [`MIN_NEW_MESSAGES`] new messages since the stored summary, at
//! least [`MIN_INTERVAL_MS`] since it was written, a changed transcript hash, one in-flight call
//! per session, a known model price and room under the `$1/day` summary cap (reserved atomically
//! through [`spend_guard::reserve_summary_budget`]). The turn is a fresh stateless [`ModelTurn`]
//! on the background small lane (`OMON_MODEL_SMALL`, else the background model), never the
//! owner's default model, with input capped at [`MAX_INPUT_TOKENS`] estimated tokens. A provider
//! error releases the reservation; a reply settles it.
//!
//! The free per-session preview (`last_action`) never comes from here: clients render it from
//! daemon telemetry even when the hub is stopped.
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::agent_control::{AgentControl, AgentOp};
use crate::error::{HubError, Result};
use crate::lanes::kibitzer::ModelTurn;
use crate::spend_guard::{self, SummaryBudgetError};
use crate::supervisor::panel_contract::FleetSession;

/// Opt-in switch. Only `1` or `true` enable live summaries.
pub const ENABLE_KEY: &str = "FERRYX_HUB_SESSION_SUMMARIES";
/// The background small lane model (`provider/model`).
pub const SMALL_MODEL_KEY: &str = "OMON_MODEL_SMALL";
/// New messages since the stored summary before another summary is due.
pub const MIN_NEW_MESSAGES: u64 = 4;
/// Minimum age of the stored summary before another one is due.
pub const MIN_INTERVAL_MS: i64 = 600_000;
/// Upper bound of the whole prompt, in estimated tokens.
pub const MAX_INPUT_TOKENS: u64 = 6_000;
/// Reply budget asked for and reserved.
pub const MAX_OUTPUT_TOKENS: u64 = 300;
/// Longest stored summary, in characters.
pub const MAX_SUMMARY_CHARS: usize = 280;
/// Conservative token estimate: one token per four characters, rounded up.
const CHARS_PER_TOKEN: u64 = 4;

/// What one summary pass is allowed to use. Read from the hub env in production; tests build it.
#[derive(Debug, Clone, Default)]
pub struct SummaryConfig {
    pub enabled: bool,
    /// The small background lane model the summary runs on.
    pub model: Option<String>,
    /// The owner's own model (DM / reply threads). A summary never runs on it.
    pub owner_model: Option<String>,
    /// Judge's remaining daily allowance in microdollars, when one is configured.
    pub judge_remaining_microusd: Option<i64>,
}

impl SummaryConfig {
    /// Blocking: the opt-in switch is read fresh ([`enabled_now`]).
    pub fn from_env() -> Self {
        Self {
            enabled: enabled_now(),
            model: trimmed(crate::hub_env::var(SMALL_MODEL_KEY).ok().as_deref())
                .or_else(crate::model_policy::background_model),
            owner_model: crate::model_policy::default_model(),
            judge_remaining_microusd: None,
        }
    }
}

/// Whether the owner opted in right now: the process environment first, then the hub env file
/// read again (not the cached [`crate::hub_env::file_env`]), so a switch written by
/// [`set_enabled`] applies without a daemon restart. Blocking: reads the hub env file.
pub fn enabled_now() -> bool {
    let process = std::env::var(ENABLE_KEY).ok();
    let raw = process.or_else(|| crate::hub_env::read_file_env().get(ENABLE_KEY).cloned());
    enabled_from(raw.as_deref())
}

/// Writes the opt-in switch to the hub env file (`1` or `0`). A process environment value still
/// wins over the file ([`enabled_now`]). Blocking: writes the hub env file.
pub fn set_enabled(enabled: bool) -> Result<()> {
    let mut entries = std::collections::BTreeMap::new();
    entries.insert(
        ENABLE_KEY.to_owned(),
        if enabled { "1" } else { "0" }.to_owned(),
    );
    crate::hub_env::set_file_entries(&entries).map(|_| ())
}

/// `1` or `true` (any case) enable; anything else, including unset, is OFF.
pub fn enabled_from(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

fn trimmed(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Why a pass made no model call and nothing is wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    Disabled,
    TooFewMessages,
    TooSoon,
    Unchanged,
    InFlight,
    EmptyTranscript,
    EmptyReply,
}

/// Why a pass refused to spend. No model call was made.
#[derive(Debug)]
pub enum SummaryRefusal {
    DryRunRequired,
    ModelUnconfigured,
    OwnerModelPinned,
    ModelUnavailable,
    Fenced,
    Budget(SummaryBudgetError),
}

impl SummaryRefusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::DryRunRequired => "DRY_RUN_REQUIRED",
            Self::ModelUnconfigured => "SUMMARY_MODEL_UNCONFIGURED",
            Self::OwnerModelPinned => "SUMMARY_OWNER_MODEL_REFUSED",
            Self::ModelUnavailable => "SUMMARY_MODEL_UNAVAILABLE",
            Self::Fenced => "SUMMARY_SPEND_FENCED",
            Self::Budget(SummaryBudgetError::UnknownModelPricing) => "SUMMARY_UNKNOWN_PRICING",
            Self::Budget(SummaryBudgetError::DailyCapExceeded) => "SUMMARY_DAILY_CAP_EXCEEDED",
            Self::Budget(SummaryBudgetError::JudgeCapExceeded) => "SUMMARY_JUDGE_CAP_EXCEEDED",
            Self::Budget(_) => "SUMMARY_BUDGET_INVALID",
        }
    }
}

#[derive(Debug)]
pub enum SummaryOutcome {
    Skipped(SkipReason),
    Refused(SummaryRefusal),
    Summarized {
        summary_text: String,
        input_tokens: u64,
        output_tokens: u64,
        cost_microusd: i64,
    },
}

/// One line of the session transcript tail. A secret request (a password or token prompt) is
/// never sent to a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptLine {
    pub text: String,
    pub secret_request: bool,
}

#[async_trait]
pub trait TranscriptSource: Send + Sync {
    async fn tail(&self, session_id: &str) -> Result<Vec<TranscriptLine>>;
}

/// Reads the transcript tail through the daemon's `read` op (`/session/history`).
pub struct ControlTranscript(pub Arc<dyn AgentControl>);

#[async_trait]
impl TranscriptSource for ControlTranscript {
    async fn tail(&self, session_id: &str) -> Result<Vec<TranscriptLine>> {
        let read = self
            .0
            .execute(
                None,
                AgentOp::Read {
                    session_id: session_id.to_owned(),
                },
            )
            .await?;
        Ok(transcript_from_read(&read))
    }
}

/// History lines of a `read` reply. An object line is `{text, secret?, kind?}`.
pub fn transcript_from_read(value: &serde_json::Value) -> Vec<TranscriptLine> {
    let Some(items) = value
        .pointer("/session/history")
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            if let Some(text) = item.as_str() {
                return Some(TranscriptLine {
                    secret_request: looks_like_secret_request(text),
                    text: text.to_owned(),
                });
            }
            let text = item.get("text").and_then(serde_json::Value::as_str)?;
            let kind = item
                .get("kind")
                .or_else(|| item.get("type"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let flagged = item
                .get("secret")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
                || kind.eq_ignore_ascii_case("secret_request")
                || kind.eq_ignore_ascii_case("secret");
            Some(TranscriptLine {
                secret_request: flagged || looks_like_secret_request(text),
                text: text.to_owned(),
            })
        })
        .collect()
}

/// A prompt that asks for a credential. Conservative: a false positive only drops a line.
fn looks_like_secret_request(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "password:",
        "password for",
        "passphrase",
        "api key:",
        "token:",
        "secret:",
        "one-time code",
        "otp:",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// At most one summary call per session at a time.
#[derive(Default)]
pub struct InFlight(Mutex<HashSet<String>>);

pub struct InFlightGuard<'a> {
    set: &'a InFlight,
    session_id: String,
}

impl InFlight {
    pub fn try_claim(&self, session_id: &str) -> Option<InFlightGuard<'_>> {
        let inserted = self
            .0
            .lock()
            .expect("summary in-flight lock")
            .insert(session_id.to_owned());
        inserted.then(|| InFlightGuard {
            set: self,
            session_id: session_id.to_owned(),
        })
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.set
            .0
            .lock()
            .expect("summary in-flight lock")
            .remove(&self.session_id);
    }
}

/// The stored row of one session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredSummary {
    summary_text: String,
    source_message_count: i64,
    source_content_hash: String,
    updated_at_ms: i64,
}

/// The bounded model input of one pass.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SummaryInput {
    prompt: String,
    tokens: u64,
    content_hash: String,
}

/// The dry-run report: what a live pass would do and cost, without a model call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DryRunEstimate {
    pub eligible: bool,
    pub new_messages: u64,
    pub estimated_input_tokens: u64,
    pub estimated_output_tokens: u64,
    pub model_id: Option<String>,
    pub estimated_cost_microusd: Option<i64>,
    pub daily_remaining_microusd: i64,
}

/// What a client shows for a session's summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummaryView {
    pub summary_text: String,
    pub summary_updated_at_ms: u64,
    pub summary_stale: bool,
}

pub struct Summarizer {
    model: Option<Arc<dyn ModelTurn>>,
    transcript: Arc<dyn TranscriptSource>,
    in_flight: InFlight,
}

impl Summarizer {
    pub fn new(model: Option<Arc<dyn ModelTurn>>, transcript: Arc<dyn TranscriptSource>) -> Self {
        Self {
            model,
            transcript,
            in_flight: InFlight::default(),
        }
    }

    /// The hub's backend: a fresh mhc RPC turn per call (no thread), reading transcripts through
    /// the agent control. Unit tests get no model, so nothing can reach a provider.
    pub fn production(control: Arc<dyn AgentControl>) -> Self {
        let model = (!cfg!(test)).then(|| {
            Arc::new(crate::meta::backend::RpcModel::new(
                crate::meta::supervisor::mhc_bin(),
            )) as Arc<dyn ModelTurn>
        });
        Self::new(model, Arc::new(ControlTranscript(control)))
    }

    /// One pass after a session went from streaming to idle. Every refusal and skip happens
    /// before the model is called; a provider error releases the reservation and is returned.
    pub async fn on_idle(
        &self,
        pool: &SqlitePool,
        config: &SummaryConfig,
        session_id: &str,
        message_count: u64,
        now_ms: i64,
    ) -> Result<SummaryOutcome> {
        if !config.enabled {
            return Ok(SummaryOutcome::Skipped(SkipReason::Disabled));
        }
        if !dry_run_completed(pool).await? {
            return Ok(SummaryOutcome::Refused(SummaryRefusal::DryRunRequired));
        }
        // Claim before reading the cadence row so two back-to-back triggers cannot both
        // pass `cadence_skip` against the same pre-update timestamp.
        let Some(_claim) = self.in_flight.try_claim(session_id) else {
            return Ok(SummaryOutcome::Skipped(SkipReason::InFlight));
        };
        let stored = load(pool, session_id).await?;
        if let Some(reason) = cadence_skip(stored.as_ref(), message_count, now_ms) {
            return Ok(SummaryOutcome::Skipped(reason));
        }
        let lines = self.transcript.tail(session_id).await?;
        let Some(input) = assemble_input(&lines) else {
            return Ok(SummaryOutcome::Skipped(SkipReason::EmptyTranscript));
        };
        if stored
            .as_ref()
            .is_some_and(|row| row.source_content_hash == input.content_hash)
        {
            return Ok(SummaryOutcome::Skipped(SkipReason::Unchanged));
        }
        let model_id = match lane_model(config) {
            Ok(model_id) => model_id,
            Err(refusal) => return Ok(SummaryOutcome::Refused(refusal)),
        };
        if !spend_guard::guard_request(pool, session_id).await.allow() {
            return Ok(SummaryOutcome::Refused(SummaryRefusal::Fenced));
        }
        let Some(model) = self.model.as_ref() else {
            return Ok(SummaryOutcome::Refused(SummaryRefusal::ModelUnavailable));
        };
        let estimate = match spend_guard::estimate_summary_cost_microusd(
            &model_id,
            input.tokens,
            MAX_OUTPUT_TOKENS,
        ) {
            Ok(estimate) => estimate,
            Err(error) => return budget_refusal(error),
        };
        let reservation_id = uuid::Uuid::new_v4().to_string();
        if let Err(error) = spend_guard::reserve_summary_budget(
            pool,
            &reservation_id,
            &utc_day(now_ms),
            session_id,
            estimate,
            now_ms,
            config.judge_remaining_microusd,
        )
        .await
        {
            return budget_refusal(error);
        }
        let reply = match model
            .complete_with(&input.prompt, Some(&model_id), &[])
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                if let Err(release) =
                    spend_guard::release_summary_budget(pool, &reservation_id).await
                {
                    tracing::warn!(error = %release, "the summary reservation was not released");
                }
                return Err(error);
            }
        };
        let output_tokens = estimate_tokens(&reply).min(MAX_OUTPUT_TOKENS);
        // Settlement can never exceed the reservation, which already priced the full reply.
        let actual =
            spend_guard::estimate_summary_cost_microusd(&model_id, input.tokens, output_tokens)
                .map_or(estimate, |cost| cost.min(estimate));
        spend_guard::settle_summary_budget(pool, &reservation_id, actual)
            .await
            .map_err(budget_error)?;
        let summary_text = sanitize_summary(&reply);
        if summary_text.is_empty() {
            return Ok(SummaryOutcome::Skipped(SkipReason::EmptyReply));
        }
        sqlx::query(
            "INSERT INTO session_summaries(session_id, summary_text, source_message_count,
                source_content_hash, model_id, input_tokens, output_tokens, estimated_cost_microusd,
                updated_at_ms, dry_run_completed_at_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL)
             ON CONFLICT(session_id) DO UPDATE SET
                summary_text = excluded.summary_text,
                source_message_count = excluded.source_message_count,
                source_content_hash = excluded.source_content_hash,
                model_id = excluded.model_id,
                input_tokens = excluded.input_tokens,
                output_tokens = excluded.output_tokens,
                estimated_cost_microusd = excluded.estimated_cost_microusd,
                updated_at_ms = excluded.updated_at_ms",
        )
        .bind(session_id)
        .bind(&summary_text)
        .bind(i64::try_from(message_count).unwrap_or(i64::MAX))
        .bind(&input.content_hash)
        .bind(&model_id)
        .bind(i64::try_from(input.tokens).unwrap_or(i64::MAX))
        .bind(i64::try_from(output_tokens).unwrap_or(i64::MAX))
        .bind(actual)
        .bind(now_ms)
        .execute(pool)
        .await?;
        Ok(SummaryOutcome::Summarized {
            summary_text,
            input_tokens: input.tokens,
            output_tokens,
            cost_microusd: actual,
        })
    }

    /// Estimates a pass for `session_id` without calling a model, and records that the owner ran
    /// a dry run (`dry_run_completed_at_ms`), which live passes require. Works with the switch
    /// OFF, so the owner can see the cost before turning summaries on.
    pub async fn dry_run_summary_estimate(
        &self,
        pool: &SqlitePool,
        config: &SummaryConfig,
        session_id: &str,
        message_count: u64,
        now_ms: i64,
    ) -> Result<DryRunEstimate> {
        let stored = load(pool, session_id).await?;
        let new_messages = message_count.saturating_sub(stored.as_ref().map_or(0, |row| {
            u64::try_from(row.source_message_count).unwrap_or(0)
        }));
        let lines = self.transcript.tail(session_id).await?;
        let input = assemble_input(&lines);
        let model = lane_model(config).ok();
        let estimated_input_tokens = input.as_ref().map_or(0, |input| input.tokens);
        let estimated_cost_microusd = model.as_deref().and_then(|model| {
            spend_guard::estimate_summary_cost_microusd(
                model,
                estimated_input_tokens,
                MAX_OUTPUT_TOKENS,
            )
            .ok()
        });
        let daily_remaining_microusd = (spend_guard::summary_daily_cap_microusd()
            - daily_spent(pool, &utc_day(now_ms)).await?)
            .max(0);
        let changed = input.as_ref().is_some_and(|input| {
            stored
                .as_ref()
                .is_none_or(|row| row.source_content_hash != input.content_hash)
        });
        let eligible = cadence_skip(stored.as_ref(), message_count, now_ms).is_none()
            && changed
            && estimated_cost_microusd.is_some_and(|cost| cost <= daily_remaining_microusd);
        sqlx::query(
            "INSERT INTO session_summaries(session_id, summary_text, source_message_count,
                source_content_hash, model_id, input_tokens, output_tokens, estimated_cost_microusd,
                updated_at_ms, dry_run_completed_at_ms)
             VALUES (?, '', 0, '', ?, 0, 0, 0, 0, ?)
             ON CONFLICT(session_id) DO UPDATE SET
                dry_run_completed_at_ms = excluded.dry_run_completed_at_ms",
        )
        .bind(session_id)
        .bind(model.as_deref().unwrap_or(""))
        .bind(now_ms)
        .execute(pool)
        .await?;
        Ok(DryRunEstimate {
            eligible,
            new_messages,
            estimated_input_tokens,
            estimated_output_tokens: MAX_OUTPUT_TOKENS,
            model_id: model,
            estimated_cost_microusd,
            daily_remaining_microusd,
        })
    }
}

/// The stored summary of a session as clients see it; `None` when no summary was written.
/// `summary_stale` turns true once [`MIN_NEW_MESSAGES`] arrived after the summary.
pub async fn summary_view(
    pool: &SqlitePool,
    session_id: &str,
    current_message_count: Option<u64>,
) -> Result<Option<SessionSummaryView>> {
    let Some(row) = load(pool, session_id).await? else {
        return Ok(None);
    };
    if row.summary_text.is_empty() {
        return Ok(None);
    }
    let summarized = u64::try_from(row.source_message_count).unwrap_or(0);
    Ok(Some(SessionSummaryView {
        summary_text: row.summary_text,
        summary_updated_at_ms: u64::try_from(row.updated_at_ms).unwrap_or(0),
        summary_stale: current_message_count
            .is_some_and(|count| count.saturating_sub(summarized) >= MIN_NEW_MESSAGES),
    }))
}

/// Copies a summary view onto a fleet session.
pub fn apply_view(session: &mut FleetSession, view: &SessionSummaryView) {
    session.summary_text = Some(view.summary_text.clone());
    session.summary_updated_at_ms = Some(view.summary_updated_at_ms);
    session.summary_stale = Some(view.summary_stale);
}

/// The opt-in summary state an operator sees, read without a model call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryStatus {
    pub dry_run_completed: bool,
    /// Sessions with a written summary.
    pub summarized_sessions: u64,
    /// Today's (UTC) summary spend, settled plus still reserved.
    pub spent_today_microusd: i64,
    pub daily_cap_microusd: i64,
}

/// Reads [`SummaryStatus`] at `now_ms`.
pub async fn summary_status(pool: &SqlitePool, now_ms: i64) -> Result<SummaryStatus> {
    let summarized: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM session_summaries WHERE summary_text <> ''")
            .fetch_one(pool)
            .await?;
    Ok(SummaryStatus {
        dry_run_completed: dry_run_completed(pool).await?,
        summarized_sessions: u64::try_from(summarized).unwrap_or(0),
        spent_today_microusd: daily_spent(pool, &utc_day(now_ms)).await?,
        daily_cap_microusd: spend_guard::summary_daily_cap_microusd(),
    })
}

/// Has the owner completed a dry run? One completed dry run proves the owner saw the estimate.
pub async fn dry_run_completed(pool: &SqlitePool) -> Result<bool> {
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM session_summaries WHERE dry_run_completed_at_ms IS NOT NULL LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

async fn load(pool: &SqlitePool, session_id: &str) -> Result<Option<StoredSummary>> {
    let row: Option<(String, i64, String, i64)> = sqlx::query_as(
        "SELECT summary_text, source_message_count, source_content_hash, updated_at_ms
         FROM session_summaries WHERE session_id = ?",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(summary_text, source_message_count, source_content_hash, updated_at_ms)| StoredSummary {
            summary_text,
            source_message_count,
            source_content_hash,
            updated_at_ms,
        },
    ))
}

/// Settled plus outstanding summary spend of one UTC day, as the reservation counts it.
async fn daily_spent(pool: &SqlitePool, utc_day: &str) -> Result<i64> {
    let spent: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(CASE status WHEN 'reserved' THEN reserved_microusd
                WHEN 'settled' THEN settled_microusd ELSE 0 END), 0)
         FROM summary_spend_ledger WHERE utc_day = ?",
    )
    .bind(utc_day)
    .fetch_one(pool)
    .await?;
    Ok(spent)
}

/// The message-count and age gates. `None` means the cadence allows a pass.
fn cadence_skip(
    stored: Option<&StoredSummary>,
    message_count: u64,
    now_ms: i64,
) -> Option<SkipReason> {
    let summarized = stored.map_or(0, |row| {
        u64::try_from(row.source_message_count).unwrap_or(0)
    });
    if message_count.saturating_sub(summarized) < MIN_NEW_MESSAGES {
        return Some(SkipReason::TooFewMessages);
    }
    let updated = stored.map_or(0, |row| row.updated_at_ms);
    if updated > 0 && now_ms.saturating_sub(updated) < MIN_INTERVAL_MS {
        return Some(SkipReason::TooSoon);
    }
    None
}

/// The small background lane model, refusing an unset model and the owner's own model.
fn lane_model(config: &SummaryConfig) -> std::result::Result<String, SummaryRefusal> {
    let model = trimmed(config.model.as_deref()).ok_or(SummaryRefusal::ModelUnconfigured)?;
    let owner = trimmed(config.owner_model.as_deref());
    if owner.is_some_and(|owner| owner.eq_ignore_ascii_case(&model)) {
        return Err(SummaryRefusal::OwnerModelPinned);
    }
    Ok(model)
}

fn budget_refusal(error: SummaryBudgetError) -> Result<SummaryOutcome> {
    match error {
        SummaryBudgetError::Database(error) => Err(HubError::Sql(error)),
        other => Ok(SummaryOutcome::Refused(SummaryRefusal::Budget(other))),
    }
}

fn budget_error(error: SummaryBudgetError) -> HubError {
    match error {
        SummaryBudgetError::Database(error) => HubError::Sql(error),
        other => HubError::message(other.to_string()),
    }
}

fn utc_day(now_ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(now_ms)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string()
}

fn estimate_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(CHARS_PER_TOKEN)
}

const SUMMARY_INSTRUCTION: &str = "Summarize this coding-agent session in one plain sentence of at most 280 characters: what it is working on and where it stands now. Reply with the sentence only, no markdown, no file paths, no secrets. Keep the reply under 300 tokens.";

fn summary_prompt(transcript: &str) -> String {
    format!("{SUMMARY_INSTRUCTION}\n\n<transcript>\n{transcript}\n</transcript>")
}

/// The newest non-secret transcript lines that fit the token cap, oldest first. `None` when no
/// line is left to summarize.
fn assemble_input(lines: &[TranscriptLine]) -> Option<SummaryInput> {
    let overhead = summary_prompt("").chars().count();
    let budget = usize::try_from(MAX_INPUT_TOKENS * CHARS_PER_TOKEN)
        .unwrap_or(usize::MAX)
        .saturating_sub(overhead);
    let mut kept: Vec<String> = Vec::new();
    let mut used = 0usize;
    // A source may hand over unflagged lines, so the credential check is repeated here.
    for line in lines
        .iter()
        .rev()
        .filter(|line| !line.secret_request && !looks_like_secret_request(&line.text))
    {
        let text = one_line(&line.text);
        if text.is_empty() {
            continue;
        }
        let separator = usize::from(!kept.is_empty());
        let length = text.chars().count();
        if used + separator + length <= budget {
            used += separator + length;
            kept.push(text);
            continue;
        }
        // The newest line alone is over budget: keep its tail.
        let room = budget.saturating_sub(used + separator);
        if room > 0 {
            let tail: String = text.chars().skip(length - room).collect();
            kept.push(tail);
        }
        break;
    }
    if kept.is_empty() {
        return None;
    }
    kept.reverse();
    let transcript = kept.join("\n");
    let prompt = summary_prompt(&transcript);
    Some(SummaryInput {
        tokens: estimate_tokens(&prompt),
        content_hash: format!("{:x}", Sha256::digest(transcript.as_bytes())),
        prompt,
    })
}

/// One line without ANSI escapes or control characters, whitespace runs collapsed.
fn one_line(text: &str) -> String {
    strip_ansi(text)
        .split(|ch: char| ch.is_whitespace() || ch.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Drops `ESC [ ... <letter>` sequences and any other escape introducer.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        }
    }
    out
}

/// The stored form of a reply: one line, no control characters, at most
/// [`MAX_SUMMARY_CHARS`] characters.
fn sanitize_summary(reply: &str) -> String {
    let line = one_line(reply.trim().trim_matches('`'));
    if line.chars().count() <= MAX_SUMMARY_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(MAX_SUMMARY_CHARS - 1).collect();
    cut = cut.trim_end().to_owned();
    cut.push('\u{2026}');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: &str = "openai/gpt-4o-mini";
    const OWNER: &str = "mahoquot/claude-opus-5-5";
    const T0: i64 = 1_765_000_000_000;

    #[derive(Default)]
    struct StubModel {
        fail: bool,
        calls: Mutex<Vec<(String, Option<String>)>>,
    }

    impl StubModel {
        fn calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl ModelTurn for StubModel {
        async fn complete(&self, prompt: &str) -> Result<String> {
            self.complete_with(prompt, None, &[]).await
        }

        async fn complete_with(
            &self,
            prompt: &str,
            model: Option<&str>,
            _toolsets: &[String],
        ) -> Result<String> {
            self.calls
                .lock()
                .unwrap()
                .push((prompt.to_owned(), model.map(str::to_owned)));
            if self.fail {
                return Err(HubError::message("provider unavailable"));
            }
            Ok("Fixing the release build;\n\x1b[31mtests pass\x1b[0m now.".to_owned())
        }
    }

    struct StubTranscript(Mutex<Vec<TranscriptLine>>);

    impl StubTranscript {
        fn new(lines: Vec<TranscriptLine>) -> Self {
            Self(Mutex::new(lines))
        }
    }

    #[async_trait]
    impl TranscriptSource for StubTranscript {
        async fn tail(&self, _session_id: &str) -> Result<Vec<TranscriptLine>> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    fn line(text: &str) -> TranscriptLine {
        TranscriptLine {
            text: text.to_owned(),
            secret_request: false,
        }
    }

    fn transcript(tag: &str) -> Vec<TranscriptLine> {
        (0..6)
            .map(|index| line(&format!("{tag} message {index}")))
            .collect()
    }

    fn enabled() -> SummaryConfig {
        SummaryConfig {
            enabled: true,
            model: Some(SMALL.to_owned()),
            owner_model: Some(OWNER.to_owned()),
            judge_remaining_microusd: None,
        }
    }

    fn summarizer(
        model: &Arc<StubModel>,
        lines: Vec<TranscriptLine>,
    ) -> (Summarizer, Arc<StubTranscript>) {
        let source = Arc::new(StubTranscript::new(lines));
        let summarizer = Summarizer::new(
            Some(Arc::clone(model) as Arc<dyn ModelTurn>),
            Arc::clone(&source) as Arc<dyn TranscriptSource>,
        );
        (summarizer, source)
    }

    async fn ledger(pool: &SqlitePool) -> Vec<(String, i64, Option<i64>)> {
        sqlx::query_as(
            "SELECT status, reserved_microusd, settled_microusd FROM summary_spend_ledger",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[test]
    fn only_one_or_true_enables_summaries() {
        assert!(!enabled_from(None));
        assert!(!enabled_from(Some("")));
        assert!(!enabled_from(Some("0")));
        assert!(!enabled_from(Some("yes")));
        assert!(enabled_from(Some("1")));
        assert!(enabled_from(Some(" true ")));
        assert!(enabled_from(Some("TRUE")));
        assert!(!SummaryConfig::default().enabled);
    }

    #[tokio::test]
    async fn default_off_makes_no_model_call() {
        let pool = crate::storage::memory().await.unwrap();
        let model = Arc::new(StubModel::default());
        let (summarizer, _) = summarizer(&model, transcript("a"));
        let outcome = summarizer
            .on_idle(&pool, &SummaryConfig::default(), "s1", 40, T0)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            SummaryOutcome::Skipped(SkipReason::Disabled)
        ));
        assert_eq!(model.calls(), 0);
        assert!(ledger(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn enabling_without_a_dry_run_refuses_paid_execution() {
        let pool = crate::storage::memory().await.unwrap();
        let model = Arc::new(StubModel::default());
        let (summarizer, _) = summarizer(&model, transcript("a"));
        let outcome = summarizer
            .on_idle(&pool, &enabled(), "s1", 40, T0)
            .await
            .unwrap();
        let SummaryOutcome::Refused(refusal) = outcome else {
            panic!("expected a refusal")
        };
        assert_eq!(refusal.code(), "DRY_RUN_REQUIRED");
        assert_eq!(model.calls(), 0);
        assert!(ledger(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn the_dry_run_estimates_without_a_model_call_and_unlocks_live_passes() {
        let pool = crate::storage::memory().await.unwrap();
        let model = Arc::new(StubModel::default());
        let (summarizer, _) = summarizer(&model, transcript("a"));
        let estimate = summarizer
            .dry_run_summary_estimate(&pool, &enabled(), "s1", 6, T0)
            .await
            .unwrap();
        assert!(estimate.eligible);
        assert_eq!(estimate.new_messages, 6);
        assert!(
            estimate.estimated_input_tokens > 0
                && estimate.estimated_input_tokens <= MAX_INPUT_TOKENS
        );
        assert_eq!(estimate.estimated_output_tokens, MAX_OUTPUT_TOKENS);
        assert_eq!(estimate.model_id.as_deref(), Some(SMALL));
        assert!(estimate
            .estimated_cost_microusd
            .is_some_and(|cost| cost > 0));
        assert_eq!(
            estimate.daily_remaining_microusd,
            spend_guard::DEFAULT_SUMMARY_DAILY_CAP_MICROUSD
        );
        assert_eq!(model.calls(), 0);
        assert!(ledger(&pool).await.is_empty());
        let stamped: Option<i64> = sqlx::query_scalar(
            "SELECT dry_run_completed_at_ms FROM session_summaries WHERE session_id = 's1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stamped, Some(T0));
        // A dry run leaves no visible summary behind.
        assert_eq!(summary_view(&pool, "s1", Some(6)).await.unwrap(), None);

        let outcome = summarizer
            .on_idle(&pool, &enabled(), "s1", 6, T0)
            .await
            .unwrap();
        assert!(
            matches!(outcome, SummaryOutcome::Summarized { .. }),
            "{outcome:?}"
        );
        assert_eq!(model.calls(), 1);
    }

    #[tokio::test]
    async fn cadence_and_unchanged_source_skip_the_model() {
        let pool = crate::storage::memory().await.unwrap();
        let model = Arc::new(StubModel::default());
        let (summarizer, source) = summarizer(&model, transcript("a"));
        summarizer
            .dry_run_summary_estimate(&pool, &enabled(), "s1", 0, T0)
            .await
            .unwrap();

        let outcome = summarizer
            .on_idle(&pool, &enabled(), "s1", 3, T0)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            SummaryOutcome::Skipped(SkipReason::TooFewMessages)
        ));
        assert_eq!(model.calls(), 0);

        let outcome = summarizer
            .on_idle(&pool, &enabled(), "s1", 4, T0)
            .await
            .unwrap();
        assert!(
            matches!(outcome, SummaryOutcome::Summarized { .. }),
            "{outcome:?}"
        );
        assert_eq!(model.calls(), 1);

        // Four more messages, but not ten minutes yet.
        let outcome = summarizer
            .on_idle(&pool, &enabled(), "s1", 8, T0 + MIN_INTERVAL_MS - 1)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            SummaryOutcome::Skipped(SkipReason::TooSoon)
        ));
        // Ten minutes and four messages, but the transcript did not change.
        let outcome = summarizer
            .on_idle(&pool, &enabled(), "s1", 8, T0 + MIN_INTERVAL_MS)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            SummaryOutcome::Skipped(SkipReason::Unchanged)
        ));
        assert_eq!(model.calls(), 1);

        *source.0.lock().unwrap() = transcript("b");
        let outcome = summarizer
            .on_idle(&pool, &enabled(), "s1", 8, T0 + MIN_INTERVAL_MS)
            .await
            .unwrap();
        assert!(
            matches!(outcome, SummaryOutcome::Summarized { .. }),
            "{outcome:?}"
        );
        assert_eq!(model.calls(), 2);
        let view = summary_view(&pool, "s1", Some(11)).await.unwrap().unwrap();
        assert!(!view.summary_stale);
        assert!(
            summary_view(&pool, "s1", Some(12))
                .await
                .unwrap()
                .unwrap()
                .summary_stale
        );
    }

    #[tokio::test]
    async fn a_second_call_for_the_same_session_waits_for_the_first() {
        let pool = crate::storage::memory().await.unwrap();
        let model = Arc::new(StubModel::default());
        let (summarizer, _) = summarizer(&model, transcript("a"));
        summarizer
            .dry_run_summary_estimate(&pool, &enabled(), "s1", 0, T0)
            .await
            .unwrap();
        let claim = summarizer.in_flight.try_claim("s1").unwrap();
        let outcome = summarizer
            .on_idle(&pool, &enabled(), "s1", 10, T0)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            SummaryOutcome::Skipped(SkipReason::InFlight)
        ));
        assert_eq!(model.calls(), 0);
        drop(claim);
        let outcome = summarizer
            .on_idle(&pool, &enabled(), "s1", 10, T0)
            .await
            .unwrap();
        assert!(
            matches!(outcome, SummaryOutcome::Summarized { .. }),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_valid_trigger_caps_input_runs_on_the_small_lane_and_settles() {
        let pool = crate::storage::memory().await.unwrap();
        let model = Arc::new(StubModel::default());
        let mut lines: Vec<TranscriptLine> = (0..200)
            .map(|index| line(&format!("{index:03} {}", "x".repeat(500))))
            .collect();
        lines.push(TranscriptLine {
            text: "Password: hunter-sentinel".to_owned(),
            secret_request: false,
        });
        lines.push(TranscriptLine {
            text: "flagged-secret-sentinel".to_owned(),
            secret_request: true,
        });
        lines.push(line("latest line"));
        let (summarizer, _) = summarizer(&model, lines);
        summarizer
            .dry_run_summary_estimate(&pool, &enabled(), "s1", 0, T0)
            .await
            .unwrap();

        let outcome = summarizer
            .on_idle(&pool, &enabled(), "s1", 20, T0)
            .await
            .unwrap();
        let SummaryOutcome::Summarized {
            summary_text,
            input_tokens,
            output_tokens,
            cost_microusd,
        } = outcome
        else {
            panic!("expected a summary");
        };
        assert!(input_tokens <= MAX_INPUT_TOKENS);
        assert!(output_tokens <= MAX_OUTPUT_TOKENS);
        assert_eq!(summary_text, "Fixing the release build; tests pass now.");
        assert!(!summary_text.contains('\n') && !summary_text.contains('\x1b'));
        assert!(summary_text.chars().count() <= MAX_SUMMARY_CHARS);

        let calls = model.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        let (prompt, lane) = &calls[0];
        assert_eq!(lane.as_deref(), Some(SMALL));
        assert_ne!(lane.as_deref(), Some(OWNER));
        assert!(estimate_tokens(prompt) <= MAX_INPUT_TOKENS);
        assert!(prompt.contains("latest line"));
        assert!(!prompt.contains("hunter-sentinel"));
        assert!(!prompt.contains("flagged-secret-sentinel"));
        assert!(
            !prompt.contains("000 x"),
            "the oldest lines are cut to fit the cap"
        );

        let rows = ledger(&pool).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "settled");
        assert_eq!(rows[0].2, Some(cost_microusd));
        assert!(cost_microusd <= rows[0].1);
        let view = summary_view(&pool, "s1", Some(20)).await.unwrap().unwrap();
        assert_eq!(view.summary_text, summary_text);
        assert_eq!(view.summary_updated_at_ms, T0 as u64);
    }

    #[tokio::test]
    async fn the_owner_model_and_an_unset_lane_are_refused() {
        let pool = crate::storage::memory().await.unwrap();
        let model = Arc::new(StubModel::default());
        let (summarizer, _) = summarizer(&model, transcript("a"));
        summarizer
            .dry_run_summary_estimate(&pool, &enabled(), "s1", 0, T0)
            .await
            .unwrap();
        let owner = SummaryConfig {
            model: Some(OWNER.to_owned()),
            ..enabled()
        };
        let SummaryOutcome::Refused(refusal) = summarizer
            .on_idle(&pool, &owner, "s1", 10, T0)
            .await
            .unwrap()
        else {
            panic!("expected a refusal");
        };
        assert_eq!(refusal.code(), "SUMMARY_OWNER_MODEL_REFUSED");
        let unset = SummaryConfig {
            model: None,
            ..enabled()
        };
        let SummaryOutcome::Refused(refusal) = summarizer
            .on_idle(&pool, &unset, "s1", 10, T0)
            .await
            .unwrap()
        else {
            panic!("expected a refusal");
        };
        assert_eq!(refusal.code(), "SUMMARY_MODEL_UNCONFIGURED");
        assert_eq!(model.calls(), 0);
    }

    #[tokio::test]
    async fn unknown_pricing_refuses_with_no_call_and_no_reservation() {
        let pool = crate::storage::memory().await.unwrap();
        let model = Arc::new(StubModel::default());
        let (summarizer, _) = summarizer(&model, transcript("a"));
        summarizer
            .dry_run_summary_estimate(&pool, &enabled(), "s1", 0, T0)
            .await
            .unwrap();
        let config = SummaryConfig {
            model: Some("mahoquot/gpt-6-luna".to_owned()),
            ..enabled()
        };
        let outcome = summarizer
            .on_idle(&pool, &config, "s1", 10, T0)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            SummaryOutcome::Refused(SummaryRefusal::Budget(
                SummaryBudgetError::UnknownModelPricing
            ))
        ));
        assert_eq!(model.calls(), 0);
        assert!(ledger(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn an_exhausted_daily_cap_refuses_with_no_call() {
        let pool = crate::storage::memory().await.unwrap();
        let model = Arc::new(StubModel::default());
        let (summarizer, _) = summarizer(&model, transcript("a"));
        summarizer
            .dry_run_summary_estimate(&pool, &enabled(), "s1", 0, T0)
            .await
            .unwrap();
        spend_guard::reserve_summary_budget(
            &pool,
            "earlier",
            &utc_day(T0),
            "other",
            spend_guard::DEFAULT_SUMMARY_DAILY_CAP_MICROUSD,
            T0,
            None,
        )
        .await
        .unwrap();
        let outcome = summarizer
            .on_idle(&pool, &enabled(), "s1", 10, T0)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            SummaryOutcome::Refused(SummaryRefusal::Budget(SummaryBudgetError::DailyCapExceeded))
        ));
        assert_eq!(model.calls(), 0);
        assert_eq!(ledger(&pool).await.len(), 1);
        let estimate = summarizer
            .dry_run_summary_estimate(&pool, &enabled(), "s1", 10, T0)
            .await
            .unwrap();
        assert!(!estimate.eligible);
        assert_eq!(estimate.daily_remaining_microusd, 0);
    }

    #[tokio::test]
    async fn a_provider_error_releases_the_reservation() {
        let pool = crate::storage::memory().await.unwrap();
        let model = Arc::new(StubModel {
            fail: true,
            ..StubModel::default()
        });
        let (summarizer, _) = summarizer(&model, transcript("a"));
        summarizer
            .dry_run_summary_estimate(&pool, &enabled(), "s1", 0, T0)
            .await
            .unwrap();
        assert!(summarizer
            .on_idle(&pool, &enabled(), "s1", 10, T0)
            .await
            .is_err());
        assert_eq!(model.calls(), 1);
        let rows = ledger(&pool).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "released");
        assert_eq!(daily_spent(&pool, &utc_day(T0)).await.unwrap(), 0);
        assert_eq!(summary_view(&pool, "s1", Some(10)).await.unwrap(), None);
        // The in-flight claim was dropped with the failed pass.
        assert!(summarizer.in_flight.try_claim("s1").is_some());
    }

    #[tokio::test]
    async fn the_status_counts_written_summaries_and_today_spend_only() {
        let pool = crate::storage::memory().await.unwrap();
        let model = Arc::new(StubModel::default());
        let (summarizer, _) = summarizer(&model, transcript("a"));
        let empty = summary_status(&pool, T0).await.unwrap();
        assert!(!empty.dry_run_completed);
        assert_eq!(empty.summarized_sessions, 0);
        assert_eq!(empty.spent_today_microusd, 0);

        summarizer
            .dry_run_summary_estimate(&pool, &enabled(), "s1", 0, T0)
            .await
            .unwrap();
        let dry = summary_status(&pool, T0).await.unwrap();
        assert!(dry.dry_run_completed);
        assert_eq!(dry.summarized_sessions, 0, "a dry run writes no summary");

        summarizer
            .on_idle(&pool, &enabled(), "s1", 10, T0)
            .await
            .unwrap();
        let live = summary_status(&pool, T0).await.unwrap();
        assert_eq!(live.summarized_sessions, 1);
        assert!(live.spent_today_microusd > 0);
        assert_eq!(
            live.daily_cap_microusd,
            spend_guard::summary_daily_cap_microusd()
        );
    }

    #[test]
    fn read_history_marks_secret_requests() {
        let lines = transcript_from_read(&serde_json::json!({"session": {"history": [
            "plain line",
            "Enter password: ",
            {"text": "object line"},
            {"text": "masked", "kind": "secret_request"},
            {"other": 1},
        ]}}));
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines
                .iter()
                .map(|line| line.secret_request)
                .collect::<Vec<_>>(),
            [false, true, false, true]
        );
        assert!(transcript_from_read(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn a_long_reply_is_one_line_of_at_most_280_characters() {
        let summary = sanitize_summary(&format!("```{}\n{}```", "a".repeat(200), "b".repeat(200)));
        assert_eq!(summary.chars().count(), MAX_SUMMARY_CHARS);
        assert!(summary.ends_with('\u{2026}'));
        assert!(!summary.contains('\n') && !summary.contains('`'));
    }
}
