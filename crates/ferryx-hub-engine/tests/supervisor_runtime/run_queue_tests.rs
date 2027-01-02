use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::mpsc;
use tokio::time::timeout;

use ferryx_hub_core::agent_control::{RecordingControl, LOCAL_HOST_ID};
use ferryx_hub_core::storage::WriteTx as _;
use ferryx_hub_engine::goals::contract::RequirementSpec;
use ferryx_hub_engine::supervisor::admission::{
    submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
};
use ferryx_hub_engine::supervisor::changes::Change;
use ferryx_hub_engine::supervisor::completion::WORKER_BLOCKED;
use ferryx_hub_engine::supervisor::dispatcher::{DispatchResult, Dispatcher};
use ferryx_hub_engine::supervisor::goal_of;
use ferryx_hub_engine::supervisor::orchestration::AgentHost;
use ferryx_hub_engine::supervisor::orchestration::HarnessInfo;
use ferryx_hub_engine::supervisor::orchestration::RunEnd;
use ferryx_hub_engine::supervisor::orchestration::RunEvent;
use ferryx_hub_engine::supervisor::orchestration::RunRequest;
use ferryx_hub_engine::supervisor::pane_host::tests::TempDir;
use ferryx_hub_engine::supervisor::run_queue::pane::agent_panes::{self, AgentPanes};
use ferryx_hub_engine::supervisor::run_queue::*;
use ferryx_hub_engine::supervisor::RunState;
use ferryx_hub_engine::supervisor::SupervisorRuntime;
use ferryx_hub_engine::supervisor::{backlog, backlog_start, provision_owner, ChannelProvider};
use ferryx_hub_work::store::{self, Context};
use ferryx_hub_work::{Attempt, BlockKind, Command, SendResolution};

pub(crate) const OWNER: &str = "qa-owner";
/// Bound on every awaited signal. Reaching it fails the test; it never makes one pass.
const DEADLINE: Duration = Duration::from_secs(10);

type Started = (RunRequest, mpsc::Sender<RunEvent>);

struct FakeHost {
    runs: mpsc::UnboundedSender<Started>,
    stopped: Mutex<Vec<String>>,
    steers: AtomicBool,
    /// No harness can be started while this is set.
    signed_out: AtomicBool,
    /// While set, a run is announced on `runs` but its start never answers: a hand-over still under
    /// way when the hub stops.
    park_runs: AtomicBool,
    /// The harness refuses a correction into its running turn while this is set.
    refuses_steer: AtomicBool,
    /// What the hub told the harness: `steer <text>`, `answer <json>`, `stop <thread>`.
    calls: mpsc::UnboundedSender<String>,
}

#[async_trait]
impl AgentHost for FakeHost {
    async fn harnesses(&self) -> ferryx_hub_core::error::Result<Vec<HarnessInfo>> {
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
    async fn run(
        &self,
        request: RunRequest,
    ) -> ferryx_hub_core::error::Result<mpsc::Receiver<RunEvent>> {
        let (events, receiver) = mpsc::channel(8);
        let _ = self.runs.send((request, events));
        if self.park_runs.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(receiver)
    }
    async fn steer(&self, _thread: &str, text: &str) -> ferryx_hub_core::error::Result<()> {
        let _ = self.calls.send(format!("steer {text}"));
        if self.refuses_steer.load(Ordering::SeqCst) {
            return Err(ferryx_hub_core::error::HubError::config(
                "the turn takes no input",
            ));
        }
        Ok(())
    }
    async fn answer(
        &self,
        _thread: &str,
        _request_id: &str,
        answer: Value,
    ) -> ferryx_hub_core::error::Result<()> {
        let _ = self.calls.send(format!("answer {answer}"));
        Ok(())
    }
    async fn stop(&self, thread: &str) -> ferryx_hub_core::error::Result<()> {
        self.stopped.lock().unwrap().push(thread.to_owned());
        let _ = self.calls.send(format!("stop {thread}"));
        Ok(())
    }
    async fn close(&self, _thread: &str) -> ferryx_hub_core::error::Result<()> {
        Ok(())
    }
    async fn account_env(
        &self,
        _harness: &str,
        account: &str,
    ) -> ferryx_hub_core::error::Result<Vec<(String, String)>> {
        match account {
            "work" => Ok(vec![("AGENT_HOME".into(), "/homes/work".into())]),
            other => Err(ferryx_hub_core::error::HubError::config(format!(
                "no account {other}"
            ))),
        }
    }
}

struct Fixture {
    runtime: Arc<SupervisorRuntime>,
    pool: SqlitePool,
    host: Arc<FakeHost>,
    panes: Arc<AgentPanes>,
    _guards: TempDir,
    queue: RunQueue,
    dispatcher: Dispatcher,
    runs: mpsc::UnboundedReceiver<Started>,
    ended: mpsc::UnboundedReceiver<String>,
    calls: mpsc::UnboundedReceiver<String>,
}

async fn fixture() -> Fixture {
    fixture_at("/work/qa/.git").await
}

/// The fixture with the owner's project checked out at `repo` (its `.git`) on this machine.
async fn fixture_at(repo: &str) -> Fixture {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    provision_owner(
        &pool,
        OWNER,
        "qa-supervisor",
        "qa:qa-supervisor",
        LOCAL_HOST_ID,
        repo,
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
        park_runs: AtomicBool::new(false),
        refuses_steer: AtomicBool::new(false),
        calls: call_tx,
    });
    let runtime = SupervisorRuntime::of_test_thread();
    let guards = TempDir::new("run-queue-guards");
    let (workers, panes) = agent_panes::workers(host.clone(), &pool, &guards.0);
    let mut queue = RunQueue::new(pool.clone(), Arc::clone(&runtime))
        .with_panes(workers.launcher().expect("the test's panes"));
    queue.ended = Some(ended_tx);
    let dispatcher = Dispatcher::new(
        pool.clone(),
        Arc::clone(&runtime),
        Arc::new(RecordingControl::observing()),
        queue.clone(),
        LOCAL_HOST_ID,
    );
    Fixture {
        pool,
        runtime,
        host,
        panes,
        _guards: guards,
        queue,
        dispatcher,
        runs,
        ended,
        calls,
    }
}

/// Drains one goal into a run in a pane whose agent reported `thread`, once the queue recorded
/// the start.
async fn start(f: &mut Fixture, thread: &str) -> (RunRequest, mpsc::Sender<RunEvent>) {
    let mut changes = f.runtime.changes().subscribe();
    f.dispatcher.drain().await;
    let (request, events) = next(&mut f.runs).await;
    events
        .send(RunEvent::Started {
            thread: thread.into(),
        })
        .await
        .unwrap();
    let recorded = "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches
                     WHERE state = 'started' AND run_id = ?)";
    until(&f.pool, &mut changes, recorded, &request.run_id).await;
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

