//! A supervisor goal's completion goes through its lane's settlement, like every other lane.
//!
//! 1. **Claim.** A converged grading ([`super::completion`]) is recorded on the lane
//!    (`lanes.goal_claim_json`, migration 0077) and becomes a done claim
//!    ([`crate::lanes::settle::claim_done`]): the objection window opens, the lead is told once
//!    and a settlement wake is scheduled. The goal stays `verifying` with [`SETTLE_PENDING`].
//! 2. **Window.** For [`crate::lanes::settle::OBJECTION_WINDOW_SECS`] the lead (or the owner)
//!    may object ([`crate::lanes::settle::object_claim`]).
//! 3. **Settle.** When it closes, [`crate::lanes::settle::Settler::settle_claim`] re-runs every
//!    non-waived requirement's check live ([`contract_checks`]), checks the worktree for
//!    uncommitted or unpushed work and the lane for undelivered messages. A pass completes the
//!    goal in one transaction with the close intent ([`complete_claim`]), so a crash resumes the
//!    same close; the lane's worktree is then closed.
//! 4. **Reject.** Any failure, or an objection, is an automatic rejection ([`reject_claim`]): the
//!    goal goes back to the worker with the reasons as a corrective run within its turn budget,
//!    and the reasons are posted to the conversation the goal came from.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::completion::{
    correct_goal, RunEvidence, Verification, REVISION_CONFLICT, SETTLE_PENDING, SETTLE_REFUSED,
    VERIFIED,
};
use super::dispatcher::LANE_PAUSED;
use super::goal_delivery::{self, Mode};
use super::{
    check_revision, goal_of, require_binding, require_goal, require_holder, transition_goal_in,
    RunState, SupervisorError, SupervisorGoal, SupervisorRuntime,
};
use crate::goals::types::RequirementStatus;
use crate::lanes::signals::DoneSignal;
use crate::storage::{now_rfc3339, WriteTx};

/// What a converged grading claimed, kept on the lane until its window closes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimRecord {
    pub goal_id: String,
    pub goal_revision: i64,
    pub contract_revision: i64,
    pub generation: i64,
    pub run: RunEvidence,
    /// Each graded requirement and the attested refs its verdict cited.
    pub verdicts: Vec<(String, Vec<String>)>,
}

/// What [`record_claim`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claimed {
    /// The claim is open until `close_at`.
    Open { close_at: DateTime<Utc> },
    /// Nothing claimed: the goal moved ([`REVISION_CONFLICT`]) or its lane is paused.
    Skipped(&'static str),
}

/// What [`complete_claim`] decided for a lane whose checks passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimClose {
    /// The lane has no open supervisor goal: the plain lane settlement closes it.
    NotGoal,
    /// The goal completed and the close intent committed with it.
    Completed,
    /// The goal moved during the window, or its claim record is gone: refused with this reason.
    Stale(String),
}

fn storage(error: impl std::fmt::Display) -> SupervisorError {
    SupervisorError::Storage(error.to_string())
}

async fn claim_record(
    pool: &SqlitePool,
    lane: &str,
) -> Result<Option<ClaimRecord>, SupervisorError> {
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT goal_claim_json FROM lanes WHERE key = ?")
            .bind(lane)
            .fetch_optional(pool)
            .await?;
    Ok(stored
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok()))
}

/// The goal has a done claim open on its lane for its current revision: the lane is
/// `done_claimed` and its record names this goal at this revision.
pub async fn claim_open(pool: &SqlitePool, goal: &SupervisorGoal) -> Result<bool, SupervisorError> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(&goal.lane_key)
        .fetch_optional(pool)
        .await?;
    if status.as_deref() != Some(crate::lanes::state::LaneStatus::DoneClaimed.as_str()) {
        return Ok(false);
    }
    Ok(claim_record(pool, &goal.lane_key)
        .await?
        .is_some_and(|record| {
            record.goal_id == goal.goal_id && record.goal_revision == goal.revision
        }))
}

