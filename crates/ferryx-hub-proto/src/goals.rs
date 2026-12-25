//! Pure goal-contract wire DTOs.

use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::ProtoError;

/// How the loop treats a lane's proposals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalMode {
    Off,
    Supervised,
    Full,
}

impl GoalMode {
    pub const ALL: &[GoalMode] = &[GoalMode::Off, GoalMode::Supervised, GoalMode::Full];

    pub fn as_str(self) -> &'static str {
        match self {
            GoalMode::Off => "off",
            GoalMode::Supervised => "supervised",
            GoalMode::Full => "full",
        }
    }
}

impl std::fmt::Display for GoalMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for GoalMode {
    type Err = ProtoError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "off" => Ok(GoalMode::Off),
            "supervised" => Ok(GoalMode::Supervised),
            "full" => Ok(GoalMode::Full),
            other => Err(ProtoError::Unknown {
                kind: "goal mode",
                value: other.to_owned(),
            }),
        }
    }
}

/// A requirement as the owner writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequirementSpec {
    pub id: String,
    pub text: String,
    pub verifier: String,
}

/// What a confirmed send observed after the pane accepted the bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SendOutcome {
    /// The pane went Working or Blocked after the send.
    Started,
    /// Delivery cannot be confirmed. The instruction is never resent.
    Uncertain { code: String },
    /// Nothing was typed, e.g. CONTROL_CONFLICT while a person typed.
    Refused { code: String },
}