/// The owner's correction: a new revision with a ready intent.
async fn correct(f: &Fixture, goal: &str) {
    let revision = goal_of(&f.pool, goal).await.unwrap().unwrap().revision;
    let context = Context {
        revocations: f.runtime.revocations(),
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    let correction = Command::Correct {
        revision: u64::try_from(revision).unwrap(),
        text: "Write STEADY instead.".to_owned(),
    };
    store::apply(&f.pool, &context, goal, correction)
        .await
        .unwrap();
    f.runtime.changes().announce(goal);
}

pub(crate) async fn admit(pool: &SqlitePool, message_id: &str) -> String {
    admit_with(pool, message_id, "Create result.txt containing READY.").await
}

async fn admit_with(pool: &SqlitePool, message_id: &str, body: &str) -> String {
    let actor = ActorContext {
        principal: OWNER.into(),
        source_adapter: ChannelProvider::CLI,
        source_message_id: message_id.into(),
        source_body: body.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    };
    let work = SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: "Write result.txt".into(),
        instruction: body.into(),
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

pub(crate) async fn command(pool: &SqlitePool, goal: &str, command: Command) {
    let revocations = Default::default();
    let context = Context {
        revocations: &revocations,
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    store::apply(pool, &context, goal, command).await.unwrap();
}

async fn owner_notices(pool: &SqlitePool, goal: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM work_outbox WHERE goal_id = ?")
        .bind(goal)
        .fetch_one(pool)
        .await
        .unwrap()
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

/// The open blocks of `goal` as `(kind, detail)`.
async fn open_blocks(pool: &SqlitePool, goal: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT kind, ifnull(detail, '') FROM work_blocks
          WHERE goal_id = ? AND closed_at_ms IS NULL ORDER BY block_id",
    )
    .bind(goal)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn with_no_available_harness_the_goal_holds_one_capacity_block_until_it_is_claimed() {
    let mut f = fixture().await;
    f.host.signed_out.store(true, Ordering::SeqCst);
    let goal = admit(&f.pool, "m-1").await;
    for _ in 0..2 {
        f.dispatcher.drain().await;
    }
    let blocks = open_blocks(&f.pool, &goal).await;
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    let (kind, detail) = &blocks[0];
    assert_eq!(kind, "capacity");
    assert!(detail.contains("alpha:"), "{detail}");
    assert!(detail.contains("beta:"), "{detail}");
    assert!(!detail.contains("not_signed_in"), "{detail}");

    f.host.signed_out.store(false, Ordering::SeqCst);
    start(&mut f, "thread-1").await;
    assert_eq!(open_blocks(&f.pool, &goal).await, []);
    assert_eq!(run_states(&f.pool, &goal).await.len(), 1);
}

#[tokio::test]
async fn a_launch_no_agent_can_make_holds_the_goal_for_setup_without_counting_a_try() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    // The other agent was refused before, so the one refused now is the last.
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, failure, created_at)
         VALUES('earlier', ?, 1, 'beta', 'failed', 'NOT_SENT: PANE_AGENT_NOT_INSTALLED', 'now')",
    )
    .bind(&goal)
    .execute(&f.pool)
    .await
    .unwrap();
    f.panes.refuse_launches(Some(
        ferryx_hub_engine::supervisor::pane_host::AGENT_NOT_INSTALLED,
    ));
    let notices = owner_notices(&f.pool, &goal).await;

    f.dispatcher.drain().await;
    next(&mut f.ended).await;

    let blocks = open_blocks(&f.pool, &goal).await;
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert_eq!(blocks[0].0, "setup_missing");
    assert_eq!(owner_notices(&f.pool, &goal).await, notices + 1);
    let (phase, retry_at): (String, Option<i64>) =
        sqlx::query_as("SELECT phase, retry_not_before_ms FROM supervisor_goals WHERE goal_id = ?")
            .bind(&goal)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!((phase.as_str(), retry_at), ("queued", None));
    assert!(f.runs.try_recv().is_err(), "nothing reached an agent");
}

/// Work runs without the harness host: the agents come from the pane host, and with none
/// installed the goal waits, says why, and nothing is launched.
#[tokio::test]
async fn with_no_agent_installed_the_goal_waits_with_the_reason_and_nothing_launches() {
    use ferryx_hub_engine::supervisor::pane_host::tests::{launcher, FakeHost as PaneFake};
    let f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let panes = Arc::new(PaneFake::default());
    let guards = TempDir::new("run-queue-no-agents");
    let queue = RunQueue::new(f.pool.clone(), Arc::clone(&f.runtime))
        .with_panes(Arc::new(launcher(&f.pool, &guards, Arc::clone(&panes))));
    let dispatcher = Dispatcher::new(
        f.pool.clone(),
        Arc::clone(&f.runtime),
        Arc::new(RecordingControl::observing()),
        queue,
        LOCAL_HOST_ID,
    );
    let results = dispatcher.drain().await;
    assert!(
        matches!(results.as_slice(), [DispatchResult::Skipped { code, .. }] if code == RUN_QUEUED),
        "{results:?}"
    );
    assert!(panes.state().launches.is_empty());
    let reason: Option<String> = sqlx::query_scalar(
        "SELECT queued_reason FROM supervisor_goal_runs WHERE goal_id = ? AND state = 'queued'",
    )
    .bind(&goal)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(
        reason
            .as_deref()
            .is_some_and(|why| why.starts_with(RUN_QUEUED)),
        "{reason:?}"
    );
    let waiting = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(waiting.run_state, RunState::Ready);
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
    let (second, events) = next(&mut f.runs).await;
    let mut changes = f.runtime.changes().subscribe();
    events
        .send(RunEvent::Started {
            thread: "thread-2".into(),
        })
        .await
        .unwrap();
    let recorded = "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches
                     WHERE state = 'started' AND run_id = ?)";
    until(&f.pool, &mut changes, recorded, &second.run_id).await;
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
    let lane = ferryx_hub_engine::spend_guard::lane_of_goal(&f.pool, &goal)
        .await
        .unwrap()
        .unwrap();
    ferryx_hub_engine::spend_guard::mark_quota_blocked(&f.pool, &lane, "429", 1)
        .await
        .unwrap();
    assert!(ferryx_hub_engine::spend_guard::lane_quota_blocked(&f.pool, &lane).await);
    // The start is reported already, and a run starts once.
    events
        .send(RunEvent::Ended(RunEnd::Succeeded {
            response: "done".into(),
        }))
        .await
        .unwrap();
    next(&mut f.ended).await;
    assert!(!ferryx_hub_engine::spend_guard::lane_quota_blocked(&f.pool, &lane).await);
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
    backlog_start::tick(&f.pool, &SupervisorRuntime::of_test_thread())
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
        run_failed_for_good(&f.pool, goal).await.unwrap(),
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
    let question = Command::OpenBlock {
        kind: BlockKind::OwnerDecision,
        reference: None,
        detail: Some(format!("{WORKER_BLOCKED}: which word?")),
    };
    command(&f.pool, &goal, question).await;
    // The hold stops the live run; its end is recorded before the pass is observed.
    next(&mut f.ended).await;
    let before = goal_of(&f.pool, &goal).await.unwrap().unwrap();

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
        ferryx_hub_engine::lanes::ask::open_question(&f.pool, &lane, 0)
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
async fn an_owner_question_that_cannot_be_recorded_keeps_the_run_to_be_read_again() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (_, events) = start(&mut f, "thread-1").await;
    sqlx::query(
        "CREATE TRIGGER cut BEFORE INSERT ON lane_reports
         BEGIN SELECT RAISE(ABORT, 'INJECTED'); END",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    events
        .send(RunEvent::Ended(RunEnd::Succeeded {
            response: "Owner question: which branch?".into(),
        }))
        .await
        .unwrap();
    next(&mut f.ended).await;
    assert_eq!(pane_of(&f.pool, &goal).await.1.as_deref(), Some("open"));
    assert_eq!(
        run_states(&f.pool, &goal).await,
        [("alpha".into(), "running".into())]
    );
    sqlx::query("DROP TRIGGER cut")
        .execute(&f.pool)
        .await
        .unwrap();

    f.queue.recover().await.unwrap();

    let asked: Vec<String> = sqlx::query_scalar("SELECT text FROM lane_reports")
        .fetch_all(&f.pool)
        .await
        .unwrap();
    assert_eq!(asked, ["which branch?"]);
    assert_ne!(run_states(&f.pool, &goal).await[0].1, "running");
}

#[tokio::test]
async fn one_run_that_cannot_be_recovered_does_not_stop_the_others() {
    let mut f = fixture().await;
    admit(&f.pool, "m-1").await;
    admit(&f.pool, "m-2").await;
    let mut changes = f.runtime.changes().subscribe();
    f.dispatcher.drain().await;
    let mut channels = Vec::new();
    for thread in ["thread-1", "thread-2"] {
        let (request, events) = next(&mut f.runs).await;
        events
            .send(RunEvent::Started {
                thread: thread.into(),
            })
            .await
            .unwrap();
        let recorded = "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches
                         WHERE state = 'started' AND run_id = ?)";
        until(&f.pool, &mut changes, recorded, &request.run_id).await;
        channels.push(events);
    }
    drop(f.dispatcher);
    let goals: Vec<String> =
        sqlx::query_scalar("SELECT goal_id FROM supervisor_goal_runs ORDER BY rowid")
            .fetch_all(&f.pool)
            .await
            .unwrap();
    sqlx::query(&format!(
        "CREATE TRIGGER cut BEFORE UPDATE OF state ON supervisor_goal_runs
           WHEN OLD.goal_id = '{}'
         BEGIN SELECT RAISE(ABORT, 'INJECTED'); END",
        goals[0]
    ))
    .execute(&f.pool)
    .await
    .unwrap();

    assert!(f.queue.recover().await.is_err());

    assert_eq!(run_states(&f.pool, &goals[0]).await[0].1, "running");
    assert_eq!(run_states(&f.pool, &goals[1]).await[0].1, "stopped");
}

#[tokio::test]
async fn an_admission_that_fails_waits_in_a_capacity_block_that_says_why() {
    let mut f = fixture().await;
    let parent = admit(&f.pool, "m-parent").await;
    let revision = goal_of(&f.pool, &parent).await.unwrap().unwrap().revision;
    let pause = Command::Pause {
        revision: u64::try_from(revision).unwrap(),
    };
    command(&f.pool, &parent, pause).await;
    let running = admit(&f.pool, "m-1").await;
    let _run = start(&mut f, "thread-1").await;
    let goal = admit(&f.pool, "m-2").await;
    for (position, child) in [&running, &goal].into_iter().enumerate() {
        sqlx::query(
            "INSERT INTO supervisor_goal_parts
                 (child_goal_id, parent_goal_id, part_key, position, write_scope)
             VALUES(?,?,?,?,'{}')",
        )
        .bind(child)
        .bind(&parent)
        .bind(child)
        .bind(i64::try_from(position).unwrap())
        .execute(&f.pool)
        .await
        .unwrap();
    }

    f.dispatcher.drain().await;

    let blocks = open_blocks(&f.pool, &goal).await;
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert_eq!(blocks[0].0, "capacity");
    assert!(blocks[0].1.contains("write scope"), "{blocks:?}");
}

