//! The supervisor's initial dispatcher. It runs only inside the daemon's hub, where the
//! observer that confirms a turn start lives. The `ferryx-cli mcp` process admits work but
//! never transmits.
//!
//! With a [`RunQueue`] wired, a local worker runs on a registered harness through
//! [`super::orchestration::AgentHost`] ([`super::run_queue`]) instead of a launched pane; the
//! pane path below serves paired hosts, panes the owner bound, and hubs without an agent host.
//! A goal short of a slot, memory or disk stays `ready` with the reason and is offered again.
//!
//! It acts only on committed ready intents ([`ready_dispatches`]). For each one it:
//! 1. checks the grant before claiming;
//! 2. claims the intent transactionally ([`claim_dispatch`]);
//! 3. launches and attaches the worker pane ([`attach_session`], never `lanes.omo_thread_id`).
//!    Like the legacy lane runner, a lane at a repository root first gets a task-owned
//!    worktree ([`crate::lanes::worktree::create`], off with `OMON_LANE_AUTO_WORKTREE=0`), so
//!    goals on one project never share the owner's checkout;
//! 4. re-checks the grant;
//! 5. confirms the claim ([`confirm_claim_before_transmit`]) exactly once and transmits the
//!    stable request id once, immediately after `Ok`, with no other await in between;
//! 6. records each receipt as a separate fact ([`super::receipts`]): accepted when the target
//!    took the bytes, started only from a target-side receipt naming this request id and the
//!    bound session, settled when the transport reports that run's end, uncertain otherwise.
//!    Acceptance alone, or activity of another session or request, never starts a run.
//!    Accepted, started and the goal's move to `running` commit in one transaction
//!    ([`super::record_start`]); if that fails, the dispatch is held `delivery_uncertain`
//!    ([`START_NOT_RECORDED`]). Right after the commit a local PTY run is settled from the
//!    observer's [`IdleLedger`] when its ending idle reading already arrived.
//!
//! Every claim gets exactly one confirm call. On a hold before transmission, that call
//! releases the claim. Otherwise it is the final check before the transmit, and nothing
//! confirms again after the transmit, except when the transport proves nothing left this hub
//! or was typed: a missing receipt capability ([`Delivery::Unsupported`], a degraded hold) or
//! a refusal whose code proves nothing was typed ([`Delivery::Refused`]; see
//! [`crate::agent_control::PRE_WRITE_REFUSALS`]). That claim is released like a hold before
//! transmission. A busy pane's refusal is resent as a new intent after a delay, a bounded
//! number of times ([`SEND_REFUSED_RETRY`]); any other refusal is an owner hold. A store error after the claim and before the transmit holds the goal
//! ([`DISPATCH_FAILED`]) and releases the claim the same way, so no row stays `claimed`. A
//! released claim is never transmitted. A claim left behind by a dispatcher that
//! stopped (crash, `hub stop`) cannot be proven untransmitted, so [`Dispatcher::run`] first
//! calls [`reconcile_claims_after_restart`] (retried with a bounded backoff), which holds it
//! `delivery_uncertain`. It is never resent: the owner answers it (the `resolve_delivery`
//! request, or [`super::resolve_uncertain_delivery`]), and a resend is a new dispatch.
//! The dispatcher never advances an execution generation: rebinding a worker is the
//! reattach policy's job, not the first dispatch's.
//!
//! Wake: [`Dispatcher::run`] drains at start, which is the startup drain. It then waits on its
//! generation's wake ([`SupervisorRuntime::dispatch_wake`]), subscribed before every drain, so a
//! wake fired during a drain is never lost. Admissions inside the daemon poke it
//! ([`SupervisorRuntime::poke_dispatcher`]). Admissions committed by another
//! process reach it through the durable ready intent and the bounded [`DISPATCH_RESCAN`].
//! That rescan is a database query, never a model call.
use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot, Notify};

use super::admission::goal_grant;
use super::fence_gate::{FenceGate, SUPERVISOR_FENCE_PENDING};
use super::lane_admission::{AdmissionLimits, ResourceProbe};
use super::run_queue::{RunAdmission, RunQueue, RUN_QUEUED};
use super::receipts::{
    record_pty_settle, watch_paired_settle, IdleLedger, PtySettle, PtyWorker, SettleReport,
    SettleWatch, WorkerTransport,
};
use super::{
    attach_session, claim_dispatch, confirm_claim_before_transmit, execution_binding_of, goal_of,
    hold_live_run, identity_of, ready_dispatches, reconcile_claims_after_restart, record_receipt,
    record_start, transition_goal, Dispatch, DispatchRow, ExecutionBinding, ExecutionKind, Receipt,
    RunState, SupervisorError, SupervisorGoal, SupervisorRuntime, DISPATCH_COLUMNS,
};
use crate::agent_control::{
    AgentControl, AgentOp, Delivery, StartReceipt, TaskLauncher, WorkerSend,
    AGENT_LAUNCH_UNAVAILABLE, LANE_LAUNCH_HELD, RECEIPT_MISMATCH, STALE_SUPERVISOR_FENCE,
    SUPERVISOR_NOT_HOLDER,
};
use crate::error::HubError;
use crate::goals::types::{GoalMode, SendOutcome};
use crate::paired_lane::{HostReach, HostRefusal, PAIRED_HOST_UNREACHABLE};
use crate::storage::WriteTx;

/// How often the dispatcher rereads durable ready intents when nothing wakes it: the path by
/// which an admission committed in another process is picked up.
pub const DISPATCH_RESCAN: Duration = Duration::from_secs(5);

/// Most ready intents one drain considers.
const DRAIN_LIMIT: u32 = 256;
/// Most pane launches and sends one drain has under way at once.
const PANE_SENDS_AT_ONCE: usize = 8;

/// Attempts at restart reconciliation before the first drain, and the first retry delay
/// (doubled after each failure: at most 0.25 + 0.5 + 1 + 2 + 4 seconds in all).
const RECONCILE_ATTEMPTS: u32 = 6;
const RECONCILE_BACKOFF: Duration = Duration::from_millis(250);

/// Attempts at listing this machine's panes for the restart census, and the first retry delay
/// (doubled after each failure: at most 0.25 + 0.5 seconds in all).
const PANE_LIST_ATTEMPTS: u32 = 3;
const PANE_LIST_BACKOFF: Duration = Duration::from_millis(250);

/// Hold codes (`state_detail` prefixes) the dispatcher writes.
pub use super::receipts::MHC_WORKER_UNAVAILABLE;
pub const REMOTE_LAUNCH_UNAVAILABLE: &str = "REMOTE_LAUNCH_UNAVAILABLE";
pub const GRANT_REVOKED: &str = "GRANT_REVOKED";
pub const OWNER_APPROVAL_REQUIRED: &str = "OWNER_APPROVAL_REQUIRED";
pub const TURN_LIMIT: &str = "TURN_LIMIT";
pub const LAUNCH_FAILED: &str = "LAUNCH_FAILED";
/// A launch the launcher refused for a setup cause (a [`HubError::Config`] error, or
/// [`AGENT_LAUNCH_UNAVAILABLE`]); [`Dispatcher::retry_config_failures`] retries it.
pub const LAUNCH_FAILED_CONFIG: &str = "LAUNCH_FAILED_CONFIG";
/// The detail launches failed with before [`LAUNCH_FAILED_CONFIG`] existed, when no hub
/// workspace was configured. Goals held with it are retried like a configuration failure.
pub const LEGACY_WORKSPACE_LAUNCH_FAILURE: &str =
    "LAUNCH_FAILED: FERRYX_HUB_WORKSPACE is required before the hub can launch a pane";
