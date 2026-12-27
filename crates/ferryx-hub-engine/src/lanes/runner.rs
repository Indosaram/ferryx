//! Drives a lane by launching a pane and sending it its brief through agent control.
//! Screen text is never evidence: nothing on the pane's screen or in its history claims the
//! lane. A worker claims done through a typed hub tool, and an interrupted claim recorded that
//! way is settled here after its objection window.
use std::sync::Arc;

use serde_json::json;
use sqlx::SqlitePool;

use super::guard::{GuardThresholds, HostLoad};
#[cfg(test)]
use super::guard::{BUILD_LANES_FULL, MAX_BUILD_LANES_KEY};
use super::settle::{SettleTarget, Settler};
use super::settle_stop::AgentControlStopper;
use super::state::{self, set_host, transition, LaneStatus};
use crate::agent_control::{AgentControl, AgentOp, TaskLauncher};
use crate::error::{HubError, Result};

/// Code of a refused drive, reopen or send to a legacy lane: one under a legacy goal contract, or
/// one of legacy origin ([`crate::supervisor::cutover::legacy_history_lane`]). The legacy intake
/// that drove such lanes is gone; the lane is history until an explicit adoption moves its work
/// to the unified supervisor.
pub use crate::lane_state::LEGACY_LANE_HISTORICAL;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveReport {
    pub session_id: String,
    pub status: LaneStatus,
}

pub struct LaneRunner {
    pub pool: SqlitePool,
    /// The hub generation the lane is driven in (a resumed claim wakes its due driver).
    pub runtime: Arc<crate::supervisor::SupervisorRuntime>,
    pub control: Arc<dyn AgentControl>,
    pub launcher: Arc<dyn TaskLauncher>,
    pub load: HostLoad,
    pub thresholds: GuardThresholds,
}

