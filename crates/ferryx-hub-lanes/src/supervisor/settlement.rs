//! What a lane settlement reads from the goal contract; completing or refusing the goal is
//! [`crate::ports::LanePorts`]' work.
use sqlx::SqlitePool;

use super::RunState;
use crate::goals::types::RequirementStatus;
use crate::lanes::signals::DoneSignal;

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

/// What one verification pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    /// Every requirement is proven by attested evidence of the current run: a done claim is
    /// open on the lane until `close_at`, when the settlement re-checks and completes it.
    Claimed {
        close_at: chrono::DateTime<chrono::Utc>,
    },
    /// The run failed verification; one corrective run is ready at the same revision.
    Corrective {
        request_id: String,
        unmet: Vec<String>,
        turns_used: u32,
    },
    /// The settled run answered an older revision; the owner's ready instruction at the
    /// current revision goes out instead.
    Resumed { request_id: String },
    /// Held for the owner, or degraded, with this detail.
    Held { state: RunState, detail: String },
    /// Nothing written: the goal is not verifying, its lane is paused, or it moved while the
    /// decision was made ([`REVISION_CONFLICT`]).
    Skipped { code: String },
}
