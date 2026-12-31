//! Migration 0067: `lanes.status` is the one lifecycle authority. A supervisor goal may be
//! `completed` or `cancelled` only on a lane that already ended that way, so every terminal
//! transition settles the lane first in the same transaction, and the schema refuses a write
//! that would disagree (`lane_goal_state_mismatch`).
//!
//! `repair` runs migration 0067 itself over a fixture of mixed, disagreeing rows, the state an
//! upgraded hub finds: the repair keeps the lane's verdict and the triggers then hold.
use sqlx::SqlitePool;

use ferryx_hub::goals::contract::RequirementSpec;
use ferryx_hub::goals::types::GoalMode;
use ferryx_hub::lanes::state::{self, LaneStatus, GOAL_CONVERGED_REASON};
use ferryx_hub::supervisor::{
    admit_request, bind_project_host, create_project, ensure_identity, goal_of, transition_goal,
    AdmitRequest, ChannelProvider, ExecutionKind, ExecutionTarget, RunState, SupervisorError,
    DEFAULT_TURN_LIMIT,
};

const OWNER: &str = "slack:T1:U-owner";
const HOST: &str = "host-a";

const MISMATCH: &str = "lane_goal_state_mismatch";

async fn fixture() -> SqlitePool {
    ferryx_hub::storage::memory().await.unwrap()
}

/// One admitted goal: its lane is `queued`, its goal `ready`.
async fn admit(pool: &SqlitePool, message_id: &str) -> (String, String) {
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
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &AdmitRequest {
            supervisor_id: identity.supervisor_id.clone(),
            owner_principal: OWNER.into(),
            source_adapter: ferryx_hub::chat::slack::PROVIDER,
            source_message_id: message_id.into(),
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
    (receipt.goal_id, receipt.lane_key)
}

async fn lane_status(pool: &SqlitePool, lane_key: &str) -> LaneStatus {
    state::status_of(pool, lane_key).await.unwrap().unwrap()
}

async fn run_state(pool: &SqlitePool, goal_id: &str) -> RunState {
    goal_of(pool, goal_id).await.unwrap().unwrap().run_state
}

/// The goal straight to `verifying`, the state the completion path grades from. Not terminal, so
/// the schema has no say; the run itself is what the completion tests drive.
async fn to_verifying(pool: &SqlitePool, goal_id: &str) {
    sqlx::query("UPDATE supervisor_goals SET run_state = 'verifying' WHERE goal_id = ?")
        .bind(goal_id)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_disagreeing_goal_write_is_refused_by_the_trigger() {
    let pool = fixture().await;
    let (goal_id, lane_key) = admit(&pool, "m-1").await;
    assert_eq!(lane_status(&pool, &lane_key).await, LaneStatus::Queued);

    for terminal in ["completed", "cancelled"] {
        let refused = sqlx::query("UPDATE supervisor_goals SET run_state = ? WHERE goal_id = ?")
            .bind(terminal)
            .bind(&goal_id)
            .execute(&pool)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains(MISMATCH),
            "an open lane cannot hold a {terminal} goal: {refused}"
        );
    }
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Ready);
    assert_eq!(lane_status(&pool, &lane_key).await, LaneStatus::Queued);

    // The lane ends first, and the same write is then consistent.
    state::transition(
        &pool,
        &lane_key,
        LaneStatus::VerifiedDone,
        Some(GOAL_CONVERGED_REASON),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE supervisor_goals SET run_state = 'completed' WHERE goal_id = ?")
        .bind(&goal_id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Completed);

    // A closed lane is terminal for either verdict.
    let (other_goal, other_lane) = admit(&pool, "m-2").await;
    for next in [
        LaneStatus::Working,
        LaneStatus::DoneClaimed,
        LaneStatus::VerifiedDone,
    ] {
        state::transition(&pool, &other_lane, next, Some(GOAL_CONVERGED_REASON))
            .await
            .unwrap();
    }
    state::transition(&pool, &other_lane, LaneStatus::Closed, None)
        .await
        .unwrap();
    sqlx::query("UPDATE supervisor_goals SET run_state = 'cancelled' WHERE goal_id = ?")
        .bind(&other_goal)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(run_state(&pool, &other_goal).await, RunState::Cancelled);
}

#[tokio::test]
async fn a_terminal_goal_transition_settles_lane_and_goal_together() {
    let pool = fixture().await;

    // completed: the lane is verified done in the same transaction as the goal.
    let (goal_id, lane_key) = admit(&pool, "m-1").await;
    to_verifying(&pool, &goal_id).await;
    let completed = transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal_id,
        1,
        RunState::Verifying,
        RunState::Completed,
        Some("verified"),
    )
    .await
    .unwrap();
    assert_eq!(completed.run_state, RunState::Completed);
    assert_eq!(
        lane_status(&pool, &lane_key).await,
        LaneStatus::VerifiedDone
    );
    let history: Vec<(Option<String>, String, Option<String>)> = sqlx::query_as(
        "SELECT from_status, to_status, reason FROM lane_history WHERE lane_key = ? ORDER BY id",
    )
    .bind(&lane_key)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        history,
        vec![(
            Some("queued".to_owned()),
            "verified_done".to_owned(),
            Some(GOAL_CONVERGED_REASON.to_owned())
        )],
        "the lane move is recorded once, by the goal's own settle"
    );

    // cancelled: an owner stop ends the lane, and the goal follows it.
    let (stopped_goal, stopped_lane) = admit(&pool, "m-2").await;
    let cancelled = transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &stopped_goal,
        1,
        RunState::Ready,
        RunState::Cancelled,
        Some("owner cancelled"),
    )
    .await
    .unwrap();
    assert_eq!(cancelled.run_state, RunState::Cancelled);
    assert_eq!(lane_status(&pool, &stopped_lane).await, LaneStatus::Failed);

    // The lane is the authority: when it cannot reach the status the goal needs, nothing is
    // written for either of them.
    let (blocked_goal, blocked_lane) = admit(&pool, "m-3").await;
    to_verifying(&pool, &blocked_goal).await;
    state::transition(&pool, &blocked_lane, LaneStatus::Failed, None)
        .await
        .unwrap();
    let refused = transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &blocked_goal,
        1,
        RunState::Verifying,
        RunState::Completed,
        Some("verified"),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(refused, SupervisorError::Invalid(_)),
        "a failed lane cannot hold a completed goal: {refused}"
    );
    assert_eq!(run_state(&pool, &blocked_goal).await, RunState::Verifying);
    assert_eq!(lane_status(&pool, &blocked_lane).await, LaneStatus::Failed);
}

