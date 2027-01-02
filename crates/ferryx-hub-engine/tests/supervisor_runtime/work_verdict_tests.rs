//! A goal is done only with its check passed and the live gate met, and a verdict about an
//! older request changes nothing.

use ferryx_hub_core::test_dirs::ShortDir;
use ferryx_hub_engine::lanes::settle::object_claim;
use ferryx_hub_engine::lanes::settle_close::OBJECTION_EVENT;
use ferryx_hub_supervisor::supervisor::completion::RunEvidence;
use ferryx_hub_supervisor::supervisor::settlement::{
    complete_claim, record_claim, reject_claim, ClaimClose, ClaimRecord, Claimed, PassedCheck,
};
use ferryx_hub_supervisor::supervisor::{
    goal_of, wakes::add_dependency, SupervisorRuntime, WaitTarget,
};
use ferryx_hub_work::{BlockKind, Command, Phase, Work};
use sqlx::SqlitePool;

use crate::work_route_support::{admit_checked, apply, database, load, run_to_checking};

pub const CHECK: &str = "verify.sh exits 0";

pub fn worktree(exit: i32) -> (ShortDir, String) {
    let dir = ShortDir::new("verdict");
    std::fs::write(dir.join("verify.sh"), format!("exit {exit}\n")).expect("check");
    let cwd = dir.join("").to_string_lossy().into_owned();
    (dir, cwd)
}

pub async fn checked_goal(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    n: u64,
    cwd: &str,
) -> (String, Work) {
    let goal = admit_checked(pool, rt, n, cwd, CHECK).await;
    let work = run_to_checking(pool, rt, &goal).await;
    assert_eq!(work.phase, Phase::Checking);
    (goal, work)
}

/// Passes the check of `goal` as judged at `request_revision`.
pub async fn pass(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal: &str,
    request_revision: u64,
    cwd: &str,
) -> Claimed {
    let supervised = goal_of(pool, goal).await.expect("read").expect("goal");
    let generation: i64 = sqlx::query_scalar(
        "SELECT generation FROM supervisor_execution_bindings WHERE goal_id = ?",
    )
    .bind(goal)
    .fetch_one(pool)
    .await
    .expect("binding");
    let contract_revision: i64 =
        sqlx::query_scalar("SELECT revision FROM lane_goal WHERE lane_key = ?")
            .bind(&supervised.lane_key)
            .fetch_one(pool)
            .await
            .expect("contract");
    let record = ClaimRecord {
        goal_id: goal.to_owned(),
        goal_revision: supervised.revision,
        contract_revision,
        generation,
        run: RunEvidence {
            project_id: supervised.project_id.clone(),
            goal_id: goal.to_owned(),
            goal_revision: supervised.revision,
            host_id: "local".to_owned(),
            run_id: "run".to_owned(),
            request_id: "request".to_owned(),
            provider_session_id: None,
            source_revision: None,
            evidence_refs: Vec::new(),
        },
        verdicts: vec![("r1".to_owned(), vec!["check".to_owned()])],
    };
    let passed = PassedCheck {
        request_revision,
        evidence: "report",
        cwd,
        stopper: None,
    };
    record_claim(pool, rt, &supervised, &record, passed)
        .await
        .expect("claim")
}

async fn requirement(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT status FROM lane_goal_requirements WHERE req_id = 'r1'")
        .fetch_one(pool)
        .await
        .expect("requirement")
}

pub async fn make_part(pool: &SqlitePool, parent: &str, child: &str) {
    sqlx::query(
        "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key, position)
         VALUES(?,?,'one',0)",
    )
    .bind(child)
    .bind(parent)
    .execute(pool)
    .await
    .expect("part");
}

