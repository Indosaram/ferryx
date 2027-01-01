//! Goal-aware wakes (migration 0021): dependency waits through the real store, the durable
//! state-event cursor, batching on an injected clock and the scheduler loop on exact signals.
//! No test sleeps: virtual time is passed to `tick`, and the loop test awaits its own probes
//! under a bounded deadline.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, Notify};
use tokio::time::timeout;

use crate::work;
use ferryx_hub::goals::contract::RequirementSpec;
use ferryx_hub::goals::types::GoalMode;
use ferryx_hub::supervisor::wakes::{
    add_dependency, report, schedule_deadline, Deferral, DependencyError, StateHandler, WakeAck,
    WakeClock, WakeHandler, WakeJudge, WakeScheduler, WakeTurn, DEADLINE_PASSED, WAKE_LIMIT,
};
use ferryx_hub::supervisor::{
    add_wait, admit_request, attach_session, bind_project_host, create_project, ensure_identity,
    goal_of, ready_dispatches, record_wait_event, waits_of, AdmitRequest, ExecutionKind,
    ExecutionTarget, RunState, WaitOutcome, WaitState, WaitTarget, WakeCause, DEFAULT_TURN_LIMIT,
};

const OWNER: &str = "slack:T1:U-owner";
const STRANGER: &str = "slack:T1:U-stranger";
const HOST: &str = "host-a";
/// Bound on every awaited signal. Reaching it fails the test; it never makes one pass.
const DEADLINE: Duration = Duration::from_secs(10);

struct Fixture {
    pool: SqlitePool,
    owner: String,
    supervisor_id: String,
    project_id: String,
}

async fn owner_on(pool: SqlitePool, owner: &str, repo: &str) -> Fixture {
    let identity = ensure_identity(&pool, owner).await.unwrap();
    let project = create_project(&pool, &identity.supervisor_id, "ferryx", repo)
        .await
        .unwrap();
    bind_project_host(
        &pool,
        &project.project_id,
        HOST,
        &format!("/home/{owner}/{repo}/.git"),
    )
    .await
    .unwrap();
    Fixture {
        pool,
        owner: owner.to_owned(),
        supervisor_id: identity.supervisor_id,
        project_id: project.project_id,
    }
}

async fn fixture_on(pool: SqlitePool) -> Fixture {
    owner_on(pool, OWNER, "github.com/example/ferryx").await
}

async fn fixture() -> Fixture {
    fixture_on(ferryx_hub::storage::memory().await.unwrap()).await
}

async fn file_pool(path: &std::path::Path) -> SqlitePool {
    ferryx_hub::storage::connect(path).await.unwrap()
}

fn temp_dir() -> PathBuf {
    std::env::temp_dir().join(format!("ferryx-hub-wakes-{}", uuid::Uuid::new_v4()))
}