/// Records `claim` on the goal's lane, fenced on the goal's revision and `verifying` state, the
/// run's generation and the lane pause, then opens the lane's claim with `evidence` (the
/// worker's final report). The goal stays `verifying` with [`SETTLE_PENDING`] and the instant
/// it closes.
pub async fn record_claim(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &SupervisorGoal,
    claim: &ClaimRecord,
    evidence: &str,
    cwd: &str,
) -> Result<Claimed, SupervisorError> {
    let record = serde_json::to_string(claim)
        .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    require_holder(&goal.goal_id)?;
    let mut tx = pool.begin_write().await?;
    let now = require_goal(&mut tx, &goal.goal_id).await?;
    if check_revision(&now, goal.revision).is_err() || now.run_state != RunState::Verifying {
        return Ok(Claimed::Skipped(REVISION_CONFLICT));
    }
    if require_binding(&mut tx, &goal.goal_id).await?.generation != claim.generation {
        return Ok(Claimed::Skipped(REVISION_CONFLICT));
    }
    let paused: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lane_pauses WHERE lane_key = ? AND resumed_at IS NULL)",
    )
    .bind(&goal.lane_key)
    .fetch_one(&mut *tx)
    .await?;
    if paused {
        return Ok(Claimed::Skipped(LANE_PAUSED));
    }
    sqlx::query("UPDATE lanes SET goal_claim_json = ? WHERE key = ?")
        .bind(&record)
        .bind(&goal.lane_key)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    // A lane whose run started without the dispatcher's projection (an observed pane) is still
    // queued; a claim is made from work, so it is working first.
    if crate::lanes::state::status_of(pool, &goal.lane_key)
        .await
        .map_err(storage)?
        == Some(crate::lanes::state::LaneStatus::Queued)
    {
        crate::lanes::state::transition(
            pool,
            &goal.lane_key,
            crate::lanes::state::LaneStatus::Working,
            Some("supervisor claim"),
        )
        .await
        .map_err(storage)?;
    }
    let opened = crate::lanes::settle::claim_done(
        pool,
        rt,
        crate::lanes::settle::ClaimRequest {
            target: crate::lanes::settle::SettleTarget {
                key: &goal.lane_key,
                cwd,
            },
            evidence,
            advisory: Some("the supervisor's grading converged; the live re-check decides"),
        },
        Utc::now(),
    )
    .await
    .map_err(storage)?;
    let detail = format!(
        "{SETTLE_PENDING}: done claim open until {}; every check re-runs then",
        opened.close_at.to_rfc3339()
    );
    sqlx::query(
        "UPDATE supervisor_goals SET state_detail = ?, updated_at = ?
          WHERE goal_id = ? AND revision = ? AND run_state = 'verifying'",
    )
    .bind(&detail)
    .bind(now_rfc3339())
    .bind(&goal.goal_id)
    .bind(goal.revision)
    .execute(pool)
    .await?;
    rt.changes().announce(&goal.goal_id);
    Ok(Claimed::Open {
        close_at: opened.close_at,
    })
}

/// The checks a goal lane settles on, read from its live contract: each non-waived
/// requirement's typed check, and a reason for each requirement Ferryx cannot run a check for.
/// `None` for a lane without a goal contract (its `done_signals` apply).
pub async fn contract_checks(
    pool: &SqlitePool,
    lane: &str,
) -> crate::error::Result<Option<(Vec<DoneSignal>, Vec<String>)>> {
    let Some(contract) = crate::goals::contract::contract_of(pool, lane)
        .await
        .map_err(|error| crate::error::HubError::message(error.to_string()))?
    else {
        return Ok(None);
    };
    let mut signals = Vec::new();
    let mut reasons = Vec::new();
    for requirement in &contract.requirements {
        if requirement.status == RequirementStatus::Waived {
            continue;
        }
        match crate::goals::evidence::verifier_signal(&requirement.verifier) {
            Some(signal) => signals.push(signal),
            None => reasons.push(format!(
                "requirement {} has no check Ferryx can run",
                requirement.id
            )),
        }
    }
    Ok(Some((signals, reasons)))
}

