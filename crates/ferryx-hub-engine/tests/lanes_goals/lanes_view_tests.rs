use ferryx_hub_engine::lanes::state::LaneStatus;
use ferryx_hub_engine::lanes::view::*;
use ferryx_hub_engine::supervisor::DispatchState;
use ferryx_hub_engine::supervisor::RunState;
use sqlx::SqlitePool;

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
use ferryx_hub_core::storage::WriteTx;
use ferryx_hub_core::supervisor::delivery::Revocations;
use ferryx_hub_engine::goals::contract::RequirementSpec;
use ferryx_hub_engine::goals::types::GoalMode;
use ferryx_hub_engine::supervisor::{
    bind_project_host, create_project, ensure_identity, AdmitRequest, ExecutionKind,
    ExecutionTarget, DEFAULT_TURN_LIMIT,
};
use ferryx_hub_work::store::{self, Context, NewGoal};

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
    let request = AdmitRequest {
        supervisor_id: identity.supervisor_id.clone(),
        owner_principal: OWNER.into(),
        source_adapter: ferryx_hub_engine::chat::slack::PROVIDER,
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
    };
    let new = NewGoal {
        request: &request,
        goal_id: uuid::Uuid::new_v4(),
        source_message_id: &request.source_message_id,
        done_signals: "[]",
        session: None,
        observed: false,
        blocks: Vec::new(),
    };
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    let mut tx = pool.begin_write().await.unwrap();
    let (receipt, _) = store::admit_in(&mut tx, &context, &new).await.unwrap();
    tx.commit().await.unwrap();
    (
        receipt.lane_key,
        receipt.goal_id,
        receipt.dispatch_request_id,
    )
}

#[tokio::test]
async fn a_view_reads_the_lane_goal_request_and_dispatch_as_one_lifecycle() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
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
    assert_eq!(
        request.source_adapter,
        ferryx_hub_engine::chat::slack::PROVIDER
    );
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
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let (lane_key, _goal_id, first) = admitted_lane(&pool).await;
    let at = ferryx_hub_core::storage::now_rfc3339();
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
    sqlx::query(
        "UPDATE supervisor_dispatches SET state = 'settled', settled_at = ? WHERE request_id = ?",
    )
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
