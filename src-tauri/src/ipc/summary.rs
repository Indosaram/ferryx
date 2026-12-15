//! Operator entry points for the opt-in rolling session summaries (T24): the free dry-run
//! estimate the owner must run once before any paid pass, and the opt-in switch. Neither calls a
//! model: the dry run builds a [`Summarizer`] with no model, and the switch only writes
//! `FERRYX_HUB_SESSION_SUMMARIES` to the hub env file, which the daemon reads fresh on every
//! idle edge and panel read. Both work from the desktop process (the daemon's hub database and
//! its agent control over the daemon socket) and from inside the daemon.

use std::sync::Arc;

use async_trait::async_trait;
use ferryx_hub::agent_control::{AgentControl, AgentOp};
use ferryx_hub::sessions::summary::{
    self, ControlTranscript, DryRunEstimate, Summarizer, SummaryConfig, TranscriptLine,
    TranscriptSource,
};
use serde::{Deserialize, Serialize};

use super::error::IpcError;
use super::run_blocking;

/// The most sessions one dry run estimates when no session is named.
const MAX_DRY_RUN_SESSIONS: usize = 32;
const MICROUSD_PER_USD: f64 = 1_000_000.0;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// One session's dry-run estimate.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SessionDryRunEstimate {
    pub session_id: String,
    pub estimate: DryRunEstimate,
}

/// What `cmd_summary_dry_run_estimate` reports. `reason` is one of `no_sessions`,
/// `model_unavailable` (mhc's default model could not be resolved), `unknown_pricing`,
/// `disabled` (estimated; the switch is off) or `ready`.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SummaryDryRunResult {
    pub enabled: bool,
    pub dry_run_completed: bool,
    /// Upper bound of one day's summary spend for the estimated sessions: one pass per session
    /// every `MIN_INTERVAL_MS`, never above the daily cap. Sessions without a known price add
    /// nothing (`reason` then says `unknown_pricing`).
    pub estimated_daily_usd: f64,
    pub daily_cap_usd: f64,
    /// Sessions estimated.
    pub session_count: u64,
    pub reason: String,
    pub sessions: Vec<SessionDryRunEstimate>,
}

/// What `cmd_summary_set_enabled` reports. `reason` is `hub_unavailable` (the hub database could
/// not be read), `disabled`, `dry_run_required` (on, but live passes wait for a dry run) or
/// `enabled`.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SummaryOptInState {
    pub enabled: bool,
    pub dry_run_completed: bool,
    /// Today's (UTC) summary spend so far, settled plus reserved.
    pub estimated_daily_usd: f64,
    pub daily_cap_usd: f64,
    /// Sessions with a written summary.
    pub session_count: u64,
    pub reason: String,
}

/// Estimates a summary pass for `session_id` (else for this computer's sessions, at most
/// [`MAX_DRY_RUN_SESSIONS`]) without a model call, and records that the owner ran a dry run,
/// which live passes require. Works with summaries off. The transcript's line count stands in
/// for the message count, so `newMessages` and `eligible` are approximate.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_summary_dry_run_estimate(
    session_id: Option<String>,
) -> Result<SummaryDryRunResult, String> {
    let model = ferryx_hub::model_policy::default_model().await;
    let config = run_blocking(move || Ok::<_, IpcError>(SummaryConfig::from_env(model)))
        .await
        .map_err(|error| error.to_string())?;
    let pool = crate::hub_runtime::operator_hub_pool().await?;
    let control = crate::hub_runtime::operator_agent_control();
    let named = session_id
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty());
    let session_ids = match &named {
        Some(id) => vec![id.clone()],
        None => local_session_ids(control.as_ref()).await?,
    };
    let now_ms = now_ms();
    let transcripts = ControlTranscript(Arc::clone(&control));
    let mut sessions = Vec::with_capacity(session_ids.len());
    for session_id in session_ids {
        let lines = match transcripts.tail(&session_id).await {
            Ok(lines) => lines,
            Err(error) if named.is_none() => {
                tracing::warn!(%error, session = %session_id, "summary dry run skipped a session");
                continue;
            }
            Err(error) => return Err(error.to_string()),
        };
        let message_count = u64::try_from(lines.len()).unwrap_or(u64::MAX);
        let summarizer = Summarizer::new(None, Arc::new(FixedTranscript(lines)));
        let estimate = summarizer
            .dry_run_summary_estimate(&pool, &config, &session_id, message_count, now_ms)
            .await
            .map_err(|error| error.to_string())?;
        sessions.push(SessionDryRunEstimate {
            session_id,
            estimate,
        });
    }
    let status = summary::summary_status(&pool, now_ms)
        .await
        .map_err(|error| error.to_string())?;
    let per_pass: i64 = sessions
        .iter()
        .filter_map(|session| session.estimate.estimated_cost_microusd)
        .fold(0, i64::saturating_add);
    let daily = per_pass
        .saturating_mul(DAY_MS / summary::MIN_INTERVAL_MS)
        .min(status.daily_cap_microusd);
    let reason = if sessions.is_empty() {
        "no_sessions"
    } else if sessions
        .iter()
        .any(|session| session.estimate.model_id.is_none())
    {
        "model_unavailable"
    } else if sessions
        .iter()
        .any(|session| session.estimate.estimated_cost_microusd.is_none())
    {
        "unknown_pricing"
    } else if !config.enabled {
        "disabled"
    } else {
        "ready"
    };
    Ok(SummaryDryRunResult {
        enabled: config.enabled,
        dry_run_completed: status.dry_run_completed,
        estimated_daily_usd: usd(daily),
        daily_cap_usd: usd(status.daily_cap_microusd),
        session_count: u64::try_from(sessions.len()).unwrap_or(u64::MAX),
        reason: reason.to_owned(),
        sessions,
    })
}

