//! The supervisor's initial dispatcher. It runs only inside the daemon's hub, where the
//! observer that confirms a turn start lives. The `ferryx-cli mcp` process admits work but
//! never transmits.
//!
//! A local worker runs in a `worker` pane the [`RunQueue`] drives by request id
//! ([`super::run_queue`]). The lane-launch path below serves paired hosts and panes the owner
//! bound.
//! A goal short of a slot, memory or disk stays `ready` with the reason and is offered again.
//!
//! It acts only on the goals the work store can run now
//! ([`ferryx_hub_work::store::runnable`]). For each one it:
//! 1. checks the grant and the panes a finished run left open before claiming;
//! 2. reads the chosen harness, account and bound pane, then claims the dispatch;
//! 3. on a paired host without a pane, launches one and records it before typing into it; the
//!    host first gives a lane at a repository root a task-owned worktree;
//! 4. re-checks the grant and the claim, then transmits the stable request id once;
//! 5. writes the result as one store command: `Started` only from a receipt naming this request
//!    and pane, `SendUnknown` when it may have been typed, and `NotSent` when nothing was: a
//!    refusal counts (resent 90 s apart, at most five times), a lost lease or a release by
//!    this hub does not, and `Revoked` only when this hub's typing fence revoked the request.
//!
//! What a stopped dispatcher or a store error left between two commits is picked up by
//! [`Dispatcher::sweep`].
//! The dispatcher never advances an execution generation: rebinding a worker is the
//! reattach policy's job, not the first dispatch's.
//!
//! Wake: [`Dispatcher::run`] drains at start, which is the startup drain. It then waits on its
//! generation's wake ([`SupervisorRuntime::dispatch_wake`]), subscribed before every drain, so a
//! wake fired during a drain is never lost. Admissions inside the daemon poke it
//! ([`SupervisorRuntime::poke_dispatcher`]). Admissions committed by another
//! process reach it through the durable ready intent and the bounded [`DISPATCH_RESCAN`].
//! That rescan is a database query, never a model call.
pub use super::TURN_LIMIT;
pub use super::{
    DISPATCH_RESCAN, LAUNCH_FAILED, LAUNCH_FAILED_CONFIG, LEGACY_WORKSPACE_LAUNCH_FAILURE,
};
use std::sync::Arc;
use std::time::Duration;

use crate::storage::WriteTx;
use ferryx_hub_work::store::pane;
use ferryx_hub_work::{store, Attempt, BlockKind, Command, NotSentReason, RunFailure, RunOutcome};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot, Notify};

use super::admission::goal_grant;
use super::fence_gate::{FenceGate, SUPERVISOR_FENCE_PENDING};
use super::lane_admission::{AdmissionLimits, ResourceProbe};
use super::receipts::{
    record_pty_settle, settled_outcome, watch_paired_settle, IdleLedger, PtySettle, PtyWorker,
    SettleReport, SettleWatch, WorkerTransport,
};
use super::run_queue::{LiveRun, RunAdmission, RunQueue, RUN_QUEUED};
use super::work_apply::{self, store_error};
use super::{
    attach_session_in, claim_moved, execution_binding_of, goal_of, identity_of, Dispatch,
    DispatchRow, ExecutionBinding, ExecutionKind, RunState, SupervisorError, SupervisorGoal,
    SupervisorRuntime, DISPATCH_COLUMNS,
};
use crate::agent_control::{
    AgentControl, AgentOp, Delivery, StartReceipt, WorkerSend, LANE_LAUNCH_HELD, RECEIPT_MISMATCH,
    STALE_SUPERVISOR_FENCE, SUPERVISOR_NOT_HOLDER,
};
use crate::goals::types::{GoalMode, SendOutcome};
use crate::paired_lane::{HostReach, HostRefusal, PAIRED_HOST_UNREACHABLE};

/// Most ready intents one drain considers.
const DRAIN_LIMIT: u32 = 256;
/// Most pane launches and sends one drain has under way at once.
const PANE_SENDS_AT_ONCE: usize = 8;

/// Attempts at listing this machine's panes for the restart census, and the first retry delay
/// (doubled after each failure: at most 0.25 + 0.5 seconds in all).
const PANE_LIST_ATTEMPTS: u32 = 3;
const PANE_LIST_BACKOFF: Duration = Duration::from_millis(250);

/// Hold codes (`state_detail` prefixes) the dispatcher writes.
pub use super::receipts::MHC_WORKER_UNAVAILABLE;
pub const REMOTE_LAUNCH_UNAVAILABLE: &str = "REMOTE_LAUNCH_UNAVAILABLE";
pub const GRANT_REVOKED: &str = "GRANT_REVOKED";
pub const OWNER_APPROVAL_REQUIRED: &str = "OWNER_APPROVAL_REQUIRED";
/// How often [`Dispatcher::run`] looks for configuration launch failures to retry.
pub const CONFIG_RETRY_SWEEP: Duration = Duration::from_secs(60);
pub const SEND_REFUSED: &str = "SEND_REFUSED";
/// The code a drain reports for a busy-pane refusal that is sent again.
pub const SEND_REFUSED_RETRY: &str = "SEND_REFUSED_RETRY";
/// The pre-write refusal of a pane a person (or a raw write) just touched. When the hub's own
/// typing fence still passes for the request, the owner did not revoke it: the pane was busy.
pub const BUSY_PANE_REFUSAL: &str = "CONTROL_CONFLICT";
/// Least time between a busy-pane refusal and the claim of its resend (the store's rule).
pub const REFUSED_RETRY_DELAY: Duration =
    Duration::from_millis(ferryx_hub_work::limits::SEND_REFUSAL_BACKOFF_MS.unsigned_abs());
/// Most refusals resent automatically; the next one holds the goal for the owner.
pub const REFUSED_RETRY_LIMIT: u32 = ferryx_hub_work::limits::MAX_SEND_REFUSALS;
pub const LANE_PAUSED: &str = "LANE_PAUSED";
/// A store error after the claim and before the transmit; nothing was sent.
pub const DISPATCH_FAILED: &str = "DISPATCH_FAILED";
/// A causal start receipt arrived but its start could not be committed (with the goal's move
/// to running); the dispatch is uncertain and is not resent.
pub const START_NOT_RECORDED: &str = "START_NOT_RECORDED";
/// Restart census: a local PTY run whose pane is not a live session of this daemon any more.
/// Its end can never be observed; the goal is held, never settled and never resent.
pub const PTY_RUN_LOST: &str = "PTY_RUN_LOST";
/// A claim a stopped hub left after typing began.
pub const HUB_RESTARTED: &str = "HUB_RESTARTED";

/// What admitting one ready intent came to.
enum Admission {
    Done(DispatchResult),
    /// Claimed; the launch and send are still to do.
    Send(Box<ClaimedSend>),
}

struct ClaimedSend {
    goal: SupervisorGoal,
    binding: ExecutionBinding,
    claimed: Dispatch,
    attempt: Attempt,
    _live: LiveRun,
    unreported: Option<HostRefusal>,
}

/// Runs `futures` in this task, at most `limit` at a time, and returns their outputs as they
/// finish.
pub(super) async fn join_bounded<F: std::future::Future + Unpin>(
    futures: Vec<F>,
    limit: usize,
) -> Vec<F::Output> {
    let mut waiting = futures.into_iter();
    let mut live: Vec<F> = Vec::with_capacity(limit);
    let mut done = Vec::new();
    std::future::poll_fn(|cx| loop {
        live.extend(waiting.by_ref().take(limit - live.len()));
        let before = done.len();
        live.retain_mut(
            |future| match std::future::Future::poll(std::pin::Pin::new(future), cx) {
                std::task::Poll::Ready(output) => {
                    done.push(output);
                    false
                }
                std::task::Poll::Pending => true,
            },
        );
        if done.len() == before {
            return if live.is_empty() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            };
        }
    })
    .await;
    done
}

/// What one drain did with one ready intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchResult {
    /// Transmitted once; `outcome` is what the target's receipts showed: `Started` only for a
    /// start receipt naming this request and session, otherwise `Uncertain`.
    Transmitted {
        request_id: String,
        outcome: SendOutcome,
    },
    /// Not transmitted: the goal was held (before or after claiming, or because the transport
    /// proved nothing was sent or typed) for the reason given.
    Held {
        request_id: String,
        state: RunState,
        detail: String,
    },
    /// Claimed, then released before transmission because a hold, correction or generation
    /// change landed first (`SUPERSEDED`; the dispatch is `released`).
    Released {
        request_id: String,
        code: String,
        why: String,
    },
    /// Claimed for a run on a registered harness, which starts on its own task.
    Launched { request_id: String, run_id: String },
    /// Not eligible right now (lost a race, paused lane, no slot). It is offered again.
    Skipped { request_id: String, code: String },
}

fn skipped(request_id: &str, code: &str) -> DispatchResult {
    DispatchResult::Skipped {
        request_id: request_id.to_owned(),
        code: code.to_owned(),
    }
}

/// A launched and attached worker pane, or the result of holding the goal instead.
enum Launch {
    Session(String),
    Held(DispatchResult),
}