#[tokio::test]
async fn a_restart_stops_the_live_run_before_queueing_the_goal_again() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    f.dispatcher.drain().await;
    let (_, events) = next(&mut f.runs).await;
    let mut changes = f.runtime.changes().subscribe();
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
async fn a_hand_over_under_way_at_a_restart_is_held_and_never_typed_again() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    f.host.park_runs.store(true, Ordering::SeqCst);
    f.dispatcher.drain().await;
    // The work is being handed over: the pane is on record before anything is typed.
    next(&mut f.runs).await;
    let (session, state) = pane_of(&f.pool, &goal).await;
    assert!(session.is_some(), "the opened pane is recorded");
    assert_eq!(state.as_deref(), Some("open"));
    // The owning process ends with the hand-over still under way.
    drop(f.dispatcher);

    f.queue.recover().await.unwrap();
    f.queue.recover().await.unwrap();
    let dispatcher = Dispatcher::new(
        f.pool.clone(),
        Arc::clone(&f.runtime),
        Arc::new(RecordingControl::observing()),
        f.queue.clone(),
        LOCAL_HOST_ID,
    );
    for _ in 0..2 {
        dispatcher.sweep().await;
        dispatcher.drain().await;
    }

    let held = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(held.run_state, RunState::DeliveryUncertain);
    assert_eq!(open_kinds(&f.pool, &goal).await, ["unknown_send"]);
    assert_eq!(owner_notices(&f.pool, &goal).await, 1);
    assert!(f.panes.closed().is_empty(), "the pane stays for the owner");
    assert!(f.runs.try_recv().is_err(), "nothing was handed over again");
}

/// The upgrade from main, which ran a goal's steps on harness threads of its own core: a step it
/// had started when the update cut it off is never started again by itself. It is ended, its goal
/// held for the owner, who is told once what was cut off; his approval goes on with it once, and
/// the new worker is told that the step may be partly done.
#[tokio::test]
async fn a_step_main_started_is_held_and_told_once_never_started_again_silently() {
    let bot = ferryx_hub_core::running_bot::BotScope::open(Default::default(), None);
    bot.scope(async {
        let mut f = fixture().await;
        let goal = admit_with(&f.pool, "m-1", "Append READY to log.txt.").await;
        let (request, _events) = start(&mut f, "thread-1").await;
        drop(f.dispatcher);
        // The run as main left it: on a thread of its core, with no pane (main has no pane columns).
        sqlx::query(
            "UPDATE supervisor_goal_runs SET fap_thread = 'main-thread', pane_launch = NULL,
                    pane_request = NULL, pane_conversation = NULL, pane_guard = NULL,
                    pane_cwd = NULL, pane_state = NULL, handed_at = NULL, target_run = NULL
              WHERE run_id = ?",
        )
        .bind(&request.run_id)
        .execute(&f.pool)
        .await
        .unwrap();

        sqlx::query(
            "UPDATE supervisor_execution_bindings SET provider_session_id = 'main-thread'
              WHERE goal_id = ?",
        )
        .bind(&goal)
        .execute(&f.pool)
        .await
        .unwrap();

        f.queue.recover().await.unwrap();
        // A second start of the new version finds nothing more to settle.
        f.queue.recover().await.unwrap();

        // This version has no harness host, so it cannot reach that thread to stop it.
        assert!(f.host.stopped.lock().unwrap().is_empty());
        let (state, failure): (String, Option<String>) =
            sqlx::query_as("SELECT state, failure FROM supervisor_goal_runs WHERE run_id = ?")
                .bind(&request.run_id)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(state, "stopped");
        assert!(
            failure.as_deref().is_some_and(|f| f == "RUN_UNOBSERVED"),
            "{failure:?}"
        );
        let held = goal_of(&f.pool, &goal).await.unwrap().unwrap();
        assert_eq!(held.run_state, RunState::DeliveryUncertain);
        let dispatcher = Dispatcher::new(
            f.pool.clone(),
            Arc::clone(&f.runtime),
            Arc::new(RecordingControl::observing()),
            f.queue.clone(),
            LOCAL_HOST_ID,
        );
        for _ in 0..2 {
            dispatcher.sweep().await;
            dispatcher.drain().await;
        }
        assert_eq!(open_kinds(&f.pool, &goal).await, ["unknown_send"]);
        assert!(f.runs.try_recv().is_err(), "nothing started by itself");
        assert_eq!(owner_notices(&f.pool, &goal).await, 1);

        let resend = Command::ResolveSend {
            revision: u64::try_from(held.revision).unwrap(),
            resolution: SendResolution::Resend,
        };
        command(&f.pool, &goal, resend).await;
        dispatcher.drain().await;
        let (again, _again_events) = next(&mut f.runs).await;
        assert!(
            again.prompt.contains("may be partly done"),
            "{}",
            again.prompt
        );
        dispatcher.drain().await;
        assert!(f.runs.try_recv().is_err(), "the step goes on once");
    })
    .await;
}

#[tokio::test]
async fn a_start_refused_for_want_of_a_guard_waits_without_using_up_a_retry() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    // The goal's latest run was given up a moment ago: no hub control socket listened yet.
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, failure, created_at, ended_at)
         VALUES('waited', ?, 1, 'alpha', 'stopped', ?, 'now', ?)",
    )
    .bind(&goal)
    .bind(format!("{GUARD_WAIT}GUARD_UNAVAILABLE: no control socket"))
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&f.pool)
    .await
    .unwrap();
    let results = f.dispatcher.drain().await;
    assert!(
        matches!(results.as_slice(), [DispatchResult::Skipped { code, .. }] if code == RUN_QUEUED),
        "{results:?}"
    );
    assert!(
        f.runs.try_recv().is_err(),
        "nothing starts during the pause"
    );
    // After the pause the goal starts on the same agent: the wait was no failed attempt.
    sqlx::query("UPDATE supervisor_goal_runs SET ended_at = ? WHERE run_id = 'waited'")
        .bind((chrono::Utc::now() - chrono::TimeDelta::minutes(1)).to_rfc3339())
        .execute(&f.pool)
        .await
        .unwrap();
    f.dispatcher.drain().await;
    let (request, _) = next(&mut f.runs).await;
    assert_eq!(request.harness_id, "alpha");
}

/// R2A-6: a guard that never comes up does not restart the goal every ten seconds forever: each
/// wait in a row doubles the pause, and the owner is told once (and again only after the goals
/// could start in between).
#[tokio::test]
async fn guard_waits_in_a_row_back_off_and_the_owner_is_told_once() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let ended = |seconds_ago: i64| {
        (chrono::Utc::now() - chrono::TimeDelta::seconds(seconds_ago)).to_rfc3339()
    };
    // Three runs in a row given up for want of a guard; the newest 30 s ago, past the first pause
    // (10 s) but inside the third (40 s).
    let waited = |goal: String, prefix: &'static str| {
        let pool = f.pool.clone();
        async move {
            for (attempt, ago) in [(1, 120), (2, 90), (3, 30)] {
                sqlx::query(
                    "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, failure, created_at, ended_at)
                     VALUES(?, ?, ?, 'alpha', 'stopped', ?, 'now', ?)",
                )
                .bind(format!("{prefix}-{attempt}"))
                .bind(&goal)
                .bind(attempt)
                .bind(format!("{GUARD_WAIT}GUARD_UNAVAILABLE: no control socket"))
                .bind(ended(ago))
                .execute(&pool)
                .await
                .unwrap();
            }
        }
    };
    waited(goal.clone(), "waited").await;
    let results = f.dispatcher.drain().await;
    assert!(
        matches!(results.as_slice(), [DispatchResult::Skipped { code, .. }] if code == RUN_QUEUED),
        "{results:?}"
    );
    assert!(f.runs.try_recv().is_err(), "the third wait pauses longer");

    let tell = || ferryx_hub_engine::supervisor::core_watch::guard_tick(&f.pool, "slack:C:U");
    assert!(tell().await.unwrap(), "the owner hears of it");
    assert!(!tell().await.unwrap(), "once");

    // m6: a goal cancelled after its waits no longer keeps the stall: it is forgotten, so a later
    // outage is told again. A cancel is final.
    let current = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    ferryx_hub_engine::supervisor::request::cancel_goal(
        &f.pool,
        &f.runtime,
        &current,
        current.revision,
        ferryx_hub_work::CancelCause::Owner,
        "cancelled by the owner",
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        ferryx_hub_engine::supervisor::run_queue::guard_stalled(&f.pool)
            .await
            .unwrap(),
        None
    );
    assert!(
        !tell().await.unwrap(),
        "nothing to tell; the told mark is cleared"
    );
    let later = admit_with(&f.pool, "m-2", "Create later.txt containing READY.").await;
    waited(later.clone(), "later").await;
    assert!(tell().await.unwrap(), "a later stall is told again");

    // Past the longer pause the goal is tried again.
    sqlx::query("UPDATE supervisor_goal_runs SET ended_at = ? WHERE run_id = 'later-3'")
        .bind(ended(60))
        .execute(&f.pool)
        .await
        .unwrap();
    f.dispatcher.drain().await;
    let (request, _) = next(&mut f.runs).await;
    assert_eq!(request.harness_id, "alpha");
}

