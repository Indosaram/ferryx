//! The supervisor goal loop: on every settled turn of a lane with a goal contract, collect
//! Ferryx's evidence, grade the lane against its contract, and either hand it to the owner,
//! propose (or send) the next bounded instruction, or verify completion blind.
//!
//! Lanes without a contract, or with mode `off`, are never touched. A proposal is persisted
//! before it is dispatched, and an uncertain delivery is never resent.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Weak};

use async_trait::async_trait;
use serde::Serialize;
use sqlx::SqlitePool;

use super::contract::{self, Contract, Proposal};
use super::converge::{self, ConvergenceOutcome};
use super::evidence::{self, EvidenceBundle};
use super::types::{
    Decision, GoalError, GoalMode, ProposalState, RequirementStatus, StopReason, TurnOrigin,
};
use super::{assess, turns};
use crate::agent_control::{AgentControl, SUPERVISOR_NOT_HOLDER};
use crate::judge::Judge;
use crate::lanes::state::{self, LaneStatus, GOAL_CONVERGED_REASON};

/// Refusal code of a send a person's typing blocked. Nothing was typed; the proposal is stale.
pub const CONTROL_CONFLICT: &str = "CONTROL_CONFLICT";

/// Refusal code of a send the caller could not confirm (no in-process observer, e.g. the
/// standalone `ferryx-cli mcp`). Nothing was typed; the proposal goes back to awaiting approval.
pub const OBSERVER_UNAVAILABLE: &str = "OBSERVER_UNAVAILABLE";

/// Consecutive refused `complete` decisions that stop the lane.
pub const DIVERGENCE_STOP_AFTER: u32 = 2;

const OWNERSHIP_PREAMBLE: &str = "<ferryx-review-ownership>Ferryx's supervisor checks this turn against the lane goal. Do not declare goal requirements met; report what you changed and how to verify it.</ferryx-review-ownership>";

/// Takes a quota fault of the supervisor's own model off the goal loop: the recovery scheduler
/// schedules the retry, so the lane is neither stopped nor blocked.
#[async_trait]
pub trait QuotaRecovery: Send + Sync {
    /// Reports a quota fault met while grading `lane_key` (whose pane is `session_id`).
    /// `true` means recovery took the fault over; `false` leaves the loop to stop the lane.
    async fn quota_fault(&self, lane_key: &str, session_id: &str, detail: &str) -> bool;
}

/// True when `fault` is a quota fault that `quota` took over.
async fn quota_taken(
    quota: Option<&dyn QuotaRecovery>,
    lane_key: &str,
    session_id: &str,
    fault: &crate::meta::mhc_fault::SupervisorFault,
) -> bool {
    match (quota, fault) {
        (Some(quota), crate::meta::mhc_fault::SupervisorFault::Quota { detail }) => {
            quota.quota_fault(lane_key, session_id, detail).await
        }
        _ => false,
    }
}

/// Blocks the lane as degraded: recovery's bounded retries ran out, so the loop's own stop
/// path holds it for the owner instead of leaving it Working unwatched.
pub async fn stop_degraded(
    pool: &SqlitePool,
    lane_key: &str,
    detail: &str,
) -> Result<LoopOutcome, GoalError> {
    stop(pool, lane_key, StopReason::SupervisorDegraded, Some(detail)).await
}

/// What one loop pass changed, for the `supervisor_changed` payload `{laneKey, stopReason}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopOutcome {
    pub lane_key: String,
    pub stop_reason: Option<StopReason>,
    pub awaiting_approval: bool,
    /// One instruction was sent and the pane started a turn.
    pub sent: bool,
}

impl LoopOutcome {
    fn new(lane_key: &str) -> Self {
        Self {
            lane_key: lane_key.to_owned(),
            stop_reason: None,
            awaiting_approval: false,
            sent: false,
        }
    }
}

const LANE_LOCK_PRUNE_THRESHOLD: usize = 128;

static LANE_LOCKS: LazyLock<std::sync::Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

