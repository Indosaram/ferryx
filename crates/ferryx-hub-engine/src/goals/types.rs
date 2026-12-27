//! Closed vocabularies of the supervisor goal loop. Every string here is stable wire:
//! it is stored in the hub database, shown in the CLI and snapshot, and mirrored by the UI.
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use ferryx_hub_proto::supervisor::OperationClass;

use crate::error::HubError;

/// Longest instruction one `continue` decision may carry.
pub const INSTRUCTION_MAX_CHARS: usize = 4000;

/// Typed failure of the goal loop and its storage.
#[derive(Debug, thiserror::Error)]
pub enum GoalError {
    #[error("lane goal revision changed (expected {expected}, found {actual})")]
    RevisionChanged { expected: i64, actual: i64 },
    #[error("lane turn limit reached ({limit})")]
    TurnLimit { limit: u32 },
    #[error("requirement {req_id} needs at least one Ferryx-attested evidence ref to be met")]
    EvidenceRequired { req_id: String },
    #[error("a goal contract needs at least one requirement")]
    EmptyContract,
    /// Reserved for the criteria revision guard: the quote is not an owner's exact words.
    #[error("the instruction quote was not found in any owner-authored text")]
    QuoteNotFound,
    /// Reserved for the evaluators: no model, an open breaker, or a spent daily cap.
    #[error("the supervisor checker is unavailable")]
    JudgeUnavailable,
    /// The retained mhc supervisor engine failed with a typed, secret-redacted fault.
    #[error("the supervisor engine failed: {0}")]
    SupervisorFault(crate::supervisor::fault::SupervisorFault),
    #[error("a turn is in flight on lane {0}; its contract cannot be replaced now")]
    TurnInFlight(String),
    #[error("lane {0} has no goal contract")]
    NoContract(String),
    #[error("lane {lane_key} has no requirement {req_id}")]
    UnknownRequirement { lane_key: String, req_id: String },
    #[error("invalid contract: {0}")]
    InvalidContract(String),
    #[error("unknown {kind}: {value}")]
    Unknown { kind: &'static str, value: String },
    #[error("invalid model decision: {0}")]
    InvalidDecision(String),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    Hub(#[from] HubError),
}

impl From<GoalError> for HubError {
    fn from(error: GoalError) -> Self {
        match error {
            GoalError::Sql(error) => HubError::Sql(error),
            GoalError::Hub(error) => error,
            other => HubError::message(other.to_string()),
        }
    }
}

impl From<ferryx_hub_proto::ProtoError> for GoalError {
    fn from(error: ferryx_hub_proto::ProtoError) -> Self {
        match error {
            ferryx_hub_proto::ProtoError::Unknown { kind, value } => {
                GoalError::Unknown { kind, value }
            }
            ferryx_hub_proto::ProtoError::Message(msg) => GoalError::InvalidContract(msg),
        }
    }
}

pub use ferryx_hub_proto::goals::{GoalMode, SendOutcome};

/// A snake_case enum with `ALL`, `as_str`, `Display` and a `FromStr` that names the
/// vocabulary in its typed error. Serde uses the same strings.
macro_rules! goal_enum {
    ($(#[$meta:meta])* $name:ident, $kind:literal, { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &[$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = GoalError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                match text {
                    $($text => Ok($name::$variant),)+
                    other => Err(GoalError::Unknown { kind: $kind, value: other.to_owned() }),
                }
            }
        }
    };
}

goal_enum!(
    /// Why the supervisor stopped or handed a lane to the owner. Closed list.
    StopReason, "stop reason", {
        NoFurtherProgress => "no_further_progress",
        HighStakesUserRequired => "high_stakes_user_required",
        CompletionEvidenceMissing => "completion_evidence_missing",
        TurnLimit => "turn_limit",
        DeliveryUncertain => "delivery_uncertain",
        JudgeUnavailable => "judge_unavailable",
        SupervisorDegraded => "supervisor_degraded",
    }
);

