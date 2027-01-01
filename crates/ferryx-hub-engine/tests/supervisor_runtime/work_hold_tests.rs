//! A held claim stops nothing else, a refusal never leaves its window open, and a finding
//! reaches the worker or the owner.

use std::sync::Arc;
use std::time::Duration;

use ferryx_hub_engine::lanes::pause::pause;
use ferryx_hub_engine::lanes::settle_driver::DueDriver;
use ferryx_hub_supervisor::supervisor::completion::{hold_publish, CompletionDriver, Verification};
use ferryx_hub_supervisor::supervisor::settlement::{
    complete_claim, reject_claim, ClaimClose, Claimed,
};
use ferryx_hub_supervisor::supervisor::wakes::{StateHandler, WakeScheduler};
use ferryx_hub_supervisor::supervisor::{
    goal_of, wakes::add_dependency, SupervisorRuntime, WaitTarget,
};
use ferryx_hub_work::{BlockKind, Command, Phase};
use sqlx::SqlitePool;

use crate::work_route_support::{
    admit_bound, admit_checked, apply, database, load, run_to_checking,
};
use crate::work_verdict_tests::{checked_goal, open_lane, pass, worktree, CHECK};

async fn claimed(pool: &SqlitePool, rt: &SupervisorRuntime, n: u64, cwd: &str) -> (String, String) {
    let (goal, work) = checked_goal(pool, rt, n, cwd).await;
    let outcome = pass(pool, rt, &goal, work.request_revision, cwd).await;
    assert!(matches!(outcome, Claimed::Open { .. }), "{outcome:?}");
    let lane = open_lane(pool, &goal).await;
    (goal, lane)
}

fn idle_driver(pool: &SqlitePool, rt: &Arc<SupervisorRuntime>) -> CompletionDriver {
    let judge = Arc::new(ferryx_hub_engine::judge::Judge::from_config(
        Default::default(),
    ));
    CompletionDriver::new(pool.clone(), Arc::clone(rt), judge, Arc::new(Idle), "local")
}

struct Idle;

#[async_trait::async_trait]
impl ferryx_hub_core::agent_control::AgentControl for Idle {
    async fn execute(
        &self,
        _host: Option<&str>,
        _op: ferryx_hub_core::agent_control::AgentOp,
    ) -> ferryx_hub_core::error::Result<serde_json::Value> {
        Ok(serde_json::json!({ "session": { "state": "idle" } }))
    }
}

async fn next_instruction(pool: &SqlitePool, goal: &str) -> String {
    sqlx::query_scalar(
        "SELECT instruction FROM supervisor_dispatches
          WHERE goal_id = ? AND state = 'ready' ORDER BY id DESC LIMIT 1",
    )
    .bind(goal)
    .fetch_one(pool)
    .await
    .expect("queued instruction")
}

fn kinds(work: &ferryx_hub_work::Work) -> Vec<BlockKind> {
    work.blocks.iter().map(|block| block.kind).collect()
}

#[tokio::test]
async fn a_held_claim_does_not_stop_another_lanes_settlement() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let (held, _) = claimed(&pool, &rt, 1, &cwd).await;
    let (free, _) = claimed(&pool, &rt, 2, &cwd).await;
    let pause = Command::Pause {
        revision: load(&pool, &held).await.revision,
    };
    apply(&pool, &rt, &held, pause).await;

    let mut driver = DueDriver::new(pool.clone(), Arc::clone(&rt), None);
    driver.clock = Arc::new(|| chrono::Utc::now() + chrono::Duration::minutes(10));
    let settled = Arc::clone(&driver.settled);
    let wake = rt.due_signal();
    let running = tokio::spawn(driver.run(Arc::clone(&wake)));
    let next = || async {
        tokio::time::timeout(Duration::from_secs(20), settled.notified())
            .await
            .expect("a settlement pass")
    };

    next().await;
    assert_eq!(load(&pool, &free).await.phase, Phase::Done);
    let waiting = load(&pool, &held).await;
    assert_eq!(waiting.phase, Phase::Checking);
    assert!(
        waiting.has_block(BlockKind::ObjectionWindow),
        "{:?}",
        waiting.blocks
    );

    let resume = Command::Resume {
        revision: waiting.revision,
    };
    apply(&pool, &rt, &held, resume).await;
    wake.notify_one();
    next().await;
    assert_eq!(load(&pool, &held).await.phase, Phase::Done);
    running.abort();
}