/// How often [`Dispatcher::run`] looks for configuration launch failures to retry.
pub const CONFIG_RETRY_SWEEP: Duration = Duration::from_secs(60);
pub const SEND_REFUSED: &str = "SEND_REFUSED";
/// A busy-pane refusal ([`BUSY_PANE_REFUSAL`]) the hub did not revoke itself: nothing was
/// typed, the goal went back to `ready` with a new intent, and that intent is not claimed
/// before [`REFUSED_RETRY_DELAY`] has passed. The detail reads `SEND_REFUSED_RETRY n/5: ...`.
pub const SEND_REFUSED_RETRY: &str = "SEND_REFUSED_RETRY";
/// The pre-write refusal of a pane a person (or a raw write) just touched. When the hub's own
/// typing fence still passes for the request, the owner did not revoke it: the pane was busy.
pub const BUSY_PANE_REFUSAL: &str = "CONTROL_CONFLICT";
/// Least time between a busy-pane refusal and the claim of its resend.
pub const REFUSED_RETRY_DELAY: Duration = Duration::from_secs(90);
/// Most busy-pane refusals of one goal revision that are resent automatically; the next one
/// holds the goal for the owner.
pub const REFUSED_RETRY_LIMIT: u32 = 5;
pub const LANE_PAUSED: &str = "LANE_PAUSED";
/// A store error after the claim and before the transmit; nothing was sent.
pub const DISPATCH_FAILED: &str = "DISPATCH_FAILED";
/// A causal start receipt arrived but its start could not be committed (with the goal's move
/// to running); the dispatch is uncertain and is not resent.
pub const START_NOT_RECORDED: &str = "START_NOT_RECORDED";
/// Restart census: a local PTY run whose pane is not a live session of this daemon any more.
/// Its end can never be observed; the goal is held, never settled and never resent.
pub const PTY_RUN_LOST: &str = "PTY_RUN_LOST";

/// A launcher refusal whose cause is setup, not the work: a [`HubError::Config`] error (no
/// workspace to launch in) or [`AGENT_LAUNCH_UNAVAILABLE`] (no coding agent installed). Fixing
/// the setup is enough for a retry to launch.
fn is_config_error(error: &HubError) -> bool {
    matches!(error, HubError::Config(_)) || error.to_string().starts_with(AGENT_LAUNCH_UNAVAILABLE)
}

/// The `hub_meta` key of a goal's busy-pane refusal record.
fn refused_retry_key(goal_id: &str) -> String {
    format!("supervisor.refused_retry.{goal_id}")
}

/// A goal's busy-pane refusals at one revision (`hub_meta`, JSON
/// `{"revision":r,"count":n,"notBeforeMs":t}`): durable, so the delay and the limit survive a
/// restart without a schema change. A record of another revision counts nothing: an owner
/// hold or correction bumps the revision and starts the count again.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RefusedRetry {
    pub revision: i64,
    pub count: u32,
    /// Unix milliseconds before which the resend is not claimed.
    pub not_before_ms: i64,
}

/// The refusal record of `goal_id`, or `None` when it has none. An unreadable record is
/// logged and counts as none: it can only shorten a wait, never type twice (a refusal typed
/// nothing).
pub(crate) async fn refused_retry_of(
    conn: &mut sqlx::SqliteConnection,
    goal_id: &str,
) -> Result<Option<RefusedRetry>, SupervisorError> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(refused_retry_key(goal_id))
        .fetch_optional(&mut *conn)
        .await?;
    Ok(stored.and_then(|text| match serde_json::from_str(&text) {
        Ok(record) => Some(record),
        Err(error) => {
            tracing::warn!(goal_id, %error, "a busy-pane refusal record is unreadable; it counts as none");
            None
        }
    }))
}

/// Busy-pane refusals of `goal_id` already counted at `revision`.
fn refusals_at(record: Option<&RefusedRetry>, revision: i64) -> u32 {
    record
        .filter(|record| record.revision == revision)
        .map_or(0, |record| record.count)
}

fn epoch_ms(at: chrono::DateTime<chrono::Utc>) -> i64 {
    at.timestamp_millis()
}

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
    unreported: Option<HostRefusal>,
}

