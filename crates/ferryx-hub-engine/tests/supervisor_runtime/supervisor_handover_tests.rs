use sqlx::SqlitePool;

use ferryx_hub_engine::goals::contract::RequirementSpec;
use ferryx_hub_engine::goals::types::GoalMode;
use ferryx_hub_engine::supervisor::admission::OperationClass;
use ferryx_hub_engine::supervisor::handover::*;
use ferryx_hub_engine::supervisor::request::{handle, RequestContext};
use ferryx_hub_engine::supervisor::AdmitRequest;
use ferryx_hub_engine::supervisor::BoundSession;
use ferryx_hub_engine::supervisor::ChannelProvider;
use ferryx_hub_engine::supervisor::RunState;
use ferryx_hub_engine::supervisor::{
    bind_project_host, create_project, ensure_identity, execution_binding_of, goal_of,
    ExecutionKind, ExecutionTarget,
};

const OWNER: &str = "slack:T1:U-owner";
const HOST: &str = "host-a";
const HOST_B: &str = "host-b";
const REPO: &str = "/home/owner/code/ferryx";
const REPO_B: &str = "/home/owner/code/ferryx-b";
const PANE: &str = "pane-handed-over-1";
const BODY: &str = "The fetch cache is half wired; finish it and run the verifier.";

struct Fixture {
    pool: SqlitePool,
    supervisor_id: String,
    project_id: String,
}

async fn fixture() -> Fixture {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let identity = ensure_identity(&pool, OWNER).await.unwrap();
    let project = create_project(
        &pool,
        &identity.supervisor_id,
        "ferryx",
        "github.com/example/ferryx",
    )
    .await
    .unwrap();
    bind_project_host(&pool, &project.project_id, HOST, &format!("{REPO}/.git"))
        .await
        .unwrap();
    bind_project_host(
        &pool,
        &project.project_id,
        HOST_B,
        &format!("{REPO_B}/.git"),
    )
    .await
    .unwrap();
    Fixture {
        pool,
        supervisor_id: identity.supervisor_id,
        project_id: project.project_id,
    }
}

impl Fixture {
    fn request(&self, host_id: &str, session_id: &str) -> AdmitRequest {
        AdmitRequest {
            supervisor_id: self.supervisor_id.clone(),
            owner_principal: OWNER.into(),
            source_adapter: ferryx_hub_engine::chat::slack::PROVIDER,
            source_message_id: handover_source_id(host_id, session_id),
            body: BODY.into(),
            project_id: self.project_id.clone(),
            channel_binding_id: None,
            target: ExecutionTarget {
                kind: ExecutionKind::Pty,
                host_id: host_id.into(),
            },
            title: "Finish the fetch cache".into(),
            cwd: REPO.into(),
            instruction: "Finish the fetch cache and run the verifier.".into(),
            requirements: vec![RequirementSpec {
                id: "r1".into(),
                text: "the fetch cache is wired".into(),
                verifier: "cargo test -p ferryx-hub passes".into(),
            }],
            mode: GoalMode::Supervised,
            turn_limit: 5,
            operation_grant: vec![OperationClass::Edit],
        }
    }
}

