//! The dispatcher's sends go through the work store: what the fake pane is typed, and what the
//! store holds afterwards.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ferryx_hub::agent_control::{
    AgentControl, AgentOp, Delivery, StartReceipt, WorkerSend, LOCAL_HOST_ID,
};
use ferryx_hub::goals::contract::RequirementSpec;
use ferryx_hub::storage::WriteTx;
use ferryx_hub::supervisor::dispatcher::{DispatchResult, Dispatcher};
use ferryx_hub::supervisor::receipts::{
    record_pty_settle, PtySettle, SettleNotice, WorkerTransport,
};
use ferryx_hub::supervisor::run_queue::RunQueue;
use ferryx_hub::supervisor::*;
use ferryx_hub_core::supervisor::delivery::Revocations;
use ferryx_hub_work::store::{self, Context, NewGoal};
use ferryx_hub_work::{BlockKind, Command, NotSentReason, Phase, SendResolution, Work};
use sqlx::SqlitePool;
use uuid::Uuid;

#[path = "../../../ferryx-hub-core/tests/support/old_states.rs"]
mod old_states;

const PANE: &str = "pane-chosen";

/// What the pane answers next; it is typed into only when the bytes left the hub.
#[derive(Clone, Copy)]
enum Answer {
    Start,
    Refuse(&'static str),
    Lost,
}

#[derive(Default)]
struct Pane {
    answers: Mutex<VecDeque<Answer>>,
    typed: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl WorkerTransport for Pane {
    async fn deliver(&self, send: &WorkerSend, _settled: SettleNotice) -> Delivery {
        let answer = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Answer::Start);
        if let Answer::Refuse(code) = answer {
            return Delivery::from_error_code(Some(code));
        }
        self.typed.lock().unwrap().push(send.session_id.clone());
        match answer {
            Answer::Start => Delivery::Started(StartReceipt {
                request_id: send.request_id.clone(),
                session_id: send.session_id.clone(),
                run_id: format!("pty:{}:1:1", send.session_id),
            }),
            Answer::Lost | Answer::Refuse(_) => Delivery::Uncertain {
                accepted: true,
                code: "REPLY_LOST".to_owned(),
            },
        }
    }
}

/// The agent control of every machine: stops fail while `refusing`.
#[derive(Default)]
struct Control {
    refusing: std::sync::atomic::AtomicBool,
    /// The pane no longer exists: it cannot be stopped and the host does not list it.
    gone: std::sync::atomic::AtomicBool,
    /// The interrupt is accepted and the worker goes on working.
    deaf: std::sync::atomic::AtomicBool,
    /// The worker had finished by itself before anything reached it.
    finished: std::sync::atomic::AtomicBool,
    interrupted: std::sync::atomic::AtomicBool,
    stops: Mutex<Vec<(Option<String>, String)>>,
    /// What the daemon says to `CloseRequest`; unset, it answers as one that cannot tell.
    receipt: Mutex<Option<serde_json::Value>>,
    /// The request ids asked about with `CloseRequest`.
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl AgentControl for Control {
    async fn execute(
        &self,
        host: Option<&str>,
        op: AgentOp,
    ) -> ferryx_hub::error::Result<serde_json::Value> {
        use std::sync::atomic::Ordering::SeqCst;
        let offline = || ferryx_hub::error::HubError::Message("offline".to_owned());
        let gone = self.gone.load(SeqCst);
        if let AgentOp::CloseRequest { request_id, .. } = &op {
            self.asked.lock().unwrap().push(request_id.clone());
        }
        if let (AgentOp::CloseRequest { .. }, Some(receipt)) =
            (&op, self.receipt.lock().unwrap().clone())
        {
            return Ok(receipt);
        }
        if let AgentOp::Stop { session_id, .. } = op {
            self.stops
                .lock()
                .unwrap()
                .push((host.map(str::to_owned), session_id));
            if gone || self.refusing.load(SeqCst) {
                return Err(offline());
            }
            self.interrupted.store(true, SeqCst);
            return Ok(serde_json::json!({}));
        }
        if self.refusing.load(SeqCst) {
            return Err(offline());
        }
        if matches!(op, AgentOp::Read { .. }) {
            let idle = self.finished.load(SeqCst)
                || (self.interrupted.load(SeqCst) && !self.deaf.load(SeqCst));
            let state = if idle { "idle" } else { "working" };
            return Ok(serde_json::json!({"session": {"state": state}}));
        }
        let listed: Vec<_> = (!gone)
            .then(|| serde_json::json!({ "sessionId": PANE }))
            .into_iter()
            .collect();
        Ok(serde_json::json!({ "sessions": listed }))
    }
}

struct World {
    pool: SqlitePool,
    pane: Arc<Pane>,
    control: Arc<Control>,
    dispatcher: Dispatcher,
    goal: String,
}

impl World {
    /// One admitted goal whose owner chose the pane `PANE`.
    async fn new(answers: &[Answer]) -> Self {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let (identity, project, _) = provision_owner(
            &pool,
            "owner",
            "project",
            "repo",
            LOCAL_HOST_ID,
            "/tmp/.git",
        )
        .await
        .unwrap();
        let request = AdmitRequest {
            supervisor_id: identity.supervisor_id,
            owner_principal: "owner".to_owned(),
            source_adapter: ChannelProvider::CLI,
            source_message_id: "m1".to_owned(),
            body: "do it".to_owned(),
            project_id: project.project_id,
            channel_binding_id: None,
            target: ExecutionTarget {
                kind: ExecutionKind::Pty,
                host_id: LOCAL_HOST_ID.to_owned(),
            },
            title: "title".to_owned(),
            cwd: "/tmp".to_owned(),
            instruction: "do it".to_owned(),
            requirements: vec![RequirementSpec {
                id: "r1".to_owned(),
                text: "it works".to_owned(),
                verifier: "owner".to_owned(),
            }],
            mode: ferryx_hub::goals::types::GoalMode::Full,
            turn_limit: 3,
            operation_grant: Vec::new(),
        };
        let session = BoundSession {
            host_id: LOCAL_HOST_ID.to_owned(),
            session_id: PANE.to_owned(),
        };
        let goal_id = Uuid::new_v4();
        let new = NewGoal {
            request: &request,
            goal_id,
            source_message_id: "m1",
            done_signals: "[]",
            session: Some(&session),
            observed: false,
            blocks: Vec::new(),
        };
        let revocations = Revocations::default();
        let context = Context {
            revocations: &revocations,
            now_ms: 1,
            delivery: None,
        };
        let mut tx = pool.begin_write().await.unwrap();
        store::admit_in(&mut tx, &context, &new).await.unwrap();
        tx.commit().await.unwrap();
        let pane = Arc::new(Pane {
            answers: Mutex::new(answers.iter().copied().collect()),
            typed: Mutex::default(),
        });
        let runtime = SupervisorRuntime::of_test_thread();
        let control = Arc::new(Control::default());
        let dispatcher = Dispatcher::new(
            pool.clone(),
            Arc::clone(&runtime),
            Arc::clone(&control) as Arc<dyn AgentControl>,
            RunQueue::new(pool.clone(), runtime),
            LOCAL_HOST_ID,
        )
        .with_pty_worker(Arc::clone(&pane) as Arc<dyn WorkerTransport>);
        Self {
            pool,
            pane,
            control,
            dispatcher,
            goal: goal_id.to_string(),
        }
    }

