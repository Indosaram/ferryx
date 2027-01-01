//! Causal worker receipts of the supervisor dispatcher: a run starts only from a target-side
//! receipt naming the dispatch's request and bound session; a missing or foreign receipt stays
//! uncertain and is never resent; a target that cannot observe holds before sending. Every
//! wait is on an observed signal with a bounded deadline, never on a fixed sleep.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::sync::mpsc;
use tokio::time::timeout;

use ferryx_hub::agent_control::{
    pty_run_id, AgentControl, AgentOp, Delivery, ReceiptScript, RecordingControl, StartReceipt,
    WorkerSend, LOCAL_HOST_ID, OBSERVER_CAPABILITY_MISSING, RECEIPT_MISMATCH,
};
use ferryx_hub::goals::contract::RequirementSpec;
use ferryx_hub::goals::types::SendOutcome;
use ferryx_hub::supervisor::admission::{
    submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
};
use ferryx_hub::supervisor::dispatcher::{
    DispatchResult, Dispatcher, MHC_WORKER_UNAVAILABLE, START_NOT_RECORDED,
};
use ferryx_hub::supervisor::receipts::{
    record_pty_settle, IdleLedger, PtySettle, PtyWorker, SettleWatch,
};
use ferryx_hub::supervisor::{
    attach_session, bind_project_host, create_project, ensure_identity, execution_binding_of,
    goal_of, DispatchState, ExecutionKind, RunState,
};

const OWNER: &str = "slack:T1:U-owner";
const HOST: &str = "host-a";
const REPO: &str = "/home/owner/code/ferryx";
const BODY: &str = "Create result.txt containing READY. Run the verifier.";
const PANE: &str = "pane-sv-1";
const MHC_SESSION: &str = "h-worker-1";
/// Bound on every awaited signal. Reaching it fails the test; it never makes one pass.
const DEADLINE: Duration = Duration::from_secs(10);
/// The observer epoch of every run id a [`RecordingControl`] mints.
const EPOCH: &str = RecordingControl::EPOCH;