/// Every migration before the lifecycle authority, over one in-memory connection.
/// The cut-over drops the triggers 0067 replaces, so the replay stops before it.
const WORK_CORE_MIGRATION: i64 = 980;

async fn pre_0067_pool() -> SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    for migration in ferryx_hub::storage::migrator()
        .iter()
        .filter(|migration| migration.version != 67 && migration.version < WORK_CORE_MIGRATION)
    {
        sqlx::raw_sql(&migration.sql).execute(&pool).await.unwrap();
    }
    pool
}

async fn insert_lane(pool: &SqlitePool, key: &str, status: &str) {
    sqlx::query(
        "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals,
                last_activity_at)
         VALUES(?,?,?,?,?,?,?,?)",
    )
    .bind(key)
    .bind(key)
    .bind("lead")
    .bind("/tmp/work")
    .bind("lead")
    .bind(status)
    .bind("file marker")
    .bind("2026-11-29T00:00:00Z")
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO lane_goal(lane_key, updated_at) VALUES(?,?)")
        .bind(key)
        .bind("2026-11-29T00:00:00Z")
        .execute(pool)
        .await
        .unwrap();
}

async fn insert_goal(
    pool: &SqlitePool,
    supervisor_id: &str,
    project_id: &str,
    lane_key: &str,
    run_state: &str,
) -> String {
    let goal_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key,
                owner_principal, run_state, revision, operation_grant, created_at, updated_at)
         VALUES(?,?,?,?,?,?,1,'[]',?,?)",
    )
    .bind(&goal_id)
    .bind(supervisor_id)
    .bind(project_id)
    .bind(lane_key)
    .bind(OWNER)
    .bind(run_state)
    .bind("2026-11-29T00:00:00Z")
    .bind("2026-11-29T00:00:00Z")
    .execute(pool)
    .await
    .unwrap();
    goal_id
}

