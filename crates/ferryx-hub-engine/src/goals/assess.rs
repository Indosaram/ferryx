//! Gap assessment: after every settled turn of a contract lane, one evaluator call grades
//! the lane against its contract and returns the gaps plus exactly one decision. An invalid
//! answer is retried once with the refusal appended; a second failure is `JudgeUnavailable`.
use std::collections::HashSet;

use super::contract::Contract;
use super::evidence::EvidenceBundle;
use super::prompts::{gap_assess_prompt, retry_prompt};
use super::turns::Turn;
use super::types::{Assessment, Decision, EvidenceSource, GapKind, GoalError, StopReason};
use crate::judge::{Judge, Purpose};

/// Strictly parses and validates one assessment against the contract.
pub fn parse_assessment(text: &str, contract: &Contract) -> Result<Assessment, GoalError> {
    let assessment: Assessment = serde_json::from_str(text.trim())
        .map_err(|error| GoalError::InvalidDecision(error.to_string()))?;
    assessment.decision.validate_from_model()?;
    let requirement_ids: HashSet<&str> = contract
        .requirements
        .iter()
        .map(|requirement| requirement.id.as_str())
        .collect();
    let mut gap_ids = HashSet::new();
    for gap in &assessment.gaps {
        if !gap_ids.insert(gap.id.as_str()) {
            return Err(GoalError::InvalidDecision(format!(
                "gap {} is listed twice",
                gap.id
            )));
        }
        if let Some(unknown) = gap
            .requirement_ids
            .iter()
            .find(|id| !requirement_ids.contains(id.as_str()))
        {
            return Err(GoalError::InvalidDecision(format!(
                "gap {} names unknown requirement {unknown}",
                gap.id
            )));
        }
    }
    if let Decision::Continue {
        gap_ids: chosen, ..
    } = &assessment.decision
    {
        if chosen.is_empty() {
            return Err(GoalError::InvalidDecision(
                "continue needs at least one gap id".into(),
            ));
        }
        if let Some(unknown) = chosen.iter().find(|id| !gap_ids.contains(id.as_str())) {
            return Err(GoalError::InvalidDecision(format!(
                "continue names unknown gap {unknown}"
            )));
        }
    }
    Ok(assessment)
}

/// True when Ferryx itself attested a failure or a block: a failed check or a blocked
/// observer state. Agent claims never count.
fn has_attested_failure_or_block(evidence: &EvidenceBundle) -> bool {
    evidence.items.iter().any(|item| {
        item.source != EvidenceSource::AgentClaim
            && (item.passed == Some(false)
                || item.reference == "observer:blocked"
                || (item.source == EvidenceSource::FerryxObserver
                    && item.detail.contains("state=blocked")))
    })
}

/// IS-7: a claim of missing access without an observed attempt is work, not external
/// input. Without an attested failure or block, a stop for the user on an `external_input`
/// gap is refused, and every `external_input` gap of any other decision becomes `work`.
fn enforce_attested_external_input(
    mut assessment: Assessment,
    evidence: &EvidenceBundle,
) -> Result<Assessment, GoalError> {
    if has_attested_failure_or_block(evidence) {
        return Ok(assessment);
    }
    let claims_external_input = assessment
        .gaps
        .iter()
        .any(|gap| gap.kind == GapKind::ExternalInput);
    if claims_external_input
        && matches!(
            assessment.decision,
            Decision::Stop {
                reason: StopReason::HighStakesUserRequired,
                ..
            }
        )
    {
        return Err(GoalError::InvalidDecision(
            "an unattested missing-access claim cannot stop for external input".into(),
        ));
    }
    for gap in &mut assessment.gaps {
        if gap.kind == GapKind::ExternalInput {
            gap.kind = GapKind::Work;
        }
    }
    Ok(assessment)
}

/// Grades the lane once. Never treats the agent's claim as authoritative; the prompt labels
/// it unattested. Returns `JudgeUnavailable` when the evaluator cannot run or answers
/// invalidly twice.
pub async fn assess(
    judge: &Judge,
    contract: &Contract,
    evidence: &EvidenceBundle,
    recent_turns: &[Turn],
) -> Result<Assessment, GoalError> {
    let prompt = gap_assess_prompt(contract, evidence, recent_turns);
    let accept = |text: &str| {
        parse_assessment(text, contract)
            .and_then(|assessment| enforce_attested_external_input(assessment, evidence))
    };
    let first = judge.structured(Purpose::GapAssess, &prompt).await?;
    let error = match accept(&first) {
        Ok(assessment) => return Ok(assessment),
        Err(error) => error,
    };
    tracing::warn!(%error, lane = %contract.lane_key, "gap assessment refused; retrying once");
    let second = judge
        .structured(
            Purpose::GapAssess,
            &retry_prompt(&prompt, &error.to_string()),
        )
        .await?;
    accept(&second).map_err(|error| {
        tracing::warn!(%error, lane = %contract.lane_key, "gap assessment refused twice");
        GoalError::JudgeUnavailable
    })
}