impl LaneRunner {
    pub async fn drive(&self, key: &str) -> Result<DriveReport> {
        let row: Option<(String, String, String, String, Option<String>, String)> = sqlx::query_as(
            "SELECT status, cwd, title, done_signals, omo_thread_id, brief_path FROM lanes WHERE key = ?",
        )
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        let Some((status, cwd, title, done_signals, pane, brief_path)) = row else {
            return Err(HubError::message(format!("lane {key} not found")));
        };
        // omo's runner skips a paused lane: no launch, no nudge, no claim reading.
        if super::pause::is_paused(&self.pool, key).await? {
            return Err(HubError::message(format!("lane {key} is paused")));
        }
        if crate::supervisor::owner_commands::is_stopped(&self.pool).await? {
            return Err(HubError::message(format!(
                "lane {key} waits: the owner stopped everything"
            )));
        }
        // A lane of legacy origin, or under a legacy goal contract, was the owner's legacy
        // supervision. That intake no longer exists, so the lane is never driven again: only an
        // adoption moves its work. Lanes created since (cron remediation, tracker issues) run.
        if legacy_history(&self.pool, key).await? {
            return Err(HubError::LegacyLaneHistorical(format!(
                "lane {key} is legacy history now that the legacy intake is gone; adopt it to continue"
            )));
        }
        let mut session_id = pane.unwrap_or_default();
        // Resume settlement before reading the pane: the claim may have survived a crash
        // even when its pane (or the claim line in its history) did not.
        if status == "done_claimed" {
            let evidence: Option<String> =
                sqlx::query_scalar("SELECT claim_evidence FROM lanes WHERE key = ?")
                    .bind(key)
                    .fetch_one(&self.pool)
                    .await?;
            if evidence.filter(|value| !value.trim().is_empty()).is_none() {
                transition(
                    &self.pool,
                    key,
                    LaneStatus::NotDone,
                    Some("interrupted claim has no evidence"),
                )
                .await?;
            } else {
                // A claim settles only after its objection window and its live checks; before
                // that this is a pending claim, not a verdict.
                Settler {
                    pool: &self.pool,
                    runtime: &self.runtime,
                    stopper: Some(&AgentControlStopper(self.control.clone())),
                }
                .settle_claim(SettleTarget { key, cwd: &cwd }, chrono::Utc::now())
                .await?;
            }
            let status = state::status_of(&self.pool, key)
                .await?
                .ok_or_else(|| HubError::message(format!("lane {key} disappeared")))?;
            return Ok(DriveReport { session_id, status });
        }
        let mut cwd = cwd;
        let mut host = state::lane_host(&self.pool, key).await?;
        if status == "queued" {
            // A build lane waits while this machine already runs its limit of build lanes:
            // concurrent cargo builds starve every pane on the host. The slot is held until the
            // lane is `working`, so a concurrent drive counts it. A lane this machine does not admit
            // goes to a paired host below, where this limit does not apply.
            let admitted = self.load.admit(&self.thresholds);
            let configured = self.thresholds.build_lanes_max;
            let _build_slot = if admitted
                && configured > 0
                && super::guard::lane_mentions_build(&title, &brief_path).await
            {
                let cap = super::guard::build_lanes_cap(configured).await;
                let slot = super::guard::build_launch_slot().await;
                let working = super::guard::working_build_lanes(&self.pool, None).await?;
                if working >= cap {
                    tracing::info!(
                        lane = key,
                        working,
                        cap,
                        "build lane stays queued at the build lane limit"
                    );
                    let reason = super::guard::build_lanes_full(key, working, cap, configured);
                    super::guard::set_queued_reason(&self.pool, key, Some(&reason)).await?;
                    return Err(HubError::message(reason));
                }
                Some(slot)
            } else {
                None
            };
            if admitted {
                // omo's auto worktree: a lane at a repository root gets its own checkout.
                if let Some(tree) = super::worktree::create(&self.pool, key, &cwd).await? {
                    cwd = tree;
                }
                session_id = self.launcher.launch_pane(&cwd, &[]).await?;
            } else {
                // This machine is full: hand the lane to the best-scoring paired host, in a new
                // worktree there. Signals that read local files or run commands keep it here.
                let placement = if super::placement::portable(&done_signals) {
                    let hosts = self.launcher.remote_hosts().await?;
                    let now_ms = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0);
                    super::placement::idle_host(
                        self.control.as_ref(),
                        &hosts,
                        &super::placement::seat_ledger(),
                        now_ms,
                        self.thresholds.disk_free_min_gb,
                    )
                    .await
                    .reservation
                } else {
                    None
                };
                let Some(seat) = placement else {
                    return Err(HubError::message(format!(
                        "guard refused to launch lane {key}"
                    )));
                };
                let target = seat.host().to_owned();
                // The seat stays promised until the pane is launched and recorded, and is given
                // back as soon as this scope ends, launched or failed.
                let remote = self.launcher.launch_remote_pane(&target, &cwd, key).await?;
                set_host(&self.pool, key, &target).await?;
                tracing::info!(lane = key, host = %target, score = seat.score(), "lane placed on a paired host");
                drop(seat);
                session_id = remote.session_id;
                host = Some(target);
            }
            // The attach refuses a lane the supervisor adopted while this launch ran, in the
            // same statement, so the legacy path never starts a second worker on adopted work.
            if !crate::supervisor::attach_legacy_pane(&self.pool, key, &session_id).await? {
                // The launcher has no close operation; nothing was sent to the pane.
                tracing::warn!(
                    lane = key,
                    session_id = %session_id,
                    "lane was adopted by the supervisor during its legacy launch; the launched pane is left unused"
                );
                return Err(HubError::message(format!(
                    "{}: lane {key} was adopted by the supervisor during its legacy launch; the hub dispatcher drives it. The launched pane {session_id} was left unused and can be closed",
                    crate::supervisor::SUPERVISOR_OWNED
                )));
            }
            transition(&self.pool, key, LaneStatus::Working, Some("launched")).await?;
            super::guard::set_queued_reason(&self.pool, key, None).await?;
            drop(_build_slot);
            // A lane with a brief file (cron remediation) sends the brief with the title.
            self.send_brief(
                key,
                host.as_deref(),
                &session_id,
                &title,
                &done_signals,
                &brief_path,
            )
            .await?;
        } else if host.is_none() {
            // A reopened lane gets its removed worktree back before the pane is read.
            super::worktree::restore(&self.pool, key).await?;
        }
        // A re-driven lane whose brief was never acknowledged (a lost or ambiguous send), or
        // whose brief changed since, gets the brief again.
        if matches!(status.as_str(), "working" | "blocked")
            && !session_id.is_empty()
            && !brief_path.trim().is_empty()
        {
            let ack: (Option<String>, Option<String>) =
                sqlx::query_as("SELECT brief_ack_path, brief_ack_sha256 FROM lanes WHERE key = ?")
                    .bind(key)
                    .fetch_one(&self.pool)
                    .await?;
            let current = tokio::fs::read_to_string(brief_path.trim())
                .await
                .ok()
                .map(|c| brief_sha256(&c));
            if ack.0.as_deref() != Some(brief_path.trim()) || current.is_none() || ack.1 != current
            {
                self.send_brief(
                    key,
                    host.as_deref(),
                    &session_id,
                    &title,
                    &done_signals,
                    &brief_path,
                )
                .await?;
            }
        }
        let status = state::status_of(&self.pool, key)
            .await?
            .ok_or_else(|| HubError::message(format!("lane {key} disappeared")))?;
        let _ = json!({"sessionId": session_id});
        Ok(DriveReport { session_id, status })
    }
}

