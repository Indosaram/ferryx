use std::sync::Arc;

use chrono::Utc;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use ferryx_hub_engine::supervisor::admission::{
    submit_turn_plan, submit_turn_work, ActorContext, AdmissionError, AdmittedWork, OperationClass,
    OwnerChoices, SubmitOutcome, SubmitWork, TurnSubmit,
};
use ferryx_hub_engine::supervisor::orchestration::PlanPart;
use ferryx_hub_engine::supervisor::plan_parts::{parse_parts, parts_of, PlanRefusal};
use ferryx_hub_engine::supervisor::request::cancel_goal;
use ferryx_hub_engine::supervisor::wakes::{StateHandler, WakeScheduler};
use ferryx_hub_engine::supervisor::{
    bind_project_host, create_project, ensure_identity, goal_of, ready_dispatches, transition_goal,
    ChannelProvider, RunState, SupervisorRuntime,
};

const OWNER: &str = "slack:T1:U-owner";
const BODY: &str = "Fix the parser, the docs and the icon.";

async fn owner_pool() -> SqlitePool {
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
    bind_project_host(
        &pool,
        &project.project_id,
        "host-a",
        "/home/owner/ferryx/.git",
    )
    .await
    .unwrap();
    pool
}

fn actor(message_id: &str) -> ActorContext {
    ActorContext {
        principal: OWNER.into(),
        source_adapter: ferryx_hub_engine::chat::slack::PROVIDER,
        source_message_id: message_id.into(),
        source_body: BODY.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    }
}

fn work(title: &str) -> SubmitWork {
    SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: title.into(),
        instruction: title.into(),
        requirements: vec![ferryx_hub_engine::goals::contract::RequirementSpec {
            id: "r1".into(),
            text: title.into(),
            verifier: "verify.sh exits 0".into(),
        }],
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    }
}

fn part(key: &str, after: &[&str]) -> PlanPart {
    PlanPart {
        key: key.into(),
        title: format!("Do {key}"),
        requirements: vec![format!("{key} done | check: command [\"cargo\",\"test\"]")],
        checks: Vec::new(),
        after: after.iter().map(|key| (*key).to_owned()).collect(),
        write_scope: vec![format!("src/{key}")],
        harness: None,
        account: None,
    }
}

fn admitted(outcome: SubmitOutcome) -> AdmittedWork {
    match outcome {
        SubmitOutcome::Admitted(work) => *work,
        other => panic!("expected an admitted goal, got {other:?}"),
    }
}

async fn plan(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    message: &str,
    parts: &[PlanPart],
) -> Result<SubmitOutcome, AdmissionError> {
    submit_turn_plan(
        pool,
        rt,
        &actor(message),
        &work("Ship the three fixes"),
        parts,
        TurnSubmit::default(),
    )
    .await
}