/// A launch refused because the hub's command guard is not armed yet (a hub still starting) is
/// "not yet", never "this agent cannot work": the run is stopped without a failed attempt, the
/// goal stays ready, and once the guard is there the same agent takes the work.
#[tokio::test]
async fn a_launch_refused_for_want_of_a_guard_is_not_yet_and_the_same_agent_starts_later() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    f.panes.refuse_launches(Some(
        ferryx_hub_engine::supervisor::pane_host::GUARD_UNAVAILABLE,
    ));

    f.dispatcher.drain().await;
    next(&mut f.ended).await;

    let (state, failure): (String, Option<String>) = sqlx::query_as(
        "SELECT state, failure FROM supervisor_goal_runs WHERE goal_id = ? ORDER BY attempt DESC LIMIT 1",
    )
    .bind(&goal)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(state, "stopped", "{failure:?}");
    assert!(
        failure
            .as_deref()
            .is_some_and(|why| why.starts_with(GUARD_WAIT)),
        "{failure:?}"
    );
    let waiting = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(waiting.run_state, RunState::Ready);
    assert!(f.runs.try_recv().is_err(), "nothing reached an agent");

    // The guard is armed; after the pause the work starts on the agent it was meant for.
    f.panes.refuse_launches(None);
    sqlx::query("UPDATE supervisor_goal_runs SET ended_at = ? WHERE goal_id = ?")
        .bind((chrono::Utc::now() - chrono::TimeDelta::minutes(1)).to_rfc3339())
        .bind(&goal)
        .execute(&f.pool)
        .await
        .unwrap();
    f.dispatcher.drain().await;
    let (request, _) = next(&mut f.runs).await;
    assert_eq!(request.harness_id, "alpha");
}

#[tokio::test]
async fn a_launch_whose_pane_is_not_known_holds_the_goal_for_the_owner() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    f.host.park_runs.store(true, Ordering::SeqCst);
    f.dispatcher.drain().await;
    next(&mut f.runs).await;
    // As a hub that stopped before the daemon answered left it: the launch is on record, the
    // pane is not.
    sqlx::query(
        "UPDATE supervisor_goal_runs SET fap_thread = NULL, pane_state = NULL, handed_at = NULL
          WHERE goal_id = ?",
    )
    .bind(&goal)
    .execute(&f.pool)
    .await
    .unwrap();
    drop(f.dispatcher);

    f.queue.recover().await.unwrap();

    assert_eq!(
        run_states(&f.pool, &goal).await,
        [("alpha".into(), "stopped".into())]
    );
    let held = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(held.run_state, RunState::AwaitingOwner);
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
    // The daemon names the pane itself (its own `FERRYX_SESSION_ID`, which a profile may not
    // set, decision 1); the run records that pane, which is who reports for it.
    assert!(
        request
            .env
            .iter()
            .all(|(name, _)| name != "FERRYX_SESSION_ID"),
        "{:?}",
        request.env
    );
    let pane = pane_of(&f.pool, &goal)
        .await
        .0
        .expect("the run names its pane");
    let lane: String =
        sqlx::query_scalar("SELECT lane_key FROM supervisor_goals WHERE goal_id = ?")
            .bind(&goal)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    use ferryx_hub_engine::lanes::evidence::{self, GitRemote, ReportInput, ReportKind, Reporter};
    let worker = |session_id: &str| Reporter {
        host_id: LOCAL_HOST_ID.into(),
        session_id: session_id.into(),
    };
    let progress = ReportInput {
        lane_key: &lane,
        kind: ReportKind::Progress,
        text: "carrying on",
        files: &[],
        receipts: &[],
    };
    evidence::report(&f.pool, &worker(&pane), &GitRemote, &progress, 1_000)
        .await
        .expect("the pane the daemon named reports for its run");
    assert!(
        evidence::report(
            &f.pool,
            &worker("another-pane"),
            &GitRemote,
            &progress,
            1_000
        )
        .await
        .is_err(),
        "another pane does not"
    );
    // `lane_ask` names its asker the same way: the run's pane asks, another pane may not.
    ferryx_hub_engine::lanes::ask::ask(
        &f.pool,
        &worker(&pane),
        &GitRemote,
        &lane,
        "which branch should the fix go to?",
        1_100,
    )
    .await
    .expect("the pane the daemon named asks for its run");
    assert!(
        ferryx_hub_engine::lanes::ask::ask(
            &f.pool,
            &worker("another-pane"),
            &GitRemote,
            &lane,
            "which branch?",
            1_100
        )
        .await
        .is_err(),
        "another pane asks nothing"
    );
    assert_eq!(
        request.run_id, run,
        "the request id of the work is the run id"
    );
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

    let mut changes = f.runtime.changes().subscribe();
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
        "SELECT state FROM supervisor_dispatches WHERE goal_id = ? AND goal_revision = 2",
    )
    .bind(&goal)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(state, "settled");
}

/// Two goals start side by side: the second run is under way before the first reports a start.
#[tokio::test]
async fn pane_launches_start_side_by_side() {
    let mut f = fixture().await;
    admit(&f.pool, "m-1").await;
    admit(&f.pool, "m-2").await;
    let results = timeout(DEADLINE, f.dispatcher.drain())
        .await
        .expect("the drain does not wait for a run");
    assert_eq!(results.len(), 2, "{results:?}");
    let (first, _first_events) = next(&mut f.runs).await;
    let (second, _second_events) = next(&mut f.runs).await;
    assert_ne!(first.run_id, second.run_id);
}

#[tokio::test]
async fn a_run_signs_in_as_the_account_it_names_and_waits_when_there_is_none() {
    let mut f = fixture().await;
    let mut goals = Vec::new();
    for (message, account) in [("m-1", "work"), ("m-2", "gone")] {
        let goal = admit(&f.pool, message).await;
        let mut tx = f.pool.begin_write().await.unwrap();
        request_harness(&mut tx, &goal, "alpha", account)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        goals.push(goal);
    }
    let (request, _events) = start(&mut f, "th-1").await;
    assert!(request
        .env
        .contains(&("AGENT_HOME".into(), "/homes/work".into())));
    assert!(f.runs.try_recv().is_err(), "the other waits");
    let blocks = open_blocks(&f.pool, &goals[1]).await;
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert_eq!(blocks[0].0, "capacity");
    assert!(blocks[0].1.contains("no account gone"), "{blocks:?}");
}

#[tokio::test]
async fn a_goal_whose_named_agent_cannot_start_waits_in_a_capacity_block_that_names_it() {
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
    }
    let blocks = open_blocks(&f.pool, &goal).await;
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert_eq!(blocks[0].0, "capacity");
    assert!(blocks[0].1.contains("gone"), "{blocks:?}");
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
    let outcome = ferryx_hub_engine::supervisor::owner_commands::stop_all(&f.pool)
        .await
        .unwrap();
    assert!(
        matches!(outcome.failed.as_slice(), [why] if why.starts_with("run ")),
        "{outcome:?}"
    );
}

/// The pane of the run, as the run row records it.
async fn pane_of(pool: &SqlitePool, goal: &str) -> (Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT fap_thread, pane_state FROM supervisor_goal_runs
          WHERE goal_id = ? ORDER BY attempt DESC LIMIT 1",
    )
    .bind(goal)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_run_in_a_worker_pane_stores_its_result_and_closes_the_pane() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (request, events) = start(&mut f, "thread-1").await;
    let launch = f.panes.launches().remove(0);
    assert_eq!(launch.launch_request, format!("{}:launch", request.run_id));
    assert_eq!(
        launch.role,
        ferryx_hub_engine::supervisor::pane_host::PaneRole::Worker
    );
    let (session, _) = pane_of(&f.pool, &goal).await;
    events
        .send(RunEvent::Ended(RunEnd::Succeeded {
            response: "result.txt written".into(),
        }))
        .await
        .unwrap();
    next(&mut f.ended).await;
    assert_eq!(
        final_response(&f.pool, &goal).await.unwrap().as_deref(),
        Some("result.txt written")
    );
    assert_eq!(f.panes.closed(), [session.unwrap()]);
    assert_eq!(pane_of(&f.pool, &goal).await.1.as_deref(), Some("closed"));
}

#[tokio::test]
async fn a_failed_run_keeps_its_pane_for_the_owner() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (_, events) = start(&mut f, "thread-1").await;
    events
        .send(RunEvent::Ended(RunEnd::Failed {
            code: "E_BOOM".into(),
            message: "it broke".into(),
        }))
        .await
        .unwrap();
    next(&mut f.ended).await;
    assert!(f.panes.closed().is_empty());
    assert_eq!(pane_of(&f.pool, &goal).await.1.as_deref(), Some("kept"));
}

