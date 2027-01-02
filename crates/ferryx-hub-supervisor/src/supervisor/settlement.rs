//! A supervisor goal's completion goes through its lane's settlement, like every other lane.
//!
//! 1. **Claim.** A converged grading ([`super::completion`]) passes the live checks of step 3
//!    and `CheckPassed`, with its record on the lane (`lanes.goal_claim_json`, migration 0077):
//!    the objection window opens and the lead is told once. A part of a plan is done at once.
//! 2. **Window.** For [`crate::lanes::settle::OBJECTION_WINDOW_SECS`] the lead (or the owner)
//!    may object ([`crate::lanes::settle::object_claim`]).
//! 3. **Settle.** When it closes, [`crate::lanes::settle::Settler::settle_claim`] re-runs every
//!    non-waived requirement's check live ([`contract_checks`]), checks the worktree for
//!    uncommitted or unpushed work and the lane for undelivered messages. A pass is `Finish`
//!    ([`complete_claim`]), which records the close intent in the same commit, so a crash resumes
//!    the same close; the lane's worktree is then closed.
//! 4. **Reject.** Any failure, or an objection, is an automatic rejection ([`reject_claim`]): the
//!    goal goes back to the worker with the reasons as a corrective run within its turn budget,
//!    and the reasons are posted to the conversation the goal came from.
use chrono::{DateTime, Utc};
pub use ferryx_hub_lanes::supervisor::settlement::*;
use ferryx_hub_work::store::{self, Applied, Context, StoreError};
use ferryx_hub_work::{BlockKind, Command, Phase, Refusal, Work};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

use super::completion::{correct_goal, hold_goal, RunEvidence, REVISION_CONFLICT, SETTLE_REFUSED};
use super::dispatcher::LANE_PAUSED;
use super::goal_delivery::Mode;
use super::{
    announce_work, goal_of, require_binding, require_holder, work_error, SupervisorError,
    SupervisorGoal, SupervisorRuntime,
};
use crate::goals::types::RequirementStatus;
use crate::lanes::settle::{
    announce_claim, finish_close, live_reasons, CloseRequest, SettleTarget, SETTLED_REASON,
};
use crate::lanes::settle_stop::SessionStopper;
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
    /// Each requirement judged complete and the Ferryx checks that proved it.
    pub verdicts: Vec<(String, Vec<String>)>,
}

/// The check a claim passed, as [`record_claim`] takes it.
#[derive(Clone, Copy)]
pub struct PassedCheck<'a> {
    /// The request revision that was judged.
    pub request_revision: u64,
    /// The worker's final report, told to the lead.
    pub evidence: &'a str,
    pub cwd: &'a str,
    /// Stops the session of a goal that is done at once.
    pub stopper: Option<&'a dyn SessionStopper>,
}