/// Runs `futures` in this task, at most `limit` at a time, and returns their outputs as they
/// finish.
async fn join_bounded<F: std::future::Future + Unpin>(futures: Vec<F>, limit: usize) -> Vec<F::Output> {
    let mut waiting = futures.into_iter();
    let mut live: Vec<F> = Vec::with_capacity(limit);
    let mut done = Vec::new();
    std::future::poll_fn(|cx| loop {
        live.extend(waiting.by_ref().take(limit - live.len()));
        let before = done.len();
        live.retain_mut(|future| match std::future::Future::poll(std::pin::Pin::new(future), cx) {
            std::task::Poll::Ready(output) => {
                done.push(output);
                false
            }
            std::task::Poll::Pending => true,
        });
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

fn released(request_id: &str, error: &SupervisorError) -> DispatchResult {
    DispatchResult::Released {
        request_id: request_id.to_owned(),
        code: error.code().to_owned(),
        why: error.to_string(),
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
    /// Native mhc worker sessions, when an engine for them is wired.
    mhc: Option<Arc<dyn WorkerTransport>>,
    launcher: Arc<dyn TaskLauncher>,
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
    /// Runs local workers through the agent host; `None` launches panes.
    queue: Option<RunQueue>,
}

impl Dispatcher {
    pub fn new(
        pool: SqlitePool,
        runtime: Arc<SupervisorRuntime>,
        control: Arc<dyn AgentControl>,
        launcher: Arc<dyn TaskLauncher>,
        local_host_id: impl Into<String>,
    ) -> Self {
        Self {
            pool,
            pty: Arc::new(PtyWorker::new(
                Arc::clone(&control),
                Arc::clone(runtime.revocations()),
            )),
            runtime,
            control,
            settle_watch: SettleWatch::default(),
            mhc: None,
            launcher,
            local_host_id: local_host_id.into(),
            rescan: DISPATCH_RESCAN,
            drained: None,
            settled: None,
            idle: Arc::new(IdleLedger::default()),
            fence: None,
            watches: std::sync::Mutex::new(tokio::task::JoinSet::new()),
            resources: None,
            admission_limits: None,
            queue: None,
        }
    }

    /// Runs local workers on registered harnesses through `queue`.
    pub fn with_run_queue(mut self, queue: RunQueue) -> Self {
        self.queue = Some(queue);
        self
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

    /// Delivers to native mhc worker sessions through `worker`. Without one, an mhc binding is
    /// held [`MHC_WORKER_UNAVAILABLE`].
    pub fn with_mhc_worker(mut self, worker: Arc<dyn WorkerTransport>) -> Self {
        self.mhc = Some(worker);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_rescan(mut self, rescan: Duration) -> Self {
        self.rescan = rescan;
        self
    }

    /// How the restart census watches the paired-host runs it re-arms.
    pub fn with_census_settle_watch(mut self, watch: SettleWatch) -> Self {
        self.settle_watch = watch;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_drain_probe(mut self, probe: mpsc::UnboundedSender<usize>) -> Self {
        self.drained = Some(probe);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_settle_probe(mut self, probe: mpsc::UnboundedSender<String>) -> Self {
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
        // Before claim reconciliation: a run with a thread is stopped and queued again.
        if let Some(queue) = &self.queue {
            if let Err(error) = queue.recover().await {
                tracing::error!(%error, "runs of an earlier process were not recovered");
            }
        }
        self.reconcile_at_start().await;
        self.census_started_runs().await;
        let mut retry_sweep = tokio::time::interval(CONFIG_RETRY_SWEEP);
        retry_sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick completes at once; `reconcile_at_start` already swept.
        retry_sweep.tick().await;
        loop {
            let notified = wake.notified();
            tokio::pin!(notified);
            // Subscribe before draining: a wake fired while the drain runs is kept, not lost.
            notified.as_mut().enable();
            let handled = self.drain().await.len();
            if let Some(probe) = &self.drained {
                let _ = probe.send(handled);
            }
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep(self.rescan) => {}
                _ = retry_sweep.tick() => {
                    self.retry_config_failures().await;
                    self.resume_paired_hosts().await;
                }
            }
        }
    }

    /// Moves goals held `degraded` for a configuration launch failure back to `ready` with a new
    /// intent ([`super::requeue_after_launch_failure`]), each at most
    /// [`super::AUTO_RETRY_LIMIT`] times and once per [`super::AUTO_RETRY_COOLDOWN`], and tells
    /// the goal's conversation. A goal that is no longer due is skipped. Returns the intents
    /// written.
    pub async fn retry_config_failures(&self) -> Vec<Dispatch> {
        let due = match super::config_failures_due(&self.pool).await {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, "configuration launch failures were not read");
                return Vec::new();
            }
        };
        let mut requeued = Vec::new();
        for (goal_id, revision) in due {
            match super::requeue_after_launch_failure(&self.pool, &self.runtime, &goal_id, revision)
                .await
            {
                Ok(dispatch) => {
                    let reported = match super::auto_retry_count(&self.pool, &goal_id).await {
                        Ok(attempt) => {
                            super::goal_report::report_retry(&self.pool, &goal_id, attempt).await
                        }
                        Err(error) => Err(error),
                    };
                    if let Err(error) = reported {
                        tracing::warn!(%goal_id, %error, "the automatic retry was not reported");
                    }
                    tracing::info!(%goal_id, request_id = %dispatch.request_id, "a configuration launch failure is retried");
                    requeued.push(dispatch);
                }
                Err(SupervisorError::Sql(error)) => {
                    tracing::warn!(%goal_id, %error, "a configuration launch failure was not retried");
                }
                Err(error) => {
                    tracing::debug!(%goal_id, %error, "a configuration launch failure is not due for a retry");
                }
            }
        }
        requeued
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
        let noted = sqlx::query(
            "UPDATE supervisor_goals SET state_detail = ?, updated_at = ?
              WHERE goal_id = ? AND run_state = 'ready' AND revision = ?
                AND instr(COALESCE(state_detail, ''), ?) <> 1",
        )
        .bind(detail)
        .bind(crate::storage::now_rfc3339())
        .bind(&goal.goal_id)
        .bind(goal.revision)
        .bind(key)
        .execute(&self.pool)
        .await?
        .rows_affected()
            == 1;
        if noted {
            tracing::info!(goal_id = %goal.goal_id, detail, "a worker launch waits");
            self.runtime.changes().announce(&goal.goal_id);
        }
        Ok(())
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
        let detail = format!(
            "{PAIRED_HOST_UNREACHABLE}: host {host} is unreachable ({reason}); nothing was sent, and the dispatch goes out when the host answers again"
        );
        let noted = sqlx::query(
            "UPDATE supervisor_goals SET state_detail = ?, updated_at = ?
              WHERE goal_id = ? AND run_state = 'ready' AND revision = ? AND state_detail IS NOT ?",
        )
        .bind(&detail)
        .bind(crate::storage::now_rfc3339())
        .bind(&goal.goal_id)
        .bind(goal.revision)
        .bind(&detail)
        .execute(&self.pool)
        .await?
        .rows_affected()
            == 1;
        if noted {
            tracing::info!(goal_id = %goal.goal_id, host, reason, "a dispatch waits for its paired host");
            self.runtime.changes().announce(&goal.goal_id);
        }
        Ok(())
    }

    /// Goals held `degraded` [`PAIRED_HOST_UNREACHABLE`] whose host answers again: a run that had
    /// started on it is watched again from its own start reading (it settles, or is reported
    /// [`super::receipts::PAIRED_SETTLE_UNOBSERVED`] when the host's observer restarted
    /// meanwhile), never sent again; a goal whose instruction was never sent goes back to `ready`
    /// with a new intent ([`super::requeue_after_host_return`]). Returns how many resumed.
    pub async fn resume_paired_hosts(&self) -> usize {
        let rows: Vec<(String, i64, String)> = match sqlx::query_as(
            "SELECT g.goal_id, g.revision, b.host_id FROM supervisor_goals g
               JOIN supervisor_execution_bindings b ON b.goal_id = g.goal_id
              WHERE g.run_state = 'degraded' AND instr(g.state_detail, ?) = 1
              ORDER BY g.updated_at, g.goal_id",
        )
        .bind(PAIRED_HOST_UNREACHABLE)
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
        for (goal_id, revision, host) in rows {
            if paired.reach(&host).await != HostReach::Reachable {
                continue;
            }
            let outcome = match self.started_run(&goal_id).await {
                Ok(Some(dispatch)) => self.rewatch(&goal_id, revision, &host, dispatch).await,
                Ok(None) => super::requeue_after_host_return(&self.pool, &self.runtime, &goal_id, revision)
                    .await
                    .map(|dispatch| {
                        tracing::info!(%goal_id, host, request_id = %dispatch.request_id, "a paired host answers again; the unsent dispatch goes out");
                    }),
                Err(error) => Err(error),
            };
            match outcome {
                Ok(()) => resumed += 1,
                Err(error) => {
                    tracing::warn!(%goal_id, host, %error, "a goal held for its paired host was not resumed");
                }
            }
        }
        resumed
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

    /// Moves a goal held for its unreachable host back to `running` and watches its started run
    /// on the host again. Nothing is sent.
    async fn rewatch(
        &self,
        goal_id: &str,
        revision: i64,
        host: &str,
        dispatch: Dispatch,
    ) -> Result<(), SupervisorError> {
        let (Some(run_id), Some(session_id)) = (
            dispatch.run_id.clone(),
            dispatch.provider_session_id.clone(),
        ) else {
            return Err(SupervisorError::Invalid(format!(
                "the started dispatch {} names no run",
                dispatch.request_id
            )));
        };
        transition_goal(
            &self.pool,
            &self.runtime,
            goal_id,
            revision,
            RunState::Degraded,
            RunState::Running,
            None,
        )
        .await?;
        let run = StartReceipt {
            request_id: dispatch.request_id.clone(),
            session_id,
            run_id,
        };
        let (notice, settle) = oneshot::channel();
        self.own_watch(watch_paired_settle(
            Arc::clone(&self.control),
            host.to_owned(),
            run.clone(),
            self.settle_watch,
            notice,
        ));
        self.watch_settle(&dispatch, host.to_owned(), run, settle);
        tracing::info!(goal_id, host, request_id = %dispatch.request_id, "a paired host answers again; its started run is watched again");
        Ok(())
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
                        if let Some(supervisor) = crate::meta::mhc_supervisor::installed() {
                            supervisor.set_lead_recovery_context(summary);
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

    /// Restart reconciliation before the first drain, retried with a bounded backoff. If it
    /// still fails, the stale claims stay `claimed`: never resent (a drain only reads `ready`
    /// intents), but their goals wait until a later start reconciles them.
    async fn reconcile_at_start(&self) {
        let mut delay = RECONCILE_BACKOFF;
        for attempt in 1..=RECONCILE_ATTEMPTS {
            match reconcile_claims_after_restart(&self.pool, &self.runtime).await {
                Ok(held) => {
                    if !held.is_empty() {
                        tracing::warn!(
                            held = held.len(),
                            "unconfirmed supervisor claims held as delivery_uncertain"
                        );
                    }
                    self.retry_config_failures().await;
                    return;
                }
                Err(error) if attempt < RECONCILE_ATTEMPTS => {
                    tracing::warn!(%error, attempt, "supervisor claims were not reconciled; retrying");
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
                Err(error) => tracing::error!(
                    %error,
                    attempts = RECONCILE_ATTEMPTS,
                    "supervisor claims were not reconciled at start; stale claims stay claimed and are not resent"
                ),
            }
        }
    }

    /// One pass over the committed ready intents, oldest first. Safe to run concurrently with
    /// another dispatcher: the claim lets exactly one of them transmit.
    pub async fn drain(&self) -> Vec<DispatchResult> {
        // No new work before startup reconciliation; the hub retries the pass before this loop.
        if !crate::lanes::reconcile::startup_ready() {
            return Vec::new();
        }
        // "Stop everything" holds every ready intent; an unreadable stop state holds them too.
        match super::owner_commands::is_stopped(&self.pool).await {
            Ok(false) => {}
            Ok(true) => return Vec::new(),
            Err(error) => {
                tracing::warn!(%error, "the owner's stop state was not read; nothing is dispatched");
                return Vec::new();
            }
        }
        let ready = match ready_dispatches(&self.pool, DRAIN_LIMIT).await {
            Ok(ready) => ready,
            Err(error) => {
                tracing::warn!(%error, "ready supervisor dispatches were not read");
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
                    sends.push(Box::pin(async move { (index, self.send_claimed(*send).await) }));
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

    /// Launches and transmits one claimed intent.
    async fn send_claimed(&self, send: ClaimedSend) -> Result<DispatchResult, SupervisorError> {
        let ClaimedSend {
            goal,
            binding,
            claimed,
            unreported,
        } = send;
        let request_id = claimed.request_id.as_str();
        // From here the claim is ours: every exit makes one effective confirm call, which
        // either releases the claim (hold) or clears the transmit that follows it. An error
        // can only happen while nothing was sent, so it holds the goal and releases the claim
        // instead of leaving it `claimed` until the next restart.
        let result = match self.run_claimed(&goal, &binding, &claimed, unreported).await {
            Ok(result) => Ok(result),
            Err(error) => {
                tracing::warn!(%error, request_id, "supervisor dispatch failed after its claim; holding the goal");
                self.hold_claimed(
                    &claimed,
                    RunState::Degraded,
                    format!("{DISPATCH_FAILED}: {error}; nothing was sent"),
                )
                .await
            }
        };
        self.runtime.revocations().forget(request_id);
        result
    }

    /// Restart census, once per hub generation after [`reconcile_claims_after_restart`]: every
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
    ///
    /// Native mhc worker runs are not reattached here: no daemon wires an mhc worker yet
    /// (`with_mhc_worker` is test-only), and that wiring must add its own census.
    pub async fn census_started_runs(&self) -> usize {
        let sql = format!(
            "SELECT {} FROM supervisor_dispatches d
             JOIN supervisor_execution_bindings b
               ON b.goal_id = d.goal_id AND b.generation = d.generation
             JOIN supervisor_goals g ON g.goal_id = d.goal_id
             WHERE d.state = 'started' AND b.kind = 'pty' AND d.run_id = b.run_id
               AND g.run_state NOT IN ('completed','cancelled')
               AND NOT EXISTS(SELECT 1 FROM supervisor_goal_runs r WHERE r.fap_thread = d.provider_session_id)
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
            let run = StartReceipt {
                request_id: dispatch.request_id.clone(),
                session_id: session_id.clone(),
                run_id,
            };
            handled += 1;
            if binding.host_id != self.local_host_id {
                let (notice, settle) = oneshot::channel();
                self.own_watch(watch_paired_settle(
                    Arc::clone(&self.control),
                    binding.host_id.clone(),
                    run.clone(),
                    self.settle_watch,
                    notice,
                ));
                self.watch_settle(&dispatch, binding.host_id.clone(), run, settle);
                continue;
            }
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
                &dispatch.request_id,
                &self.local_host_id,
                &run,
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
        if goal.run_state != RunState::Ready || goal.revision != dispatch.goal_revision {
            return done(skipped(request_id, "REVISION_CONFLICT"));
        }
        // The resend of a busy-pane refusal waits out its delay; the record is durable, so a
        // restart does not shorten it. Nothing is written: the intent stays `ready`.
        if self.refused_retry_waiting(&goal).await? {
            return done(skipped(request_id, SEND_REFUSED_RETRY));
        }
        let Some(binding) = execution_binding_of(&self.pool, &goal.goal_id).await? else {
            return done(skipped(request_id, "NOT_FOUND"));
        };
        if let Some((to, detail)) = self.grant_hold(&goal, &binding).await? {
            let result = match transition_goal(
                &self.pool,
                &self.runtime,
                &goal.goal_id,
                goal.revision,
                RunState::Ready,
                to,
                Some(&detail),
            )
            .await
            {
                Ok(_) => Ok(DispatchResult::Held {
                    request_id: request_id.to_owned(),
                    state: to,
                    detail,
                }),
                Err(SupervisorError::Sql(error)) => Err(SupervisorError::Sql(error)),
                Err(error) => Ok(skipped(request_id, error.code())),
            };
            return result.map(Admission::Done);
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
        let queue = match &self.queue {
            Some(queue) if queue.owns(&binding, &self.local_host_id).await? => Some(queue),
            _ => None,
        };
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
            let result = match queue.admit(&goal, &binding, dispatch).await {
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
        let claimed = match claim_dispatch(
            &self.pool,
            &self.runtime,
            request_id,
            goal.revision,
            binding.generation,
        )
        .await
        {
            Ok(claimed) => claimed,
            Err(SupervisorError::Sql(error)) => return Err(SupervisorError::Sql(error)),
            Err(error) => return done(skipped(request_id, error.code())),
        };
        // The claim counts this goal now.
        drop(_build_slot);
        crate::lanes::guard::set_queued_reason(&self.pool, &goal.lane_key, None)
            .await
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;

        Ok(Admission::Send(Box::new(ClaimedSend {
            goal,
            binding,
            claimed,
            unreported,
        })))
    }

    /// Launch, re-check, confirm and transmit for a claimed intent. Returns `Err` only while
    /// nothing was sent: before the transmit, or from the hold after a transport reported it
    /// sent or typed nothing.
    async fn run_claimed(
        &self,
        goal: &SupervisorGoal,
        binding: &ExecutionBinding,
        claimed: &Dispatch,
        unreported: Option<HostRefusal>,
    ) -> Result<DispatchResult, SupervisorError> {
        let request_id = claimed.request_id.as_str();
        let session = match binding.provider_session_id.clone() {
            Some(session) => session,
            None => match self.launch(goal, binding, claimed, unreported).await? {
                Launch::Session(session) => session,
                Launch::Held(result) => return Ok(result),
            },
        };
        if self.lane_paused(goal).await {
            return self
                .hold_claimed(
                    claimed,
                    RunState::Paused,
                    format!("{LANE_PAUSED}: the owner paused lane {}", goal.lane_key),
                )
                .await;
        }
        let Some(binding) = execution_binding_of(&self.pool, &goal.goal_id).await? else {
            return self
                .hold_claimed(
                    claimed,
                    RunState::Degraded,
                    "the execution binding disappeared".into(),
                )
                .await;
        };
        if let Some((to, detail)) = self.grant_hold(goal, &binding).await? {
            return self.hold_claimed(claimed, to, detail).await;
        }
        let transport = match binding.kind {
            ExecutionKind::Pty => Arc::clone(&self.pty),
            ExecutionKind::Mhc => match &self.mhc {
                Some(mhc) => Arc::clone(mhc),
                None => {
                    let detail = format!("{MHC_WORKER_UNAVAILABLE}: no native mhc worker is wired to this dispatcher");
                    return self.hold_claimed(claimed, RunState::Degraded, detail).await;
                }
            },
        };
        // The last check; the transmit follows with no other await in between.
        let host = (binding.host_id != self.local_host_id).then_some(binding.host_id.as_str());
        let send = WorkerSend {
            host_id: host.map(str::to_owned),
            session_id: session,
            text: claimed.instruction.clone(),
            request_id: request_id.to_owned(),
        };
        let (settle_tx, settle_rx) = oneshot::channel();
        let sent = match confirm_claim_before_transmit(&self.pool, &self.runtime, request_id).await
        {
            Ok(sent) => sent,
            Err(SupervisorError::Sql(error)) => return Err(SupervisorError::Sql(error)),
            Err(error) => return Ok(released(request_id, &error)),
        };
        let delivery = transport.deliver(&send, settle_tx).await;
        // An owner hold, correction or lane pause that landed while the transport waited for
        // the pane revoked this request in the typing fence, and the transport refused it
        // before the first byte. A goal hold or correction moved the goal, so the confirm call
        // releases the claim; a lane pause did not, so the goal is held paused.
        if matches!(delivery, Delivery::Refused { .. })
            && self
                .runtime
                .revocations()
                .check_before_typing(request_id)
                .is_err()
        {
            return match confirm_claim_before_transmit(&self.pool, &self.runtime, request_id).await
            {
                Ok(_) => {
                    let detail = format!(
                        "{LANE_PAUSED}: the owner paused lane {} before {request_id} was typed",
                        goal.lane_key
                    );
                    self.hold_claimed(claimed, RunState::Paused, detail).await
                }
                Err(SupervisorError::Sql(error)) => Err(SupervisorError::Sql(error)),
                Err(error) => Ok(released(request_id, &error)),
            };
        }
        self.settle_transmission(goal, &sent, &send, delivery, settle_rx)
            .await
    }

    /// Why the goal must not dispatch now, checked against durable state: the worker kind and
    /// host this dispatcher can serve, the owner's identity, the persisted operation grant,
    /// the project's host mapping, the goal mode (only `full` continues without the owner) and
    /// the turn budget.
    async fn grant_hold(
        &self,
        goal: &SupervisorGoal,
        binding: &ExecutionBinding,
    ) -> Result<Option<(RunState, String)>, SupervisorError> {
        if binding.kind == ExecutionKind::Mhc
            && (self.mhc.is_none() || binding.provider_session_id.is_none())
        {
            return Ok(Some((
                RunState::Degraded,
                format!(
                    "{MHC_WORKER_UNAVAILABLE}: no native mhc worker session is wired to this dispatcher"
                ),
            )));
        }
        let owner = identity_of(&self.pool, &goal.owner_principal).await?;
        if owner.is_none_or(|identity| identity.supervisor_id != goal.supervisor_id) {
            return Ok(Some((
                RunState::AwaitingOwner,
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
                    RunState::AwaitingOwner,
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
                RunState::AwaitingOwner,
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
                RunState::AwaitingOwner,
                format!(
                    "{OWNER_APPROVAL_REQUIRED}: lane {} has no goal contract",
                    goal.lane_key
                ),
            )));
        };
        if mode != GoalMode::Full.as_str() {
            return Ok(Some((
                RunState::AwaitingOwner,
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
                RunState::AwaitingOwner,
                format!("{TURN_LIMIT}: {turns_used} of {turn_limit} turns are used"),
            )));
        }
        Ok(None)
    }

    /// Whether the goal's busy-pane refusal at its current revision is still inside
    /// [`REFUSED_RETRY_DELAY`].
    async fn refused_retry_waiting(&self, goal: &SupervisorGoal) -> Result<bool, SupervisorError> {
        let mut conn = self.pool.acquire().await?;
        let record = refused_retry_of(&mut conn, &goal.goal_id).await?;
        Ok(record.is_some_and(|record| {
            record.revision == goal.revision && epoch_ms(chrono::Utc::now()) < record.not_before_ms
        }))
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

    /// Launches the worker pane in the lane's directory and binds it to the current
    /// generation. The pane runs a coding agent ([`TaskLauncher::launch_agent_pane`]): a
    /// supervisor types its worker instruction into this pane, so a bare shell would only
    /// reject it. A lane at a repository root first gets its task-owned worktree
    /// (`<repo>-lanes/<lane>` on branch `lane/<lane>`), exactly like the legacy lane runner;
    /// `create` records it and points `lanes.cwd` at it, and a lane that already owns one keeps
    /// the one `lanes.cwd` names.
    async fn launch(
        &self,
        goal: &SupervisorGoal,
        binding: &ExecutionBinding,
        claimed: &Dispatch,
        unreported: Option<HostRefusal>,
    ) -> Result<Launch, SupervisorError> {
        let cwd: Option<String> = sqlx::query_scalar("SELECT cwd FROM lanes WHERE key = ?")
            .bind(&goal.lane_key)
            .fetch_optional(&self.pool)
            .await?;
        let Some(cwd) = cwd else {
            let detail = format!("{LAUNCH_FAILED}: lane {} is missing", goal.lane_key);
            return Ok(Launch::Held(
                self.hold_claimed(claimed, RunState::Degraded, detail)
                    .await?,
            ));
        };
        if binding.host_id != self.local_host_id {
            return self
                .launch_remote(goal, claimed, &binding.host_id, cwd, unreported)
                .await;
        }
        // A cron goal's worker fixes the job's live checkout, the one its verifier's run-now
        // executes; a task-owned worktree would leave the fix where the job never runs.
        let live_checkout = super::system_work::is_cron_goal(&self.pool, &goal.goal_id).await?;
        let tree = if live_checkout {
            Ok(None)
        } else {
            crate::lanes::worktree::create(&self.pool, &goal.lane_key, &cwd).await
        };
        let cwd = match tree {
            Ok(Some(tree)) => tree,
            Ok(None) => cwd,
            Err(error) => {
                let detail = format!(
                    "{LAUNCH_FAILED}: the worktree for lane {} was not created: {error}",
                    goal.lane_key
                );
                return Ok(Launch::Held(
                    self.hold_claimed(claimed, RunState::Degraded, detail)
                        .await?,
                ));
            }
        };
        // The pane that takes this instruction must be an agent session: a worker instruction
        // typed at a shell prompt is a parse error, and the goal then never observes a turn.
        // A launcher that cannot start an agent refuses here, so the goal is held instead.
        // What the hub knows about this lane: a worktree it created itself (and whether the
        // owner trusts its source), and the pinned lane model.
        let lane = super::lane_launch::context(&self.pool, goal, &self.local_host_id, &cwd).await?;
        match self.launcher.launch_lane_agent_pane(&cwd, &lane).await {
            Ok(launched) => self.bind_launched(goal, claimed, launched).await,
            Err(error) => {
                let code = if is_config_error(&error) {
                    LAUNCH_FAILED_CONFIG
                } else {
                    LAUNCH_FAILED
                };
                let detail = format!("{code}: {error}");
                Ok(Launch::Held(
                    self.hold_claimed(claimed, RunState::Degraded, detail)
                        .await?,
                ))
            }
        }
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
        if let Some(refusal) = unreported {
            let detail = refused("report its resources", refusal);
            return Ok(Launch::Held(
                self.hold_claimed(claimed, RunState::Degraded, detail)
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
                        self.hold_claimed(claimed, RunState::Degraded, detail)
                            .await?,
                    ));
                }
            },
        };
        crate::lanes::state::set_host(&self.pool, &goal.lane_key, host)
            .await
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        let lane = super::lane_launch::context(&self.pool, goal, host, &cwd).await?;
        match paired.launch_agent_pane(host, &cwd, &lane).await {
            Ok(launched) => self.bind_launched(goal, claimed, launched).await,
            Err(refusal) => {
                let detail = refused("launch a lane agent", refusal);
                Ok(Launch::Held(
                    self.hold_claimed(claimed, RunState::Degraded, detail)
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
        launched: crate::agent_control::LaunchedAgent,
    ) -> Result<Launch, SupervisorError> {
        let (session, hold) = (launched.session_id, launched.hold);
        match attach_session(&self.pool, &goal.goal_id, claimed.generation, &session).await {
            Ok(_) => match hold {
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
                        self.hold_claimed(claimed, RunState::AwaitingOwner, detail)
                            .await?,
                    ))
                }
            },
            Err(SupervisorError::Sql(error)) => Err(SupervisorError::Sql(error)),
            Err(error) => {
                tracing::warn!(%error, session_id = %session, goal_id = %goal.goal_id, "a launched pane was not bound to the goal and is left unused");
                let detail = format!("{LAUNCH_FAILED}: pane {session} was not bound: {error}");
                Ok(Launch::Held(
                    self.hold_claimed(claimed, RunState::Degraded, detail)
                        .await?,
                ))
            }
        }
    }

    /// Only while nothing was transmitted (before the transmit, or after a transport proved it
    /// sent or typed nothing): moves the goal out of `dispatching`, then makes the confirm call
    /// that releases the claim. If the goal already moved (an owner hold landed first), only
    /// the release applies.
    async fn hold_claimed(
        &self,
        claimed: &Dispatch,
        to: RunState,
        detail: String,
    ) -> Result<DispatchResult, SupervisorError> {
        match transition_goal(
            &self.pool,
            &self.runtime,
            &claimed.goal_id,
            claimed.goal_revision,
            RunState::Dispatching,
            to,
            Some(&detail),
        )
        .await
        {
            Ok(_) => {}
            Err(SupervisorError::Sql(error)) => return Err(SupervisorError::Sql(error)),
            Err(error) => {
                tracing::debug!(%error, request_id = %claimed.request_id, "goal moved before the dispatcher held it");
            }
        }
        match confirm_claim_before_transmit(&self.pool, &self.runtime, &claimed.request_id).await {
            Ok(_) => {
                tracing::warn!(request_id = %claimed.request_id, "a held dispatch is still claimed; it is not transmitted");
            }
            Err(SupervisorError::Sql(error)) => return Err(SupervisorError::Sql(error)),
            Err(_) => {}
        }
        Ok(DispatchResult::Held {
            request_id: claimed.request_id.clone(),
            state: to,
            detail,
        })
    }

    /// The executing daemon refused this dispatch's fence: another machine holds the lease.
    /// Nothing was typed. The goal is held `paused` with the state it was claimed from
    /// (`held_from` = `ready`) and `held_detail` [`STALE_SUPERVISOR_FENCE`], so a resume on the
    /// holder queues it again; the claim is released (never settled or completed), and this
    /// hub stands down.
    async fn hold_stale_fence(
        &self,
        claimed: &Dispatch,
    ) -> Result<DispatchResult, SupervisorError> {
        let detail = format!(
            "{STALE_SUPERVISOR_FENCE}: another machine holds the supervisor lease; nothing was typed for {}",
            claimed.request_id
        );
        let mut tx = self.pool.begin_write().await?;
        let held = match super::transition_goal_in(
            &mut tx,
            &self.runtime,
            &claimed.goal_id,
            claimed.goal_revision,
            RunState::Dispatching,
            RunState::Paused,
            Some(&detail),
        )
        .await
        {
            Ok(_) => {
                sqlx::query(
                    "UPDATE supervisor_goals SET held_from = ?, held_detail = ? WHERE goal_id = ?",
                )
                .bind(RunState::Ready.as_str())
                .bind(STALE_SUPERVISOR_FENCE)
                .bind(&claimed.goal_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                true
            }
            Err(SupervisorError::Sql(error)) => return Err(SupervisorError::Sql(error)),
            Err(error) => {
                tracing::debug!(%error, request_id = %claimed.request_id, "goal moved before the stale fence hold");
                false
            }
        };
        if held {
            self.runtime.changes().announce(&claimed.goal_id);
            self.runtime.poke_wakes();
        }
        match confirm_claim_before_transmit(&self.pool, &self.runtime, &claimed.request_id).await {
            Ok(_) => {
                tracing::warn!(request_id = %claimed.request_id, "a stale-fence dispatch is still claimed; it is not transmitted");
            }
            Err(SupervisorError::Sql(error)) => return Err(SupervisorError::Sql(error)),
            Err(_) => {}
        }
        if let Some(gate) = &self.fence {
            gate.stand_down();
        }
        Ok(DispatchResult::Held {
            request_id: claimed.request_id.clone(),
            state: RunState::Paused,
            detail,
        })
    }

    /// This machine did not hold the lease at the moment of the send (deadline re-check, clock
    /// jump), so the sending side stamped nothing and sent nothing: the request id never left
    /// this machine. The claim goes back to `ready` and the goal with it, so the same intent is
    /// dispatched once the lease is held again. Nothing stands down: no daemon refused a fence.
    /// If the goal moved meanwhile (an owner hold or correction), the claim is released instead.
    /// This only undoes this hub's own claim of a request that never left, so it is written
    /// without the holder gate (which is false at exactly this moment); left `claimed`, a
    /// restart would hold it as an uncertain delivery.
    async fn requeue_not_holder(
        &self,
        claimed: &Dispatch,
    ) -> Result<DispatchResult, SupervisorError> {
        let now = crate::storage::now_rfc3339();
        let mut tx = self.pool.begin_write().await?;
        let goal_back = sqlx::query(
            "UPDATE supervisor_goals SET run_state = 'ready', state_detail = ?, updated_at = ?
             WHERE goal_id = ? AND run_state = 'dispatching' AND revision = ?",
        )
        .bind(format!(
            "{SUPERVISOR_NOT_HOLDER}: waiting for the supervisor lease"
        ))
        .bind(&now)
        .bind(&claimed.goal_id)
        .bind(claimed.goal_revision)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        let state = if goal_back { "ready" } else { "released" };
        sqlx::query(
            "UPDATE supervisor_dispatches SET state = ?, updated_at = ? WHERE id = ? AND state = 'claimed'",
        )
        .bind(state)
        .bind(&now)
        .bind(claimed.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.runtime.changes().announce(&claimed.goal_id);
        tracing::info!(request_id = %claimed.request_id, "this machine does not hold the supervisor lease now; the dispatch waits");
        Ok(skipped(&claimed.request_id, SUPERVISOR_NOT_HOLDER))
    }

    /// A busy-pane refusal ([`BUSY_PANE_REFUSAL`]) of a request the owner did not revoke:
    /// nothing was typed, so a resend cannot duplicate the instruction. Up to
    /// [`REFUSED_RETRY_LIMIT`] refusals per goal revision, in one write transaction: the goal
    /// goes back from `dispatching` to `ready` (same revision) with detail
    /// `SEND_REFUSED_RETRY n/5`, the claim is `released`, a new intent with the same
    /// instruction and a new request id is written at the binding's current generation (as the
    /// owner's resend does, `request::requeue_unsent`), and the refusal record is counted with
    /// its not-before time ([`REFUSED_RETRY_DELAY`]); [`Self::dispatch_one`] does not claim the
    /// new intent before then. The refusal past the limit, a goal that moved meanwhile, or a
    /// standby hub falls back to the owner hold ([`Self::hold_claimed`]) with the refusal count.
    async fn retry_refused(
        &self,
        sent: &Dispatch,
        code: &str,
    ) -> Result<DispatchResult, SupervisorError> {
        let now = chrono::Utc::now();
        let mut tx = self.pool.begin_write().await?;
        let prior = refused_retry_of(&mut tx, &sent.goal_id).await?;
        let attempt = refusals_at(prior.as_ref(), sent.goal_revision) + 1;
        let hold_detail = |why: &str| {
            format!(
                "{SEND_REFUSED}: {code}; nothing was typed for {} (refusal {attempt} at revision {}{why}), the owner decides whether to send it again",
                sent.request_id, sent.goal_revision
            )
        };
        if attempt > REFUSED_RETRY_LIMIT {
            drop(tx);
            let why = format!("; all {REFUSED_RETRY_LIMIT} automatic resends were refused");
            return self
                .hold_claimed(sent, RunState::AwaitingOwner, hold_detail(&why))
                .await;
        }
        if !crate::holder::is_holder_now() {
            drop(tx);
            return self
                .hold_claimed(sent, RunState::AwaitingOwner, hold_detail(""))
                .await;
        }
        let not_before = now
            + chrono::Duration::from_std(REFUSED_RETRY_DELAY)
                .unwrap_or_else(|_| chrono::Duration::seconds(90));
        let detail = format!(
            "{SEND_REFUSED_RETRY} {attempt}/{REFUSED_RETRY_LIMIT}: {code}; nothing was typed for {}, the pane was busy; sent again with a new request after {}",
            sent.request_id,
            not_before.to_rfc3339()
        );
        let stamp = now.to_rfc3339();
        let goal_back = sqlx::query(
            "UPDATE supervisor_goals SET run_state = 'ready', state_detail = ?, updated_at = ?
             WHERE goal_id = ? AND run_state = 'dispatching' AND revision = ?",
        )
        .bind(&detail)
        .bind(&stamp)
        .bind(&sent.goal_id)
        .bind(sent.goal_revision)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !goal_back {
            // An owner hold or correction moved the goal first: only the release applies.
            drop(tx);
            return self
                .hold_claimed(sent, RunState::AwaitingOwner, hold_detail(""))
                .await;
        }
        let released = sqlx::query(
            "UPDATE supervisor_dispatches SET state = 'released', updated_at = ?
             WHERE id = ? AND state = 'claimed'",
        )
        .bind(&stamp)
        .bind(sent.id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        let pending: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches WHERE goal_id = ? AND state = 'ready')",
        )
        .bind(&sent.goal_id)
        .fetch_one(&mut *tx)
        .await?;
        if !released || pending {
            // The claim is not ours any more, or an intent already waits: nothing is resent
            // from here.
            drop(tx);
            return self
                .hold_claimed(sent, RunState::AwaitingOwner, hold_detail(""))
                .await;
        }
        let generation = super::require_binding(&mut tx, &sent.goal_id)
            .await?
            .generation;
        let resend = super::insert_dispatch(
            &mut tx,
            &sent.goal_id,
            sent.goal_revision,
            generation,
            &sent.instruction,
            &stamp,
        )
        .await?;
        let record = RefusedRetry {
            revision: sent.goal_revision,
            count: attempt,
            not_before_ms: epoch_ms(not_before),
        };
        let value = serde_json::to_string(&record)
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(refused_retry_key(&sent.goal_id))
        .bind(value)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.runtime.changes().announce(&sent.goal_id);
        tracing::info!(
            request_id = %sent.request_id,
            resend = %resend.request_id,
            attempt,
            "a busy pane refused the dispatch before typing; it is sent again after the delay"
        );
        Ok(DispatchResult::Released {
            request_id: sent.request_id.clone(),
            code: SEND_REFUSED_RETRY.to_owned(),
            why: detail,
        })
    }

    /// Records what the transmission produced, each stage as its own receipt.
    ///
    /// - Nothing sent ([`Delivery::Unsupported`]: no causal observer for this worker) holds the
    ///   goal degraded with the capability code and releases the claim.
    /// - Nothing typed ([`Delivery::Refused`]) releases the claim. A busy pane
    ///   ([`BUSY_PANE_REFUSAL`] for a request the hub's typing fence did not revoke) is resent
    ///   with a new request id after [`REFUSED_RETRY_DELAY`], up to [`REFUSED_RETRY_LIMIT`]
    ///   times per goal revision ([`Self::retry_refused`]); every other refusal, and the one past
    ///   the limit, holds the goal for the owner.
    /// - A start receipt naming this request and the bound session records accepted, started
    ///   with the target's run id and the goal's move to running in one transaction. If that
    ///   fails, the dispatch is uncertain ([`START_NOT_RECORDED`]). The settle of that same run
    ///   comes from the transport's notice, or for a local PTY run from the hub observer
    ///   (already-seen readings through the [`IdleLedger`]).
    /// - Anything else (no receipt, a receipt for another request or session, an unknown
    ///   outcome) records accepted when the target confirmed it, then uncertain, and holds
    ///   `delivery_uncertain`. It is never resent; the owner answers it (the
    ///   `resolve_delivery` request, or [`super::resolve_uncertain_delivery`]).
    ///
    /// Returns `Err` only from a hold, i.e. when nothing was sent.
    async fn settle_transmission(
        &self,
        goal: &SupervisorGoal,
        sent: &Dispatch,
        send: &WorkerSend,
        delivery: Delivery,
        settle: oneshot::Receiver<SettleReport>,
    ) -> Result<DispatchResult, SupervisorError> {
        let host = send
            .host_id
            .as_deref()
            .unwrap_or(self.local_host_id.as_str());
        match delivery {
            Delivery::Unsupported { code } => {
                let detail = format!(
                    "{code}: the worker on host {host} cannot report which run {} started; nothing was sent",
                    sent.request_id
                );
                self.hold_claimed(sent, RunState::Degraded, detail).await
            }
            Delivery::Refused { code } if code == STALE_SUPERVISOR_FENCE => {
                self.hold_stale_fence(sent).await
            }
            Delivery::Refused { code } if code == SUPERVISOR_NOT_HOLDER => {
                self.requeue_not_holder(sent).await
            }
            // A busy pane, not the owner: the hub's own typing fence still passes for this
            // request, so no pause, cancel or correction revoked it.
            Delivery::Refused { code }
                if code == BUSY_PANE_REFUSAL
                    && self
                        .runtime
                        .revocations()
                        .check_before_typing(&sent.request_id)
                        .is_ok() =>
            {
                self.retry_refused(sent, &code).await
            }
            Delivery::Refused { code } => {
                let refusals = {
                    let mut conn = self.pool.acquire().await?;
                    let record = refused_retry_of(&mut conn, &sent.goal_id).await?;
                    refusals_at(record.as_ref(), sent.goal_revision) + 1
                };
                // The target's own reason rides with the code, so the hold says why the pane
                // refused (a bare CONTROL_CONFLICT never did).
                let reason = code.describe();
                tracing::warn!(request_id = %sent.request_id, goal_id = %sent.goal_id, %reason, "the target refused the dispatch");
                let detail = format!(
                    "{SEND_REFUSED}: {reason}; nothing was typed for {} (refusal {refusals} at revision {}), the owner decides whether to send it again",
                    sent.request_id, sent.goal_revision
                );
                self.hold_claimed(sent, RunState::AwaitingOwner, detail)
                    .await
            }
            Delivery::Started(receipt) if receipt.names(send) => {
                if let Err(error) = self.record_started(goal, sent, &receipt).await {
                    tracing::warn!(%error, request_id = %sent.request_id, run_id = %receipt.run_id, "a causal start was not recorded; the dispatch is held delivery_uncertain");
                    return Ok(self
                        .record_uncertain(sent, true, START_NOT_RECORDED.to_owned())
                        .await);
                }
                if send.host_id.is_none() {
                    self.settle_if_idle_seen(&receipt).await;
                }
                self.watch_settle(sent, host.to_owned(), receipt, settle);
                Ok(DispatchResult::Transmitted {
                    request_id: sent.request_id.clone(),
                    outcome: SendOutcome::Started,
                })
            }
            Delivery::Started(receipt) => {
                tracing::warn!(
                    request_id = %sent.request_id,
                    receipt_request = %receipt.request_id,
                    receipt_session = %receipt.session_id,
                    "a start receipt named another request or session; the run is not started"
                );
                Ok(self
                    .record_uncertain(sent, true, RECEIPT_MISMATCH.to_owned())
                    .await)
            }
            Delivery::Uncertain { accepted, code } => {
                Ok(self.record_uncertain(sent, accepted, code).await)
            }
        }
    }

    /// A causal start: accepted, started with the target's run id and session, the goal's move
    /// to running and the lane's move to working, in one transaction ([`record_start`]). Then
    /// the dispatch turn is recorded once. `Err` wrote no start.
    async fn record_started(
        &self,
        goal: &SupervisorGoal,
        sent: &Dispatch,
        receipt: &StartReceipt,
    ) -> Result<(), SupervisorError> {
        record_start(
            &self.pool,
            &self.runtime,
            &sent.request_id,
            sent.generation,
            &receipt.run_id,
            &receipt.session_id,
        )
        .await?;
        // A started run ends the busy-pane refusal streak: a later refusal counts from one.
        if let Err(error) = sqlx::query("DELETE FROM hub_meta WHERE key = ?")
            .bind(refused_retry_key(&sent.goal_id))
            .execute(&self.pool)
            .await
        {
            tracing::debug!(%error, goal_id = %sent.goal_id, "the busy-pane refusal record was not cleared");
        }
        // The lane's move to working committed with the start ([`record_start`]).
        record_dispatch_turn(&self.pool, &goal.lane_key, sent).await;
        Ok(())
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

    /// No start can be attributed to this dispatch: accepted (when the target confirmed it),
    /// then uncertain, and the goal holds `delivery_uncertain`. Never resent.
    async fn record_uncertain(
        &self,
        sent: &Dispatch,
        accepted: bool,
        code: String,
    ) -> DispatchResult {
        if accepted {
            if let Err(error) = record_receipt(
                &self.pool,
                &self.runtime,
                &sent.request_id,
                sent.generation,
                &Receipt::Accepted,
            )
            .await
            {
                tracing::warn!(%error, request_id = %sent.request_id, "accepted receipt was not recorded");
            }
        }
        let receipt = Receipt::Uncertain { code: code.clone() };
        if let Err(error) = record_receipt(
            &self.pool,
            &self.runtime,
            &sent.request_id,
            sent.generation,
            &receipt,
        )
        .await
        {
            tracing::warn!(%error, request_id = %sent.request_id, "uncertain receipt was not recorded");
        }
        let stage = if accepted { "accepted" } else { "sent" };
        let detail = format!(
            "{code}: {} was {stage} but no start of its run was confirmed; it is not resent",
            sent.request_id
        );
        if let Err(error) = transition_goal(
            &self.pool,
            &self.runtime,
            &sent.goal_id,
            sent.goal_revision,
            RunState::Dispatching,
            RunState::DeliveryUncertain,
            Some(&detail),
        )
        .await
        {
            tracing::warn!(%error, request_id = %sent.request_id, "goal did not move to delivery_uncertain");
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
        host: String,
        started: StartReceipt,
        settle: oneshot::Receiver<SettleReport>,
    ) {
        let pool = self.pool.clone();
        let request_id = sent.request_id.clone();
        let goal_id = sent.goal_id.clone();
        let generation = sent.generation;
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
                    hold_unobserved(&pool, &runtime, &goal_id, &request_id, &host, &run, &code, &reason).await;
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
            let settled = Receipt::Settled {
                run_id: ended.run_id,
                provider_session_id: ended.session_id,
            };
            match record_receipt(&pool, &runtime, &request_id, generation, &settled).await {
                Ok(_) => {
                    if let Some(probe) = probe {
                        let _ = probe.send(request_id);
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, request_id = %request_id, "settled receipt was not recorded");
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
    if let Err(error) = crate::goals::turns::record_turn(
        pool,
        lane_key,
        origin,
        Some(&sent.instruction),
        None,
    )
    .await
    {
        tracing::warn!(%error, request_id = %sent.request_id, "the dispatch turn was not recorded");
    }
}

/// Holds the goal of a run whose end can no longer be observed: `degraded` with the code,
/// while that run is still the goal's live run and the goal is still `running`. The dispatch
/// stays started (in flight), so nothing is sent until the owner decides.
#[allow(clippy::too_many_arguments)]
async fn hold_unobserved(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    request_id: &str,
    host: &str,
    run: &StartReceipt,
    code: &str,
    reason: &str,
) {
    let detail = format!(
        "{code}: {reason}; run {} of {request_id} may still be running on host {host}",
        run.run_id
    );
    if let Err(error) = hold_live_run(pool, rt, goal_id, request_id, &run.run_id, &detail).await {
        tracing::warn!(%error, request_id, "the goal of an unobserved run was not held");
    }
}