/// Admits one goal for the fixture's owner; returns its goal id.
async fn admit(fixture: &Fixture, message_id: &str) -> String {
    let request = AdmitRequest {
        supervisor_id: fixture.supervisor_id.clone(),
        owner_principal: fixture.owner.clone(),
        source_adapter: ferryx_hub::chat::slack::PROVIDER,
        source_message_id: message_id.into(),
        body: format!("Do part {message_id}."),
        project_id: fixture.project_id.clone(),
        channel_binding_id: None,
        target: ExecutionTarget {
            kind: ExecutionKind::Pty,
            host_id: HOST.into(),
        },
        title: format!("Part {message_id}"),
        cwd: "/home/owner/code/ferryx".into(),
        instruction: format!("Do part {message_id}."),
        requirements: vec![RequirementSpec {
            id: "r1".into(),
            text: "the part is done".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        mode: GoalMode::Full,
        turn_limit: DEFAULT_TURN_LIMIT,
        operation_grant: Vec::new(),
    };
    admit_request(
        &fixture.pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &request,
    )
    .await
    .unwrap()
    .receipt
    .goal_id
}

fn session_of(run_id: &str) -> String {
    format!("pane-{run_id}")
}

/// Claims the goal's ready intent, transmits it and records a started run: the goal is
/// `running` with a live run. Returns the dispatch's request id.
async fn start_run(pool: &SqlitePool, goal_id: &str, run_id: &str) -> String {
    attach_session(pool, goal_id, 1, &session_of(run_id))
        .await
        .unwrap();
    work::start(pool, goal_id, run_id, &session_of(run_id)).await;
    sqlx::query_scalar("SELECT request_id FROM supervisor_dispatches WHERE run_id = ?")
        .bind(run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn settle_run(pool: &SqlitePool, request_id: &str, _run_id: &str) {
    let goal: String =
        sqlx::query_scalar("SELECT goal_id FROM supervisor_dispatches WHERE request_id = ?")
            .bind(request_id)
            .fetch_one(pool)
            .await
            .unwrap();
    work::succeed(pool, &goal).await;
}

async fn complete(pool: &SqlitePool, goal_id: &str) {
    work::complete(pool, goal_id).await;
}

async fn cancel(pool: &SqlitePool, goal_id: &str) {
    work::cancel(pool, goal_id).await;
}

async fn pause(pool: &SqlitePool, goal_id: &str) {
    work::pause(pool, goal_id).await;
}

async fn run_state(pool: &SqlitePool, goal_id: &str) -> RunState {
    goal_of(pool, goal_id).await.unwrap().unwrap().run_state
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn wait_on(pool: &SqlitePool, goal_id: &str, child_id: &str) -> String {
    waits_of(pool, goal_id)
        .await
        .unwrap()
        .into_iter()
        .find(|wait| wait.child_goal_id.as_deref() == Some(child_id))
        .unwrap()
        .wait_id
}

fn epoch() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-27T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn secs(seconds: i64) -> chrono::Duration {
    chrono::Duration::seconds(seconds)
}

/// Records every turn; optionally answers `Busy` first, applies [`StateHandler`] and signals.
struct Recorder {
    turns: Mutex<Vec<WakeTurn>>,
    busy_left: AtomicUsize,
    inner: Option<StateHandler>,
    signal: Option<mpsc::UnboundedSender<WakeTurn>>,
    /// Goals the scheduler handed to the checker.
    checked: Mutex<Vec<String>>,
}

impl Recorder {
    fn new(inner: Option<StateHandler>, busy: usize) -> Self {
        Self {
            turns: Mutex::new(Vec::new()),
            busy_left: AtomicUsize::new(busy),
            inner,
            signal: None,
            checked: Mutex::new(Vec::new()),
        }
    }

    fn checked(&self) -> Vec<String> {
        self.checked.lock().unwrap().clone()
    }

    fn plain() -> Arc<Self> {
        Arc::new(Self::new(None, 0))
    }

    fn applying(pool: &SqlitePool) -> Arc<Self> {
        Arc::new(Self::new(
            Some(StateHandler::new(
                pool.clone(),
                ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            )),
            0,
        ))
    }

    fn turns(&self) -> Vec<WakeTurn> {
        self.turns.lock().unwrap().clone()
    }

    fn turns_for(&self, goal_id: &str) -> Vec<WakeTurn> {
        self.turns()
            .into_iter()
            .filter(|turn| turn.goal_id == goal_id)
            .collect()
    }

    fn last(&self) -> WakeTurn {
        self.turns().last().cloned().unwrap()
    }

    /// Consume one pending `Busy` answer, if any are left.
    ///
    /// `AtomicUsize::fetch_update` did this in one call, but it was renamed to
    /// `try_update` in Rust 1.95 and deprecated there; this crate still builds on
    /// 1.89, so keep an equivalent compare-exchange loop.
    fn take_busy(&self) -> bool {
        let mut left = self.busy_left.load(Ordering::SeqCst);
        while let Some(next) = left.checked_sub(1) {
            match self
                .busy_left
                .compare_exchange(left, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(actual) => left = actual,
            }
        }
        false
    }
}

#[async_trait]
impl WakeHandler for Recorder {
    async fn handle(&self, turn: &WakeTurn) -> WakeAck {
        self.turns.lock().unwrap().push(turn.clone());
        if let Some(signal) = &self.signal {
            let _ = signal.send(turn.clone());
        }
        if self.take_busy() {
            return WakeAck::Busy;
        }
        match &self.inner {
            Some(inner) => inner.handle(turn).await,
            None => WakeAck::Done,
        }
    }

    async fn check(&self, goal_id: &str) {
        self.checked.lock().unwrap().push(goal_id.to_owned());
    }
}

struct CountingJudge {
    score: f64,
    calls: AtomicUsize,
}

impl CountingJudge {
    fn new(score: f64) -> Arc<Self> {
        Arc::new(Self {
            score,
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl WakeJudge for CountingJudge {
    async fn score(&self, _state: &str) -> Result<f64, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.score)
    }
}

struct ManualClock(Mutex<DateTime<Utc>>);

impl ManualClock {
    fn set(&self, at: DateTime<Utc>) {
        *self.0.lock().unwrap() = at;
    }
}

impl WakeClock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
}

fn event_ids(turn: &WakeTurn) -> Vec<String> {
    turn.wakes
        .iter()
        .map(|wake| wake.event_id.clone())
        .collect()
}

/// The `burst` schedule on a virtual clock: reports at 0, 1, 2 and 3s wait for the window
/// of the oldest, then make one judged turn with four receipts at 30s; an owner pause skips
/// the window and the judge, and reports to a paused goal only wait.
#[tokio::test]
async fn reports_batch_on_the_oldest_and_an_owner_pause_skips_the_window() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal = admit(&fixture, "burst").await;
    let request = start_run(pool, &goal, "run-1").await;
    settle_run(pool, &request, "run-1").await;
    let handler = Recorder::plain();
    let judge = CountingJudge::new(0.9);
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    )
    .with_judge(judge.clone());
    let setup = scheduler.tick(epoch()).await.unwrap();
    assert!(setup.delivered.is_empty(), "a settle writes no wake");
    assert_eq!(
        handler.checked(),
        vec![goal.clone()],
        "the checker takes it up"
    );

    let t0 = epoch() + secs(100);
    for (offset, event_id) in [(0, "rep-0"), (1, "rep-1"), (2, "rep-2"), (3, "rep-3")] {
        let at = t0 + secs(offset);
        report(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &goal,
            event_id,
            at,
        )
        .await
        .unwrap();
        let tick = scheduler.tick(at).await.unwrap();
        assert!(tick.delivered.is_empty(), "{event_id}: inside the window");
        assert_eq!(tick.deferred, vec![(goal.clone(), Deferral::Batching)]);
        assert_eq!(
            tick.next_due,
            Some(t0 + secs(30)),
            "{event_id}: the window stays anchored on the oldest report"
        );
    }
    let early = scheduler.tick(t0 + secs(29)).await.unwrap();
    assert!(early.delivered.is_empty());
    assert!(handler.turns().is_empty());
    assert_eq!(judge.calls(), 0, "nothing is judged inside the window");

    let due = scheduler.tick(t0 + secs(30)).await.unwrap();
    assert_eq!(due.delivered.len(), 1);
    let turn = handler.last();
    assert!(!turn.urgent);
    assert_eq!(event_ids(&turn), ["rep-0", "rep-1", "rep-2", "rep-3"]);
    assert_eq!(judge.calls(), 1);
    let receipts = count(
        pool,
        &format!(
            "SELECT COUNT(*) FROM supervisor_wake_receipts
             WHERE turn_id = {} AND disposition = 'delivered'",
            turn.turn_id
        ),
    )
    .await;
    assert_eq!(receipts, 4, "one admitted turn with four event receipts");
    assert_eq!(
        count(
            pool,
            "SELECT COUNT(*) FROM supervisor_pending_wakes WHERE consumed_at IS NULL"
        )
        .await,
        0
    );
    // T7: the report batch had due_at = t0 + 30 s and delivered right on time (0 ms past due).
    let samples: Vec<(String, i64)> =
        sqlx::query_as("SELECT day, latency_ms FROM supervisor_wake_latencies ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(samples, vec![("2026-10-27".to_owned(), 0)], "{samples:?}");

    let t1 = t0 + secs(60);
    report(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        "rep-4",
        t1,
    )
    .await
    .unwrap();
    pause(pool, &goal).await;
    let paused = scheduler.tick(t1).await.unwrap();
    assert!(
        paused.delivered.is_empty(),
        "a pause is a block, not a wake"
    );
    assert_eq!(judge.calls(), 1);

    let held = scheduler.tick(t1 + secs(45)).await.unwrap();
    assert!(held.delivered.is_empty());
    assert_eq!(
        held.deferred,
        vec![(goal.clone(), Deferral::Held(RunState::Paused))]
    );
    assert_eq!(handler.turns().len(), 1);
}

/// A busy handler keeps the turn; the retry reuses the turn id and the cached judgment, and a
/// low score receipts a report batch as skipped without reaching the handler.
#[tokio::test]
async fn a_report_batch_is_judged_once_per_event_set_revision_and_generation() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal = admit(&fixture, "judged").await;
    let request = start_run(pool, &goal, "run-1").await;
    settle_run(pool, &request, "run-1").await;
    let handler = Arc::new(Recorder::new(None, 0));
    let judge = CountingJudge::new(0.8);
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    )
    .with_judge(judge.clone());
    scheduler.tick(epoch()).await.unwrap();

    let t0 = epoch() + secs(100);
    report(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        "rep-a",
        t0,
    )
    .await
    .unwrap();
    handler.busy_left.store(1, Ordering::SeqCst);
    let busy = scheduler.tick(t0 + secs(30)).await.unwrap();
    assert!(busy.delivered.is_empty());
    assert_eq!(busy.deferred, vec![(goal.clone(), Deferral::HandlerBusy)]);
    let again = scheduler.tick(t0 + secs(31)).await.unwrap();
    assert_eq!(again.delivered.len(), 1);
    assert_eq!(
        judge.calls(),
        1,
        "the same set at the same revision is judged once"
    );
    let turns = handler.turns_for(&goal);
    assert_eq!(turns.len(), 2);
    assert_eq!(
        turns[0].turn_id, turns[1].turn_id,
        "a retry is the same turn"
    );

    let low = CountingJudge::new(0.1);
    let quiet = Recorder::plain();
    let skipping = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        quiet.clone(),
    )
    .with_judge(low.clone());
    let t1 = t0 + secs(200);
    report(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        "rep-b",
        t1,
    )
    .await
    .unwrap();
    let skipped = skipping.tick(t1 + secs(30)).await.unwrap();
    assert_eq!(skipped.skipped.len(), 1);
    assert!(
        quiet.turns().is_empty(),
        "a skipped batch never reaches the handler"
    );
    assert_eq!(
        count(
            pool,
            "SELECT COUNT(*) FROM supervisor_wake_receipts WHERE disposition = 'skipped'"
        )
        .await,
        1
    );
}

/// The `waiting` scenario through the store: the parent's run settles while two children
/// work, so it waits without any decision; one child completing changes status only; the
/// second completing resumes the parent once, with its settle and queued report, and no
/// judgment.
#[tokio::test]
async fn a_parent_waits_without_decisions_and_resumes_once_when_its_children_finish() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let parent = admit(&fixture, "parent").await;
    let a = admit(&fixture, "child-a").await;
    let b = admit(&fixture, "child-b").await;
    let parent_run = start_run(pool, &parent, "run-p").await;
    add_dependency(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &parent,
        &WaitTarget::ChildGoal(a.clone()),
    )
    .await
    .unwrap();
    add_dependency(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &parent,
        &WaitTarget::ChildGoal(b.clone()),
    )
    .await
    .unwrap();
    let handler = Recorder::applying(pool);
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    );

    let a_run = start_run(pool, &a, "run-a").await;
    let b_run = start_run(pool, &b, "run-b").await;
    settle_run(pool, &parent_run, "run-p").await;
    let now = epoch();
    let first = scheduler.tick(now).await.unwrap();
    assert_eq!(run_state(pool, &parent).await, RunState::WaitingChildren);
    assert!(handler.turns_for(&parent).is_empty());

    report(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &parent,
        "progress-1",
        now,
    )
    .await
    .unwrap();
    for minute in 1..=3 {
        let tick = scheduler.tick(now + secs(60 * minute)).await.unwrap();
        assert!(tick.delivered.is_empty());
    }
    assert!(
        handler.turns_for(&parent).is_empty(),
        "no decision while a dependency is incomplete"
    );

    settle_run(pool, &a_run, "run-a").await;
    complete(pool, &a).await;
    scheduler.tick(now + secs(300)).await.unwrap();
    let states: Vec<WaitState> = waits_of(pool, &parent)
        .await
        .unwrap()
        .into_iter()
        .map(|wait| wait.state)
        .collect();
    assert_eq!(states, [WaitState::Satisfied, WaitState::Pending]);
    assert!(
        handler.turns_for(&parent).is_empty(),
        "one child is not enough"
    );
    assert_eq!(run_state(pool, &parent).await, RunState::WaitingChildren);

    settle_run(pool, &b_run, "run-b").await;
    complete(pool, &b).await;
    // The last child's end resumes the parent in the same commit: nothing is judged.
    assert_eq!(run_state(pool, &parent).await, RunState::Verifying);
    let states: Vec<WaitState> = waits_of(pool, &parent)
        .await
        .unwrap()
        .into_iter()
        .map(|wait| wait.state)
        .collect();
    assert_eq!(states, [WaitState::Satisfied, WaitState::Satisfied]);
    scheduler.tick(now + secs(301)).await.unwrap();
    assert!(
        !handler
            .turns_for(&parent)
            .iter()
            .any(|turn| turn.has(WakeCause::DependencyReady)),
        "the resume needs no wake"
    );
}

