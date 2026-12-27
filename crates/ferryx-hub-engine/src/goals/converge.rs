//! Blind convergence check. Before a lane is called complete, a separate model call grades
//! every requirement from the contract's requirements, their verifiers and the evidence
//! bundle ONLY. It never sees the gap assessment, earlier verdicts, stored statuses or the
//! agent's claim text; the signature and [`ConvergeInput`] make that structural.
//!
//! Ferryx then checks each `met: true` verdict and turns it into `met: false` unless:
//! - it cites at least one Ferryx-attested ref present in the bundle that did not fail;
//! - every attested ref it cites exists in the bundle (no fabricated `sig:999`);
//! - no ref it cites is failing evidence (`passed == Some(false)` or a failure sentinel).
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::contract::Contract;
use super::evidence::{is_attested_ref, EvidenceBundle, EvidenceItem};
use super::prompts::retry_prompt;
use super::types::{EvidenceSource, GoalError};
use crate::judge::{Judge, Purpose};

/// Ref ids that only ever report a failure or an unknown, so they never prove a requirement.
pub const FAILURE_REFS: [&str; 5] = [
    "git:dirty",
    "git:unknown",
    "observer:no-pane",
    "observer:unreadable",
    "sig:invalid",
];

/// One requirement's convergence verdict, after Ferryx's evidence check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequirementVerdict {
    pub req_id: String,
    pub met: bool,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ConvergenceOutcome {
    /// Every requirement is met with passing attested evidence.
    Converged { verdicts: Vec<RequirementVerdict> },
    /// At least one requirement is not met, or its `met` lacked passing attested evidence.
    Diverged {
        verdicts: Vec<RequirementVerdict>,
        unmet_ids: Vec<String>,
    },
}