/// Turns the opt-in rolling summaries on or off (hub env file). Turning them on spends nothing
/// by itself: live passes still wait for a dry run and every budget gate.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_summary_set_enabled(enabled: bool) -> Result<SummaryOptInState, String> {
    run_blocking(move || {
        summary::set_enabled(enabled).map_err(|error| IpcError::internal(error.to_string()))
    })
    .await
    .map_err(|error| error.to_string())?;
    opt_in_state().await
}

/// The switch as the daemon will read it, and the hub's stored summary state.
async fn opt_in_state() -> Result<SummaryOptInState, String> {
    let enabled = run_blocking(|| Ok::<_, IpcError>(summary::enabled_now()))
        .await
        .map_err(|error| error.to_string())?;
    let now_ms = now_ms();
    let status = match crate::hub_runtime::operator_hub_pool().await {
        Ok(pool) => Some(
            summary::summary_status(&pool, now_ms)
                .await
                .map_err(|error| error.to_string())?,
        ),
        Err(error) => {
            tracing::warn!(%error, "summary opt-in state: the hub database was not read");
            None
        }
    };
    let Some(status) = status else {
        return Ok(SummaryOptInState {
            enabled,
            dry_run_completed: false,
            estimated_daily_usd: 0.0,
            daily_cap_usd: usd(ferryx_hub::spend_guard::summary_daily_cap_microusd()),
            session_count: 0,
            reason: "hub_unavailable".to_owned(),
        });
    };
    let reason = match (enabled, status.dry_run_completed) {
        (false, _) => "disabled",
        (true, false) => "dry_run_required",
        (true, true) => "enabled",
    };
    Ok(SummaryOptInState {
        enabled,
        dry_run_completed: status.dry_run_completed,
        estimated_daily_usd: usd(status.spent_today_microusd),
        daily_cap_usd: usd(status.daily_cap_microusd),
        session_count: status.summarized_sessions,
        reason: reason.to_owned(),
    })
}

/// This computer's agent sessions, at most [`MAX_DRY_RUN_SESSIONS`].
async fn local_session_ids(control: &dyn AgentControl) -> Result<Vec<String>, String> {
    let listed = control
        .execute(None, AgentOp::List)
        .await
        .map_err(|error| error.to_string())?;
    Ok(session_ids_of(&listed))
}

fn session_ids_of(listed: &serde_json::Value) -> Vec<String> {
    listed
        .get("sessions")
        .and_then(serde_json::Value::as_array)
        .map(|sessions| {
            sessions
                .iter()
                .filter_map(|session| session.get("sessionId").and_then(serde_json::Value::as_str))
                .filter(|id| !id.is_empty())
                .take(MAX_DRY_RUN_SESSIONS)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

fn usd(microusd: i64) -> f64 {
    microusd as f64 / MICROUSD_PER_USD
}

/// A transcript read once, so the dry run counts and estimates the same lines.
struct FixedTranscript(Vec<TranscriptLine>);

#[async_trait]
impl TranscriptSource for FixedTranscript {
    async fn tail(&self, _session_id: &str) -> ferryx_hub::Result<Vec<TranscriptLine>> {
        Ok(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dry_run_lists_named_sessions_only_and_is_bounded() {
        let many: Vec<_> = (0..40)
            .map(|index| serde_json::json!({ "sessionId": format!("s{index}") }))
            .collect();
        let listed = serde_json::json!({ "sessions": many });
        let ids = session_ids_of(&listed);
        assert_eq!(ids.len(), MAX_DRY_RUN_SESSIONS);
        assert_eq!(ids[0], "s0");
        let odd = serde_json::json!({ "sessions": [{ "sessionId": "" }, { "title": "x" }, { "sessionId": "a" }] });
        assert_eq!(session_ids_of(&odd), vec!["a".to_owned()]);
        assert!(session_ids_of(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn the_opt_in_state_serializes_in_camel_case() {
        let state = SummaryOptInState {
            enabled: true,
            dry_run_completed: false,
            estimated_daily_usd: 0.25,
            daily_cap_usd: usd(1_000_000),
            session_count: 2,
            reason: "dry_run_required".into(),
        };
        let wire = serde_json::to_value(&state).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "enabled": true, "dryRunCompleted": false, "estimatedDailyUsd": 0.25,
                "dailyCapUsd": 1.0, "sessionCount": 2, "reason": "dry_run_required",
            })
        );
    }
}