/// The failure half of `waiting`: a cancelled child releases the parent once with failure
/// evidence; the parent is held for the owner and never completes from it.
#[tokio::test]
async fn a_failed_child_releases_its_parent_once_and_is_not_success() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let parent = admit(&fixture, "parent").await;
    let a = admit(&fixture, "child-a").await;
    let b = admit(&fixture, "child-b").await;
    let parent_run = start_run(pool, &parent, "run-p").await;
    for child in [&a, &b] {
        add_dependency(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &parent,
            &WaitTarget::ChildGoal(child.clone()),
        )
        .await
        .unwrap();
    }
    let handler = Recorder::applying(pool);
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    );
    let a_run = start_run(pool, &a, "run-a").await;
    start_run(pool, &b, "run-b").await;
    settle_run(pool, &parent_run, "run-p").await;
    scheduler.tick(epoch()).await.unwrap();
    settle_run(pool, &a_run, "run-a").await;
    complete(pool, &a).await;
    scheduler.tick(epoch() + secs(1)).await.unwrap();
    assert!(handler.turns_for(&parent).is_empty());

    cancel(pool, &b).await;
    let held = goal_of(pool, &parent).await.unwrap().unwrap();
    assert_eq!(held.run_state, RunState::AwaitingOwner);
    let detail = held.state_detail.clone().unwrap();
    assert!(detail.contains(&b), "the failure names the child: {detail}");

    scheduler.tick(epoch() + secs(60)).await.unwrap();
    let after = goal_of(pool, &parent).await.unwrap().unwrap();
    assert_eq!(
        (after.run_state, after.revision),
        (held.run_state, held.revision),
        "released once"
    );
}

