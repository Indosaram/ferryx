use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::*;
use crate::agent_control::{FixedLauncher, RecordingControl, LOCAL_HOST_ID};
use crate::goals::contract::RequirementSpec;
use crate::supervisor::admission::{
    submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
};
use crate::supervisor::completion::WORKER_BLOCKED;
use crate::supervisor::dispatcher::{DispatchResult, Dispatcher};
use crate::supervisor::{backlog, backlog_start};
use crate::supervisor::{provision_owner, transition_goal, ChannelProvider};

const OWNER: &str = "qa-owner";
/// Bound on every awaited signal. Reaching it fails the test; it never makes one pass.
const DEADLINE: Duration = Duration::from_secs(10);

type Started = (RunRequest, mpsc::Sender<RunEvent>);

struct FakeHost {
    runs: mpsc::UnboundedSender<Started>,
    stopped: Mutex<Vec<String>>,
    steers: AtomicBool,
    /// No harness can be started while this is set.
    signed_out: AtomicBool,
    /// What the hub told the harness: `steer <text>`, `answer <json>`, `stop <thread>`.
    calls: mpsc::UnboundedSender<String>,
}

#[async_trait]
impl AgentHost for FakeHost {
    async fn harnesses(&self) -> crate::error::Result<Vec<HarnessInfo>> {
        Ok(["alpha", "beta"]
            .into_iter()
            .map(|id| HarnessInfo {
                id: id.into(),
                label: id.into(),
                available: !self.signed_out.load(Ordering::SeqCst),
                unavailable_reason: self
                    .signed_out
                    .load(Ordering::SeqCst)
                    .then(|| "not_signed_in".to_owned()),
                steer: self.steers.load(Ordering::SeqCst),
                ..HarnessInfo::default()
            })
            .collect())
    }
    async fn run(&self, request: RunRequest) -> crate::error::Result<mpsc::Receiver<RunEvent>> {
        let (events, receiver) = mpsc::channel(8);
        let _ = self.runs.send((request, events));
        Ok(receiver)
    }
    async fn steer(&self, _thread: &str, text: &str) -> crate::error::Result<()> {
        let _ = self.calls.send(format!("steer {text}"));
        Ok(())
    }
    async fn answer(
        &self,
        _thread: &str,
        _request_id: &str,
        answer: Value,
    ) -> crate::error::Result<()> {
        let _ = self.calls.send(format!("answer {answer}"));
        Ok(())
    }
    async fn stop(&self, thread: &str) -> crate::error::Result<()> {
        self.stopped.lock().unwrap().push(thread.to_owned());
        let _ = self.calls.send(format!("stop {thread}"));
        Ok(())
    }
    async fn close(&self, _thread: &str) -> crate::error::Result<()> {
        Ok(())
    }
    async fn account_env(
        &self,
        _harness: &str,
        account: &str,
    ) -> crate::error::Result<Vec<(String, String)>> {
        match account {
            "work" => Ok(vec![("AGENT_HOME".into(), "/homes/work".into())]),
            other => Err(crate::error::HubError::config(format!(
                "no account {other}"
            ))),
        }
    }
}

struct Fixture {
    pool: SqlitePool,
    host: Arc<FakeHost>,
    queue: RunQueue,
    dispatcher: Dispatcher,
    runs: mpsc::UnboundedReceiver<Started>,
    ended: mpsc::UnboundedReceiver<String>,
    calls: mpsc::UnboundedReceiver<String>,
}