#[tokio::test]
async fn a_worker_whose_pane_exits_fails_with_the_reason_and_is_retried() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    // The run's events stay open: a closed stream would end its turn as unknown first.
    let _run = start(&mut f, "thread-1").await;
    let (session, _) = pane_of(&f.pool, &goal).await;
    f.panes.exit(&session.unwrap());
    next(&mut f.ended).await;
    let failure: Option<String> = sqlx::query_scalar(
        "SELECT failure FROM supervisor_goal_runs WHERE goal_id = ? ORDER BY attempt LIMIT 1",
    )
    .bind(&goal)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(failure.unwrap_or_default().contains(pane::PANE_GONE));
    let results = f.dispatcher.drain().await;
    assert!(
        matches!(results.as_slice(), [DispatchResult::Launched { .. }]),
        "{results:?}"
    );
    let (request, _) = next(&mut f.runs).await;
    assert!(
        request.prompt.contains(pane::PANE_GONE),
        "{}",
        request.prompt
    );
}

/// The agent left the kept pane after its failed run, as after a daemon crash: the next attempt
/// opens its own pane instead of failing on the one that is gone.
#[tokio::test]
async fn the_next_attempt_after_the_agent_left_its_kept_pane_opens_a_new_one() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (_, events) = start(&mut f, "thread-1").await;
    let (kept, _) = pane_of(&f.pool, &goal).await;
    events
        .send(RunEvent::Ended(RunEnd::Failed {
            code: "AGENT_EXITED".into(),
            message: "the agent exited before the turn closed".into(),
        }))
        .await
        .unwrap();
    next(&mut f.ended).await;
    f.panes.exit(kept.as_deref().unwrap());

    f.dispatcher.drain().await;
    next(&mut f.runs).await;
    assert_ne!(pane_of(&f.pool, &goal).await.0, kept);
    assert!(open_kinds(&f.pool, &goal).await.is_empty());
}

#[tokio::test]
async fn a_start_whose_handover_may_have_been_typed_holds_the_goal_and_is_never_repeated() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    f.panes.lose_handovers(1);
    f.dispatcher.drain().await;
    next(&mut f.ended).await;
    let held = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(held.run_state, RunState::DeliveryUncertain);
    for _ in 0..2 {
        f.dispatcher.sweep().await;
        assert!(f.dispatcher.drain().await.is_empty());
    }
    assert_eq!(open_kinds(&f.pool, &goal).await, ["unknown_send"]);
    assert!(f.runs.try_recv().is_err(), "nothing was handed over again");
    assert!(f.panes.closed().is_empty(), "the pane stays for the owner");
}

/// 3a/3b: a goal held on a run whose end is not known tells the owner's messenger once, not only
/// the app's transcript. On the old code no line for the owner was kept.
#[tokio::test]
async fn a_run_held_as_unconfirmed_is_told_to_the_owner_once() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    f.panes.lose_handovers(1);
    f.dispatcher.drain().await;
    next(&mut f.ended).await;
    let held = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(held.run_state, RunState::DeliveryUncertain);
    for _ in 0..2 {
        f.dispatcher.sweep().await;
        f.dispatcher.drain().await;
    }
    let held = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(held.run_state, RunState::DeliveryUncertain);
    assert_eq!(open_kinds(&f.pool, &goal).await, ["unknown_send"]);
    assert_eq!(owner_notices(&f.pool, &goal).await, 1);
}

