//! What used to be a skipped result is a block of the goal with a limit, and a checking goal
//! is taken up without a stored wake.

use std::sync::Arc;

use async_trait::async_trait;
use ferryx_hub_core::agent_control::{AgentControl, AgentOp};
use ferryx_hub_core::test_dirs::ShortDir;
use ferryx_hub_supervisor::supervisor::completion::{
    CompletionDriver, CompletionHandler, Verification, PANE_NOT_IDLE, PARTS_PENDING,
    VERDICT_PENDING,
};
use ferryx_hub_supervisor::supervisor::goal_verdict::{self, AskState, Asker, Verdict};
use ferryx_hub_supervisor::supervisor::wakes::WakeScheduler;
use ferryx_hub_supervisor::supervisor::{goal_of, SupervisorRuntime};
use ferryx_hub_work::{BlockKind, Command, Phase};
use sqlx::SqlitePool;

use crate::work_route_support::{
    admit_bound, admit_checked, apply, database, load, run_to_checking,
};

const CHECK: &str = r#"command ["git","--version"]"#;

struct Pane(&'static str);

#[async_trait]
impl AgentControl for Pane {
    async fn execute(
        &self,
        _host: Option<&str>,
        _op: AgentOp,
    ) -> ferryx_hub_core::error::Result<serde_json::Value> {
        Ok(serde_json::json!({ "session": { "state": self.0 } }))
    }
}

/// A supervisor whose asks are kept, so a test can answer one.
#[derive(Default)]
struct Asked(std::sync::Mutex<Vec<(String, String)>>);

#[async_trait]
impl Asker for Asked {
    async fn state(&self, id: &str) -> Result<Option<AskState>, String> {
        let asked = self.0.lock().expect("lock");
        Ok(asked
            .iter()
            .any(|(sent, _)| sent == id)
            .then_some(AskState::Running))
    }

    async fn submit(&self, id: &str, goal: &str, _text: String) -> Result<(), String> {
        let mut asked = self.0.lock().expect("lock");
        asked.push((id.to_owned(), goal.to_owned()));
        Ok(())
    }
}

/// A supervisor that was asked and has not answered.
#[derive(Default)]
struct Silent(std::sync::Mutex<bool>);

#[async_trait]
impl Asker for Silent {
    async fn state(&self, _id: &str) -> Result<Option<AskState>, String> {
        Ok(self.0.lock().expect("lock").then_some(AskState::Running))
    }

    async fn submit(&self, _id: &str, _goal: &str, _text: String) -> Result<(), String> {
        *self.0.lock().expect("lock") = true;
        Ok(())
    }
}

fn driver(pool: &SqlitePool, rt: &Arc<SupervisorRuntime>, pane: &'static str) -> CompletionDriver {
    let judge = Arc::new(ferryx_hub_engine::judge::Judge::from_config(
        Default::default(),
    ));
    CompletionDriver::new(
        pool.clone(),
        Arc::clone(rt),
        judge,
        Arc::new(Pane(pane)),
        "local",
    )
    .with_asker(Arc::new(Silent::default()))
}

async fn checking(pool: &SqlitePool, rt: &SupervisorRuntime, n: u64) -> (ShortDir, String) {
    let dir = ShortDir::new("skip");
    let cwd = dir.join("").to_string_lossy().into_owned();
    let goal = admit_checked(pool, rt, n, &cwd, CHECK).await;
    run_to_checking(pool, rt, &goal).await;
    (dir, goal)
}

async fn assert_limited(pool: &SqlitePool, goal: &str, kind: BlockKind) {
    let work = load(pool, goal).await;
    assert_eq!(work.phase, Phase::Checking);
    let block = work.blocks.iter().find(|block| block.kind == kind);
    assert!(
        block.is_some_and(|block| block.escalate_at_ms.is_some()),
        "{:?}",
        work.blocks
    );
}

fn skipped(code: &str) -> Verification {
    Verification::Skipped {
        code: code.to_owned(),
    }
}

#[tokio::test]
async fn a_paused_goal_stays_in_checking_under_its_pause() {
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let (_dir, goal) = checking(&pool, &rt, 1).await;
    ferryx_hub_work::testkit::put(
        &pool,
        &goal,
        Phase::Checking,
        &[(BlockKind::OwnerPause, None)],
    )
    .await
    .expect("pause");

    let outcome = driver(&pool, &rt, "idle").verify(&goal).await;

    assert_eq!(outcome.expect("verified"), skipped("paused"));
    let work = load(&pool, &goal).await;
    assert_eq!(work.phase, Phase::Checking);
    assert!(
        work.blocks
            .iter()
            .any(|block| block.kind == BlockKind::OwnerPause),
        "{:?}",
        work.blocks
    );
}

#[tokio::test]
async fn a_busy_pane_leaves_the_checker_block() {
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let (_dir, goal) = checking(&pool, &rt, 1).await;

    let outcome = driver(&pool, &rt, "working").verify(&goal).await;

    assert_eq!(outcome.expect("verified"), skipped(PANE_NOT_IDLE));
    assert_limited(&pool, &goal, BlockKind::CheckerUnavailable).await;
}

#[tokio::test]
async fn an_unanswered_verdict_leaves_the_checker_block() {
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let (_dir, goal) = checking(&pool, &rt, 1).await;

    let outcome = driver(&pool, &rt, "idle").verify(&goal).await;

    assert_eq!(outcome.expect("verified"), skipped(VERDICT_PENDING));
    assert_limited(&pool, &goal, BlockKind::CheckerUnavailable).await;
}

#[tokio::test]
async fn an_open_part_leaves_a_child_block() {
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let (_dir, parent) = checking(&pool, &rt, 1).await;
    let part = admit_checked(&pool, &rt, 2, "/tmp", CHECK).await;
    sqlx::query(
        "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key, position)
         VALUES(?,?,'one',0)",
    )
    .bind(&part)
    .bind(&parent)
    .execute(&pool)
    .await
    .expect("part");

    let outcome = driver(&pool, &rt, "idle").verify(&parent).await;

    assert_eq!(outcome.expect("verified"), skipped(PARTS_PENDING));
    assert_limited(&pool, &parent, BlockKind::ChildGoal).await;
}

#[tokio::test]
async fn a_checking_goal_with_no_wake_row_is_checked_after_a_restart() {
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let (_dir, goal) = checking(&pool, &rt, 1).await;
    let restarted = SupervisorRuntime::new();
    let handler = Arc::new(CompletionHandler::new(
        driver(&pool, &restarted, "working"),
    ));

    WakeScheduler::new(pool.clone(), Arc::clone(&restarted), handler)
        .tick(chrono::Utc::now())
        .await
        .expect("tick");

    assert_limited(&pool, &goal, BlockKind::CheckerUnavailable).await;
}

#[tokio::test]
async fn the_plan_approval_leaves_a_parts_own_hold_open() {
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let mut holds = Vec::new();
    for n in [1, 2] {
        let goal = admit_checked(&pool, &rt, n, "/tmp", "it just works").await;
        run_to_checking(&pool, &rt, &goal).await;
        driver(&pool, &rt, "idle")
            .verify(&goal)
            .await
            .expect("held");
        let work = load(&pool, &goal).await;
        holds.push((goal, work.blocks[0].reference.clone()));
    }
    let (plan, part) = (holds[0].clone(), holds[1].clone());
    crate::work_verdict_tests::make_part(&pool, &plan.0, &part.0).await;

    let approve = Command::Approve {
        revision: load(&pool, &plan.0).await.revision,
        grant_present: false,
    };
    apply(&pool, &rt, &plan.0, approve).await;

    assert!(load(&pool, &plan.0).await.blocks.is_empty());
    let open = load(&pool, &part.0).await;
    assert_eq!(open.blocks.len(), 1);
    assert_eq!(open.blocks[0].reference, part.1);
}

/// The owner's approved rerun, which verified the publish.
struct Publisher(Arc<SupervisorRuntime>);

#[async_trait]
impl ferryx_hub_engine::cron_remediate::Runtime for Publisher {
    async fn open_work(
        &self,
        request: ferryx_hub_engine::cron_remediate::LaneRequest,
    ) -> ferryx_hub_core::error::Result<ferryx_hub_engine::cron_remediate::Opened> {
        Ok(ferryx_hub_engine::cron_remediate::Opened::Goal {
            goal_id: "replay".into(),
            lane_key: request.key,
        })
    }

    async fn rerun(
        &self,
        job: &str,
        _approved: bool,
    ) -> ferryx_hub_core::error::Result<ferryx_hub_engine::schedule::RunReceipt> {
        Ok(ferryx_hub_engine::schedule::RunReceipt {
            job_id: job.to_owned(),
            run_id: "approved".to_owned(),
            status: "succeeded".to_owned(),
            output: Some("published https://example.test/item/1".to_owned()),
            last_delivery_error: None,
            error: None,
        })
    }

    async fn quota_check(&self) -> ferryx_hub_core::error::Result<serde_json::Value> {
        Ok(serde_json::Value::Null)
    }

    async fn log_excerpt(&self, _: &str) -> ferryx_hub_core::error::Result<String> {
        Ok(String::new())
    }

    async fn outcome(
        &self,
        _: &ferryx_hub_engine::cron_remediate::Problem,
        _: &str,
    ) -> ferryx_hub_core::error::Result<()> {
        Ok(())
    }

    fn supervisor(&self) -> Arc<SupervisorRuntime> {
        Arc::clone(&self.0)
    }
}

#[tokio::test]
async fn an_approved_publish_rerun_releases_the_hold_completion_opened() {
    use ferryx_hub_engine::cron_remediate::{follow_goals, Remediator, CRON_PUBLISH_APPROVAL};
    use ferryx_hub_work::BlockRef;
    ferryx_hub_engine::install();
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let (_dir, goal) = checking(&pool, &rt, 1).await;
    for sql in [
        "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled)
         VALUES('omon-playstore-daily-publish', 'every 1h', '{}', 1)",
        "INSERT INTO cron_problems(id, job_id, summary, created_at, status, lane_key)
         SELECT '1', 'omon-playstore-daily-publish', 'failed', 'now', 'remediating', lane_key
           FROM supervisor_goals",
    ] {
        sqlx::query(sql).execute(&pool).await.expect("problem");
    }
    let asked = Arc::new(Asked::default());
    let completion = driver(&pool, &rt, "idle").with_asker(asked.clone());
    assert_eq!(
        completion.verify(&goal).await.expect("asked"),
        skipped(VERDICT_PENDING)
    );
    let (turn, _) = asked.0.lock().expect("lock")[0].clone();
    let attempt: String = sqlx::query_scalar(
        "SELECT request_id FROM supervisor_dispatches WHERE goal_id = ? AND state = 'settled'",
    )
    .bind(&goal)
    .fetch_one(&pool)
    .await
    .expect("attempt");
    goal_verdict::record(
        &pool,
        &rt,
        Some(&turn),
        &goal,
        &attempt,
        Verdict::Complete,
        "proven",
        &[],
    )
    .await
    .expect("verdict");

    completion.verify(&goal).await.expect("held");
    let held = load(&pool, &goal).await;
    assert!(
        held.blocks
            .iter()
            .any(|block| block.reference == Some(BlockRef::PublishApproval)),
        "{:?}",
        held.blocks
    );
    let told = goal_of(&pool, &goal).await.expect("read").expect("goal");
    assert!(
        told.state_detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with(CRON_PUBLISH_APPROVAL)),
        "{:?}",
        told.state_detail
    );
    follow_goals(&pool).await.expect("followed");

    Remediator {
        pool: pool.clone(),
        judge: ferryx_hub_engine::judge::Judge::scripted(|_, _, _| "completed".into()),
        runtime: Arc::new(Publisher(Arc::clone(&rt))),
    }
    .approve_rerun(1)
    .await
    .expect("rerun")
    .expect("the problem awaited the owner");

    let released = load(&pool, &goal).await;
    assert!(
        released
            .blocks
            .iter()
            .all(|block| block.kind != BlockKind::OwnerDecision),
        "{:?}",
        released.blocks
    );
    completion.verify(&goal).await.expect("checked");
    let claimed = load(&pool, &goal).await;
    assert_eq!(claimed.phase, Phase::Checking);
    assert!(
        claimed.has_block(BlockKind::ObjectionWindow),
        "{:?}",
        claimed.blocks
    );
}

