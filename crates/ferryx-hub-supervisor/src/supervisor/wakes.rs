//! Goal-aware wakes: dependency waits, run settles, explicit deadlines, owner controls and
//! ordinary reports become durable [`PendingWake`] rows, and one scheduler turns them into at
//! most one handler turn per goal and event set.
//!
//! Every tick ([`WakeScheduler::tick`]) runs in this order, all of it database work:
//! 1. Apply the durable state-event log from the persisted cursor: a child hold is recorded on
//!    the waits of its parents as progress.
//! 2. Per goal, deterministic state checks decide the stored wakes (reports and explicit
//!    deadlines), with no model call. Every decisive wake of the goal is read, and its ordinary
//!    reports oldest first, at most `WAKE_LIMIT` per goal and tick, so one goal's backlog never
//!    hides another goal:
//!    - wakes of an ended goal are closed;
//!    - a held, degraded or uncertain goal, or a busy one (dispatch in flight, dispatching, or
//!      `ready` with an unsent intent the dispatcher will claim), keeps its wakes pending and
//!      only its status changes;
//!    - with dependencies pending, only a due deadline releases the goal;
//!    - ordinary reports alone follow the lane dispatcher's policy
//!      ([`crate::lanes::dispatch::batch_window_elapsed`]): admitted once the oldest is 30s
//!      old and the goal had no delivery in the last 30s, never extended by newer reports.
//! 3. Every goal in checking that only the checker's own block holds is taken up
//!    ([`WakeHandler::check`]): phase and blocks say what is due, not a stored wake.
//! 5. Only then, and only for a report-only batch, the wake judge; its score is cached on the
//!    turn row keyed by event set + goal revision + execution generation, and a failing judge
//!    is asked again for that goal only after a doubling backoff. Then the handler.
//!
//! A turn is written `pending` before the handler runs and settled with its wake receipts
//! after the handler acknowledges, so a crash re-delivers it under the same turn id (the
//! handler's idempotency key) and never loses it; a busy handler, or one that cannot act on a
//! decisive wake in the goal's current state ([`WakeAck::NotApplicable`]), leaves everything
//! pending. A storage error that fails the same way on every retry (a constraint, a row that
//! does not decode) is confined to its goal, or stops the log at its event while persisted
//! wakes are still scheduled; any other storage error stops the tick.
//! The loop ([`WakeScheduler::run`]) sleeps until the next batch or deadline is due, a
//! poke of its generation ([`SupervisorRuntime::poke_wakes`]: the store sends one with every goal
//! transition and owner correction), or the
//! bounded [`WAKE_RESCAN`] (a database read): nothing calls a model while a goal waits.
pub use super::{batch_window, report, schedule_deadline};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ferryx_hub_work::{BlockKind, BlockRef, Command};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, Notify};

use super::{
    add_wait_at, announce_work, apply_work_in, execution_binding_of, goal_of, in_flight_dispatch,
    record_wait_event, sha256_hex, wake_from_row, work_error, PendingWake, RunState,
    SupervisorError, SupervisorGoal, SupervisorRuntime, Wait, WaitEventReceipt, WaitKind,
    WaitOutcome, WaitTarget, WakeCause, WakeRow, WAKE_COLUMNS,
};
use crate::lanes::dispatch::{batch_window_elapsed, delivered_recently};
use crate::storage::WriteTx;

/// How often the scheduler rereads durable state when nothing wakes it: a database read,
/// never a model call. It picks up changes committed by another process.
pub const WAKE_RESCAN: Duration = Duration::from_secs(5);

/// State events applied per read of the log.
const EVENT_BATCH: i64 = 256;

/// Ordinary reports read per goal and tick, oldest first. Decisive wakes (owner, dependency,
/// settle, deadline) are never capped: each one can be the result the goal needs.
pub const WAKE_LIMIT: i64 = 4096;

/// After the judge fails for a goal it is asked again only after this long, doubling per
/// consecutive failure up to `JUDGE_RETRY_MAX_SECS`.
const JUDGE_RETRY_MIN_SECS: i64 = 30;
const JUDGE_RETRY_MAX_SECS: i64 = 600;

/// This scheduler's row in `supervisor_event_cursors`.
const CURSOR: &str = "wakes";

/// A report-only batch scoring below this is receipted as skipped (the lane dispatcher's
/// threshold).
const JUDGE_THRESHOLD: f64 = 0.5;

/// Applied state events older than this are pruned.
const EVENT_RETENTION: &str = "-7 days";

const MAX_DETAIL_CHARS: usize = 2_000;

/// `state_detail` prefixes: a run that settled, and a passed deadline held for the owner.
pub const TURN_SETTLED: &str = "TURN_SETTLED";
pub const DEADLINE_PASSED: &str = "DEADLINE_PASSED";

/// One handler turn: the wakes it consumes and the goal as the scheduler checked it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeTurn {
    /// Stable across re-deliveries of the same turn: the handler's idempotency key.
    pub turn_id: i64,
    pub goal_id: String,
    pub goal_revision: i64,
    pub generation: i64,
    pub run_state: RunState,
    /// Admitted without the batch window and the judge.
    pub urgent: bool,
    pub wakes: Vec<PendingWake>,
}

impl WakeTurn {
    pub fn has(&self, cause: WakeCause) -> bool {
        self.wakes.iter().any(|wake| wake.cause == cause)
    }
}

/// A handler's answer. `Busy` keeps the turn and its wakes pending for a later tick.
/// `NotApplicable` keeps them pending too: the goal is in a state where the handler cannot act
/// on a decisive wake (a settle reaching a goal that resumed to `ready`), and receipting it as
/// delivered would lose it. It is offered again on later ticks and applies once the goal
/// reaches a state where it can.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeAck {
    Done,
    Busy,
    NotApplicable,
}

/// What acts on an admitted wake turn: the deterministic [`StateHandler`], or a decision
/// handler built on it. Runs outside every store transaction.
#[async_trait]
pub trait WakeHandler: Send + Sync {
    async fn handle(&self, turn: &WakeTurn) -> WakeAck;