/// A git repository with one commit at `<tmp>/ferryx-rq-<name>-<pid>/app`. Returns the scratch
/// directory and the repository root, both canonical (and plain on Windows).
fn git_repo(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let base = std::env::temp_dir().join(format!("ferryx-rq-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("app");
    std::fs::create_dir_all(&root).unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "sv@example.com"],
        &["config", "user.name", "sv"],
    ] {
        git(&root, args);
    }
    std::fs::write(root.join("a.txt"), "a").unwrap();
    git(&root, &["add", "a.txt"]);
    git(&root, &["-c", "commit.gpgsign=false", "commit", "-qm", "a"]);
    let plain = |path: &std::path::Path| {
        ferryx_hub_engine::lanes::worktree::without_verbatim_prefix(
            std::fs::canonicalize(path).unwrap(),
        )
    };
    (plain(&base), plain(&root))
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let output = ferryx_hub_core::child_env::std_command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn lane_of(pool: &SqlitePool, goal: &str) -> String {
    goal_of(pool, goal).await.unwrap().unwrap().lane_key
}

/// Two goals on one project run in their own task-owned worktrees, never in the owner's
/// checkout, and each lane records its worktree.
#[tokio::test]
async fn two_goals_on_one_project_run_in_their_own_worktrees_not_the_checkout() {
    ferryx_hub_engine::lanes::worktree::isolate_test_env();
    let (base, root) = git_repo("worktrees");
    let checkout = root.to_string_lossy().into_owned();
    let mut f = fixture_at(&format!("{checkout}/.git")).await;
    let first = admit(&f.pool, "m-1").await;
    let second = admit_with(&f.pool, "m-2", "Create notes.txt containing DONE.").await;
    let results = f.dispatcher.drain().await;
    assert_eq!(results.len(), 2, "{results:?}");
    let (one, _one_events) = next(&mut f.runs).await;
    let (two, _two_events) = next(&mut f.runs).await;
    let lanes_dir = root.parent().unwrap().join("app-lanes");
    let mut expected = Vec::new();
    for goal in [&first, &second] {
        let lane = lane_of(&f.pool, goal).await;
        let cwd: String = sqlx::query_scalar("SELECT cwd FROM lanes WHERE key = ?")
            .bind(&lane)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(
            std::path::Path::new(&cwd),
            lanes_dir.join(&lane),
            "the lane records its worktree"
        );
        expected.push(lanes_dir.join(&lane).to_string_lossy().into_owned());
    }
    expected.sort();
    let mut ran = vec![one.cwd, two.cwd];
    ran.sort();
    assert_eq!(
        ran, expected,
        "each goal runs in its own task-owned worktree"
    );
    assert!(
        !ran.contains(&checkout),
        "no worker runs in the owner's checkout"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// Two build goals already work on this machine: a third is not claimed and waits with its
/// reason on the goal and its lane, keeps its intent ready (no retry budget is spent), and
/// starts on the first pass after a slot frees.
#[tokio::test]
async fn a_third_local_build_goal_waits_for_a_slot_without_spending_retries() {
    use ferryx_hub_engine::lanes::guard::BUILD_LANES_FULL;
    ferryx_hub_engine::lanes::worktree::isolate_test_env();
    let (base, root) = git_repo("build-cap");
    let f = fixture_at(&format!("{}/.git", root.to_string_lossy())).await;
    let mut goals = Vec::new();
    for (id, body) in [
        ("b-1", "Run cargo build --release and fix the errors."),
        ("b-2", "Run cargo test for the app and fix failures."),
        ("b-3", "Run cargo clippy and fix the warnings."),
    ] {
        goals.push(admit_with(&f.pool, id, body).await);
    }
    let launched = |results: &[DispatchResult]| {
        results
            .iter()
            .filter(|result| matches!(result, DispatchResult::Launched { .. }))
            .count()
    };
    let results = f.dispatcher.drain().await;
    let held = results
        .iter()
        .filter(|result| matches!(result, DispatchResult::Skipped { code, .. } if code == BUILD_LANES_FULL))
        .count();
    assert_eq!((held, launched(&results)), (1, 2), "{results:?}");
    let (waiting_goal, waiting_lane): (String, String) =
        sqlx::query_as("SELECT goal_id, lane_key FROM supervisor_goals WHERE run_state = 'ready'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let detail = goal_of(&f.pool, &waiting_goal)
        .await
        .unwrap()
        .unwrap()
        .state_detail;
    assert!(
        detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with(BUILD_LANES_FULL)),
        "{detail:?}"
    );
    let reason: Option<String> =
        sqlx::query_scalar("SELECT queued_reason FROM lanes WHERE key = ?")
            .bind(&waiting_lane)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(reason, detail, "the lane shows why it is queued");
    assert_eq!(
        ferryx_hub_engine::supervisor::auto_retry_count(&f.pool, &waiting_goal)
            .await
            .unwrap(),
        0,
        "waiting for a slot spends no launch retry"
    );
    // A later pass while both still work starts nothing.
    assert_eq!(launched(&f.dispatcher.drain().await), 0);
    // One build goal stops: the waiting goal starts on the next pass.
    let other = goals.iter().find(|goal| **goal != waiting_goal).unwrap();
    let current = goal_of(&f.pool, other).await.unwrap().unwrap();
    let pause = Command::Pause {
        revision: u64::try_from(current.revision).unwrap(),
    };
    command(&f.pool, other, pause).await;
    let results = f.dispatcher.drain().await;
    assert_eq!(launched(&results), 1, "{results:?}");
    let reason: Option<String> =
        sqlx::query_scalar("SELECT queued_reason FROM lanes WHERE key = ?")
            .bind(&waiting_lane)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(reason, None, "a started lane has no queued reason");
    let _ = std::fs::remove_dir_all(&base);
}

/// The resource bar is checked before anything is claimed: a computer short of disk or memory,
/// or whose readings are unknown, keeps the goal queued with the reason, opens no pane, and
/// starts it by itself once that clears.
#[tokio::test]
async fn a_computer_short_of_resources_keeps_the_goal_queued() {
    use ferryx_hub_engine::supervisor::lane_admission::{
        AdmissionLimits, FixedReadings, HostReadings, LANE_RESOURCES_LOW, LANE_RESOURCES_UNKNOWN,
    };
    let ample = HostReadings {
        disk_free_bytes: Some(500_000_000_000),
        memory_total_bytes: Some(64_000_000_000),
        memory_available_bytes: Some(32_000_000_000),
    };
    for (readings, code) in [
        (
            HostReadings {
                disk_free_bytes: Some(10_000_000_000),
                ..ample
            },
            LANE_RESOURCES_LOW,
        ),
        (
            HostReadings {
                memory_available_bytes: Some(1_000_000_000),
                ..ample
            },
            LANE_RESOURCES_LOW,
        ),
        (
            HostReadings {
                memory_total_bytes: None,
                ..ample
            },
            LANE_RESOURCES_UNKNOWN,
        ),
    ] {
        let mut f = fixture().await;
        let goal = admit(&f.pool, "m-1").await;
        let probed = |readings: HostReadings| {
            Dispatcher::new(
                f.pool.clone(),
                Arc::clone(&f.runtime),
                Arc::new(RecordingControl::observing()),
                f.queue.clone(),
                LOCAL_HOST_ID,
            )
            .with_resource_probe(Arc::new(FixedReadings(readings)))
            .with_admission_limits(AdmissionLimits::default())
        };
        let results = probed(readings).drain().await;
        assert!(
            matches!(&results[..], [DispatchResult::Skipped { code: held, .. }] if held == code),
            "{readings:?}: {results:?}"
        );
        assert!(f.runs.try_recv().is_err(), "no pane opened");
        let stored = goal_of(&f.pool, &goal).await.unwrap().unwrap();
        assert_eq!(stored.run_state, RunState::Ready);
        assert!(stored.state_detail.unwrap_or_default().starts_with(code));
        // The owner reads a low reading once, with what is low; an unknown one is not his.
        let told: Vec<String> = sqlx::query_scalar(
            "SELECT value FROM hub_meta WHERE key LIKE 'spend_notice:lane-resources:%'",
        )
        .fetch_all(&f.pool)
        .await
        .unwrap();
        let again = probed(readings).drain().await;
        assert!(!again.is_empty());
        let told_again: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM hub_meta WHERE key LIKE 'spend_notice:lane-resources:%'",
        )
        .fetch_one(&f.pool)
        .await
        .unwrap();
        if code == LANE_RESOURCES_LOW {
            assert_eq!(told.len(), 1, "{told:?}");
            assert!(
                told[0].contains(&goal) && told[0].contains("below"),
                "{}",
                told[0]
            );
            assert_eq!(told_again, 1, "told once");
        } else {
            assert!(told.is_empty(), "{told:?}");
        }

        // The dispatcher owns the run it launched (`own_watch`): it stays alive while the run
        // goes out, as the hub's dispatcher does for its generation.
        let dispatcher = probed(ample);
        let results = dispatcher.drain().await;
        assert!(
            matches!(&results[..], [DispatchResult::Launched { .. }]),
            "{results:?}"
        );
        next(&mut f.runs).await;
        drop(dispatcher);
    }
}

/// Makes the store fail the one write that moves the corrected dispatch to `to`.
async fn cut_correction(pool: &SqlitePool, to: &str) {
    sqlx::query(&format!(
        "CREATE TRIGGER cut BEFORE UPDATE OF state ON supervisor_dispatches
           WHEN NEW.state = '{to}' AND NEW.goal_revision = 2
         BEGIN SELECT RAISE(ABORT, 'cut'); END"
    ))
    .execute(pool)
    .await
    .unwrap();
}

async fn succeed(f: &mut Fixture, events: &mpsc::Sender<RunEvent>) {
    events
        .send(RunEvent::Ended(RunEnd::Succeeded {
            response: "done".into(),
        }))
        .await
        .unwrap();
    next(&mut f.ended).await;
}

async fn open_kinds(pool: &SqlitePool, goal: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT kind FROM work_blocks WHERE goal_id = ? AND closed_at_ms IS NULL ORDER BY block_id",
    )
    .bind(goal)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn instructions(pool: &SqlitePool, goal: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT state, instruction FROM supervisor_dispatches WHERE goal_id = ? ORDER BY id",
    )
    .bind(goal)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_steer_the_hub_could_not_record_is_an_unknown_send_and_is_never_typed_again() {
    let mut f = fixture().await;
    f.host.steers.store(true, Ordering::SeqCst);
    let goal = admit(&f.pool, "m-1").await;
    let (_, events) = start(&mut f, "thread-1").await;
    cut_correction(&f.pool, "started").await;
    correct(&f, &goal).await;
    assert_eq!(next(&mut f.calls).await, "steer Write STEADY instead.");
    succeed(&mut f, &events).await;
    assert_eq!(open_kinds(&f.pool, &goal).await, ["unknown_send"]);
    f.dispatcher.sweep().await;
    assert_eq!(f.dispatcher.drain().await, []);
    assert!(f.runs.try_recv().is_err());
}

#[tokio::test]
async fn a_steer_cut_at_its_record_types_nothing_and_goes_to_the_next_run() {
    let mut f = fixture().await;
    f.host.steers.store(true, Ordering::SeqCst);
    let goal = admit(&f.pool, "m-1").await;
    let (_, events) = start(&mut f, "thread-1").await;
    cut_correction(&f.pool, "claimed").await;
    correct(&f, &goal).await;
    succeed(&mut f, &events).await;
    while let Ok(call) = f.calls.try_recv() {
        assert!(!call.starts_with("steer "), "{call}");
    }
    assert_eq!(
        instructions(&f.pool, &goal).await.last().unwrap(),
        &("ready".to_owned(), "Write STEADY instead.".to_owned())
    );
}

#[tokio::test]
async fn a_refused_steer_restarts_with_both_texts_once_the_worker_stopped() {
    let mut f = fixture().await;
    f.host.steers.store(true, Ordering::SeqCst);
    f.host.refuses_steer.store(true, Ordering::SeqCst);
    let goal = admit(&f.pool, "m-1").await;
    let _run = start(&mut f, "thread-1").await;
    correct(&f, &goal).await;
    next(&mut f.ended).await;
    assert_eq!(*f.host.stopped.lock().unwrap(), ["thread-1"]);
    let (state, instruction) = instructions(&f.pool, &goal).await.pop().unwrap();
    assert_eq!(state, "ready");
    assert!(
        instruction.contains("READY") && instruction.contains("STEADY"),
        "{instruction}"
    );
}

#[tokio::test]
async fn a_live_question_holds_the_goal_and_an_answer_after_the_run_reaches_the_next_one() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (request, events) = start(&mut f, "thread-1").await;
    let mut changes = f.runtime.changes().subscribe();
    let asked = {
        let (queue, goal, run) = (f.queue.clone(), goal.clone(), request.run_id.clone());
        tokio::spawn(async move { queue.ask_command(&goal, &run, "git push origin x").await })
    };
    let waiting = "SELECT EXISTS(SELECT 1 FROM supervisor_goals
                    WHERE goal_id = ? AND run_state = 'awaiting_owner')";
    until(&f.pool, &mut changes, waiting, &goal).await;
    assert_eq!(open_kinds(&f.pool, &goal).await, ["worker_question"]);
    assert!(f.host.stopped.lock().unwrap().is_empty());
    let code: String = sqlx::query_scalar(
        "SELECT json_extract(value, '$.code') FROM hub_meta WHERE instr(key, 'run_question:') = 1",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();

    succeed(&mut f, &events).await;
    assert!(!timeout(DEADLINE, asked).await.unwrap().unwrap().unwrap());
    assert!(!open_kinds(&f.pool, &goal)
        .await
        .contains(&"worker_question".to_owned()));
    assert!(f.queue.answer_by_code(&code, "1").await.unwrap().is_some());
    let (state, instruction) = instructions(&f.pool, &goal).await.pop().unwrap();
    assert_eq!(state, "ready");
    assert!(instruction.contains("git push origin x"), "{instruction}");
    assert_eq!(f.queue.answer_by_code(&code, "1").await.unwrap(), None);
}

#[tokio::test]
async fn stopping_everything_ends_the_run_and_queues_its_goal_in_one_record() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let _run = start(&mut f, "thread-1").await;
    ferryx_hub_engine::supervisor::owner_commands::stop_all(&f.pool)
        .await
        .unwrap();
    assert_eq!(run_states(&f.pool, &goal).await[0].1, "stopped");
    let phase: String = sqlx::query_scalar("SELECT phase FROM supervisor_goals WHERE goal_id = ?")
        .bind(&goal)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(phase, "queued");
}