async fn count(pool: &SqlitePool, table: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn state(pool: &SqlitePool, goal_id: &str) -> RunState {
    goal_of(pool, goal_id).await.unwrap().unwrap().run_state
}

#[tokio::test]
async fn every_refusal_names_its_reason_and_stores_nothing() {
    let pool = owner_pool().await;
    let rt = SupervisorRuntime::of_test_thread();
    let mut unchecked = part("a", &[]);
    unchecked.requirements = vec!["a is nice".into()];
    let mut outside = part("a", &[]);
    outside.write_scope = vec!["../elsewhere".into()];
    let mut account_only = part("a", &[]);
    account_only.account = Some("work".into());
    let cases: [(Vec<PlanPart>, &str); 8] = [
        (Vec::new(), "PLAN_EMPTY"),
        (vec![part("a", &[]), part("a", &[])], "PLAN_DUPLICATE_KEY"),
        (vec![part("a", &["ghost"])], "PLAN_UNKNOWN_DEPENDENCY"),
        (
            vec![part("a", &["b"]), part("b", &["a"])],
            "PLAN_DEPENDENCY_CYCLE",
        ),
        (vec![part("a", &["a"])], "PLAN_DEPENDENCY_CYCLE"),
        (vec![unchecked], "PLAN_CHECK_INVALID"),
        (vec![outside], "PLAN_SCOPE_EXCEEDED"),
        (vec![account_only], "PLAN_INVALID_PART"),
    ];
    for (parts, code) in cases {
        let error = plan(&pool, &rt, "m-1", &parts).await.unwrap_err();
        assert_eq!(error.code(), code, "{error}");
    }
    let mut read_only = work("Inspect");
    read_only.operations = Vec::new();
    let error = submit_turn_plan(
        &pool,
        &rt,
        &actor("m-1"),
        &read_only,
        &[part("a", &[])],
        TurnSubmit::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "PLAN_SCOPE_EXCEEDED", "{error}");
    for table in ["supervisor_goals", "supervisor_requests", "lanes"] {
        assert_eq!(count(&pool, table).await, 0, "{table}");
    }
}

#[test]
fn a_part_with_parts_is_nested() {
    let nested: Vec<Value> = vec![json!({"key": "a", "title": "A", "requirements": [],
        "parts": [{"key": "b"}]})];
    assert_eq!(
        parse_parts(&nested).unwrap_err(),
        PlanRefusal::Nested { key: "a".into() }
    );
}

#[tokio::test]
async fn one_message_admits_three_independent_tasks_once_each() {
    let pool = owner_pool().await;
    let rt = SupervisorRuntime::of_test_thread();
    let mut goals: Vec<String> = Vec::new();
    for title in ["Fix the parser", "Fix the docs", "Fix the icon"] {
        let outcome = submit_turn_work(
            &pool,
            &rt,
            &actor("m-1"),
            &work(title),
            TurnSubmit {
                admitted: &goals,
                ..TurnSubmit::default()
            },
        )
        .await
        .unwrap();
        let outcome = admitted(outcome);
        assert!(!outcome.duplicate);
        goals.push(outcome.receipt.goal_id);
    }
    assert_eq!(count(&pool, "supervisor_goals").await, 3);

    let repeated = submit_turn_work(
        &pool,
        &rt,
        &actor("m-1"),
        &work("Fix the docs"),
        TurnSubmit {
            admitted: &goals,
            ..TurnSubmit::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(admitted(repeated).receipt.goal_id, goals[1]);

    // A redelivered message has admitted nothing yet, and its proposal may be worded anew.
    let redelivered = submit_turn_work(
        &pool,
        &rt,
        &actor("m-1"),
        &work("Repair the parser"),
        TurnSubmit::default(),
    )
    .await
    .unwrap();
    assert_eq!(admitted(redelivered).receipt.goal_id, goals[0]);
    assert_eq!(count(&pool, "supervisor_goals").await, 3);
}

#[tokio::test]
async fn parts_wait_for_their_dependencies_and_the_parent_for_all_after_a_restart() {
    let pool = owner_pool().await;
    let rt = SupervisorRuntime::of_test_thread();
    let parts = [part("a", &[]), part("b", &["a"])];
    let parent = admitted(plan(&pool, &rt, "m-1", &parts).await.unwrap());
    let parent_id = parent.receipt.goal_id.clone();
    assert_eq!(parent.run_state, RunState::WaitingChildren);
    let stored = parts_of(&pool, &parent_id).await.unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].run_state, RunState::Ready);
    assert_eq!(stored[1].run_state, RunState::WaitingChildren);
    assert_eq!(stored[1].after, vec!["a".to_owned()]);
    let ready = ready_dispatches(&pool, 10).await.unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].goal_id, stored[0].goal_id);

    let rt: Arc<SupervisorRuntime> = SupervisorRuntime::new();
    let replay = admitted(plan(&pool, &rt, "m-1", &parts).await.unwrap());
    assert!(replay.duplicate);
    assert_eq!(replay.receipt.goal_id, parent_id);
    assert_eq!(count(&pool, "supervisor_goals").await, 3);

    let scheduler = WakeScheduler::new(
        pool.clone(),
        Arc::clone(&rt),
        Arc::new(StateHandler::new(pool.clone(), Arc::clone(&rt))),
    );
    for (index, part) in stored.iter().enumerate() {
        sqlx::query("UPDATE supervisor_goals SET run_state = 'verifying' WHERE goal_id = ?")
            .bind(&part.goal_id)
            .execute(&pool)
            .await
            .unwrap();
        let goal = goal_of(&pool, &part.goal_id).await.unwrap().unwrap();
        transition_goal(
            &pool,
            &rt,
            &part.goal_id,
            goal.revision,
            RunState::Verifying,
            RunState::Completed,
            Some("verified"),
        )
        .await
        .unwrap();
        scheduler.tick(Utc::now()).await.unwrap();
        if index == 0 {
            assert_eq!(state(&pool, &stored[1].goal_id).await, RunState::Ready);
            assert_eq!(state(&pool, &parent_id).await, RunState::WaitingChildren);
        }
    }
    assert_eq!(state(&pool, &parent_id).await, RunState::Ready);
}