async fn fixture() -> Fixture {
    let pool = crate::storage::memory().await.unwrap();
    provision_owner(
        &pool,
        OWNER,
        "qa-supervisor",
        "qa:qa-supervisor",
        LOCAL_HOST_ID,
        "/work/qa/.git",
    )
    .await
    .unwrap();
    let (run_tx, runs) = mpsc::unbounded_channel();
    let (ended_tx, ended) = mpsc::unbounded_channel();
    let (call_tx, calls) = mpsc::unbounded_channel();
    let host = Arc::new(FakeHost {
        runs: run_tx,
        stopped: Mutex::default(),
        steers: AtomicBool::new(false),
        signed_out: AtomicBool::new(false),
        calls: call_tx,
    });
    let runtime = SupervisorRuntime::of_test_thread();
    let mut queue = RunQueue::new(pool.clone(), Arc::clone(&runtime), host.clone());
    queue.ended = Some(ended_tx);
    let dispatcher = Dispatcher::new(
        pool.clone(),
        runtime,
        Arc::new(RecordingControl::observing()),
        Arc::new(FixedLauncher::new("never-launched")),
        LOCAL_HOST_ID,
    )
    .with_run_queue(queue.clone());
    Fixture {
        pool,
        host,
        queue,
        dispatcher,
        runs,
        ended,
        calls,
    }
}

/// Drains one goal into a run that reported `thread`, once the queue recorded the start.
async fn start(f: &mut Fixture, thread: &str) -> (RunRequest, mpsc::Sender<RunEvent>) {
    let mut changes = f.queue.runtime.changes().subscribe();
    f.dispatcher.drain().await;
    let (request, events) = next(&mut f.runs).await;
    events
        .send(RunEvent::Started {
            thread: thread.into(),
        })
        .await
        .unwrap();
    let recorded = "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches
                     WHERE state = 'started' AND provider_session_id = ?)";
    until(&f.pool, &mut changes, recorded, thread).await;
    (request, events)
}

/// Waits, on goal change announcements, until `query` of `value` is true.
async fn until(
    pool: &SqlitePool,
    changes: &mut tokio::sync::broadcast::Receiver<Change>,
    query: &str,
    value: &str,
) {
    timeout(DEADLINE, async {
        while !sqlx::query_scalar::<_, bool>(query)
            .bind(value)
            .fetch_one(pool)
            .await
            .unwrap()
        {
            changes.recv().await.unwrap();
        }
    })
    .await
    .expect("the change in time");
}

/// What `correct_goal` leaves behind: a new revision with a ready intent.
async fn correct(f: &Fixture, goal: &str) {
    let revision = goal_of(&f.pool, goal).await.unwrap().unwrap().revision;
    let mut tx = f.pool.begin_write().await.unwrap();
    let revised = crate::supervisor::revise_goal_in(&mut tx, &f.queue.runtime, goal, revision)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO supervisor_dispatches(goal_id, goal_revision, ordinal, request_id,
                generation, instruction, state, created_at, updated_at)
         SELECT goal_id, ?, 1, 'corrected', generation, 'Write STEADY instead.', 'ready',
                created_at, updated_at
           FROM supervisor_dispatches WHERE goal_id = ? LIMIT 1",
    )
    .bind(revised.revision)
    .bind(goal)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    f.queue.runtime.changes().announce(goal);
}

async fn admit(pool: &SqlitePool, message_id: &str) -> String {
    let actor = ActorContext {
        principal: OWNER.into(),
        source_adapter: ChannelProvider::CLI,
        source_message_id: message_id.into(),
        source_body: "Create result.txt containing READY.".into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    };
    let work = SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: "Write result.txt".into(),
        instruction: "Create result.txt containing READY.".into(),
        requirements: vec![RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    };
    match submit_work(pool, &SupervisorRuntime::of_test_thread(), &actor, &work)
        .await
        .unwrap()
    {
        SubmitOutcome::Admitted(work) => work.receipt.goal_id,
        other => panic!("expected an admitted goal, got {other:?}"),
    }
}

async fn next<T>(receiver: &mut mpsc::UnboundedReceiver<T>) -> T {
    timeout(DEADLINE, receiver.recv())
        .await
        .expect("a signal in time")
        .expect("an open channel")
}

async fn end(events: &mpsc::Sender<RunEvent>, thread: &str, end: RunEnd) {
    events
        .send(RunEvent::Started {
            thread: thread.into(),
        })
        .await
        .unwrap();
    events.send(RunEvent::Ended(end)).await.unwrap();
}