#[tokio::test]
async fn a_part_that_fails_the_gate_is_not_done() {
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(1));
    let cwd = cwd.as_str();
    let parent = admit_checked(&pool, &rt, 1, cwd, CHECK).await;
    let (part, work) = checked_goal(&pool, &rt, 2, cwd).await;
    make_part(&pool, &parent, &part).await;

    let refused = pass(&pool, &rt, &part, work.request_revision, cwd).await;

    assert!(matches!(refused, Claimed::Refused(_)), "{refused:?}");
    assert_eq!(load(&pool, &part).await.phase, Phase::Checking);
    assert_eq!(requirement(&pool).await, "pending");
}

#[tokio::test]
async fn a_part_that_passes_the_gate_is_done_with_its_evidence() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let cwd = cwd.as_str();
    let parent = admit_checked(&pool, &rt, 1, cwd, CHECK).await;
    let (part, work) = checked_goal(&pool, &rt, 2, cwd).await;
    make_part(&pool, &parent, &part).await;

    pass(&pool, &rt, &part, work.request_revision, cwd).await;

    let done = load(&pool, &part).await;
    assert_eq!(done.phase, Phase::Done);
    assert_eq!(
        done.evidence.map(|evidence| evidence.id),
        Some("request".to_owned())
    );
}

#[tokio::test]
async fn a_correction_during_checking_makes_the_pending_verdict_stale() {
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let cwd = cwd.as_str();
    let (goal, work) = checked_goal(&pool, &rt, 1, cwd).await;
    let correction = Command::Correct {
        revision: work.revision,
        text: "also the docs".to_owned(),
    };
    apply(&pool, &rt, &goal, correction).await;
    let corrected = load(&pool, &goal).await;

    let stale = pass(&pool, &rt, &goal, work.request_revision, cwd).await;

    assert!(matches!(stale, Claimed::Skipped(_)), "{stale:?}");
    assert_eq!(load(&pool, &goal).await, corrected);
}

#[tokio::test]
async fn a_passed_check_is_done_only_after_its_window() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let cwd = cwd.as_str();
    let (goal, work) = checked_goal(&pool, &rt, 1, cwd).await;

    let Claimed::Open { close_at } = pass(&pool, &rt, &goal, work.request_revision, cwd).await
    else {
        panic!("not claimed");
    };
    let open = load(&pool, &goal).await;
    assert_eq!(open.phase, Phase::Checking);
    assert!(open.has_block(BlockKind::ObjectionWindow));
    assert_eq!(requirement(&pool).await, "pending");

    let closed = complete_claim(&pool, &rt, &open_lane(&pool, &goal).await, close_at)
        .await
        .expect("completed");

    assert_eq!(closed, ClaimClose::Completed);
    assert_eq!(load(&pool, &goal).await.phase, Phase::Done);
    assert_eq!(requirement(&pool).await, "met");
}

#[tokio::test]
async fn an_objection_queues_the_correction_in_one_commit() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let cwd = cwd.as_str();
    let (goal, work) = checked_goal(&pool, &rt, 1, cwd).await;
    pass(&pool, &rt, &goal, work.request_revision, cwd).await;

    let lane = open_lane(&pool, &goal).await;
    reject_claim(&pool, &rt, &lane, &["the docs are missing".to_owned()])
        .await
        .expect("rejected");

    let queued = load(&pool, &goal).await;
    assert_eq!(queued.phase, Phase::Queued);
    assert!(!queued.has_block(BlockKind::ObjectionWindow));
    assert!(queued.ready().is_some());
    assert_eq!(queued.rework, 1);
}

pub async fn open_lane(pool: &SqlitePool, goal: &str) -> String {
    goal_of(pool, goal)
        .await
        .expect("read")
        .expect("goal")
        .lane_key
}