    /// Takes up a goal in checking that no block but the checker's own holds.
    async fn check(&self, _goal_id: &str) {}
}

/// Scores a report-only batch in `0.0..=1.0`; below 0.5 it is skipped.
#[async_trait]
pub trait WakeJudge: Send + Sync {
    async fn score(&self, state: &str) -> Result<f64, String>;
}

#[async_trait]
impl WakeJudge for crate::judge::Judge {
    async fn score(&self, state: &str) -> Result<f64, String> {
        Ok(
            match crate::lanes::dispatch::event_wake_class("report", state) {
                crate::lanes::dispatch::WakeClass::Waking => 1.0,
                crate::lanes::dispatch::WakeClass::Quiet => 0.0,
            },
        )
    }
}

/// The scheduler's notion of now, injected so batching is testable on a virtual clock.
pub trait WakeClock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

pub struct SystemClock;

impl WakeClock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Why a goal's wakes stayed pending this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deferral {
    /// Owner hold, degraded or delivery uncertain: status only.
    Held(RunState),
    /// A dispatch is in flight, the goal is dispatching, or it is `ready` with an unsent
    /// intent the dispatcher will claim.
    Busy,
    /// Dependencies are still pending and nothing releases the goal.
    Dependencies,
    /// Ordinary reports inside the batch window or the delivery spacing.
    Batching,
    HandlerBusy,
    /// The handler cannot act on a decisive wake in this run state; it stays pending.
    NotApplicable(RunState),
    /// The judge failed; it is asked again after a backoff (`next_due`).
    JudgeUnavailable,
}

/// What one tick did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TickReport {
    /// State events applied from the log.
    pub events: usize,
    /// Turns the handler acknowledged.
    pub delivered: Vec<i64>,
    /// Report-only turns the judge skipped.
    pub skipped: Vec<i64>,
    /// Wakes closed because their goal had ended.
    pub closed: usize,
    pub deferred: Vec<(String, Deferral)>,
    /// When the earliest deferred batch or deadline becomes due.
    pub next_due: Option<DateTime<Utc>>,
}

impl TickReport {
    fn due_at(&mut self, at: DateTime<Utc>) {
        self.next_due = Some(self.next_due.map_or(at, |due| due.min(at)));
    }
}

/// A refused dependency link. Every refusal is a client error (HTTP 400); nothing was written.
#[derive(Debug, thiserror::Error)]
pub enum DependencyError {
    #[error("goal {0} cannot depend on itself")]
    SelfDependency(String),
    #[error("goal {goal} depending on {child} would close a dependency cycle")]
    Cycle { goal: String, child: String },
    #[error("{0} belongs to a different owner")]
    CrossOwner(String),
    #[error(transparent)]
    Store(SupervisorError),
}

impl DependencyError {
    pub fn code(&self) -> &'static str {
        match self {
            DependencyError::SelfDependency(_) | DependencyError::Cycle { .. } => "WAIT_CYCLE",
            DependencyError::CrossOwner(_) => "CROSS_OWNER",
            DependencyError::Store(error) => error.code(),
        }
    }

    /// HTTP status of the shared API: a refused link is 400.
    pub fn http_status(&self) -> u16 {
        match self {
            DependencyError::SelfDependency(_)
            | DependencyError::Cycle { .. }
            | DependencyError::CrossOwner(_) => 400,
            DependencyError::Store(error) => match error.code() {
                "INVALID_REQUEST" => 400,
                "NOT_FOUND" => 404,
                "REVISION_CONFLICT" | "GOAL_CLOSED" => 409,
                _ => 500,
            },
        }
    }
}

impl From<SupervisorError> for DependencyError {
    fn from(error: SupervisorError) -> Self {
        match error {
            SupervisorError::SelfWait(goal) => DependencyError::SelfDependency(goal),
            SupervisorError::WaitCycle { goal, child } => DependencyError::Cycle { goal, child },
            SupervisorError::CrossOwner(what) => DependencyError::CrossOwner(what),
            other => DependencyError::Store(other),
        }
    }
}

/// Makes `goal_id` wait on a child goal or an external event. Self-dependencies, cycles and
/// links to another owner's goal are refused before commit. A child that already ended
/// settles the new wait in the same commit (an end that arrived before the wait is never lost).
/// Returns the wait as created.
pub async fn add_dependency(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    target: &WaitTarget,
) -> Result<Wait, DependencyError> {
    add_dependency_at(pool, rt, goal_id, target, None).await
}

/// [`add_dependency`] under a compare-and-set on the goal revision, checked inside the wait's
/// write transaction (`REVISION_CONFLICT`, nothing written). The owner request API uses it.
pub async fn add_dependency_at(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    target: &WaitTarget,
    expected_revision: Option<i64>,
) -> Result<Wait, DependencyError> {
    Ok(add_wait_at(pool, rt, goal_id, target, expected_revision).await?)
}

/// Delivers one external event to every pending wait of `supervisor_id` on `event_key`.
/// A replay (same event id) or an event after the wait resolved changes nothing.
pub async fn deliver_event(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    supervisor_id: &str,
    event_key: &str,
    event_id: &str,
    outcome: WaitOutcome,
    evidence: &[String],
) -> Result<Vec<WaitEventReceipt>, SupervisorError> {
    let waits: Vec<String> = sqlx::query_scalar(
        "SELECT wait_id FROM supervisor_waits
         WHERE supervisor_id = ? AND kind = 'external_event' AND event_key = ?
           AND state = 'pending'
         ORDER BY rowid",
    )
    .bind(supervisor_id)
    .bind(event_key)
    .fetch_all(pool)
    .await?;
    let mut receipts = Vec::with_capacity(waits.len());
    for wait_id in waits {
        receipts.push(record_wait_event(pool, rt, &wait_id, event_id, outcome, evidence).await?);
    }
    rt.poke_wakes();
    Ok(receipts)
}