    async fn work(&self) -> Work {
        let mut conn = self.pool.acquire().await.unwrap();
        store::load(&mut conn, &self.goal).await.unwrap()
    }

    async fn next_run_id(&self) -> String {
        let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM supervisor_goal_runs")
            .fetch_one(&self.pool)
            .await
            .unwrap();
        if runs == 0 {
            "left".to_owned()
        } else {
            format!("left-{runs}")
        }
    }

    /// The 90 s between two refusals have passed.
    async fn wait_out_refusal(&self) {
        sqlx::query("UPDATE supervisor_goals SET retry_not_before_ms = 0 WHERE goal_id = ?")
            .bind(&self.goal)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    fn typed(&self) -> Vec<String> {
        self.pane.typed.lock().unwrap().clone()
    }

    async fn notices(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM work_outbox WHERE goal_id = ?")
            .bind(&self.goal)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn an_instruction_refused_twice_is_typed_once() {
    let w = World::new(&[
        Answer::Refuse("CONTROL_CONFLICT"),
        Answer::Refuse("CONTROL_CONFLICT"),
        Answer::Start,
    ])
    .await;
    w.dispatcher.drain().await;
    // Not before the delay.
    w.dispatcher.drain().await;
    assert_eq!(w.work().await.refusals, 1);
    for _ in 0..2 {
        w.wait_out_refusal().await;
        w.dispatcher.drain().await;
    }
    let work = w.work().await;
    assert_eq!(
        (work.phase, work.refusals),
        (Phase::Running, 0),
        "{:?}",
        work.blocks
    );
    assert_eq!(w.typed(), [PANE]);
}

#[tokio::test]
async fn a_lost_lease_leaves_the_goal_queued_without_a_pause() {
    for code in ["SUPERVISOR_NOT_HOLDER", "STALE_SUPERVISOR_FENCE"] {
        let w = World::new(&[Answer::Refuse(code)]).await;
        w.dispatcher.drain().await;
        let work = w.work().await;
        assert_eq!((work.phase, work.refusals), (Phase::Queued, 0), "{code}");
        assert!(work.blocks.is_empty(), "{code}: {:?}", work.blocks);
        let claims: i64 =
            sqlx::query_scalar("SELECT count(*) FROM supervisor_goal_runs WHERE goal_id = ?")
                .bind(&w.goal)
                .fetch_one(&w.pool)
                .await
                .unwrap();
        assert_eq!(claims, 1, "{code}: the send was claimed");
        assert!(w.typed().is_empty(), "{code}");
    }
}

#[tokio::test]
async fn a_lost_reply_is_an_unknown_send_told_once_and_never_typed_again() {
    let w = World::new(&[Answer::Lost]).await;
    w.dispatcher.drain().await;
    w.dispatcher.drain().await;
    let work = w.work().await;
    assert_eq!(work.phase, Phase::Sending);
    assert!(work.has_block(BlockKind::UnknownSend));
    assert_eq!(w.notices().await, 1);
    assert_eq!(w.typed(), [PANE]);
}

#[tokio::test]
async fn an_open_pane_of_a_stopped_run_blocks_a_second_worker() {
    let w = World::new(&[]).await;
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, created_at,
                fap_thread, pane_state)
         VALUES('old', ?, 1, 'omo', 'stopped', 'now', 'pane-old', 'open')",
    )
    .bind(&w.goal)
    .execute(&w.pool)
    .await
    .unwrap();
    w.dispatcher.drain().await;
    let work = w.work().await;
    assert_eq!(work.phase, Phase::Queued);
    assert!(
        work.has_block(BlockKind::OwnerDecision),
        "{:?}",
        work.blocks
    );
    assert!(w.typed().is_empty());
}

#[tokio::test]
async fn an_idle_reading_of_the_pane_ends_the_run_once() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    let runtime = SupervisorRuntime::of_test_thread();
    for expected in [true, false] {
        let settled = record_pty_settle(&w.pool, &runtime, LOCAL_HOST_ID, PANE, "1", 2)
            .await
            .unwrap();
        assert_eq!(matches!(settled, PtySettle::Settled(_)), expected);
    }
    assert_eq!(w.work().await.phase, Phase::Checking);
}

/// The hub stops right after the claim; `handed` is its record that typing had begun.
async fn claimed_and_gone(w: &World, handed: bool) {
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    let claim = Command::Claim {
        run_id: w.next_run_id().await,
        harness_id: String::new(),
        account_id: String::new(),
    };
    store::apply(&w.pool, &context, &w.goal, claim)
        .await
        .unwrap();
    if handed {
        sqlx::query("UPDATE supervisor_goal_runs SET handed_at = 'now' WHERE run_id LIKE 'left%'")
            .execute(&w.pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_succeeded_run_row_left_running_goes_to_its_check() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    sqlx::query("UPDATE supervisor_goal_runs SET state = 'succeeded' WHERE goal_id = ?")
        .bind(&w.goal)
        .execute(&w.pool)
        .await
        .unwrap();
    w.dispatcher.sweep().await;
    assert_eq!(w.work().await.phase, Phase::Checking);
    assert_eq!(w.typed(), [PANE]);
}

#[tokio::test]
async fn a_claim_never_typed_goes_out_again_by_itself() {
    let w = World::new(&[]).await;
    claimed_and_gone(&w, false).await;
    w.dispatcher.sweep().await;
    assert_eq!(w.work().await.phase, Phase::Queued);
    w.dispatcher.drain().await;
    assert_eq!(w.typed(), [PANE]);
}

#[tokio::test]
async fn a_claim_being_typed_is_an_unknown_send_even_when_two_hubs_start() {
    let w = World::new(&[]).await;
    claimed_and_gone(&w, true).await;
    tokio::join!(w.dispatcher.sweep(), w.dispatcher.sweep());
    w.dispatcher.drain().await;
    let work = w.work().await;
    assert!(work.has_block(BlockKind::UnknownSend), "{:?}", work.blocks);
    assert_eq!(w.notices().await, 1);
    assert!(w.typed().is_empty());
}

async fn stop_is_repeated(host: Option<&str>) {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    if let Some(host) = host {
        sqlx::query("UPDATE supervisor_execution_bindings SET host_id = ? WHERE goal_id = ?")
            .bind(host)
            .bind(&w.goal)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: 1,
        delivery: None,
    };
    let pause = Command::Pause {
        revision: w.work().await.revision,
    };
    // The hub stops between this commit and the stop.
    store::apply(&w.pool, &context, &w.goal, pause)
        .await
        .unwrap();
    let set = |refusing| {
        w.control
            .refusing
            .store(refusing, std::sync::atomic::Ordering::SeqCst)
    };
    let rows: Vec<(String, Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT state, fap_thread, pane_state, stop_asked_at FROM supervisor_goal_runs",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert!(rows.iter().any(|r| r.3.is_some()), "{rows:?}");
    set(true);
    w.dispatcher.sweep().await;
    set(false);
    w.dispatcher.sweep().await;
    w.dispatcher.sweep().await;
    let asked = (host.map(str::to_owned), PANE.to_owned());
    assert_eq!(*w.control.stops.lock().unwrap(), [asked.clone(), asked]);
}

#[tokio::test]
async fn a_stop_lost_in_a_crash_is_repeated_until_the_pane_closes() {
    stop_is_repeated(None).await;
}

#[tokio::test]
async fn a_stop_reaches_the_paired_host_of_the_worker() {
    stop_is_repeated(Some("paired")).await;
}

#[tokio::test]
async fn a_pane_launched_but_never_typed_into_is_stopped_before_the_next_send() {
    let w = World::new(&[]).await;
    claimed_and_gone(&w, false).await;
    sqlx::query(
        "UPDATE supervisor_goal_runs SET fap_thread = 'pane-launched', pane_state = 'open',
                pane_request = 'left' WHERE run_id LIKE 'left%'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    w.dispatcher.sweep().await;
    w.dispatcher.drain().await;
    let stopped = [(None, "pane-launched".to_owned())];
    assert_eq!(*w.control.stops.lock().unwrap(), stopped);
    assert_eq!(w.typed(), [PANE]);
}

#[tokio::test]
async fn a_restart_after_the_start_types_nothing_again() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    w.dispatcher.sweep().await;
    w.dispatcher.drain().await;
    assert_eq!(w.work().await.phase, Phase::Running);
    assert_eq!(w.typed(), [PANE]);
    assert_eq!(w.notices().await, 0);
}

#[tokio::test]
async fn a_launch_held_on_setup_is_retried_three_times_and_typed_once() {
    let w = World::new(&[]).await;
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: 1,
        delivery: None,
    };
    for round in 0..4 {
        claimed_and_gone(&w, false).await;
        let claimed = w.work().await;
        let claimed = claimed.attempt().unwrap();
        let attempt = ferryx_hub_work::Attempt {
            request: claimed.request,
            generation: claimed.generation,
            run_id: sqlx::query_scalar(
                "SELECT run_id FROM supervisor_dispatches WHERE goal_id = ? AND state = 'claimed'",
            )
            .bind(&w.goal)
            .fetch_one(&w.pool)
            .await
            .unwrap(),
        };
        let held = [
            Command::NotSent {
                attempt,
                reason: NotSentReason::Held,
            },
            Command::OpenBlock {
                kind: BlockKind::SetupMissing,
                reference: None,
                detail: Some("no coding agent is installed".to_owned()),
            },
        ];
        for command in held {
            store::apply(&w.pool, &context, &w.goal, command)
                .await
                .unwrap();
        }
        let retried = w.dispatcher.retry_config_failures().await;
        assert_eq!(!retried.is_empty(), round < 3, "round {round}");
        if round == 3 {
            break;
        }
        assert!(!w.work().await.has_block(BlockKind::SetupMissing));
    }
    assert!(w.typed().is_empty());
}

#[tokio::test]
async fn a_stop_left_over_never_reaches_a_pane_a_newer_run_uses() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, created_at,
                fap_thread, pane_state, stop_asked_at)
         VALUES('old', ?, 9, 'omo', 'stopped', 'now', ?, 'open', 'now')",
    )
    .bind(&w.goal)
    .bind(PANE)
    .execute(&w.pool)
    .await
    .unwrap();
    w.dispatcher.sweep().await;
    assert!(w.control.stops.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_launch_whose_pane_was_never_answered_waits_for_the_owner() {
    let w = World::new(&[]).await;
    claimed_and_gone(&w, false).await;
    sqlx::query(
        "UPDATE supervisor_goal_runs SET pane_launch = 'left:launch' WHERE run_id LIKE 'left%'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    w.dispatcher.sweep().await;
    w.dispatcher.drain().await;
    let work = w.work().await;
    assert!(
        work.has_block(BlockKind::OwnerDecision),
        "{:?}",
        work.blocks
    );
    assert!(w.typed().is_empty());
}

#[tokio::test]
async fn a_resend_answered_before_a_crash_stops_the_first_worker_before_it_sends() {
    let w = World::new(&[Answer::Lost]).await;
    w.dispatcher.drain().await;
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: 1,
        delivery: None,
    };
    let resend = Command::ResolveSend {
        revision: w.work().await.revision,
        resolution: SendResolution::Resend,
    };
    // The hub stops between this commit and the stop; the host does not answer at first.
    store::apply(&w.pool, &context, &w.goal, resend)
        .await
        .unwrap();
    w.control
        .refusing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    w.dispatcher.drain().await;
    let work = w.work().await;
    assert!(
        work.has_block(BlockKind::HostUnreachable),
        "{:?}",
        work.blocks
    );
    assert_eq!(w.typed(), [PANE]);
    w.control
        .refusing
        .store(false, std::sync::atomic::Ordering::SeqCst);
    w.dispatcher.drain().await;
    let work = w.work().await;
    assert!(
        !work.has_block(BlockKind::HostUnreachable),
        "{:?}",
        work.blocks
    );
    let asked = (None, PANE.to_owned());
    assert_eq!(*w.control.stops.lock().unwrap(), [asked.clone(), asked]);
    assert_eq!(w.typed(), [PANE, PANE]);
}

/// The undelivered stop's block is open and the pane is then recorded closed by `closing`, with
/// nothing closing the block: the next sweep closes it and the instruction goes out.
async fn a_closed_pane_releases_the_stop_block(closing: &'static str) {
    let w = World::new(&[Answer::Lost]).await;
    w.dispatcher.drain().await;
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: 1,
        delivery: None,
    };
    let resend = Command::ResolveSend {
        revision: w.work().await.revision,
        resolution: SendResolution::Resend,
    };
    store::apply(&w.pool, &context, &w.goal, resend)
        .await
        .unwrap();
    w.control
        .refusing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    w.dispatcher.drain().await;
    assert!(w.work().await.has_block(BlockKind::HostUnreachable));
    sqlx::query(closing)
        .bind(PANE)
        .execute(&w.pool)
        .await
        .unwrap();
    w.dispatcher.sweep().await;
    let work = w.work().await;
    assert!(
        !work.has_block(BlockKind::HostUnreachable),
        "{:?}",
        work.blocks
    );
    w.dispatcher.drain().await;
    assert_eq!(w.typed(), [PANE, PANE]);
}

#[tokio::test]
async fn a_crash_after_the_stopped_pane_is_recorded_leaves_no_block() {
    a_closed_pane_releases_the_stop_block(
        "UPDATE supervisor_goal_runs SET pane_state = 'closed'
          WHERE fap_thread = ? AND stop_asked_at IS NOT NULL",
    )
    .await;
}

#[tokio::test]
async fn a_pane_the_run_queue_closed_first_leaves_no_block() {
    // The statement of the run queue's own stop.
    a_closed_pane_releases_the_stop_block(
        "UPDATE supervisor_goal_runs SET pane_state = 'closed'
          WHERE fap_thread = ? AND pane_state IN ('open','kept')",
    )
    .await;
}

fn context(revocations: &Revocations) -> Context<'_> {
    Context {
        revocations,
        now_ms: 1,
        delivery: None,
    }
}

async fn resend(w: &World) {
    let revocations = Revocations::default();
    let resolve = Command::ResolveSend {
        revision: w.work().await.revision,
        resolution: SendResolution::Resend,
    };
    store::apply(&w.pool, &context(&revocations), &w.goal, resolve)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_lost_run_is_not_revived_and_resent_by_the_sweep() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    w.control
        .gone
        .store(true, std::sync::atomic::Ordering::SeqCst);
    w.dispatcher.census_started_runs().await;
    for _ in 0..2 {
        w.dispatcher.sweep().await;
        w.dispatcher.drain().await;
    }
    let work = w.work().await;
    assert_eq!(work.phase, Phase::Running);
    assert!(work.has_block(BlockKind::UnknownSend), "{:?}", work.blocks);
    assert_eq!(w.typed(), [PANE]);
}

#[tokio::test]
async fn a_resend_stops_a_kept_pane_before_it_sends() {
    let w = World::new(&[Answer::Lost]).await;
    w.dispatcher.drain().await;
    sqlx::query("UPDATE supervisor_goal_runs SET pane_state = 'kept'")
        .execute(&w.pool)
        .await
        .unwrap();
    resend(&w).await;
    w.dispatcher.drain().await;
    assert_eq!(*w.control.stops.lock().unwrap(), [(None, PANE.to_owned())]);
    assert_eq!(w.typed(), [PANE, PANE]);
}

#[tokio::test]
async fn a_store_error_after_typing_is_an_unknown_send() {
    let w = World::new(&[Answer::Lost]).await;
    sqlx::query(
        "CREATE TRIGGER lost_acceptance BEFORE UPDATE OF accepted_at ON supervisor_dispatches
         BEGIN SELECT RAISE(ABORT, 'disk'); END",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    w.dispatcher.drain().await;
    w.wait_out_refusal().await;
    w.dispatcher.sweep().await;
    w.dispatcher.drain().await;
    let work = w.work().await;
    assert!(work.has_block(BlockKind::UnknownSend), "{:?}", work.blocks);
    assert_eq!(w.typed(), [PANE]);
}

#[tokio::test]
async fn a_run_whose_result_cannot_be_read_yet_is_left_alone_for_a_while() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    // A run of the queue, swept before its pane launcher is installed.
    sqlx::query("UPDATE supervisor_goal_runs SET pane_request = run_id")
        .execute(&w.pool)
        .await
        .unwrap();
    w.dispatcher.sweep().await;
    w.dispatcher.sweep().await;
    let work = w.work().await;
    assert_eq!(work.phase, Phase::Running);
    assert!(!work.has_block(BlockKind::UnknownSend), "{:?}", work.blocks);
    assert!(
        work.has_block(BlockKind::HostUnreachable),
        "{:?}",
        work.blocks
    );

    sqlx::query("UPDATE work_blocks SET opened_at_ms = 0")
        .execute(&w.pool)
        .await
        .unwrap();
    // Past the limit it is given up once: no later sweep starts the wait again.
    for _ in 0..3 {
        w.dispatcher.sweep().await;
        let work = w.work().await;
        assert!(work.has_block(BlockKind::UnknownSend), "{:?}", work.blocks);
        assert!(
            !work.has_block(BlockKind::HostUnreachable),
            "{:?}",
            work.blocks
        );
    }
}

#[tokio::test]
async fn an_ended_row_settled_by_the_sweep_keeps_its_response() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    for sql in [
        "INSERT INTO hub_meta(key, value) SELECT 'run_response:' || goal_id, 'done it'
           FROM supervisor_goals",
        "UPDATE supervisor_goal_runs SET state = 'succeeded'",
    ] {
        sqlx::query(sql).execute(&w.pool).await.unwrap();
    }
    w.dispatcher.sweep().await;
    let kept: String =
        sqlx::query_scalar("SELECT value FROM hub_meta WHERE key LIKE 'run_response:%'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(w.work().await.phase, Phase::Checking);
    assert_eq!(kept, "done it");
}

#[tokio::test]
async fn an_idle_pane_after_a_pause_is_an_interrupted_run() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    let revocations = Revocations::default();
    let pause = Command::Pause {
        revision: w.work().await.revision,
    };
    store::apply(&w.pool, &context(&revocations), &w.goal, pause)
        .await
        .unwrap();
    w.dispatcher.sweep().await;
    let runtime = SupervisorRuntime::of_test_thread();
    record_pty_settle(&w.pool, &runtime, LOCAL_HOST_ID, PANE, "1", 2)
        .await
        .unwrap();
    let work = w.work().await;
    assert_eq!(work.phase, Phase::Queued);
    assert!(work.has_pause(), "{:?}", work.blocks);
}