pub struct Dispatcher {
    pool: SqlitePool,
    /// The hub generation it dispatches for: its wake, typing fence and announcements.
    runtime: Arc<SupervisorRuntime>,
    /// Agent control of this machine and paired hosts, for the restart census.
    control: Arc<dyn AgentControl>,
    /// How the census watches a paired-host run it re-arms.
    settle_watch: SettleWatch,
    /// Terminal agents on this machine and paired hosts.
    pty: Arc<dyn WorkerTransport>,
    /// The host id this dispatcher can launch panes on (`launch_pane` has no host argument).
    local_host_id: String,
    rescan: Duration,
    /// Told how many intents each drain handled, after the drain's wake subscription.
    drained: Option<mpsc::UnboundedSender<usize>>,
    /// Told the request id of every settle a transport reported and the store recorded.
    settled: Option<mpsc::UnboundedSender<String>>,
    /// Idle readings the hub's observer saw on this machine, for runs whose start commits
    /// after their ending reading arrived.
    idle: Arc<IdleLedger>,
    /// This holder term's supervisor fence pushes (plan task 6). `None` dispatches without
    /// pushing a fence (account-less installs, tests).
    fence: Option<Arc<FenceGate>>,
    /// The settle watches this dispatcher started. Owned here, so a dispatcher that ends with
    /// its hub generation (a stand-down aborts [`Dispatcher::run`]) aborts every watch instead
    /// of recording settles on a standby.
    watches: std::sync::Mutex<tokio::task::JoinSet<()>>,
    /// This host's disk and memory readings, checked before a worker launches
    /// ([`super::lane_admission`]). `None` checks nothing (tests, hosts without a sampler).
    resources: Option<Arc<dyn ResourceProbe>>,
    /// The admission bounds; `None` reads them from the hub settings at each launch.
    admission_limits: Option<AdmissionLimits>,
    /// Runs local workers in panes on the installed agents.
    queue: RunQueue,
}

impl Dispatcher {
    pub fn new(
        pool: SqlitePool,
        runtime: Arc<SupervisorRuntime>,
        control: Arc<dyn AgentControl>,
        queue: RunQueue,
        local_host_id: impl Into<String>,
    ) -> Self {
        let local_host_id = local_host_id.into();
        let mut queue = queue;
        queue.control = Some((Arc::clone(&control), local_host_id.clone()));
        Self {
            pool,
            pty: Arc::new(PtyWorker::new(
                Arc::clone(&control),
                Arc::clone(runtime.revocations()),
            )),
            runtime,
            control,
            settle_watch: SettleWatch::default(),
            local_host_id,
            rescan: DISPATCH_RESCAN,
            drained: None,
            settled: None,
            idle: Arc::new(IdleLedger::default()),
            fence: None,
            watches: std::sync::Mutex::new(tokio::task::JoinSet::new()),
            resources: None,
            admission_limits: None,
            queue,
        }
    }

    /// Checks this host's resources through `probe` before each worker launch; a reading
    /// below its bound, or one that cannot be read, keeps the goal queued
    /// ([`super::lane_admission::admit`]).
    pub fn with_resource_probe(mut self, probe: Arc<dyn ResourceProbe>) -> Self {
        self.resources = Some(probe);
        self
    }

    /// Fixed admission bounds instead of the hub settings.
    pub fn with_admission_limits(mut self, limits: AdmissionLimits) -> Self {
        self.admission_limits = Some(limits);
        self
    }

    /// Pushes this holder's lease fence before the first dispatch and to each host before its
    /// bindings are dispatched; a stale fence refusal stands this hub down.
    pub fn with_fence_gate(mut self, gate: Arc<FenceGate>) -> Self {
        self.fence = Some(gate);
        self
    }

    /// Shares the hub observer's idle readings of this machine's panes (see [`IdleLedger`]).
    pub fn with_idle_ledger(mut self, idle: Arc<IdleLedger>) -> Self {
        self.idle = idle;
        self
    }

    /// Delivers to terminal agents through `worker` instead of the default [`PtyWorker`].
    pub fn with_pty_worker(mut self, worker: Arc<dyn WorkerTransport>) -> Self {
        self.pty = worker;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_rescan(mut self, rescan: Duration) -> Self {
        self.rescan = rescan;
        self
    }

    /// How the restart census watches the paired-host runs it re-arms.
    pub fn with_census_settle_watch(mut self, watch: SettleWatch) -> Self {
        self.settle_watch = watch;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_drain_probe(mut self, probe: mpsc::UnboundedSender<usize>) -> Self {
        self.drained = Some(probe);
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_settle_probe(mut self, probe: mpsc::UnboundedSender<String>) -> Self {
        self.settled = Some(probe);
        self
    }

    /// Holds claims left by a dispatcher that stopped, then drains forever: at start, on every
    /// wake and on each rescan. Started once per hub generation, after the previous
    /// generation's tasks were aborted, so no other dispatcher of this hub is running. The wake
    /// is its generation's ([`SupervisorRuntime::dispatch_wake`]).
    pub async fn run(self, wake: Arc<Notify>) {
        // A new holder term: no machine it reaches may accept the previous holder's fence.
        if let Some(gate) = &self.fence {
            gate.push_on_start().await;
        }
        // The hub reconciles while it opens; this loop only retries when that failed. A second
        // pass after admission opened could fail a lane the owner just submitted.
        if !crate::lanes::reconcile::startup_ready() {
            self.reconcile_lanes_at_start().await;
        }
        self.sweep().await;
        if let Err(error) = self.queue.adopt().await {
            tracing::error!(%error, "kept panes of an earlier process were not adopted");
        }
        self.census_started_runs().await;
        let mut retry_sweep = tokio::time::interval(CONFIG_RETRY_SWEEP);
        retry_sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick completes at once; `reconcile_at_start` already swept.
        retry_sweep.tick().await;
        // Its own task: checks and network calls take minutes and must not hold up dispatch.
        // Owned by this run, so the end of the generation aborts it.
        let mut delivery = tokio::task::JoinSet::new();
        let driver = super::delivery_driver::Driver::new(
            self.pool.clone(),
            Arc::clone(&self.runtime),
            Some(self.queue.workers()),
        );
        delivery.spawn(crate::running_bot::carry(driver.run()));
        loop {
            let notified = wake.notified();
            tokio::pin!(notified);
            // Subscribe before draining: a wake fired while the drain runs is kept, not lost.
            notified.as_mut().enable();
            self.sweep().await;
            let handled = self.drain().await.len();
            if let Err(error) = super::backlog_start::tick(&self.pool, &self.runtime).await {
                tracing::warn!(%error, "backlog starter tick failed");
            }
            if let Some(probe) = &self.drained {
                let _ = probe.send(handled);
            }
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep(self.rescan) => {}
                _ = retry_sweep.tick() => {
                    self.retry_config_failures().await;
                }
            }
        }
    }

    /// Runs again every goal held on a setup cause whose retry time passed: nothing was typed
    /// for it. The store allows each goal a bounded number of these; each is told to the goal's
    /// conversation. Returns the instructions that are due again.
    pub async fn retry_config_failures(&self) -> Vec<Dispatch> {
        let due: Vec<String> = match sqlx::query_scalar(
            "SELECT g.goal_id FROM work_blocks b JOIN supervisor_goals g ON g.goal_id = b.goal_id
              WHERE b.kind = 'setup_missing' AND b.closed_at_ms IS NULL AND b.escalate_at_ms <= ?
                AND g.phase IN ('queued','checking')",
        )
        .bind(chrono::Utc::now().timestamp_millis())
        .fetch_all(&self.pool)
        .await
        {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, "setup holds were not read");
                return Vec::new();
            }
        };
        let mut retried = Vec::new();
        for goal_id in due {
            let applied = work_apply::apply(
                &self.pool,
                &self.runtime,
                &goal_id,
                vec![Command::ClockRetry],
            )
            .await;
            match applied {
                Ok(applied) => {
                    let attempt = applied
                        .goals
                        .iter()
                        .find(|work| work.goal_id == goal_id)
                        .map_or(0, |work| work.setup_retries);
                    let reported =
                        super::goal_report::report_retry(&self.pool, &goal_id, attempt).await;
                    if let Err(error) = reported {
                        tracing::warn!(%goal_id, %error, "the automatic retry was not reported");
                    }
                    self.runtime.poke_dispatcher();
                    match super::dispatches_of(&self.pool, &goal_id).await {
                        Ok(dispatches) => retried.extend(
                            dispatches
                                .into_iter()
                                .filter(|d| d.state == super::DispatchState::Ready),
                        ),
                        Err(error) => {
                            tracing::warn!(%goal_id, %error, "the retried send was not read");
                        }
                    }
                }
                Err(store::StoreError::Refused(refusal)) => {
                    tracing::debug!(%goal_id, %refusal, "a setup hold is not retried");
                }
                Err(error) => {
                    tracing::warn!(%goal_id, %error, "a setup hold was not retried");
                }
            }
        }
        retried
    }

    /// Shows on a `ready` goal that its paired host is unreachable, without moving it: nothing was
    /// claimed or sent, so the same intent goes out once the host answers.
    /// Whether the goal's lane title, brief or instruction names a build.
    async fn names_build(
        &self,
        goal: &SupervisorGoal,
        dispatch: &Dispatch,
    ) -> Result<bool, SupervisorError> {
        if crate::lanes::guard::mentions_build(&dispatch.instruction) {
            return Ok(true);
        }
        let lane: Option<(String, String)> =
            sqlx::query_as("SELECT title, brief_path FROM lanes WHERE key = ?")
                .bind(&goal.lane_key)
                .fetch_optional(&self.pool)
                .await?;
        Ok(match lane {
            Some((title, brief_path)) => {
                crate::lanes::guard::lane_mentions_build(&title, &brief_path).await
            }
            None => false,
        })
    }