#[tokio::test]
async fn a_refusal_that_holds_the_goal_closes_its_window() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let (goal, lane) = claimed(&pool, &rt, 1, &cwd).await;
    sqlx::query("UPDATE lane_goal SET mode = 'supervised' WHERE lane_key = ?")
        .bind(&lane)
        .execute(&pool)
        .await
        .expect("mode");

    reject_claim(&pool, &rt, &lane, &["the docs are missing".to_owned()])
        .await
        .expect("rejected");

    assert_eq!(kinds(&load(&pool, &goal).await), [BlockKind::OwnerDecision]);
}

#[tokio::test]
async fn the_spent_rework_budget_keeps_the_finding_for_the_retry() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let (goal, lane) = claimed(&pool, &rt, 1, &cwd).await;
    for finding in ["first finding", "second finding"] {
        reject_claim(&pool, &rt, &lane, &[finding.to_owned()])
            .await
            .expect("rejected");
        let work = run_to_checking(&pool, &rt, &goal).await;
        pass(&pool, &rt, &goal, work.request_revision, &cwd).await;
    }

    reject_claim(&pool, &rt, &lane, &["third finding".to_owned()])
        .await
        .expect("rejected");

    let held = load(&pool, &goal).await;
    assert_eq!(kinds(&held), [BlockKind::LimitReached]);
    let retry = Command::Retry {
        revision: held.revision,
        grant_present: false,
    };
    apply(&pool, &rt, &goal, retry).await;
    let instruction = next_instruction(&pool, &goal).await;
    assert!(instruction.contains("third finding"), "{instruction}");
}

#[tokio::test]
async fn a_question_found_while_checking_is_answered_by_a_correction_alone() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let (goal, _) = checked_goal(&pool, &rt, 1, &cwd).await;
    sqlx::query(
        "INSERT INTO lane_reports(lane_key, run, kind, text, new_items, reporter, created_at_ms)
         VALUES(?,1,'waiting','which token?',0,'worker',?)",
    )
    .bind(open_lane(&pool, &goal).await)
    .bind(chrono::Utc::now().timestamp_millis())
    .execute(&pool)
    .await
    .expect("question");

    idle_driver(&pool, &rt).verify(&goal).await.expect("held");

    let asked = load(&pool, &goal).await;
    assert_eq!(kinds(&asked), [BlockKind::WorkerQuestion]);
    let answer = Command::Correct {
        revision: asked.revision,
        text: "the staging one".to_owned(),
    };
    apply(&pool, &rt, &goal, answer).await;
    let answered = load(&pool, &goal).await;
    assert_eq!(answered.phase, Phase::Queued);
    assert!(answered.blocks.is_empty(), "{:?}", answered.blocks);
}

#[tokio::test]
async fn a_window_without_a_readable_claim_ends_in_a_corrective_run() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let (goal, lane) = claimed(&pool, &rt, 1, &cwd).await;
    sqlx::query("UPDATE lanes SET goal_claim_json = 'unreadable' WHERE key = ?")
        .bind(&lane)
        .execute(&pool)
        .await
        .expect("record");

    let closed = complete_claim(&pool, &rt, &lane, chrono::Utc::now())
        .await
        .expect("closed");
    let ClaimClose::Stale(reason) = closed else {
        panic!("{closed:?}");
    };
    reject_claim(&pool, &rt, &lane, &[reason])
        .await
        .expect("rejected");

    let queued = load(&pool, &goal).await;
    assert_eq!(queued.phase, Phase::Queued);
    assert!(!queued.has_block(BlockKind::ObjectionWindow));
}

#[tokio::test]
async fn a_rejection_without_an_open_window_changes_nothing() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let (goal, lane) = claimed(&pool, &rt, 1, &cwd).await;
    reject_claim(&pool, &rt, &lane, &["once".to_owned()])
        .await
        .expect("rejected");
    let checking = run_to_checking(&pool, &rt, &goal).await;

    let again = reject_claim(&pool, &rt, &lane, &["once".to_owned()])
        .await
        .expect("read");

    assert_eq!(again, None);
    assert_eq!(load(&pool, &goal).await, checking);
}

