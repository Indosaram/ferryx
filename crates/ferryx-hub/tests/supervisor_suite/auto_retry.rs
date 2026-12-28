//! Automatic retry of goals held for a configuration launch failure (plan todo 4): a launch
//! refused for a setup cause is retried once the cause clears, at most three times, never for
//! another cause, and never twice at once. Time is never waited on: the cooldown is passed by
//! back-dating the stored retry record.
use std::sync::Arc;

use sqlx::SqlitePool;

use ferryx_hub::agent_control::{FixedLauncher, RecordingControl, AGENT_LAUNCH_UNAVAILABLE};
use ferryx_hub::goals::contract::RequirementSpec;
use ferryx_hub::goals::types::SendOutcome;
use ferryx_hub::supervisor::admission::{
    submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
};
use ferryx_hub::supervisor::dispatcher::{
    DispatchResult, Dispatcher, LAUNCH_FAILED_CONFIG, LEGACY_WORKSPACE_LAUNCH_FAILURE,
};
use ferryx_hub::supervisor::goal_report::{report_key, retry_key, setup_wait_key};
use ferryx_hub::supervisor::obligations::{holding_line, GoalProgress, OwnerLanguage};
use ferryx_hub::supervisor::{
    auto_retry_count, bind_project_host, config_failures_due, create_project, current_launch_hold,
    ensure_identity, goal_of, launch_hold, requeue_after_launch_failure, transition_goal,
    ChannelProvider, LaunchHold, RunState, SupervisorError, AUTO_RETRY_LIMIT,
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

fn refusing_launcher() -> Arc<FixedLauncher> {
    Arc::new(FixedLauncher::without_agent(
        PANE,
        format!("{AGENT_LAUNCH_UNAVAILABLE}: no coding agent is installed"),
    ))
}

fn dispatcher(
    pool: &SqlitePool,
    control: Arc<RecordingControl>,
    launcher: Arc<FixedLauncher>,
) -> Dispatcher {
    Dispatcher::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        control,
        launcher,
        HOST,
    )
}

/// Drains once with a launcher that refuses for a setup cause; the goal ends degraded with
/// [`LAUNCH_FAILED_CONFIG`].
async fn fail_for_config(dispatcher: &Dispatcher) {
    let results = dispatcher.drain().await;
    assert!(
        matches!(
            &results[..],
            [DispatchResult::Held { state: RunState::Degraded, detail, .. }]
                if detail.starts_with(&format!("{LAUNCH_FAILED_CONFIG}:"))
        ),
        "{results:?}"
    );
}

