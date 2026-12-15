//! The one read of a lane's lifecycle: lane, goal contract, supervisor goal and the request
//! and dispatch that drove it. Callers decide from `lane.status`, never from a second
//! lifecycle state machine: a supervisor goal's terminal `run_state` is derived from the lane
//! (migration 0067), so a reader that needs to know whether the work is over reads
//! [`LaneView::ended`]. A missing linked row is fine: legacy lanes have no supervisor goal, and
//! a goal whose request or dispatch was pruned still has its lane and contract.
use serde::Serialize;
use sqlx::SqlitePool;

use super::state::{LaneStatus, UnknownLaneStatus};
use crate::error::{HubError, Result};
use crate::goals::contract::{self, Contract};
use crate::supervisor::{self, ChannelProvider, DispatchState, RunState, SupervisorGoal};

/// What the latest admitted request contributes to the view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneRequestView {
    pub id: i64,
    pub source_adapter: ChannelProvider,
    pub source_message_id: String,
    pub body: String,
    pub admitted_revision: i64,
    pub created_at: String,
}

/// What the latest dispatch contributes to the view. `in_flight` is the same predicate as
/// [`crate::supervisor::Dispatch::is_in_flight`]: a settled or superseded dispatch is history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneDispatchView {
    pub id: i64,
    pub goal_revision: i64,
    pub request_id: String,
    pub state: DispatchState,
    pub generation: i64,
    pub run_id: Option<String>,
    pub provider_session_id: Option<String>,
    pub in_flight: bool,
    pub created_at: String,
}

/// One lane and everything attached to it, read as one lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneView {
    pub key: String,
    pub title: String,
    pub status: LaneStatus,
    pub lead_session_key: String,
    pub cwd: String,
    pub session_key: String,
    /// The pane the legacy lane path drives, when one is attached.
    pub omo_thread_id: Option<String>,
    pub host_id: Option<String>,
    pub done_signals: String,
    pub claim_evidence: Option<String>,
    pub claim_at: Option<String>,
    pub claim_objection_until: Option<String>,
    pub close_intent_json: Option<String>,
    pub turns_run: i64,
    pub last_activity_at: String,
    pub created_at: String,
    pub updated_at: String,
    /// The lane's goal contract, when the lane has one.
    pub lane_goal: Option<Contract>,
    /// The supervisor goal, when the supervisor admitted this lane.
    pub supervisor_goal: Option<SupervisorGoal>,
    /// The latest admitted request of that goal.
    pub supervisor_request: Option<LaneRequestView>,
    /// The dispatch in flight, or the latest one when nothing is in flight.
    pub supervisor_dispatch: Option<LaneDispatchView>,
}

/// The lane statuses that end a lane, as an SQL list: the one SQL form of [`LaneView::ended`]
/// for a reader that filters open or ended work in a query (`l.status NOT IN {ENDED_SQL}`).
pub const ENDED_SQL: &str = "('verified_done','closed','failed')";

/// Whether `status` ends a lane: the single answer to "is this work over".
pub fn status_ended(status: LaneStatus) -> bool {
    matches!(
        status,
        LaneStatus::VerifiedDone | LaneStatus::Closed | LaneStatus::Failed
    )
}

impl LaneView {
    /// True only when the lane itself has ended. A goal's state never answers this.
    pub fn ended(&self) -> bool {
        status_ended(self.status)
    }

    /// The goal's run state, for a reader that needs the scheduling sub-state.
    pub fn run_state(&self) -> Option<RunState> {
        self.supervisor_goal.as_ref().map(|goal| goal.run_state)
    }
}

#[derive(sqlx::FromRow)]
struct LaneRow {
    key: String,
    title: String,
    status: String,
    lead_session_key: String,
    cwd: String,
    session_key: String,
    omo_thread_id: Option<String>,
    host_id: Option<String>,
    done_signals: String,
    claim_evidence: Option<String>,
    claim_at: Option<String>,
    claim_objection_until: Option<String>,
    close_intent_json: Option<String>,
    turns_run: i64,
    last_activity_at: String,
    created_at: String,
    updated_at: String,
}

