//! What the desktop shows as supervised: every live lane bound to a pane, and every pane on the
//! watch list. Read-only, except for the pause a person sets from the desktop.
use serde::Serialize;
use sqlx::SqlitePool;

use crate::error::Result;
use crate::goals::contract::{self, Contract};
use crate::goals::revision::{self, PendingRevision, RevisionChange};
use crate::goals::types::{GoalMode, ProposalState, RequirementStatus, StopReason};

/// Statuses that are history, not supervision.
const ENDED: &str = "('closed', 'failed', 'verified_done')";

/// One lane the supervisor drives, as the desktop's Supervisor view lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisedLane {
    pub key: String,
    pub title: String,
    pub status: String,
    /// The pane the lane runs in, once launched or adopted.
    pub session_id: Option<String>,
    pub cwd: String,
    /// The adopted session's goal; launched lanes carry their title only.
    pub goal: Option<String>,
    pub paused: bool,
    pub last_activity_at: String,
    /// The reason on the lane's newest history row (a transition, a pause or a resume).
    pub last_reason: Option<String>,
    /// The lane's goal contract. Absent (no key at all) for a lane without one, so existing
    /// consumers see the same shape as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal_contract: Option<GoalView>,
}

/// A lane's goal contract as the Supervisor view, CLI and MCP show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalView {
    pub mode: GoalMode,
    pub turns_used: u32,
    pub turn_limit: u32,
    pub revision: i64,
    pub requirements: Vec<RequirementView>,
    pub stop_reason: Option<StopReason>,
    pub proposal: Option<ProposalView>,
    pub pending_revisions: Vec<PendingRevisionView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequirementView {
    pub id: String,
    pub text: String,
    pub verifier: String,
    pub status: RequirementStatus,
    pub evidence_refs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposalView {
    pub text: String,
    pub state: ProposalState,
    pub gap_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRevisionView {
    pub id: i64,
    pub change: RevisionChange,
    pub instruction_quote: String,
}

impl GoalView {
    pub fn new(contract: Contract, pending: Vec<PendingRevision>) -> Self {
        Self {
            mode: contract.mode,
            turns_used: contract.turns_used.min(contract.turn_limit),
            turn_limit: contract.turn_limit,
            revision: contract.revision,
            requirements: contract
                .requirements
                .into_iter()
                .map(|requirement| RequirementView {
                    id: requirement.id,
                    text: requirement.text,
                    verifier: requirement.verifier,
                    status: requirement.status,
                    evidence_refs: requirement.evidence,
                })
                .collect(),
            stop_reason: contract.stop_reason,
            proposal: contract.proposal.map(|proposal| ProposalView {
                text: proposal.text,
                state: proposal.state,
                gap_ids: proposal.gap_ids,
            }),
            pending_revisions: pending
                .into_iter()
                .map(|pending| PendingRevisionView {
                    id: pending.id,
                    change: pending.change,
                    instruction_quote: pending.instruction_quote,
                })
                .collect(),
        }
    }
}

/// The lane's goal view, or `None` when the lane has no contract.
pub async fn goal_view(pool: &SqlitePool, lane_key: &str) -> Result<Option<GoalView>> {
    let Some(contract) = contract::contract_of(pool, lane_key).await? else {
        return Ok(None);
    };
    let pending = revision::list_pending(pool, lane_key).await?;
    Ok(Some(GoalView::new(contract, pending)))
}

type LaneRow = (
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    bool,
    String,
    Option<String>,
);

/// Lanes that are still live, most recently active first.
pub async fn supervised_lanes(pool: &SqlitePool) -> Result<Vec<SupervisedLane>> {
    let rows: Vec<LaneRow> = sqlx::query_as(&format!(
        "SELECT lanes.key, lanes.title, lanes.status, lanes.omo_thread_id, lanes.cwd, external_sessions.goal,
                EXISTS(SELECT 1 FROM lane_pauses WHERE lane_pauses.lane_key = lanes.key AND lane_pauses.resumed_at IS NULL),
                COALESCE(lanes.last_activity_at, lanes.updated_at),
                (SELECT lane_history.reason FROM lane_history WHERE lane_history.lane_key = lanes.key
                 ORDER BY lane_history.id DESC LIMIT 1)
         FROM lanes LEFT JOIN external_sessions ON external_sessions.lane_key = lanes.key
         WHERE lanes.status NOT IN {ENDED}
         ORDER BY 8 DESC, lanes.key"
    ))
    .fetch_all(pool)
    .await?;
    let mut lanes = Vec::with_capacity(rows.len());
    for (key, title, status, session_id, cwd, goal, paused, last_activity_at, last_reason) in rows {
        let goal_contract = goal_view(pool, &key).await?;
        lanes.push(SupervisedLane {
            key,
            title,
            status,
            session_id: session_id.filter(|id| !id.is_empty()),
            cwd,
            goal,
            paused,
            last_activity_at,
            last_reason,
            goal_contract,
        });
    }
    Ok(lanes)
}

/// Local panes on the watch list (targets of the form `local:<session>`).
pub async fn watched_local_sessions(pool: &SqlitePool) -> Result<Vec<String>> {
    let targets: Vec<String> =
        sqlx::query_scalar("SELECT target FROM session_watches ORDER BY added_at")
            .fetch_all(pool)
            .await?;
    Ok(targets
        .into_iter()
        .filter_map(|target| target.strip_prefix("local:").map(str::to_owned))
        .collect())
}

/// True when `session_id` is the pane of a live lane a person paused.
pub async fn session_paused(pool: &SqlitePool, session_id: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM lanes JOIN lane_pauses ON lane_pauses.lane_key = lanes.key
         WHERE lanes.omo_thread_id = ? AND lane_pauses.resumed_at IS NULL
           AND lanes.status NOT IN {ENDED})"
    ))
    .bind(session_id)
    .fetch_one(pool)
    .await?)
}