#[tokio::test]
async fn unpushed_work_only_counts_against_a_goal_that_may_push() {
    use ferryx_hub_engine::lanes::settle_worktree::within_grant;
    let pool = owner_pool().await;
    let rt = SupervisorRuntime::of_test_thread();
    let parent = admitted(plan(&pool, &rt, "m-1", &[part("a", &[])]).await.unwrap());
    let goal = goal_of(&pool, &parent.receipt.goal_id)
        .await
        .unwrap()
        .unwrap();
    let reasons = || vec!["uncommitted a.txt".to_owned(), "unpushed /w".to_owned()];
    for (grant, left) in [(r#"["commit"]"#, 1), (r#"["commit","push"]"#, 2)] {
        sqlx::query("UPDATE supervisor_goals SET operation_grant = ? WHERE goal_id = ?")
            .bind(grant)
            .bind(&goal.goal_id)
            .execute(&pool)
            .await
            .unwrap();
        let kept = within_grant(&pool, &goal.lane_key, reasons())
            .await
            .unwrap();
        assert_eq!(kept.len(), left, "{grant}: {kept:?}");
    }
}

#[tokio::test]
async fn a_part_settles_without_the_objection_window_of_its_parent() {
    use ferryx_hub_engine::lanes::settle::{
        claim_done, ClaimRequest, SettleTarget, OBJECTION_WINDOW_SECS,
    };
    let pool = owner_pool().await;
    let rt = SupervisorRuntime::of_test_thread();
    let parent = admitted(plan(&pool, &rt, "m-1", &[part("a", &[])]).await.unwrap());
    let child = parts_of(&pool, &parent.receipt.goal_id).await.unwrap()[0]
        .goal_id
        .clone();
    let now = chrono::Utc::now();
    for (goal_id, window) in [
        (child, 0),
        (parent.receipt.goal_id.clone(), OBJECTION_WINDOW_SECS),
    ] {
        let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
        ferryx_hub_engine::lanes::state::transition(
            &pool,
            &goal.lane_key,
            ferryx_hub_engine::lanes::state::LaneStatus::Working,
            None,
        )
        .await
        .unwrap();
        let request = ClaimRequest {
            target: SettleTarget {
                key: &goal.lane_key,
                cwd: "/tmp",
            },
            evidence: "done",
            advisory: None,
        };
        let claim = claim_done(&pool, &rt, request, now).await.unwrap();
        assert_eq!((claim.close_at - now).num_seconds(), window);
    }
}

#[tokio::test]
async fn cancelling_a_parent_cancels_its_parts() {
    let pool = owner_pool().await;
    let rt = SupervisorRuntime::of_test_thread();
    let parts = [part("a", &[]), part("b", &[])];
    let parent = admitted(plan(&pool, &rt, "m-1", &parts).await.unwrap());
    let goal = goal_of(&pool, &parent.receipt.goal_id)
        .await
        .unwrap()
        .unwrap();
    cancel_goal(&pool, &rt, &goal, goal.revision, "owner cancelled", None)
        .await
        .unwrap();
    assert_eq!(state(&pool, &goal.goal_id).await, RunState::Cancelled);
    for part in parts_of(&pool, &goal.goal_id).await.unwrap() {
        assert_eq!(part.run_state, RunState::Cancelled, "{}", part.key);
    }
}