const LANE_COLUMNS: &str =
    "key, title, status, lead_session_key, cwd, session_key, omo_thread_id, host_id,
     done_signals, claim_evidence, claim_at, claim_objection_until, close_intent_json,
     turns_run, last_activity_at, created_at, updated_at";

type RequestRow = (i64, String, String, String, i64, String);

type DispatchRow = (
    i64,
    i64,
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);

fn hub(error: impl std::fmt::Display) -> HubError {
    HubError::message(error.to_string())
}

async fn load_lane(pool: &SqlitePool, key: &str) -> Result<Option<LaneView>> {
    let sql = format!("SELECT {LANE_COLUMNS} FROM lanes WHERE key = ?");
    let row: Option<LaneRow> = sqlx::query_as(&sql).bind(key).fetch_optional(pool).await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let LaneRow {
        key,
        title,
        status,
        lead_session_key,
        cwd,
        session_key,
        omo_thread_id,
        host_id,
        done_signals,
        claim_evidence,
        claim_at,
        claim_objection_until,
        close_intent_json,
        turns_run,
        last_activity_at,
        created_at,
        updated_at,
    } = row;
    let status: LaneStatus = status.parse().map_err(|error: UnknownLaneStatus| {
        HubError::message(format!("lane {key} has an unknown status: {error}"))
    })?;

    let lane_goal = contract::contract_of(pool, &key).await.map_err(hub)?;
    let supervisor_goal = supervisor::goal_of_lane(pool, &key).await.map_err(hub)?;

    let (request, dispatch) = match &supervisor_goal {
        Some(goal) => {
            let request: Option<RequestRow> = sqlx::query_as(
                "SELECT id, source_adapter, source_message_id, body, admitted_revision, created_at
                   FROM supervisor_requests WHERE goal_id = ? ORDER BY id DESC LIMIT 1",
            )
            .bind(&goal.goal_id)
            .fetch_optional(pool)
            .await?;
            let request = match request {
                Some((
                    id,
                    source_adapter,
                    source_message_id,
                    body,
                    admitted_revision,
                    created_at,
                )) => {
                    let source_adapter = source_adapter
                        .parse::<ChannelProvider>()
                        .map_err(|error| hub(format!("request {id}: {error}")))?;
                    Some(LaneRequestView {
                        id,
                        source_adapter,
                        source_message_id,
                        body,
                        admitted_revision,
                        created_at,
                    })
                }
                None => None,
            };
            let dispatch: Option<DispatchRow> = sqlx::query_as(
                "SELECT id, goal_revision, request_id, state, generation, run_id,
                        provider_session_id, owner_resolved_at, created_at
                   FROM supervisor_dispatches WHERE goal_id = ?
                  ORDER BY (state IN ('claimed','accepted','started')
                            OR (state = 'uncertain' AND owner_resolved_at IS NULL)) DESC,
                           id DESC LIMIT 1",
            )
            .bind(&goal.goal_id)
            .fetch_optional(pool)
            .await?;
            let dispatch = match dispatch {
                Some((
                    id,
                    goal_revision,
                    request_id,
                    state,
                    generation,
                    run_id,
                    provider_session_id,
                    owner_resolved_at,
                    created_at,
                )) => {
                    let state = state
                        .parse::<DispatchState>()
                        .map_err(|error| hub(format!("dispatch {request_id}: {error}")))?;
                    let in_flight = match state {
                        DispatchState::Claimed
                        | DispatchState::Accepted
                        | DispatchState::Started => true,
                        DispatchState::Uncertain => owner_resolved_at.is_none(),
                        DispatchState::Ready
                        | DispatchState::Settled
                        | DispatchState::Superseded
                        | DispatchState::Released => false,
                    };
                    Some(LaneDispatchView {
                        id,
                        goal_revision,
                        request_id,
                        state,
                        generation,
                        run_id,
                        provider_session_id,
                        in_flight,
                        created_at,
                    })
                }
                None => None,
            };
            (request, dispatch)
        }
        None => (None, None),
    };

    Ok(Some(LaneView {
        key,
        title,
        status,
        lead_session_key,
        cwd,
        session_key,
        omo_thread_id: omo_thread_id.filter(|pane| !pane.is_empty()),
        host_id: host_id.filter(|host| !host.is_empty()),
        done_signals,
        claim_evidence,
        claim_at,
        claim_objection_until,
        close_intent_json,
        turns_run,
        last_activity_at,
        created_at,
        updated_at,
        lane_goal,
        supervisor_goal,
        supervisor_request: request,
        supervisor_dispatch: dispatch,
    }))
}