async fn owner_pool() -> SqlitePool {
    let pool = ferryx_hub::storage::memory().await.unwrap();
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

fn actor(message_id: &str) -> ActorContext {
    ActorContext {
        principal: OWNER.into(),
        source_adapter: ferryx_hub::chat::slack::PROVIDER,
        source_message_id: message_id.into(),
        source_body: BODY.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    }
}

fn work(kind: Option<ExecutionKind>, instruction: &str) -> SubmitWork {
    SubmitWork {
        project_id: None,
        host_id: None,
        kind,
        title: "Write result.txt".into(),
        instruction: instruction.into(),
        requirements: vec![RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    }
}

/// Admits one goal and returns (goal id, dispatch request id). A terminal goal is bound to
/// `PANE`, as an owner's pane choice binds it: the receipts are those of a typed pane, and a
/// local goal without one runs in the run queue (`run_queue_tests`).
async fn admit(
    pool: &SqlitePool,
    kind: Option<ExecutionKind>,
    instruction: &str,
) -> (String, String) {
    match submit_work(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &actor("m-1"),
        &work(kind, instruction),
    )
    .await
    .unwrap()
    {
        SubmitOutcome::Admitted(work) => {
            let (goal_id, request_id) = (work.receipt.goal_id, work.receipt.dispatch_request_id);
            if kind != Some(ExecutionKind::Mhc) {
                let binding = execution_binding_of(pool, &goal_id).await.unwrap().unwrap();
                attach_session(pool, &goal_id, binding.generation, PANE)
                    .await
                    .unwrap();
            }
            (goal_id, request_id)
        }
        other => panic!("expected an admitted goal, got {other:?}"),
    }
}

fn pty_dispatcher(pool: &SqlitePool, control: Arc<RecordingControl>) -> Dispatcher {
    Dispatcher::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        control,
        ferryx_hub::supervisor::run_queue::RunQueue::new(
            pool.clone(),
            ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        ),
        HOST,
    )
}

fn send_count(control: &RecordingControl) -> usize {
    control
        .ops()
        .into_iter()
        .filter(|(_, op)| matches!(op, AgentOp::Send { .. }))
        .count()
}

/// (state, uncertain code, run id) of one dispatch.
async fn dispatch_row(
    pool: &SqlitePool,
    request_id: &str,
) -> (String, Option<String>, Option<String>) {
    sqlx::query_as(
        // The attempt's id is the hub's own; what the target calls the run is on its run row.
        "SELECT d.state, d.uncertain_code, r.target_run FROM supervisor_dispatches d
           LEFT JOIN supervisor_goal_runs r ON r.run_id = d.run_id
          WHERE d.request_id = ?",
    )
    .bind(request_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn run_state(pool: &SqlitePool, goal_id: &str) -> RunState {
    goal_of(pool, goal_id).await.unwrap().unwrap().run_state
}

async fn bound_run(pool: &SqlitePool, goal_id: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT r.target_run FROM supervisor_execution_bindings b
           LEFT JOIN supervisor_goal_runs r ON r.run_id = b.run_id
          WHERE b.goal_id = ?",
    )
    .bind(goal_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_causal_start_receipt_starts_the_run_it_names() {
    let pool = owner_pool().await;
    let (goal_id, request_id) = admit(&pool, None, "Create result.txt containing READY.").await;
    let control = Arc::new(RecordingControl::observing());
    assert_eq!(
        pty_dispatcher(&pool, control.clone()).drain().await,
        vec![DispatchResult::Transmitted {
            request_id: request_id.clone(),
            outcome: SendOutcome::Started,
        }]
    );
    let run = pty_run_id(PANE, EPOCH, 1);
    assert_eq!(
        dispatch_row(&pool, &request_id).await,
        ("started".to_owned(), None, Some(run.clone()))
    );
    assert_eq!(bound_run(&pool, &goal_id).await, Some(run));
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Running);
    assert_eq!(send_count(&control), 1);
}

#[tokio::test]
async fn a_missing_start_receipt_stays_uncertain_and_is_not_resent() {
    let pool = owner_pool().await;
    let (goal_id, request_id) = admit(&pool, None, "Create result.txt containing READY.").await;
    let control = Arc::new(RecordingControl::scripted(ReceiptScript::Fixed(
        Delivery::Uncertain {
            accepted: true,
            code: "TURN_NOT_OBSERVED".into(),
        },
    )));
    let dispatcher = pty_dispatcher(&pool, control.clone());
    assert_eq!(
        dispatcher.drain().await,
        vec![DispatchResult::Transmitted {
            request_id: request_id.clone(),
            outcome: SendOutcome::Uncertain {
                code: "TURN_NOT_OBSERVED".into()
            },
        }]
    );
    assert_eq!(
        dispatch_row(&pool, &request_id).await,
        (
            "uncertain".to_owned(),
            Some("TURN_NOT_OBSERVED".to_owned()),
            None
        )
    );
    let accepted_at: Option<String> =
        sqlx::query_scalar("SELECT accepted_at FROM supervisor_dispatches WHERE request_id = ?")
            .bind(&request_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        accepted_at.is_some(),
        "acceptance is recorded as its own fact"
    );
    assert_eq!(bound_run(&pool, &goal_id).await, None, "nothing started");
    assert_eq!(
        run_state(&pool, &goal_id).await,
        RunState::DeliveryUncertain
    );
    // The next drain finds nothing to send: an uncertain delivery waits for the owner.
    assert!(dispatcher.drain().await.is_empty());
    assert_eq!(send_count(&control), 1, "never resent");
}

#[tokio::test]
async fn a_receipt_for_another_request_or_session_never_starts_the_run() {
    for (request, session) in [("sv-other-request", PANE), ("", "pane-elsewhere")] {
        let pool = owner_pool().await;
        let (goal_id, request_id) = admit(&pool, None, "Create result.txt containing READY.").await;
        // Activity the target saw in this pane for another request, or in another pane for
        // this request: neither is this dispatch's start.
        let receipt = StartReceipt {
            request_id: if request.is_empty() {
                request_id.clone()
            } else {
                request.to_owned()
            },
            session_id: session.to_owned(),
            run_id: pty_run_id(session, EPOCH, 7),
        };
        let control = Arc::new(RecordingControl::scripted(ReceiptScript::Fixed(
            Delivery::Started(receipt),
        )));
        let dispatcher = pty_dispatcher(&pool, control.clone());
        assert_eq!(
            dispatcher.drain().await,
            vec![DispatchResult::Transmitted {
                request_id: request_id.clone(),
                outcome: SendOutcome::Uncertain {
                    code: RECEIPT_MISMATCH.into()
                },
            }]
        );
        assert_eq!(
            dispatch_row(&pool, &request_id).await,
            (
                "uncertain".to_owned(),
                Some(RECEIPT_MISMATCH.to_owned()),
                None
            )
        );
        assert_eq!(bound_run(&pool, &goal_id).await, None);
        assert_eq!(
            run_state(&pool, &goal_id).await,
            RunState::DeliveryUncertain
        );
        assert!(dispatcher.drain().await.is_empty());
        assert_eq!(send_count(&control), 1, "never resent");
    }
}

#[tokio::test]
async fn a_target_without_a_causal_observer_holds_before_sending() {
    let pool = owner_pool().await;
    let (goal_id, request_id) = admit(&pool, None, "Create result.txt containing READY.").await;
    // The trait default: no observer can attribute a start to a request.
    let control = Arc::new(RecordingControl::default());
    let results = pty_dispatcher(&pool, control.clone()).drain().await;
    assert!(
        matches!(
            &results[..],
            [DispatchResult::Held { state: RunState::Degraded, detail, .. }]
                if detail.starts_with(OBSERVER_CAPABILITY_MISSING)
        ),
        "{results:?}"
    );
    assert_eq!(
        dispatch_row(&pool, &request_id).await,
        ("released".to_owned(), None, None),
        "the claim is given back: nothing was sent"
    );
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Degraded);
    assert!(control.ops().is_empty(), "nothing was transmitted");
}

#[tokio::test]
async fn a_failure_code_that_may_follow_a_write_is_uncertain_and_never_released() {
    let pool = owner_pool().await;
    let (goal_id, request_id) = admit(&pool, None, "Create result.txt containing READY.").await;
    // A paired host's INTERNAL answer can come after it already typed the instruction.
    let control = Arc::new(RecordingControl::scripted(ReceiptScript::Fixed(
        Delivery::from_error_code(Some("INTERNAL")),
    )));
    let dispatcher = pty_dispatcher(&pool, control.clone());
    assert_eq!(
        dispatcher.drain().await,
        vec![DispatchResult::Transmitted {
            request_id: request_id.clone(),
            outcome: SendOutcome::Uncertain {
                code: "INTERNAL".into()
            },
        }]
    );
    assert_eq!(
        dispatch_row(&pool, &request_id).await,
        ("uncertain".to_owned(), Some("INTERNAL".to_owned()), None),
        "the row is not released: bytes may have been typed"
    );
    assert_eq!(
        run_state(&pool, &goal_id).await,
        RunState::DeliveryUncertain
    );
    assert!(dispatcher.drain().await.is_empty());
    assert_eq!(send_count(&control), 1, "never resent");
}

#[tokio::test]
async fn only_a_later_idle_reading_of_the_bound_pane_settles_a_pty_run() {
    let pool = owner_pool().await;
    let (goal_id, request_id) = admit(&pool, None, "Create result.txt containing READY.").await;
    let control = Arc::new(RecordingControl::observing());
    pty_dispatcher(&pool, control).drain().await;
    let run = pty_run_id(PANE, EPOCH, 1);
    assert_eq!(bound_run(&pool, &goal_id).await, Some(run.clone()));
    // The start reading itself, another host's pane and another pane settle nothing.
    for (host, pane, sequence) in [
        (HOST, PANE, 1),
        ("host-b", PANE, 9),
        (HOST, "pane-other", 9),
    ] {
        assert_eq!(
            record_pty_settle(
                &pool,
                &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                host,
                pane,
                EPOCH,
                sequence
            )
            .await
            .unwrap(),
            PtySettle::Ignored
        );
    }
    // A reading of another observer epoch (the daemon restarted) cannot be ordered against
    // the start: nothing is recorded, restart reconciliation decides.
    assert_eq!(
        record_pty_settle(
            &pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            HOST,
            PANE,
            "rc1",
            9
        )
        .await
        .unwrap(),
        PtySettle::OtherEpoch {
            request_id: request_id.clone(),
            run_id: sqlx::query_scalar(
                "SELECT run_id FROM supervisor_dispatches WHERE request_id = ?"
            )
            .bind(&request_id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    );
    assert_eq!(dispatch_row(&pool, &request_id).await.0, "started");

    let PtySettle::Settled(settled) = record_pty_settle(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        HOST,
        PANE,
        EPOCH,
        2,
    )
    .await
    .unwrap() else {
        panic!("the next idle reading of the run's epoch settles it");
    };
    assert_eq!(settled.state, DispatchState::Settled);
    assert!(
        settled.run_id.is_some_and(|id| id != run),
        "the attempt's own id"
    );
    assert_eq!(bound_run(&pool, &goal_id).await, None, "the live run ended");
    // A second idle reading has no live run to settle.
    assert_eq!(
        record_pty_settle(
            &pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            HOST,
            PANE,
            EPOCH,
            3
        )
        .await
        .unwrap(),
        PtySettle::Ignored
    );
}

/// A local target whose pane goes idle again before the dispatcher commits the start. Inside
/// the delivery it plays the hub observer for that idle reading, in the observer's order: note
/// the reading in the ledger, then ask the store, which has no started run to settle yet.
struct IdleBeforeCommit {
    pool: SqlitePool,
    idle: Arc<IdleLedger>,
    observed: Mutex<Option<PtySettle>>,
}

#[async_trait]
impl AgentControl for IdleBeforeCommit {
    async fn execute(
        &self,
        _host_id: Option<&str>,
        _op: AgentOp,
    ) -> ferryx_hub::error::Result<Value> {
        Ok(json!({"ok": true}))
    }

    async fn deliver(&self, send: &WorkerSend) -> Delivery {
        self.idle.note_idle(&send.session_id, EPOCH, 2);
        let observed = record_pty_settle(
            &self.pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            HOST,
            &send.session_id,
            EPOCH,
            2,
        )
        .await
        .unwrap();
        *self.observed.lock().unwrap() = Some(observed);
        Delivery::Started(StartReceipt {
            request_id: send.request_id.clone(),
            session_id: send.session_id.clone(),
            run_id: pty_run_id(&send.session_id, EPOCH, 1),
        })
    }
}

#[tokio::test]
async fn an_idle_reading_before_the_start_commits_still_settles_the_run() {
    let pool = owner_pool().await;
    let (goal_id, request_id) = admit(&pool, None, "Create result.txt containing READY.").await;
    let idle = Arc::new(IdleLedger::default());
    let control = Arc::new(IdleBeforeCommit {
        pool: pool.clone(),
        idle: idle.clone(),
        observed: Mutex::new(None),
    });
    let (probe_tx, mut probe_rx) = mpsc::unbounded_channel();
    let dispatcher = Dispatcher::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        control.clone(),
        ferryx_hub::supervisor::run_queue::RunQueue::new(
            pool.clone(),
            ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        ),
        HOST,
    )
    .with_idle_ledger(idle)
    .with_settle_probe(probe_tx);
    assert_eq!(
        dispatcher.drain().await,
        vec![DispatchResult::Transmitted {
            request_id: request_id.clone(),
            outcome: SendOutcome::Started,
        }]
    );
    assert_eq!(
        control.observed.lock().unwrap().clone(),
        Some(PtySettle::Ignored),
        "the observer's own settle came too early to find a started run"
    );
    assert_eq!(
        dispatch_row(&pool, &request_id).await,
        ("settled".to_owned(), None, None),
        "the dispatcher settled it from the ledger right after its commit"
    );
    assert_eq!(bound_run(&pool, &goal_id).await, None);
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Verifying);
    assert_eq!(
        probe_rx.try_recv().ok().as_deref(),
        Some(request_id.as_str())
    );
}

#[tokio::test]
async fn a_settle_right_after_the_start_never_strands_the_goal_in_dispatching() {
    let pool = owner_pool().await;
    let (goal_id, request_id) = admit(&pool, None, "Create result.txt containing READY.").await;
    let idle = Arc::new(IdleLedger::default());
    let dispatcher = pty_dispatcher(&pool, Arc::new(RecordingControl::observing()))
        .with_idle_ledger(idle.clone());
    dispatcher.drain().await;
    // The start and the move to running committed together.
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Running);
    assert_eq!(dispatch_row(&pool, &request_id).await.0, "started");
    // The run ends at once: the observer's idle reading arrives after that commit.
    idle.note_idle(PANE, EPOCH, 2);
    let PtySettle::Settled(settled) = record_pty_settle(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        HOST,
        PANE,
        EPOCH,
        2,
    )
    .await
    .unwrap() else {
        panic!("the idle reading after the start settles the run");
    };
    assert_eq!(settled.request_id, request_id);
    assert_eq!(run_state(&pool, &goal_id).await, RunState::Verifying);
    assert_eq!(bound_run(&pool, &goal_id).await, None);
}

#[tokio::test]
async fn a_start_that_cannot_commit_with_its_running_goal_writes_no_start_and_is_uncertain() {
    let pool = owner_pool().await;
    let (goal_id, request_id) = admit(&pool, None, "Create result.txt containing READY.").await;
    // An injected store failure on exactly the goal's move to running.
    sqlx::query(
        "CREATE TRIGGER refuse_running BEFORE UPDATE OF phase ON supervisor_goals
         WHEN NEW.phase = 'running'
         BEGIN SELECT RAISE(ABORT, 'injected store failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let control = Arc::new(RecordingControl::observing());
    let dispatcher = pty_dispatcher(&pool, control.clone());
    assert_eq!(
        dispatcher.drain().await,
        vec![DispatchResult::Transmitted {
            request_id: request_id.clone(),
            outcome: SendOutcome::Uncertain {
                code: START_NOT_RECORDED.into()
            },
        }]
    );
    assert_eq!(
        dispatch_row(&pool, &request_id).await,
        (
            "uncertain".to_owned(),
            Some(START_NOT_RECORDED.to_owned()),
            None
        ),
        "the start rolled back with the failed move: no run is recorded"
    );
    assert_eq!(bound_run(&pool, &goal_id).await, None);
    assert_eq!(
        run_state(&pool, &goal_id).await,
        RunState::DeliveryUncertain
    );
    assert!(dispatcher.drain().await.is_empty());
    assert_eq!(send_count(&control), 1, "never resent");
}

/// A goal on `HOST` with `PANE` bound, served by a dispatcher on another machine, so `HOST`
/// is a paired host.
async fn paired_goal(pool: &SqlitePool) -> (String, String) {
    let (goal_id, request_id) = admit(pool, None, "Create result.txt containing READY.").await;
    let binding = execution_binding_of(pool, &goal_id).await.unwrap().unwrap();
    attach_session(pool, &goal_id, binding.generation, PANE)
        .await
        .unwrap();
    (goal_id, request_id)
}

/// One recorded `Wait`: the host it went to, its session, its `until`, its instance and its
/// `after` sequence.
type HostWait = (Option<String>, String, String, Option<String>, u64);

fn host_waits(control: &RecordingControl) -> Vec<HostWait> {
    control
        .ops()
        .into_iter()
        .filter_map(|(host, op)| match op {
            AgentOp::Wait {
                session_id,
                until,
                instance,
                after,
                ..
            } => Some((host, session_id, until, instance, after)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_paired_host_run_settles_from_a_wait_on_that_host() {
    let pool = owner_pool().await;
    let (goal_id, request_id) = paired_goal(&pool).await;
    let control = Arc::new(RecordingControl::observing());
    // The host's agent-control Wait answers with the pane's next idle reading.
    *control.result.lock().unwrap() = json!({
        "gap": false,
        "instance": EPOCH,
        "observation": {"sessionId": PANE, "state": "idle", "promptId": null, "sequence": 2},
        "afterSequence": 2,
    });
    let (probe_tx, mut probe_rx) = mpsc::unbounded_channel();
    let dispatcher = Dispatcher::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        control.clone(),
        ferryx_hub::supervisor::run_queue::RunQueue::new(
            pool.clone(),
            ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        ),
        LOCAL_HOST_ID,
    )
    .with_settle_probe(probe_tx);
    assert_eq!(
        dispatcher.drain().await,
        vec![DispatchResult::Transmitted {
            request_id: request_id.clone(),
            outcome: SendOutcome::Started,
        }]
    );
    let noticed = timeout(DEADLINE, probe_rx.recv())
        .await
        .expect("settle probe");
    assert_eq!(noticed.as_deref(), Some(request_id.as_str()));
    assert_eq!(
        dispatch_row(&pool, &request_id).await,
        ("settled".to_owned(), None, None)
    );
    assert_eq!(bound_run(&pool, &goal_id).await, None);
    assert_eq!(
        host_waits(&control),
        vec![(
            Some(HOST.to_owned()),
            PANE.to_owned(),
            "idle".to_owned(),
            Some(EPOCH.to_owned()),
            1
        )],
        "one wait on the host, for an idle reading after the start reading"
    );
}

/// A dispatcher that ends with its hub generation (a stand-down drops it) takes its paired
/// settle watches with it: nothing it started records a settle on the standby. The settle
/// probe's sender lives in the dispatcher and in each watch, so the probe closes only once
/// every watch is gone; a detached watch would report the run unobserved after its waits.
#[tokio::test]
async fn a_dropped_dispatcher_ends_its_paired_settle_watches() {
    let pool = owner_pool().await;
    let (_goal_id, request_id) = paired_goal(&pool).await;
    let control = Arc::new(RecordingControl::observing());
    let (probe_tx, mut probe_rx) = mpsc::unbounded_channel();
    let dispatcher = Dispatcher::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        control.clone(),
        ferryx_hub::supervisor::run_queue::RunQueue::new(
            pool.clone(),
            ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        ),
        LOCAL_HOST_ID,
    )
    .with_settle_probe(probe_tx);
    assert_eq!(
        dispatcher.drain().await,
        vec![DispatchResult::Transmitted {
            request_id: request_id.clone(),
            outcome: SendOutcome::Started,
        }]
    );

    drop(dispatcher);

    let report = timeout(DEADLINE, probe_rx.recv())
        .await
        .expect("the watches ended with the dispatcher");
    assert_eq!(
        report, None,
        "no settle was recorded after the dispatcher was dropped"
    );
    assert_eq!(dispatch_row(&pool, &request_id).await.0, "started");
}

#[tokio::test]
async fn a_paired_host_run_whose_end_cannot_be_observed_holds_its_goal() {
    let pool = owner_pool().await;
    let (goal_id, request_id) = paired_goal(&pool).await;
    // The default result is no wait reply at all.
    let control = Arc::new(RecordingControl::observing());
    let worker = PtyWorker::new(
        control.clone(),
        Arc::clone(ferryx_hub::supervisor::SupervisorRuntime::of_test_thread().revocations()),
    )
    .with_settle_watch(SettleWatch {
        wait: Duration::from_millis(10),
        backoff: Duration::ZERO,
        failures: 3,
        max: DEADLINE,
    });
    let (probe_tx, mut probe_rx) = mpsc::unbounded_channel();
    let dispatcher = Dispatcher::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        control.clone(),
        ferryx_hub::supervisor::run_queue::RunQueue::new(
            pool.clone(),
            ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        ),
        LOCAL_HOST_ID,
    )
    .with_pty_worker(Arc::new(worker))
    .with_settle_probe(probe_tx);
    assert_eq!(
        dispatcher.drain().await,
        vec![DispatchResult::Transmitted {
            request_id: request_id.clone(),
            outcome: SendOutcome::Started,
        }]
    );
    let noticed = timeout(DEADLINE, probe_rx.recv())
        .await
        .expect("unobserved probe");
    assert_eq!(noticed.as_deref(), Some(request_id.as_str()));
    let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
    assert_eq!(goal.run_state, RunState::DeliveryUncertain);
    assert_eq!(
        dispatch_row(&pool, &request_id).await.0,
        "uncertain",
        "the run may still be going: nothing is sent again"
    );
    assert_eq!(host_waits(&control).len(), 3, "bounded: three failed waits");
    assert!(dispatcher.drain().await.is_empty());
    assert_eq!(send_count(&control), 1, "never resent");
}

#[tokio::test]
async fn an_mhc_goal_without_a_worker_engine_is_held() {
    let pool = owner_pool().await;
    let (goal_id, request_id) = admit(&pool, Some(ExecutionKind::Mhc), "Create result.txt.").await;
    let binding = execution_binding_of(&pool, &goal_id)
        .await
        .unwrap()
        .unwrap();
    attach_session(&pool, &goal_id, binding.generation, MHC_SESSION)
        .await
        .unwrap();
    let control = Arc::new(RecordingControl::observing());
    let results = pty_dispatcher(&pool, control.clone()).drain().await;
    assert!(
        matches!(
            &results[..],
            [DispatchResult::Held { request_id: held, state: RunState::Degraded, detail }]
                if held == &request_id && detail.starts_with(MHC_WORKER_UNAVAILABLE)
        ),
        "{results:?}"
    );
    assert!(control.ops().is_empty(), "an mhc goal never reaches a pane");
}