#[tokio::test]
async fn a_handed_over_goal_is_graded_from_its_binding() {
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let dir = ShortDir::new("observed");
    let cwd = dir.join("").to_string_lossy().into_owned();
    let goal = admit_bound(&pool, &rt, 1, &cwd, CHECK, Some("pane-observed")).await;
    let work = load(&pool, &goal).await;
    let request = work.binding.as_ref().expect("bound").request;
    let ended = Command::ObservedEnded {
        request,
        generation: work.generation,
        pane_gone: true,
    };
    apply(&pool, &rt, &goal, ended).await;
    let revision = load(&pool, &goal).await.revision;
    let approve = Command::Approve {
        revision,
        grant_present: false,
    };
    apply(&pool, &rt, &goal, approve).await;

    let outcome = driver(&pool, &rt, "idle").verify(&goal).await;

    assert_eq!(outcome.expect("verified"), skipped(VERDICT_PENDING));
    assert_limited(&pool, &goal, BlockKind::CheckerUnavailable).await;
}

#[tokio::test]
async fn a_handed_over_goal_takes_the_verdict_on_its_superseded_dispatch() {
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let dir = ShortDir::new("observed-verdict");
    let cwd = dir.join("").to_string_lossy().into_owned();
    let goal = admit_bound(&pool, &rt, 1, &cwd, CHECK, Some("pane-verdict")).await;
    let work = load(&pool, &goal).await;
    let ended = Command::ObservedEnded {
        request: work.binding.as_ref().expect("bound").request,
        generation: work.generation,
        pane_gone: true,
    };
    apply(&pool, &rt, &goal, ended).await;
    let approve = Command::Approve {
        revision: load(&pool, &goal).await.revision,
        grant_present: false,
    };
    apply(&pool, &rt, &goal, approve).await;
    let asked = Arc::new(Asked::default());
    let completion = driver(&pool, &rt, "idle").with_asker(asked.clone());
    assert_eq!(
        completion.verify(&goal).await.expect("asked"),
        skipped(VERDICT_PENDING)
    );
    let (turn, _) = asked.0.lock().expect("lock")[0].clone();
    let attempt: String = sqlx::query_scalar(
        "SELECT request_id FROM supervisor_dispatches
          WHERE goal_id = ? AND state = 'superseded'",
    )
    .bind(&goal)
    .fetch_one(&pool)
    .await
    .expect("attempt");

    goal_verdict::record(
        &pool,
        &rt,
        Some(&turn),
        &goal,
        &attempt,
        Verdict::Complete,
        "proven",
        &[],
    )
    .await
    .expect("verdict");
}