async fn run_states(pool: &SqlitePool, goal: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT harness_id, state FROM supervisor_goal_runs WHERE goal_id = ? ORDER BY attempt",
    )
    .bind(goal)
    .fetch_all(pool)
    .await
    .unwrap()
}

const NO_AGENT_NOTICES: &str =
    "SELECT value FROM hub_meta WHERE key LIKE 'spend_notice:held-no-agent:%'";

async fn no_agent_notices(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(NO_AGENT_NOTICES)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn no_available_harness_for_a_minute_tells_the_owner_once_for_all_waiting_goals() {
    let mut f = fixture().await;
    f.host.signed_out.store(true, Ordering::SeqCst);
    let goal = admit(&f.pool, "m-1").await;
    admit(&f.pool, "m-2").await;
    f.dispatcher.drain().await;
    assert_eq!(no_agent_notices(&f.pool).await, Vec::<String>::new());
    // The stored start of the wait is moved two minutes back.
    sqlx::query(
        "UPDATE hub_meta SET value = printf('%d,%d', CAST(strftime('%s','now') AS INTEGER) - 120,
                CAST(strftime('%s','now') AS INTEGER))
          WHERE key = 'no_harness_since'",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    for _ in 0..2 {
        f.dispatcher.drain().await;
    }
    let messages = no_agent_notices(&f.pool).await;
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(messages[0].contains("alpha:"), "{messages:?}");
    assert!(messages[0].contains("beta:"), "{messages:?}");
    assert!(!messages[0].contains("not_signed_in"), "{messages:?}");

    f.host.signed_out.store(false, Ordering::SeqCst);
    start(&mut f, "thread-1").await;
    assert_eq!(run_states(&f.pool, &goal).await.len(), 1);
    // The unsent message is not sent once a run was admitted.
    assert_eq!(no_agent_notices(&f.pool).await, Vec::<String>::new());
}

#[tokio::test]
async fn a_listing_that_recovers_within_a_minute_says_nothing() {
    let mut f = fixture().await;
    f.host.signed_out.store(true, Ordering::SeqCst);
    admit(&f.pool, "m-1").await;
    f.dispatcher.drain().await;
    f.host.signed_out.store(false, Ordering::SeqCst);
    start(&mut f, "thread-1").await;
    assert_eq!(no_agent_notices(&f.pool).await, Vec::<String>::new());
    let waiting: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM hub_meta WHERE key = 'no_harness_since'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(waiting, 0);
}