/// Duplicate, replayed and late child reports never unblock the parent a second time, and a
/// child that ended before the wait existed releases it at once.
#[tokio::test]
async fn duplicate_and_out_of_order_child_reports_do_not_unblock_twice() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let parent = admit(&fixture, "parent").await;
    let a = admit(&fixture, "child-a").await;
    let b = admit(&fixture, "child-b").await;
    let parent_run = start_run(pool, &parent, "run-p").await;
    for child in [&a, &b] {
        add_dependency(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &parent,
            &WaitTarget::ChildGoal(child.clone()),
        )
        .await
        .unwrap();
    }
    let handler = Recorder::plain();
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    );
    let a_run = start_run(pool, &a, "run-a").await;
    let b_run = start_run(pool, &b, "run-b").await;
    settle_run(pool, &parent_run, "run-p").await;
    settle_run(pool, &a_run, "run-a").await;
    complete(pool, &a).await;
    scheduler.tick(epoch()).await.unwrap();
    let a_wait = wait_on(pool, &parent, &a).await;
    let wait_events = "SELECT COUNT(*) FROM supervisor_wait_events";
    let recorded = count(pool, wait_events).await;

    // A crash before the cursor moved: the whole log is applied again.
    sqlx::query("UPDATE supervisor_event_cursors SET last_seq = 0")
        .execute(pool)
        .await
        .unwrap();
    let replay = scheduler.tick(epoch() + secs(1)).await.unwrap();
    assert!(replay.events > 0);
    assert_eq!(count(pool, wait_events).await, recorded);

    for (event_id, outcome) in [
        ("late-progress", WaitOutcome::Progress),
        ("late-failure", WaitOutcome::Failed),
    ] {
        let late = record_wait_event(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &a_wait,
            event_id,
            outcome,
            &[],
        )
        .await
        .unwrap();
        assert!(late.inserted);
        assert_eq!(late.wait.state, WaitState::Satisfied, "{event_id}");
    }
    assert_eq!(run_state(pool, &parent).await, RunState::WaitingChildren);

    settle_run(pool, &b_run, "run-b").await;
    complete(pool, &b).await;
    let resumed = goal_of(pool, &parent).await.unwrap().unwrap();
    assert_eq!(resumed.run_state, RunState::Verifying);
    sqlx::query("UPDATE supervisor_event_cursors SET last_seq = 0")
        .execute(pool)
        .await
        .unwrap();
    scheduler.tick(epoch() + secs(3)).await.unwrap();
    scheduler.tick(epoch() + secs(90)).await.unwrap();
    let after = goal_of(pool, &parent).await.unwrap().unwrap();
    assert_eq!(
        (after.run_state, after.revision),
        (resumed.run_state, resumed.revision),
        "unblocked exactly once"
    );
    assert!(handler.turns_for(&parent).is_empty());

    // An end that arrived before the wait existed.
    let late_parent = admit(&fixture, "late-parent").await;
    let done = admit(&fixture, "already-done").await;
    let done_run = start_run(pool, &done, "run-d").await;
    settle_run(pool, &done_run, "run-d").await;
    complete(pool, &done).await;
    add_dependency(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &late_parent,
        &WaitTarget::ChildGoal(done.clone()),
    )
    .await
    .unwrap();
    let waits = waits_of(pool, &late_parent).await.unwrap();
    assert_eq!(waits[0].state, WaitState::Satisfied);
}

/// Cycles, self-dependencies and links to another owner's goal are refused before commit
/// with a typed error that is HTTP 400.
#[tokio::test]
async fn a_cycle_a_self_dependency_and_a_cross_owner_link_are_refused_as_400() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let a = admit(&fixture, "a").await;
    let b = admit(&fixture, "b").await;
    let c = admit(&fixture, "c").await;
    let waits = "SELECT COUNT(*) FROM supervisor_waits";

    let own = add_dependency(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &a,
        &WaitTarget::ChildGoal(a.clone()),
    )
    .await
    .unwrap_err();
    assert!(matches!(own, DependencyError::SelfDependency(_)), "{own}");
    assert_eq!((own.code(), own.http_status()), ("WAIT_CYCLE", 400));

    add_dependency(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &a,
        &WaitTarget::ChildGoal(b.clone()),
    )
    .await
    .unwrap();
    add_dependency(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &b,
        &WaitTarget::ChildGoal(c.clone()),
    )
    .await
    .unwrap();
    let before = count(pool, waits).await;
    let cycle = add_dependency(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &c,
        &WaitTarget::ChildGoal(a.clone()),
    )
    .await
    .unwrap_err();
    assert!(matches!(cycle, DependencyError::Cycle { .. }), "{cycle}");
    assert_eq!((cycle.code(), cycle.http_status()), ("WAIT_CYCLE", 400));
    assert_eq!(count(pool, waits).await, before, "nothing was written");

    let stranger = owner_on(pool.clone(), STRANGER, "github.com/example/theirs").await;
    let theirs = admit(&stranger, "theirs").await;
    let cross = add_dependency(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &a,
        &WaitTarget::ChildGoal(theirs.clone()),
    )
    .await
    .unwrap_err();
    assert!(matches!(cross, DependencyError::CrossOwner(_)), "{cross}");
    assert_eq!((cross.code(), cross.http_status()), ("CROSS_OWNER", 400));
    let reverse = add_dependency(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &theirs,
        &WaitTarget::ChildGoal(a.clone()),
    )
    .await
    .unwrap_err();
    assert_eq!(reverse.http_status(), 400);
    assert_eq!(count(pool, waits).await, before);
}