/// Code recorded on a lane whose brief send returned no success marker.
pub const BRIEF_SEND_AMBIGUOUS: &str = "BRIEF_SEND_AMBIGUOUS";

/// Lowercase hex sha256 of the brief file content, as stored in `lanes.brief_ack_sha256`.
pub fn brief_sha256(content: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

/// A positively identified send success. The CLI wrapper adds `"ok": true`; the daemon
/// bridge returns the gateway result unchanged, `{"receipt": {requestId, stage}}`, which is
/// built only for an accepted input (`ReferenceInputOutcome::Accepted`). Any present `ok`
/// that is not `true` overrides a receipt, and the receipt must name this request.
fn brief_send_succeeded(result: &serde_json::Value, request_id: &str) -> bool {
    match result.get("ok") {
        Some(ok) => ok.as_bool() == Some(true),
        None => result.get("receipt").is_some_and(|receipt| {
            receipt.get("requestId").and_then(|id| id.as_str()) == Some(request_id)
                && matches!(
                    receipt.get("stage").and_then(|stage| stage.as_str()),
                    Some("accepted" | "providerRead")
                )
        }),
    }
}

impl LaneRunner {
    /// Sends the title and brief once. Records the brief ack (path + sha256) only on a
    /// positively identified success (`brief_send_succeeded`); any other result, or an
    /// unknown-outcome error, is escalated as ambiguous (`brief_escalation`) and leaves the
    /// ack absent.
    async fn send_brief(
        &self,
        key: &str,
        host: Option<&str>,
        session_id: &str,
        title: &str,
        done_signals: &str,
        brief_path: &str,
    ) -> Result<()> {
        let path = brief_path.trim();
        let content = match path {
            "" => None,
            path => tokio::fs::read_to_string(path).await.ok(),
        };
        let brief = content
            .as_deref()
            .map(|brief| format!("\n\n{brief}"))
            .unwrap_or_default();
        let text = format!(
            "{title}{brief}\n\nDone = {done_signals}\n\nClaim completion with a standalone line: [CLAIM_DONE] {key} | <checkable evidence>. A [REPORT] done line is not a claim."
        );
        // Recheck the ack while atomically claiming delivery. The timestamp marker is a
        // five-minute lease; its random suffix fences off a sender whose lease expired.
        let sha = content.as_deref().map(brief_sha256);
        let lease: Option<String> = sqlx::query_scalar(
            "UPDATE lanes SET brief_ack_path = NULL, brief_ack_sha256 = NULL,
                 brief_ack_at = 'sending:' || datetime('now') || ':' || lower(hex(randomblob(16)))
             WHERE key = ?
               AND (brief_ack_at IS NULL OR brief_ack_at NOT LIKE 'sending:%'
                    OR substr(brief_ack_at, 9, 19) <= datetime('now', '-5 minutes'))
               AND (? IS NULL OR brief_ack_path IS NULL OR brief_ack_sha256 IS NULL
                    OR brief_ack_path <> ? OR brief_ack_sha256 <> ?)
             RETURNING brief_ack_at",
        )
        .bind(key)
        .bind(&sha)
        .bind(path)
        .bind(&sha)
        .fetch_optional(&self.pool)
        .await?;
        let Some(lease) = lease else {
            return Ok(());
        };
        let request_id = format!("lane-{key}-brief");
        let sent = self
            .control
            .execute(
                host,
                AgentOp::Send {
                    session_id: session_id.to_owned(),
                    text,
                    request_id: request_id.clone(),
                },
            )
            .await;
        let problem = match sent {
            Ok(result) if brief_send_succeeded(&result, &request_id) => {
                match (path, content.as_deref()) {
                    ("", _) => {
                        sqlx::query("UPDATE lanes SET brief_ack_at = NULL WHERE key = ? AND brief_ack_at = ?")
                            .bind(key)
                            .bind(&lease)
                            .execute(&self.pool)
                            .await?;
                        None
                    }
                    (path, Some(content)) => {
                        sqlx::query(
                            "UPDATE lanes SET brief_ack_path = ?, brief_ack_sha256 = ?, brief_ack_at = CURRENT_TIMESTAMP, brief_escalation = NULL WHERE key = ? AND brief_ack_at = ?",
                        )
                        .bind(path)
                        .bind(brief_sha256(content))
                        .bind(key)
                        .bind(&lease)
                        .execute(&self.pool)
                        .await?;
                        None
                    }
                    (path, None) => Some(format!(
                        "{BRIEF_SEND_AMBIGUOUS}: brief {path} unreadable; sent without it"
                    )),
                }
            }
            Ok(result) => Some(format!(
                "{BRIEF_SEND_AMBIGUOUS}: send result has no success marker: {result}"
            )),
            Err(error)
                if error
                    .to_string()
                    .contains(crate::agent_control::OPERATION_OUTCOME_UNKNOWN) =>
            {
                Some(format!("{BRIEF_SEND_AMBIGUOUS}: {error}"))
            }
            Err(error) => {
                sqlx::query("UPDATE lanes SET brief_ack_path = NULL, brief_ack_sha256 = NULL, brief_ack_at = NULL WHERE key = ? AND brief_ack_at = ?")
                    .bind(key)
                    .bind(&lease)
                    .execute(&self.pool)
                    .await?;
                return Err(error);
            }
        };
        if let Some(problem) = problem {
            tracing::warn!(lane = key, %problem, "lane brief delivery is ambiguous; escalated, not recorded as sent");
            sqlx::query("UPDATE lanes SET brief_ack_path = NULL, brief_ack_sha256 = NULL, brief_ack_at = NULL, brief_escalation = ? WHERE key = ? AND brief_ack_at = ?")
                .bind(&problem)
                .bind(key)
                .bind(&lease)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }
}

/// The lane carries a legacy goal contract that is not off: owner supervision.
/// Whether lane `key` is legacy history: of legacy origin, or under a legacy goal contract.
pub async fn legacy_history(pool: &SqlitePool, key: &str) -> Result<bool> {
    let goal: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lane_goal WHERE lane_key = ? AND mode <> 'off')",
    )
    .bind(key)
    .fetch_one(pool)
    .await?;
    Ok(goal || crate::supervisor::cutover::legacy_history_lane(pool, key).await?)
}
