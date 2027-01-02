//! Automatic retry of goals held for a configuration launch failure (plan todo 4): a launch
//! refused for a setup cause is retried once the cause clears, at most three times, never for
//! another cause, and never twice at once. Time is never waited on: the cooldown is passed by
//! back-dating the stored retry record. Local work runs in the run queue now, which waits on a
//! missing agent with the reason (`run_queue_tests`); the holds retried here are those earlier
//! builds left in stores and those the backlog starter writes.
use super::completion::reports_of;
use crate::work;
use ferryx_hub_work::{Attempt, BlockKind, Command, NotSentReason};
use std::sync::Arc;

use sqlx::SqlitePool;

use ferryx_hub::agent_control::{AgentOp, RecordingControl, AGENT_LAUNCH_UNAVAILABLE};
use ferryx_hub::goals::contract::RequirementSpec;
use ferryx_hub::goals::types::SendOutcome;
use ferryx_hub::supervisor::admission::{
    submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
};
use ferryx_hub::supervisor::dispatcher::{
    DispatchResult, LAUNCH_FAILED_CONFIG, LEGACY_WORKSPACE_LAUNCH_FAILURE,
};
use ferryx_hub::supervisor::goal_report::retry_key;
use ferryx_hub::supervisor::obligations::{holding_line, GoalProgress, OwnerLanguage};
use ferryx_hub::supervisor::{
    auto_retry_count, bind_project_host, create_project, current_launch_hold, ensure_identity,
    goal_of, launch_hold, LaunchHold, RunState, AUTO_RETRY_LIMIT,
};

const OWNER: &str = "slack:T1:U-owner";
const HOST: &str = "host-a";
const REPO: &str = "/home/owner/code/ferryx";
const PANE: &str = "pane-retry-1";
const INSTRUCTION: &str = "Create result.txt containing READY and run the verifier.";

async fn owner_on(pool: SqlitePool) -> SqlitePool {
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
    pool
}

async fn owner_pool() -> SqlitePool {
    owner_on(ferryx_hub::storage::memory().await.unwrap()).await
}