#[tokio::test]
async fn a_full_harness_queues_the_goal_until_a_run_ends() {
    let mut f = fixture().await;
    sqlx::query(
        "INSERT INTO supervisor_harness_limits(harness_id, max_running) VALUES('alpha', 1)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    admit(&f.pool, "m-1").await;
    admit(&f.pool, "m-2").await;
    let results = f.dispatcher.drain().await;
    assert!(
        matches!(
            results.as_slice(),
            [DispatchResult::Launched { .. }, DispatchResult::Skipped { code, .. }] if code == RUN_QUEUED
        ),
        "{results:?}"
    );
    let waiting: (String, Option<String>) = sqlx::query_as(
        "SELECT g.goal_id, r.queued_reason FROM supervisor_goals g
           JOIN supervisor_goal_runs r ON r.goal_id = g.goal_id
          WHERE g.run_state = 'ready' AND r.state = 'queued'",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(waiting.1.is_some());

    let (_, events) = next(&mut f.runs).await;
    end(
        &events,
        "thread-1",
        RunEnd::Succeeded {
            response: "done".into(),
        },
    )
    .await;
    let first = next(&mut f.ended).await;
    assert_eq!(
        run_states(&f.pool, &first).await,
        [("alpha".into(), "succeeded".into())]
    );

    let results = f.dispatcher.drain().await;
    assert!(
        matches!(results.as_slice(), [DispatchResult::Launched { .. }]),
        "{results:?}"
    );
    next(&mut f.runs).await;
    assert_eq!(
        run_states(&f.pool, &waiting.0).await,
        [("alpha".into(), "running".into())]
    );
}

#[tokio::test]
async fn a_run_that_succeeds_lifts_the_quota_block_of_its_lane() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (_, events) = start(&mut f, "thread-1").await;
    let lane = crate::spend_guard::lane_of_goal(&f.pool, &goal)
        .await
        .unwrap()
        .unwrap();
    crate::spend_guard::mark_quota_blocked(&f.pool, &lane, "429", 1)
        .await
        .unwrap();
    assert!(crate::spend_guard::lane_quota_blocked(&f.pool, &lane).await);
    // The start is reported already, and a run starts once.
    events
        .send(RunEvent::Ended(RunEnd::Succeeded {
            response: "done".into(),
        }))
        .await
        .unwrap();
    next(&mut f.ended).await;
    assert!(!crate::spend_guard::lane_quota_blocked(&f.pool, &lane).await);
}

#[tokio::test]
async fn a_failed_goal_is_retried_twice_then_held_for_the_owner() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    for (attempt, harness) in ["alpha", "alpha", "beta"].into_iter().enumerate() {
        let results = f.dispatcher.drain().await;
        assert!(
            matches!(results.as_slice(), [DispatchResult::Launched { .. }]),
            "{results:?}"
        );
        let (request, events) = next(&mut f.runs).await;
        assert_eq!(request.harness_id, harness);
        assert_eq!(request.prompt.contains("E_BOOM"), attempt > 0);
        let failed = RunEnd::Failed {
            code: "E_BOOM".into(),
            message: "it broke".into(),
        };
        end(&events, &format!("thread-{attempt}"), failed).await;
        next(&mut f.ended).await;
    }
    let held = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(held.run_state, RunState::AwaitingOwner);
    assert!(f.dispatcher.drain().await.is_empty());
}

/// Queues one backlog item and starts its first goal.
async fn backlog_item(f: &Fixture) -> (String, String) {
    let work = SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: "Write result.txt".into(),
        instruction: "Create result.txt containing READY.".into(),
        requirements: vec![RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    };
    let item = backlog::add(&f.pool, &work, 0, None).await.unwrap();
    pass(f).await;
    let started = backlog::get(&f.pool, &item.item_id).await.unwrap().unwrap();
    (item.item_id, started.goal_id.unwrap())
}

async fn pass(f: &Fixture) {
    backlog_start::tick(&f.pool, &f.queue.runtime)
        .await
        .unwrap();
}

/// Fails every run of the one dispatchable goal until no harness is left to try.
async fn fail_for_good(f: &mut Fixture, goal: &str) {
    for attempt in 0..3 {
        f.dispatcher.drain().await;
        let (_, events) = next(&mut f.runs).await;
        let failed = RunEnd::Failed {
            code: "E_BOOM".into(),
            message: "it broke".into(),
        };
        end(&events, &format!("{goal}-{attempt}"), failed).await;
        next(&mut f.ended).await;
    }
    let held = goal_of(&f.pool, goal).await.unwrap().unwrap();
    assert!(
        run_failed_for_good(held.run_state, held.state_detail.as_deref()),
        "{held:?}"
    );
}

async fn told(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT text FROM supervisor_app_transcript")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_backlog_goal_that_fails_for_good_is_queued_once_more_then_asks() {
    let mut f = fixture().await;
    let (item_id, first) = backlog_item(&f).await;

    fail_for_good(&mut f, &first).await;
    assert_eq!(told(&f.pool).await, Vec::<String>::new());
    pass(&f).await;

    let retried = backlog::get(&f.pool, &item_id).await.unwrap().unwrap();
    assert_eq!(retried.state, backlog::State::Started);
    assert_eq!(retried.attempts, 1);
    let second = retried.goal_id.unwrap();
    assert_ne!(second, first);
    let replaced = goal_of(&f.pool, &first).await.unwrap().unwrap();
    assert_eq!(replaced.run_state, RunState::Cancelled);

    fail_for_good(&mut f, &second).await;
    pass(&f).await;
    pass(&f).await;

    let asking = backlog::get(&f.pool, &item_id).await.unwrap().unwrap();
    assert_eq!(asking.state, backlog::State::Question);
    assert_eq!(asking.attempts, 2);
    let messages = told(&f.pool).await;
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(messages[0].contains("it broke"), "{messages:?}");
}