#[tokio::test]
async fn a_pane_that_no_longer_exists_does_not_hold_the_goal_for_ever() {
    let w = World::new(&[Answer::Lost]).await;
    w.dispatcher.drain().await;
    resend(&w).await;
    w.control
        .gone
        .store(true, std::sync::atomic::Ordering::SeqCst);
    w.dispatcher.drain().await;
    let work = w.work().await;
    assert!(
        !work.has_block(BlockKind::HostUnreachable),
        "{:?}",
        work.blocks
    );
    assert_eq!(w.typed(), [PANE, PANE]);
}

async fn pause(w: &World) {
    let revocations = Revocations::default();
    let pause = Command::Pause {
        revision: w.work().await.revision,
    };
    store::apply(&w.pool, &context(&revocations), &w.goal, pause)
        .await
        .unwrap();
}

async fn pane_state(w: &World) -> String {
    sqlx::query_scalar("SELECT pane_state FROM supervisor_goal_runs")
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_interrupt_the_worker_ignores_is_not_a_stopped_worker() {
    use std::sync::atomic::Ordering::SeqCst;
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    pause(&w).await;
    w.control.deaf.store(true, SeqCst);
    w.dispatcher.sweep().await;
    w.dispatcher.sweep().await;
    assert_eq!(pane_state(&w).await, "open");
    let told = w.work().await.blocks.len();
    assert!(told > 1, "the owner sees why the goal waits");

    w.control.deaf.store(false, SeqCst);
    w.dispatcher.sweep().await;
    assert_eq!(pane_state(&w).await, "closed");
}

#[tokio::test]
async fn a_worker_that_finished_before_the_pause_is_checked() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    w.control
        .finished
        .store(true, std::sync::atomic::Ordering::SeqCst);
    pause(&w).await;
    w.dispatcher.sweep().await;
    let runtime = SupervisorRuntime::of_test_thread();
    record_pty_settle(&w.pool, &runtime, LOCAL_HOST_ID, PANE, "1", 2)
        .await
        .unwrap();
    assert_eq!(w.work().await.phase, Phase::Checking);
}