/// Makes every write of the tables the run queue uses count down; the one that reaches zero and
/// every one after it abort, as when the hub dies there.
async fn arm(pool: &SqlitePool, writes: u32) {
    let mut script = String::from(
        "CREATE TABLE test_fault(left_writes INTEGER NOT NULL); INSERT INTO test_fault VALUES(0);",
    );
    for table in [
        "supervisor_goals",
        "supervisor_dispatches",
        "supervisor_goal_runs",
        "work_blocks",
        "work_outbox",
        "hub_meta",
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
    script.push_str(&format!("UPDATE test_fault SET left_writes = {writes};"));
    sqlx::raw_sql(&script).execute(pool).await.unwrap();
}

/// Ends the faults. `true` when the armed work had fewer writes than it was allowed.
async fn disarm(pool: &SqlitePool) -> bool {
    let left: i64 = sqlx::query_scalar("SELECT left_writes FROM test_fault")
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE test_fault SET left_writes = 1000000")
        .execute(pool)
        .await
        .unwrap();
    left > 1
}

async fn question_code(pool: &SqlitePool) -> Option<String> {
    sqlx::query_scalar(
        "SELECT json_extract(value, '$.code') FROM hub_meta WHERE instr(key, 'run_question:') = 1",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
}

fn ask(f: &Fixture, goal: &str, run: &str) -> tokio::task::JoinHandle<bool> {
    let (queue, goal, run) = (f.queue.clone(), goal.to_owned(), run.to_owned());
    tokio::spawn(async move {
        queue
            .ask_command(&goal, &run, "git push origin x")
            .await
            .unwrap_or(false)
    })
}

async fn asked(f: &Fixture, goal: &str, run: &str) -> tokio::task::JoinHandle<bool> {
    let mut changes = f.runtime.changes().subscribe();
    let asked = ask(f, goal, run);
    let waiting = "SELECT EXISTS(SELECT 1 FROM supervisor_goals
                    WHERE goal_id = ? AND run_state = 'awaiting_owner')";
    until(&f.pool, &mut changes, waiting, goal).await;
    asked
}

async fn assert_next_run_has_the_answer(f: &Fixture, goal: &str, cut: u32) {
    let (state, instruction) = instructions(&f.pool, goal).await.pop().unwrap();
    assert_eq!(state, "ready", "cut at write {cut}");
    assert!(
        instruction.contains("git push origin x"),
        "cut at write {cut}: {instruction}"
    );
}

#[tokio::test]
async fn a_question_cut_at_any_write_holds_nothing_and_loses_no_answer() {
    for cut in 1.. {
        assert!(cut < 100, "the question never went through");
        let mut f = fixture().await;
        let goal = admit(&f.pool, "m-1").await;
        let (request, events) = start(&mut f, "thread-1").await;
        let mut changes = f.runtime.changes().subscribe();
        arm(&f.pool, cut).await;
        let mut waiting = ask(&f, &goal, &request.run_id);
        let held = "SELECT EXISTS(SELECT 1 FROM supervisor_goals
                     WHERE goal_id = ? AND run_state = 'awaiting_owner')";
        let returned = tokio::select! {
            biased;
            allowed = &mut waiting => Some(allowed.unwrap()),
            () = until(&f.pool, &mut changes, held, &goal) => None,
        };
        let through = disarm(&f.pool).await;

        succeed(&mut f, &events).await;
        if returned.is_none() {
            assert!(!timeout(DEADLINE, waiting).await.unwrap().unwrap());
        }
        assert!(
            !open_kinds(&f.pool, &goal)
                .await
                .contains(&"worker_question".to_owned()),
            "cut at write {cut}"
        );
        if let Some(code) = question_code(&f.pool).await {
            assert!(f.queue.answer_by_code(&code, "1").await.unwrap().is_some());
            assert_next_run_has_the_answer(&f, &goal, cut).await;
        }
        if through {
            break;
        }
    }
}

#[tokio::test]
async fn an_answer_to_a_waiting_command_cut_at_any_write_is_not_lost() {
    for cut in 1.. {
        assert!(cut < 100, "the answer never went through");
        let mut f = fixture().await;
        let goal = admit(&f.pool, "m-1").await;
        let (request, events) = start(&mut f, "thread-1").await;
        let waiting = asked(&f, &goal, &request.run_id).await;
        let code = question_code(&f.pool).await.unwrap();
        arm(&f.pool, cut).await;
        let answered = f.queue.answer_by_code(&code, "1").await;
        let through = disarm(&f.pool).await;

        succeed(&mut f, &events).await;
        if !timeout(DEADLINE, waiting).await.unwrap().unwrap() {
            assert!(answered.is_err(), "cut at write {cut}: {answered:?}");
            let again = f.queue.answer_by_code(&code, "1").await.unwrap();
            assert!(again.is_some(), "cut at write {cut}: the answer is gone");
            assert_next_run_has_the_answer(&f, &goal, cut).await;
        }
        if through {
            break;
        }
    }
}

#[tokio::test]
async fn an_answer_after_the_run_cut_at_any_write_reaches_the_next_one() {
    for cut in 1.. {
        assert!(cut < 100, "the answer never went through");
        let mut f = fixture().await;
        let goal = admit(&f.pool, "m-1").await;
        let (request, events) = start(&mut f, "thread-1").await;
        let waiting = asked(&f, &goal, &request.run_id).await;
        let code = question_code(&f.pool).await.unwrap();
        succeed(&mut f, &events).await;
        assert!(!timeout(DEADLINE, waiting).await.unwrap().unwrap());
        arm(&f.pool, cut).await;
        let answered = f.queue.answer_by_code(&code, "1").await;
        let through = disarm(&f.pool).await;

        if answered.is_err() {
            let again = f.queue.answer_by_code(&code, "1").await.unwrap();
            assert!(again.is_some(), "cut at write {cut}: the answer is gone");
        }
        assert_next_run_has_the_answer(&f, &goal, cut).await;
        if through {
            break;
        }
    }
}

#[tokio::test]
async fn stopping_everything_cut_at_any_write_is_finished_by_doing_it_again() {
    use ferryx_hub_engine::supervisor::owner_commands::stop_all;
    for cut in 1.. {
        assert!(cut < 100, "the stop never went through");
        let mut f = fixture().await;
        let goal = admit(&f.pool, "m-1").await;
        let _run = start(&mut f, "thread-1").await;
        arm(&f.pool, cut).await;
        let first = stop_all(&f.pool).await;
        let through = disarm(&f.pool).await;

        stop_all(&f.pool).await.unwrap();
        f.dispatcher.sweep().await;
        assert_eq!(
            run_states(&f.pool, &goal).await[0].1,
            "stopped",
            "cut at write {cut}: {first:?}"
        );
        let phase: String =
            sqlx::query_scalar("SELECT phase FROM supervisor_goals WHERE goal_id = ?")
                .bind(&goal)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(phase, "queued", "cut at write {cut}");
        assert!(f.runs.try_recv().is_err(), "cut at write {cut}");
        if through {
            break;
        }
    }
}

#[tokio::test]
async fn a_refused_launch_counted_and_named_in_one_commit() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    f.panes.refuse_launches(Some(
        ferryx_hub_engine::supervisor::pane_host::AGENT_UNSUPPORTED,
    ));
    sqlx::query(
        "CREATE TRIGGER cut BEFORE UPDATE OF failure ON supervisor_goal_runs
           WHEN NEW.failure LIKE '%launch was refused%'
         BEGIN SELECT RAISE(ABORT, 'cut'); END",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    f.dispatcher.drain().await;
    next(&mut f.ended).await;
    // The failure that names the agent could not be stored, so the refusal is not counted.
    assert_eq!(instructions(&f.pool, &goal).await[0].0, "claimed");
}

#[tokio::test]
async fn a_pane_that_was_handed_nothing_is_released() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    // The pane opens and is recorded, typing cannot be recorded, and the pane does not close.
    f.panes.refuse_closes(true);
    sqlx::query(
        "CREATE TRIGGER cut BEFORE UPDATE OF handed_at ON supervisor_goal_runs
         BEGIN SELECT RAISE(ABORT, 'cut'); END",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    f.dispatcher.drain().await;
    next(&mut f.ended).await;
    let panes: Vec<Option<String>> =
        sqlx::query_scalar("SELECT pane_state FROM supervisor_goal_runs WHERE goal_id = ?")
            .bind(&goal)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert_eq!(panes, [Some("kept".to_owned())]);
}

#[tokio::test]
async fn a_stop_that_cannot_record_one_run_still_stops_the_rest() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (request, _events) = start(&mut f, "thread-1").await;
    // Listed after the goal's run, which cannot be recorded.
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, created_at)
         VALUES('review:later', ?, 2, 'alpha', 'running', 'now')",
    )
    .bind(&goal)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "CREATE TRIGGER cut BEFORE UPDATE OF state ON supervisor_goal_runs
           WHEN OLD.run_id = '{}'
         BEGIN SELECT RAISE(ABORT, 'cut'); END",
        request.run_id
    ))
    .execute(&f.pool)
    .await
    .unwrap();
    let stopped = ferryx_hub_engine::supervisor::owner_commands::stop_all(&f.pool)
        .await
        .unwrap();
    assert!(
        stopped
            .failed
            .iter()
            .any(|why| why.contains("not recorded")),
        "{:?}",
        stopped.failed
    );
    let later: String =
        sqlx::query_scalar("SELECT state FROM supervisor_goal_runs WHERE run_id = 'review:later'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(later, "stopped");
}

