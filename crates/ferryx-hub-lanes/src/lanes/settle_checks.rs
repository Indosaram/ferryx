//! The live re-checks a settlement runs at the instant it closes, never at claim time: unsent
//! work, every done check passing now, and no undelivered accepted message. Every reason is a
//! refusal; none is a warning.
use sqlx::SqlitePool;

use super::settle::SettleTarget;
use super::settle_worktree::{remote_worktree_reasons, within_grant, worktree_reasons};
use super::signals::{check_signals_for_host, DoneSignal, SignalResult};
use crate::error::{HubError, Result};
use crate::goals::evidence::{admitted_revision, check_admitted};

/// The three checks, in order.
pub async fn live_reasons(
    pool: &SqlitePool,
    target: SettleTarget<'_>,
    signals: &[DoneSignal],
) -> Result<Vec<String>> {
    let host = super::state::lane_host(pool, target.key).await?;
    let mut reasons = if target.cwd.trim().is_empty() {
        // A lane with no working directory has no worktree to check.
        Vec::new()
    } else if crate::supervisor::lane_origin::is_cron_lane(pool, target.key).await? {
        // A cron goal fixes the job's live checkout under an edit-and-test grant: its edit
        // stays uncommitted and unpushed by design, and the job's verified run decides done.
        Vec::new()
    } else if let Some(host) = host
        .as_deref()
        .filter(|host| crate::paired_lane::is_paired(Some(host)))
    {
        within_grant(
            pool,
            target.key,
            remote_worktree_reasons(host, target.cwd).await,
        )
        .await?
    } else {
        worktree_reasons(pool, target.key, target.cwd).await?
    };
    // A cron remediation lane settles on the hub's own verified rerun, never on the lane's
    // claim; the rerun runs now, not read from the claim.
    let checks = match Box::pin(crate::ports::ports().cron_lane_checks(pool, target.key)).await? {
        Some(checks) => checks,
        None => admitted_checks(pool, target, host.as_deref(), signals).await?,
    };
    for check in checks.iter().filter(|check| !check.passed) {
        reasons.push(format!(
            "done signal failed now: {} ({})",
            check.signal, check.detail
        ));
    }
    reasons.extend(undelivered_reasons(pool, target.key).await?);
    Ok(reasons)
}

/// Every done check run now. Where the lane has an admitted source revision, a verifier script
/// runs as it was there, as in the evidence that opened the claim.
async fn admitted_checks(
    pool: &SqlitePool,
    target: SettleTarget<'_>,
    host: Option<&str>,
    signals: &[DoneSignal],
) -> Result<Vec<SignalResult>> {
    let cwd = std::path::Path::new(target.cwd);
    let admitted = admitted_revision(pool, target.key)
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    let Some(admitted) = admitted else {
        return Ok(check_signals_for_host(signals, cwd, host).await);
    };
    let mut checks = Vec::with_capacity(signals.len());
    for signal in signals {
        match check_admitted(host, target.cwd, Some(&admitted), signal.clone()).await {
            Ok(check) => checks.extend(check),
            Err(detail) => checks.push(SignalResult {
                signal: "verifier".to_owned(),
                passed: false,
                detail,
            }),
        }
    }
    Ok(checks)
}

/// A lane event the lead never received, and an instruction a worker took but never started.
/// The settlement's own claim and objection notices are excluded: they are the settlement's
/// narration to the lead, not work still owed.
async fn undelivered_reasons(pool: &SqlitePool, key: &str) -> Result<Vec<String>> {
    let events: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, kind FROM lane_events WHERE lane_key = ? AND delivered_at IS NULL
           AND kind NOT IN ('settlement_claim','settlement_objection') ORDER BY id",
    )
    .bind(key)
    .fetch_all(pool)
    .await?;
    let mut reasons: Vec<String> = events
        .into_iter()
        .map(|(id, kind)| format!("undelivered {kind} message #{id}"))
        .collect();
    let dispatches: Vec<(String, String)> = sqlx::query_as(
        "SELECT d.request_id, d.state FROM supervisor_dispatches d
           JOIN supervisor_goals g ON g.goal_id = d.goal_id
          WHERE g.lane_key = ? AND d.state IN ('claimed','accepted') ORDER BY d.id",
    )
    .bind(key)
    .fetch_all(pool)
    .await?;
    reasons.extend(
        dispatches
            .into_iter()
            .map(|(request_id, state)| format!("undelivered instruction {request_id} ({state})")),
    );
    Ok(reasons)
}