/// The only stop reasons a model decision may carry. The rest are assigned by the loop.
pub const MODEL_STOP_REASONS: [StopReason; 2] = [
    StopReason::NoFurtherProgress,
    StopReason::HighStakesUserRequired,
];

goal_enum!(
    /// What closing a gap needs.
    GapKind, "gap kind", {
        Work => "work",
        Verification => "verification",
        GoalRefinement => "goal_refinement",
        ExternalInput => "external_input",
    }
);

goal_enum!(
    /// Who drove a lane turn.
    TurnOrigin, "turn origin", {
        SubmittedRequest => "submitted_request",
        SupervisorProposal => "supervisor_proposal",
        HumanCorrection => "human_correction",
        Other => "other",
    }
);

goal_enum!(
    /// Where an evidence item came from. Only `agent_claim` is not attested by Ferryx.
    EvidenceSource, "evidence source", {
        FerryxObserver => "ferryx_observer",
        FerryxSignal => "ferryx_signal",
        FerryxGit => "ferryx_git",
        FerryxScreen => "ferryx_screen",
        AgentClaim => "agent_claim",
    }
);

// `GoalMode` is defined in `ferryx_hub_proto::goals` and re-exported above.

goal_enum!(
    /// Status of one contract requirement.
    RequirementStatus, "requirement status", {
        Pending => "pending",
        Met => "met",
        Unmet => "unmet",
        Waived => "waived",
    }
);

goal_enum!(
    /// Life of the lane's single pending supervisor proposal.
    ProposalState, "proposal state", {
        Pending => "pending",
        AwaitingApproval => "awaiting_approval",
        Sent => "sent",
        Superseded => "superseded",
        Discarded => "discarded",
        Uncertain => "uncertain",
    }
);

/// One gap between the current state and the contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub id: String,
    pub kind: GapKind,
    pub requirement_ids: Vec<String>,
    pub summary: String,
}

/// Exactly one decision per assessed turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    Continue {
        instruction: String,
        gap_ids: Vec<String>,
        expected_change: String,
        verification: String,
        /// The operations the instruction needs beyond editing, testing and committing.
        #[serde(default)]
        operations: Vec<OperationClass>,
    },
    Stop {
        reason: StopReason,
    },
    Complete,
}

impl Decision {
    /// Checks the limits a model-produced decision must respect: a model may stop only with
    /// a [`MODEL_STOP_REASONS`] reason, and a continue carries one bounded instruction.
    pub fn validate_from_model(&self) -> Result<(), GoalError> {
        match self {
            Decision::Stop { reason } if !MODEL_STOP_REASONS.contains(reason) => Err(
                GoalError::InvalidDecision(format!("{reason} is not a model stop reason")),
            ),
            Decision::Continue { instruction, .. } if instruction.trim().is_empty() => Err(
                GoalError::InvalidDecision("continue needs an instruction".into()),
            ),
            Decision::Continue { instruction, .. }
                if instruction.chars().count() > INSTRUCTION_MAX_CHARS =>
            {
                Err(GoalError::InvalidDecision(format!(
                    "instruction exceeds {INSTRUCTION_MAX_CHARS} characters"
                )))
            }
            _ => Ok(()),
        }
    }
}

/// One gap assessment: the gaps found and the single decision that follows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assessment {
    pub gaps: Vec<Gap>,
    pub decision: Decision,
}

/// Parses one model decision as strict JSON and applies [`Decision::validate_from_model`].
pub fn parse_model_decision(text: &str) -> Result<Decision, GoalError> {
    let decision: Decision = serde_json::from_str(text.trim())
        .map_err(|error| GoalError::InvalidDecision(error.to_string()))?;
    decision.validate_from_model()?;
    Ok(decision)
}

// `SendOutcome` is defined in `ferryx_hub_proto::goals` and re-exported above.