/// Whether the lane has ended, by its own status (the lifecycle authority). A lane that does not
/// exist has no open work either, so it reads as ended.
pub async fn lane_ended(pool: &SqlitePool, lane_key: &str) -> sqlx::Result<bool> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(lane_key)
        .fetch_optional(pool)
        .await?;
    Ok(status
        .and_then(|status| status.parse::<LaneStatus>().ok())
        .is_none_or(status_ended))
}

/// The authoritative lifecycle read by lane key. `None` when no such lane exists.
pub async fn view(pool: &SqlitePool, lane_key: &str) -> Result<Option<LaneView>> {
    load_lane(pool, lane_key).await
}

/// The authoritative lifecycle read by goal id. `None` when no such goal exists; the lane is
/// found through the goal's own `lane_key`, never a caller-supplied guess.
pub async fn view_by_goal(pool: &SqlitePool, goal_id: &str) -> Result<Option<LaneView>> {
    let Some(goal) = supervisor::goal_of(pool, goal_id).await.map_err(hub)? else {
        return Ok(None);
    };
    load_lane(pool, &goal.lane_key).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sql_ended_list_is_the_ended_predicate() {
        for status in LaneStatus::ALL {
            assert_eq!(
                ENDED_SQL.contains(&format!("'{}'", status.as_str())),
                status_ended(status),
                "{status:?}"
            );
        }
    }
    use crate::goals::contract::RequirementSpec;
    use crate::goals::types::GoalMode;
    use crate::supervisor::{
        admit_request, bind_project_host, create_project, ensure_identity, AdmitRequest,
        ExecutionKind, ExecutionTarget, DEFAULT_TURN_LIMIT,
    };

    const OWNER: &str = "slack:T1:U-owner";
    const HOST: &str = "host-a";

    async fn admitted_lane(pool: &SqlitePool) -> (String, String, String) {
        let identity = ensure_identity(pool, OWNER).await.unwrap();
        let project = create_project(
            pool,
            &identity.supervisor_id,
            "ferryx",
            "github.com/x/ferryx",
        )
        .await
        .unwrap();
        bind_project_host(
            pool,
            &project.project_id,
            HOST,
            "/home/owner/code/ferryx/.git",
        )
        .await
        .unwrap();
        let receipt = admit_request(
            pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            &AdmitRequest {
                supervisor_id: identity.supervisor_id.clone(),
                owner_principal: OWNER.into(),
                source_adapter: ChannelProvider::Slack,
                source_message_id: "D1/1.1".into(),
                body: "Create result.txt".into(),
                project_id: project.project_id.clone(),
                channel_binding_id: None,
                target: ExecutionTarget {
                    kind: ExecutionKind::Pty,
                    host_id: HOST.into(),
                },
                title: "Write result.txt".into(),
                cwd: "/home/owner/code/ferryx".into(),
                instruction: "Create result.txt containing READY.".into(),
                requirements: vec![RequirementSpec {
                    id: "r1".into(),
                    text: "result.txt contains READY".into(),
                    verifier: "verify.sh exits 0".into(),
                }],
                mode: GoalMode::Full,
                turn_limit: DEFAULT_TURN_LIMIT,
                operation_grant: Vec::new(),
            },
        )
        .await
        .unwrap()
        .receipt;
        (
            receipt.lane_key,
            receipt.goal_id,
            receipt.dispatch_request_id,
        )
    }

    #[tokio::test]
    async fn a_view_reads_the_lane_goal_request_and_dispatch_as_one_lifecycle() {
        let pool = crate::storage::memory().await.unwrap();
        let (lane_key, goal_id, request_id) = admitted_lane(&pool).await;

        let by_key = view(&pool, &lane_key).await.unwrap().unwrap();
        let by_goal = view_by_goal(&pool, &goal_id).await.unwrap().unwrap();
        assert_eq!(by_key, by_goal);
        assert_eq!(by_key.key, lane_key);
        assert_eq!(by_key.status, LaneStatus::Queued);
        assert!(!by_key.ended());
        assert_eq!(by_key.run_state(), Some(RunState::Ready));
        assert_eq!(by_key.lane_goal.as_ref().unwrap().revision, 1);
        let goal = by_key.supervisor_goal.as_ref().unwrap();
        assert_eq!(goal.goal_id, goal_id);
        assert_eq!(goal.run_state, RunState::Ready);
        let request = by_key.supervisor_request.as_ref().unwrap();
        assert_eq!(request.source_message_id, "D1/1.1");
        assert_eq!(request.source_adapter, ChannelProvider::Slack);
        assert_eq!(request.body, "Create result.txt");
        let dispatch = by_key.supervisor_dispatch.as_ref().unwrap();
        assert_eq!(dispatch.request_id, request_id);
        assert_eq!(dispatch.state, DispatchState::Ready);
        assert!(!dispatch.in_flight, "an unsent intent is not in flight");

        assert!(view(&pool, "no-such-lane").await.unwrap().is_none());
        assert!(view_by_goal(&pool, &uuid::Uuid::new_v4().to_string())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn the_view_prefers_the_dispatch_in_flight_over_history() {
        let pool = crate::storage::memory().await.unwrap();
        let (lane_key, _goal_id, first) = admitted_lane(&pool).await;
        let at = crate::storage::now_rfc3339();
        sqlx::query(
            "UPDATE supervisor_dispatches
                SET state = 'started', run_id = 'run-1', provider_session_id = 'session-1',
                    claimed_at = ?, started_at = ?, updated_at = ?
              WHERE request_id = ?",
        )
        .bind(&at)
        .bind(&at)
        .bind(&at)
        .bind(&first)
        .execute(&pool)
        .await
        .unwrap();
        let started = view(&pool, &lane_key).await.unwrap().unwrap();
        let dispatch = started.supervisor_dispatch.as_ref().unwrap();
        assert_eq!(dispatch.request_id, first);
        assert_eq!(dispatch.state, DispatchState::Started);
        assert!(dispatch.in_flight);

        // A later, settled dispatch is history: the started one stays the one in flight.
        sqlx::query(
            "INSERT INTO supervisor_dispatches(goal_id, goal_revision, ordinal, request_id,
                    generation, instruction, state, claimed_at, settled_at, run_id,
                    provider_session_id, created_at, updated_at)
             SELECT goal_id, goal_revision, ordinal + 1, 'second-request', generation,
                    instruction, 'settled', ?, ?, 'run-2', 'session-1', ?, ?
               FROM supervisor_dispatches WHERE request_id = ?",
        )
        .bind(&at)
        .bind(&at)
        .bind(&at)
        .bind(&at)
        .bind(&first)
        .execute(&pool)
        .await
        .unwrap();
        let still_started = view(&pool, &lane_key).await.unwrap().unwrap();
        assert_eq!(
            still_started
                .supervisor_dispatch
                .as_ref()
                .unwrap()
                .request_id,
            first
        );

        // With nothing in flight, the latest dispatch is read instead.
        sqlx::query("UPDATE supervisor_dispatches SET state = 'settled', settled_at = ? WHERE request_id = ?")
            .bind(&at)
            .bind(&first)
            .execute(&pool)
            .await
            .unwrap();
        let latest = view(&pool, &lane_key).await.unwrap().unwrap();
        let dispatch = latest.supervisor_dispatch.as_ref().unwrap();
        assert_eq!(dispatch.request_id, "second-request");
        assert!(!dispatch.in_flight);
    }
}