#[tokio::test]
async fn the_second_part_done_releases_the_parent_in_its_commit() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let cwd = cwd.as_str();
    let parent = admit_checked(&pool, &rt, 1, cwd, CHECK).await;
    let mut parts = Vec::new();
    for n in [2, 3] {
        let (part, work) = checked_goal(&pool, &rt, n, cwd).await;
        sqlx::query(
            "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key, position)
             VALUES(?,?,?,?)",
        )
        .bind(&part)
        .bind(&parent)
        .bind(&part)
        .bind(i64::try_from(n).expect("position"))
        .execute(&pool)
        .await
        .expect("part");
        add_dependency(&pool, &rt, &parent, &WaitTarget::ChildGoal(part.clone()))
            .await
            .expect("wait");
        parts.push((part, work.request_revision));
    }

    pass(&pool, &rt, &parts[0].0, parts[0].1, cwd).await;
    assert_eq!(load(&pool, &parent).await.blocks.len(), 1);
    pass(&pool, &rt, &parts[1].0, parts[1].1, cwd).await;

    assert!(load(&pool, &parent).await.blocks.is_empty());
}

#[tokio::test]
async fn an_objection_cut_at_any_write_stays_in_the_window_or_is_queued() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let cwd = cwd.as_str();
    let (goal, work) = checked_goal(&pool, &rt, 1, cwd).await;
    pass(&pool, &rt, &goal, work.request_revision, cwd).await;
    let lane = open_lane(&pool, &goal).await;
    let open = load(&pool, &goal).await;
    arm(&pool).await;

    let reasons = ["the docs are missing".to_owned()];
    let mut cut = 0;
    loop {
        cut += 1;
        sqlx::query("UPDATE test_fault SET left_writes = ?")
            .bind(cut)
            .execute(&pool)
            .await
            .expect("armed");
        if reject_claim(&pool, &rt, &lane, &reasons).await.is_ok()
            && load(&pool, &goal).await.phase == Phase::Queued
        {
            break;
        }
        assert_eq!(load(&pool, &goal).await, open, "cut at write {cut}");
        assert!(cut < 100, "the objection never committed");
    }

    assert!(cut > 1, "no write was cut");
    assert!(load(&pool, &goal).await.ready().is_some());
}

#[tokio::test]
async fn an_objection_that_is_not_recorded_is_returned_and_not_announced() {
    ferryx_hub_engine::install();
    let (pool, rt, (_dir, cwd)) = (database().await, SupervisorRuntime::new(), worktree(0));
    let cwd = cwd.as_str();
    let (goal, work) = checked_goal(&pool, &rt, 1, cwd).await;
    pass(&pool, &rt, &goal, work.request_revision, cwd).await;
    let lane = open_lane(&pool, &goal).await;
    arm(&pool).await;
    sqlx::query("UPDATE test_fault SET left_writes = 1")
        .execute(&pool)
        .await
        .expect("armed");

    let objected = object_claim(&pool, &rt, &lane, &["the docs are missing".to_owned()]).await;

    assert!(objected.is_err(), "{objected:?}");
    let told: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = ?")
        .bind(OBJECTION_EVENT)
        .fetch_one(&pool)
        .await
        .expect("events");
    assert_eq!(told, 0);
}

/// Makes the writes of the work tables count down and abort the one that reaches zero.
async fn arm(pool: &SqlitePool) {
    let mut script = String::from(
        "CREATE TABLE test_fault(left_writes INTEGER NOT NULL); INSERT INTO test_fault VALUES(0);",
    );
    for table in [
        "supervisor_goals",
        "work_blocks",
        "work_outbox",
        "supervisor_dispatches",
        "lanes",
        "lane_history",
        "lane_goal",
    ] {
        for operation in ["INSERT", "UPDATE", "DELETE"] {
            script.push_str(&format!(
                "CREATE TRIGGER fault_{table}_{operation} BEFORE {operation} ON {table} BEGIN
                   UPDATE test_fault SET left_writes = left_writes - 1;
                   SELECT RAISE(ABORT, 'INJECTED') FROM test_fault WHERE left_writes = 0;
                 END;"
            ));
        }
    }
    sqlx::raw_sql(&script)
        .execute(pool)
        .await
        .expect("triggers");
}