/// One row of `supervisor_state_events`.
#[derive(Debug, sqlx::FromRow)]
struct StateEvent {
    seq: i64,
    goal_id: String,
    source: String,
    to_state: String,
}

/// The turn `WakeScheduler::deliver` opened: its id, a cached judge score for the same wake
/// set, and the sorted wake ids it consumes.
struct OpenTurn<'a> {
    turn_id: i64,
    cached: Option<f64>,
    ids: &'a [i64],
}

/// A wake set the scheduler decided to admit.
struct Batch {
    wakes: Vec<PendingWake>,
    urgent: bool,
    /// Report-only: the judge decides before the handler.
    judged: bool,
}

/// A storage error that may pass on retry (busy database, pool, I/O). One that fails the same
/// way every time (a violated constraint, a row that does not decode) is not: it is confined
/// to the goal or log event it came from instead of stopping every goal's wakes.
fn transient(error: &SupervisorError) -> bool {
    let SupervisorError::Sql(error) = error else {
        return false;
    };
    let deterministic = match error {
        sqlx::Error::Database(database) => {
            !matches!(database.kind(), sqlx::error::ErrorKind::Other)
        }
        sqlx::Error::RowNotFound
        | sqlx::Error::TypeNotFound { .. }
        | sqlx::Error::ColumnIndexOutOfBounds { .. }
        | sqlx::Error::ColumnNotFound(_)
        | sqlx::Error::ColumnDecode { .. }
        | sqlx::Error::Decode(_) => true,
        _ => false,
    };
    !deterministic
}

fn parse_time(text: &str, fallback: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.with_timezone(&Utc))
        .unwrap_or(fallback)
}

fn truncate(text: &str) -> String {
    text.chars().take(MAX_DETAIL_CHARS).collect()
}

async fn pending_wait_kinds(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Vec<WaitKind>, SupervisorError> {
    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM supervisor_waits WHERE goal_id = ? AND state = 'pending' ORDER BY rowid",
    )
    .bind(goal_id)
    .fetch_all(pool)
    .await?;
    kinds.iter().map(|kind| kind.parse::<WaitKind>()).collect()
}

/// The worker is busy with the goal: a dispatch in flight on the current generation, or an
/// unsent intent the dispatcher will claim. The dispatcher claims only from a `ready` goal at
/// the intent's revision (see [`super::ready_dispatches`]); an intent queued in any other
/// state (a correction enqueued while the run still goes) waits for the goal to reach `ready`
/// and does not make it busy, or a settled run would never move the goal on.
async fn goal_busy(pool: &SqlitePool, goal_id: &str) -> Result<bool, SupervisorError> {
    let mut conn = pool.acquire().await?;
    if in_flight_dispatch(&mut conn, goal_id).await?.is_some() {
        return Ok(true);
    }
    let unsent: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM supervisor_dispatches d
            JOIN supervisor_goals g ON g.goal_id = d.goal_id
            WHERE d.goal_id = ? AND d.state = 'ready'
              AND g.run_state = 'ready' AND g.revision = d.goal_revision)",
    )
    .bind(goal_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(unsent)
}

async fn pending_child_waits(
    pool: &SqlitePool,
    child_id: &str,
) -> Result<Vec<String>, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT wait_id FROM supervisor_waits
         WHERE child_goal_id = ? AND state = 'pending' ORDER BY rowid",
    )
    .bind(child_id)
    .fetch_all(pool)
    .await?)
}

async fn child_evidence(
    pool: &SqlitePool,
    child_id: &str,
    state: RunState,
) -> Result<Vec<String>, SupervisorError> {
    let mut evidence = vec![format!("child goal {child_id} is {state}")];
    if let Some(detail) = goal_of(pool, child_id)
        .await?
        .and_then(|child| child.state_detail)
    {
        evidence.push(truncate(&detail));
    }
    Ok(evidence)
}

/// Records a child's hold on the waits of its parents as progress: status only, no wake.
async fn note_child_progress(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    child_id: &str,
    state: RunState,
    seq: i64,
) -> Result<(), SupervisorError> {
    let waits = pending_child_waits(pool, child_id).await?;
    if waits.is_empty() {
        return Ok(());
    }
    let evidence = child_evidence(pool, child_id, state).await?;
    let event_id = format!("state:{seq}");
    for wait_id in waits {
        record_wait_event(
            pool,
            rt,
            &wait_id,
            &event_id,
            WaitOutcome::Progress,
            &evidence,
        )
        .await?;
    }
    Ok(())
}

/// Every goal in checking with no block but the checker's own.
async fn checking_goals(pool: &SqlitePool) -> Result<Vec<String>, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_goals g
          WHERE phase = 'checking'
            AND NOT EXISTS (SELECT 1 FROM work_blocks b
                             WHERE b.goal_id = g.goal_id AND b.closed_at_ms IS NULL
                               AND b.kind <> 'checker_unavailable')
          ORDER BY goal_id",
    )
    .fetch_all(pool)
    .await?)
}

/// Every running handed-over goal whose session filed its finished report for the request now
/// running: a report older than that request's dispatch ends nothing.
async fn observed_done_claims(pool: &SqlitePool) -> Result<Vec<String>, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_goals g
          WHERE phase = 'running' AND observed = 1
            AND EXISTS (SELECT 1 FROM lane_reports r
                         WHERE r.lane_key = g.lane_key AND r.kind = 'finished'
                           AND r.created_at_ms >= (
                               SELECT CAST(unixepoch(d.created_at, 'subsec') * 1000 AS INTEGER)
                                 FROM supervisor_dispatches d
                                WHERE d.goal_id = g.goal_id ORDER BY d.id DESC LIMIT 1))
          ORDER BY goal_id",
    )
    .fetch_all(pool)
    .await?)
}