/// Restart: every change the scheduler never saw is in the durable log and is applied from
/// the persisted cursor; a turn the handler never acknowledged is delivered again under the
/// same id, once.
#[tokio::test]
async fn a_restart_recovers_pending_ready_events_from_the_durable_cursor() {
    let dir = temp_dir();
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let path = dir.join("hub.sqlite");
    let fixture = fixture_on(file_pool(&path).await).await;
    let pool = &fixture.pool;
    let parent = admit(&fixture, "parent").await;
    let child = admit(&fixture, "child").await;
    let parent_run = start_run(pool, &parent, "run-p").await;
    add_dependency(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &parent,
        &WaitTarget::ChildGoal(child.clone()),
    )
    .await
    .unwrap();
    let child_run = start_run(pool, &child, "run-c").await;
    settle_run(pool, &parent_run, "run-p").await;
    settle_run(pool, &child_run, "run-c").await;
    complete(pool, &child).await;
    let logged_max = count(pool, "SELECT MAX(seq) FROM supervisor_state_events").await;
    assert!(logged_max > 0, "the changes were logged with their commits");
    fixture.pool.close().await;

    // The child's end resumed the parent in its own commit, so a restart has nothing to lose.
    let pool = file_pool(&path).await;
    assert_eq!(run_state(&pool, &parent).await, RunState::Verifying);
    let handler = Recorder::applying(&pool);
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    );
    scheduler.tick(epoch()).await.unwrap();
    let cursor: i64 = sqlx::query_scalar(
        "SELECT last_seq FROM supervisor_event_cursors WHERE consumer = 'wakes'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        cursor >= logged_max,
        "the cursor persisted past every logged change"
    );
    assert_eq!(run_state(&pool, &parent).await, RunState::Verifying);
    assert!(handler.turns().is_empty());
    pool.close().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

/// Busy-to-idle and deadlines: a due deadline waits while the worker is busy and is delivered
/// with the settle once it is idle; a deadline not yet due is only a timer.
#[tokio::test]
async fn a_deadline_waits_for_a_busy_worker_and_is_delivered_when_it_goes_idle() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal = admit(&fixture, "deadline").await;
    let request = start_run(pool, &goal, "run-1").await;
    let handler = Recorder::applying(pool);
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    );
    let t0 = epoch();
    schedule_deadline(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        "deadline-1",
        t0 + secs(10),
    )
    .await
    .unwrap();

    let early = scheduler.tick(t0).await.unwrap();
    assert!(early.delivered.is_empty());
    assert_eq!(early.next_due, Some(t0 + secs(10)));
    let busy = scheduler.tick(t0 + secs(10)).await.unwrap();
    assert_eq!(busy.deferred, vec![(goal.clone(), Deferral::Busy)]);
    assert!(handler.turns().is_empty(), "a busy goal gets no decision");

    settle_run(pool, &request, "run-1").await;
    let idle = scheduler.tick(t0 + secs(11)).await.unwrap();
    assert_eq!(idle.delivered.len(), 1);
    let turn = handler.last();
    assert!(turn.has(WakeCause::Deadline));
    let held = goal_of(pool, &goal).await.unwrap().unwrap();
    assert_eq!(held.run_state, RunState::AwaitingOwner);
    assert!(held
        .state_detail
        .as_deref()
        .is_some_and(|detail| detail.starts_with(DEADLINE_PASSED)));
}

/// The loop: its start tick recovers a due deadline and a settled run, a report inside the
/// window only sets the next timer, and an owner pause holds it with the clock unmoved.
#[tokio::test]
async fn the_loop_recovers_at_start_and_holds_a_report_behind_an_owner_pause() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal = admit(&fixture, "loop").await;
    let request = start_run(pool, &goal, "run-1").await;
    settle_run(pool, &request, "run-1").await;
    schedule_deadline(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        "deadline-1",
        epoch(),
    )
    .await
    .unwrap();

    let (signal, mut turns) = mpsc::unbounded_channel();
    let handler = Arc::new(Recorder {
        signal: Some(signal),
        ..Recorder::new(None, 0)
    });
    let (probe, mut ticks) = mpsc::unbounded_channel();
    let clock = Arc::new(ManualClock(Mutex::new(epoch())));
    let wake = Arc::new(Notify::new());
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    )
    .with_clock(clock.clone())
    .with_rescan(Duration::from_secs(3600))
    .with_tick_probe(probe);
    let task = tokio::spawn(scheduler.run(Arc::clone(&wake)));

    let first = timeout(DEADLINE, turns.recv()).await.unwrap().unwrap();
    assert!(first.has(WakeCause::Deadline));
    let start = timeout(DEADLINE, ticks.recv()).await.unwrap().unwrap();
    assert_eq!(start.delivered, vec![first.turn_id]);
    assert_eq!(handler.checked(), vec![goal.clone()]);

    report(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        "rep-0",
        epoch(),
    )
    .await
    .unwrap();
    wake.notify_one();
    let batching = timeout(DEADLINE, ticks.recv()).await.unwrap().unwrap();
    assert!(batching.delivered.is_empty());
    assert_eq!(batching.next_due, Some(epoch() + secs(30)));

    pause(pool, &goal).await;
    clock.set(epoch() + secs(30));
    wake.notify_one();
    let held = timeout(DEADLINE, ticks.recv()).await.unwrap().unwrap();
    assert!(held.delivered.is_empty());
    assert_eq!(
        held.deferred,
        vec![(goal.clone(), Deferral::Held(RunState::Paused))]
    );
    assert_eq!(handler.turns().len(), 1);
    task.abort();
}

/// Unconsumed wakes of `goal_id` with `cause`.
async fn unconsumed(pool: &SqlitePool, goal_id: &str, cause: &str) -> i64 {
    count(
        pool,
        &format!(
            "SELECT COUNT(*) FROM supervisor_pending_wakes
             WHERE goal_id = '{goal_id}' AND cause = '{cause}' AND consumed_at IS NULL"
        ),
    )
    .await
}

/// R1: a run that settles while its goal is paused is not lost: nothing checks it while the
/// pause holds, and the checker takes it up after the resume.
#[tokio::test]
async fn a_settle_held_by_a_pause_is_checked_after_the_resume() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal = admit(&fixture, "paused-settle").await;
    let request = start_run(pool, &goal, "run-1").await;
    let handler = Recorder::applying(pool);
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    );
    pause(pool, &goal).await;
    settle_run(pool, &request, "run-1").await;
    scheduler.tick(epoch()).await.unwrap();
    assert!(handler.checked().is_empty(), "a paused goal is not checked");
    assert_eq!(run_state(pool, &goal).await, RunState::Paused);

    let revision = work::load(pool, &goal).await.revision;
    work::command(pool, &goal, ferryx_hub_work::Command::Resume { revision }).await;
    scheduler.tick(epoch() + secs(1)).await.unwrap();
    let after = work::load(pool, &goal).await;
    assert_eq!(
        handler.checked(),
        vec![goal.clone()],
        "{:?} {:?}",
        after.phase,
        after.blocks
    );
    assert_eq!(run_state(pool, &goal).await, RunState::Verifying);
}