async fn status_of_lane(pool: &SqlitePool, key: &str) -> String {
    sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(key)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn state_of_goal(pool: &SqlitePool, goal_id: &str) -> String {
    sqlx::query_scalar("SELECT run_state FROM supervisor_goals WHERE goal_id = ?")
        .bind(goal_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn migration_0067_repairs_disagreeing_rows_in_favour_of_the_lane() {
    let pool = pre_0067_pool().await;
    let identity = ensure_identity(&pool, OWNER).await.unwrap();
    let project = create_project(
        &pool,
        &identity.supervisor_id,
        "ferryx",
        "github.com/x/ferryx",
    )
    .await
    .unwrap();
    let supervisor_id = identity.supervisor_id.clone();
    let project_id = project.project_id.clone();

    // An open lane whose goal already completed; an open lane whose goal was cancelled.
    insert_lane(&pool, "lane-a", "working").await;
    let goal_a = insert_goal(&pool, &supervisor_id, &project_id, "lane-a", "completed").await;
    insert_lane(&pool, "lane-b", "blocked").await;
    let goal_b = insert_goal(&pool, &supervisor_id, &project_id, "lane-b", "cancelled").await;
    // A lane that ended done whose goal says cancelled, and a failed lane whose goal says
    // completed: the goal's wording loses.
    insert_lane(&pool, "lane-c", "verified_done").await;
    let goal_c = insert_goal(&pool, &supervisor_id, &project_id, "lane-c", "cancelled").await;
    insert_lane(&pool, "lane-d", "failed").await;
    let goal_d = insert_goal(&pool, &supervisor_id, &project_id, "lane-d", "completed").await;
    // Consistent rows stay exactly as they are.
    insert_lane(&pool, "lane-e", "closed").await;
    let goal_e = insert_goal(&pool, &supervisor_id, &project_id, "lane-e", "cancelled").await;
    insert_lane(&pool, "lane-f", "verified_done").await;
    let goal_f = insert_goal(&pool, &supervisor_id, &project_id, "lane-f", "running").await;

    sqlx::raw_sql(include_str!(
        "../../../ferryx-hub-core/migrations/0067_lane_lifecycle_authority.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();

    assert_eq!(status_of_lane(&pool, "lane-a").await, "verified_done");
    assert_eq!(state_of_goal(&pool, &goal_a).await, "completed");
    assert_eq!(status_of_lane(&pool, "lane-b").await, "failed");
    assert_eq!(state_of_goal(&pool, &goal_b).await, "cancelled");
    assert_eq!(status_of_lane(&pool, "lane-c").await, "verified_done");
    assert_eq!(state_of_goal(&pool, &goal_c).await, "completed");
    assert_eq!(status_of_lane(&pool, "lane-d").await, "failed");
    assert_eq!(state_of_goal(&pool, &goal_d).await, "cancelled");
    assert_eq!(status_of_lane(&pool, "lane-e").await, "closed");
    assert_eq!(state_of_goal(&pool, &goal_e).await, "cancelled");
    // An open goal on an ended lane is left to the owner, not rewritten.
    assert_eq!(status_of_lane(&pool, "lane-f").await, "verified_done");
    assert_eq!(state_of_goal(&pool, &goal_f).await, "running");

    let repaired: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT lane_key, from_status, to_status FROM lane_history ORDER BY lane_key",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        repaired,
        vec![
            (
                "lane-a".to_owned(),
                "working".to_owned(),
                "verified_done".to_owned()
            ),
            (
                "lane-b".to_owned(),
                "blocked".to_owned(),
                "failed".to_owned()
            ),
        ],
        "every repaired lane records the move it took"
    );

    let triggers: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'
          AND name LIKE 'trg_supervisor_goal_lifecycle%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(triggers, 2, "both lifecycle triggers are installed");

    // And the repaired database now refuses a new disagreement.
    insert_lane(&pool, "lane-g", "working").await;
    let goal_g = insert_goal(&pool, &supervisor_id, &project_id, "lane-g", "running").await;
    let refused =
        sqlx::query("UPDATE supervisor_goals SET run_state = 'completed' WHERE goal_id = ?")
            .bind(&goal_g)
            .execute(&pool)
            .await
            .unwrap_err();
    assert!(refused.to_string().contains(MISMATCH), "{refused}");
}