#[tokio::test]
async fn a_backlog_goal_waiting_on_a_run_question_is_left_to_the_owner() {
    let mut f = fixture().await;
    let (item_id, goal) = backlog_item(&f).await;
    start(&mut f, "thread-1").await;
    let running = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    let question = format!("{WORKER_BLOCKED}: which word?");
    let before = transition_goal(
        &f.pool,
        &f.queue.runtime,
        &goal,
        running.revision,
        running.run_state,
        RunState::AwaitingOwner,
        Some(&question),
    )
    .await
    .unwrap();

    pass(&f).await;

    let item = backlog::get(&f.pool, &item_id).await.unwrap().unwrap();
    assert_eq!(item.state, backlog::State::Started);
    assert_eq!(item.attempts, 0);
    assert_eq!(item.goal_id.as_deref(), Some(goal.as_str()));
    let after = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(after, before);
}

#[tokio::test]
async fn a_run_needs_no_hub_tool_to_report_or_to_ask_the_owner() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    f.dispatcher.drain().await;
    let (request, events) = next(&mut f.runs).await;
    assert!(!request.prompt.contains("lane_"), "{}", request.prompt);
    let asked = RunEnd::Succeeded {
        response: "**Owner question:** Which port?".into(),
    };
    end(&events, "thread-1", asked).await;
    next(&mut f.ended).await;
    let lane: String =
        sqlx::query_scalar("SELECT lane_key FROM supervisor_goals WHERE goal_id = ?")
            .bind(&goal)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        crate::lanes::ask::open_question(&f.pool, &lane, 0)
            .await
            .unwrap()
            .as_deref(),
        Some("Which port?")
    );
}

#[tokio::test]
async fn a_harness_nobody_signed_in_to_is_skipped_without_using_up_the_retries() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    for (attempt, (harness, message)) in [
        ("alpha", "Not logged in"),
        ("beta", "it broke"),
        ("beta", "it broke"),
    ]
    .into_iter()
    .enumerate()
    {
        f.dispatcher.drain().await;
        let (request, events) = next(&mut f.runs).await;
        assert_eq!(request.harness_id, harness);
        let failed = RunEnd::Failed {
            code: "E_RUN".into(),
            message: message.into(),
        };
        end(&events, &format!("thread-{attempt}"), failed).await;
        next(&mut f.ended).await;
    }
    let held = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(held.run_state, RunState::AwaitingOwner);
}

#[tokio::test]
async fn a_restart_stops_the_live_run_before_queueing_the_goal_again() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    f.dispatcher.drain().await;
    let (_, events) = next(&mut f.runs).await;
    let mut changes = f.queue.runtime.changes().subscribe();
    events
        .send(RunEvent::Started {
            thread: "thread-1".into(),
        })
        .await
        .unwrap();
    while goal_of(&f.pool, &goal).await.unwrap().unwrap().run_state != RunState::Running {
        timeout(DEADLINE, changes.recv()).await.unwrap().unwrap();
    }
    // The owning process ends: its task is gone, its row still says running.
    drop(f.dispatcher);

    f.queue.recover().await.unwrap();

    assert_eq!(*f.host.stopped.lock().unwrap(), ["thread-1"]);
    assert_eq!(
        run_states(&f.pool, &goal).await,
        [("alpha".into(), "stopped".into())]
    );
    let queued = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(queued.run_state, RunState::Ready);
}