fn lane_lock(lane_key: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = LANE_LOCKS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if let Some(existing) = locks.get(lane_key).and_then(Weak::upgrade) {
        return existing;
    }
    if locks.len() > LANE_LOCK_PRUNE_THRESHOLD {
        locks.retain(|_, weak| weak.strong_count() > 0);
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(lane_key.to_owned(), Arc::downgrade(&lock));
    lock
}

fn hub_error(error: impl std::fmt::Display) -> GoalError {
    GoalError::Hub(crate::error::HubError::message(error.to_string()))
}

/// The lane's pane and status, or `None` for a lane that no longer exists. The one lifecycle
/// read ([`crate::lanes::view`]): the status is the lane's own, never a goal's run state.
async fn lane_row(
    pool: &SqlitePool,
    lane_key: &str,
) -> Result<Option<(Option<String>, LaneStatus)>, GoalError> {
    let Some(view) = crate::lanes::view(pool, lane_key).await.map_err(hub_error)? else {
        return Ok(None);
    };
    Ok(Some((view.omo_thread_id, view.status)))
}

fn ended(status: LaneStatus) -> bool {
    matches!(
        status,
        LaneStatus::VerifiedDone | LaneStatus::Closed | LaneStatus::Failed
    )
}

/// Records the stop and blocks the lane. Every stop goes through here.
async fn stop(
    pool: &SqlitePool,
    lane_key: &str,
    reason: StopReason,
    detail: Option<&str>,
) -> Result<LoopOutcome, GoalError> {
    contract::record_stop(pool, lane_key, reason, detail).await?;
    match state::status_of(pool, lane_key).await.map_err(hub_error)? {
        Some(LaneStatus::Blocked) => {}
        Some(status) if status.can_transition_to(LaneStatus::Blocked, Some(reason.as_str())) => {
            state::transition(pool, lane_key, LaneStatus::Blocked, Some(reason.as_str()))
                .await
                .map_err(hub_error)?;
        }
        // A lane mid-settlement keeps its status; the recorded stop still holds the loop.
        status => {
            tracing::info!(lane = %lane_key, ?status, "a stopped goal lane was not moved to blocked")
        }
    }
    tracing::info!(lane = %lane_key, reason = %reason, "supervisor goal loop stopped the lane");
    Ok(LoopOutcome {
        stop_reason: Some(reason),
        ..LoopOutcome::new(lane_key)
    })
}

/// True when a person spoke to the pane after the proposal was made.
async fn human_after(
    pool: &SqlitePool,
    lane_key: &str,
    proposal: &Proposal,
) -> Result<bool, GoalError> {
    match proposal.at.as_deref() {
        Some(at) => Ok(turns::latest_human_after(pool, lane_key, at)
            .await?
            .is_some()),
        None => Ok(false),
    }
}

/// The text the pane receives: the ownership preamble, then the instruction.
pub fn wrap_instruction(instruction: &str) -> String {
    format!("{OWNERSHIP_PREAMBLE}\n\n{instruction}")
}

/// Sends the lane's persisted proposal once and records what happened. Shared by full mode
/// and by an owner approving a supervised proposal.
///
/// The proposal is already committed `pending`, which an adoption refuses under its write
/// lock ([`crate::supervisor::admit_request_with`]). So the ownership re-check right before
/// the send either sees an adoption that committed earlier (during the judge call, say) or
/// none can commit until the turn is settled: a lane the supervisor owns, or one that ended,
/// is never sent to; its proposal is superseded instead.
async fn dispatch<C: AgentControl + ?Sized>(
    pool: &SqlitePool,
    control: &C,
    lane_key: &str,
    session_id: &str,
) -> Result<LoopOutcome, GoalError> {
    let contract = contract::contract_of(pool, lane_key)
        .await?
        .ok_or_else(|| GoalError::NoContract(lane_key.to_owned()))?;
    let Some(proposal) = contract.proposal else {
        return Err(GoalError::InvalidContract(format!(
            "lane {lane_key} has no proposal to send"
        )));
    };
    if human_after(pool, lane_key, &proposal).await? {
        contract::set_proposal_state(pool, lane_key, ProposalState::Superseded, None).await?;
        return Ok(LoopOutcome::new(lane_key));
    }
    let request_id = proposal.request_id.clone().unwrap_or_else(|| {
        format!(
            "{}{lane_key}-{}",
            turns::SUPERVISOR_REQUEST_PREFIX,
            contract.turns_used
        )
    });
    let live = matches!(lane_row(pool, lane_key).await?, Some((_, status)) if !ended(status));
    // A cutover stopped the legacy intake: a committed legacy proposal is superseded, never
    // sent, exactly as for an adopted lane.
    if !live
        || crate::supervisor::supervisor_owns_lane(pool, lane_key).await?
        || !crate::supervisor::cutover::legacy_intake_runs(pool).await?
    {
        contract::set_proposal_state(
            pool,
            lane_key,
            ProposalState::Superseded,
            Some(&[ProposalState::Pending]),
        )
        .await?;
        tracing::info!(lane = %lane_key, "the lane ended or was adopted before the supervisor proposal was sent; nothing was sent");
        return Ok(LoopOutcome::new(lane_key));
    }
    let host = state::lane_host(pool, lane_key).await.map_err(hub_error)?;
    let outcome = control
        .send_confirmed(
            host.as_deref(),
            session_id,
            &wrap_instruction(&proposal.text),
            &request_id,
        )
        .await;
    match outcome {
        super::SendOutcome::Started => {
            contract::set_proposal_state(pool, lane_key, ProposalState::Sent, None).await?;
            turns::record_turn(
                pool,
                lane_key,
                TurnOrigin::SupervisorProposal,
                Some(&proposal.text),
                None,
            )
            .await?;
            Ok(LoopOutcome {
                sent: true,
                ..LoopOutcome::new(lane_key)
            })
        }
        super::SendOutcome::Refused { code } if code == CONTROL_CONFLICT => {
            contract::set_proposal_state(pool, lane_key, ProposalState::Superseded, None).await?;
            Ok(LoopOutcome::new(lane_key))
        }
        // This machine does not hold the supervisor lease at this instant (e.g. right after a
        // sleep/wake). Nothing was typed and the lane is not at fault, so it is not stopped.
        // A supervised proposal goes back to awaiting approval, so the owner can approve it
        // again once the role settles; a full-mode proposal is superseded, so the next settled
        // turn proposes afresh. A `pending` proposal is never left behind: outside a pass it
        // reads as an interrupted delivery.
        super::SendOutcome::Refused { code } if code == SUPERVISOR_NOT_HOLDER => {
            if contract.mode == GoalMode::Supervised {
                contract::set_proposal_state(
                    pool,
                    lane_key,
                    ProposalState::AwaitingApproval,
                    Some(&[ProposalState::Pending]),
                )
                .await?;
                Ok(LoopOutcome {
                    awaiting_approval: true,
                    ..LoopOutcome::new(lane_key)
                })
            } else {
                contract::set_proposal_state(pool, lane_key, ProposalState::Superseded, None)
                    .await?;
                Ok(LoopOutcome::new(lane_key))
            }
        }
        super::SendOutcome::Refused { code } if code == OBSERVER_UNAVAILABLE => {
            contract::set_proposal_state(
                pool,
                lane_key,
                ProposalState::AwaitingApproval,
                Some(&[ProposalState::Pending]),
            )
            .await?;
            Err(GoalError::InvalidContract(
                "approving a proposal requires the daemon observer".into(),
            ))
        }
        super::SendOutcome::Uncertain { code } | super::SendOutcome::Refused { code } => {
            contract::set_proposal_state(pool, lane_key, ProposalState::Uncertain, None).await?;
            stop(pool, lane_key, StopReason::DeliveryUncertain, Some(&code)).await
        }
    }
}

/// Counts the turn, persists the proposal, then waits for approval (supervised) or sends it
/// (full).
async fn propose<C: AgentControl + ?Sized>(
    pool: &SqlitePool,
    control: &C,
    contract: &Contract,
    session_id: &str,
    instruction: &str,
    gap_ids: &[String],
) -> Result<LoopOutcome, GoalError> {
    let lane_key = contract.lane_key.as_str();
    let turn = match contract::bump_turns(pool, lane_key).await {
        Ok(turn) => turn,
        Err(GoalError::TurnLimit { limit }) => {
            let detail = format!("{limit} of {limit} supervisor turns used");
            return stop(pool, lane_key, StopReason::TurnLimit, Some(&detail)).await;
        }
        Err(error) => return Err(error),
    };
    let request_id = format!("{}{lane_key}-{turn}", turns::SUPERVISOR_REQUEST_PREFIX);
    // A supervised proposal is written straight as awaiting approval: only `pending` means a
    // send may be in flight, so a crash here is never mistaken for an interrupted delivery.
    let initial = match contract.mode {
        GoalMode::Supervised => ProposalState::AwaitingApproval,
        GoalMode::Full | GoalMode::Off => ProposalState::Pending,
    };
    contract::set_proposal(
        pool,
        lane_key,
        instruction,
        gap_ids,
        initial,
        Some(&request_id),
    )
    .await?;
    match contract.mode {
        GoalMode::Supervised => Ok(LoopOutcome {
            awaiting_approval: true,
            ..LoopOutcome::new(lane_key)
        }),
        GoalMode::Full => dispatch(pool, control, lane_key, session_id).await,
        GoalMode::Off => Ok(LoopOutcome::new(lane_key)),
    }
}

/// Marks every requirement met with its verdict's evidence and finishes the lane, but only
/// after the shared settlement gate re-checks the world live: the blind convergence verdict is
/// advisory, and a lane with unsent work, a failing done check or an undelivered message is
/// objected to instead of being marked verified done.
async fn finish(
    pool: &SqlitePool,
    contract: &Contract,
    verdicts: &[converge::RequirementVerdict],
) -> Result<LoopOutcome, GoalError> {
    let lane_key = contract.lane_key.as_str();
    let cwd: Option<String> = sqlx::query_scalar("SELECT cwd FROM lanes WHERE key = ?")
        .bind(lane_key)
        .fetch_optional(pool)
        .await?;
    let verifiers: Vec<String> = contract
        .requirements
        .iter()
        .filter(|requirement| requirement.status != RequirementStatus::Waived)
        .map(|requirement| requirement.verifier.clone())
        .collect();
    let reasons = crate::lanes::settle::verify_before_close(
        pool,
        crate::lanes::settle::SettleTarget {
            key: lane_key,
            cwd: cwd.as_deref().unwrap_or(""),
        },
        &verifiers,
    )
    .await
    .map_err(hub_error)?;
    if !reasons.is_empty() {
        let detail = reasons.join("; ");
        return stop(
            pool,
            lane_key,
            StopReason::CompletionEvidenceMissing,
            Some(&detail),
        )
        .await;
    }
    for verdict in verdicts {
        contract::update_requirement(
            pool,
            lane_key,
            &verdict.req_id,
            RequirementStatus::Met,
            &verdict.evidence_refs,
            contract.revision,
        )
        .await?;
    }
    contract::clear_stop(pool, lane_key).await?;
    contract::clear_proposal(pool, lane_key).await?;
    contract::reset_divergence(pool, lane_key).await?;
    // Every fallible contract write succeeded: only now is the close decided and recorded, so a
    // crash resumes it and a failed write never leaves an intent behind.
    crate::lanes::settle::record_close_intent(
        pool,
        lane_key,
        "goal converged",
        chrono::Utc::now(),
    )
    .await
    .map_err(hub_error)?;
    state::transition(
        pool,
        lane_key,
        LaneStatus::VerifiedDone,
        Some(GOAL_CONVERGED_REASON),
    )
    .await
    .map_err(hub_error)?;
    Ok(LoopOutcome::new(lane_key))
}

/// The corrective instruction after the blind convergence check refused `complete`.
pub fn verification_instruction(unmet_ids: &[String]) -> String {
    format!(
        "The lane goal is not verified yet. Requirements still unproven: {}. For each one, run the check its verifier names, fix what fails, and report the exact commands you ran and their results.",
        unmet_ids.join(", ")
    )
}

async fn decide<C: AgentControl + ?Sized>(
    pool: &SqlitePool,
    judge: &Judge,
    control: &C,
    contract: &Contract,
    session_id: &str,
    bundle: &EvidenceBundle,
    quota: Option<&dyn QuotaRecovery>,
) -> Result<LoopOutcome, GoalError> {
    let lane_key = contract.lane_key.as_str();
    let recent_turns = turns::turns_of(pool, lane_key).await?;
    let assessment = match assess::assess(judge, contract, bundle, &recent_turns).await {
        Ok(assessment) => assessment,
        Err(GoalError::JudgeUnavailable) => {
            return stop(pool, lane_key, StopReason::JudgeUnavailable, None).await;
        }
        Err(GoalError::SupervisorFault(fault)) => {
            if quota_taken(quota, lane_key, session_id, &fault).await {
                return Ok(LoopOutcome::new(lane_key));
            }
            let detail = fault.to_string();
            return stop(pool, lane_key, StopReason::SupervisorDegraded, Some(&detail)).await;
        }
        Err(error) => return Err(error),
    };
    match assessment.decision {
        Decision::Stop { reason } => {
            contract::reset_divergence(pool, lane_key).await?;
            let detail = assessment
                .gaps
                .iter()
                .map(|gap| gap.summary.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            stop(
                pool,
                lane_key,
                reason,
                Some(detail.as_str()).filter(|text| !text.is_empty()),
            )
            .await
        }
        Decision::Continue {
            instruction,
            gap_ids,
            ..
        } => {
            contract::reset_divergence(pool, lane_key).await?;
            propose(pool, control, contract, session_id, &instruction, &gap_ids).await
        }
        Decision::Complete => match converge::converge(judge, contract, bundle).await {
            Err(GoalError::JudgeUnavailable) => {
                stop(pool, lane_key, StopReason::JudgeUnavailable, None).await
            }
            Err(GoalError::SupervisorFault(fault)) => {
                if quota_taken(quota, lane_key, session_id, &fault).await {
                    return Ok(LoopOutcome::new(lane_key));
                }
                let detail = fault.to_string();
                stop(pool, lane_key, StopReason::SupervisorDegraded, Some(&detail)).await
            }
            Err(error) => Err(error),
            Ok(ConvergenceOutcome::Converged { verdicts }) => {
                finish(pool, contract, &verdicts).await
            }
            Ok(ConvergenceOutcome::Diverged { unmet_ids, .. }) => {
                if contract::note_divergence(pool, lane_key).await? >= DIVERGENCE_STOP_AFTER {
                    let detail = format!("unproven: {}", unmet_ids.join(", "));
                    return stop(
                        pool,
                        lane_key,
                        StopReason::CompletionEvidenceMissing,
                        Some(&detail),
                    )
                    .await;
                }
                propose(
                    pool,
                    control,
                    contract,
                    session_id,
                    &verification_instruction(&unmet_ids),
                    &unmet_ids,
                )
                .await
            }
        },
    }
}

/// One lane turn settled (the pane went Idle with no prompt). `worked` says whether a Working
/// reading was observed since the previous settle; a bare Idle while a sent proposal is still
/// in flight is ignored.
///
/// Returns `None` when nothing changed (no contract, mode off, a stopped or paused lane, an
/// awaiting proposal, a lane the supervisor owns), else what changed, for `supervisor_changed`.
/// An adopted legacy lane keeps its legacy contract as history; its work continues only in
/// the adopting supervisor goal, so this loop never sends to its pane.
pub async fn on_turn_settled<C: AgentControl + ?Sized>(
    pool: &SqlitePool,
    judge: &Judge,
    control: &C,
    lane_key: &str,
    worked: bool,
) -> Result<Option<LoopOutcome>, GoalError> {
    on_turn_settled_with(pool, judge, control, lane_key, worked, None).await
}

/// [`on_turn_settled`] with a recovery for the supervisor model's quota fault: when `quota`
/// takes the fault over, the pass ends without a stop and the recovery scheduler re-runs it.
pub async fn on_turn_settled_with<C: AgentControl + ?Sized>(
    pool: &SqlitePool,
    judge: &Judge,
    control: &C,
    lane_key: &str,
    worked: bool,
    quota: Option<&dyn QuotaRecovery>,
) -> Result<Option<LoopOutcome>, GoalError> {
    // The legacy goal loop settles and judges only on the lease holder.
    if !crate::holder::is_holder_now() {
        return Ok(None);
    }
    let Some(contract) = contract::contract_of(pool, lane_key).await? else {
        return Ok(None);
    };
    if contract.mode == GoalMode::Off {
        return Ok(None);
    }
    // After a cutover the legacy goal loop takes no new turn (and asks no judge).
    if !crate::supervisor::cutover::legacy_intake_runs(pool).await? {
        return Ok(None);
    }
    let lock = lane_lock(lane_key);
    let _guard = lock.lock().await;
    // Re-read under the lock: a concurrent pass may have changed it.
    let Some(mut contract) = contract::contract_of(pool, lane_key).await? else {
        return Ok(None);
    };
    if contract.mode == GoalMode::Off || contract.stop_reason.is_some() {
        return Ok(None);
    }
    let Some((Some(session_id), status)) = lane_row(pool, lane_key).await? else {
        return Ok(None);
    };
    if ended(status) || crate::lanes::pause::is_paused(pool, lane_key).await? {
        return Ok(None);
    }
    if crate::supervisor::supervisor_owns_lane(pool, lane_key).await? {
        return Ok(None);
    }
    let mut superseded = false;
    if let Some(proposal) = contract.proposal.clone() {
        match proposal.state {
            ProposalState::Sent if !worked => return Ok(None),
            ProposalState::Sent => contract::clear_proposal(pool, lane_key).await?,
            ProposalState::Uncertain => return Ok(None),
            ProposalState::Pending | ProposalState::AwaitingApproval => {
                if human_after(pool, lane_key, &proposal).await? {
                    contract::set_proposal_state(pool, lane_key, ProposalState::Superseded, None)
                        .await?;
                    superseded = true;
                } else if proposal.state == ProposalState::AwaitingApproval {
                    return Ok(None);
                } else {
                    // A pending proposal outside a pass means a pass died mid-dispatch: the
                    // bytes may have reached the pane. Never resend; hand the lane over.
                    contract::set_proposal_state(pool, lane_key, ProposalState::Uncertain, None)
                        .await?;
                    let detail = "interrupted before delivery was confirmed";
                    return stop(pool, lane_key, StopReason::DeliveryUncertain, Some(detail))
                        .await
                        .map(Some);
                }
            }
            ProposalState::Superseded | ProposalState::Discarded => {}
        }
        contract = contract::contract_of(pool, lane_key)
            .await?
            .ok_or_else(|| GoalError::NoContract(lane_key.to_owned()))?;
    }
    let bundle = evidence::collect(pool, control, lane_key).await?;
    // The assessment and convergence calls of this pass are attributed to the settled turn.
    let cause = crate::usage::current_cause().unwrap_or_else(|| {
        crate::usage::CallCause::new("lane_turn_settled").events([format!("lane:{lane_key}")])
    });
    let outcome = crate::usage::with_cause(
        cause,
        decide(pool, judge, control, &contract, &session_id, &bundle, quota),
    )
    .await;
    if superseded {
        tracing::info!(lane = %lane_key, "a person spoke after the supervisor proposal; it was superseded");
    }
    outcome.map(Some)
}

/// The owner approved the lane's awaiting proposal: send it through the same path full mode
/// uses. The proposal is atomically claimed (`awaiting_approval` -> `pending`) before the
/// send, so a racing or repeated approval, even after a crash mid-send, is refused and the
/// proposal is never sent twice.
pub async fn approve_proposal<C: AgentControl + ?Sized>(
    pool: &SqlitePool,
    control: &C,
    lane_key: &str,
) -> Result<LoopOutcome, GoalError> {
    let lock = lane_lock(lane_key);
    let _guard = lock.lock().await;
    let contract = contract::contract_of(pool, lane_key)
        .await?
        .ok_or_else(|| GoalError::NoContract(lane_key.to_owned()))?;
    if contract.proposal.as_ref().map(|proposal| proposal.state)
        != Some(ProposalState::AwaitingApproval)
    {
        return Err(GoalError::InvalidContract(format!(
            "lane {lane_key} has no proposal awaiting approval"
        )));
    }
    let Some((Some(session_id), _)) = lane_row(pool, lane_key).await? else {
        return Err(GoalError::InvalidContract(format!(
            "lane {lane_key} has no pane"
        )));
    };
    if let Some(proposal) = contract.proposal.as_ref() {
        if human_after(pool, lane_key, proposal).await? {
            contract::set_proposal_state(
                pool,
                lane_key,
                ProposalState::Superseded,
                Some(&[ProposalState::AwaitingApproval]),
            )
            .await?;
            return Ok(LoopOutcome::new(lane_key));
        }
    }
    contract::claim_approval(pool, lane_key).await?;
    dispatch(pool, control, lane_key, &session_id).await
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::{json, Value};

    use super::*;
    use crate::agent_control::AgentOp;
    use crate::error::{HubError, Result};
    use crate::goals::contract::{set_contract, RequirementSpec};
    use crate::goals::turns::record_turn_at;
    use crate::goals::SendOutcome;
    use crate::lanes::kibitzer::ModelTurn;
    use crate::lanes::state::{insert_lane, set_pane, status_of, transition};
    use crate::meta::mhc_fault::{SupervisorFault, TurnContext, TurnFault};

    const LANE: &str = "goal-a";

    struct ScriptedModel {
        answers: Mutex<VecDeque<String>>,
        prompts: Mutex<Vec<String>>,
    }

    impl ScriptedModel {
        fn new(answers: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers.iter().map(|answer| (*answer).to_owned()).collect()),
                prompts: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> usize {
            self.prompts.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl ModelTurn for ScriptedModel {
        async fn complete(&self, prompt: &str) -> Result<String> {
            self.prompts.lock().unwrap().push(prompt.to_owned());
            self.answers
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| HubError::message("no scripted answer"))
        }
    }

    /// Answers reads with an idle pane and counts confirmed sends, returning scripted outcomes.
    #[derive(Default)]
    struct FakeControl {
        outcomes: Mutex<VecDeque<SendOutcome>>,
        sends: Mutex<Vec<(String, String, String)>>,
    }

    impl FakeControl {
        fn scripted(outcomes: Vec<SendOutcome>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
                ..Self::default()
            }
        }

        fn sends(&self) -> Vec<(String, String, String)> {
            self.sends.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AgentControl for FakeControl {
        async fn execute(&self, _host_id: Option<&str>, op: AgentOp) -> Result<Value> {
            match op {
                AgentOp::Read { .. } => Ok(json!({
                    "session": {
                        "state": "idle",
                        "stateSource": "provider",
                        "tier": "provider",
                        "screen": {"revision": "r1", "text": "$ cargo test\nok"}
                    }
                })),
                other => Err(HubError::message(format!("unexpected op {other:?}"))),
            }
        }

        async fn send_confirmed(
            &self,
            _host_id: Option<&str>,
            session_id: &str,
            text: &str,
            request_id: &str,
        ) -> SendOutcome {
            self.sends.lock().unwrap().push((
                session_id.to_owned(),
                text.to_owned(),
                request_id.to_owned(),
            ));
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(SendOutcome::Started)
        }
    }

    const CONTINUE: &str = r#"{"gaps":[{"id":"g1","kind":"work","requirement_ids":["r1"],"summary":"tests not run"}],"decision":{"decision":"continue","instruction":"run the tests","gap_ids":["g1"],"expected_change":"tests pass","verification":"sig:0"}}"#;
    const COMPLETE: &str = r#"{"gaps":[],"decision":{"decision":"complete"}}"#;
    const CONVERGED: &str =
        r#"{"requirements":[{"req_id":"r1","met":true,"evidence_refs":["git:clean"]}]}"#;
    const DIVERGED: &str = r#"{"requirements":[{"req_id":"r1","met":false,"evidence_refs":[]}]}"#;

    async fn lane_pool(mode: Option<GoalMode>) -> SqlitePool {
        lane_pool_with(mode, "file marker").await
    }

    /// A lane whose contract names `verifier`; `file marker` passes because the lane writes one.
    /// A check that fails: a hashed file that does not exist (a bare file existence is no check).
    const ABSENT_MARKER: &str =
        "file absent-marker sha256=0000000000000000000000000000000000000000000000000000000000000000";

    async fn lane_pool_with(mode: Option<GoalMode>, verifier: &str) -> SqlitePool {
        let pool = crate::storage::memory().await.unwrap();
        let cwd = std::env::temp_dir().join(format!("ferryx-goal-loop-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("marker"), "ok").unwrap();
        insert_lane(
            &pool,
            LANE,
            "Goal lane",
            "lead",
            &cwd.to_string_lossy(),
            "file marker",
        )
        .await
        .unwrap();
        set_pane(&pool, LANE, "pane-1").await.unwrap();
        transition(&pool, LANE, LaneStatus::Working, Some("launched"))
            .await
            .unwrap();
        if let Some(mode) = mode {
            let spec = RequirementSpec {
                id: "r1".into(),
                text: "the tests pass".into(),
                verifier: verifier.to_owned(),
            };
            set_contract(&pool, LANE, &[spec], mode, 20).await.unwrap();
        }
        pool
    }

    fn judge(pool: &SqlitePool, model: &Arc<ScriptedModel>) -> Judge {
        Judge::bare()
            .with_pool(pool.clone())
            .with_fallback(model.clone())
    }

    async fn goal(pool: &SqlitePool) -> Contract {
        contract::contract_of(pool, LANE).await.unwrap().unwrap()
    }

    async fn origins(pool: &SqlitePool) -> Vec<TurnOrigin> {
        turns::turns_of(pool, LANE)
            .await
            .unwrap()
            .into_iter()
            .map(|turn| turn.origin)
            .collect()
    }

    #[tokio::test]
    async fn a_supervised_continue_awaits_approval_and_sends_nothing() {
        let pool = lane_pool(Some(GoalMode::Supervised)).await;
        let model = ScriptedModel::new(&[CONTINUE]);
        let control = FakeControl::default();
        let outcome = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert!(outcome.awaiting_approval);
        assert_eq!(outcome.stop_reason, None);
        assert!(control.sends().is_empty());
        let proposal = goal(&pool).await.proposal.unwrap();
        assert_eq!(proposal.state, ProposalState::AwaitingApproval);
        assert_eq!(proposal.text, "run the tests");
        assert_eq!(proposal.request_id.as_deref(), Some("hub-goal-goal-a-1"));
        // Another settle while the proposal waits neither asks the judge nor sends.
        assert!(
            on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(model.calls(), 1);
        assert!(control.sends().is_empty());
    }

    #[tokio::test]
    async fn a_full_continue_sends_once_and_records_a_supervisor_turn() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let model = ScriptedModel::new(&[CONTINUE]);
        let control = FakeControl::default();
        let outcome = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert!(outcome.sent);
        let sends = control.sends();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].0, "pane-1");
        assert!(sends[0].1.starts_with("<ferryx-review-ownership>"));
        assert!(sends[0].1.ends_with("\n\nrun the tests"));
        assert_eq!(sends[0].2, "hub-goal-goal-a-1");
        let contract = goal(&pool).await;
        assert_eq!(contract.proposal.unwrap().state, ProposalState::Sent);
        assert_eq!(contract.turns_used, 1);
        assert_eq!(origins(&pool).await, [TurnOrigin::SupervisorProposal]);
        // An Idle with no Working since the send is the same turn: ignored.
        assert!(
            on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, false)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(model.calls(), 1);
    }

    #[tokio::test]
    async fn an_uncertain_delivery_stops_the_lane_and_is_never_resent() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let model = ScriptedModel::new(&[CONTINUE, CONTINUE]);
        let control = FakeControl::scripted(vec![SendOutcome::Uncertain {
            code: "TURN_NOT_OBSERVED".into(),
        }]);
        let outcome = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, Some(StopReason::DeliveryUncertain));
        let contract = goal(&pool).await;
        assert_eq!(contract.stop_reason, Some(StopReason::DeliveryUncertain));
        assert_eq!(contract.stop_detail.as_deref(), Some("TURN_NOT_OBSERVED"));
        assert_eq!(contract.proposal.unwrap().state, ProposalState::Uncertain);
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Blocked)
        );
        assert!(
            on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(control.sends().len(), 1, "exactly one write");
        assert_eq!(model.calls(), 1);
        assert!(origins(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn a_human_turn_after_the_proposal_supersedes_it() {
        let pool = lane_pool(Some(GoalMode::Supervised)).await;
        let model = ScriptedModel::new(&[CONTINUE]);
        let control = FakeControl::default();
        on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap();
        record_turn_at(
            &pool,
            LANE,
            TurnOrigin::HumanCorrection,
            Some("no, use the long flag"),
            None,
            "2099-01-01T00:00:00+00:00",
        )
        .await
        .unwrap();
        let outcome = approve_proposal(&pool, &control, LANE).await.unwrap();
        assert!(!outcome.sent);
        assert_eq!(
            goal(&pool).await.proposal.unwrap().state,
            ProposalState::Superseded
        );
        assert!(control.sends().is_empty());
        assert!(approve_proposal(&pool, &control, LANE).await.is_err());
        assert!(control.sends().is_empty());
    }

    /// Records a send, signals that it is in flight, then never finishes: an approval whose
    /// process dies while delivery is still unconfirmed.
    struct ParkedControl {
        entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        sends: Mutex<usize>,
    }

    #[async_trait]
    impl AgentControl for ParkedControl {
        async fn execute(&self, _host_id: Option<&str>, op: AgentOp) -> Result<Value> {
            Err(HubError::message(format!("unexpected op {op:?}")))
        }

        async fn send_confirmed(
            &self,
            _host_id: Option<&str>,
            _session_id: &str,
            _text: &str,
            _request_id: &str,
        ) -> SendOutcome {
            *self.sends.lock().unwrap() += 1;
            let entered = self.entered.lock().unwrap().take();
            if let Some(entered) = entered {
                let _ = entered.send(());
            }
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn an_interrupted_approval_cannot_be_approved_twice_and_stops_uncertain_on_settle() {
        let pool = lane_pool(Some(GoalMode::Supervised)).await;
        let model = ScriptedModel::new(&[CONTINUE]);
        let control = FakeControl::default();
        let outcome = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert!(outcome.awaiting_approval);

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let parked = Arc::new(ParkedControl {
            entered: Mutex::new(Some(entered_tx)),
            sends: Mutex::new(0),
        });
        let approving = {
            let pool = pool.clone();
            let parked = Arc::clone(&parked);
            tokio::spawn(async move { approve_proposal(&pool, parked.as_ref(), LANE).await })
        };
        entered_rx.await.unwrap();
        approving.abort();
        assert!(approving.await.unwrap_err().is_cancelled());
        assert_eq!(*parked.sends.lock().unwrap(), 1);
        assert_eq!(
            goal(&pool).await.proposal.unwrap().state,
            ProposalState::Pending
        );

        let again = approve_proposal(&pool, &control, LANE).await;
        assert!(
            matches!(again, Err(GoalError::InvalidContract(_))),
            "{again:?}"
        );
        assert!(control.sends().is_empty());

        let settled = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.stop_reason, Some(StopReason::DeliveryUncertain));
        let contract = goal(&pool).await;
        assert_eq!(contract.stop_reason, Some(StopReason::DeliveryUncertain));
        assert_eq!(contract.proposal.unwrap().state, ProposalState::Uncertain);
        assert!(control.sends().is_empty());
        assert_eq!(*parked.sends.lock().unwrap(), 1, "exactly one write");
        assert_eq!(model.calls(), 1);
    }

    #[tokio::test]
    async fn an_observer_unavailable_refusal_restores_awaiting_approval_without_stopping() {
        let pool = lane_pool(Some(GoalMode::Supervised)).await;
        contract::set_proposal(
            &pool,
            LANE,
            "run the tests",
            &["g1".to_owned()],
            ProposalState::AwaitingApproval,
            Some("hub-goal-goal-a-1"),
        )
        .await
        .unwrap();
        let control = FakeControl::scripted(vec![SendOutcome::Refused {
            code: OBSERVER_UNAVAILABLE.into(),
        }]);
        let result = approve_proposal(&pool, &control, LANE).await;
        assert!(
            matches!(result, Err(GoalError::InvalidContract(_))),
            "{result:?}"
        );
        let contract = goal(&pool).await;
        assert_eq!(
            contract.proposal.unwrap().state,
            ProposalState::AwaitingApproval
        );
        assert_eq!(contract.stop_reason, None);
        assert_eq!(control.sends().len(), 1);
    }

    #[tokio::test]
    async fn a_person_typing_refuses_the_send_and_supersedes_the_proposal() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let model = ScriptedModel::new(&[CONTINUE]);
        let control = FakeControl::scripted(vec![SendOutcome::Refused {
            code: CONTROL_CONFLICT.into(),
        }]);
        let outcome = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, None);
        assert!(!outcome.sent);
        let contract = goal(&pool).await;
        assert_eq!(contract.proposal.unwrap().state, ProposalState::Superseded);
        assert_eq!(contract.stop_reason, None);
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Working)
        );
    }

    #[tokio::test]
    async fn a_not_holder_refusal_supersedes_the_proposal_and_the_next_turn_proposes_afresh() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let model = ScriptedModel::new(&[CONTINUE, CONTINUE]);
        let control = FakeControl::scripted(vec![SendOutcome::Refused {
            code: SUPERVISOR_NOT_HOLDER.into(),
        }]);
        let outcome = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, None);
        assert!(!outcome.sent);
        let contract = goal(&pool).await;
        assert_eq!(contract.proposal.unwrap().state, ProposalState::Superseded);
        assert_eq!(contract.stop_reason, None);
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Working)
        );
        assert_eq!(control.sends().len(), 1);

        // The next settled turn is not read as an interrupted delivery: it proposes afresh.
        let next = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.stop_reason, None);
        assert!(next.sent);
        let contract = goal(&pool).await;
        assert_eq!(contract.stop_reason, None);
        assert_eq!(contract.proposal.unwrap().state, ProposalState::Sent);
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Working)
        );
        assert_eq!(control.sends().len(), 2);
        assert_eq!(model.calls(), 2);
    }

    #[tokio::test]
    async fn a_not_holder_refusal_on_approve_restores_awaiting_approval_without_stopping() {
        let pool = lane_pool(Some(GoalMode::Supervised)).await;
        contract::set_proposal(
            &pool,
            LANE,
            "run the tests",
            &["g1".to_owned()],
            ProposalState::AwaitingApproval,
            Some("hub-goal-goal-a-1"),
        )
        .await
        .unwrap();
        let model = ScriptedModel::new(&[]);
        let control = FakeControl::scripted(vec![SendOutcome::Refused {
            code: SUPERVISOR_NOT_HOLDER.into(),
        }]);
        let outcome = approve_proposal(&pool, &control, LANE).await.unwrap();
        assert_eq!(outcome.stop_reason, None);
        assert!(outcome.awaiting_approval);
        assert!(!outcome.sent);
        let contract = goal(&pool).await;
        assert_eq!(
            contract.proposal.unwrap().state,
            ProposalState::AwaitingApproval
        );
        assert_eq!(contract.stop_reason, None);
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Working)
        );

        // A settled turn leaves the awaiting proposal alone instead of stopping the lane.
        let settled = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap();
        assert_eq!(settled, None);
        let contract = goal(&pool).await;
        assert_eq!(contract.stop_reason, None);
        assert_eq!(
            contract.proposal.unwrap().state,
            ProposalState::AwaitingApproval
        );
        assert_eq!(model.calls(), 0);

        // Once the role settles the owner approves again and the proposal is sent.
        let again = approve_proposal(&pool, &control, LANE).await.unwrap();
        assert!(again.sent);
        assert_eq!(goal(&pool).await.proposal.unwrap().state, ProposalState::Sent);
        assert_eq!(control.sends().len(), 2);
    }

    #[tokio::test]
    async fn the_turn_after_the_limit_stops_the_lane() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        sqlx::query("UPDATE lane_goal SET turns_used = 20 WHERE lane_key = ?")
            .bind(LANE)
            .execute(&pool)
            .await
            .unwrap();
        let model = ScriptedModel::new(&[CONTINUE]);
        let control = FakeControl::default();
        let outcome = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, Some(StopReason::TurnLimit));
        let contract = goal(&pool).await;
        assert_eq!(contract.stop_reason, Some(StopReason::TurnLimit));
        assert_eq!(contract.turns_used, 20);
        assert_eq!(contract.proposal, None);
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Blocked)
        );
        assert!(control.sends().is_empty());
    }

    #[tokio::test]
    async fn a_converged_completion_verifies_the_lane() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let model = ScriptedModel::new(&[COMPLETE, CONVERGED]);
        let control = FakeControl::default();
        let outcome = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, None);
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::VerifiedDone)
        );
        let contract = goal(&pool).await;
        assert_eq!(contract.requirements[0].status, RequirementStatus::Met);
        assert_eq!(contract.requirements[0].evidence, ["git:clean"]);
        assert!(contract::all_met(&contract));
        assert!(control.sends().is_empty());
        assert_eq!(model.calls(), 2);
    }

    /// The convergence verdict is advisory: the shared settlement gate re-checks the lane live,
    /// and a failing check refuses the close. The lane is stopped for missing evidence, is not
    /// `verified_done`, and is told the failing check.
    #[tokio::test]
    async fn a_loop_converged_lane_with_a_failing_check_is_not_verified_done() {
        let pool = lane_pool_with(Some(GoalMode::Full), ABSENT_MARKER).await;
        let model = ScriptedModel::new(&[COMPLETE, CONVERGED]);
        let control = FakeControl::default();
        let outcome = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome.stop_reason,
            Some(StopReason::CompletionEvidenceMissing)
        );
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Blocked)
        );
        let contract = goal(&pool).await;
        assert_eq!(contract.requirements[0].status, RequirementStatus::Pending);
        assert!(!contract::all_met(&contract));
        let told: Option<String> = sqlx::query_scalar(
            "SELECT body FROM lane_events WHERE lane_key = ? AND kind = 'settlement_objection'",
        )
        .bind(LANE)
        .fetch_optional(&pool)
        .await
        .unwrap();
        let told = told.expect("the lane is told why its convergence was refused");
        assert!(told.contains("done signal failed now"), "{told}");
        assert!(control.sends().is_empty());
    }

    /// A close intent must not outlive a failed contract write: with the intent recorded first,
    /// a stale one made the next close skip every live check.
    #[tokio::test]
    async fn a_failed_requirement_write_leaves_no_close_intent_to_bypass_the_next_checks() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let verdicts = vec![converge::RequirementVerdict {
            req_id: "r1".into(),
            met: true,
            evidence_refs: vec!["git:clean".into()],
        }];
        let mut stale = goal(&pool).await;
        stale.revision += 1;
        assert!(finish(&pool, &stale, &verdicts).await.is_err());
        assert!(crate::lanes::settle::close_intent(&pool, LANE).await.unwrap().is_none());

        let mut poisoned = goal(&pool).await;
        poisoned.requirements[0].verifier = ABSENT_MARKER.into();
        let outcome = finish(&pool, &poisoned, &verdicts).await.unwrap();

        assert_eq!(outcome.stop_reason, Some(StopReason::CompletionEvidenceMissing));
        assert_ne!(status_of(&pool, LANE).await.unwrap(), Some(LaneStatus::VerifiedDone));
    }

    #[tokio::test]
    async fn two_refused_completions_in_a_row_stop_for_missing_evidence() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let model = ScriptedModel::new(&[COMPLETE, DIVERGED, COMPLETE, DIVERGED]);
        let control = FakeControl::default();
        let first = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert!(first.sent, "the first refusal asks for verification");
        let sends = control.sends();
        assert_eq!(sends.len(), 1);
        assert!(sends[0].1.contains("Requirements still unproven: r1"));
        let second = on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            second.stop_reason,
            Some(StopReason::CompletionEvidenceMissing)
        );
        assert_eq!(
            goal(&pool).await.stop_reason,
            Some(StopReason::CompletionEvidenceMissing)
        );
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Blocked)
        );
        assert_eq!(control.sends().len(), 1);
    }

    #[tokio::test]
    async fn a_lane_without_a_contract_is_never_assessed() {
        let pool = lane_pool(None).await;
        let model = ScriptedModel::new(&[CONTINUE]);
        let control = FakeControl::default();
        assert!(
            on_turn_settled(&pool, &judge(&pool, &model), &control, LANE, true)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(model.calls(), 0);
        assert!(control.sends().is_empty());
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Working)
        );

        let off = lane_pool(Some(GoalMode::Off)).await;
        assert!(
            on_turn_settled(&off, &judge(&off, &model), &control, LANE, true)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(model.calls(), 0);
    }

    #[tokio::test]
    async fn an_unavailable_judge_stops_the_lane() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let control = FakeControl::default();
        let outcome = on_turn_settled(&pool, &Judge::bare(), &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, Some(StopReason::JudgeUnavailable));
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Blocked)
        );
        assert!(control.sends().is_empty());
    }

    /// A backend that names its failure, as the retained mhc supervisor does.
    struct FaultingModel {
        fault: SupervisorFault,
    }

    impl FaultingModel {
        fn quota() -> Self {
            Self {
                fault: SupervisorFault::quota("429 usage limit reached"),
            }
        }
    }

    #[async_trait]
    impl ModelTurn for FaultingModel {
        async fn complete(&self, _prompt: &str) -> Result<String> {
            Err(HubError::message("untyped path must not be used"))
        }

        async fn complete_typed(
            &self,
            _prompt: &str,
            _context: crate::meta::mhc_fault::TurnContext,
        ) -> std::result::Result<String, crate::meta::mhc_fault::TurnFault> {
            Err(crate::meta::mhc_fault::TurnFault::Supervisor(
                self.fault.clone(),
            ))
        }
    }

    #[tokio::test]
    async fn recovery_giving_up_blocks_the_lane_as_degraded_with_its_detail() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let outcome = stop_degraded(&pool, LANE, "recovery gave up after 5 retries")
            .await
            .unwrap();
        assert_eq!(outcome.stop_reason, Some(StopReason::SupervisorDegraded));
        let contract = goal(&pool).await;
        assert_eq!(contract.stop_reason, Some(StopReason::SupervisorDegraded));
        assert_eq!(
            contract.stop_detail.as_deref(),
            Some("recovery gave up after 5 retries")
        );
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Blocked)
        );
    }

    #[tokio::test]
    async fn a_typed_supervisor_fault_stops_the_lane_as_degraded_not_judge_unavailable() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let control = FakeControl::default();
        let judge = Judge::bare()
            .with_pool(pool.clone())
            .with_fallback(Arc::new(FaultingModel::quota()));
        let outcome = on_turn_settled(&pool, &judge, &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, Some(StopReason::SupervisorDegraded));
        let contract = goal(&pool).await;
        assert_eq!(contract.stop_reason, Some(StopReason::SupervisorDegraded));
        let detail = contract.stop_detail.unwrap_or_default();
        assert!(detail.starts_with("MHC_QUOTA:"), "{detail}");
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Blocked)
        );
        assert!(control.sends().is_empty());
    }

    /// Records quota reports and answers with a fixed verdict.
    struct QuotaSink {
        takes: bool,
        reports: Mutex<Vec<(String, String, String)>>,
    }

    impl QuotaSink {
        fn new(takes: bool) -> Self {
            Self {
                takes,
                reports: Mutex::new(Vec::new()),
            }
        }

        fn reports(&self) -> Vec<(String, String, String)> {
            self.reports.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl QuotaRecovery for QuotaSink {
        async fn quota_fault(&self, lane_key: &str, session_id: &str, detail: &str) -> bool {
            self.reports.lock().unwrap().push((
                lane_key.to_owned(),
                session_id.to_owned(),
                detail.to_owned(),
            ));
            self.takes
        }
    }

    #[tokio::test]
    async fn a_quota_fault_taken_by_recovery_does_not_stop_or_block_the_lane() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let control = FakeControl::default();
        let judge = Judge::bare()
            .with_pool(pool.clone())
            .with_fallback(Arc::new(FaultingModel::quota()));
        let sink = QuotaSink::new(true);
        let outcome = on_turn_settled_with(&pool, &judge, &control, LANE, true, Some(&sink))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, None);
        assert!(!outcome.sent && !outcome.awaiting_approval);
        assert_eq!(goal(&pool).await.stop_reason, None);
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Working)
        );
        let reports = sink.reports();
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert_eq!(reports[0].0, LANE);
        assert_eq!(reports[0].1, "pane-1");
        assert!(reports[0].2.contains("usage limit"), "{}", reports[0].2);
        assert!(control.sends().is_empty());
    }

    #[tokio::test]
    async fn a_quota_fault_recovery_declines_still_stops_the_lane_as_degraded() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let control = FakeControl::default();
        let judge = Judge::bare()
            .with_pool(pool.clone())
            .with_fallback(Arc::new(FaultingModel::quota()));
        let sink = QuotaSink::new(false);
        let outcome = on_turn_settled_with(&pool, &judge, &control, LANE, true, Some(&sink))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, Some(StopReason::SupervisorDegraded));
        assert_eq!(sink.reports().len(), 1);
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Blocked)
        );
        assert!(control.sends().is_empty());
    }

    #[tokio::test]
    async fn a_non_quota_fault_is_never_offered_to_recovery() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let control = FakeControl::default();
        let judge = Judge::bare()
            .with_pool(pool.clone())
            .with_fallback(Arc::new(FaultingModel {
                fault: SupervisorFault::provider("upstream exploded"),
            }));
        let sink = QuotaSink::new(true);
        let outcome = on_turn_settled_with(&pool, &judge, &control, LANE, true, Some(&sink))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, Some(StopReason::SupervisorDegraded));
        assert!(sink.reports().is_empty());
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Blocked)
        );
    }

    /// The retained mhc supervisor that completes the assessment (a retained context) and
    /// then faults on the convergence check (a fresh context).
    struct ConvergeFaultingModel;

    #[async_trait]
    impl ModelTurn for ConvergeFaultingModel {
        async fn complete(&self, _prompt: &str) -> Result<String> {
            Err(HubError::message("untyped path must not be used"))
        }

        async fn complete_typed(
            &self,
            _prompt: &str,
            context: TurnContext,
        ) -> std::result::Result<String, TurnFault> {
            match context {
                TurnContext::Retained => Ok(COMPLETE.to_owned()),
                TurnContext::Fresh => Err(TurnFault::Supervisor(SupervisorFault::timeout(
                    "supervisor turn",
                ))),
            }
        }

        fn owns_deadline(&self) -> bool {
            true
        }

        fn is_supervisor_engine(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn a_supervisor_fault_at_the_convergence_check_stops_the_lane_as_degraded() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let control = FakeControl::default();
        let judge = Judge::bare()
            .with_pool(pool.clone())
            .with_fallback(Arc::new(ConvergeFaultingModel));
        let outcome = on_turn_settled(&pool, &judge, &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, Some(StopReason::SupervisorDegraded));
        let contract = goal(&pool).await;
        assert_eq!(contract.stop_reason, Some(StopReason::SupervisorDegraded));
        let detail = contract.stop_detail.unwrap_or_default();
        assert!(detail.starts_with("MHC_TIMEOUT:"), "{detail}");
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Blocked)
        );
        assert!(control.sends().is_empty());
    }

    /// Like [`ConvergeFaultingModel`], but the convergence check hits a usage limit.
    struct ConvergeQuotaModel;

    #[async_trait]
    impl ModelTurn for ConvergeQuotaModel {
        async fn complete(&self, _prompt: &str) -> Result<String> {
            Err(HubError::message("untyped path must not be used"))
        }

        async fn complete_typed(
            &self,
            _prompt: &str,
            context: TurnContext,
        ) -> std::result::Result<String, TurnFault> {
            match context {
                TurnContext::Retained => Ok(COMPLETE.to_owned()),
                TurnContext::Fresh => Err(TurnFault::Supervisor(SupervisorFault::quota(
                    "429 usage limit reached",
                ))),
            }
        }

        fn owns_deadline(&self) -> bool {
            true
        }

        fn is_supervisor_engine(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn a_quota_fault_at_the_convergence_check_routes_to_recovery_not_a_stop() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        let control = FakeControl::default();
        let judge = Judge::bare()
            .with_pool(pool.clone())
            .with_fallback(Arc::new(ConvergeQuotaModel));
        let sink = QuotaSink::new(true);
        let outcome = on_turn_settled_with(&pool, &judge, &control, LANE, true, Some(&sink))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, None);
        assert_eq!(goal(&pool).await.stop_reason, None);
        assert_eq!(sink.reports().len(), 1);
        assert!(sink.reports()[0].2.contains("usage limit"));
        assert_ne!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::Blocked)
        );
    }

    /// Scripted answers served as the retained mhc supervisor engine.
    struct EngineModel(Arc<ScriptedModel>);

    #[async_trait]
    impl ModelTurn for EngineModel {
        async fn complete(&self, prompt: &str) -> Result<String> {
            self.0.complete(prompt).await
        }

        fn owns_deadline(&self) -> bool {
            true
        }

        fn is_supervisor_engine(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn an_open_judge_breaker_and_a_spent_omo_cap_never_hold_a_supervisor_engine_goal() {
        let pool = lane_pool(Some(GoalMode::Full)).await;
        for _ in 0..crate::judge::FALLBACK_DAILY_CAP {
            sqlx::query(
                "INSERT INTO judge_calls(id, purpose, kind, ms, outcome, used_fallback, created_at)
                 VALUES(?, 'inbox_class', 'choice', 1, 'fyi', 1, ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        }
        let breaker = Arc::new(Mutex::new(crate::judge::Breaker::default()));
        for _ in 0..crate::judge::BREAKER_FAILURES {
            breaker.lock().unwrap().failure(
                true,
                "401 Unauthorized",
                std::time::Instant::now(),
                chrono::Utc::now().date_naive(),
            );
        }
        assert!(breaker
            .lock()
            .unwrap()
            .open_until(std::time::Instant::now())
            .is_some());

        // The omo fallback model is held by both: the goal would stop as judge_unavailable.
        let omo = Judge::bare()
            .with_pool(pool.clone())
            .with_breaker(breaker.clone())
            .with_fallback(ScriptedModel::new(&[COMPLETE]));
        assert!(matches!(
            omo.structured(crate::judge::Purpose::GapAssess, "q").await,
            Err(GoalError::JudgeUnavailable)
        ));

        let model = ScriptedModel::new(&[COMPLETE, CONVERGED]);
        let judge = Judge::bare()
            .with_pool(pool.clone())
            .with_breaker(breaker)
            .with_fallback(Arc::new(EngineModel(model.clone())));
        let control = FakeControl::default();
        let outcome = on_turn_settled(&pool, &judge, &control, LANE, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop_reason, None);
        assert_eq!(
            status_of(&pool, LANE).await.unwrap(),
            Some(LaneStatus::VerifiedDone)
        );
        assert_eq!(model.calls(), 2);
    }

    #[test]
    fn lane_lock_reuses_live_arc_and_prunes_dead_entries() {
        let live_key = format!("live-lane-{}", uuid::Uuid::new_v4());
        let first = lane_lock(&live_key);
        let second = lane_lock(&live_key);
        assert!(Arc::ptr_eq(&first, &second));

        let prefix = format!("ephemeral-lane-{}", uuid::Uuid::new_v4());
        for i in 0..=(LANE_LOCK_PRUNE_THRESHOLD + 16) {
            let lock = lane_lock(&format!("{prefix}-{i}"));
            drop(lock);
        }
        let trigger = lane_lock(&format!("{prefix}-trigger"));
        let remaining_ephemeral = LANE_LOCKS
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .count();
        assert!(
            remaining_ephemeral <= LANE_LOCK_PRUNE_THRESHOLD,
            "dead weak lane locks must be pruned past threshold, found {remaining_ephemeral}"
        );
        assert!(Arc::ptr_eq(&first, &lane_lock(&live_key)));
        drop(trigger);
        drop(second);
        drop(first);
    }
}