/// A run a pause interrupted is no finished work: after the resume it runs again, ungraded.
#[tokio::test]
async fn a_run_a_pause_interrupted_is_run_again_after_the_resume_not_checked() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal = admit(&fixture, "paused-interrupted").await;
    start_run(pool, &goal, "run-1").await;
    let handler = Recorder::applying(pool);
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    );
    pause(pool, &goal).await;
    let ended = ferryx_hub_work::Command::RunEnded {
        attempt: work::attempt(pool, &goal).await,
        outcome: ferryx_hub_work::RunOutcome::Interrupted {
            failure: ferryx_hub_work::RunFailure {
                code: "STOPPED".to_owned(),
                text: "the pause stopped the worker".to_owned(),
            },
        },
        usage: None,
    };
    work::command(pool, &goal, ended).await;
    let revision = work::load(pool, &goal).await.revision;
    work::command(pool, &goal, ferryx_hub_work::Command::Resume { revision }).await;

    scheduler.tick(epoch()).await.unwrap();

    assert!(handler.checked().is_empty(), "nothing finished to grade");
    assert_eq!(run_state(pool, &goal).await, RunState::Ready);
}

/// R2: an owner correction enqueued while the run still goes must not be lost or held busy:
/// the run answered the old request, so its end queues the corrected intent.
#[tokio::test]
async fn a_correction_queued_while_running_is_claimable_when_the_run_settles() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal = admit(&fixture, "corrected").await;
    let request = start_run(pool, &goal, "run-1").await;
    let handler = Recorder::applying(pool);
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    );
    let revision = work::load(pool, &goal).await.revision;
    let correction = ferryx_hub_work::Command::Correct {
        revision,
        text: "Do the corrected part.".to_owned(),
    };
    work::command(pool, &goal, correction).await;
    settle_run(pool, &request, "run-1").await;

    scheduler.tick(epoch()).await.unwrap();
    assert_eq!(run_state(pool, &goal).await, RunState::Ready);
    assert!(
        handler.checked().is_empty(),
        "the old answer is not checked"
    );
    let claimable = ready_dispatches(pool, 10).await.unwrap();
    assert_eq!(claimable.len(), 1);
    assert_eq!(
        claimable[0].goal_revision,
        i64::try_from(revision + 1).unwrap()
    );
    assert_eq!(claimable[0].instruction, "Do the corrected part.");
}

/// R3: one goal's backlog never hides another goal. More than `WAKE_LIMIT` held reports on a
/// busy goal that sorts first, and a due deadline on a later goal: the deadline goes out in
/// the same tick. When the busy goal's run settles, one page of reports goes out and the
/// rest stays queued.
#[tokio::test]
async fn a_report_backlog_on_one_goal_never_starves_a_deadline_on_another() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let x = admit(&fixture, "x").await;
    let y = admit(&fixture, "y").await;
    let (flooded, due) = if x < y { (x, y) } else { (y, x) };
    let request = start_run(pool, &flooded, "run-f").await;
    // A goal with nothing queued or running is free to take its deadline.
    let ended = start_run(pool, &due, "run-d").await;
    settle_run(pool, &ended, "run-d").await;
    let extra = 5;
    let revision = goal_of(pool, &flooded).await.unwrap().unwrap().revision;
    let stamp = epoch().to_rfc3339();
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)
         INSERT INTO supervisor_pending_wakes(goal_id, cause, event_id, goal_revision,
                generation, due_at, created_at)
         SELECT ?, 'report', 'flood-' || i, ?, 1, ?, ? FROM n",
    )
    .bind(WAKE_LIMIT + extra)
    .bind(&flooded)
    .bind(revision)
    .bind(&stamp)
    .bind(&stamp)
    .execute(pool)
    .await
    .unwrap();
    schedule_deadline(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &due,
        "deadline-p",
        epoch(),
    )
    .await
    .unwrap();
    let handler = Recorder::plain();
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    );

    let tick = scheduler.tick(epoch() + secs(60)).await.unwrap();
    let turns = handler.turns_for(&due);
    assert_eq!(
        turns.len(),
        1,
        "the deadline behind the backlog is delivered"
    );
    assert!(turns[0].has(WakeCause::Deadline));
    assert!(tick.delivered.contains(&turns[0].turn_id));
    assert!(tick.deferred.contains(&(flooded.clone(), Deferral::Busy)));
    assert!(handler.turns_for(&flooded).is_empty());

    settle_run(pool, &request, "run-f").await;
    let settled = scheduler.tick(epoch() + secs(61)).await.unwrap();
    let turns = handler.turns_for(&flooded);
    assert_eq!(turns.len(), 1);
    assert!(settled.delivered.contains(&turns[0].turn_id));
    let reports = turns[0]
        .wakes
        .iter()
        .filter(|wake| wake.cause == WakeCause::Report)
        .count();
    assert_eq!(
        reports as i64, WAKE_LIMIT,
        "one page of reports per goal and tick"
    );
    assert_eq!(unconsumed(pool, &flooded, "report").await, extra);
}

/// A run of a fenced execution generation that settles late is refused and changes nothing;
/// the same settle on the current generation is taken up.
#[tokio::test]
async fn a_settle_from_a_fenced_generation_is_refused() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let fenced = admit(&fixture, "fenced").await;
    let current = admit(&fixture, "current").await;
    start_run(pool, &fenced, "run-f").await;
    let current_run = start_run(pool, &current, "run-c").await;
    let late = work::attempt(pool, &fenced).await;
    let next_session = session_of("run-f2");
    work::advance_generation(pool, &fenced, &next_session).await;
    let runtime = ferryx_hub::supervisor::SupervisorRuntime::of_test_thread();
    let context = ferryx_hub_work::store::Context {
        revocations: runtime.revocations(),
        now_ms: Utc::now().timestamp_millis(),
        delivery: None,
    };
    let ended = ferryx_hub_work::Command::RunEnded {
        attempt: late,
        outcome: ferryx_hub_work::RunOutcome::Ok {
            response: "late".to_owned(),
            waits: Vec::new(),
        },
        usage: None,
    };
    let refused = ferryx_hub_work::store::apply(pool, &context, &fenced, ended).await;
    assert!(refused.is_err(), "a fenced settle is refused");
    settle_run(pool, &current_run, "run-c").await;

    let handler = Recorder::plain();
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    );
    scheduler.tick(epoch()).await.unwrap();
    assert_eq!(handler.checked(), vec![current.clone()]);
}