/// What [`record_claim`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claimed {
    /// The claim is open until `close_at`.
    Open { close_at: DateTime<Utc> },
    /// The live gate failed; nothing was written.
    Refused(Vec<String>),
    /// Nothing claimed: the goal moved ([`REVISION_CONFLICT`]) or its lane is paused.
    Skipped(&'static str),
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

/// Applies one verdict of the checker inside the caller's write transaction, in the same
/// transaction that compares it with the request it judged. `None`: the goal is not in checking
/// at `request_revision`, or something else holds it; nothing changed.
pub(super) async fn verdict_in(
    conn: &mut SqliteConnection,
    rt: &SupervisorRuntime,
    goal_id: &str,
    request_revision: u64,
    command: Command,
    delivery: Option<(Mode, String)>,
    now_ms: i64,
) -> Result<Option<Applied>, SupervisorError> {
    let work = load_work(conn, goal_id).await?;
    if work.phase != Phase::Checking || work.request_revision != request_revision {
        return Ok(None);
    }
    let context = Context {
        revocations: rt.revocations(),
        now_ms,
        delivery: delivery
            .as_ref()
            .map(|(mode, head)| (mode.as_str(), head.as_str())),
    };
    match store::apply_in(conn, &context, goal_id, command).await {
        Ok(applied) => Ok(Some(applied)),
        Err(StoreError::Refused(Refusal::Stale | Refusal::Blocked)) => Ok(None),
        Err(error) => Err(work_error(goal_id, error)),
    }
}

/// [`verdict_in`] in its own transaction, announced after the commit.
pub(super) async fn verdict(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    request_revision: u64,
    command: Command,
) -> Result<Option<Applied>, SupervisorError> {
    require_holder(goal_id)?;
    let mut tx = pool.begin_write().await?;
    let now_ms = Utc::now().timestamp_millis();
    let applied = verdict_in(
        &mut tx,
        rt,
        goal_id,
        request_revision,
        command,
        None,
        now_ms,
    )
    .await?;
    if let Some(applied) = &applied {
        tx.commit().await?;
        announce_work(rt, applied);
    }
    Ok(applied)
}

pub(super) async fn load_work(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<Work, SupervisorError> {
    store::load(conn, goal_id)
        .await
        .map_err(|error| work_error(goal_id, error))
}

/// Everything that must hold, checked now, for a goal to pass its check: the parts, every
/// non-waived requirement's own check, the worktree and the lane's messages.
async fn gate(
    pool: &SqlitePool,
    goal_id: &str,
    lane: &str,
    cwd: &str,
) -> crate::error::Result<Vec<String>> {
    let to_hub = |error: SupervisorError| crate::error::HubError::message(error.to_string());
    if let Some(reason) = super::parts_finish::completion_block(pool, goal_id)
        .await
        .map_err(to_hub)?
    {
        return Ok(vec![reason]);
    }
    let Some((signals, mut reasons)) = contract_checks(pool, lane).await? else {
        return Ok(vec![format!("lane {lane} has no goal contract")]);
    };
    let target = SettleTarget { key: lane, cwd };
    reasons.extend(live_reasons(pool, target, &signals).await?);
    Ok(reasons)
}

/// Passes the check of `claim`'s run: the live gate first, then `CheckPassed` with the claim
/// record in one transaction. A part of a plan is done in that commit; any other goal opens its
/// objection window, and the lead is told once.
pub async fn record_claim(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &SupervisorGoal,
    claim: &ClaimRecord,
    passed: PassedCheck<'_>,
) -> Result<Claimed, SupervisorError> {
    let record = serde_json::to_string(claim)
        .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    let reasons = gate(pool, &goal.goal_id, &goal.lane_key, passed.cwd)
        .await
        .map_err(storage)?;
    if !reasons.is_empty() {
        return Ok(Claimed::Refused(reasons));
    }
    let delivery = super::delivery_driver::pending_for(pool, &goal.goal_id).await?;
    require_holder(&goal.goal_id)?;
    let mut tx = pool.begin_write().await?;
    if require_binding(&mut tx, &goal.goal_id).await?.generation != claim.generation {
        return Ok(Claimed::Skipped(REVISION_CONFLICT));
    }
    if crate::lanes::pause::is_paused_in(&mut tx, &goal.lane_key)
        .await
        .map_err(storage)?
    {
        return Ok(Claimed::Skipped(LANE_PAUSED));
    }
    let command = Command::CheckPassed {
        request_revision: passed.request_revision,
        evidence_id: claim.run.request_id.clone(),
    };
    let now = Utc::now();
    let Some(applied) = verdict_in(
        &mut tx,
        rt,
        &goal.goal_id,
        passed.request_revision,
        command,
        delivery,
        now.timestamp_millis(),
    )
    .await?
    else {
        return Ok(Claimed::Skipped(REVISION_CONFLICT));
    };
    sqlx::query("UPDATE lanes SET goal_claim_json = ? WHERE key = ?")
        .bind(&record)
        .bind(&goal.lane_key)
        .execute(&mut *tx)
        .await?;
    let work = load_work(&mut tx, &goal.goal_id).await?;
    let done = work.phase == Phase::Done;
    if done {
        mark_met(&mut tx, &goal.lane_key, claim).await?;
    }
    let until: Option<String> =
        sqlx::query_scalar("SELECT claim_objection_until FROM lanes WHERE key = ?")
            .bind(&goal.lane_key)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    ferryx_hub_work::crash_point::reached(
        "check_passed",
        ferryx_hub_work::crash_point::At::Committed,
    );
    announce_work(rt, &applied);
    if done {
        after_done(pool, &goal.goal_id, &claim.run.request_id).await;
        let request = CloseRequest {
            key: &goal.lane_key,
            reason: SETTLED_REASON,
            resumed: false,
            stopper: passed.stopper,
        };
        finish_close(pool, request).await.map_err(storage)?;
        return Ok(Claimed::Open { close_at: now });
    }
    let close_at = until
        .as_deref()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map_or(now, |at| at.with_timezone(&Utc));
    announce_claim(
        pool,
        &goal.lane_key,
        passed.evidence,
        close_at,
        Some("the supervisor's grading converged; the live re-check decides"),
    )
    .await
    .map_err(storage)?;
    Ok(Claimed::Open { close_at })
}

/// Marks every graded requirement met with its checks and the run it was proven on.
async fn mark_met(
    conn: &mut SqliteConnection,
    lane: &str,
    record: &ClaimRecord,
) -> Result<(), SupervisorError> {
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
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn after_done(pool: &SqlitePool, goal_id: &str, request_id: &str) {
    if let Err(error) = super::lessons::goal_completed(pool, goal_id, Some(request_id)).await {
        tracing::warn!(%error, goal = %goal_id, "injected lessons were not marked helped");
    }
}

/// Completes the goal whose objection window closed and whose live checks passed: `Finish`
/// with the requirements marked met, in one transaction.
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
    match finish_in_tx(pool, rt, lane, &record, close_at)
        .await
        .map_err(to_hub)?
    {
        Ok(applied) => announce_work(rt, &applied),
        Err(reason) => return Ok(ClaimClose::Stale(reason)),
    }
    after_done(pool, &goal_id, &record.run.request_id).await;
    Ok(ClaimClose::Completed)
}

/// `Ok(Err(reason))`: refused, nothing written.
async fn finish_in_tx(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    lane: &str,
    record: &ClaimRecord,
    close_at: DateTime<Utc>,
) -> Result<Result<Applied, String>, SupervisorError> {
    let delivery = super::delivery_driver::pending_for(pool, &record.goal_id).await?;
    require_holder(&record.goal_id)?;
    let mut tx = pool.begin_write().await?;
    let work = load_work(&mut tx, &record.goal_id).await?;
    let Some(judged) = work.evidence.as_ref().map(|e| e.request_revision) else {
        return Ok(Err("the goal has no passed check".into()));
    };
    if require_binding(&mut tx, &record.goal_id).await?.generation != record.generation {
        return Ok(Err(
            "the goal's run was replaced during the objection window".into(),
        ));
    }
    let contract_revision: Option<i64> =
        sqlx::query_scalar("SELECT revision FROM lane_goal WHERE lane_key = ?")
            .bind(lane)
            .fetch_optional(&mut *tx)
            .await?;
    if contract_revision != Some(record.contract_revision) {
        return Ok(Err(
            "the goal's requirements changed during the objection window".into(),
        ));
    }
    mark_met(&mut tx, lane, record).await?;
    let command = Command::Finish {
        request_revision: judged,
    };
    // The settlement's clock has passed the window it closes.
    let now_ms = Utc::now().max(close_at).timestamp_millis();
    let Some(applied) = verdict_in(
        &mut tx,
        rt,
        &record.goal_id,
        judged,
        command,
        delivery,
        now_ms,
    )
    .await?
    else {
        return Ok(Err("the goal moved during the objection window".into()));
    };
    tx.commit().await?;
    ferryx_hub_work::crash_point::reached("finish", ferryx_hub_work::crash_point::At::Committed);
    Ok(Ok(applied))
}

/// The key of the line telling a goal's conversation that its done claim was refused.
pub fn refusal_key(goal_id: &str, claim_at: &str) -> String {
    format!("goal-claim-refused:{goal_id}:{claim_at}")
}

/// Whether `lane` is paused. One that cannot be read counts as paused, so nothing goes out on a
/// guess; the next pass reads it again.
pub(super) async fn lane_paused(pool: &SqlitePool, lane: &str) -> bool {
    crate::lanes::pause::is_paused(pool, lane)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%lane, %error, "the lane's pause could not be read");
            true
        })
}