fn session(host_id: &str, session_id: &str) -> BoundSession {
    BoundSession {
        host_id: host_id.into(),
        session_id: session_id.into(),
    }
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn handover_creates_one_running_goal_and_no_ready_dispatch() {
    let fx = fixture().await;
    let admission = handover(
        &fx.pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        fx.request(HOST, PANE),
        session(HOST, PANE),
        false,
        false,
    )
    .await
    .unwrap();
    assert!(!admission.duplicate);
    let goal = goal_of(&fx.pool, &admission.receipt.goal_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((goal.run_state, goal.revision), (RunState::Running, 1));
    let binding = execution_binding_of(&fx.pool, &goal.goal_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            binding.host_id.as_str(),
            binding.provider_session_id.as_deref(),
            binding.generation
        ),
        (HOST, Some(PANE), 1)
    );
    let states: Vec<String> =
        sqlx::query_scalar("SELECT state FROM supervisor_dispatches WHERE goal_id = ?")
            .bind(&goal.goal_id)
            .fetch_all(&fx.pool)
            .await
            .unwrap();
    assert_eq!(states, vec!["superseded".to_owned()]);
    assert_eq!(
        count(
            &fx.pool,
            "SELECT COUNT(*) FROM supervisor_dispatches WHERE state = 'ready'"
        )
        .await,
        0,
        "nothing is ever typed into the handed-over pane"
    );
    assert_eq!(
        count(&fx.pool, "SELECT COUNT(*) FROM supervisor_goals").await,
        1
    );
}

#[tokio::test]
async fn a_second_handover_is_a_replay() {
    let fx = fixture().await;
    let first = handover(
        &fx.pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        fx.request(HOST, PANE),
        session(HOST, PANE),
        false,
        false,
    )
    .await
    .unwrap();
    let again = handover(
        &fx.pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        fx.request(HOST, PANE),
        session(HOST, PANE),
        false,
        false,
    )
    .await
    .unwrap();
    assert!(again.duplicate);
    assert_eq!(again.receipt.goal_id, first.receipt.goal_id);
    assert_eq!(
        count(&fx.pool, "SELECT COUNT(*) FROM supervisor_goals").await,
        1
    );
}

#[tokio::test]
async fn a_shell_is_refused() {
    let fx = fixture().await;
    let message = handover(
        &fx.pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        fx.request(HOST, PANE),
        session(HOST, PANE),
        true,
        false,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(message.contains("shell"), "{message}");
    assert_eq!(
        count(&fx.pool, "SELECT COUNT(*) FROM supervisor_goals").await,
        0
    );
}

#[tokio::test]
async fn a_hub_dispatched_session_is_refused() {
    let fx = fixture().await;
    let message = handover(
        &fx.pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        fx.request(HOST, PANE),
        session(HOST, PANE),
        false,
        true,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(message.contains("already owns"), "{message}");
    assert_eq!(
        count(&fx.pool, "SELECT COUNT(*) FROM supervisor_goals").await,
        0
    );
}

#[tokio::test]
async fn a_cancelled_handover_is_not_recreated() {
    let fx = fixture().await;
    let admission = handover(
        &fx.pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        fx.request(HOST, PANE),
        session(HOST, PANE),
        false,
        false,
    )
    .await
    .unwrap();
    let goal = goal_of(&fx.pool, &admission.receipt.goal_id)
        .await
        .unwrap()
        .unwrap();
    let context = RequestContext {
        principal: OWNER.into(),
        adapter: ChannelProvider::DESKTOP,
        channel_binding_id: None,
        control: None,
        memory: None,
        runtime: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
    };
    handle(
        &fx.pool,
        &context,
        serde_json::json!({"requestId": "req-cancel", "goalId": goal.goal_id,
            "expectedRevision": goal.revision, "action": "cancel", "payload": {}}),
    )
    .await
    .unwrap();
    let message = handover(
        &fx.pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        fx.request(HOST, PANE),
        session(HOST, PANE),
        false,
        false,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(message.contains("cancelled"), "{message}");
    assert_eq!(
        count(&fx.pool, "SELECT COUNT(*) FROM supervisor_goals").await,
        1
    );
}

#[tokio::test]
async fn the_same_session_id_on_two_hosts_is_two_goals() {
    let fx = fixture().await;
    let first = handover(
        &fx.pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        fx.request(HOST, PANE),
        session(HOST, PANE),
        false,
        false,
    )
    .await
    .unwrap();
    let second = handover(
        &fx.pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        fx.request(HOST_B, PANE),
        session(HOST_B, PANE),
        false,
        false,
    )
    .await
    .unwrap();
    assert!(!second.duplicate);
    assert_ne!(second.receipt.goal_id, first.receipt.goal_id);
    assert_eq!(
        count(&fx.pool, "SELECT COUNT(*) FROM supervisor_goals").await,
        2
    );
    let other = execution_binding_of(&fx.pool, &second.receipt.goal_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (other.host_id.as_str(), other.provider_session_id.as_deref()),
        (HOST_B, Some(PANE))
    );
}

#[tokio::test]
async fn cancelling_a_handed_over_goal_leaves_the_owners_session_alone() {
    let fx = fixture().await;
    let admission = handover(
        &fx.pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        fx.request(HOST, PANE),
        session(HOST, PANE),
        false,
        false,
    )
    .await
    .unwrap();
    let goal_id = admission.receipt.goal_id;
    let revision = goal_of(&fx.pool, &goal_id).await.unwrap().unwrap().revision;
    let control =
        std::sync::Arc::new(ferryx_hub_engine::agent_control::RecordingControl::default());
    let context = RequestContext {
        principal: OWNER.into(),
        adapter: ChannelProvider::DESKTOP,
        channel_binding_id: None,
        control: Some(control.clone()),
        memory: None,
        runtime: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
    };
    let cancelled = handle(
        &fx.pool,
        &context,
        serde_json::json!({"requestId": "req-cancel", "goalId": goal_id,
            "expectedRevision": revision, "action": "cancel", "payload": {}}),
    )
    .await
    .unwrap();
    assert_eq!(cancelled["runState"], "cancelled");
    assert!(control.ops().is_empty(), "{:?}", control.ops());
}