/// A WAL file database with several connections, so two writers really contend.
async fn file_pool() -> SqlitePool {
    let dir = std::env::temp_dir().join(format!("ferryx-hub-retry-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    owner_on(
        ferryx_hub::storage::connect(&dir.join("hub.sqlite"))
            .await
            .unwrap(),
    )
    .await
}

/// Admits one goal from message `message_id` and returns its id.
async fn admit(pool: &SqlitePool, message_id: &str) -> String {
    let actor = ActorContext {
        principal: OWNER.into(),
        source_adapter: ferryx_hub::chat::slack::PROVIDER,
        source_message_id: message_id.into(),
        source_body: "Create result.txt containing READY. Run the verifier.".into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    };
    let work = SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: "Write result.txt".into(),
        instruction: INSTRUCTION.into(),
        requirements: vec![RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    };
    match submit_work(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &actor,
        &work,
    )
    .await
    .unwrap()
    {
        SubmitOutcome::Admitted(work) => work.receipt.goal_id,
        other => panic!("expected an admitted goal, got {other:?}"),
    }
}

/// The dispatcher of `HOST`, typing a retried goal into `PANE`.
fn dispatcher(
    pool: &SqlitePool,
    control: Arc<RecordingControl>,
) -> super::pane_dispatch::PaneDispatcher {
    super::pane_dispatch::PaneDispatcher::new(pool, control, HOST, PANE)
}

/// Holds the goal the way the dispatcher does when it could not launch: the claim is given
/// back and the block that says why opens.
async fn hold_launch(pool: &SqlitePool, goal_id: &str, detail: &str) {
    let claim = Command::Claim {
        run_id: uuid::Uuid::new_v4().to_string(),
        harness_id: String::new(),
        account_id: String::new(),
    };
    work::command(pool, goal_id, claim).await;
    let dispatch = work::load(pool, goal_id).await.attempt().cloned().unwrap();
    let not_sent = Command::NotSent {
        attempt: Attempt {
            request: dispatch.request,
            generation: dispatch.generation,
            run_id: dispatch.run_id.unwrap(),
        },
        reason: NotSentReason::Held,
    };
    work::command(pool, goal_id, not_sent).await;
    let hold = Command::OpenBlock {
        kind: BlockKind::SetupMissing,
        reference: None,
        detail: Some(detail.to_owned()),
    };
    work::command(pool, goal_id, hold).await;
}

/// Holds the goal for a setup cause: no coding agent is installed.
async fn fail_for_config(pool: &SqlitePool, goal_id: &str) {
    let detail =
        format!("{LAUNCH_FAILED_CONFIG}: {AGENT_LAUNCH_UNAVAILABLE}: no coding agent is installed");
    hold_launch(pool, goal_id, &detail).await;
    assert_eq!(run_state(pool, goal_id).await, RunState::Degraded);
}

/// Moves the hold past its retry interval, as if a minute went by.
async fn backdate_last_retry(pool: &SqlitePool, goal_id: &str) {
    sqlx::query(
        "UPDATE work_blocks SET escalate_at_ms = 0
          WHERE goal_id = ? AND kind = 'setup_missing' AND closed_at_ms IS NULL",
    )
    .bind(goal_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn count(pool: &SqlitePool, sql: &str, goal_id: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(goal_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn dispatches(pool: &SqlitePool, goal_id: &str) -> i64 {
    count(
        pool,
        "SELECT COUNT(*) FROM supervisor_dispatches WHERE goal_id = ?",
        goal_id,
    )
    .await
}

async fn ready_dispatches(pool: &SqlitePool, goal_id: &str) -> i64 {
    count(
        pool,
        "SELECT COUNT(*) FROM supervisor_dispatches WHERE goal_id = ? AND state = 'ready'",
        goal_id,
    )
    .await
}

async fn run_state(pool: &SqlitePool, goal_id: &str) -> RunState {
    goal_of(pool, goal_id).await.unwrap().unwrap().run_state
}

/// The detail a degraded goal is held with.
async fn held_detail(pool: &SqlitePool, goal_id: &str) -> String {
    let goal = goal_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!(goal.run_state, RunState::Degraded);
    goal.state_detail.unwrap_or_default()
}

/// The first line of the notice of a setup hold on the goal [`admit`] makes.
const SETUP_NOTICE: &str = "설정이 필요해요: Write result.txt\n";

/// What the owner's holding line says about a held goal.
async fn holding_of(pool: &SqlitePool, goal_id: &str, detail: &str) -> String {
    let goal = GoalProgress {
        title: "Write result.txt".into(),
        run_state: RunState::Degraded.as_str().into(),
        hold: current_launch_hold(pool, goal_id, detail).await.unwrap(),
    };
    holding_line(OwnerLanguage::Korean, "running", Some(&goal))
}

#[tokio::test]
async fn a_goal_the_dispatcher_holds_is_reported_to_its_owner() {
    let pool = owner_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    // No worker on this machine serves a native session: the send is held before anything
    // is launched.
    sqlx::query("UPDATE supervisor_execution_bindings SET kind = 'mhc' WHERE goal_id = ?")
        .bind(&goal_id)
        .execute(&pool)
        .await
        .unwrap();
    let control = Arc::new(RecordingControl::observing());
    dispatcher(&pool, control).drain().await;

    let detail = held_detail(&pool, &goal_id).await;
    let reports = reports_of(&pool, &goal_id).await;
    assert_eq!(reports.len(), 1, "the owner was not told: {detail}");
    assert!(reports[0].contains("Write result.txt"), "{reports:?}");
}

#[tokio::test]
async fn a_config_hold_is_shown_waiting_on_setup_and_is_still_retried() {
    let pool = owner_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    let dispatcher = dispatcher(&pool, Arc::new(RecordingControl::observing()));
    fail_for_config(&pool, &goal_id).await;
    let detail = held_detail(&pool, &goal_id).await;
    let reports = reports_of(&pool, &goal_id).await;
    assert_eq!(reports.len(), 1, "the setup wait is reported: {reports:?}");
    assert!(reports[0].starts_with(SETUP_NOTICE), "{reports:?}");
    assert!(
        reports[0].contains("no coding agent is installed"),
        "{reports:?}"
    );
    assert!(reports[0].contains("재시도"), "{reports:?}");
    backdate_last_retry(&pool, &goal_id).await;
    let hold = launch_hold(&detail).expect("a launch hold");
    assert!(
        matches!(
            &hold,
            LaunchHold::Setup(reason) if reason.ends_with("no coding agent is installed")
        ),
        "{hold:?}"
    );
    let line = holding_of(&pool, &goal_id, &detail).await;
    assert!(line.contains("⏸ 설정 대기: "), "{line}");
    assert!(
        !line.contains("진행"),
        "a held launch is never shown running: {line}"
    );

    // The sweep retries it until the limit. The owner hears of the first hold and of the one no
    // retry follows, never of a failed run.
    for attempt in 1..=AUTO_RETRY_LIMIT {
        assert_eq!(
            dispatcher.retry_config_failures().await.len(),
            1,
            "attempt {attempt}"
        );
        assert_eq!(run_state(&pool, &goal_id).await, RunState::Ready);
        fail_for_config(&pool, &goal_id).await;
        let reports = reports_of(&pool, &goal_id).await;
        assert_eq!(
            reports.len(),
            if attempt == AUTO_RETRY_LIMIT { 2 } else { 1 },
            "attempt {attempt}: {reports:?}"
        );
        assert!(
            reports
                .iter()
                .all(|report| report.starts_with(SETUP_NOTICE)),
            "{reports:?}"
        );
        backdate_last_retry(&pool, &goal_id).await;
    }
    assert!(dispatcher.retry_config_failures().await.is_empty());
    // With no retry left, the holding line says failed.
    let detail = held_detail(&pool, &goal_id).await;
    let line = holding_of(&pool, &goal_id, &detail).await;
    let failed = ferryx_hub::lanes::threads::ThreadStatus::Failed.prefix();
    assert!(line.contains(failed), "{line}");
    assert!(
        !line.contains(ferryx_hub::lanes::threads::ThreadStatus::Waiting.prefix()),
        "{line}"
    );
}

// Every setup block is retried by the clock, whatever its words say, so none has failed while a
// retry is to come.
#[tokio::test]
async fn a_setup_block_with_retries_left_is_not_failed_whatever_its_words_say() {
    let pool = owner_pool().await;
    let dispatcher = dispatcher(&pool, Arc::new(RecordingControl::observing()));
    let goal_id = admit(&pool, "m-1").await;
    let words = "LAUNCH_FAILED: the agent pane crashed while starting";
    hold_launch(&pool, &goal_id, words).await;
    let reports = reports_of(&pool, &goal_id).await;
    assert_eq!(
        reports.len(),
        1,
        "reported as waiting on setup: {reports:?}"
    );
    assert!(reports[0].starts_with(SETUP_NOTICE), "{reports:?}");
    let detail = held_detail(&pool, &goal_id).await;
    assert_eq!(
        holding_of(&pool, &goal_id, &detail).await,
        "'Write result.txt' 작업: ⏸ 설정 대기: the agent pane crashed while starting"
    );
    for attempt in 1..=AUTO_RETRY_LIMIT {
        backdate_last_retry(&pool, &goal_id).await;
        assert_eq!(
            dispatcher.retry_config_failures().await.len(),
            1,
            "attempt {attempt}"
        );
        hold_launch(&pool, &goal_id, words).await;
    }
    backdate_last_retry(&pool, &goal_id).await;
    assert!(dispatcher.retry_config_failures().await.is_empty());
    // The holds retried before a relay pass say nothing; the one left open is told.
    let reports = reports_of(&pool, &goal_id).await;
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert!(reports[1].starts_with(SETUP_NOTICE), "{reports:?}");
    assert!(
        reports[1].contains("the agent pane crashed while starting"),
        "{reports:?}"
    );
    let detail = held_detail(&pool, &goal_id).await;
    assert_eq!(
        holding_of(&pool, &goal_id, &detail).await,
        "'Write result.txt' 작업: ⛔ 실행 실패: the agent pane crashed while starting"
    );
}

#[test]
fn only_launch_failures_are_launch_holds() {
    assert_eq!(
        launch_hold("LAUNCH_FAILED_CONFIG: on host h: disk is low\nmore"),
        Some(LaunchHold::Setup("on host h: disk is low".into()))
    );
    assert_eq!(
        launch_hold(LEGACY_WORKSPACE_LAUNCH_FAILURE),
        Some(LaunchHold::Setup(
            "FERRYX_HUB_WORKSPACE is required before the hub can launch a pane".into()
        ))
    );
    assert_eq!(
        launch_hold("LAUNCH_FAILED: lane sv-x is missing"),
        Some(LaunchHold::Failed("lane sv-x is missing".into()))
    );
    for other in [
        "VERIFIER_FAILED: verify.sh exited 1",
        "LAUNCH_FAILED_CONFIGURED: not the code",
        "",
    ] {
        assert_eq!(launch_hold(other), None, "{other}");
    }
    assert_eq!(
        LaunchHold::Setup("disk is low".into()).owner_line(),
        "⏸ 설정 대기: disk is low"
    );
    assert_eq!(
        LaunchHold::Failed("lane sv-x is missing".into()).owner_line_in(false),
        "⛔ launch failed: lane sv-x is missing"
    );
}

#[tokio::test]
async fn a_config_failure_is_retried_and_dispatched_once_after_the_cause_clears() {
    let pool = owner_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    let control = Arc::new(RecordingControl::observing());
    let dispatcher = dispatcher(&pool, control.clone());
    fail_for_config(&pool, &goal_id).await;
    backdate_last_retry(&pool, &goal_id).await;
    let failed: String = sqlx::query_scalar(
        "SELECT instruction FROM supervisor_dispatches WHERE goal_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(&goal_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    // The owner installs an agent: the retried intent goes out.
    let requeued = dispatcher.retry_config_failures().await;
    assert_eq!(requeued.len(), 1, "{requeued:?}");
    assert_eq!(
        requeued[0].instruction, failed,
        "the retry carries the failed launch's text"
    );
    assert!(failed.starts_with(INSTRUCTION), "{failed}");
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Ready);
    assert_eq!(auto_retry_count(&pool, &goal_id).await.unwrap(), 1);
    let line: String =
        sqlx::query_scalar("SELECT text FROM supervisor_app_transcript WHERE request_id = ?")
            .bind(retry_key(&goal_id, 1))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        line,
        format!("Retrying after a setup error (attempt 1 of {AUTO_RETRY_LIMIT})")
    );

    assert_eq!(
        dispatcher.drain().await,
        vec![DispatchResult::Transmitted {
            request_id: requeued[0].request_id.clone(),
            outcome: SendOutcome::Started,
        }]
    );
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Running);
    assert!(
        dispatcher.drain().await.is_empty(),
        "nothing is dispatched a second time"
    );
    backdate_last_retry(&pool, &goal_id).await;
    assert!(
        dispatcher.retry_config_failures().await.is_empty(),
        "a running goal is not retried"
    );
    let sends = control
        .ops()
        .into_iter()
        .filter(|(_, op)| matches!(op, AgentOp::Send { .. }))
        .count();
    assert_eq!(sends, 1, "the work was typed exactly once");
}

#[tokio::test]
async fn three_failed_retries_leave_the_goal_degraded_with_no_fourth_attempt() {
    let pool = owner_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    let dispatcher = dispatcher(&pool, Arc::new(RecordingControl::observing()));
    fail_for_config(&pool, &goal_id).await;
    backdate_last_retry(&pool, &goal_id).await;
    for attempt in 1..=AUTO_RETRY_LIMIT {
        assert_eq!(
            dispatcher.retry_config_failures().await.len(),
            1,
            "attempt {attempt}"
        );
        fail_for_config(&pool, &goal_id).await;
        backdate_last_retry(&pool, &goal_id).await;
        assert_eq!(auto_retry_count(&pool, &goal_id).await.unwrap(), attempt);
        backdate_last_retry(&pool, &goal_id).await;
    }
    assert!(dispatcher.retry_config_failures().await.is_empty());
    let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
    assert_eq!(goal.run_state, RunState::Degraded);
    assert_eq!(
        auto_retry_count(&pool, &goal_id).await.unwrap(),
        AUTO_RETRY_LIMIT
    );
    assert_eq!(
        dispatches(&pool, &goal_id).await,
        i64::from(AUTO_RETRY_LIMIT) + 2,
        "a given-back claim keeps one unsent intent behind the hold; there is no fourth retry"
    );
}

#[tokio::test]
async fn only_setup_holds_are_retried() {
    let pool = owner_pool().await;
    let dispatcher = dispatcher(&pool, Arc::new(RecordingControl::observing()));
    let mut untouched = Vec::new();
    for (message, kind) in [
        ("m-owner", BlockKind::OwnerDecision),
        ("m-limit", BlockKind::LimitReached),
    ] {
        let goal_id = admit(&pool, message).await;
        let hold = Command::OpenBlock {
            kind,
            reference: None,
            detail: Some(LEGACY_WORKSPACE_LAUNCH_FAILURE.to_owned()),
        };
        work::command(&pool, &goal_id, hold).await;
        untouched.push(goal_id);
    }
    let setup = admit(&pool, "m-setup").await;
    hold_launch(&pool, &setup, LEGACY_WORKSPACE_LAUNCH_FAILURE).await;
    assert!(
        dispatcher.retry_config_failures().await.is_empty(),
        "not before the retry interval"
    );
    backdate_last_retry(&pool, &setup).await;

    let requeued = dispatcher.retry_config_failures().await;
    assert_eq!(
        requeued
            .iter()
            .map(|dispatch| dispatch.goal_id.clone())
            .collect::<Vec<_>>(),
        vec![setup.clone()],
    );
    for goal_id in &untouched {
        assert_ne!(
            run_state(&pool, goal_id).await,
            RunState::Ready,
            "{goal_id}"
        );
        assert_eq!(auto_retry_count(&pool, goal_id).await.unwrap(), 0);
        assert_eq!(dispatches(&pool, goal_id).await, 1, "{goal_id}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_sweeps_write_one_intent_and_one_retry() {
    let pool = file_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    fail_for_config(&pool, &goal_id).await;
    backdate_last_retry(&pool, &goal_id).await;
    let first = dispatcher(&pool, Arc::new(RecordingControl::observing()));
    let second = dispatcher(&pool, Arc::new(RecordingControl::observing()));
    let before = dispatches(&pool, &goal_id).await;
    let _ = tokio::join!(
        first.retry_config_failures(),
        second.retry_config_failures()
    );
    assert_eq!(ready_dispatches(&pool, &goal_id).await, 1);
    assert!(dispatches(&pool, &goal_id).await <= before + 1);
    assert_eq!(auto_retry_count(&pool, &goal_id).await.unwrap(), 1);
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Ready);
}

#[tokio::test]
async fn the_watchdog_tells_the_conversation_of_its_retry() {
    let pool = owner_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    fail_for_config(&pool, &goal_id).await;
    backdate_last_retry(&pool, &goal_id).await;
    let rt = ferryx_hub::supervisor::SupervisorRuntime::of_test_thread();

    let now_ms = chrono::Utc::now().timestamp_millis();
    ferryx_hub::supervisor::watchdog::pass(&pool, &rt, None, now_ms)
        .await
        .unwrap();

    let line: String =
        sqlx::query_scalar("SELECT text FROM supervisor_app_transcript WHERE request_id = ?")
            .bind(retry_key(&goal_id, 1))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        line,
        format!("Retrying after a setup error (attempt 1 of {AUTO_RETRY_LIMIT})")
    );
}