/// Completes the goal a passed settlement closes: in one transaction, fenced on the claimed
/// goal revision, contract revision and generation, every graded requirement is marked met with
/// its refs and the run's provenance, the goal moves `verifying` to `completed` (settling the
/// lane `verified_done`), the close intent is recorded and the claim record cleared. A crash
/// after the commit resumes the close from that intent.
pub async fn complete_claim(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    lane: &str,
    close_at: DateTime<Utc>,
) -> crate::error::Result<ClaimClose> {
    let live: Option<String> = sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_goals
          WHERE lane_key = ? AND run_state NOT IN ('completed','cancelled')",
    )
    .bind(lane)
    .fetch_optional(pool)
    .await?;
    let Some(goal_id) = live else {
        return Ok(ClaimClose::NotGoal);
    };
    let to_hub = |error: SupervisorError| crate::error::HubError::message(error.to_string());
    let Some(record) = claim_record(pool, lane).await.map_err(to_hub)? else {
        return Ok(ClaimClose::Stale(format!(
            "goal {goal_id} has no recorded grading for this claim"
        )));
    };
    if record.goal_id != goal_id {
        return Ok(ClaimClose::Stale(format!(
            "the claim graded goal {}, not the lane's goal {goal_id}",
            record.goal_id
        )));
    }
    if let Some(reason) = super::parts_finish::completion_block(pool, &goal_id)
        .await
        .map_err(to_hub)?
    {
        return Ok(ClaimClose::Stale(reason));
    }
    let delivery = super::delivery_driver::pending_for(pool, &goal_id)
        .await
        .map_err(to_hub)?;
    match complete_in_tx(pool, rt, lane, &record, close_at, delivery).await {
        Ok(None) => {}
        Ok(Some(reason)) => return Ok(ClaimClose::Stale(reason)),
        Err(error) => return Err(to_hub(error)),
    }
    super::after_settle(pool, rt, &goal_id, RunState::Completed).await;
    rt.changes().announce(&goal_id);
    if let Err(error) =
        super::lessons::goal_completed(pool, &goal_id, Some(&record.run.request_id)).await
    {
        tracing::warn!(%error, goal = %goal_id, "injected lessons were not marked helped");
    }
    rt.poke_wakes();
    Ok(ClaimClose::Completed)
}

/// `Ok(Some(reason))`: refused, nothing written.
async fn complete_in_tx(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    lane: &str,
    record: &ClaimRecord,
    close_at: DateTime<Utc>,
    delivery: Option<(Mode, String)>,
) -> Result<Option<String>, SupervisorError> {
    let mut tx = pool.begin_write().await?;
    let goal = require_goal(&mut tx, &record.goal_id).await?;
    if goal.revision != record.goal_revision || goal.run_state != RunState::Verifying {
        return Ok(Some(format!(
            "the goal moved during the objection window (now {} at revision {})",
            goal.run_state, goal.revision
        )));
    }
    if require_binding(&mut tx, &goal.goal_id).await?.generation != record.generation {
        return Ok(Some(
            "the goal's run was replaced during the objection window".into(),
        ));
    }
    let contract_revision: Option<i64> =
        sqlx::query_scalar("SELECT revision FROM lane_goal WHERE lane_key = ?")
            .bind(lane)
            .fetch_optional(&mut *tx)
            .await?;
    if contract_revision != Some(record.contract_revision) {
        return Ok(Some(
            "the goal's requirements changed during the objection window".into(),
        ));
    }
    let provenance = record.run.provenance_ref();
    let at = now_rfc3339();
    for (req_id, refs) in &record.verdicts {
        let mut evidence_refs = refs.clone();
        evidence_refs.push(provenance.clone());
        let evidence_json = serde_json::to_string(&evidence_refs)
            .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
        sqlx::query(
            "UPDATE lane_goal_requirements SET status = ?, evidence_json = ?, updated_at = ?
              WHERE lane_key = ? AND req_id = ?",
        )
        .bind(RequirementStatus::Met.as_str())
        .bind(evidence_json)
        .bind(&at)
        .bind(lane)
        .bind(req_id)
        .execute(&mut *tx)
        .await?;
    }
    let detail = format!(
        "{VERIFIED}: {}",
        serde_json::to_string(&record.run).unwrap_or_default()
    );
    transition_goal_in(
        &mut tx,
        rt,
        &goal.goal_id,
        goal.revision,
        RunState::Verifying,
        RunState::Completed,
        Some(&detail),
    )
    .await?;
    let intent =
        crate::lanes::settle::close_intent_json_for(&mut tx, lane, "goal claim settled", close_at)
            .await?;
    sqlx::query(
        "UPDATE lanes SET close_intent_json = ?, claim_objection_until = NULL,
                goal_claim_json = NULL
          WHERE key = ?",
    )
    .bind(intent)
    .bind(lane)
    .execute(&mut *tx)
    .await?;
    if let Some((mode, head)) = delivery {
        goal_delivery::insert_delivery_in(&mut tx, &goal.goal_id, mode, Some(&head), None)
            .await
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
    }
    tx.commit().await?;
    Ok(None)
}