#[tokio::test]
async fn stopping_everything_asks_the_owners_own_pane_to_stop_and_never_closes_it() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    let stopped = ferryx_hub::supervisor::owner_commands::stop_all(&w.pool)
        .await
        .unwrap();
    // No queue closes it: it goes by agent control, which this test has none of.
    assert!(
        stopped.failed.iter().any(|why| why.contains(PANE)),
        "{:?}",
        stopped.failed
    );
    assert!(
        !stopped.failed.iter().any(|why| why.starts_with("run ")),
        "{:?}",
        stopped.failed
    );
}

#[tokio::test]
async fn stopping_everything_while_a_send_is_typed_never_counts_it_as_unsent() {
    let w = World::new(&[]).await;
    claimed_and_gone(&w, true).await;

    ferryx_hub::supervisor::owner_commands::stop_all(&w.pool)
        .await
        .unwrap();

    let state: String = sqlx::query_scalar(
        "SELECT state FROM supervisor_dispatches WHERE goal_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(&w.goal)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(state, "uncertain");
}

#[tokio::test]
async fn stopping_everything_asks_a_paired_pane_to_stop_on_its_own_host() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    sqlx::query("UPDATE supervisor_execution_bindings SET host_id = 'peer1' WHERE goal_id = ?")
        .bind(&w.goal)
        .execute(&w.pool)
        .await
        .unwrap();
    ferryx_hub::supervisor::owner_commands::install_agent_control(w.control.clone());

    let stopped = ferryx_hub::supervisor::owner_commands::stop_all(&w.pool)
        .await
        .unwrap();

    assert_eq!(
        *w.control.stops.lock().unwrap(),
        [(Some("peer1".to_owned()), PANE.to_owned())],
        "{:?}",
        stopped.failed
    );
}