/// Every goal with an unconsumed wake.
async fn goals_with_wakes(pool: &SqlitePool) -> Result<Vec<String>, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT goal_id FROM supervisor_pending_wakes
         WHERE consumed_at IS NULL ORDER BY goal_id",
    )
    .fetch_all(pool)
    .await?)
}

/// The goal's unconsumed wakes other than owner wakes, in id order: every decisive one and
/// its oldest `WAKE_LIMIT` reports.
async fn goal_wakes(pool: &SqlitePool, goal_id: &str) -> Result<Vec<PendingWake>, SupervisorError> {
    let decisive = format!(
        "SELECT {WAKE_COLUMNS} FROM supervisor_pending_wakes
         WHERE goal_id = ? AND consumed_at IS NULL AND cause <> 'report'
         ORDER BY id"
    );
    let reports = format!(
        "SELECT {WAKE_COLUMNS} FROM supervisor_pending_wakes
         WHERE goal_id = ? AND consumed_at IS NULL AND cause = 'report'
         ORDER BY id LIMIT ?"
    );
    let mut rows: Vec<WakeRow> = sqlx::query_as(&decisive)
        .bind(goal_id)
        .fetch_all(pool)
        .await?;
    let page: Vec<WakeRow> = sqlx::query_as(&reports)
        .bind(goal_id)
        .bind(WAKE_LIMIT)
        .fetch_all(pool)
        .await?;
    rows.extend(page);
    let mut wakes = rows
        .into_iter()
        .map(wake_from_row)
        .collect::<Result<Vec<_>, _>>()?;
    wakes.sort_unstable_by_key(|wake| wake.id);
    Ok(wakes)
}