/// Moves the last retry past the cooldown, as if a minute went by.
async fn backdate_last_retry(pool: &SqlitePool, goal_id: &str) {
    sqlx::query("UPDATE hub_meta SET value = json_set(value, '$.lastAt', ?) WHERE key = ?")
        .bind("2000-01-01T00:00:00+00:00")
        .bind(format!("supervisor.auto_retry.{goal_id}"))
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

/// The owner's report of `goal_id`'s current degraded settle (an unbound Slack request reports
/// in the app transcript): the one waiting on setup when `setup`, else the failure; `None`
/// when it was not written. Also the goal's held detail.
async fn degraded_report(
    pool: &SqlitePool,
    goal_id: &str,
    setup: bool,
) -> (Option<String>, String) {
    let goal = goal_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!(goal.run_state, RunState::Degraded);
    let key = if setup {
        setup_wait_key(goal_id, goal.revision)
    } else {
        report_key(goal_id, goal.revision, RunState::Degraded)
    };
    let report =
        sqlx::query_scalar("SELECT text FROM supervisor_app_transcript WHERE request_id = ?")
            .bind(key)
            .fetch_optional(pool)
            .await
            .unwrap();
    (report, goal.state_detail.unwrap_or_default())
}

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
async fn a_config_hold_is_shown_waiting_on_setup_and_is_still_retried() {
    let pool = owner_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    let dispatcher = dispatcher(
        &pool,
        Arc::new(RecordingControl::observing()),
        refusing_launcher(),
    );
    fail_for_config(&dispatcher).await;
    let (report, detail) = degraded_report(&pool, &goal_id, true).await;
    let report = report.expect("the setup wait is reported");
    assert!(
        report.starts_with("⏸ 설정 대기: Write result.txt\n"),
        "{report}"
    );
    assert!(report.contains("자동으로 다시 시도"), "{report}");
    assert!(!report.starts_with("failed"), "{report}");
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

    // The retry semantics are unchanged: the sweep retries it until the limit, and only the hold
    // left with no retry is reported as failed.
    for attempt in 1..=AUTO_RETRY_LIMIT {
        assert_eq!(
            dispatcher.retry_config_failures().await.len(),
            1,
            "attempt {attempt}"
        );
        assert_eq!(run_state(&pool, &goal_id).await, RunState::Ready);
        fail_for_config(&dispatcher).await;
        let (failure, _) = degraded_report(&pool, &goal_id, false).await;
        if attempt < AUTO_RETRY_LIMIT {
            assert_eq!(
                failure, None,
                "attempt {attempt}: retries are left, nothing failed yet"
            );
        } else {
            let failure = failure.expect("the last failed retry is reported");
            assert!(failure.starts_with("실패: Write result.txt\n"), "{failure}");
            assert!(failure.contains("다시 하라고 하거나"), "{failure}");
        }
        backdate_last_retry(&pool, &goal_id).await;
    }
    assert!(dispatcher.retry_config_failures().await.is_empty());
    // With no retry left, the holding line says failed too, as the report does.
    let (_, detail) = degraded_report(&pool, &goal_id, false).await;
    let line = holding_of(&pool, &goal_id, &detail).await;
    let failed = ferryx_hub::lanes::threads::ThreadStatus::Failed.prefix();
    assert!(line.contains(failed), "{line}");
    assert!(
        !line.contains(ferryx_hub::lanes::threads::ThreadStatus::Waiting.prefix()),
        "{line}"
    );
}

#[tokio::test]
async fn a_terminal_launch_failure_is_shown_failed_and_is_not_retried() {
    let pool = owner_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    let dispatcher = dispatcher(
        &pool,
        Arc::new(RecordingControl::observing()),
        Arc::new(FixedLauncher::without_agent(
            PANE,
            "the agent pane crashed while starting",
        )),
    );
    let results = dispatcher.drain().await;
    assert!(
        matches!(
            &results[..],
            [DispatchResult::Held { state: RunState::Degraded, detail, .. }]
                if detail == "LAUNCH_FAILED: the agent pane crashed while starting"
        ),
        "{results:?}"
    );
    let (report, detail) = degraded_report(&pool, &goal_id, false).await;
    let report = report.expect("the failure is reported");
    assert!(report.starts_with("실패: Write result.txt\n"), "{report}");
    assert_eq!(
        degraded_report(&pool, &goal_id, true).await.0,
        None,
        "never as waiting on setup"
    );
    assert_eq!(
        launch_hold(&detail),
        Some(LaunchHold::Failed(
            "the agent pane crashed while starting".into()
        ))
    );
    assert_eq!(
        holding_of(&pool, &goal_id, &detail).await,
        "'Write result.txt' 작업: ⛔ 실행 실패: the agent pane crashed while starting"
    );
    assert!(dispatcher.retry_config_failures().await.is_empty());
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Degraded);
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
    let launcher = refusing_launcher();
    let dispatcher = dispatcher(&pool, control.clone(), launcher.clone());
    fail_for_config(&dispatcher).await;
    let failed: String = sqlx::query_scalar(
        "SELECT instruction FROM supervisor_dispatches WHERE goal_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(&goal_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    // The owner installs an agent: the next launch succeeds.
    *launcher.agent_refusal.lock().unwrap() = None;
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
    assert_eq!(
        launcher.agents.lock().unwrap().len(),
        1,
        "exactly one agent pane was launched"
    );
}

#[tokio::test]
async fn three_failed_retries_leave_the_goal_degraded_with_no_fourth_attempt() {
    let pool = owner_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    let dispatcher = dispatcher(
        &pool,
        Arc::new(RecordingControl::observing()),
        refusing_launcher(),
    );
    fail_for_config(&dispatcher).await;
    for attempt in 1..=AUTO_RETRY_LIMIT {
        assert_eq!(
            dispatcher.retry_config_failures().await.len(),
            1,
            "attempt {attempt}"
        );
        fail_for_config(&dispatcher).await;
        assert_eq!(auto_retry_count(&pool, &goal_id).await.unwrap(), attempt);
        backdate_last_retry(&pool, &goal_id).await;
    }
    assert!(dispatcher.retry_config_failures().await.is_empty());
    let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
    assert_eq!(goal.run_state, RunState::Degraded);
    assert!(matches!(
        requeue_after_launch_failure(
            &pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &goal_id,
            goal.revision
        )
        .await,
        Err(SupervisorError::RetryNotDue { .. })
    ));
    assert_eq!(
        auto_retry_count(&pool, &goal_id).await.unwrap(),
        AUTO_RETRY_LIMIT
    );
    assert_eq!(
        dispatches(&pool, &goal_id).await,
        i64::from(AUTO_RETRY_LIMIT) + 1,
        "the first dispatch and three retries, no fourth"
    );
}

#[tokio::test]
async fn only_config_launch_failures_are_retried() {
    let pool = owner_pool().await;
    let dispatcher = dispatcher(
        &pool,
        Arc::new(RecordingControl::observing()),
        refusing_launcher(),
    );
    let mut untouched = Vec::new();
    for (message, to, detail) in [
        (
            "m-verifier",
            RunState::Degraded,
            "VERIFIER_FAILED: verify.sh exited 1",
        ),
        (
            "m-launch",
            RunState::Degraded,
            "LAUNCH_FAILED: lane sv-x is missing",
        ),
        (
            "m-lookalike",
            RunState::Degraded,
            "LAUNCH_FAILED_CONFIGURED: not the code",
        ),
        (
            "m-paused",
            RunState::Paused,
            "LAUNCH_FAILED_CONFIG: held by the owner",
        ),
        (
            "m-owner",
            RunState::AwaitingOwner,
            LEGACY_WORKSPACE_LAUNCH_FAILURE,
        ),
    ] {
        let goal_id = admit(&pool, message).await;
        transition_goal(
            &pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &goal_id,
            1,
            RunState::Ready,
            to,
            Some(detail),
        )
        .await
        .unwrap();
        untouched.push(goal_id);
    }
    // A launch held before LAUNCH_FAILED_CONFIG existed: the launcher's workspace error under
    // the plain LAUNCH_FAILED code.
    let legacy = admit(&pool, "m-legacy").await;
    let workspace_error = LEGACY_WORKSPACE_LAUNCH_FAILURE.trim_start_matches("LAUNCH_FAILED: ");
    let old = Dispatcher::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        Arc::new(RecordingControl::observing()),
        Arc::new(FixedLauncher::without_agent(PANE, workspace_error)),
        HOST,
    );
    assert!(matches!(
        &old.drain().await[..],
        [DispatchResult::Held { detail, .. }] if detail == LEGACY_WORKSPACE_LAUNCH_FAILURE
    ));

    let requeued = dispatcher.retry_config_failures().await;
    assert_eq!(
        requeued
            .iter()
            .map(|dispatch| dispatch.goal_id.clone())
            .collect::<Vec<_>>(),
        vec![legacy.clone()],
        "only the legacy workspace failure is a configuration failure"
    );
    for goal_id in &untouched {
        let goal = goal_of(&pool, goal_id).await.unwrap().unwrap();
        assert_ne!(goal.run_state, RunState::Ready, "{goal_id}");
        assert_eq!(auto_retry_count(&pool, goal_id).await.unwrap(), 0);
        if goal.run_state == RunState::Degraded {
            assert!(matches!(
                requeue_after_launch_failure(
                    &pool,
                    &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                    goal_id,
                    goal.revision
                )
                .await,
                Err(SupervisorError::RetryNotDue { .. })
            ));
        }
        assert_eq!(dispatches(&pool, goal_id).await, 1, "{goal_id}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_requeues_write_one_intent_and_one_retry() {
    let pool = file_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    fail_for_config(&dispatcher(
        &pool,
        Arc::new(RecordingControl::observing()),
        refusing_launcher(),
    ))
    .await;
    let revision = goal_of(&pool, &goal_id).await.unwrap().unwrap().revision;
    let (a, b) = tokio::join!(
        tokio::spawn({
            let (pool, goal_id) = (pool.clone(), goal_id.clone());
            async move {
                requeue_after_launch_failure(
                    &pool,
                    &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                    &goal_id,
                    revision,
                )
                .await
            }
        }),
        tokio::spawn({
            let (pool, goal_id) = (pool.clone(), goal_id.clone());
            async move {
                requeue_after_launch_failure(
                    &pool,
                    &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                    &goal_id,
                    revision,
                )
                .await
            }
        }),
    );
    let outcomes = [a.unwrap(), b.unwrap()];
    assert_eq!(
        outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
        1,
        "{outcomes:?}"
    );
    assert_eq!(ready_dispatches(&pool, &goal_id).await, 1);
    assert_eq!(auto_retry_count(&pool, &goal_id).await.unwrap(), 1);
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Ready);
}

#[tokio::test]
async fn a_stale_sweep_after_a_failed_retry_writes_nothing() {
    let pool = owner_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    let dispatcher = dispatcher(
        &pool,
        Arc::new(RecordingControl::observing()),
        refusing_launcher(),
    );
    fail_for_config(&dispatcher).await;
    // Sweep 2 reads its eligibility first, then stalls.
    let stale = config_failures_due(&pool).await.unwrap();
    let revision = goal_of(&pool, &goal_id).await.unwrap().unwrap().revision;
    assert_eq!(stale, vec![(goal_id.clone(), revision)]);

    // Sweep 1 requeues, and the launch fails back to degraded at the same revision.
    requeue_after_launch_failure(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal_id,
        revision,
    )
    .await
    .unwrap();
    fail_for_config(&dispatcher).await;
    let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
    assert_eq!(
        (goal.run_state, goal.revision),
        (RunState::Degraded, revision)
    );
    let before = dispatches(&pool, &goal_id).await;

    // Sweep 2 now runs its transaction on what it read before sweep 1.
    for (stale_goal, stale_revision) in stale {
        assert!(matches!(
            requeue_after_launch_failure(
                &pool,
                &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                &stale_goal,
                stale_revision
            )
            .await,
            Err(SupervisorError::RetryNotDue { .. })
        ));
    }
    assert_eq!(
        dispatches(&pool, &goal_id).await,
        before,
        "no intent was created"
    );
    assert_eq!(
        auto_retry_count(&pool, &goal_id).await.unwrap(),
        1,
        "no retry was consumed"
    );
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Degraded);
}

#[tokio::test]
async fn the_retry_record_is_removed_when_the_goal_ends() {
    let pool = owner_pool().await;
    let goal_id = admit(&pool, "m-1").await;
    let dispatcher = dispatcher(
        &pool,
        Arc::new(RecordingControl::observing()),
        refusing_launcher(),
    );
    fail_for_config(&dispatcher).await;
    assert_eq!(dispatcher.retry_config_failures().await.len(), 1);
    let revision = goal_of(&pool, &goal_id).await.unwrap().unwrap().revision;
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal_id,
        revision,
        RunState::Ready,
        RunState::Cancelled,
        Some("owner cancel"),
    )
    .await
    .unwrap();
    assert_eq!(auto_retry_count(&pool, &goal_id).await.unwrap(), 0);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM hub_meta WHERE key = 'supervisor.auto_retry.' || ?",
            &goal_id
        )
        .await,
        0
    );
}