/// The hub stopped after its instruction left: the next one asks the daemon.
async fn restarted_after_typing(receipt: serde_json::Value) -> World {
    let w = typed_and_gone(receipt).await;
    w.dispatcher.sweep().await;
    w
}

/// The same, before the next hub looked.
async fn typed_and_gone(receipt: serde_json::Value) -> World {
    let w = World::new(&[]).await;
    claimed_and_gone(&w, false).await;
    sqlx::query("UPDATE supervisor_goal_runs SET handed_at = ? WHERE run_id LIKE 'left%'")
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&w.pool)
        .await
        .unwrap();
    *w.control.receipt.lock().unwrap() = Some(receipt);
    w
}

#[tokio::test]
async fn a_send_the_daemon_closed_goes_out_again_by_itself() {
    let w = restarted_after_typing(serde_json::json!({"closed": true})).await;

    assert_eq!(w.work().await.phase, Phase::Queued);
    w.dispatcher.drain().await;

    assert_eq!(w.typed(), [PANE]);
    assert!(!w.work().await.has_block(BlockKind::UnknownSend));
}

#[tokio::test]
async fn a_send_the_daemon_saw_finish_is_checked_and_not_typed_again() {
    let w = restarted_after_typing(serde_json::json!({
        "closed": false, "result": {"status": "finished", "text": "done"}
    }))
    .await;
    w.dispatcher.drain().await;

    let work = w.work().await;
    assert_eq!(work.phase, Phase::Checking, "{:?}", work.blocks);
    assert!(w.typed().is_empty());
}