/// A claim on `lane` was refused (`reasons`): an objection inside the window or a failed live
/// re-check. The goal whose window is open goes back to the worker as one corrective run naming
/// the reasons (held for the owner when something else holds it or its mode or grant does not
/// allow one), and the refusal is then posted once to the conversation the goal came from.
/// Returns what the goal did, `None` when there is no claimed goal to send back.
pub async fn reject_claim(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    lane: &str,
    reasons: &[String],
) -> Result<Option<Verification>, SupervisorError> {
    let live: Option<String> = sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_goals
          WHERE lane_key = ? AND run_state NOT IN ('completed','cancelled')",
    )
    .bind(lane)
    .fetch_optional(pool)
    .await?;
    let Some(goal_id) = live else {
        return Ok(None);
    };
    let Some(goal) = goal_of(pool, &goal_id).await? else {
        return Ok(None);
    };
    let mut conn = pool.acquire().await?;
    let work = load_work(&mut conn, &goal_id).await?;
    drop(conn);
    if work.phase != Phase::Checking || !work.has_block(BlockKind::ObjectionWindow) {
        // The owner moved the goal meanwhile: their instruction is what goes out.
        return Ok(None);
    }
    let claim_at: Option<String> = sqlx::query_scalar("SELECT claim_at FROM lanes WHERE key = ?")
        .bind(lane)
        .fetch_optional(pool)
        .await?
        .flatten();
    let detail = if reasons.is_empty() {
        "the lead objected".to_owned()
    } else {
        reasons.join("; ")
    };
    // A missing or unreadable record names no requirement; the refusal still goes out.
    let unmet: Vec<String> = claim_record(pool, lane)
        .await?
        .filter(|record| record.goal_id == goal_id)
        .map(|record| record.verdicts.into_iter().map(|(id, _)| id).collect())
        .unwrap_or_default();
    let paused = lane_paused(pool, lane).await;
    let blocked = work
        .blocks
        .iter()
        .any(|block| block.kind != BlockKind::ObjectionWindow);
    let outcome = if paused || blocked {
        // Nothing may be queued now, and a refused claim must not finish once released.
        let held = format!("{SETTLE_REFUSED}: the done claim was refused: {detail}");
        let kind = BlockKind::OwnerDecision;
        hold_goal(pool, rt, &goal, work.request_revision, kind, held).await?
    } else {
        let instruction = format!(
            "Your done claim was refused when Ferryx re-checked the work: {detail}. Fix each reason (commit any unsent work), run every done check again, and report."
        );
        correct_goal(
            pool,
            rt,
            None,
            &goal,
            work.request_revision,
            &instruction,
            &[],
            unmet,
            SETTLE_REFUSED,
        )
        .await?
    };
    let claim = claim_at.as_deref().unwrap_or("claim");
    post_refusal(pool, &goal_id, claim, &detail, &outcome).await?;
    Ok(Some(outcome))
}

/// Tells the goal's conversation once, per `claim`, that a done claim was refused and where the
/// goal went.
pub(super) async fn post_refusal(
    pool: &SqlitePool,
    goal_id: &str,
    claim: &str,
    detail: &str,
    outcome: &Verification,
) -> Result<(), SupervisorError> {
    let next = match outcome {
        Verification::Corrective { .. } => "Sent back to the worker.",
        Verification::Held { .. } => "It now waits for the owner.",
        _ => return Ok(()),
    };
    // A part's refusals are progress; its parent reports once.
    if super::plan_parts::parent_of(pool, goal_id).await?.is_none() {
        let line = format!("{SETTLE_REFUSED}: the done claim was refused: {detail}. {next}");
        let key = refusal_key(goal_id, claim);
        if let Err(error) = super::goal_report::report_line(pool, goal_id, &key, &line).await {
            tracing::warn!(%error, goal = %goal_id, "the claim refusal was not posted to the goal's thread");
        }
    }
    Ok(())
}