#[tokio::test]
async fn a_steer_types_what_it_claimed_not_what_it_saw_before() {
    let mut f = fixture().await;
    f.host.steers.store(true, Ordering::SeqCst);
    let goal = admit(&f.pool, "m-1").await;
    let _run = start(&mut f, "thread-1").await;
    // A later correction replaces the instruction between the read and the claim.
    sqlx::query(
        "CREATE TRIGGER newer AFTER UPDATE OF state ON supervisor_dispatches
           WHEN NEW.state = 'claimed' AND NEW.goal_revision = 2
         BEGIN UPDATE supervisor_dispatches SET instruction = 'Write GO instead.'
                WHERE id = NEW.id; END",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    correct(&f, &goal).await;
    assert_eq!(next(&mut f.calls).await, "steer Write GO instead.");
}

#[tokio::test]
async fn stopping_everything_while_typing_begins_leaves_an_unknown_send() {
    let f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let claim = Command::Claim {
        run_id: "r1".into(),
        harness_id: "alpha".into(),
        account_id: String::new(),
    };
    command(&f.pool, &goal, claim).await;
    // Typing begins after the stop listed the run.
    sqlx::query(
        "CREATE TRIGGER typing AFTER UPDATE OF stop_asked_at ON supervisor_goal_runs
         BEGIN UPDATE supervisor_goal_runs SET handed_at = 'now' WHERE run_id = NEW.run_id; END",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    ferryx_hub_engine::supervisor::owner_commands::stop_all(&f.pool)
        .await
        .unwrap();
    assert!(open_kinds(&f.pool, &goal)
        .await
        .contains(&"unknown_send".to_owned()));
}

#[tokio::test]
async fn a_stop_committed_as_the_claim_commits_takes_the_claim_back() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    sqlx::query(
        "CREATE TRIGGER stop_now AFTER UPDATE OF phase ON supervisor_goals
           WHEN NEW.phase = 'sending'
         BEGIN INSERT INTO supervisor_stop(id, stopped_at) VALUES(1, 'now'); END",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    f.dispatcher.drain().await;
    let phase: String = sqlx::query_scalar("SELECT phase FROM supervisor_goals WHERE goal_id = ?")
        .bind(&goal)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(phase, "queued");
    assert!(f.runs.try_recv().is_err());
}

#[tokio::test]
async fn a_late_answer_does_not_repeat_the_instruction_of_a_run_now_live() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (request, events) = start(&mut f, "thread-1").await;
    let waiting = asked(&f, &goal, &request.run_id).await;
    let code = question_code(&f.pool).await.unwrap();
    succeed(&mut f, &events).await;
    assert!(!timeout(DEADLINE, waiting).await.unwrap().unwrap());
    correct(&f, &goal).await;
    let _second = start(&mut f, "thread-2").await;

    assert!(f.queue.answer_by_code(&code, "1").await.unwrap().is_some());

    let (_, instruction) = instructions(&f.pool, &goal).await.pop().unwrap();
    assert!(instruction.contains("git push origin x"), "{instruction}");
    assert!(!instruction.contains("Write STEADY"), "{instruction}");
}

#[tokio::test]
async fn a_steer_whose_text_cannot_be_read_goes_to_the_next_run() {
    let mut f = fixture().await;
    f.host.steers.store(true, Ordering::SeqCst);
    let goal = admit(&f.pool, "m-1").await;
    let _run = start(&mut f, "thread-1").await;
    // The steer is recorded, then reading the run's work folder fails.
    sqlx::query("DROP TABLE lane_owned_worktrees")
        .execute(&f.pool)
        .await
        .unwrap();
    correct(&f, &goal).await;
    next(&mut f.ended).await;
    assert_eq!(*f.host.stopped.lock().unwrap(), ["thread-1"]);
    let (state, instruction) = instructions(&f.pool, &goal).await.pop().unwrap();
    assert_eq!(state, "ready");
    assert!(instruction.contains("STEADY"), "{instruction}");
}

/// Hands over the notices due just after now.
async fn deliver(f: &Fixture) {
    let now_ms = chrono::Utc::now().timestamp_millis() + 1_000;
    ferryx_hub_engine::supervisor::notice_relay::deliver_due(&f.pool, &f.runtime, now_ms)
        .await
        .unwrap();
}

const HEARD: &str = "SELECT EXISTS(SELECT 1 FROM (SELECT text FROM supervisor_app_transcript
                       UNION ALL SELECT text FROM chat_outbox) WHERE instr(text, ?) > 0)";

/// Waits until a notice of its own asks `command`, and sees it reach the owner.
async fn told_by_itself(
    f: &Fixture,
    changes: &mut tokio::sync::broadcast::Receiver<Change>,
    command: &str,
) {
    let stored = "SELECT EXISTS(SELECT 1 FROM work_outbox
                   WHERE kind = 'line' AND instr(payload, ?) > 0)";
    until(&f.pool, changes, stored, command).await;
    deliver(f).await;
    until(&f.pool, changes, HEARD, command).await;
}

#[tokio::test]
async fn a_question_asked_after_the_blocks_notice_went_out_is_told_by_itself() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (request, _events) = start(&mut f, "thread-1").await;
    let _first = asked(&f, &goal, &request.run_id).await;
    deliver(&f).await;

    let mut changes = f.runtime.changes().subscribe();
    let (queue, id, run) = (f.queue.clone(), goal.clone(), request.run_id.clone());
    let _second =
        tokio::spawn(async move { queue.ask_command(&id, &run, "git push origin y").await });

    told_by_itself(&f, &mut changes, "git push origin y").await;
}

#[tokio::test]
async fn a_question_of_a_review_run_is_told_though_it_holds_nothing() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (_, events) = start(&mut f, "thread-1").await;
    succeed(&mut f, &events).await;
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, fap_thread, state, created_at)
         VALUES('review:g:r1:head:1', ?, 7, 'alpha', 'review-thread', 'running', 'now')",
    )
    .bind(&goal)
    .execute(&f.pool)
    .await
    .unwrap();

    let mut changes = f.runtime.changes().subscribe();
    let _asked = ask(&f, &goal, "review:g:r1:head:1");

    told_by_itself(&f, &mut changes, "git push origin x").await;
}

#[tokio::test]
async fn an_unconfirmed_send_of_a_paused_goal_can_still_be_sent_again() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    f.panes.lose_handovers(1);
    f.dispatcher.drain().await;
    next(&mut f.ended).await;
    let revision = goal_of(&f.pool, &goal).await.unwrap().unwrap().revision;
    let pause = Command::Pause {
        revision: u64::try_from(revision).unwrap(),
    };
    command(&f.pool, &goal, pause).await;

    ferryx_hub_engine::supervisor::owner_commands::handle(&f.pool, &format!("resend goal {goal}"))
        .await
        .unwrap();

    assert_eq!(open_kinds(&f.pool, &goal).await, ["owner_pause"]);
    assert_eq!(instructions(&f.pool, &goal).await.pop().unwrap().0, "ready");
}

#[tokio::test]
async fn an_unconfirmed_correction_is_not_told_as_a_worker_that_may_not_have_started() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let _run = start(&mut f, "thread-1").await;
    correct(&f, &goal).await;
    let steer = Command::Steer {
        harness_can_steer: true,
    };
    command(&f.pool, &goal, steer).await;
    let mut conn = f.pool.acquire().await.unwrap();
    let work = store::load(&mut conn, &goal).await.unwrap();
    drop(conn);
    let steered = work.attempt().unwrap();
    let unknown = Command::SteerUnknown {
        attempt: Attempt {
            request: steered.request,
            generation: steered.generation,
            run_id: steered.run_id.clone().unwrap(),
        },
        code: "STEER_UNCONFIRMED".to_owned(),
    };
    command(&f.pool, &goal, unknown).await;

    deliver(&f).await;

    // Only the words for a correction send him to the app to mark it delivered.
    let told: bool = sqlx::query_scalar(HEARD)
        .bind("Ferryx")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(told);
}

#[tokio::test]
async fn a_second_question_and_a_lost_one_are_owed_to_the_owner_in_the_outbox() {
    let mut f = fixture().await;
    let goal = admit(&f.pool, "m-1").await;
    let (request, events) = start(&mut f, "thread-1").await;
    let first = asked(&f, &goal, &request.run_id).await;
    // The owner already got the block's notice.
    sqlx::query("UPDATE work_outbox SET accepted_at_ms = 1")
        .execute(&f.pool)
        .await
        .unwrap();

    let mut changes = f.runtime.changes().subscribe();
    let second = ask(&f, &goal, &request.run_id);
    let told = "SELECT count(*) = 1 FROM work_outbox
                 WHERE goal_id = ? AND kind = 'line' AND instr(notice_key, 'run-question:') = 1";
    until(&f.pool, &mut changes, told, &goal).await;

    succeed(&mut f, &events).await;
    let lost = "SELECT count(*) = 2 FROM work_outbox
                 WHERE goal_id = ? AND instr(notice_key, 'run-question-lost:') = 1";
    until(&f.pool, &mut changes, lost, &goal).await;
    assert!(!timeout(DEADLINE, first).await.unwrap().unwrap());
    assert!(!timeout(DEADLINE, second).await.unwrap().unwrap());
}