#[tokio::test]
async fn a_send_still_running_is_followed_by_the_sweep_until_it_ends() {
    let w = restarted_after_typing(serde_json::json!({"result": {"status": "running"}})).await;
    assert_eq!(w.work().await.phase, Phase::Running);

    *w.control.receipt.lock().unwrap() =
        Some(serde_json::json!({"result": {"status": "finished", "text": "done"}}));
    w.dispatcher.sweep().await;

    assert_eq!(w.work().await.phase, Phase::Checking);
    assert!(w.typed().is_empty());
}

#[tokio::test]
async fn a_daemon_that_cannot_tell_leaves_an_unknown_send_told_once() {
    // A new daemon whose record was dropped, and an older one's bare answer.
    for receipt in [
        serde_json::json!({"closed": false}),
        serde_json::json!({"result": {"status": "unknown"}}),
    ] {
        let w = restarted_after_typing(receipt).await;
        w.dispatcher.sweep().await;
        w.dispatcher.drain().await;

        let work = w.work().await;
        assert!(work.has_block(BlockKind::UnknownSend), "{:?}", work.blocks);
        assert_eq!(w.notices().await, 1);
        assert!(w.typed().is_empty());
    }
}

/// The send of the world's claim was typed ten minutes ago, and its daemon stops answering.
async fn silent_daemon(w: &World) {
    sqlx::query("UPDATE supervisor_goal_runs SET handed_at = ? WHERE run_id LIKE 'left%'")
        .bind((chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339())
        .execute(&w.pool)
        .await
        .unwrap();
    *w.control.receipt.lock().unwrap() = None;
    w.control
        .refusing
        .store(true, std::sync::atomic::Ordering::SeqCst);
}

#[tokio::test]
async fn one_failed_ask_about_a_run_the_daemon_holds_does_not_end_it() {
    let running = serde_json::json!({"result": {"status": "running"}});
    let w = restarted_after_typing(running.clone()).await;
    silent_daemon(&w).await;

    w.dispatcher.sweep().await;

    let work = w.work().await;
    assert_eq!(work.phase, Phase::Running, "{:?}", work.blocks);
    assert!(work.has_block(BlockKind::HostUnreachable));
    *w.control.receipt.lock().unwrap() = Some(running);
    w.dispatcher.sweep().await;
    let work = w.work().await;
    assert_eq!(work.phase, Phase::Running, "{:?}", work.blocks);
    assert!(!work.has_block(BlockKind::HostUnreachable));
}

#[tokio::test]
async fn the_limit_for_asking_starts_at_the_first_failure_not_at_the_send() {
    let w = typed_and_gone(serde_json::Value::Null).await;
    silent_daemon(&w).await;

    w.dispatcher.sweep().await;

    let work = w.work().await;
    assert_eq!(work.phase, Phase::Sending, "{:?}", work.blocks);
    assert!(
        work.has_block(BlockKind::HostUnreachable),
        "the owner sees why it waits"
    );
    sqlx::query("UPDATE supervisor_goal_runs SET ask_failed_at = ? WHERE run_id LIKE 'left%'")
        .bind((chrono::Utc::now() - chrono::Duration::minutes(3)).to_rfc3339())
        .execute(&w.pool)
        .await
        .unwrap();
    w.dispatcher.sweep().await;
    let work = w.work().await;
    assert!(work.has_block(BlockKind::UnknownSend), "{:?}", work.blocks);
    assert!(!work.has_block(BlockKind::HostUnreachable));
    assert!(w.typed().is_empty(), "never typed again");
}

/// A claim older than ten minutes by the time it would be typed is given back uncounted, so a
/// launch that is always that slow would repeat unseen.
#[tokio::test]
async fn claims_that_keep_expiring_end_in_a_question_to_the_owner() {
    let w = World::new(&[]).await;
    sqlx::raw_sql(
        "CREATE TRIGGER old_claim AFTER UPDATE OF claimed_at ON supervisor_dispatches
         WHEN NEW.claimed_at IS NOT NULL AND NEW.claimed_at NOT LIKE '2000-%'
         BEGIN
           UPDATE supervisor_dispatches SET claimed_at = '2000-01-01T00:00:00+00:00'
            WHERE id = NEW.id;
         END",
    )
    .execute(&w.pool)
    .await
    .unwrap();

    for _ in 0..2 {
        w.dispatcher.drain().await;
        assert!(w.work().await.blocks.is_empty());
    }
    w.dispatcher.drain().await;
    w.dispatcher.drain().await;

    let work = w.work().await;
    assert!(
        work.has_block(BlockKind::OwnerDecision),
        "{:?}",
        work.blocks
    );
    assert!(w.typed().is_empty());
    assert_eq!(w.notices().await, 1);
}

/// Waiting for something to run on is one visible block whose limit counts from the first wait,
/// not a text rewritten on every pass.
#[tokio::test]
async fn waiting_for_a_pane_opens_one_capacity_block() {
    let w = World::new(&[]).await;
    sqlx::query(
        "UPDATE supervisor_execution_bindings SET provider_session_id = NULL WHERE goal_id = ?",
    )
    .bind(&w.goal)
    .execute(&w.pool)
    .await
    .unwrap();

    w.dispatcher.drain().await;
    let first = w.work().await;
    w.dispatcher.drain().await;

    let work = w.work().await;
    assert_eq!(work.phase, Phase::Queued);
    let kinds: Vec<BlockKind> = work.blocks.iter().map(|block| block.kind).collect();
    assert_eq!(kinds, [BlockKind::Capacity]);
    assert_eq!(work.blocks, first.blocks, "the limit is not restarted");
    assert!(work.blocks[0].escalate_at_ms.is_some());
    let detail: String =
        sqlx::query_scalar("SELECT state_detail FROM supervisor_goals WHERE goal_id = ?")
            .bind(&w.goal)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(detail.starts_with("RUN_QUEUED"), "{detail}");
    assert!(w.typed().is_empty());
}

/// A correction claimed into a live run, and the hub gone before it recorded the outcome.
async fn steering_when_the_hub_stopped(receipt: serde_json::Value) -> World {
    let w = steer_claimed(receipt).await;
    w.dispatcher.sweep().await;
    w
}

/// The same, before the next hub looked.
async fn steer_claimed(receipt: serde_json::Value) -> World {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    let revision = w.work().await.revision;
    for command in [
        Command::Correct {
            revision,
            text: "the corrected part".to_owned(),
        },
        Command::Steer {
            harness_can_steer: true,
        },
    ] {
        store::apply(&w.pool, &context, &w.goal, command)
            .await
            .unwrap();
    }
    *w.control.receipt.lock().unwrap() = Some(receipt);
    w
}

#[tokio::test]
async fn a_correction_the_daemon_does_not_answer_about_is_waited_for_then_asked_of_the_owner() {
    let w = steer_claimed(serde_json::Value::Null).await;
    *w.control.receipt.lock().unwrap() = None;
    w.control
        .refusing
        .store(true, std::sync::atomic::Ordering::SeqCst);

    w.dispatcher.sweep().await;

    assert_eq!(open_claims(&w).await, 1);
    assert!(w.work().await.has_block(BlockKind::HostUnreachable));
    sqlx::query("UPDATE supervisor_goal_runs SET ask_failed_at = ? WHERE goal_id = ?")
        .bind((chrono::Utc::now() - chrono::Duration::minutes(3)).to_rfc3339())
        .bind(&w.goal)
        .execute(&w.pool)
        .await
        .unwrap();
    w.dispatcher.sweep().await;
    let work = w.work().await;
    assert!(work.has_block(BlockKind::UnknownSend), "{:?}", work.blocks);
    assert!(!work.has_block(BlockKind::HostUnreachable));
    assert_eq!(w.typed(), [PANE], "the correction is never typed again");
}

/// A hub that dies at any write while it records a daemon's "I hold it" records it the next time.
#[tokio::test]
async fn a_held_answer_cut_at_any_write_is_recorded_by_the_next_sweep() {
    let running = || serde_json::json!({"result": {"status": "running"}});
    for steer in [false, true] {
        for writes in 0.. {
            let w = if steer {
                steer_claimed(running()).await
            } else {
                typed_and_gone(running()).await
            };
            cut_after(&w.pool, writes).await;
            w.dispatcher.sweep().await;
            let reached = mend(&w.pool).await;

            w.dispatcher.sweep().await;
            w.dispatcher.drain().await;

            let work = w.work().await;
            let at = format!(
                "steer {steer}, cut after {writes} writes: {:?}",
                work.blocks
            );
            assert_eq!(work.phase, Phase::Running, "{at}");
            assert!(work.blocks.is_empty(), "{at}");
            assert_eq!(open_claims(&w).await, 0, "{at}");
            assert_eq!(w.typed().len(), usize::from(steer), "{at}");
            if !reached {
                break;
            }
        }
    }
}

async fn open_claims(w: &World) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM supervisor_dispatches WHERE goal_id = ? AND state = 'claimed'",
    )
    .bind(&w.goal)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_correction_the_daemon_holds_counts_as_steered() {
    let w =
        steering_when_the_hub_stopped(serde_json::json!({"result": {"status": "running"}})).await;

    assert_eq!(open_claims(&w).await, 0);
    assert!(!w.work().await.has_block(BlockKind::UnknownSend));
    assert_eq!(w.typed(), [PANE]);
}

