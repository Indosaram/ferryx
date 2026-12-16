//! The live re-checks a settlement runs at the instant it closes, never at claim time: unsent
//! work, every done check passing now, and no undelivered accepted message. Every reason is a
//! refusal; none is a warning.
use sqlx::SqlitePool;

use super::settle::SettleTarget;
use super::settle_worktree::{remote_worktree_reasons, worktree_reasons};
use super::signals::{check_signals_for_host, DoneSignal};
use crate::error::Result;

/// The three checks, in order.
pub(crate) async fn live_reasons(
    pool: &SqlitePool,
    target: SettleTarget<'_>,
    signals: &[DoneSignal],
) -> Result<Vec<String>> {
    let host = super::state::lane_host(pool, target.key).await?;
    let mut reasons = if target.cwd.trim().is_empty() {
        // A lane with no working directory has no worktree to check.
        Vec::new()
    } else if crate::supervisor::system_work::is_cron_lane(pool, target.key).await? {
        // A cron goal fixes the job's live checkout under an edit-and-test grant: its edit
        // stays uncommitted and unpushed by design, and the job's verified run decides done.
        Vec::new()
    } else if let Some(host) = host
        .as_deref()
        .filter(|host| crate::paired_lane::is_paired(Some(host)))
    {
        remote_worktree_reasons(host, target.cwd).await
    } else {
        worktree_reasons(pool, target.key, target.cwd).await?
    };
    // A cron remediation lane settles on the hub's own verified rerun, never on the lane's
    // claim; the rerun runs now, not read from the claim.
    let checks = match Box::pin(crate::cron_remediate::settle_lane(pool, target.key)).await? {
        Some(checks) => checks,
        None => {
            check_signals_for_host(signals, std::path::Path::new(target.cwd), host.as_deref()).await
        }
    };
    for check in checks.iter().filter(|check| !check.passed) {
        reasons.push(format!(
            "done signal failed now: {} ({})",
            check.signal, check.detail
        ));
    }
    reasons.extend(undelivered_reasons(pool, target.key).await?);
    if let Some(pr) = super::pull_request::for_lane(pool, target.key).await? {
        let local_head = read_local_head_sha(target.cwd).await;
        reasons.extend(super::pull_request::pr_merge_gate_reasons(
            &pr,
            local_head.as_deref(),
        ));
    }
    Ok(reasons)
}

async fn read_local_head_sha(cwd: &str) -> Option<String> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let output = tokio::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(trimmed)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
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
