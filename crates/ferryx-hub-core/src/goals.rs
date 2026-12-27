//! The goal contract and its states. Evaluating and driving a goal is `ferryx-hub-lanes`' work.
pub mod contract;
pub mod types;

pub use types::{
    parse_model_decision, Decision, EvidenceSource, Gap, GapKind, GoalError, GoalMode,
    ProposalState, RequirementStatus, SendOutcome, StopReason, TurnOrigin, MODEL_STOP_REASONS,
};

/// The hub's pool type, so the daemon can call goal storage without its own sqlx dependency.
pub use sqlx::SqlitePool;