/// When the goal's last turn was delivered (the batch spacing).
async fn last_delivery(
    pool: &SqlitePool,
    goal_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, SupervisorError> {
    let last: Option<String> = sqlx::query_scalar(
        "SELECT settled_at FROM supervisor_wake_turns
         WHERE goal_id = ? AND state = 'delivered' AND settled_at IS NOT NULL
         ORDER BY julianday(settled_at) DESC, id DESC LIMIT 1",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await?;
    Ok(last.map(|last| parse_time(&last, now)))
}

/// The earliest moment the wakes a turn consumed started waiting: a deferred wake's `due_at`,
/// otherwise its creation. `None` when no wake id names a readable row.
async fn earliest_wake_start(
    pool: &SqlitePool,
    wake_ids: &[i64],
) -> Result<Option<DateTime<Utc>>, SupervisorError> {
    let mut earliest: Option<DateTime<Utc>> = None;
    for id in wake_ids {
        let row: Option<(Option<String>, String)> =
            sqlx::query_as("SELECT due_at, created_at FROM supervisor_pending_wakes WHERE id = ?")
                .bind(id)
                .fetch_optional(pool)
                .await?;
        let Some((due_at, created_at)) = row else {
            continue;
        };
        let Some(start) = super::measurements::wake_start(due_at.as_deref(), &created_at) else {
            continue;
        };
        earliest = Some(earliest.map_or(start, |earliest| earliest.min(start)));
    }
    Ok(earliest)
}

/// Settles a turn (or, with no turn, closes wakes of an ended goal): one receipt per wake and
/// the wakes consumed, in one transaction.
async fn settle_wakes(
    pool: &SqlitePool,
    turn: Option<(i64, &str)>,
    wake_ids: &[i64],
    now: DateTime<Utc>,
) -> Result<(), SupervisorError> {
    let stamp = now.to_rfc3339();
    // T7: how long a delivered turn waited, from the earliest consumed wake's start. Read before
    // the settle and recorded after its commit, so a measurement never holds up a settle.
    let started = match turn {
        Some((_, "delivered")) => earliest_wake_start(pool, wake_ids).await?,
        _ => None,
    };
    let mut tx = pool.begin_write().await?;
    let (turn_id, disposition) = match turn {
        Some((turn_id, state)) => {
            sqlx::query(
                "UPDATE supervisor_wake_turns SET state = ?, settled_at = ?
                 WHERE id = ? AND state = 'pending'",
            )
            .bind(state)
            .bind(&stamp)
            .bind(turn_id)
            .execute(&mut *tx)
            .await?;
            (Some(turn_id), state)
        }
        None => (None, "closed"),
    };
    for wake_id in wake_ids {
        sqlx::query(
            "INSERT INTO supervisor_wake_receipts(wake_id, turn_id, disposition, recorded_at)
             VALUES(?,?,?,?) ON CONFLICT(wake_id) DO NOTHING",
        )
        .bind(wake_id)
        .bind(turn_id)
        .bind(disposition)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE supervisor_pending_wakes SET consumed_at = ?
             WHERE id = ? AND consumed_at IS NULL",
        )
        .bind(&stamp)
        .bind(wake_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    if let (Some(start), Some((turn_id, _))) = (started, turn) {
        let latency = now.signed_duration_since(start).num_milliseconds();
        if latency >= 0 {
            let day = start.format("%Y-%m-%d").to_string();
            if let Err(error) =
                super::measurements::record_wake_latency(pool, &day, latency, &stamp).await
            {
                tracing::warn!(%error, turn_id, day = %day, "wake latency sample was not recorded");
            }
        }
    }
    Ok(())
}

/// The scheduler. One per hub generation; see the module docs for the tick order.
pub struct WakeScheduler {
    pool: SqlitePool,
    /// The hub generation this scheduler serves: its writes announce and poke there, and
    /// [`WakeScheduler::run`] waits on its wake signal.
    runtime: Arc<SupervisorRuntime>,
    handler: Arc<dyn WakeHandler>,
    judge: Option<Arc<dyn WakeJudge>>,
    clock: Arc<dyn WakeClock>,
    rescan: Duration,
    /// Told what each loop tick did, after the tick's wake subscription.
    ticked: Option<mpsc::UnboundedSender<TickReport>>,
}

impl WakeScheduler {
    pub fn new(
        pool: SqlitePool,
        runtime: Arc<SupervisorRuntime>,
        handler: Arc<dyn WakeHandler>,
    ) -> Self {
        Self {
            pool,
            runtime,
            handler,
            judge: None,
            clock: Arc::new(SystemClock),
            rescan: WAKE_RESCAN,
            ticked: None,
        }
    }

    /// Judges report-only batches before the handler. Without a judge they go straight to
    /// the handler once due.
    pub fn with_judge(mut self, judge: Arc<dyn WakeJudge>) -> Self {
        self.judge = Some(judge);
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn WakeClock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_rescan(mut self, rescan: Duration) -> Self {
        self.rescan = rescan;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_tick_probe(mut self, probe: mpsc::UnboundedSender<TickReport>) -> Self {
        self.ticked = Some(probe);
        self
    }

    /// Ticks at start (recovering everything durable), then on every poke of `wake` (its
    /// generation's [`SupervisorRuntime::wake_signal`]), when the earliest deferred batch or
    /// deadline is due, and on the bounded rescan.
    pub async fn run(self, wake: Arc<Notify>) {
        loop {
            let notified = wake.notified();
            tokio::pin!(notified);
            // Subscribe before ticking: a poke during the tick is kept, not lost.
            notified.as_mut().enable();
            let now = self.clock.now();
            let report = match self.tick(now).await {
                Ok(report) => report,
                Err(error) => {
                    tracing::warn!(%error, "supervisor wake tick failed; every wake stays pending");
                    TickReport::default()
                }
            };
            let pause = match report.next_due {
                Some(due) => {
                    let raw = (due - self.clock.now())
                        .to_std()
                        .unwrap_or(Duration::ZERO)
                        .min(self.rescan);
                    let made_progress = report.events > 0
                        || !report.delivered.is_empty()
                        || !report.skipped.is_empty()
                        || report.closed > 0;
                    if raw.is_zero() && !made_progress {
                        Duration::from_millis(50).min(self.rescan)
                    } else {
                        raw
                    }
                }
                None => self.rescan,
            };
            if let Some(probe) = &self.ticked {
                let _ = probe.send(report);
            }
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep(pause) => {}
            }
        }
    }

    /// One pass at `now`. A storage error that may pass on retry stops the pass with nothing
    /// lost: the cursor only moves after its events applied, and wakes are consumed only with
    /// their receipts. One that fails the same way every time is confined: the log stops at
    /// its event (persisted wakes are still scheduled), or that one goal's wakes stay pending.
    pub async fn tick(&self, now: DateTime<Utc>) -> Result<TickReport, SupervisorError> {
        let mut report = TickReport::default();
        if let Err(error) = self.apply_state_events(now, &mut report).await {
            if transient(&error) {
                return Err(error);
            }
            tracing::warn!(%error, "supervisor state log stopped at an event that cannot apply; pending wakes are still scheduled");
        }
        for goal_id in goals_with_wakes(&self.pool).await? {
            let scheduled = match goal_wakes(&self.pool, &goal_id).await {
                Ok(wakes) if wakes.is_empty() => Ok(()),
                Ok(wakes) => self.schedule_goal(&goal_id, wakes, now, &mut report).await,
                Err(error) => Err(error),
            };
            match scheduled {
                Ok(()) => {}
                Err(error) if transient(&error) => return Err(error),
                Err(error) => {
                    tracing::warn!(%error, goal_id = %goal_id, "supervisor wakes were not scheduled; they stay pending");
                }
            }
        }
        // A handed-over session that filed its finished report has ended its work.
        for goal_id in observed_done_claims(&self.pool).await? {
            if let Err(error) = self.end_observed(&goal_id).await {
                tracing::warn!(%error, goal_id = %goal_id, "a handed-over session's done claim was not taken up");
            }
        }
        // A checking goal needs no stored wake: the handler's checker takes it up each tick
        // until a verdict, or until a block other than the checker's own holds it.
        for goal_id in checking_goals(&self.pool).await? {
            self.handler.check(&goal_id).await;
        }
        Ok(report)
    }

    async fn end_observed(&self, goal_id: &str) -> Result<(), SupervisorError> {
        let mut tx = self.pool.begin_write().await?;
        let work = ferryx_hub_work::store::load(&mut tx, goal_id)
            .await
            .map_err(|error| work_error(goal_id, error))?;
        let Some(bound) = work.binding.as_ref().filter(|binding| binding.observed) else {
            return Ok(());
        };
        let command = Command::ObservedEnded {
            request: bound.request,
            generation: work.generation,
            pane_gone: false,
        };
        let applied = apply_work_in(&mut tx, &self.runtime, goal_id, command, None).await?;
        tx.commit().await?;
        announce_work(&self.runtime, &applied);
        Ok(())
    }

    /// The persisted deadline survives scheduler and hub restarts.
    async fn judge_retry_at(
        &self,
        goal_id: &str,
    ) -> Result<Option<DateTime<Utc>>, SupervisorError> {
        let retry_at: Option<i64> = sqlx::query_scalar(
            "SELECT wake_judge_retry_at_ms FROM supervisor_goals WHERE goal_id = ?",
        )
        .bind(goal_id)
        .fetch_one(&self.pool)
        .await?;
        retry_at.map(Self::decode_judge_retry_at).transpose()
    }

    /// Records one failed judgment atomically. SQLite evaluates both assignments against
    /// the old count: the first failure waits 30 seconds, and the delay then doubles.
    async fn judge_failed(
        &self,
        goal_id: &str,
        now: DateTime<Utc>,
    ) -> Result<DateTime<Utc>, SupervisorError> {
        let retry_at: i64 = sqlx::query_scalar(
            "UPDATE supervisor_goals
             SET wake_judge_retry_at_ms = ? + 1000 * min(? * (1 << min(wake_judge_failures, 5)), ?),
                 wake_judge_failures = min(wake_judge_failures + 1, 6)
             WHERE goal_id = ?
             RETURNING wake_judge_retry_at_ms",
        )
        .bind(now.timestamp_millis())
        .bind(JUDGE_RETRY_MIN_SECS)
        .bind(JUDGE_RETRY_MAX_SECS)
        .bind(goal_id)
        .fetch_one(&self.pool)
        .await?;
        Self::decode_judge_retry_at(retry_at)
    }

    fn decode_judge_retry_at(retry_at: i64) -> Result<DateTime<Utc>, SupervisorError> {
        DateTime::<Utc>::from_timestamp_millis(retry_at)
            .ok_or_else(|| SupervisorError::Invalid("invalid wake judge retry deadline".to_owned()))
    }

    async fn apply_state_events(
        &self,
        now: DateTime<Utc>,
        report: &mut TickReport,
    ) -> Result<(), SupervisorError> {
        loop {
            let cursor: i64 = sqlx::query_scalar(
                "SELECT COALESCE(
                    (SELECT last_seq FROM supervisor_event_cursors WHERE consumer = ?), 0)",
            )
            .bind(CURSOR)
            .fetch_one(&self.pool)
            .await?;
            let events: Vec<StateEvent> = sqlx::query_as(
                "SELECT seq, goal_id, source, to_state
                 FROM supervisor_state_events WHERE seq > ? ORDER BY seq LIMIT ?",
            )
            .bind(cursor)
            .bind(EVENT_BATCH)
            .fetch_all(&self.pool)
            .await?;
            let Some(last) = events.last().map(|event| event.seq) else {
                return Ok(());
            };
            for event in &events {
                match self.apply_state_event(event).await {
                    Ok(()) => {}
                    Err(SupervisorError::Sql(error)) => return Err(SupervisorError::Sql(error)),
                    // One unusable event must not stall the log behind it.
                    Err(error) => {
                        tracing::warn!(%error, seq = event.seq, goal_id = %event.goal_id, "supervisor state event was not applied");
                    }
                }
                report.events += 1;
            }
            // Goal state is part of every project's digest.
            crate::supervisor::assistant::nudge();
            sqlx::query(
                "INSERT INTO supervisor_event_cursors(consumer, last_seq, updated_at)
                 VALUES(?,?,?)
                 ON CONFLICT(consumer) DO UPDATE SET
                    last_seq = MAX(supervisor_event_cursors.last_seq, excluded.last_seq),
                    updated_at = excluded.updated_at",
            )
            .bind(CURSOR)
            .bind(last)
            .bind(now.to_rfc3339())
            .execute(&self.pool)
            .await?;
            if (events.len() as i64) < EVENT_BATCH {
                sqlx::query(
                    "DELETE FROM supervisor_state_events
                     WHERE seq <= ? AND julianday(recorded_at) < julianday('now', ?)",
                )
                .bind(last)
                .bind(EVENT_RETENTION)
                .execute(&self.pool)
                .await?;
                return Ok(());
            }
        }
    }

    /// A child's hold shows on the waits of its parents.
    async fn apply_state_event(&self, event: &StateEvent) -> Result<(), SupervisorError> {
        if event.source != "goal" {
            return Ok(());
        }
        let to: RunState = event.to_state.parse()?;
        if matches!(
            to,
            RunState::Degraded
                | RunState::AwaitingOwner
                | RunState::DeliveryUncertain
                | RunState::Paused
        ) {
            note_child_progress(&self.pool, &self.runtime, &event.goal_id, to, event.seq).await?;
        }
        Ok(())
    }

    /// The deterministic checks for one goal's unconsumed wakes other than owner wakes (those
    /// were handled for every goal first). Nothing here calls a model.
    async fn schedule_goal(
        &self,
        goal_id: &str,
        wakes: Vec<PendingWake>,
        now: DateTime<Utc>,
        report: &mut TickReport,
    ) -> Result<(), SupervisorError> {
        let Some(goal) = goal_of(&self.pool, goal_id).await? else {
            return Ok(());
        };
        let generation = execution_binding_of(&self.pool, goal_id)
            .await?
            .map_or(0, |binding| binding.generation);
        let rest = wakes;
        if crate::lanes::view::lane_ended(&self.pool, &goal.lane_key).await? {
            let ids: Vec<i64> = rest.iter().map(|wake| wake.id).collect();
            settle_wakes(&self.pool, None, &ids, now).await?;
            self.runtime.changes().announce(&goal.goal_id);
            report.closed += ids.len();
            return Ok(());
        }
        let mut present = Vec::with_capacity(rest.len());
        let mut next_due: Option<DateTime<Utc>> = None;
        for wake in rest {
            let due = parse_time(&wake.due_at, now);
            if wake.cause == WakeCause::Deadline && due > now {
                next_due = Some(next_due.map_or(due, |at| at.min(due)));
                continue;
            }
            present.push(wake);
        }
        if let Some(due) = next_due {
            report.due_at(due);
        }
        if present.is_empty() {
            return Ok(());
        }
        let deferral = if matches!(
            goal.run_state,
            RunState::Paused
                | RunState::AwaitingOwner
                | RunState::Degraded
                | RunState::DeliveryUncertain
        ) {
            Some(Deferral::Held(goal.run_state))
        } else if goal.run_state == RunState::Dispatching || goal_busy(&self.pool, goal_id).await? {
            Some(Deferral::Busy)
        } else {
            None
        };
        if let Some(deferral) = deferral {
            report.deferred.push((goal_id.to_owned(), deferral));
            return Ok(());
        }
        let waits_pending = !pending_wait_kinds(&self.pool, goal_id).await?.is_empty();
        let decisive = present.iter().any(|wake| wake.cause != WakeCause::Report);
        if waits_pending {
            let releases = present.iter().any(|wake| wake.cause == WakeCause::Deadline);
            if !releases {
                report
                    .deferred
                    .push((goal_id.to_owned(), Deferral::Dependencies));
                return Ok(());
            }
        }
        if waits_pending || decisive {
            let batch = Batch {
                wakes: present,
                urgent: true,
                judged: false,
            };
            return self
                .deliver(&goal, generation, batch, now, report)
                .await
                .map(drop);
        }
        // Ordinary reports only: the lane dispatcher's window, anchored on the oldest.
        let window = batch_window();
        let oldest = present
            .iter()
            .map(|wake| parse_time(&wake.due_at, now) - window)
            .min()
            .unwrap_or(now);
        let last = last_delivery(&self.pool, goal_id, now).await?;
        let wait_until = if !batch_window_elapsed(oldest, now) {
            Some(oldest + window)
        } else if delivered_recently(last, now) {
            last.map(|last| last + window)
        } else {
            None
        };
        if let Some(due) = wait_until {
            report.due_at(due);
            report
                .deferred
                .push((goal_id.to_owned(), Deferral::Batching));
            return Ok(());
        }
        let batch = Batch {
            wakes: present,
            urgent: false,
            judged: true,
        };
        self.deliver(&goal, generation, batch, now, report)
            .await
            .map(drop)
    }

    /// Writes the turn `pending`, judges a report-only batch once per cache key, runs the
    /// handler outside every transaction, then settles the turn with its receipts. Returns
    /// whether the wakes were consumed (delivered, skipped, or settled by another scheduler).
    async fn deliver(
        &self,
        goal: &SupervisorGoal,
        generation: i64,
        batch: Batch,
        now: DateTime<Utc>,
        report: &mut TickReport,
    ) -> Result<bool, SupervisorError> {
        let mut ids: Vec<i64> = batch.wakes.iter().map(|wake| wake.id).collect();
        ids.sort_unstable();
        let key = sha256_hex(ids.iter().map(i64::to_string).collect::<Vec<_>>().join(","));
        let mut causes: Vec<&'static str> =
            batch.wakes.iter().map(|wake| wake.cause.as_str()).collect();
        causes.sort_unstable();
        causes.dedup();
        let causes = serde_json::to_string(&causes)
            .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
        let (turn_id, state, cached) = self
            .open_turn(goal, generation, &key, &causes, batch.urgent, now)
            .await?;
        if state != "pending" {
            // Another scheduler settled this exact turn; its wakes were consumed with it.
            return Ok(true);
        }
        // Every model call this wake turn makes (the judge, a decision the handler runs) is
        // attributed to the turn: its causes, its id and the event ids it merged.
        let attribution = crate::usage::CallCause {
            cause: format!(
                "wake:{}",
                causes
                    .trim_matches(|c| c == '[' || c == ']')
                    .replace('"', "")
            ),
            purpose: None,
            goal_id: Some(goal.goal_id.clone()),
            goal_revision: Some(goal.revision),
            wake_turn_id: Some(turn_id),
            merged_event_ids: batch
                .wakes
                .iter()
                .map(|wake| wake.event_id.clone())
                .collect(),
        };
        crate::usage::with_cause(
            attribution,
            self.deliver_turn(
                goal,
                generation,
                batch,
                OpenTurn {
                    turn_id,
                    cached,
                    ids: &ids,
                },
                now,
                report,
            ),
        )
        .await
    }

    /// The judged and handled part of [`Self::deliver`] for one open turn.
    async fn deliver_turn(
        &self,
        goal: &SupervisorGoal,
        generation: i64,
        batch: Batch,
        turn: OpenTurn<'_>,
        now: DateTime<Utc>,
        report: &mut TickReport,
    ) -> Result<bool, SupervisorError> {
        let OpenTurn {
            turn_id,
            cached,
            ids,
        } = turn;
        if let Some(judge) = self.judge.as_ref().filter(|_| batch.judged) {
            let score = match cached {
                Some(score) => score,
                None => {
                    let backing_off = self
                        .judge_retry_at(&goal.goal_id)
                        .await?
                        .filter(|at| *at > now);
                    let score = match backing_off {
                        Some(_) => None,
                        None => {
                            self.judge_once(judge.as_ref(), goal, &batch, turn_id)
                                .await?
                        }
                    };
                    match score {
                        Some(score) => score,
                        None => {
                            // A failing judge is asked again only after a backoff, never on
                            // every rescan.
                            let retry_at = match backing_off {
                                Some(at) => at,
                                // The judge may have spent longer than the backoff trying
                                // to answer: start the wait at the observed failure.
                                None => self.judge_failed(&goal.goal_id, self.clock.now()).await?,
                            };
                            report.due_at(retry_at);
                            report
                                .deferred
                                .push((goal.goal_id.clone(), Deferral::JudgeUnavailable));
                            return Ok(false);
                        }
                    }
                }
            };
            if score < JUDGE_THRESHOLD {
                settle_wakes(&self.pool, Some((turn_id, "skipped")), ids, now).await?;
                self.runtime.changes().announce(&goal.goal_id);
                report.skipped.push(turn_id);
                return Ok(true);
            }
        }
        let turn = WakeTurn {
            turn_id,
            goal_id: goal.goal_id.clone(),
            goal_revision: goal.revision,
            generation,
            run_state: goal.run_state,
            urgent: batch.urgent,
            wakes: batch.wakes,
        };
        let consumed = match self.handler.handle(&turn).await {
            WakeAck::Done => {
                settle_wakes(&self.pool, Some((turn_id, "delivered")), ids, now).await?;
                self.runtime.changes().announce(&goal.goal_id);
                report.delivered.push(turn_id);
                true
            }
            WakeAck::Busy => {
                report
                    .deferred
                    .push((goal.goal_id.clone(), Deferral::HandlerBusy));
                false
            }
            WakeAck::NotApplicable => {
                report.deferred.push((
                    goal.goal_id.clone(),
                    Deferral::NotApplicable(goal.run_state),
                ));
                false
            }
        };
        Ok(consumed)
    }

    /// Scores a report-only batch once and caches the score on its turn row. `None` when the
    /// judge is unavailable: the reports stay pending.
    async fn judge_once(
        &self,
        judge: &dyn WakeJudge,
        goal: &SupervisorGoal,
        batch: &Batch,
        turn_id: i64,
    ) -> Result<Option<f64>, SupervisorError> {
        let events: Vec<&str> = batch
            .wakes
            .iter()
            .map(|wake| wake.event_id.as_str())
            .collect();
        let state = format!(
            "goal {} ({}, revision {}): {} ordinary reports: {}",
            goal.goal_id,
            goal.run_state,
            goal.revision,
            events.len(),
            events.join(", ")
        );
        match judge.score(&state).await {
            Ok(score) => {
                // Don't leave a stale backoff behind if we restart after saving the score.
                let mut tx = self.pool.begin_write().await?;
                sqlx::query("UPDATE supervisor_wake_turns SET judge_score = ? WHERE id = ?")
                    .bind(score)
                    .bind(turn_id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "UPDATE supervisor_goals
                     SET wake_judge_retry_at_ms = NULL, wake_judge_failures = 0
                     WHERE goal_id = ? AND wake_judge_failures > 0",
                )
                .bind(&goal.goal_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok(Some(score))
            }
            Err(error) => {
                tracing::warn!(%error, goal_id = %goal.goal_id, "wake judgment unavailable; reports stay pending");
                Ok(None)
            }
        }
    }

    /// The goal's pending turn for exactly this event set, revision and generation, created
    /// or reused (its cached judgment included); any other pending turn of the goal is
    /// superseded. Returns (id, state, cached score).
    async fn open_turn(
        &self,
        goal: &SupervisorGoal,
        generation: i64,
        key: &str,
        causes: &str,
        urgent: bool,
        now: DateTime<Utc>,
    ) -> Result<(i64, String, Option<f64>), SupervisorError> {
        // Fast path: `uq_supervisor_wake_turns_one_pending` guarantees at most one pending turn
        // per goal, so if this exact turn is already pending with matching causes and urgency,
        // retry ticks need no write transaction while still poking the lead in memory.
        let existing: Option<(i64, String, Option<f64>, String, bool)> = sqlx::query_as(
            "SELECT id, state, judge_score, causes, urgent FROM supervisor_wake_turns
             WHERE goal_id = ? AND event_set_sha256 = ? AND goal_revision = ? AND generation = ?",
        )
        .bind(&goal.goal_id)
        .bind(key)
        .bind(goal.revision)
        .bind(generation)
        .fetch_optional(&self.pool)
        .await?;
        if let Some((id, state, judge_score, existing_causes, existing_urgent)) = existing {
            if state == "pending" && existing_causes == causes && existing_urgent == urgent {
                return Ok((id, state, judge_score));
            }
        }
        let stamp = now.to_rfc3339();
        let mut tx = self.pool.begin_write().await?;
        sqlx::query(
            "UPDATE supervisor_wake_turns SET state = 'superseded', settled_at = ?
             WHERE goal_id = ? AND state = 'pending'
               AND NOT (event_set_sha256 = ? AND goal_revision = ? AND generation = ?)",
        )
        .bind(&stamp)
        .bind(&goal.goal_id)
        .bind(key)
        .bind(goal.revision)
        .bind(generation)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO supervisor_wake_turns(goal_id, goal_revision, generation,
                    event_set_sha256, causes, urgent, state, created_at)
             VALUES(?,?,?,?,?,?,'pending',?)
             ON CONFLICT(goal_id, event_set_sha256, goal_revision, generation)
             DO UPDATE SET state = 'pending', settled_at = NULL,
                           causes = excluded.causes, urgent = excluded.urgent
             WHERE supervisor_wake_turns.state IN ('superseded', 'pending')",
        )
        .bind(&goal.goal_id)
        .bind(goal.revision)
        .bind(generation)
        .bind(key)
        .bind(causes)
        .bind(urgent)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        let row: (i64, String, Option<f64>) = sqlx::query_as(
            "SELECT id, state, judge_score FROM supervisor_wake_turns
             WHERE goal_id = ? AND event_set_sha256 = ? AND goal_revision = ? AND generation = ?",
        )
        .bind(&goal.goal_id)
        .bind(key)
        .bind(goal.revision)
        .bind(generation)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }
}

/// The deterministic wake handler; it calls no model. A passed deadline holds the goal for the
/// owner ([`DEADLINE_PASSED`]); reports are status only. Dependencies, settles and owner
/// controls are phases and blocks of the goal, never wakes.
pub struct StateHandler {
    pool: SqlitePool,
    runtime: Arc<SupervisorRuntime>,
}

impl StateHandler {
    pub fn new(pool: SqlitePool, runtime: Arc<SupervisorRuntime>) -> Self {
        Self { pool, runtime }
    }

    async fn apply(&self, turn: &WakeTurn) -> Result<(), SupervisorError> {
        let deadlines: Vec<&str> = turn
            .wakes
            .iter()
            .filter(|wake| wake.cause == WakeCause::Deadline)
            .map(|wake| wake.event_id.as_str())
            .collect();
        if deadlines.is_empty() {
            return Ok(());
        }
        let command = Command::OpenBlock {
            kind: BlockKind::OwnerDecision,
            reference: Some(BlockRef::Code(truncate(&format!(
                "{DEADLINE_PASSED}: {}",
                deadlines.join(", ")
            )))),
            detail: None,
        };
        let mut tx = self.pool.begin_write().await?;
        let applied = apply_work_in(&mut tx, &self.runtime, &turn.goal_id, command, None).await?;
        tx.commit().await?;
        announce_work(&self.runtime, &applied);
        Ok(())
    }
}

#[async_trait]
impl WakeHandler for StateHandler {
    async fn handle(&self, turn: &WakeTurn) -> WakeAck {
        match self.apply(turn).await {
            Ok(()) | Err(SupervisorError::GoalClosed { .. }) => WakeAck::Done,
            Err(error) => {
                tracing::warn!(%error, turn_id = turn.turn_id, "wake turn was not applied; retrying later");
                WakeAck::Busy
            }
        }
    }
}