#[tokio::test]
async fn a_run_reports_as_itself_and_its_usage_and_response_are_kept() {
    let mut f = fixture().await;
    sqlx::query("INSERT INTO supervisor_usage_limits(scope, max_tokens) VALUES('day', 10)")
        .execute(&f.pool)
        .await
        .unwrap();
    let goal = admit(&f.pool, "m-1").await;
    let (request, events) = start(&mut f, "thread-1").await;
    let run: String = sqlx::query_scalar("SELECT run_id FROM supervisor_goal_runs")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(request.env, [("FERRYX_SESSION_ID".to_owned(), run)]);
    for tokens in [6, 7] {
        events.send(RunEvent::Usage { tokens }).await.unwrap();
    }
    let response = "result.txt written".to_owned();
    events
        .send(RunEvent::Ended(RunEnd::Succeeded {
            response: response.clone(),
        }))
        .await
        .unwrap();
    next(&mut f.ended).await;
    let used: i64 = sqlx::query_scalar("SELECT tokens FROM supervisor_run_usage")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(used, 13);
    assert_eq!(
        final_response(&f.pool, &goal).await.unwrap(),
        Some(response)
    );

    admit(&f.pool, "m-2").await;
    let results = f.dispatcher.drain().await;
    assert!(
        matches!(results.as_slice(), [DispatchResult::Skipped { code, .. }] if code == RUN_QUEUED),
        "{results:?}"
    );
}

async fn ask(f: &mut Fixture, goal: &str, events: &mpsc::Sender<RunEvent>) -> String {
    let mut changes = f.queue.runtime.changes().subscribe();
    events
        .send(RunEvent::NeedsAnswer {
            request_id: "q-1".into(),
            prompt: serde_json::json!({
                "request_kind": "question",
                "title": "Which word?",
                "options": [{"optionId": "a", "name": "READY"}, {"optionId": "b", "name": "STEADY"}],
            }),
        })
        .await
        .unwrap();
    let waiting = "SELECT COALESCE(instr(state_detail, 'RUN_NEEDS_ANSWER') = 1, 0)
                     FROM supervisor_goals WHERE goal_id = ?";
    until(&f.pool, &mut changes, waiting, goal).await;
    sqlx::query_scalar("SELECT json_extract(value, '$.code') FROM hub_meta WHERE key = ?")
        .bind(format!("run_question:{goal}"))
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_question_is_answered_by_its_code_and_the_run_goes_on() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (_, events) = start(&mut f, "thread-1").await;
    let code = ask(&mut f, &goal, &events).await;
    assert!(f.queue.answer_by_code(&code, "2").await.unwrap().is_some());
    assert_eq!(next(&mut f.calls).await, r#"answer {"optionId":"b"}"#);
    assert!(f.queue.answer_by_code(&code, "2").await.unwrap().is_none());
}

#[tokio::test]
async fn a_question_of_a_run_lost_in_a_restart_is_closed() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (_, events) = start(&mut f, "thread-1").await;
    let code = ask(&mut f, &goal, &events).await;
    f.queue.recover().await.unwrap();
    assert!(f.queue.answer_by_code(&code, "1").await.unwrap().is_none());
}

#[tokio::test]
async fn a_command_of_a_run_waits_for_the_owner_and_is_refused_when_the_run_ends() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (request, events) = start(&mut f, "thread-1").await;
    let asking = "SELECT EXISTS(SELECT 1 FROM supervisor_goals
                   WHERE goal_id = ? AND instr(state_detail, 'RUN_NEEDS_ANSWER') = 1)";
    let ask = |queue: RunQueue| {
        let (goal, run) = (goal.clone(), request.run_id.clone());
        tokio::spawn(async move { queue.ask_command(&goal, &run, "git push origin x").await })
    };

    let mut changes = f.queue.runtime.changes().subscribe();
    let asked = ask(f.queue.clone());
    until(&f.pool, &mut changes, asking, &goal).await;
    let code: String = sqlx::query_scalar(
        "SELECT json_extract(value, '$.code') FROM hub_meta WHERE instr(key, 'run_question:') = 1",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(f.queue.answer_by_code(&code, "1").await.unwrap().is_some());
    assert!(timeout(DEADLINE, asked).await.unwrap().unwrap().unwrap());

    let asked = ask(f.queue.clone());
    until(&f.pool, &mut changes, asking, &goal).await;
    events
        .send(RunEvent::Ended(RunEnd::Succeeded {
            response: "done".into(),
        }))
        .await
        .unwrap();
    assert!(!timeout(DEADLINE, asked).await.unwrap().unwrap().unwrap());
}

