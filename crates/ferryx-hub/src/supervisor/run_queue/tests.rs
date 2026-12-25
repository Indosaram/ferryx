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
use crate::supervisor::dispatcher::{DispatchResult, Dispatcher};
use crate::supervisor::{provision_owner, ChannelProvider};

const OWNER: &str = "qa-owner";
/// Bound on every awaited signal. Reaching it fails the test; it never makes one pass.
const DEADLINE: Duration = Duration::from_secs(10);

type Started = (RunRequest, mpsc::Sender<RunEvent>);

struct FakeHost {
    runs: mpsc::UnboundedSender<Started>,
    stopped: Mutex<Vec<String>>,
}

#[async_trait]
impl AgentHost for FakeHost {
    async fn harnesses(&self) -> crate::error::Result<Vec<HarnessInfo>> {
        Ok(["alpha", "beta"]
            .into_iter()
            .map(|id| HarnessInfo {
                id: id.into(),
                label: id.into(),
                available: true,
                ..HarnessInfo::default()
            })
            .collect())
    }
    async fn run(&self, request: RunRequest) -> crate::error::Result<mpsc::Receiver<RunEvent>> {
        let (events, receiver) = mpsc::channel(8);
        let _ = self.runs.send((request, events));
        Ok(receiver)
    }
    async fn steer(&self, _thread: &str, _text: &str) -> crate::error::Result<()> {
        Ok(())
    }
    async fn answer(&self, _thread: &str, _request_id: &str, _answer: Value) -> crate::error::Result<()> {
        Ok(())
    }
    async fn stop(&self, thread: &str) -> crate::error::Result<()> {
        self.stopped.lock().unwrap().push(thread.to_owned());
        Ok(())
    }
    async fn close(&self, _thread: &str) -> crate::error::Result<()> {
        Ok(())
    }
}

struct Fixture {
    pool: SqlitePool,
    host: Arc<FakeHost>,
    queue: RunQueue,
    dispatcher: Dispatcher,
    runs: mpsc::UnboundedReceiver<Started>,
    ended: mpsc::UnboundedReceiver<String>,
}

async fn fixture() -> Fixture {
    let pool = crate::storage::memory().await.unwrap();
    provision_owner(&pool, OWNER, "qa-supervisor", "qa:qa-supervisor", LOCAL_HOST_ID, "/work/qa/.git")
        .await
        .unwrap();
    let (run_tx, runs) = mpsc::unbounded_channel();
    let (ended_tx, ended) = mpsc::unbounded_channel();
    let host = Arc::new(FakeHost {
        runs: run_tx,
        stopped: Mutex::default(),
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
    }
}

async fn admit(pool: &SqlitePool, message_id: &str) -> String {
    let actor = ActorContext {
        principal: OWNER.into(),
        source_adapter: ChannelProvider::Cli,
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

#[tokio::test]
async fn a_full_harness_queues_the_goal_until_a_run_ends() {
    let mut f = fixture().await;
    sqlx::query("INSERT INTO supervisor_harness_limits(harness_id, max_running) VALUES('alpha', 1)")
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
    end(&events, "thread-1", RunEnd::Succeeded { response: "done".into() }).await;
    let first = next(&mut f.ended).await;
    assert_eq!(run_states(&f.pool, &first).await, [("alpha".into(), "succeeded".into())]);

    let results = f.dispatcher.drain().await;
    assert!(
        matches!(results.as_slice(), [DispatchResult::Launched { .. }]),
        "{results:?}"
    );
    next(&mut f.runs).await;
    assert_eq!(run_states(&f.pool, &waiting.0).await, [("alpha".into(), "running".into())]);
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
    assert_eq!(run_states(&f.pool, &goal).await, [("alpha".into(), "stopped".into())]);
    let queued = goal_of(&f.pool, &goal).await.unwrap().unwrap();
    assert_eq!(queued.run_state, RunState::Ready);
}

#[test]
fn write_scopes_overlap_by_path_prefix() {
    let scope = |entries: &[&str]| entries.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>();
    assert!(scopes_overlap(&scope(&["src/"]), &scope(&["./src/a.rs"])));
    assert!(scopes_overlap(&scope(&["ui/src/**"]), &scope(&["ui\\src\\lib"])));
    assert!(scopes_overlap(&scope(&["."]), &scope(&["docs"])));
    assert!(!scopes_overlap(&scope(&["src/a"]), &scope(&["src/ab"])));
    assert!(!scopes_overlap(&scope(&[]), &scope(&["src"])));
}
