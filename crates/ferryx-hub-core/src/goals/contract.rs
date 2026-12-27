//! Storage of a lane's goal contract. Completion is computed from these rows, never from an
//! agent's claim: a requirement becomes `met` only with a Ferryx-attested evidence ref.
//!
//! `revision` counts changes to the requirement set. Status updates compare it (so a status
//! written against an older requirement set is refused) but do not bump it.
use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::types::{GoalError, GoalMode, ProposalState, RequirementStatus, StopReason};
use crate::storage::now_rfc3339;
use crate::storage::WriteTx;

pub use ferryx_hub_proto::goals::RequirementSpec;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirement {
    pub id: String,
    pub text: String,
    pub verifier: String,
    pub status: RequirementStatus,
    /// Evidence ref ids, e.g. `sig:0`, `git:clean`, `observer:state`.
    pub evidence: Vec<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    pub text: String,
    pub gap_ids: Vec<String>,
    pub state: ProposalState,
    pub request_id: Option<String>,
    pub at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contract {
    pub lane_key: String,
    pub mode: GoalMode,
    pub turn_limit: u32,
    pub turns_used: u32,
    pub revision: i64,
    pub stop_reason: Option<StopReason>,
    pub stop_detail: Option<String>,
    pub proposal: Option<Proposal>,
    pub requirements: Vec<Requirement>,
    pub updated_at: String,
}

/// True when every requirement is met or waived, and there is at least one.
pub fn all_met(contract: &Contract) -> bool {
    !contract.requirements.is_empty()
        && contract.requirements.iter().all(|requirement| {
            matches!(
                requirement.status,
                RequirementStatus::Met | RequirementStatus::Waived
            )
        })
}

pub fn validate(requirements: &[RequirementSpec], turn_limit: u32) -> Result<(), GoalError> {
    if requirements.is_empty() {
        return Err(GoalError::EmptyContract);
    }
    if turn_limit == 0 {
        return Err(GoalError::InvalidContract(
            "turn limit must be at least 1".into(),
        ));
    }
    let mut seen = HashSet::new();
    for requirement in requirements {
        if requirement.id.trim().is_empty() || requirement.text.trim().is_empty() {
            return Err(GoalError::InvalidContract(
                "every requirement needs an id and text".into(),
            ));
        }
        if requirement.verifier.trim().is_empty() {
            return Err(GoalError::InvalidContract(format!(
                "requirement {} needs a verifier",
                requirement.id
            )));
        }
        if !seen.insert(requirement.id.as_str()) {
            return Err(GoalError::InvalidContract(format!(
                "duplicate requirement id {}",
                requirement.id
            )));
        }
    }
    Ok(())
}

/// Creates a lane's contract, or replaces it when no supervisor turn is in flight (the
/// proposal is not `sent`). A replacement bumps the revision, resets every requirement to
/// pending, clears the stop, discards a proposal that was not sent and forgets an uncertain
/// one. Turns used carry over.
pub async fn set_contract(
    pool: &SqlitePool,
    lane_key: &str,
    requirements: &[RequirementSpec],
    mode: GoalMode,
    turn_limit: u32,
) -> Result<Contract, GoalError> {
    validate(requirements, turn_limit)?;
    let mut tx = pool.begin_write().await?;
    set_contract_in(&mut tx, lane_key, requirements, mode, turn_limit).await?;
    tx.commit().await?;
    contract_of(pool, lane_key)
        .await?
        .ok_or_else(|| GoalError::NoContract(lane_key.to_owned()))
}

/// [`set_contract`]'s checks and writes inside the caller's write transaction, so a supervisor
/// correction can replace the requirements under its own goal-revision compare-and-set.
/// Nothing is committed here; a refusal leaves the caller's transaction to roll back.
pub async fn set_contract_in(
    conn: &mut sqlx::SqliteConnection,
    lane_key: &str,
    requirements: &[RequirementSpec],
    mode: GoalMode,
    turn_limit: u32,
) -> Result<(), GoalError> {
    validate(requirements, turn_limit)?;
    let now = now_rfc3339();
    let written = sqlx::query(
        "INSERT INTO lane_goal(lane_key, mode, turn_limit, updated_at) VALUES(?,?,?,?)
         ON CONFLICT(lane_key) DO UPDATE SET
            mode = excluded.mode,
            turn_limit = excluded.turn_limit,
            revision = lane_goal.revision + 1,
            stop_reason = NULL,
            stop_detail = NULL,
            converge_misses = 0,
            proposal_text = CASE WHEN lane_goal.proposal_state = 'uncertain'
                THEN NULL ELSE lane_goal.proposal_text END,
            proposal_gap_ids = CASE WHEN lane_goal.proposal_state = 'uncertain'
                THEN NULL ELSE lane_goal.proposal_gap_ids END,
            proposal_request_id = CASE WHEN lane_goal.proposal_state = 'uncertain'
                THEN NULL ELSE lane_goal.proposal_request_id END,
            proposal_at = CASE WHEN lane_goal.proposal_state = 'uncertain'
                THEN NULL ELSE lane_goal.proposal_at END,
            proposal_state = CASE
                WHEN lane_goal.proposal_state IN ('pending','awaiting_approval') THEN 'discarded'
                WHEN lane_goal.proposal_state = 'uncertain' THEN NULL
                ELSE lane_goal.proposal_state END,
            updated_at = excluded.updated_at
         WHERE lane_goal.proposal_state IS NULL OR lane_goal.proposal_state <> 'sent'",
    )
    .bind(lane_key)
    .bind(mode.as_str())
    .bind(i64::from(turn_limit))
    .bind(&now)
    .execute(&mut *conn)
    .await?;
    if written.rows_affected() == 0 {
        return Err(GoalError::TurnInFlight(lane_key.to_owned()));
    }
    sqlx::query("DELETE FROM lane_goal_requirements WHERE lane_key = ?")
        .bind(lane_key)
        .execute(&mut *conn)
        .await?;
    for requirement in requirements {
        sqlx::query(
            "INSERT INTO lane_goal_requirements(lane_key, req_id, text, verifier, status, evidence_json, updated_at)
             VALUES(?,?,?,?,'pending','[]',?)",
        )
        .bind(lane_key)
        .bind(requirement.id.trim())
        .bind(&requirement.text)
        .bind(&requirement.verifier)
        .bind(&now)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

type GoalRow = (
    String,
    i64,
    i64,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);

pub async fn contract_of(pool: &SqlitePool, lane_key: &str) -> Result<Option<Contract>, GoalError> {
    let row: Option<GoalRow> = sqlx::query_as(
        "SELECT mode, turn_limit, turns_used, revision, stop_reason, stop_detail, proposal_text,
                proposal_gap_ids, proposal_state, proposal_request_id, proposal_at, updated_at
         FROM lane_goal WHERE lane_key = ?",
    )
    .bind(lane_key)
    .fetch_optional(pool)
    .await?;
    let Some((
        mode,
        turn_limit,
        turns_used,
        revision,
        stop_reason,
        stop_detail,
        proposal_text,
        proposal_gap_ids,
        proposal_state,
        proposal_request_id,
        proposal_at,
        updated_at,
    )) = row
    else {
        return Ok(None);
    };
    let rows: Vec<(String, String, String, String, String, String)> = sqlx::query_as(
        "SELECT req_id, text, verifier, status, evidence_json, updated_at
         FROM lane_goal_requirements WHERE lane_key = ? ORDER BY rowid",
    )
    .bind(lane_key)
    .fetch_all(pool)
    .await?;
    let mut requirements = Vec::with_capacity(rows.len());
    for (id, text, verifier, status, evidence_json, updated_at) in rows {
        requirements.push(Requirement {
            id,
            text,
            verifier,
            status: status.parse::<RequirementStatus>()?,
            evidence: serde_json::from_str(&evidence_json).map_err(|error| {
                GoalError::InvalidContract(format!("stored evidence for {lane_key}: {error}"))
            })?,
            updated_at,
        });
    }
    let proposal = match proposal_state {
        Some(state) => Some(Proposal {
            text: proposal_text.unwrap_or_default(),
            gap_ids: match proposal_gap_ids.as_deref() {
                Some(text) => serde_json::from_str(text).map_err(|error| {
                    GoalError::InvalidContract(format!("stored gap ids for {lane_key}: {error}"))
                })?,
                None => Vec::new(),
            },
            state: state.parse::<ProposalState>()?,
            request_id: proposal_request_id,
            at: proposal_at,
        }),
        None => None,
    };
    Ok(Some(Contract {
        lane_key: lane_key.to_owned(),
        mode: mode.parse::<GoalMode>()?,
        turn_limit: u32::try_from(turn_limit).unwrap_or(0),
        turns_used: u32::try_from(turns_used).unwrap_or(u32::MAX),
        revision,
        stop_reason: stop_reason
            .as_deref()
            .map(str::parse::<StopReason>)
            .transpose()?,
        stop_detail,
        proposal,
        requirements,
        updated_at,
    }))
}

async fn revision_of(pool: &SqlitePool, lane_key: &str) -> Result<Option<i64>, GoalError> {
    Ok(
        sqlx::query_scalar("SELECT revision FROM lane_goal WHERE lane_key = ?")
            .bind(lane_key)
            .fetch_optional(pool)
            .await?,
    )
}

/// Sets one requirement's status and evidence when the contract is still at
/// `expected_revision`. `met` needs at least one Ferryx-attested ref; an agent claim alone
/// never satisfies a requirement.
pub async fn update_requirement(
    pool: &SqlitePool,
    lane_key: &str,
    req_id: &str,
    status: RequirementStatus,
    evidence: &[String],
    expected_revision: i64,
) -> Result<(), GoalError> {
    if status == RequirementStatus::Met && !evidence.iter().any(|item| is_attested_ref(item)) {
        return Err(GoalError::EvidenceRequired {
            req_id: req_id.to_owned(),
        });
    }
    let evidence_json = serde_json::to_string(evidence)
        .map_err(|error| GoalError::InvalidContract(error.to_string()))?;
    let updated = sqlx::query(
        "UPDATE lane_goal_requirements SET status = ?, evidence_json = ?, updated_at = ?
         WHERE lane_key = ? AND req_id = ?
           AND EXISTS(SELECT 1 FROM lane_goal WHERE lane_key = ? AND revision = ?)",
    )
    .bind(status.as_str())
    .bind(evidence_json)
    .bind(now_rfc3339())
    .bind(lane_key)
    .bind(req_id)
    .bind(lane_key)
    .bind(expected_revision)
    .execute(pool)
    .await?;
    if updated.rows_affected() == 1 {
        return Ok(());
    }
    match revision_of(pool, lane_key).await? {
        None => Err(GoalError::NoContract(lane_key.to_owned())),
        Some(actual) if actual != expected_revision => Err(GoalError::RevisionChanged {
            expected: expected_revision,
            actual,
        }),
        Some(_) => Err(GoalError::UnknownRequirement {
            lane_key: lane_key.to_owned(),
            req_id: req_id.to_owned(),
        }),
    }
}

async fn require_written(pool: &SqlitePool, lane_key: &str, rows: u64) -> Result<(), GoalError> {
    if rows == 0 && revision_of(pool, lane_key).await?.is_none() {
        return Err(GoalError::NoContract(lane_key.to_owned()));
    }
    Ok(())
}

pub async fn record_stop(
    pool: &SqlitePool,
    lane_key: &str,
    reason: StopReason,
    detail: Option<&str>,
) -> Result<(), GoalError> {
    let updated = sqlx::query(
        "UPDATE lane_goal SET stop_reason = ?, stop_detail = ?, updated_at = ? WHERE lane_key = ?",
    )
    .bind(reason.as_str())
    .bind(detail)
    .bind(now_rfc3339())
    .bind(lane_key)
    .execute(pool)
    .await?;
    require_written(pool, lane_key, updated.rows_affected()).await
}

pub async fn clear_stop(pool: &SqlitePool, lane_key: &str) -> Result<(), GoalError> {
    let updated = sqlx::query(
        "UPDATE lane_goal SET stop_reason = NULL, stop_detail = NULL, updated_at = ? WHERE lane_key = ?",
    )
    .bind(now_rfc3339())
    .bind(lane_key)
    .execute(pool)
    .await?;
    require_written(pool, lane_key, updated.rows_affected()).await
}

/// Persists the lane's one proposal, replacing any earlier one. The loop writes it before
/// dispatch, so a restart never loses track of what was (or may have been) sent.
pub async fn set_proposal(
    pool: &SqlitePool,
    lane_key: &str,
    text: &str,
    gap_ids: &[String],
    state: ProposalState,
    request_id: Option<&str>,
) -> Result<(), GoalError> {
    let gap_json = serde_json::to_string(gap_ids)
        .map_err(|error| GoalError::InvalidContract(error.to_string()))?;
    let now = now_rfc3339();
    let updated = sqlx::query(
        "UPDATE lane_goal SET proposal_text = ?, proposal_gap_ids = ?, proposal_state = ?,
                proposal_request_id = ?, proposal_at = ?, updated_at = ?
         WHERE lane_key = ?",
    )
    .bind(text)
    .bind(gap_json)
    .bind(state.as_str())
    .bind(request_id)
    .bind(&now)
    .bind(&now)
    .bind(lane_key)
    .execute(pool)
    .await?;
    require_written(pool, lane_key, updated.rows_affected()).await
}

/// Moves the proposal to `state`. With `from`, only a proposal currently in one of those
/// states moves. Returns whether it moved.
pub async fn set_proposal_state(
    pool: &SqlitePool,
    lane_key: &str,
    state: ProposalState,
    from: Option<&[ProposalState]>,
) -> Result<bool, GoalError> {
    let mut sql = String::from(
        "UPDATE lane_goal SET proposal_state = ?, updated_at = ? WHERE lane_key = ? AND proposal_state IS NOT NULL",
    );
    if let Some(from) = from {
        if from.is_empty() {
            return Ok(false);
        }
        let placeholders = from.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        sql.push_str(&format!(" AND proposal_state IN ({placeholders})"));
    }
    let mut query = sqlx::query(&sql)
        .bind(state.as_str())
        .bind(now_rfc3339())
        .bind(lane_key);
    for prior in from.unwrap_or_default() {
        query = query.bind(prior.as_str());
    }
    let updated = query.execute(pool).await?;
    require_written(pool, lane_key, updated.rows_affected()).await?;
    Ok(updated.rows_affected() == 1)
}

/// Changes how the loop treats the lane's proposals. The requirement set is untouched.
pub async fn set_mode(
    pool: &SqlitePool,
    lane_key: &str,
    mode: GoalMode,
) -> Result<Contract, GoalError> {
    let updated = sqlx::query("UPDATE lane_goal SET mode = ?, updated_at = ? WHERE lane_key = ?")
        .bind(mode.as_str())
        .bind(now_rfc3339())
        .bind(lane_key)
        .execute(pool)
        .await?;
    if updated.rows_affected() == 0 {
        return Err(GoalError::NoContract(lane_key.to_owned()));
    }
    contract_of(pool, lane_key)
        .await?
        .ok_or_else(|| GoalError::NoContract(lane_key.to_owned()))
}

/// [`set_mode`] inside the caller's write transaction; nothing is committed here.
pub async fn set_mode_in(
    conn: &mut sqlx::SqliteConnection,
    lane_key: &str,
    mode: GoalMode,
) -> Result<(), GoalError> {
    let updated = sqlx::query("UPDATE lane_goal SET mode = ?, updated_at = ? WHERE lane_key = ?")
        .bind(mode.as_str())
        .bind(now_rfc3339())
        .bind(lane_key)
        .execute(&mut *conn)
        .await?;
    if updated.rows_affected() == 0 {
        return Err(GoalError::NoContract(lane_key.to_owned()));
    }
    Ok(())
}

/// Counts one more supervisor turn. Refuses once `turn_limit` turns were used.
pub async fn bump_turns(pool: &SqlitePool, lane_key: &str) -> Result<u32, GoalError> {
    let used: Option<i64> = sqlx::query_scalar(
        "UPDATE lane_goal SET turns_used = turns_used + 1, updated_at = ?
         WHERE lane_key = ? AND turns_used < turn_limit RETURNING turns_used",
    )
    .bind(now_rfc3339())
    .bind(lane_key)
    .fetch_optional(pool)
    .await?;
    if let Some(used) = used {
        return Ok(u32::try_from(used).unwrap_or(u32::MAX));
    }
    let limit: Option<i64> =
        sqlx::query_scalar("SELECT turn_limit FROM lane_goal WHERE lane_key = ?")
            .bind(lane_key)
            .fetch_optional(pool)
            .await?;
    match limit {
        Some(limit) => Err(GoalError::TurnLimit {
            limit: u32::try_from(limit).unwrap_or(0),
        }),
        None => Err(GoalError::NoContract(lane_key.to_owned())),
    }
}

pub const ATTESTED_PREFIXES: [&str; 3] = ["sig:", "git:", "observer:"];

/// True for a ref id Ferryx produced itself and attests. Agent claims, screen excerpts
/// (`screen:<rev>`, worker-controlled text) and unknown prefixes are not.
pub fn is_attested_ref(reference: &str) -> bool {
    ATTESTED_PREFIXES
        .iter()
        .any(|prefix| reference.len() > prefix.len() && reference.starts_with(prefix))
}