#[tokio::test]
async fn a_correction_is_steered_into_a_run_that_can_take_it() {
    let mut f = fixture().await;
    f.host.steers.store(true, Ordering::SeqCst);
    let goal = admit(&f.pool, "m-1").await;
    let (_, events) = start(&mut f, "thread-1").await;
    correct(&f, &goal).await;
    assert_eq!(next(&mut f.calls).await, "steer Write STEADY instead.");
    events
        .send(RunEvent::Ended(RunEnd::Succeeded {
            response: "done".into(),
        }))
        .await
        .unwrap();
    next(&mut f.ended).await;
    let state: String = sqlx::query_scalar(
        "SELECT state FROM supervisor_dispatches WHERE request_id = 'corrected'",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(state, "settled");
}

#[tokio::test]
async fn a_correction_restarts_a_run_that_cannot_be_steered() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (_, events) = start(&mut f, "thread-1").await;
    correct(&f, &goal).await;
    assert_eq!(next(&mut f.calls).await, "stop thread-1");
    events.send(RunEvent::Ended(RunEnd::Stopped)).await.unwrap();
    next(&mut f.ended).await;
    f.dispatcher.drain().await;
    let (request, _events) = next(&mut f.runs).await;
    assert!(request.prompt.contains("result.txt containing READY"));
    assert!(request.prompt.contains("Write STEADY instead."));
}

/// Every launch waits for a second one, so launches that queue behind each other never finish.
struct PairedLauncher(tokio::sync::Barrier);

#[async_trait]
impl crate::agent_control::TaskLauncher for PairedLauncher {
    async fn launch_pane(&self, _cwd: &str, _command: &[String]) -> crate::error::Result<String> {
        unreachable!("a supervisor goal launches an agent pane")
    }

    async fn launch_agent_pane(
        &self,
        _cwd: &str,
    ) -> crate::error::Result<crate::agent_control::LaunchedAgent> {
        let session = if self.0.wait().await.is_leader() {
            "pane-a"
        } else {
            "pane-b"
        };
        Ok(crate::agent_control::LaunchedAgent {
            agent: "fixed".into(),
            session_id: session.into(),
            hold: None,
        })
    }
}

#[tokio::test]
async fn pane_launches_start_side_by_side() {
    let f = fixture().await;
    admit(&f.pool, "m-1").await;
    admit(&f.pool, "m-2").await;
    let dispatcher = Dispatcher::new(
        f.pool.clone(),
        SupervisorRuntime::of_test_thread(),
        Arc::new(RecordingControl::observing()),
        Arc::new(PairedLauncher(tokio::sync::Barrier::new(2))),
        LOCAL_HOST_ID,
    );
    let results = timeout(DEADLINE, dispatcher.drain())
        .await
        .expect("both launches under way at once");
    assert_eq!(results.len(), 2, "{results:?}");
}

#[tokio::test]
async fn a_run_signs_in_as_the_account_it_names_and_waits_when_there_is_none() {
    let mut f = fixture().await;
    for (message, account) in [("m-1", "work"), ("m-2", "gone")] {
        let goal = admit(&f.pool, message).await;
        let mut tx = f.pool.begin_write().await.unwrap();
        request_harness(&mut tx, &goal, "alpha", account)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let (request, _events) = start(&mut f, "th-1").await;
    assert!(request
        .env
        .contains(&("AGENT_HOME".into(), "/homes/work".into())));
    assert!(f.runs.try_recv().is_err(), "the other waits");
    crate::spend_guard::send_notices(&f.pool, "slack:C:U")
        .await
        .unwrap();
    let told = told_of_gone(&f.pool).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("no account gone"), "{told:?}");
}