#[tokio::test]
async fn a_handed_over_goal_that_reports_finished_goes_to_checking() {
    use ferryx_hub_engine::lanes::evidence::{
        report, GitRemote, ReportInput, ReportKind, Reporter,
    };
    let (pool, rt) = (database().await, SupervisorRuntime::new());
    let dir = ShortDir::new("claimed");
    let cwd = dir.join("").to_string_lossy().into_owned();
    let goal = admit_bound(&pool, &rt, 1, &cwd, CHECK, Some("pane-claim")).await;
    assert_eq!(load(&pool, &goal).await.phase, Phase::Running);
    let lane: String =
        sqlx::query_scalar("SELECT lane_key FROM supervisor_goals WHERE goal_id = ?")
            .bind(&goal)
            .fetch_one(&pool)
            .await
            .expect("lane");
    let reporter = Reporter {
        host_id: "local".to_owned(),
        session_id: "pane-claim".to_owned(),
    };
    let finished = ReportInput {
        lane_key: &lane,
        kind: ReportKind::Finished,
        text: "done",
        files: &[],
        receipts: &[],
    };
    let now = chrono::Utc::now();
    report(
        &pool,
        &reporter,
        &GitRemote,
        &finished,
        now.timestamp_millis(),
    )
    .await
    .expect("reported");
    let handler = Arc::new(CompletionHandler::new(
        driver(&pool, &rt, "working"),
    ));

    WakeScheduler::new(pool.clone(), Arc::clone(&rt), handler)
        .tick(now)
        .await
        .expect("tick");

    assert_limited(&pool, &goal, BlockKind::CheckerUnavailable).await;
}