/// The key of the line telling a goal's conversation that its done claim was refused.
pub fn refusal_key(goal_id: &str, claim_at: &str) -> String {
    format!("goal-claim-refused:{goal_id}:{claim_at}")
}

/// A claim on `lane` was refused (`reasons`): an objection inside the window or a failed live
/// re-check. Its record is cleared; when the claimed goal is still `verifying` at the claimed
/// revision, it goes back to the worker as one corrective run naming the reasons (held for the
/// owner when its mode or budget does not allow one), and the refusal is posted once to the
/// conversation the goal came from. Returns what the goal did, `None` without a claim record.
pub async fn reject_claim(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    lane: &str,
    reasons: &[String],
) -> Result<Option<Verification>, SupervisorError> {
    let Some(record) = claim_record(pool, lane).await? else {
        return Ok(None);
    };
    let claim_at: Option<String> = sqlx::query_scalar("SELECT claim_at FROM lanes WHERE key = ?")
        .bind(lane)
        .fetch_optional(pool)
        .await?
        .flatten();
    sqlx::query("UPDATE lanes SET goal_claim_json = NULL WHERE key = ?")
        .bind(lane)
        .execute(pool)
        .await?;
    let Some(goal) = goal_of(pool, &record.goal_id).await? else {
        return Ok(None);
    };
    if goal.run_state != RunState::Verifying || goal.revision != record.goal_revision {
        // The owner moved the goal meanwhile: their instruction is what goes out.
        return Ok(None);
    }
    let detail = if reasons.is_empty() {
        "the lead objected".to_owned()
    } else {
        reasons.join("; ")
    };
    let line =
        format!("{SETTLE_REFUSED}: the done claim was refused: {detail}. Sent back to the worker.");
    // A part's refusals are progress; its parent reports once.
    if super::plan_parts::parent_of(pool, &goal.goal_id)
        .await?
        .is_none()
    {
        if let Err(error) = super::goal_report::report_line(
            pool,
            &goal.goal_id,
            &refusal_key(&goal.goal_id, claim_at.as_deref().unwrap_or("claim")),
            &line,
        )
        .await
        {
            tracing::warn!(%error, goal = %goal.goal_id, "the claim refusal was not posted to the goal's thread");
        }
    }
    let unmet: Vec<String> = record.verdicts.iter().map(|(id, _)| id.clone()).collect();
    let instruction = format!(
        "Your done claim was refused when Ferryx re-checked the work: {detail}. Fix each reason (commit any unsent work), run every done check again, and report."
    );
    correct_goal(
        pool,
        rt,
        None,
        &goal,
        &instruction,
        &[],
        unmet,
        SETTLE_REFUSED,
    )
    .await
    .map(Some)
}