/// The messages for the owner about `gone` that were not taken back.
async fn told_of_gone(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT text FROM chat_outbox WHERE cancelled_at IS NULL AND instr(text, 'gone') > 0",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_owner_is_told_when_the_agent_he_named_cannot_start() {
    let f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, created_at)
         VALUES('named', ?, 1, 'gone', 'queued', 'now')",
    )
    .bind(&goal)
    .execute(&f.pool)
    .await
    .unwrap();
    for _ in 0..2 {
        f.dispatcher.drain().await;
        crate::spend_guard::send_notices(&f.pool, "slack:C:U")
            .await
            .unwrap();
    }
    let told = told_of_gone(&f.pool).await;
    assert_eq!(told.len(), 1, "{told:?}");
}

#[tokio::test]
async fn a_review_run_takes_a_slot_but_is_never_recovered() {
    let f = fixture().await;
    sqlx::query(
        "INSERT INTO supervisor_harness_limits(harness_id, max_running) VALUES('alpha', 1)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let goal = admit(&f.pool, "m-1").await;
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, fap_thread, state, created_at)
         VALUES('review:g:r1:head:1', ?, 7, 'alpha', 'review-thread', 'running', 'now')",
    )
    .bind(&goal)
    .execute(&f.pool)
    .await
    .unwrap();
    f.queue.recover().await.unwrap();
    let results = f.dispatcher.drain().await;
    assert!(
        matches!(results.as_slice(), [DispatchResult::Skipped { code, .. }] if code == RUN_QUEUED),
        "{results:?}"
    );
    assert!(f.host.stopped.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stopping_everything_never_treats_a_run_thread_as_a_pane() {
    let mut f = fixture().await;
    admit(&f.pool, "m-1").await;
    let _run = start(&mut f, "thread-1").await;
    // No host and no agent control are installed here, so each thing it tries to stop is named.
    let outcome = crate::supervisor::owner_commands::stop_all(&f.pool)
        .await
        .unwrap();
    assert!(
        matches!(outcome.failed.as_slice(), [why] if why.starts_with("run ")),
        "{outcome:?}"
    );
}

#[test]
fn write_scopes_overlap_by_path_prefix() {
    let scope = |entries: &[&str]| entries.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>();
    assert!(scopes_overlap(&scope(&["src/"]), &scope(&["./src/a.rs"])));
    assert!(scopes_overlap(
        &scope(&["ui/src/**"]),
        &scope(&["ui\\src\\lib"])
    ));
    assert!(scopes_overlap(&scope(&["."]), &scope(&["docs"])));
    assert!(!scopes_overlap(&scope(&["src/a"]), &scope(&["src/ab"])));
    assert!(!scopes_overlap(&scope(&[]), &scope(&["src"])));
}

#[test]
fn an_unavailable_harness_keeps_every_surface_and_its_next_action() {
    let told = |reason: &str| {
        let harness = HarnessInfo {
            id: "alpha".into(),
            unavailable_reason: Some(reason.to_owned()),
            ..HarnessInfo::default()
        };
        super::why_none(&[harness], &[])
    };

    let one = told("not_signed_in: run alpha login");
    assert!(one.contains("run alpha login"), "{one}");
    assert!(!one.contains("not_signed_in"), "{one}");

    let two = told("mystery_code: restart alpha; not_located: install alpha");
    assert!(two.contains("restart alpha"), "{two}");
    assert!(two.contains("install alpha"), "{two}");
    assert!(!two.contains("mystery_code"), "{two}");

    let bare = told("not_located");
    assert!(!bare.contains("not_located"), "{bare}");
}