/// The race the sweep exists for: the child's end was logged and applied before the parent's
/// wait committed, so the log never shows it again; the next tick's sweep resolves the wait.
#[tokio::test]
async fn a_child_end_applied_before_its_wait_existed_is_reconciled_by_the_sweep() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let parent = admit(&fixture, "parent").await;
    let child = admit(&fixture, "child").await;
    let child_run = start_run(pool, &child, "run-c").await;
    settle_run(pool, &child_run, "run-c").await;
    complete(pool, &child).await;
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        Recorder::plain(),
    );
    let before = scheduler.tick(epoch()).await.unwrap();
    assert!(before.events > 0);

    // `add_wait` is the bare store write; `add_dependency` would reconcile the wait itself.
    add_wait(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &parent,
        &WaitTarget::ChildGoal(child.clone()),
    )
    .await
    .unwrap();
    let swept = scheduler.tick(epoch() + secs(1)).await.unwrap();
    assert_eq!(
        waits_of(pool, &parent).await.unwrap()[0].state,
        WaitState::Satisfied
    );
    assert_eq!(unconsumed(pool, &parent, "dependency_ready").await, 0);
}

/// Applied state events are pruned once older than the retention, and only then; the cursor
/// stays on the last applied event.
#[tokio::test]
async fn applied_state_events_are_pruned_only_past_retention() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal = admit(&fixture, "pruned").await;
    start_run(pool, &goal, "run-1").await;
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        Recorder::plain(),
    );
    scheduler.tick(epoch()).await.unwrap();
    let first = count(pool, "SELECT MIN(seq) FROM supervisor_state_events").await;
    let logged = count(pool, "SELECT COUNT(*) FROM supervisor_state_events").await;
    assert!(logged >= 3, "{logged}");
    // Retention is measured on the database clock: two applied events a day past it, the
    // rest a day inside it.
    for (age, filter) in [("-8 days", "seq <= ?"), ("-6 days", "seq > ?")] {
        sqlx::query(&format!(
            "UPDATE supervisor_state_events
             SET recorded_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '{age}') WHERE {filter}"
        ))
        .bind(first + 1)
        .execute(pool)
        .await
        .unwrap();
    }
    // Pruning runs after a pass that applied something.
    pause(pool, &goal).await;
    let pass = scheduler.tick(epoch() + secs(1)).await.unwrap();
    assert_eq!(pass.events, 1);
    let aged = format!(
        "SELECT COUNT(*) FROM supervisor_state_events WHERE seq <= {}",
        first + 1
    );
    let kept = format!(
        "SELECT COUNT(*) FROM supervisor_state_events WHERE seq > {}",
        first + 1
    );
    assert_eq!(
        count(pool, &aged).await,
        0,
        "aged applied events are pruned"
    );
    assert_eq!(
        count(pool, &kept).await,
        logged - 2 + 1,
        "events inside retention and the new one stay"
    );
    let cursor = count(
        pool,
        "SELECT last_seq FROM supervisor_event_cursors WHERE consumer = 'wakes'",
    )
    .await;
    let last = count(pool, "SELECT MAX(seq) FROM supervisor_state_events").await;
    assert_eq!(cursor, last);
}

struct FlakyJudge {
    failing: AtomicBool,
    calls: AtomicUsize,
    clock: Arc<ManualClock>,
}

#[async_trait]
impl WakeJudge for FlakyJudge {
    async fn score(&self, _state: &str) -> Result<f64, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.failing.load(Ordering::SeqCst) {
            // Simulate a provider that fails slowly, without any wall-clock sleep.
            self.clock.set(self.clock.now() + secs(45));
            Err("judge offline".into())
        } else {
            Ok(0.9)
        }
    }
}

/// A failing judge is not asked on every rescan: the goal backs off 30s, then 60s, and the
/// batch goes out once the judge answers. Reopen the database between failures to ensure
/// retry deadlines and the count belong to persisted goal state, not the scheduler.
/// Count the wait from the failure, not from the beginning of the slow provider call.
#[tokio::test]
async fn a_failing_judge_keeps_doubling_backoff_across_restarts() {
    let dir = temp_dir();
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let path = dir.join("hub.sqlite");
    let fixture = fixture_on(file_pool(&path).await).await;
    let pool = &fixture.pool;
    let goal = admit(&fixture, "flaky").await;
    let request = start_run(pool, &goal, "run-1").await;
    settle_run(pool, &request, "run-1").await;
    let handler = Recorder::plain();
    let clock = Arc::new(ManualClock(Mutex::new(epoch())));
    let judge = Arc::new(FlakyJudge {
        failing: AtomicBool::new(true),
        calls: AtomicUsize::new(0),
        clock: Arc::clone(&clock),
    });
    let calls = || judge.calls.load(Ordering::SeqCst);
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    )
    .with_judge(judge.clone())
    .with_clock(clock.clone());
    scheduler.tick(epoch()).await.unwrap();
    assert_eq!(calls(), 0, "a settle is never judged");

    let t0 = epoch() + secs(100);
    report(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        "rep-0",
        t0,
    )
    .await
    .unwrap();
    clock.set(t0 + secs(30));
    let failed = scheduler.tick(clock.now()).await.unwrap();
    assert_eq!(
        failed.deferred,
        vec![(goal.clone(), Deferral::JudgeUnavailable)]
    );
    assert_eq!(failed.next_due, Some(t0 + secs(105)), "30s after failure");
    assert_eq!(calls(), 1);
    drop(scheduler);
    fixture.pool.close().await;
    let pool = file_pool(&path).await;
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    )
    .with_judge(judge.clone())
    .with_clock(clock.clone());
    clock.set(t0 + secs(90));
    let backing_off = scheduler.tick(clock.now()).await.unwrap();
    assert_eq!(
        backing_off.deferred,
        vec![(goal.clone(), Deferral::JudgeUnavailable)]
    );
    assert_eq!(backing_off.next_due, Some(t0 + secs(105)));
    assert_eq!(calls(), 1, "no call inside the backoff");
    clock.set(t0 + secs(105));
    let again = scheduler.tick(clock.now()).await.unwrap();
    assert_eq!(calls(), 2);
    assert_eq!(again.next_due, Some(t0 + secs(210)), "60s after failure");

    drop(scheduler);
    pool.close().await;
    let pool = file_pool(&path).await;
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    )
    .with_judge(judge.clone())
    .with_clock(clock.clone());
    clock.set(t0 + secs(180));
    let during_second_backoff = scheduler.tick(clock.now()).await.unwrap();
    assert_eq!(during_second_backoff.next_due, Some(t0 + secs(210)));
    assert_eq!(calls(), 2, "the second deadline also survived reopening");

    judge.failing.store(false, Ordering::SeqCst);
    clock.set(t0 + secs(210));
    let answered = scheduler.tick(clock.now()).await.unwrap();
    assert_eq!(calls(), 3);
    assert_eq!(answered.delivered.len(), 1);
    assert_eq!(event_ids(&handler.last()), ["rep-0"]);
    // Read back from the row, not the scheduler: the columns must own this state.
    let reset: (i64, Option<i64>) = sqlx::query_as(
        "SELECT wake_judge_failures, wake_judge_retry_at_ms FROM supervisor_goals WHERE goal_id = ?",
    )
    .bind(&goal)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reset, (0, None));
    drop(scheduler);
    pool.close().await;
    tokio::fs::remove_dir_all(dir).await.unwrap();
}