    /// Shows on a `ready` goal and its lane why it waits, once per `key` (a prefix of
    /// `detail`, so changing readings are not announced on every pass).
    async fn note_wait(
        &self,
        goal: &SupervisorGoal,
        key: &str,
        detail: &str,
        queue: Option<&RunQueue>,
    ) -> Result<(), SupervisorError> {
        crate::lanes::guard::set_queued_reason(&self.pool, &goal.lane_key, Some(detail))
            .await
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        if let Some(queue) = queue {
            queue.note_queued(&goal.goal_id, detail).await?;
        }
        // One `capacity` block, opened when the wait begins: its limit counts from then. A wait
        // for the same reason is not written again.
        // Only to write less: nothing is decided on the words.
        let told: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM work_blocks WHERE goal_id = ? AND kind = 'capacity'
                AND closed_at_ms IS NULL AND instr(detail, ?) = 1)",
        )
        .bind(&goal.goal_id)
        .bind(key)
        .fetch_one(&self.pool)
        .await?;
        if told {
            return Ok(());
        }
        let command = Command::OpenBlock {
            kind: BlockKind::Capacity,
            reference: None,
            detail: Some(detail.to_owned()),
        };
        tracing::info!(goal_id = %goal.goal_id, detail, "a worker launch waits");
        match work_apply::apply(&self.pool, &self.runtime, &goal.goal_id, vec![command]).await {
            Ok(_) | Err(store::StoreError::Refused(_)) => Ok(()),
            Err(error) => Err(store_error(error)),
        }
    }

    /// Why the target host cannot take another worker now: free memory or disk below its bound,
    /// or unreadable. `Err` in the value is a paired host that reports no readings at all: the
    /// claimed launch holds the goal with that refusal.
    async fn resource_wait(
        &self,
        goal: &SupervisorGoal,
        host: &str,
    ) -> Result<Result<Option<String>, HostRefusal>, SupervisorError> {
        let cwd: Option<String> = sqlx::query_scalar("SELECT cwd FROM lanes WHERE key = ?")
            .bind(&goal.lane_key)
            .fetch_optional(&self.pool)
            .await?;
        let Some(cwd) = cwd else {
            return Ok(Ok(None));
        };
        let readings = if host != self.local_host_id {
            match crate::paired_lane::current().readings(host, &cwd).await {
                Ok(readings) => Some(readings),
                Err(refusal) => return Ok(Err(refusal)),
            }
        } else {
            match &self.resources {
                Some(probe) => Some(probe.read(&cwd).await),
                None => None,
            }
        };
        let limits = self
            .admission_limits
            .unwrap_or_else(AdmissionLimits::from_settings);
        Ok(Ok(readings.and_then(|readings| {
            super::lane_admission::admit(&limits, &readings, &cwd)
                .err()
                .map(|reason| format!("{reason} (host {host})"))
        })))
    }

    async fn note_host_wait(
        &self,
        goal: &SupervisorGoal,
        host: &str,
        reason: &str,
    ) -> Result<(), SupervisorError> {
        if super::require_holder(&goal.goal_id).is_err() {
            return Ok(());
        }
        if work_apply::load(&self.pool, &goal.goal_id)
            .await?
            .has_block(BlockKind::HostUnreachable)
        {
            return Ok(());
        }
        let command = Command::OpenBlock {
            kind: BlockKind::HostUnreachable,
            reference: None,
            detail: Some(format!(
                "{PAIRED_HOST_UNREACHABLE}: host {host} is unreachable ({reason}); nothing was sent, and the dispatch goes out when the host answers again"
            )),
        };
        tracing::info!(goal_id = %goal.goal_id, host, reason, "a dispatch waits for its paired host");
        work_apply::apply(&self.pool, &self.runtime, &goal.goal_id, vec![command])
            .await
            .map(drop)
            .map_err(store_error)
    }

    /// Goals held `host_unreachable` whose host answers again: the block is closed, and a run
    /// that had started on it is watched again from its own start reading (it settles, or is
    /// reported [`super::receipts::PAIRED_SETTLE_UNOBSERVED`] when the host's observer restarted
    /// meanwhile), never sent again. An unsent goal is runnable once the block is closed.
    /// Returns how many resumed.
    pub async fn resume_paired_hosts(&self) -> usize {
        let rows: Vec<(String, String)> = match sqlx::query_as(
            "SELECT g.goal_id, b.host_id FROM supervisor_goals g
               JOIN supervisor_execution_bindings b ON b.goal_id = g.goal_id
               JOIN work_blocks w ON w.goal_id = g.goal_id
              WHERE w.kind = 'host_unreachable' AND w.ref IS NULL AND w.closed_at_ms IS NULL
              ORDER BY g.updated_at, g.goal_id",
        )
        .fetch_all(&self.pool)
        .await
        {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "goals held for unreachable paired hosts were not read");
                return 0;
            }
        };
        let paired = crate::paired_lane::current();
        let mut resumed = 0;
        for (goal_id, host) in rows {
            if paired.reach(&host).await != HostReach::Reachable {
                continue;
            }
            // Closed only once a send can go out, so the block is not closed and reopened.
            if let Some(gate) = &self.fence {
                if gate.ensure(Some(&host)).await.is_err() {
                    continue;
                }
            }
            match self.resume_goal(&goal_id, &host).await {
                Ok(()) => resumed += 1,
                Err(error) => {
                    tracing::warn!(%goal_id, host, %error, "a goal held for its paired host was not resumed");
                }
            }
        }
        resumed
    }

    async fn resume_goal(&self, goal_id: &str, host: &str) -> Result<(), SupervisorError> {
        let command = Command::CloseBlock {
            kind: BlockKind::HostUnreachable,
            reference: None,
        };
        work_apply::apply(&self.pool, &self.runtime, goal_id, vec![command])
            .await
            .map_err(store_error)?;
        if let Some(dispatch) = self.started_run(goal_id).await? {
            self.watch_again(&dispatch, host).await?;
        }
        tracing::info!(goal_id, host, "a paired host answers again");
        Ok(())
    }

    /// The goal's started dispatch whose run is the binding's live run, if it has one.
    async fn started_run(&self, goal_id: &str) -> Result<Option<Dispatch>, SupervisorError> {
        let sql = format!(
            "SELECT {} FROM supervisor_dispatches d
             JOIN supervisor_execution_bindings b
               ON b.goal_id = d.goal_id AND b.generation = d.generation
             WHERE d.goal_id = ? AND d.state = 'started' AND d.run_id = b.run_id
             ORDER BY d.id DESC LIMIT 1",
            DISPATCH_COLUMNS
                .split(", ")
                .map(|column| format!("d.{}", column.trim()))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let row: Option<DispatchRow> = sqlx::query_as(&sql)
            .bind(goal_id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(super::dispatch_from_row).transpose()
    }

    /// Watches the started run of `dispatch` on the paired host `host` again. Nothing is sent.
    /// `false` when no start receipt of it was kept.
    async fn watch_again(&self, dispatch: &Dispatch, host: &str) -> Result<bool, SupervisorError> {
        // The dispatch names the store's run; observers order by the target's run id.
        let target_run = work_apply::target_run_of(&self.pool, &dispatch.request_id).await?;
        let (Some(run_id), Some(session_id), Some(target_run)) = (
            dispatch.run_id.as_deref(),
            dispatch.provider_session_id.clone(),
            target_run,
        ) else {
            return Ok(false);
        };
        let run = StartReceipt {
            request_id: dispatch.request_id.clone(),
            session_id,
            run_id: target_run,
        };
        let (notice, settle) = oneshot::channel();
        self.own_watch(watch_paired_settle(
            Arc::clone(&self.control),
            host.to_owned(),
            run.clone(),
            self.settle_watch,
            notice,
        ));
        self.watch_settle(dispatch, run_id, host.to_owned(), run, settle);
        Ok(true)
    }

    /// Startup lane reconciliation: finish recorded closes, probe every open lane's session,
    /// fail what is gone or was never kicked off, and only then open admission. A failure
    /// leaves admission closed; the next generation (or this loop's later pass) retries.
    async fn reconcile_lanes_at_start(&self) {
        let probe = crate::lanes::reconcile::AgentControlProbe(Arc::clone(&self.control));
        let stopper = crate::lanes::settle_stop::AgentControlStopper(Arc::clone(&self.control));
        match crate::lanes::reconcile::reconcile_open_lanes(&self.pool, &probe, Some(&stopper))
            .await
        {
            Ok(report) => {
                tracing::info!(
                    resumed = report.resumed,
                    reattached = report.reattached,
                    lost = report.lost,
                    failed = report.failed,
                    parked = report.parked,
                    left = report.left,
                    "open lanes were reconciled before the first drain"
                );
                match crate::lanes::reconcile::build_lead_recovery_summary(&self.pool).await {
                    Ok(summary) => {
                        if let Err(error) = crate::lanes::reconcile::persist_lead_recovery_summary(
                            &self.pool, &summary,
                        )
                        .await
                        {
                            tracing::warn!(%error, "the lead recovery summary was not persisted");
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "the lead recovery summary was not built")
                    }
                }
                if let Some(latch) = crate::lanes::reconcile::startup_latch() {
                    latch.mark_ready();
                }
            }
            Err(error) => tracing::error!(
                %error,
                "open lanes were not reconciled; new work stays blocked"
            ),
        }
    }

    /// Picks up what a crash or a store error left between two commits, and repeats the stops
    /// still asked for. Safe to repeat: every step is refused once it is done.
    pub async fn sweep(&self) {
        if let Err(error) = self.settle_ended_runs().await {
            tracing::error!(%error, "ended runs were not settled");
        }
        if let Err(error) = self.queue.recover().await {
            tracing::error!(%error, "claims and runs left behind were not recovered; nothing is resent");
        }
        self.stop_asked().await;
    }

    /// A claim no task follows: with no record that typing began it was never typed and goes
    /// out again by itself, otherwise it is an unknown send.
    async fn settle_ended_runs(&self) -> Result<(), SupervisorError> {
        let ended: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT r.goal_id, r.run_id, r.state, r.failure FROM supervisor_goal_runs r
               JOIN supervisor_goals g ON g.goal_id = r.goal_id AND g.phase = 'running'
              WHERE r.state IN ('succeeded','failed','stopped') AND instr(r.run_id, 'review:') <> 1
                AND EXISTS(SELECT 1 FROM supervisor_dispatches d
                     WHERE d.run_id = r.run_id AND d.state IN ('claimed','accepted','started'))",
        )
        .fetch_all(&self.pool)
        .await?;
        for (goal_id, run_id, state, failure) in ended {
            let failure = RunFailure {
                code: failure.unwrap_or_default(),
                text: String::new(),
            };
            let outcome = match state.as_str() {
                // The response the run left is kept; this records only that it ended.
                "succeeded" => RunOutcome::Ok {
                    response: super::run_queue::final_response(&self.pool, &goal_id)
                        .await?
                        .unwrap_or_default(),
                    waits: Vec::new(),
                },
                "failed" => RunOutcome::Failed {
                    no_harness_left: false,
                    failure,
                },
                _ => RunOutcome::Interrupted { failure },
            };
            work_apply::end_recorded_run(&self.pool, &self.runtime, &goal_id, &run_id, outcome)
                .await?;
        }
        Ok(())
    }

    async fn stop_asked(&self) {
        let stopped = work_apply::stop_asked(
            &self.pool,
            &self.runtime,
            self.control.as_ref(),
            &self.local_host_id,
            None,
        )
        .await;
        if let Err(error) = stopped {
            tracing::warn!(%error, "asked workers were not stopped; the next sweep repeats it");
        }
    }

    /// One pass over the committed ready intents, oldest first. Safe to run concurrently with
    /// another dispatcher: the claim lets exactly one of them transmit.
    pub async fn drain(&self) -> Vec<DispatchResult> {
        // No new work before startup reconciliation; the hub retries the pass before this loop.
        if !crate::lanes::reconcile::startup_ready() {
            return Vec::new();
        }
        // A stop still owed goes out before anything else does.
        self.stop_asked().await;
        self.resume_paired_hosts().await;
        // "Stop everything" holds every ready intent; an unreadable stop state holds them too.
        match super::owner_commands::is_stopped(&self.pool).await {
            Ok(false) => {}
            Ok(true) => return Vec::new(),
            Err(error) => {
                tracing::warn!(%error, "the owner's stop state was not read; nothing is dispatched");
                return Vec::new();
            }
        }
        let ready = match self.ready_work().await {
            Ok(ready) => ready,
            Err(error) => {
                tracing::warn!(%error, "ready supervisor work was not read");
                return Vec::new();
            }
        };
        // Admission and claims are one at a time, so every limit counts the claims before it;
        // the launches and sends behind the claims then go out side by side.
        let mut results: Vec<Option<DispatchResult>> = Vec::with_capacity(ready.len());
        let mut sends = Vec::new();
        for dispatch in &ready {
            let result = match self.dispatch_one(dispatch).await {
                Ok(Admission::Done(result)) => Some(result),
                Ok(Admission::Send(send)) => {
                    let index = results.len();
                    sends.push(Box::pin(
                        async move { (index, self.send_claimed(*send).await) },
                    ));
                    None
                }
                Err(error) => {
                    tracing::warn!(%error, request_id = %dispatch.request_id, "supervisor dispatch failed");
                    Some(skipped(&dispatch.request_id, error.code()))
                }
            };
            results.push(result);
        }
        for (index, sent) in join_bounded(sends, PANE_SENDS_AT_ONCE).await {
            results[index] = Some(sent.unwrap_or_else(|error| {
                let request_id = &ready[index].request_id;
                tracing::warn!(%error, %request_id, "supervisor dispatch failed");
                skipped(request_id, error.code())
            }));
        }
        results.into_iter().flatten().collect()
    }

    /// The ready dispatch of every goal the store can run now, oldest goal first, and of every
    /// goal only a `capacity` block holds: each pass looks again whether the resource is there.
    async fn ready_work(&self) -> Result<Vec<Dispatch>, SupervisorError> {
        let mut conn = self.pool.acquire().await?;
        let now = chrono::Utc::now().timestamp_millis();
        let mut goals = store::runnable(&mut conn, now).await.map_err(store_error)?;
        let waiting: Vec<String> = sqlx::query_scalar(
            "SELECT g.goal_id FROM supervisor_goals g
              WHERE g.phase = 'queued' AND coalesce(g.retry_not_before_ms, 0) <= ?
                AND EXISTS(SELECT 1 FROM work_blocks b WHERE b.goal_id = g.goal_id
                     AND b.closed_at_ms IS NULL AND b.kind = 'capacity')
                AND NOT EXISTS(SELECT 1 FROM work_blocks b WHERE b.goal_id = g.goal_id
                     AND b.closed_at_ms IS NULL AND b.kind <> 'capacity')
              ORDER BY g.updated_at, g.goal_id",
        )
        .bind(now)
        .fetch_all(&mut *conn)
        .await?;
        goals.extend(waiting);
        let sql = format!(
            "SELECT {DISPATCH_COLUMNS} FROM supervisor_dispatches
              WHERE goal_id = ? AND state = 'ready' ORDER BY id DESC LIMIT 1"
        );
        let mut ready = Vec::new();
        for goal_id in goals.iter().take(DRAIN_LIMIT as usize) {
            let row: Option<DispatchRow> = sqlx::query_as(&sql)
                .bind(goal_id)
                .fetch_optional(&mut *conn)
                .await?;
            if let Some(row) = row {
                ready.push(super::dispatch_from_row(row)?);
            }
        }
        Ok(ready)
    }

    /// Launches and transmits one claimed intent.
    async fn send_claimed(&self, send: ClaimedSend) -> Result<DispatchResult, SupervisorError> {
        let ClaimedSend {
            goal,
            binding,
            claimed,
            attempt,
            unreported,
            _live,
        } = send;
        let request_id = claimed.request_id.as_str();
        // An error after the claim can only happen while nothing was sent, so the claim is
        // given back instead of being left `claimed` until the next restart.
        let result = match self
            .run_claimed(&goal, &binding, &claimed, &attempt, unreported)
            .await
        {
            Ok(result) => Ok(result),
            Err(error) => {
                tracing::warn!(%error, request_id, "supervisor dispatch failed after its claim");
                // Once typing began it may have reached the worker.
                let handed = sqlx::query_scalar::<_, bool>(
                    "SELECT handed_at IS NOT NULL FROM supervisor_goal_runs WHERE run_id = ?",
                )
                .bind(&attempt.run_id)
                .fetch_one(&self.pool)
                .await;
                if matches!(handed, Ok(false)) {
                    self.hold(
                        &claimed,
                        &attempt,
                        BlockKind::SetupMissing,
                        format!("{DISPATCH_FAILED}: {error}; nothing was sent"),
                    )
                    .await
                } else {
                    let code = format!("{DISPATCH_FAILED}: {error}");
                    Ok(self.record_uncertain(&claimed, &attempt, code).await)
                }
            }
        };
        self.runtime.revocations().forget(request_id);
        result
    }

    /// Restart census, once per hub generation after claim recovery: every
    /// started PTY run of a current execution generation whose goal is still open was left by
    /// a predecessor, whose watchers died with it. Nothing is sent and nothing is settled here.
    /// - A run on a paired host is watched again from its start reading
    ///   ([`watch_paired_settle`]): its settle is recorded, and an end that cannot be observed
    ///   (the host's observer restarted, waits keep failing) holds a `running` goal degraded
    ///   with [`super::receipts::PAIRED_SETTLE_UNOBSERVED`]. It is never left unwatched.
    /// - A run on this machine is settled by the hub observer
    ///   ([`super::receipts::record_pty_settle_across_restart`]) while its pane lives. A pane
    ///   that is not a live session of this daemon holds a `running` goal degraded with
    ///   [`PTY_RUN_LOST`]. A census whose session list cannot be read holds nothing: the
    ///   observer still covers a live pane.
    pub async fn census_started_runs(&self) -> usize {
        let sql = format!(
            "SELECT {} FROM supervisor_dispatches d
             JOIN supervisor_execution_bindings b
               ON b.goal_id = d.goal_id AND b.generation = d.generation
             JOIN supervisor_goals g ON g.goal_id = d.goal_id
             WHERE d.state = 'started' AND b.kind = 'pty' AND d.run_id = b.run_id
               AND g.run_state NOT IN ('completed','cancelled')
               -- A run in a pane the queue opened is recovered by the queue itself.
               AND NOT EXISTS(SELECT 1 FROM supervisor_goal_runs r
                     WHERE r.fap_thread = d.provider_session_id
                       AND (r.pane_request IS NOT NULL OR r.pane_guard IS NOT NULL
                            OR r.pane_state IS NULL))
             ORDER BY d.id",
            DISPATCH_COLUMNS
                .split(", ")
                .map(|column| format!("d.{}", column.trim()))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let rows: Vec<DispatchRow> = match sqlx::query_as(&sql).fetch_all(&self.pool).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "started supervisor runs were not read at start; the observer still settles live local panes");
                return 0;
            }
        };
        let mut local_panes: Option<Option<Vec<String>>> = None;
        let mut handled = 0;
        for row in rows {
            let Ok(dispatch) = super::dispatch_from_row(row) else {
                continue;
            };
            let (Some(run_id), Some(session_id)) = (
                dispatch.run_id.clone(),
                dispatch.provider_session_id.clone(),
            ) else {
                continue;
            };
            let Ok(Some(binding)) = execution_binding_of(&self.pool, &dispatch.goal_id).await
            else {
                continue;
            };
            if binding.host_id != self.local_host_id {
                match self.watch_again(&dispatch, &binding.host_id).await {
                    Ok(true) => handled += 1,
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, request_id = %dispatch.request_id, "a paired run is not watched again");
                    }
                }
                continue;
            }
            handled += 1;
            if local_panes.is_none() {
                local_panes = Some(self.local_panes().await);
            }
            let Some(Some(panes)) = &local_panes else {
                continue;
            };
            if panes.iter().any(|pane| pane == &session_id) {
                continue;
            }
            let reason =
                format!("pane {session_id} is not a live session of this daemon after the restart");
            hold_unobserved(
                &self.pool,
                &self.runtime,
                &dispatch.goal_id,
                &run_id,
                PTY_RUN_LOST,
                &reason,
            )
            .await;
        }
        handled
    }

    /// Session ids of this machine's live panes, or `None` when they cannot be read after
    /// [`PANE_LIST_ATTEMPTS`] bounded tries.
    async fn local_panes(&self) -> Option<Vec<String>> {
        let mut backoff = PANE_LIST_BACKOFF;
        for attempt in 1..=PANE_LIST_ATTEMPTS {
            let failure = match self.control.execute(None, AgentOp::List).await {
                Ok(listed) => match listed.get("sessions").and_then(serde_json::Value::as_array) {
                    Some(sessions) => {
                        return Some(
                            sessions
                                .iter()
                                .filter_map(|session| {
                                    session.get("sessionId").and_then(|id| id.as_str())
                                })
                                .map(str::to_owned)
                                .collect(),
                        )
                    }
                    None => "the list reply has no sessions".to_owned(),
                },
                Err(error) => error.to_string(),
            };
            if attempt == PANE_LIST_ATTEMPTS {
                tracing::warn!(
                    %failure,
                    attempt,
                    "local panes were not listed at start; no local run is held"
                );
                break;
            }
            tokio::time::sleep(backoff).await;
            backoff = backoff.saturating_mul(2);
        }
        None
    }

    /// Takes one ready intent as far as its claim.
    async fn dispatch_one(&self, dispatch: &Dispatch) -> Result<Admission, SupervisorError> {
        let done = |result| Ok(Admission::Done(result));
        let request_id = dispatch.request_id.as_str();
        let Some(goal) = goal_of(&self.pool, &dispatch.goal_id).await? else {
            return done(skipped(request_id, "NOT_FOUND"));
        };
        let Some(binding) = execution_binding_of(&self.pool, &goal.goal_id).await? else {
            return done(skipped(request_id, "NOT_FOUND"));
        };
        if let Some((kind, detail)) = self.grant_hold(&goal, &binding).await? {
            return self
                .block(request_id, &goal.goal_id, kind, detail)
                .await
                .map(Admission::Done);
        }
        // A pane a finished run left open may still hold a working agent: a second one is not
        // started beside it.
        if let Some(pane) = self.open_pane(&binding).await? {
            let detail = format!("pane {pane} of a finished run is still open");
            return self
                .block(request_id, &goal.goal_id, BlockKind::OwnerDecision, detail)
                .await
                .map(Admission::Done);
        }
        if self.lane_paused(&goal).await {
            return done(skipped(request_id, LANE_PAUSED));
        }
        // Nothing is claimed for a paired host that is offline: the intent stays ready, the goal
        // says why, and the dispatch goes out on the first pass after the host answers again.
        if binding.kind == ExecutionKind::Pty && binding.host_id != self.local_host_id {
            if let HostReach::Unreachable(reason) =
                crate::paired_lane::current().reach(&binding.host_id).await
            {
                self.note_host_wait(&goal, &binding.host_id, &reason)
                    .await?;
                return done(skipped(request_id, PAIRED_HOST_UNREACHABLE));
            }
        }
        // The target host must hold this holder's fence before anything is claimed for it;
        // until its push succeeds the intent stays ready.
        if let Some(gate) = &self.fence {
            let host = (binding.host_id != self.local_host_id).then_some(binding.host_id.as_str());
            if let Err(why) = gate.ensure(host).await {
                tracing::warn!(request_id, host = %binding.host_id, %why, "the supervisor fence is not on the target host yet; the dispatch waits");
                return done(skipped(request_id, SUPERVISOR_FENCE_PENDING));
            }
        }
        let queue = self
            .queue
            .owns(&binding, &self.local_host_id)
            .await?
            .then_some(&self.queue);
        let launches = queue.is_some() || binding.provider_session_id.is_none();
        // Nothing is claimed while the target host is short of memory or disk: the goal stays
        // ready, says why, and goes out on the first pass after that clears.
        let mut unreported = None;
        if launches {
            match self.resource_wait(&goal, &binding.host_id).await? {
                Ok(None) => {}
                Ok(Some(reason)) => {
                    let code = reason.split(':').next().unwrap_or(RUN_QUEUED).to_owned();
                    self.note_wait(&goal, &code, &reason, queue).await?;
                    // The owner reads why goals wait and how much room they need, once a day per
                    // goal, not only in a log.
                    if code == super::lane_admission::LANE_RESOURCES_LOW {
                        let told = crate::spend_guard::tell_lane_resources(
                            &self.pool,
                            &goal.goal_id,
                            &reason,
                        );
                        if let Err(error) = told.await {
                            tracing::warn!(%error, goal_id = %goal.goal_id, "a goal held for resources was not told to the owner");
                        }
                    }
                    return done(skipped(request_id, &code));
                }
                Err(refusal) => unreported = Some(refusal),
            }
        }
        // A local launch of a build lane waits while this machine already runs its limit of build
        // lanes. The slot is held until the claim moves this goal to `dispatching`, where it is
        // counted.
        let mut _build_slot = None;
        if launches && binding.host_id == self.local_host_id {
            let configured = crate::lanes::guard::GuardThresholds::from_env().build_lanes_max;
            if configured > 0 && self.names_build(&goal, dispatch).await? {
                let cap = crate::lanes::guard::build_lanes_cap(configured).await;
                let slot = crate::lanes::guard::build_launch_slot().await;
                let working =
                    crate::lanes::guard::working_build_lanes(&self.pool, Some(&self.local_host_id))
                        .await
                        .map_err(|error| SupervisorError::Storage(error.to_string()))?;
                if working >= cap {
                    let detail = crate::lanes::guard::build_lanes_full(
                        &goal.lane_key,
                        working,
                        cap,
                        configured,
                    );
                    self.note_wait(&goal, &detail, &detail, queue).await?;
                    return done(skipped(request_id, crate::lanes::guard::BUILD_LANES_FULL));
                }
                _build_slot = Some(slot);
            }
        }
        if let Some(queue) = queue {
            let result = match queue.admit(&goal, dispatch).await {
                Ok(RunAdmission::Admitted(run)) => {
                    crate::lanes::guard::set_queued_reason(&self.pool, &goal.lane_key, None)
                        .await
                        .map_err(|error| SupervisorError::Storage(error.to_string()))?;
                    let run_id = run.run_id().to_owned();
                    self.own_watch(queue.clone().execute(*run));
                    Ok(DispatchResult::Launched {
                        request_id: request_id.to_owned(),
                        run_id,
                    })
                }
                Ok(RunAdmission::Waiting(reason)) => {
                    self.note_wait(&goal, &reason, &reason, Some(queue)).await?;
                    Ok(skipped(request_id, RUN_QUEUED))
                }
                Err(SupervisorError::Sql(error)) => Err(SupervisorError::Sql(error)),
                Err(error) => Ok(skipped(request_id, error.code())),
            };
            return result.map(Admission::Done);
        }
        let run_id = format!("run-{}", uuid::Uuid::new_v4().simple());
        let chosen: Option<(String, String)> = sqlx::query_as(
            "SELECT harness_id, account_id FROM supervisor_goal_runs
              WHERE goal_id = ? AND state = 'queued' AND instr(run_id, 'review:') <> 1",
        )
        .bind(&goal.goal_id)
        .fetch_optional(&self.pool)
        .await?;
        let (harness_id, account_id) = chosen.unwrap_or_default();
        let live = self.queue.live.enter(&run_id);
        let command = Command::Claim {
            run_id: run_id.clone(),
            harness_id,
            account_id,
        };
        let commands = work_apply::claiming(&self.pool, &goal.goal_id, command).await?;
        let applied = match work_apply::apply(&self.pool, &self.runtime, &goal.goal_id, commands)
            .await
        {
            Ok(applied) => applied,
            Err(store::StoreError::Refused(refusal)) => {
                tracing::debug!(%refusal, request_id, "the dispatch was not claimed");
                return done(skipped(request_id, "NOT_CLAIMABLE"));
            }
            Err(error) => return Err(store_error(error)),
        };
        // The claim counts this goal now.
        drop(_build_slot);
        crate::lanes::guard::set_queued_reason(&self.pool, &goal.lane_key, None)
            .await
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        let Some(attempt) = applied.goals.first().and_then(|work| {
            work.attempt().map(|dispatch| Attempt {
                request: dispatch.request,
                generation: dispatch.generation,
                run_id,
            })
        }) else {
            return done(skipped(request_id, "NOT_CLAIMABLE"));
        };

        // `binding` was read before the claim, which forgets the pane of an earlier run.
        Ok(Admission::Send(Box::new(ClaimedSend {
            goal,
            binding,
            claimed: dispatch.clone(),
            attempt,
            unreported,
            _live: live,
        })))
    }

    /// An open pane of a finished run other than the one this send goes to.
    async fn open_pane(
        &self,
        binding: &ExecutionBinding,
    ) -> Result<Option<String>, SupervisorError> {
        Ok(sqlx::query_scalar(
            "SELECT fap_thread FROM supervisor_goal_runs
              WHERE goal_id = ? AND pane_state = 'open' AND state NOT IN ('queued','running')
                AND fap_thread IS NOT NULL AND fap_thread IS NOT ?
              LIMIT 1",
        )
        .bind(&binding.goal_id)
        .bind(&binding.provider_session_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Holds an unclaimed goal with a block; nothing was claimed or sent.
    async fn block(
        &self,
        request_id: &str,
        goal_id: &str,
        kind: BlockKind,
        detail: String,
    ) -> Result<DispatchResult, SupervisorError> {
        tracing::warn!(request_id, goal_id, %detail, "the supervisor dispatch is held");
        let command = Command::OpenBlock {
            kind,
            reference: None,
            detail: Some(detail.clone()),
        };
        match work_apply::apply(&self.pool, &self.runtime, goal_id, vec![command]).await {
            Ok(_) => self.held(request_id, goal_id, detail).await,
            Err(store::StoreError::Refused(refusal)) => {
                tracing::debug!(%refusal, request_id, "the goal moved before it was held");
                Ok(skipped(request_id, "NOT_CLAIMABLE"))
            }
            Err(error) => Err(store_error(error)),
        }
    }

    async fn held(
        &self,
        request_id: &str,
        goal_id: &str,
        detail: String,
    ) -> Result<DispatchResult, SupervisorError> {
        let Some(goal) = goal_of(&self.pool, goal_id).await? else {
            return Ok(skipped(request_id, "NOT_FOUND"));
        };
        Ok(DispatchResult::Held {
            request_id: request_id.to_owned(),
            state: goal.run_state,
            detail,
        })
    }

    /// Gives back a claim nothing was typed for and holds the goal with a block. A release by
    /// this hub is not a refusal of the target, so it is not counted.
    async fn hold(
        &self,
        claimed: &Dispatch,
        attempt: &Attempt,
        kind: BlockKind,
        detail: String,
    ) -> Result<DispatchResult, SupervisorError> {
        tracing::warn!(request_id = %claimed.request_id, %detail, "the supervisor dispatch is held");
        let then = Command::OpenBlock {
            kind,
            reference: None,
            detail: Some(detail.clone()),
        };
        self.give_back(claimed, attempt, NotSentReason::Held, Some(then), detail)
            .await
    }

    /// `NotSent`, then `then`. A claim the store no longer holds (a cancel or correction took
    /// it) is left as it is.
    async fn give_back(
        &self,
        claimed: &Dispatch,
        attempt: &Attempt,
        reason: NotSentReason,
        then: Option<Command>,
        detail: String,
    ) -> Result<DispatchResult, SupervisorError> {
        let request_id = claimed.request_id.as_str();
        match work_apply::not_sent(
            &self.pool,
            &self.runtime,
            &claimed.goal_id,
            attempt,
            reason,
            then,
            (detail == work_apply::CLAIM_EXPIRED).then_some(work_apply::CLAIM_EXPIRED),
        )
        .await
        {
            Ok(_) => self.held(request_id, &claimed.goal_id, detail).await,
            Err(store::StoreError::Refused(refusal)) => Ok(DispatchResult::Released {
                request_id: request_id.to_owned(),
                code: "SUPERSEDED".to_owned(),
                why: refusal.to_string(),
            }),
            Err(error) => Err(store_error(error)),
        }
    }

    /// `Some` when the claim may no longer be typed: the store took it back, the goal moved
    /// or this hub revoked it. `None` has recorded that typing begins.
    async fn claim_gone(
        &self,
        claimed: &Dispatch,
        attempt: &Attempt,
    ) -> Result<Option<DispatchResult>, SupervisorError> {
        let request_id = claimed.request_id.as_str();
        let why = if self
            .runtime
            .revocations()
            .check_before_typing(request_id)
            .is_err()
        {
            Some((
                NotSentReason::Revoked,
                "an owner hold or correction revoked it".to_owned(),
            ))
        } else if !crate::holder::is_holder_now() {
            Some((NotSentReason::LeaseLost, SUPERVISOR_NOT_HOLDER.to_owned()))
        } else {
            // The check and the record that typing begins commit together.
            let mut tx = self.pool.begin_write().await?;
            let expired = work_apply::claim_expired(&mut tx, request_id).await?;
            match claim_moved(&mut tx, request_id).await {
                Ok(_) if expired => Some((
                    NotSentReason::LeaseLost,
                    work_apply::CLAIM_EXPIRED.to_owned(),
                )),
                Ok((_, _, None)) => {
                    let now = crate::storage::now_rfc3339();
                    pane::record_handed(&mut tx, &attempt.run_id, &now)
                        .await
                        .map_err(store_error)?;
                    tx.commit().await?;
                    None
                }
                Ok((_, _, Some(why))) => Some((NotSentReason::LeaseLost, why)),
                Err(SupervisorError::Sql(error)) => return Err(SupervisorError::Sql(error)),
                Err(error) => Some((NotSentReason::LeaseLost, error.to_string())),
            }
        };
        let Some((reason, why)) = why else {
            return Ok(None);
        };
        self.give_back(claimed, attempt, reason, None, why.clone())
            .await?;
        Ok(Some(DispatchResult::Released {
            request_id: request_id.to_owned(),
            code: "SUPERSEDED".to_owned(),
            why,
        }))
    }

    /// The owner paused the lane after the claim: nothing is typed and the goal is paused.
    async fn pause_claimed(
        &self,
        goal: &SupervisorGoal,
        claimed: &Dispatch,
        attempt: &Attempt,
    ) -> Result<DispatchResult, SupervisorError> {
        let detail = format!("{LANE_PAUSED}: the owner paused lane {}", goal.lane_key);
        let work = work_apply::load(&self.pool, &goal.goal_id).await?;
        // The lane's pause may already be the goal's own: pausing twice is refused, and the
        // refusal would take the give-back with it.
        let then = (!work.has_pause()).then_some(Command::Pause {
            revision: work.revision,
        });
        self.give_back(claimed, attempt, NotSentReason::Held, then, detail)
            .await
    }

    /// Launch, re-check, confirm and transmit for a claimed intent. Returns `Err` only while
    /// nothing was sent: before the transmit, or from the hold after a transport reported it
    /// sent or typed nothing.
    async fn run_claimed(
        &self,
        goal: &SupervisorGoal,
        binding: &ExecutionBinding,
        claimed: &Dispatch,
        attempt: &Attempt,
        unreported: Option<HostRefusal>,
    ) -> Result<DispatchResult, SupervisorError> {
        let request_id = claimed.request_id.as_str();
        let session = match binding.provider_session_id.clone() {
            Some(session) => {
                self.record_pane(claimed, attempt, &session).await?;
                session
            }
            None => match self
                .launch(goal, binding, claimed, attempt, unreported)
                .await?
            {
                Launch::Session(session) => session,
                Launch::Held(result) => return Ok(result),
            },
        };
        if self.lane_paused(goal).await {
            return self.pause_claimed(goal, claimed, attempt).await;
        }
        let Some(binding) = execution_binding_of(&self.pool, &goal.goal_id).await? else {
            return self
                .hold(
                    claimed,
                    attempt,
                    BlockKind::SetupMissing,
                    "the execution binding disappeared".into(),
                )
                .await;
        };
        if let Some((kind, detail)) = self.grant_hold(goal, &binding).await? {
            return self.hold(claimed, attempt, kind, detail).await;
        }
        // [`Self::grant_hold`] holds every binding that is not a terminal agent.
        let transport = Arc::clone(&self.pty);
        // After the launch, which records the lane's worktree.
        let text =
            super::admission::for_send(&self.pool, &goal.lane_key, &claimed.instruction).await?;
        // The last check; the transmit follows with no other await in between.
        let host = (binding.host_id != self.local_host_id).then_some(binding.host_id.as_str());
        let send = WorkerSend {
            host_id: host.map(str::to_owned),
            session_id: session,
            text,
            request_id: request_id.to_owned(),
        };
        let (settle_tx, settle_rx) = oneshot::channel();
        if let Some(released) = self.claim_gone(claimed, attempt).await? {
            return Ok(released);
        }
        let delivery = transport.deliver(&send, settle_tx).await;
        // A lane pause that landed while the transport waited for the pane revoked this request
        // in the typing fence, and the transport refused it before the first byte.
        if matches!(delivery, Delivery::Refused { .. }) && self.lane_paused(goal).await {
            return self.pause_claimed(goal, claimed, attempt).await;
        }
        self.settle_transmission(goal, claimed, attempt, &send, delivery, settle_rx)
            .await
    }

    /// Records the pane this claim is about to type into, on the goal and on its run.
    async fn record_pane(
        &self,
        claimed: &Dispatch,
        attempt: &Attempt,
        session: &str,
    ) -> Result<(), SupervisorError> {
        let mut tx = self.pool.begin_write().await?;
        let opened = pane::Pane {
            session,
            guard: None,
            conversation: None,
        };
        pane::record_pane(&mut tx, &attempt.run_id, opened)
            .await
            .map_err(store_error)?;
        attach_session_in(
            &mut tx,
            &claimed.goal_id,
            i64::try_from(attempt.generation).unwrap_or(i64::MAX),
            session,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Why the goal must not dispatch now, checked against durable state: the worker kind and
    /// host this dispatcher can serve, the owner's identity, the persisted operation grant,
    /// the project's host mapping, the goal mode (only `full` continues without the owner) and
    /// the turn budget.
    async fn grant_hold(
        &self,
        goal: &SupervisorGoal,
        binding: &ExecutionBinding,
    ) -> Result<Option<(BlockKind, String)>, SupervisorError> {
        if binding.kind == ExecutionKind::Mhc {
            return Ok(Some((
                BlockKind::SetupMissing,
                format!("{MHC_WORKER_UNAVAILABLE}: no transport serves a native worker session"),
            )));
        }
        let owner = identity_of(&self.pool, &goal.owner_principal).await?;
        if owner.is_none_or(|identity| identity.supervisor_id != goal.supervisor_id) {
            return Ok(Some((
                BlockKind::GrantMissing,
                format!(
                    "{GRANT_REVOKED}: {} no longer owns this supervisor",
                    goal.owner_principal
                ),
            )));
        }
        // The worker instruction names the grant persisted at admission; without a readable
        // grant nothing is dispatched.
        match goal_grant(&self.pool, &goal.goal_id).await {
            Ok(_) => {}
            Err(SupervisorError::Sql(error)) => return Err(SupervisorError::Sql(error)),
            Err(error) => {
                return Ok(Some((
                    BlockKind::GrantMissing,
                    format!("{GRANT_REVOKED}: {error}"),
                )))
            }
        }
        let mapped: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_project_hosts
             WHERE project_id = ? AND host_id = ?)",
        )
        .bind(&goal.project_id)
        .bind(&binding.host_id)
        .fetch_one(&self.pool)
        .await?;
        if !mapped {
            return Ok(Some((
                BlockKind::GrantMissing,
                format!(
                    "{GRANT_REVOKED}: project {} is no longer mapped on host {}",
                    goal.project_id, binding.host_id
                ),
            )));
        }
        let contract: Option<(String, i64, i64)> =
            sqlx::query_as("SELECT mode, turn_limit, turns_used FROM lane_goal WHERE lane_key = ?")
                .bind(&goal.lane_key)
                .fetch_optional(&self.pool)
                .await?;
        let Some((mode, turn_limit, turns_used)) = contract else {
            return Ok(Some((
                BlockKind::GrantMissing,
                format!(
                    "{OWNER_APPROVAL_REQUIRED}: lane {} has no goal contract",
                    goal.lane_key
                ),
            )));
        };
        if mode != GoalMode::Full.as_str() {
            return Ok(Some((
                BlockKind::GrantMissing,
                format!(
                    "{OWNER_APPROVAL_REQUIRED}: a {mode} goal is not dispatched without the owner"
                ),
            )));
        }
        // The first dispatch consumes no turn; each corrective run counts its turn when it is
        // enqueued ([`super::completion`]), so a dispatch goes out while the count is within
        // the limit. A count past it was spent elsewhere and holds.
        if turns_used > turn_limit {
            return Ok(Some((
                BlockKind::LimitReached,
                // Rework may count past the budget; the owner is shown the budget as spent.
                format!("{TURN_LIMIT}: {turn_limit} of {turn_limit} turns are used"),
            )));
        }
        Ok(None)
    }

    /// A person's lane pause gates unsent work. Unreadable counts as paused.
    async fn lane_paused(&self, goal: &SupervisorGoal) -> bool {
        match crate::lanes::pause::is_paused(&self.pool, &goal.lane_key).await {
            Ok(paused) => paused,
            Err(error) => {
                tracing::warn!(%error, lane = %goal.lane_key, "lane pause was not read; not dispatching");
                true
            }
        }
    }

    /// Launches the worker pane of an unbound goal on its paired host ([`Self::launch_remote`])
    /// and binds it to the current generation. A local terminal goal never comes here: the run
    /// queue runs it.
    async fn launch(
        &self,
        goal: &SupervisorGoal,
        binding: &ExecutionBinding,
        claimed: &Dispatch,
        attempt: &Attempt,
        unreported: Option<HostRefusal>,
    ) -> Result<Launch, SupervisorError> {
        let cwd: Option<String> = sqlx::query_scalar("SELECT cwd FROM lanes WHERE key = ?")
            .bind(&goal.lane_key)
            .fetch_optional(&self.pool)
            .await?;
        let Some(cwd) = cwd else {
            let detail = format!("{LAUNCH_FAILED}: lane {} is missing", goal.lane_key);
            return Ok(Launch::Held(
                self.hold(claimed, attempt, BlockKind::SetupMissing, detail)
                    .await?,
            ));
        };
        if binding.host_id != self.local_host_id {
            return self
                .launch_remote(goal, claimed, attempt, &binding.host_id, cwd, unreported)
                .await;
        }
        // Every local terminal worker runs in the run queue (`dispatch_one`); what reaches here is
        // a kind no worker on this machine serves, held before anything is launched.
        let (kind, detail) = match self.grant_hold(goal, binding).await? {
            Some(hold) => hold,
            None => (
                BlockKind::SetupMissing,
                format!(
                    "{LAUNCH_FAILED}: no worker on this machine runs a {} goal",
                    binding.kind.as_str()
                ),
            ),
        };
        Ok(Launch::Held(
            self.hold(claimed, attempt, kind, detail).await?,
        ))
    }

    /// [`Self::launch`] on paired host `host`, with the same guarantees as on this machine, each
    /// decided from that host's own facts ([`crate::paired_lane`]): the lane's worktree created by the host from its checkout (`cwd`, a host
    /// path) and recorded as the hub's, and an agent pane the host launches there with the lane
    /// context (pinned model, auto-trust only for that hub-created worktree of a project the owner
    /// registered on that host). A host that cannot do a step refuses it, and the goal is held
    /// with [`REMOTE_LAUNCH_UNAVAILABLE`] and the host's reason; an unreachable host holds it
    /// [`crate::paired_lane::PAIRED_HOST_UNREACHABLE`] until it returns. Nothing is sent either way.
    async fn launch_remote(
        &self,
        goal: &SupervisorGoal,
        claimed: &Dispatch,
        attempt: &Attempt,
        host: &str,
        cwd: String,
        unreported: Option<HostRefusal>,
    ) -> Result<Launch, SupervisorError> {
        let paired = crate::paired_lane::current();
        let refused = |step: &str, refusal: HostRefusal| {
            let code = if refusal.code == PAIRED_HOST_UNREACHABLE {
                PAIRED_HOST_UNREACHABLE
            } else {
                REMOTE_LAUNCH_UNAVAILABLE
            };
            format!(
                "{code}: host {host} did not {step} for lane {}: {refusal}",
                goal.lane_key
            )
        };
        let held_as = |detail: &str| {
            if detail.starts_with(PAIRED_HOST_UNREACHABLE) {
                BlockKind::HostUnreachable
            } else {
                BlockKind::SetupMissing
            }
        };
        if let Some(refusal) = unreported {
            let detail = refused("report its resources", refusal);
            return Ok(Launch::Held(
                self.hold(claimed, attempt, held_as(&detail), detail)
                    .await?,
            ));
        }
        let live_checkout = super::system_work::is_cron_goal(&self.pool, &goal.goal_id).await?;
        let existing = crate::lanes::worktree::remote_tree(&self.pool, &goal.lane_key, host)
            .await
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        let cwd = match existing {
            Some(tree) => tree,
            None if live_checkout => cwd,
            None => match paired.create_worktree(host, &cwd, &goal.lane_key).await {
                Ok(tree) => crate::lanes::worktree::record_remote(
                    &self.pool,
                    &goal.lane_key,
                    host,
                    &tree,
                    &cwd,
                )
                .await
                .map_err(|error| SupervisorError::Storage(error.to_string()))?,
                Err(refusal) => {
                    let detail = refused("create the lane worktree", refusal);
                    return Ok(Launch::Held(
                        self.hold(claimed, attempt, held_as(&detail), detail)
                            .await?,
                    ));
                }
            },
        };
        crate::lanes::state::set_host(&self.pool, &goal.lane_key, host)
            .await
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        let lane = super::lane_launch::context(&self.pool, goal, host, &cwd).await?;
        // On record first: a hub that dies around the launch asks the owner, as the pane may exist.
        let launch = pane::Launch {
            launch: &attempt.run_id,
            request: None,
            cwd: None,
        };
        let mut conn = self.pool.acquire().await?;
        pane::record_launch(&mut conn, &attempt.run_id, launch)
            .await
            .map_err(store_error)?;
        drop(conn);
        match paired.launch_agent_pane(host, &cwd, &lane).await {
            Ok(launched) => self.bind_launched(goal, claimed, attempt, launched).await,
            Err(refusal) => {
                let detail = refused("launch a lane agent", refusal);
                Ok(Launch::Held(
                    self.hold(claimed, attempt, held_as(&detail), detail)
                        .await?,
                ))
            }
        }
    }

    /// Binds a launched lane pane to the claimed generation; a pane launched with a hold reason
    /// is bound but held for the owner before anything is typed into it.
    async fn bind_launched(
        &self,
        goal: &SupervisorGoal,
        claimed: &Dispatch,
        attempt: &Attempt,
        launched: crate::agent_control::LaunchedAgent,
    ) -> Result<Launch, SupervisorError> {
        let (session, hold) = (launched.session_id, launched.hold);
        match self.record_pane(claimed, attempt, &session).await {
            Ok(()) => match hold {
                None => Ok(Launch::Session(session)),
                // The pane is bound, so a resume sends to it instead of launching another, but
                // nothing is sent until the owner looks: its trust dialog or model did not
                // check out.
                Some(reason) => {
                    tracing::warn!(session_id = %session, goal_id = %goal.goal_id, %reason, "a launched lane pane is held before its brief");
                    let detail = format!(
                        "{LANE_LAUNCH_HELD}: {reason}; nothing was typed into pane {session}"
                    );
                    Ok(Launch::Held(
                        self.hold(claimed, attempt, BlockKind::OwnerDecision, detail)
                            .await?,
                    ))
                }
            },
            // The pane is open and nothing records it: a retry would launch a second one.
            Err(error) => {
                tracing::warn!(%error, session_id = %session, goal_id = %goal.goal_id, "a launched pane was not bound to the goal and is left unused");
                let detail = format!(
                    "{LAUNCH_FAILED}: pane {session} was not bound and may still run: {error}"
                );
                Ok(Launch::Held(
                    self.hold(claimed, attempt, BlockKind::OwnerDecision, detail)
                        .await?,
                ))
            }
        }
    }

    /// Writes what the transmission produced.
    ///
    /// - Nothing sent ([`Delivery::Unsupported`]) holds the goal `setup_missing`.
    /// - A refused fence or a lost lease gives the claim back uncounted; a refused fence also
    ///   stands the hub down.
    /// - A refusal of a request this hub revoked is `Revoked`; a busy pane is counted and
    ///   resent; any other refusal is counted and waits for the owner.
    /// - A start receipt naming this request and pane is `Started`. Anything else may have
    ///   been typed: `SendUnknown`, which is never resent.
    ///
    /// Returns `Err` only while nothing was sent.
    async fn settle_transmission(
        &self,
        goal: &SupervisorGoal,
        sent: &Dispatch,
        attempt: &Attempt,
        send: &WorkerSend,
        delivery: Delivery,
        settle: oneshot::Receiver<SettleReport>,
    ) -> Result<DispatchResult, SupervisorError> {
        let host = send
            .host_id
            .as_deref()
            .unwrap_or(self.local_host_id.as_str());
        let request_id = sent.request_id.as_str();
        let released = |code: &str, why: &str| DispatchResult::Released {
            request_id: request_id.to_owned(),
            code: code.to_owned(),
            why: why.to_owned(),
        };
        match delivery {
            Delivery::Unsupported { code } => {
                let detail = format!(
                    "{code}: the worker on host {host} cannot report which run {request_id} started; nothing was sent"
                );
                self.hold(sent, attempt, BlockKind::SetupMissing, detail)
                    .await
            }
            Delivery::Refused { code }
                if code == STALE_SUPERVISOR_FENCE || code == SUPERVISOR_NOT_HOLDER =>
            {
                let why = code.to_string();
                self.give_back(sent, attempt, NotSentReason::LeaseLost, None, why.clone())
                    .await?;
                // Another machine holds the lease, so this hub stands down.
                if code == STALE_SUPERVISOR_FENCE {
                    if let Some(gate) = &self.fence {
                        gate.stand_down();
                    }
                }
                Ok(released(&why, "nothing was typed; the lease is not held"))
            }
            Delivery::Refused { code }
                if self
                    .runtime
                    .revocations()
                    .check_before_typing(request_id)
                    .is_err() =>
            {
                let why = code.describe();
                self.give_back(sent, attempt, NotSentReason::Revoked, None, why.clone())
                    .await?;
                Ok(released("SUPERSEDED", &why))
            }
            Delivery::Refused { code } => {
                // The target's own reason rides with the code, so the hold says why the pane
                // refused (a bare CONTROL_CONFLICT never did).
                let reason = code.describe();
                tracing::warn!(request_id, goal_id = %sent.goal_id, %reason, "the target refused the dispatch");
                let mut detail =
                    format!("{SEND_REFUSED}: {reason}; nothing was typed for {request_id}");
                // Only a busy pane is tried again, so only it counts towards the limit.
                let (why, then) = if code == BUSY_PANE_REFUSAL {
                    let mut conn = self.pool.acquire().await?;
                    let work = super::settlement::load_work(&mut conn, &sent.goal_id).await?;
                    drop(conn);
                    let refusal = work.refusals.saturating_add(1);
                    let last = (refusal > work.max_send_refusals).then(|| {
                        detail = format!(
                            "{SEND_REFUSED}: {reason}; refusal {refusal}, all {} automatic resends are used; nothing was typed for {request_id}",
                            work.max_send_refusals
                        );
                        Command::OpenBlock {
                            kind: BlockKind::RunFailed,
                            reference: None,
                            detail: Some(detail.clone()),
                        }
                    });
                    (NotSentReason::Refused, last)
                } else {
                    let decision = Command::OpenBlock {
                        kind: BlockKind::OwnerDecision,
                        reference: None,
                        detail: Some(detail.clone()),
                    };
                    (NotSentReason::Held, Some(decision))
                };
                let held = self.give_back(sent, attempt, why, then, detail).await?;
                Ok(match held {
                    DispatchResult::Held {
                        state: RunState::Ready,
                        detail,
                        ..
                    } => released(SEND_REFUSED_RETRY, &detail),
                    other => other,
                })
            }
            Delivery::Started(receipt) if receipt.names(send) => {
                match work_apply::started(
                    &self.pool,
                    &self.runtime,
                    &sent.goal_id,
                    attempt,
                    (&receipt.run_id, &receipt.session_id),
                )
                .await
                {
                    Ok(_) => self.stop_asked().await,
                    Err(error) => {
                        tracing::warn!(%error, request_id, run_id = %receipt.run_id, "a causal start was not recorded");
                        return Ok(self
                            .record_uncertain(sent, attempt, START_NOT_RECORDED.to_owned())
                            .await);
                    }
                }
                record_dispatch_turn(&self.pool, &goal.lane_key, sent).await;
                if send.host_id.is_none() {
                    self.settle_if_idle_seen(&receipt).await;
                }
                self.watch_settle(sent, &attempt.run_id, host.to_owned(), receipt, settle);
                Ok(DispatchResult::Transmitted {
                    request_id: request_id.to_owned(),
                    outcome: SendOutcome::Started,
                })
            }
            Delivery::Started(receipt) => {
                tracing::warn!(
                    request_id,
                    receipt_request = %receipt.request_id,
                    receipt_session = %receipt.session_id,
                    "a start receipt named another request or session; the run is not started"
                );
                Ok(self
                    .record_uncertain(sent, attempt, RECEIPT_MISMATCH.to_owned())
                    .await)
            }
            Delivery::Uncertain { accepted, code } => {
                if accepted {
                    // Shown to the owner only; no decision reads it.
                    let noted = sqlx::query(
                        "UPDATE supervisor_dispatches SET accepted_at = ? WHERE request_id = ?",
                    )
                    .bind(chrono::Utc::now().to_rfc3339())
                    .bind(request_id)
                    .execute(&self.pool)
                    .await;
                    // The text was typed: no failure from here on may give the claim back.
                    if let Err(error) = noted {
                        tracing::warn!(%error, request_id, "the acceptance of a send was not noted");
                    }
                }
                Ok(self.record_uncertain(sent, attempt, code).await)
            }
        }
    }

    /// Settles a local PTY run whose ending idle reading the hub observer saw before this
    /// start was committed: the observer found no started run then and publishes no second
    /// reading of an unchanged pane.
    async fn settle_if_idle_seen(&self, receipt: &StartReceipt) {
        let Some((instance, sequence)) = self.idle.idle_after(&receipt.session_id, &receipt.run_id)
        else {
            return;
        };
        match record_pty_settle(
            &self.pool,
            &self.runtime,
            &self.local_host_id,
            &receipt.session_id,
            &instance,
            sequence,
        )
        .await
        {
            Ok(PtySettle::Settled(dispatch)) => {
                if let Some(probe) = &self.settled {
                    let _ = probe.send(dispatch.request_id);
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, run_id = %receipt.run_id, "an already observed settle was not recorded");
            }
        }
    }

    /// No start can be attributed to this dispatch, so it may have been typed. Never resent.
    async fn record_uncertain(
        &self,
        sent: &Dispatch,
        attempt: &Attempt,
        code: String,
    ) -> DispatchResult {
        let command = Command::SendUnknown {
            attempt: attempt.clone(),
            code: code.clone(),
        };
        match work_apply::apply(&self.pool, &self.runtime, &sent.goal_id, vec![command]).await {
            Ok(_) => self.stop_asked().await,
            Err(error) => {
                tracing::warn!(%error, request_id = %sent.request_id, "the unknown send was not recorded");
            }
        }
        DispatchResult::Transmitted {
            request_id: sent.request_id.clone(),
            outcome: SendOutcome::Uncertain { code },
        }
    }

    /// Runs `watch` as a child of this dispatcher, reaping the watches that already ended.
    fn own_watch(&self, watch: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut watches = self
            .watches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while watches.try_join_next().is_some() {}
        watches.spawn(crate::running_bot::carry(watch));
    }

    /// Records the settle a transport reports for the run it started. A notice naming any
    /// other run is ignored; a transport that leaves the end to another observer drops the
    /// notice unsent. A run whose end can no longer be observed holds its goal degraded with
    /// the transport's code, instead of leaving it `running` unseen.
    fn watch_settle(
        &self,
        sent: &Dispatch,
        run_id: &str,
        host: String,
        started: StartReceipt,
        settle: oneshot::Receiver<SettleReport>,
    ) {
        let pool = self.pool.clone();
        let request_id = sent.request_id.clone();
        let goal_id = sent.goal_id.clone();
        let run_id = run_id.to_owned();
        let probe = self.settled.clone();
        let runtime = Arc::clone(&self.runtime);
        let paired = (host != self.local_host_id).then(crate::paired_lane::current);
        self.own_watch(async move {
            let Ok(report) = settle.await else {
                return;
            };
            let ended = match report {
                SettleReport::Settled(ended) => ended,
                SettleReport::Unobserved { run, code, reason } => {
                    if run != started {
                        tracing::warn!(request_id = %request_id, run_id = %run.run_id, "an unobserved settle named another run; it was ignored");
                        return;
                    }
                    // A run whose host went offline is held for the host, and watched again
                    // when it returns ([`Dispatcher::resume_paired_hosts`]).
                    let (code, reason) = match &paired {
                        Some(paired) => match paired.reach(&host).await {
                            HostReach::Unreachable(why) => (
                                PAIRED_HOST_UNREACHABLE.to_owned(),
                                format!("{reason}; host {host} is unreachable ({why}), its run is watched again when it returns"),
                            ),
                            _ => (code, reason),
                        },
                        None => (code, reason),
                    };
                    hold_unobserved(&pool, &runtime, &goal_id, &run_id, &code, &reason).await;
                    if let Some(probe) = probe {
                        let _ = probe.send(request_id);
                    }
                    return;
                }
            };
            if ended != started {
                tracing::warn!(request_id = %request_id, run_id = %ended.run_id, "a settle named another run; it was ignored");
                return;
            }
            match work_apply::end_run(&pool, &runtime, &goal_id, &run_id, settled_outcome(), None).await {
                Ok(_) => {
                    if let Some(probe) = probe {
                        let _ = probe.send(request_id);
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, request_id = %request_id, "the settled run was not recorded");
                }
            }
        });
    }
}

/// Records the turn a started dispatch opened, once.
pub(super) async fn record_dispatch_turn(pool: &SqlitePool, lane_key: &str, sent: &Dispatch) {
    let Some(origin) = crate::goals::turns::origin_for_request_id(Some(&sent.request_id)) else {
        return;
    };
    if let Err(error) =
        crate::goals::turns::record_turn(pool, lane_key, origin, Some(&sent.instruction), None)
            .await
    {
        tracing::warn!(%error, request_id = %sent.request_id, "the dispatch turn was not recorded");
    }
}

/// Holds the goal of a run whose end can no longer be observed: `host_unreachable` while its
/// host is away, otherwise the run ends unknown and the owner decides.
async fn hold_unobserved(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    run_id: &str,
    code: &str,
    reason: &str,
) {
    tracing::warn!(
        goal_id,
        run_id,
        code,
        reason,
        "a run can no longer be observed"
    );
    let held = if code == PAIRED_HOST_UNREACHABLE {
        work_apply::hold_unreachable(pool, rt, goal_id, run_id).await
    } else {
        let outcome = RunOutcome::Unknown {
            code: code.to_owned(),
        };
        work_apply::end_run(pool, rt, goal_id, run_id, outcome, None)
            .await
            .map(|_| ())
    };
    if let Err(error) = held {
        tracing::warn!(%error, goal_id, "the goal of an unobserved run was not held");
    }
}