#[tokio::test]
async fn an_old_finished_report_does_not_end_a_handed_over_run() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let goal = admit_bound(&pool, &rt, 1, &cwd, CHECK, Some("pane-old")).await;
    sqlx::query(
        "INSERT INTO lane_reports(lane_key, run, kind, text, new_items, reporter, created_at_ms)
         VALUES(?,1,'finished','long ago',0,'worker',1)",
    )
    .bind(open_lane(&pool, &goal).await)
    .execute(&pool)
    .await
    .expect("report");

    WakeScheduler::new(
        pool.clone(),
        Arc::clone(&rt),
        Arc::new(StateHandler::new(pool.clone(), Arc::clone(&rt))),
    )
    .tick(chrono::Utc::now())
    .await
    .expect("tick");

    assert_eq!(load(&pool, &goal).await.phase, Phase::Running);
}

#[tokio::test]
async fn a_check_that_cannot_run_past_its_deadline_goes_to_the_owner() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let (goal, _) = checked_goal(&pool, &rt, 1, &cwd).await;
    for sql in [
        "DELETE FROM supervisor_execution_bindings WHERE goal_id = ?",
        "UPDATE supervisor_goals SET phase_deadline_ms = 1 WHERE goal_id = ?",
    ] {
        sqlx::query(sql)
            .bind(&goal)
            .execute(&pool)
            .await
            .expect(sql);
    }

    idle_driver(&pool, &rt).verify(&goal).await.expect("held");

    assert_eq!(kinds(&load(&pool, &goal).await), [BlockKind::OwnerDecision]);
}

#[tokio::test]
async fn a_paused_lane_takes_no_claim() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let (goal, work) = checked_goal(&pool, &rt, 1, &cwd).await;
    let lane = open_lane(&pool, &goal).await;
    assert!(pause(&pool, &rt, &lane, "owner").await.expect("paused"));

    let skipped = pass(&pool, &rt, &goal, work.request_revision, &cwd).await;
    let verified = idle_driver(&pool, &rt)
        .verify(&goal)
        .await
        .expect("verified");

    assert!(matches!(skipped, Claimed::Skipped(_)), "{skipped:?}");
    assert_eq!(
        verified,
        Verification::Skipped {
            code: "paused".to_owned()
        }
    );
    let paused = load(&pool, &goal).await;
    assert_eq!(paused.phase, Phase::Checking);
    assert!(
        paused.has_block(BlockKind::OwnerPause),
        "{:?}",
        paused.blocks
    );
    assert!(paused.evidence.is_none());
}

#[tokio::test]
async fn a_rerun_recorded_fixed_leaves_no_publish_hold() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let (goal, work) = checked_goal(&pool, &rt, 1, &cwd).await;
    sqlx::query(
        "INSERT INTO cron_problems(id, job_id, summary, created_at, status, lane_key)
         VALUES('1', 'daily-publish', 'failed', 'now', 'fixed', ?)",
    )
    .bind(open_lane(&pool, &goal).await)
    .execute(&pool)
    .await
    .expect("problem");
    let supervised = goal_of(&pool, &goal).await.expect("read").expect("goal");

    let held = hold_publish(
        &pool,
        &rt,
        &supervised,
        work.request_revision,
        "read before the rerun was recorded".to_owned(),
    )
    .await
    .expect("read again");

    assert_eq!(held, None);
    assert_eq!(load(&pool, &goal).await, work);
}

#[tokio::test]
async fn a_parent_is_done_after_the_child_it_waited_for() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let parent = admit_checked(&pool, &rt, 1, &cwd, CHECK).await;
    let child = admit_checked(&pool, &rt, 2, &cwd, CHECK).await;
    add_dependency(&pool, &rt, &parent, &WaitTarget::ChildGoal(child.clone()))
        .await
        .expect("wait");
    assert_eq!(kinds(&load(&pool, &parent).await), [BlockKind::ChildGoal]);

    for goal in [&child, &parent] {
        let work = run_to_checking(&pool, &rt, goal).await;
        let outcome = pass(&pool, &rt, goal, work.request_revision, &cwd).await;
        let Claimed::Open { close_at } = outcome else {
            panic!("{outcome:?}");
        };
        let closed = complete_claim(&pool, &rt, &open_lane(&pool, goal).await, close_at)
            .await
            .expect("completed");
        assert_eq!(closed, ClaimClose::Completed);
        assert_eq!(load(&pool, goal).await.phase, Phase::Done);
    }
}