/// An owner control pokes the daemon's scheduler when it commits: with an hour-long rescan
/// and no hand-made poke, a pause still reaches the loop at once.
#[tokio::test]
async fn an_owner_pause_reaches_the_loop_through_the_store_poke() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal = admit(&fixture, "poked").await;
    let (probe, mut ticks) = mpsc::unbounded_channel();
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        Recorder::plain(),
    )
    .with_clock(Arc::new(ManualClock(Mutex::new(epoch()))))
    .with_rescan(Duration::from_secs(3600))
    .with_tick_probe(probe);
    let task = tokio::spawn(
        scheduler.run(ferryx_hub::supervisor::SupervisorRuntime::of_test_thread().wake_signal()),
    );
    // The start tick has run: the loop now sleeps on the signal or the hour.
    timeout(DEADLINE, ticks.recv()).await.unwrap().unwrap();

    let lane_key = goal_of(pool, &goal).await.unwrap().unwrap().lane_key;
    let context = ferryx_hub::supervisor::request::RequestContext {
        principal: fixture.owner.clone(),
        adapter: ferryx_hub::chat::slack::PROVIDER,
        channel_binding_id: None,
        control: None,
        memory: None,
        runtime: ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
    };
    ferryx_hub::supervisor::request::lane_pause(pool, &context, &lane_key, true)
        .await
        .unwrap();
    timeout(DEADLINE, ticks.recv()).await.unwrap().unwrap();
    assert_eq!(run_state(pool, &goal).await, RunState::Paused);
    task.abort();
}

/// Records the engine-call attribution its caller set (todo 15).
struct CauseJudge(Mutex<Vec<Option<ferryx_hub::usage::CallCause>>>);

#[async_trait]
impl WakeJudge for CauseJudge {
    async fn score(&self, _state: &str) -> Result<f64, String> {
        self.0
            .lock()
            .unwrap()
            .push(ferryx_hub::usage::current_cause());
        Ok(0.9)
    }
}

/// A judged report batch attributes its model call to the wake turn: the causes, the turn id,
/// the goal and revision, and every merged event id.
#[tokio::test]
async fn a_wake_turns_model_call_carries_its_cause_and_merged_event_ids() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal = admit(&fixture, "attributed").await;
    let request = start_run(pool, &goal, "run-1").await;
    settle_run(pool, &request, "run-1").await;
    let handler = Recorder::plain();
    let judge = Arc::new(CauseJudge(Mutex::new(Vec::new())));
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    )
    .with_judge(judge.clone());
    scheduler.tick(epoch()).await.unwrap();
    let t0 = epoch() + secs(100);
    for (offset, event_id) in [(0, "rep-a"), (1, "rep-b")] {
        report(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &goal,
            event_id,
            t0 + secs(offset),
        )
        .await
        .unwrap();
    }
    let due = scheduler.tick(t0 + secs(30)).await.unwrap();
    assert_eq!(due.delivered.len(), 1);
    let turn = handler.last();
    let seen = judge.0.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let cause = seen[0].clone().expect("the judge call was attributed");
    assert_eq!(cause.cause, "wake:report");
    assert_eq!(cause.goal_id.as_deref(), Some(goal.as_str()));
    assert_eq!(cause.goal_revision, Some(turn.goal_revision));
    assert_eq!(cause.wake_turn_id, Some(turn.turn_id));
    assert_eq!(cause.merged_event_ids, ["rep-a", "rep-b"]);
}

/// Retry ticks for an already-pending wake turn (handler Busy/NotApplicable) must reuse the
/// existing row via the read fast-path without writing to the WAL on every rescan.
#[tokio::test]
async fn busy_wake_retry_ticks_write_zero_wal_bytes() {
    let dir = std::env::temp_dir().join(format!(
        "ferryx-wakes-wal-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("hub.sqlite");
    let wal = dir.join("hub.sqlite-wal");
    let pool = ferryx_hub::storage::connect(&db).await.unwrap();
    let fixture = fixture_on(pool.clone()).await;
    let goal = admit(&fixture, "busy-retry").await;
    let request = start_run(&pool, &goal, "run-1").await;
    settle_run(&pool, &request, "run-1").await;
    schedule_deadline(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        "deadline-w",
        epoch(),
    )
    .await
    .unwrap();
    let handler = Arc::new(Recorder::new(None, 60));
    let scheduler = WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        handler.clone(),
    );

    // First tick applies the settle event and opens the pending turn for the deadline.
    scheduler.tick(epoch()).await.unwrap();
    let wal_after_open = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);

    // 50 subsequent retry ticks while the handler stays Busy must not grow the WAL.
    for step in 1..=50 {
        scheduler.tick(epoch() + secs(step * 5)).await.unwrap();
    }
    let wal_after_retries = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        wal_after_retries, wal_after_open,
        "retry ticks for an unchanged pending wake turn must write zero WAL bytes"
    );

    // If a pending or superseded turn had stale `urgent`/`causes`, `open_turn` must refresh them.
    sqlx::query(
        "UPDATE supervisor_wake_turns SET urgent = 0, state = 'superseded' WHERE goal_id = ?",
    )
    .bind(&goal)
    .execute(&pool)
    .await
    .unwrap();
    scheduler.tick(epoch() + secs(300)).await.unwrap();
    let (revived_state, revived_urgent): (String, bool) =
        sqlx::query_as("SELECT state, urgent FROM supervisor_wake_turns WHERE goal_id = ?")
            .bind(&goal)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(revived_state, "pending");
    assert!(
        revived_urgent,
        "reviving a superseded turn must refresh urgent"
    );

    ferryx_hub::storage::close_fully(&pool).await;
    let _ = std::fs::remove_dir_all(&dir);
}