#[tokio::test]
async fn a_correction_the_daemon_closed_stops_the_worker() {
    let w = steering_when_the_hub_stopped(serde_json::json!({"closed": true})).await;
    w.dispatcher.sweep().await;

    assert_eq!(open_claims(&w).await, 0);
    assert!(!w.control.stops.lock().unwrap().is_empty());
    assert!(!w.work().await.has_block(BlockKind::UnknownSend));
}

/// Every write of every table fails once `writes` more have gone through, like a hub that died.
async fn cut_after(pool: &SqlitePool, writes: u32) {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND sql NOT LIKE 'CREATE VIRTUAL%'
           AND name NOT LIKE 'sqlite%' AND name <> 'test_fault'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut script = format!(
        "CREATE TABLE test_fault(left_writes INTEGER NOT NULL); INSERT INTO test_fault VALUES({writes});"
    );
    for table in &tables {
        for operation in ["INSERT", "UPDATE", "DELETE"] {
            script.push_str(&format!(
                "CREATE TRIGGER fault_{table}_{operation} BEFORE {operation} ON \"{table}\" BEGIN
                   UPDATE test_fault SET left_writes = left_writes - 1;
                   SELECT RAISE(ABORT, 'INJECTED') FROM test_fault WHERE left_writes < 0;
                 END;"
            ));
        }
    }
    sqlx::raw_sql(&script).execute(pool).await.unwrap();
}

