mod admit;
mod dispatch;
mod goal;
mod identity;
mod receipt;
mod retry;
mod wait;
mod wake;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};
use uuid::Uuid;

use super::*;
use crate::archive::sha256_hex;
use crate::goals::contract::RequirementSpec;
use crate::goals::types::{GoalMode, ProposalState};
use crate::storage::{now_rfc3339, WriteTx};

pub use admit::*;
pub use dispatch::*;
pub use goal::*;
pub use identity::*;
pub use receipt::*;
pub use retry::*;
pub use wait::*;
pub use wake::*;

#[derive(sqlx::FromRow)]
pub struct DispatchRow {
    id: i64,
    goal_id: String,
    goal_revision: i64,
    ordinal: i64,
    request_id: String,
    generation: i64,
    instruction: String,
    state: String,
    run_id: Option<String>,
    provider_session_id: Option<String>,
    uncertain_code: Option<String>,
    claimed_at: Option<String>,
    accepted_at: Option<String>,
    started_at: Option<String>,
    settled_at: Option<String>,
    uncertain_at: Option<String>,
    owner_resolved_at: Option<String>,
    created_at: String,
}

/// An earlier admission of the same source message.
pub struct Admitted {
    supervisor_id: String,
    owner_principal: String,
    body_sha256: String,
    current_revision: i64,
    receipt: AdmissionReceipt,
}

/// A goal's automatic retries so far (`hub_meta`, JSON `{"count":n,"lastAt":"<rfc3339>"}`).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryRecord {
    count: u32,
    last_at: Option<String>,
}

pub fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database) if database.is_unique_violation())
}

pub fn check_revision(goal: &SupervisorGoal, expected: i64) -> Result<(), SupervisorError> {
    if goal.revision == expected {
        Ok(())
    } else {
        Err(SupervisorError::RevisionConflict {
            goal_id: goal.goal_id.clone(),
            expected,
            actual: goal.revision,
        })
    }
}

pub fn check_generation(actual: i64, expected: i64) -> Result<(), SupervisorError> {
    if actual == expected {
        Ok(())
    } else {
        Err(SupervisorError::StaleGeneration { expected, actual })
    }
}

pub fn check_open(goal: &SupervisorGoal) -> Result<(), SupervisorError> {
    if goal.run_state.is_terminal() {
        Err(SupervisorError::GoalClosed {
            goal_id: goal.goal_id.clone(),
            state: goal.run_state,
        })
    } else {
        Ok(())
    }
}