/// Everything the convergence model sees. Requirements are id, text and verifier only (no
/// status, no stored evidence); an agent claim appears as its ref label with no text.
#[derive(Debug, Clone, Serialize)]
pub struct ConvergeInput {
    pub requirements: Vec<ConvergeRequirement>,
    pub evidence: Vec<ConvergeEvidence>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConvergeRequirement {
    pub req_id: String,
    pub text: String,
    pub verifier: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConvergeEvidence {
    #[serde(rename = "ref")]
    pub reference: String,
    pub source: EvidenceSource,
    pub attested: bool,
    pub passed: Option<bool>,
    /// `None` for an agent claim: its text never reaches the convergence check.
    pub summary: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelReply {
    requirements: Vec<RequirementVerdict>,
}

fn is_claim(item: &EvidenceItem) -> bool {
    item.source == EvidenceSource::AgentClaim
}

impl ConvergeInput {
    pub fn new(contract: &Contract, evidence: &EvidenceBundle) -> Self {
        Self {
            requirements: contract
                .requirements
                .iter()
                .map(|requirement| ConvergeRequirement {
                    req_id: requirement.id.clone(),
                    text: requirement.text.clone(),
                    verifier: requirement.verifier.clone(),
                })
                .collect(),
            evidence: evidence
                .items
                .iter()
                .map(|item| ConvergeEvidence {
                    reference: item.reference.clone(),
                    source: item.source,
                    attested: !is_claim(item) && is_attested_ref(&item.reference),
                    passed: item.passed,
                    summary: (!is_claim(item)).then(|| item.detail.clone()),
                })
                .collect(),
        }
    }
}

/// The stable instruction prefix of every convergence check: the role, the rules and the
/// reply format. Byte-identical for every goal; the input follows
/// [`crate::usage::DELTA_MARKER`].
pub const CONVERGE_PREFIX: &str = "You independently check whether a coding lane's goal is complete. You see only the requirements, their verifiers and the evidence Ferryx collected.\n\
Rules:\n\
1. Set met to true only when a cited evidence ref with attested true and passed not false shows the verifier holds.\n\
2. An unattested ref (an agent claim) never proves a requirement.\n\
3. Cite only refs listed in the evidence. Never invent refs.\n\
4. Return one entry per requirement, each requirement exactly once.\n\
\n\
Reply with strict JSON only, no prose and no code fence:\n\
{\"requirements\": [{\"req_id\": \"<id>\", \"met\": true, \"evidence_refs\": [\"<ref>\"]}]}\n\
\n\
The input of this check follows.";

/// Builds the convergence prompt from [`ConvergeInput`] alone: [`CONVERGE_PREFIX`], then the
/// input as the delta payload.
pub fn build_prompt(input: &ConvergeInput) -> String {
    let input = serde_json::to_string_pretty(input).unwrap_or_default();
    crate::usage::with_delta(CONVERGE_PREFIX, &format!("Input:\n{input}\n"))
}

fn strip_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let rest = rest.strip_prefix("json").unwrap_or(rest);
    rest.strip_suffix("```").unwrap_or(rest).trim()
}

/// Parses the model reply as strict JSON. Every contract requirement must appear exactly
/// once and no unknown requirement may appear. Verdicts come back in contract order.
pub fn parse_verdicts(
    text: &str,
    contract: &Contract,
) -> Result<Vec<RequirementVerdict>, GoalError> {
    let reply: ModelReply = serde_json::from_str(strip_fence(text))
        .map_err(|error| GoalError::InvalidDecision(format!("convergence: {error}")))?;
    let known: HashSet<&str> = contract
        .requirements
        .iter()
        .map(|requirement| requirement.id.as_str())
        .collect();
    let mut seen = HashSet::new();
    for verdict in &reply.requirements {
        if !known.contains(verdict.req_id.as_str()) {
            return Err(GoalError::InvalidDecision(format!(
                "convergence: unknown requirement {}",
                verdict.req_id
            )));
        }
        if !seen.insert(verdict.req_id.clone()) {
            return Err(GoalError::InvalidDecision(format!(
                "convergence: requirement {} appears twice",
                verdict.req_id
            )));
        }
    }
    let mut ordered = Vec::with_capacity(contract.requirements.len());
    for requirement in &contract.requirements {
        let verdict = reply
            .requirements
            .iter()
            .find(|verdict| verdict.req_id == requirement.id)
            .ok_or_else(|| {
                GoalError::InvalidDecision(format!(
                    "convergence: requirement {} has no verdict",
                    requirement.id
                ))
            })?;
        ordered.push(verdict.clone());
    }
    Ok(ordered)
}

/// True when the item can never prove a requirement: a failed check or a failure sentinel.
fn is_failing(item: &EvidenceItem) -> bool {
    item.passed == Some(false) || FAILURE_REFS.contains(&item.reference.as_str())
}

/// True when `refs` prove a requirement: at least one passing attested ref present in the
/// bundle, no fabricated attested ref and no failing cited ref.
pub fn refs_prove_met(refs: &[String], evidence: &EvidenceBundle) -> bool {
    let mut has_proof = false;
    for reference in refs {
        match evidence.get(reference) {
            None if is_attested_ref(reference) => return false,
            None => {}
            Some(item) if is_failing(item) => return false,
            Some(item) if !is_claim(item) && is_attested_ref(reference) => has_proof = true,
            Some(_) => {}
        }
    }
    has_proof
}

/// Applies the evidence rule to model verdicts and decides the outcome.
pub fn decide(verdicts: Vec<RequirementVerdict>, evidence: &EvidenceBundle) -> ConvergenceOutcome {
    let verdicts: Vec<RequirementVerdict> = verdicts
        .into_iter()
        .map(|verdict| RequirementVerdict {
            met: verdict.met && refs_prove_met(&verdict.evidence_refs, evidence),
            ..verdict
        })
        .collect();
    let unmet_ids: Vec<String> = verdicts
        .iter()
        .filter(|verdict| !verdict.met)
        .map(|verdict| verdict.req_id.clone())
        .collect();
    if unmet_ids.is_empty() && !verdicts.is_empty() {
        ConvergenceOutcome::Converged { verdicts }
    } else {
        ConvergenceOutcome::Diverged {
            verdicts,
            unmet_ids,
        }
    }
}

/// Runs the blind convergence check on the judge's structured model turn. Takes the
/// contract and evidence only, never an assessment. A malformed reply is retried once with
/// the parse error appended; a second malformed reply, a model failure, or a spent cap is
/// [`GoalError::JudgeUnavailable`]. Writes nothing to the contract.
pub async fn converge(
    judge: &Judge,
    contract: &Contract,
    evidence: &EvidenceBundle,
) -> Result<ConvergenceOutcome, GoalError> {
    if contract.requirements.is_empty() {
        return Err(GoalError::EmptyContract);
    }
    let prompt = build_prompt(&ConvergeInput::new(contract, evidence));
    let reply = judge.structured(Purpose::ConvergenceCheck, &prompt).await?;
    let verdicts = match parse_verdicts(&reply, contract) {
        Ok(verdicts) => verdicts,
        Err(error) => {
            tracing::warn!(%error, lane = %contract.lane_key, "convergence reply refused; retrying once");
            let retry = retry_prompt(&prompt, &error.to_string());
            let reply = judge.structured(Purpose::ConvergenceCheck, &retry).await?;
            parse_verdicts(&reply, contract).map_err(|error| {
                tracing::warn!(%error, lane = %contract.lane_key, "convergence reply refused twice");
                GoalError::JudgeUnavailable
            })?
        }
    };
    Ok(decide(verdicts, evidence))
}