/// Removes the cut and says whether it was reached.
async fn mend(pool: &SqlitePool) -> bool {
    let triggers: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'fault_%'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT left_writes FROM test_fault")
        .fetch_one(pool)
        .await
        .unwrap();
    for trigger in &triggers {
        sqlx::raw_sql(&format!("DROP TRIGGER \"{trigger}\""))
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::raw_sql("DROP TABLE test_fault")
        .execute(pool)
        .await
        .unwrap();
    // A refused write rolls its own decrement back, so a reached cut leaves none.
    left == 0
}

#[tokio::test]
async fn asking_the_daemon_cut_at_any_write_ends_the_same_way() {
    let finished = serde_json::json!({"result": {"status": "finished", "text": "done"}});
    for (receipt, phase, typed) in [
        (serde_json::json!({"closed": true}), Phase::Running, 1),
        (finished, Phase::Checking, 0),
    ] {
        for cut in 0.. {
            let w = typed_and_gone(receipt.clone()).await;
            cut_after(&w.pool, cut).await;
            w.dispatcher.sweep().await;
            let reached = mend(&w.pool).await;
            w.dispatcher.sweep().await;
            w.dispatcher.drain().await;

            let work = w.work().await;
            assert_eq!(work.phase, phase, "cut {cut}: {:?}", work.blocks);
            assert_eq!(w.typed().len(), typed, "cut {cut}");
            assert!(!work.has_block(BlockKind::UnknownSend), "cut {cut}");
            if !reached {
                break;
            }
            assert!(cut < 100, "the sweep never gets through");
        }
    }
}

/// Holds the queued goal with `hold`, which moves its revision, lifts the hold with the command
/// `lift` builds for the new revision, and drains.
async fn sent_after_a_hold(hold: impl FnOnce(u64) -> Command, lift: impl FnOnce(u64) -> Command) {
    let w = World::new(&[]).await;
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: 2,
        delivery: None,
    };
    let hold = hold(w.work().await.revision);
    store::apply(&w.pool, &context, &w.goal, hold)
        .await
        .unwrap();
    let lift = lift(w.work().await.revision);
    store::apply(&w.pool, &context, &w.goal, lift)
        .await
        .unwrap();

    let sent = w.dispatcher.drain().await;
    assert!(
        matches!(sent[..], [DispatchResult::Transmitted { .. }]),
        "{sent:?}"
    );
    assert_eq!(w.typed(), [PANE]);
}

#[tokio::test]
async fn an_approved_goal_is_transmitted() {
    sent_after_a_hold(
        |_| Command::OpenBlock {
            kind: BlockKind::OwnerDecision,
            reference: None,
            detail: None,
        },
        |revision| Command::Approve {
            revision,
            grant_present: true,
        },
    )
    .await;
}

#[tokio::test]
async fn a_paused_and_resumed_goal_is_transmitted() {
    sent_after_a_hold(
        |revision| Command::Pause { revision },
        |revision| Command::Resume { revision },
    )
    .await;
}

#[tokio::test]
async fn a_run_whose_pane_closed_before_its_end_was_recorded_is_stopped() {
    let w = World::new(&[]).await;
    w.dispatcher.drain().await;
    sqlx::query(
        "UPDATE supervisor_goal_runs SET fap_thread = ?, pane_request = 'r', pane_state = 'closed'
          WHERE goal_id = ?",
    )
    .bind(PANE)
    .bind(&w.goal)
    .execute(&w.pool)
    .await
    .unwrap();
    w.dispatcher.sweep().await;
    assert_eq!(w.work().await.phase, Phase::Queued);
}

/// The old hub kept no record of typing: a send it had claimed or saw accepted is asked about
/// after the upgrade, never typed again, and goes to the owner when nothing proves it.
#[tokio::test]
async fn a_send_in_flight_at_the_upgrade_is_asked_about_and_not_typed_again() {
    let dir = std::env::temp_dir().join(format!("ferryx-hub-in-flight-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.sqlite");
    let claimed = old_states::named()
        .into_iter()
        .find(|case| case.name == "dispatching")
        .unwrap();
    let mut accepted = claimed.clone();
    accepted.dispatches = vec![("accepted", 3)];
    let old = old_states::old_database(&path).await;
    old_states::fill(&old, &[claimed, accepted]).await;
    sqlx::query(
        "UPDATE supervisor_dispatches SET claimed_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
    )
    .execute(&old)
    .await
    .unwrap();
    ferryx_hub::storage::close_fully(&old).await;
    let pool = ferryx_hub::storage::connect_for_hub(&path).await.unwrap();
    let pane = Arc::new(Pane::default());
    let control = Arc::new(Control::default());
    *control.receipt.lock().unwrap() = Some(serde_json::json!({"closed": false}));
    let runtime = SupervisorRuntime::of_test_thread();
    // The converted goals are bound to the machine `h`, which is this one.
    let dispatcher = Dispatcher::new(
        pool.clone(),
        Arc::clone(&runtime),
        Arc::clone(&control) as Arc<dyn AgentControl>,
        RunQueue::new(pool.clone(), runtime),
        "h",
    )
    .with_pty_worker(Arc::clone(&pane) as Arc<dyn WorkerTransport>);

    dispatcher.sweep().await;
    dispatcher.drain().await;

    assert_eq!(control.asked.lock().unwrap().len(), 2);
    assert!(pane.typed.lock().unwrap().is_empty());
    for index in 0..2 {
        let mut conn = pool.acquire().await.unwrap();
        let work = store::load(&mut conn, &old_states::goal_id(index))
            .await
            .unwrap();
        assert!(work.has_block(BlockKind::UnknownSend), "{:?}", work.blocks);
    }
}
