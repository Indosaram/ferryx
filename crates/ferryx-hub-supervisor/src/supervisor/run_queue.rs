//! Runs a goal's worker in a visible `worker` pane of its own work tree ([`pane`]), one row of
//! `supervisor_goal_runs` per attempt. The pane host ([`super::pane_host::PaneHost::agents`])
//! names the agents installed here, the same list the app shows and
//! [`super::pane_host::PaneHost::check_agent`] admits, and signs them in to the owner's accounts.
//!
//! The dispatcher hands a ready intent to [`RunQueue::admit`] after its own checks (grant, lane
//! pause, build lanes, free memory and disk). A goal that cannot start now (stop in force,
//! harness unavailable or at its limit, a sibling writing the same paths) keeps a `queued` row
//! with the reason and is offered again on the next pass; waiting never fails or degrades it. An
//! admitted intent is claimed and [`RunQueue::execute`] drives the run to its end with the same
//! receipts a terminal worker records, so verification and reporting are unchanged.
//!
//! A failed run is retried once on the same harness and once on another available one, each with
//! the cause in the prompt; then only that goal is held for the owner.
//!
//! On the pane route the run id is the request id of the work's message. Start is the pane's
//! launch plus that message; a correction is steered into the running turn when the harness can
//! take one; stop is the agent's interrupt and then the pane's exit; the run ends with the turn
//! result of its current request (and the lane report a worker files, read by completion). The
//! result is stored before the pane closes, and a failed or uncertain run keeps its pane for the
//! owner. A start or result that is not known holds the goal for the owner ([`RUN_UNCONFIRMED`])
//! and is never run again by itself. A harness question is a prompt in the pane, answered there
//! or through the fleet's session prompt gate; the queue asks the owner only about guarded
//! commands ([`question`]).
use std::collections::BTreeMap;
use std::sync::Arc;

use ferryx_hub_work::store::pane::{self as pane_record, PaneState};
use ferryx_hub_work::{
    store, Attempt, BlockKind, BlockRef, Command, NotSentReason, Phase, RunFailure, RunOutcome,
};
use serde_json::Value;
use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::{broadcast, Mutex};

use super::changes::Change;
use super::dispatcher::{join_bounded, HUB_RESTARTED};
use super::orchestration::HarnessInfo;
use super::pane_host::{AgentMemory, Handover, PaneLauncher, PaneRole, TurnOutcome};
use super::usage_limits::record_turn;
use super::{
    goal_of, work_apply, Dispatch, ExecutionBinding, ExecutionKind, RunState, SupervisorError,
    SupervisorGoal, SupervisorRuntime,
};
use crate::agent_control::AgentControl;
use crate::storage::{now_rfc3339, WriteTx};
use ferryx_hub_proto::harness::pane_agent;
use receipt::Receipt;

/// The goal is waiting for a run slot; the reason follows the code.
pub const RUN_QUEUED: &str = "RUN_QUEUED";
pub use super::RUN_HELD;
/// A run failed; the cause follows the code.
pub const RUN_FAILED: &str = "RUN_FAILED";
/// A run its provider's usage or rate limit stopped; it runs again once the limit resets.
const RUN_RATE_LIMITED: &str = "RUN_RATE_LIMITED";
/// The next try of a run stopped by a limit that names no reset time.
const RATE_LIMIT_RETRY_MS: i64 = 30 * 60 * 1000;
/// No provider limit lasts longer than a week, whatever reset time its message names.
const RATE_LIMIT_LONGEST_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// The harness is waiting for an answer ([`RunQueue::answer`]).
pub const RUN_NEEDS_ANSWER: &str = "RUN_NEEDS_ANSWER";
/// A run left by an earlier process could not be confirmed stopped.
pub const RUN_UNCONFIRMED: &str = "RUN_UNCONFIRMED";
/// Ends the record of a run an earlier version started on a harness thread and the update cut off
/// mid-step: it may be partly done, so the next attempt is told so.
pub const RUN_CUT_OFF: &str = "RUN_CUT_OFF";
/// Marks the failure that used up a goal's retries; counting starts again after it.
const RUN_UNOBSERVED: &str = "RUN_UNOBSERVED";
const EXHAUSTED: &str = "EXHAUSTED: ";

/// Whether a goal's run failed with no harness left to try: the queue then holds it for the
/// owner with a [`RUN_FAILED`] detail. Any other hold waits for the owner's answer.
fn run_failed(cause: &str) -> Command {
    Command::OpenBlock {
        kind: BlockKind::RunFailed,
        reference: None,
        detail: Some(format!("{RUN_FAILED}: {cause}")),
    }
}

/// Whether the goal's run failed with no harness left to try.
pub async fn run_failed_for_good(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<bool, SupervisorError> {
    has_open_block(pool, goal_id, BlockKind::RunFailed).await
}

async fn has_open_block(
    pool: &SqlitePool,
    goal_id: &str,
    kind: BlockKind,
) -> Result<bool, SupervisorError> {
    let work = work_apply::load(pool, goal_id).await?;
    Ok(work.has_block(kind))
}

/// Whether `goal` failed for good, so nothing but a new goal gets past it: `degraded` with no
/// launch retry to come and no paired host that may still finish it, or held for a run that
/// failed with no harness left.
pub(crate) async fn failed_for_good(
    pool: &SqlitePool,
    goal: &SupervisorGoal,
) -> Result<bool, SupervisorError> {
    if goal.run_state != RunState::Degraded {
        return run_failed_for_good(pool, &goal.goal_id).await;
    }
    let paired = has_open_block(pool, &goal.goal_id, BlockKind::HostUnreachable).await?;
    Ok(!paired && !super::launch_retry_pending(pool, &goal.goal_id).await?)
}

/// Names the harness (and account, `''` for none) a goal asks to run on, inside the caller's
/// transaction. Without it the goal runs on the default harness.
pub async fn request_harness(
    conn: &mut SqliteConnection,
    goal_id: &str,
    harness_id: &str,
    account_id: &str,
) -> Result<(), SupervisorError> {
    pane_record::queue_choice(
        conn,
        goal_id,
        (&new_run_id(), harness_id, account_id),
        &now_rfc3339(),
    )
    .await
    .map_err(work_apply::store_error)?;
    Ok(())
}

fn response_key(goal_id: &str) -> String {
    format!("run_response:{goal_id}")
}

/// The final response of the goal's latest succeeded run, for its verification and its parent's
/// report.
pub async fn final_response(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Option<String>, SupervisorError> {
    Ok(
        sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(response_key(goal_id))
            .fetch_optional(pool)
            .await?,
    )
}

/// Whether `session` is the session of a hub run: its worker pane, or the thread of a run an
/// earlier build started. The run queue drives it; nothing else stops or grades it through agent
/// control.
pub(super) async fn is_run_thread(
    pool: &SqlitePool,
    session: &str,
) -> Result<bool, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_goal_runs
              WHERE fap_thread = ?
                AND (pane_request IS NOT NULL OR pane_guard IS NOT NULL OR pane_state IS NULL))",
    )
    .bind(session)
    .fetch_one(pool)
    .await?)
}

/// The goal is held: its `capacity` block names why, and tells the owner once its limit passes.
fn held(why: &str) -> Result<RunAdmission, SupervisorError> {
    Ok(RunAdmission::Waiting(format!("{RUN_HELD}{why}")))
}

fn guard_error(error: crate::error::HubError) -> SupervisorError {
    SupervisorError::Storage(error.to_string())
}

/// Marks a failure of a run nothing was typed for; the next attempt counts its agent as failed.
const NOT_SENT: &str = "NOT_SENT: ";

fn code_only(code: String) -> RunFailure {
    RunFailure {
        code,
        text: String::new(),
    }
}

/// The block of a run whose result cannot be read yet, and how long that is waited for.
/// Marks the target run of a send found by asking its daemon: no start reading names it.
const ASKED_RUN: &str = "asked:";
const STEER_UNANSWERED: &str = "STEER_UNANSWERED";
const SEND_UNANSWERED: &str = "SEND_UNANSWERED";
const RUN_UNANSWERED: &str = "RUN_UNANSWERED";
/// Daemons asked side by side, so one that is silent delays no other goal by more than its own ask.
const ASKS_AT_ONCE: usize = 16;

type Steer = (String, String, String, Option<String>, bool);
type Claimed = (
    String,
    String,
    Option<String>,
    bool,
    String,
    Option<String>,
    bool,
);
const RESULT_UNREAD: &str = "RUN_RESULT_UNREAD";
const RESULT_UNREAD_LIMIT_MS: i64 = 10 * 60 * 1000;

/// Returns `true` when a worker turn failure represents a recoverable provider usage/rate limit
/// (and NOT an overage billing refusal, which must stay fenced).
fn is_rate_limit_failure(code: &str, message: &str) -> bool {
    let signal = serde_json::json!({ "type": "provider_overage", "message": message });
    if crate::spend_guard::is_overage_signal(&signal) {
        return false;
    }
    let code_upper = code.trim().to_ascii_uppercase();
    if matches!(
        code_upper.as_str(),
        "QUOTA_EXCEEDED"
            | "RATE_LIMITED"
            | "RATE_LIMIT_EXCEEDED"
            | "USAGE_LIMIT_REACHED"
            | "TURN_RESULT_QUOTA_EXCEEDED"
    ) {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    [
        "hit your limit",
        "hit your usage limit",
        "usage limit reached",
        "usage limit exceeded",
        "usage_limit_reached",
        "rate limit reached",
        "rate limit exceeded",
        "rate_limit_exceeded",
        "rate_limit_error",
        "too many requests",
        "http 429",
        "status 429",
        "api error: 429",
        "quota exceeded",
        "quota exhausted",
        "resource_exhausted",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Extracts an optional epoch-ms or ISO-8601 reset timestamp from a failure message.
fn parse_reset_at_ms(message: &str) -> Option<i64> {
    static EPOCH_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)(?:["']?(?:resets?_?at|resets?At(?:Ms)?)["']?\s*[:=]\s*|\bresets?\s+at\s+)(\d{10,13})\b"#,
        )
        .expect("valid epoch regex")
    });
    if let Some(caps) = EPOCH_RE.captures(message) {
        if let Ok(raw) = caps[1].parse::<i64>() {
            return Some(if raw < 1_000_000_000_000 {
                raw.saturating_mul(1_000)
            } else {
                raw
            });
        }
    }
    static ISO_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(?::\d{2})?(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})\b",
        )
        .expect("valid iso regex")
    });
    if let Some(m) = ISO_RE.find(message) {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(m.as_str()) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}

/// A failed turn: one a provider limit stopped is no failed try.
fn failure(code: &str, message: &str) -> Outcome {
    let cause = format!("{code}: {message}");
    if is_rate_limit_failure(code, message) {
        Outcome::RateLimited {
            cause,
            reset_at_ms: parse_reset_at_ms(message),
        }
    } else {
        Outcome::Failed(cause)
    }
}

/// When a run a limit stopped is tried again.
fn rate_limit_retry_at(reset_at_ms: Option<i64>, now_ms: i64) -> i64 {
    reset_at_ms.map_or(now_ms + RATE_LIMIT_RETRY_MS, |at| {
        at.clamp(now_ms, now_ms + RATE_LIMIT_LONGEST_MS)
    })
}

/// The end of run `run_id` that `outcome` records; `None` while its turn goes on.
fn end_of(run_id: &str, outcome: TurnOutcome) -> Option<Outcome> {
    Some(match outcome {
        TurnOutcome::Running => return None,
        TurnOutcome::Finished { text, .. } => Outcome::Succeeded(text),
        TurnOutcome::Failed { code, message } => failure(&code, &message),
        TurnOutcome::Stopped => Outcome::Stopped("the run was stopped".into()),
        TurnOutcome::PaneGone => Outcome::Failed(format!(
            "{}: the pane of run {run_id} closed before its turn ended",
            pane::PANE_GONE
        )),
        TurnOutcome::Unknown { reason } => Outcome::Uncertain(format!(
            "the result of run {run_id} is not known: {}",
            reason.as_deref().unwrap_or("no reason given")
        )),
    })
}

fn left_live(run_id: &str) -> String {
    format!("run {run_id} may still be live and was not stopped")
}

/// The runs a task of this hub is following; the sweep leaves those alone.
#[derive(Debug, Clone, Default)]
pub struct LiveRuns(Arc<std::sync::Mutex<std::collections::HashSet<String>>>);

impl LiveRuns {
    fn set(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<String>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn enter(&self, run_id: &str) -> LiveRun {
        self.set().insert(run_id.to_owned());
        LiveRun {
            runs: self.clone(),
            run_id: run_id.to_owned(),
        }
    }

    #[must_use]
    pub fn holds(&self, run_id: &str) -> bool {
        self.set().contains(run_id)
    }
}

/// A run stays marked until this is dropped.
pub struct LiveRun {
    runs: LiveRuns,
    run_id: String,
}

impl Drop for LiveRun {
    fn drop(&mut self) {
        self.runs.set().remove(&self.run_id);
    }
}

fn new_run_id() -> String {
    format!("run-{}", uuid::Uuid::new_v4().simple())
}

/// The goal's waiting row, written when it has none.
async fn queued_run(conn: &mut SqliteConnection, goal_id: &str) -> Result<String, SupervisorError> {
    let find = "SELECT run_id FROM supervisor_goal_runs
                 WHERE goal_id = ? AND state = 'queued' AND instr(run_id, 'review:') <> 1";
    let found: Option<String> = sqlx::query_scalar(find)
        .bind(goal_id)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(run_id) = found {
        return Ok(run_id);
    }
    request_harness(conn, goal_id, "", "").await?;
    Ok(sqlx::query_scalar(find)
        .bind(goal_id)
        .fetch_one(&mut *conn)
        .await?)
}

/// The fixed part of a write scope entry: separators normalised, cut before the first pattern.
fn scope_path(entry: &str) -> Vec<&str> {
    entry
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .take_while(|part| !part.contains(['*', '?', '[', '{']))
        .collect()
}

/// Whether two write scopes can touch the same path. An empty scope writes nothing.
fn scopes_overlap(left: &[String], right: &[String]) -> bool {
    left.iter().any(|a| {
        let a = scope_path(a);
        right.iter().any(|b| {
            a.iter()
                .zip(scope_path(b))
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
        })
    })
}

/// An admitted, claimed run that [`RunQueue::execute`] has yet to start.
pub struct AdmittedRun {
    run_id: String,
    attempt: Attempt,
    _live: LiveRun,
    goal: SupervisorGoal,
    dispatch: Dispatch,
    harness: HarnessInfo,
    /// What the run is handed to use the account it asked for.
    account_env: Vec<(String, String)>,
    cause: Option<String>,
    changes: broadcast::Receiver<Change>,
    /// The run's pane, once one is known.
    pane: Option<pane::WorkerPane>,
    /// Requests of the run whose turns ran before the current one's.
    earlier: Vec<String>,
}

impl AdmittedRun {
    pub fn run_id(&self) -> &str {
        &self.run_id
    }
}

pub enum RunAdmission {
    Admitted(Box<AdmittedRun>),
    /// Not now, and why. Nothing was claimed.
    Waiting(String),
}

/// The failure of a run given up because its pane's command guard could not be armed (no hub
/// control socket yet). Temporary: it is no failed attempt, and says nothing about the agent.
pub const GUARD_WAIT: &str = "the command guard is not ready yet; the goal waits: ";
/// How long a goal waits after its first [`GUARD_WAIT`] before it is started again. Each further
/// wait in a row doubles the pause, up to [`GUARD_RETRY_MAX`]: a guard that never comes up (a
/// control socket that cannot be served) costs a few runs an hour, not one every few seconds.
const GUARD_RETRY: std::time::Duration = std::time::Duration::from_secs(10);
/// The longest pause between starts while the guard stays unavailable.
const GUARD_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// After this many waits in a row the owner is told, once (see [`guard_stalled`]).
pub(super) const GUARD_TELL_AFTER: u32 = 3;

/// Whether a run ended for want of a command guard.
pub(super) fn guard_wait(failure: Option<&str>) -> bool {
    failure.is_some_and(|failure| failure.starts_with(GUARD_WAIT))
}

/// The pause after `streak` guard waits in a row.
fn guard_pause(streak: u32) -> std::time::Duration {
    let doublings = streak.saturating_sub(1).min(16);
    GUARD_RETRY
        .saturating_mul(1 << doublings)
        .min(GUARD_RETRY_MAX)
}

/// Whether a run that ended with `failure` at `ended_at`, the newest of `streak` guard waits in a
/// row, was given up for want of a command guard less than its pause ago: its work starts again
/// only after that pause.
pub(super) fn guard_paused(failure: Option<&str>, ended_at: Option<&str>, streak: u32) -> bool {
    let Some(ended_at) = ended_at.filter(|_| guard_wait(failure)) else {
        return false;
    };
    let Ok(ended_at) = chrono::DateTime::parse_from_rfc3339(ended_at) else {
        return false;
    };
    let since = chrono::Utc::now().signed_duration_since(ended_at);
    since
        .to_std()
        .map_or(true, |since| since < guard_pause(streak))
}

/// The goals whose newest runs are at least [`GUARD_TELL_AFTER`] guard waits in a row: work that
/// cannot start because no command guard can be armed, the guard's last refusal with it.
pub async fn guard_stalled(pool: &SqlitePool) -> Result<Option<String>, SupervisorError> {
    // Only goals still open: a goal that ended or was cancelled after its waits no longer keeps
    // the stall true, so a later real outage is told again (m6).
    let waiting: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT r.goal_id FROM supervisor_goal_runs r
           JOIN supervisor_goals g ON g.goal_id = r.goal_id
          WHERE instr(r.failure, ?) = 1 AND g.run_state NOT IN ('completed', 'cancelled')",
    )
    .bind(GUARD_WAIT)
    .fetch_all(pool)
    .await?;
    for goal_id in waiting {
        let runs = latest_runs(pool, &goal_id).await?;
        let streak = runs
            .iter()
            .take_while(|(failure, _)| guard_wait(failure.as_deref()))
            .count();
        if streak >= GUARD_TELL_AFTER as usize {
            let why = runs[0].0.as_deref().unwrap_or_default();
            return Ok(Some(why.trim_start_matches(GUARD_WAIT).to_owned()));
        }
    }
    Ok(None)
}

/// The failure and end of a goal's newest ended runs (reviews aside), newest first.
async fn latest_runs(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Vec<(Option<String>, Option<String>)>, SupervisorError> {
    Ok(sqlx::query_as(
        "SELECT failure, ended_at FROM supervisor_goal_runs
          WHERE goal_id = ? AND state <> 'queued' AND instr(run_id, 'review:') <> 1
          ORDER BY attempt DESC LIMIT 16",
    )
    .bind(goal_id)
    .fetch_all(pool)
    .await?)
}

enum Outcome {
    /// With the harness's final response.
    Succeeded(String),
    Failed(String),
    /// A usage or rate limit of the provider stopped it: it waits for the reset and counts as no
    /// failed try.
    RateLimited {
        cause: String,
        reset_at_ms: Option<i64>,
    },
    Stopped(String),
    /// The start or the result is not known: the goal is held, never run again by itself.
    Uncertain(String),
}

/// The agents delegated work can run on and the panes it runs in, shared by the queue and the
/// reviews of finished work. Both come from the pane host, so work needs no other agent host.
#[derive(Clone, Default)]
pub struct Workers {
    panes: Option<Arc<PaneLauncher>>,
}

impl Workers {
    /// Runs work through `launcher` instead of the hub's installed one.
    pub fn with_panes(mut self, launcher: Arc<PaneLauncher>) -> Self {
        self.panes = Some(launcher);
        self
    }

    /// The launcher of worker panes; `None` before the pane host started.
    pub fn launcher(&self) -> Option<Arc<PaneLauncher>> {
        self.panes.clone().or_else(super::pane_host::launcher)
    }

    /// The agents installed on this computer, or why none can be listed now.
    pub async fn agents(&self) -> Result<Vec<HarnessInfo>, String> {
        let launcher = self.launcher().ok_or_else(|| NO_PANES.to_owned())?;
        launcher
            .host()
            .agents()
            .await
            .map_err(|error| error.to_string())
    }
}

/// Why work waits while no pane can be opened.
pub(super) const NO_PANES: &str = "the pane host has not started on this computer";

#[derive(Debug, Default)]
struct History {
    /// Harness of each failed run since the last success or exhaustion, oldest first, and
    /// whether the harness could not work at all ([`cannot_work`]).
    failed: Vec<(String, bool)>,
    cause: Option<String>,
    /// Harness and account of the latest run that started.
    last: Option<(String, String)>,
    /// Harness and account the waiting row asks for.
    requested: Option<(String, String)>,
}

#[derive(Clone)]
pub struct RunQueue {
    pub(super) live: LiveRuns,
    pool: SqlitePool,
    runtime: Arc<SupervisorRuntime>,
    workers: Workers,
    default_harness: Option<String>,
    /// How a daemon is asked about a send nobody answered, and this machine's host id.
    pub(super) control: Option<(Arc<dyn AgentControl>, String)>,
    /// Held from counting slots until the run row says `running`.
    admission: Arc<Mutex<()>>,
    /// Commands of live runs waiting for the owner, by question request id.
    commands: question::Commands,
    /// Told the goal id after each run's end is recorded.
    #[cfg(any(test, feature = "test-support"))]
    pub ended: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

impl RunQueue {
    pub fn new(pool: SqlitePool, runtime: Arc<SupervisorRuntime>) -> Self {
        Self {
            live: LiveRuns::default(),
            pool,
            runtime,
            workers: Workers::default(),
            default_harness: None,
            admission: Arc::new(Mutex::new(())),
            commands: question::Commands::default(),
            #[cfg(any(test, feature = "test-support"))]
            ended: None,
            control: None,
        }
    }

    /// Where this queue runs workers; delivery reviews run there too.
    pub(super) fn workers(&self) -> Workers {
        self.workers.clone()
    }

    /// Runs workers through `launcher` instead of the hub's installed one.
    pub fn with_panes(mut self, launcher: Arc<PaneLauncher>) -> Self {
        self.workers = self.workers.with_panes(launcher);
        self
    }

    /// Stops the worker pane `session` of a run: the interrupt, then the pane's exit.
    pub async fn stop_pane(&self, session: &str) -> Result<(), String> {
        let launcher = self.workers.launcher().ok_or_else(|| NO_PANES.to_owned())?;
        let request: Option<String> = sqlx::query_scalar(
            "SELECT COALESCE(pane_request, run_id) FROM supervisor_goal_runs
              WHERE fap_thread = ? ORDER BY attempt DESC LIMIT 1",
        )
        .bind(session)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        let request = request.unwrap_or_else(|| session.to_owned());
        // Keys that could not be sent leave the close to end the work.
        if let Err(error) = launcher
            .host()
            .interrupt(session, &format!("{request}:stop"))
            .await
        {
            tracing::warn!(%error, session, "a worker's interrupt failed; its pane is closed anyway");
        }
        launcher
            .stop(session)
            .await
            .map_err(|error| error.to_string())?;
        self.pane_closed(session)
            .await
            .map_err(|error| error.to_string())
    }

    /// Records that the pane `session` is gone.
    async fn pane_closed(&self, session: &str) -> Result<(), SupervisorError> {
        let mut conn = self.pool.acquire().await?;
        pane_record::close_session(&mut conn, session)
            .await
            .map_err(work_apply::store_error)
    }

    /// The harness of goals that name none; otherwise the first available one.
    pub fn with_default_harness(mut self, harness_id: impl Into<String>) -> Self {
        self.default_harness = Some(pane_agent(&harness_id.into()));
        self
    }

    /// Whether this goal's worker runs here: a local worker with no session yet, or one this
    /// queue started. A terminal session bound by the owner is not.
    pub async fn owns(
        &self,
        binding: &ExecutionBinding,
        local_host: &str,
    ) -> Result<bool, SupervisorError> {
        if binding.kind != ExecutionKind::Pty || binding.host_id != local_host {
            return Ok(false);
        }
        match &binding.provider_session_id {
            Some(session) => is_run_thread(&self.pool, session).await,
            None => Ok(true),
        }
    }

    /// Passes the owner's answer to a guarded command a live run of `goal_id` waits on. A
    /// harness question is a prompt in the worker's pane and is answered there.
    pub async fn answer(
        &self,
        goal_id: &str,
        request_id: &str,
        answer: Value,
    ) -> Result<question::Answered, SupervisorError> {
        self.answer_command(goal_id, request_id, &answer).await
    }

    /// Records why a goal waits, on its `queued` row.
    pub async fn note_queued(&self, goal_id: &str, reason: &str) -> Result<(), SupervisorError> {
        let mut tx = self.pool.begin_write().await?;
        let run_id = queued_run(&mut tx, goal_id).await?;
        sqlx::query("UPDATE supervisor_goal_runs SET queued_reason = ? WHERE run_id = ?")
            .bind(reason)
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Claims `dispatch` for a run when a slot is free for it.
    pub async fn admit(
        &self,
        goal: &SupervisorGoal,
        dispatch: &Dispatch,
    ) -> Result<RunAdmission, SupervisorError> {
        let Some(launcher) = self.workers.launcher() else {
            return Ok(RunAdmission::Waiting(format!("{RUN_QUEUED}: {NO_PANES}")));
        };
        let harnesses = match launcher.host().agents().await {
            Ok(harnesses) => harnesses,
            Err(error) => {
                return Ok(RunAdmission::Waiting(format!(
                    "{RUN_QUEUED}: the installed agents could not be listed: {error}"
                )))
            }
        };
        let _admission = self.admission.lock().await;
        let history = self.history(&goal.goal_id).await?;
        let (harness_id, account) = match self.choose(&history, &harnesses) {
            Ok(choice) => choice,
            Err(reason) => {
                // The listing answered and names nothing to start: that waits until the owner acts.
                let listed = why_none(&harnesses, &history.failed);
                return Ok(RunAdmission::Waiting(format!(
                    "{RUN_QUEUED}: {reason} ({listed})"
                )));
            }
        };
        let Some(harness) = harnesses.into_iter().find(|info| info.id == harness_id) else {
            return held(&format!("harness {harness_id} is not registered"));
        };
        if !harness.available {
            let why = harness
                .unavailable_reason
                .as_deref()
                .unwrap_or("no reason given");
            return held(&format!("harness {harness_id} is unavailable: {why}"));
        }
        if let Err(refusal) = launcher.host().check_agent(&harness_id, None, None) {
            return held(&format!(
                "harness {harness_id} cannot run in a pane: {refusal}"
            ));
        }
        let account_env = if account.is_empty() {
            Vec::new()
        } else {
            match launcher.host().account_env(&harness_id, &account).await {
                Ok(env) => env,
                Err(error) => {
                    return held(&format!("harness {harness_id} cannot sign in: {error}"));
                }
            }
        };
        let goal_id = Some(goal.goal_id.as_str());
        let reason = match crate::spend_guard::hold(&self.pool, &harness_id, goal_id)
            .await
            .map_err(guard_error)?
        {
            Some(reason) => Some(reason),
            None => {
                crate::spend_guard::model_for(&self.pool, goal_id, &harness_id, &harness.models)
                    .await
                    .map_err(guard_error)?
                    .err()
            }
        };
        if let Some(reason) = reason {
            return held(&reason);
        }
        if let Some(reason) = self.slot_hold(&harness_id, &account).await? {
            return Ok(RunAdmission::Waiting(format!("{RUN_QUEUED}: {reason}")));
        }
        if self.guard_waiting(&goal.goal_id).await? {
            return Ok(RunAdmission::Waiting(format!(
                "{RUN_QUEUED}: the command guard of a new pane cannot be armed yet"
            )));
        }
        if let Some(sibling) = self.writing_sibling(&goal.goal_id).await? {
            return Ok(RunAdmission::Waiting(format!(
                "{RUN_QUEUED}: goal {sibling} is writing the same paths"
            )));
        }
        // Subscribe before the claim, so no hold committed after it is missed.
        let changes = self.runtime.changes().subscribe();
        let run_id = new_run_id();
        // Marked before the claim commits, so the sweep never takes it for a left-over.
        let live = self.live.enter(&run_id);
        let command = Command::Claim {
            run_id: run_id.clone(),
            harness_id,
            account_id: account,
        };
        let commands = work_apply::claiming(&self.pool, &goal.goal_id, command).await?;
        let applied = work_apply::apply(&self.pool, &self.runtime, &goal.goal_id, commands)
            .await
            .map_err(work_apply::store_error)?;
        let Some(attempt) = applied.goals.first().and_then(|work| {
            work.attempt().map(|claimed| Attempt {
                request: claimed.request,
                generation: claimed.generation,
                run_id: run_id.clone(),
            })
        }) else {
            return held("the claim left no attempt");
        };
        let claimed = {
            let mut conn = self.pool.acquire().await?;
            super::require_dispatch(&mut conn, &dispatch.request_id).await?
        };
        Ok(RunAdmission::Admitted(Box::new(AdmittedRun {
            run_id,
            goal: goal.clone(),
            dispatch: claimed,
            attempt,
            _live: live,
            harness,
            account_env,
            cause: history.cause,
            changes,
            pane: None,
            earlier: Vec::new(),
        })))
    }

    async fn history(&self, goal_id: &str) -> Result<History, SupervisorError> {
        let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT state, harness_id, account_id, failure FROM supervisor_goal_runs
              WHERE goal_id = ? AND instr(run_id, 'review:') <> 1 ORDER BY attempt",
        )
        .bind(goal_id)
        .fetch_all(&self.pool)
        .await?;
        let mut history = History::default();
        for (state, harness, account, failure) in rows {
            // A run an earlier build queued names the earlier host's harness id.
            let harness = if harness.is_empty() {
                harness
            } else {
                pane_agent(&harness)
            };
            if state == "queued" {
                history.requested =
                    Some((harness, account)).filter(|(harness, _)| !harness.is_empty());
                continue;
            }
            history.last = Some((harness.clone(), account));
            // An end the hub never saw: the step may be partly done.
            let failure = match failure {
                Some(code) if code == RUN_UNOBSERVED => Some(format!(
                    "{RUN_CUT_OFF}: the earlier run was not seen to end"
                )),
                other => other,
            };
            let unsent = failure.as_deref().is_some_and(|f| f.starts_with(NOT_SENT));
            let exhausted = failure.as_deref().is_some_and(|f| f.starts_with(EXHAUSTED));
            if state == "succeeded" || exhausted {
                history.failed.clear();
                history.cause = None;
            } else if state == "failed" || unsent {
                let unusable = failure.as_deref().is_some_and(cannot_work);
                history.failed.push((harness, unusable));
                history.cause = failure;
            } else if failure
                .as_deref()
                .is_some_and(|f| f.starts_with(RUN_CUT_OFF))
            {
                history.cause = failure;
            }
        }
        Ok(history)
    }

    /// The harness and account of the next run, or why none can be named now.
    fn choose(
        &self,
        history: &History,
        harnesses: &[HarnessInfo],
    ) -> Result<(String, String), String> {
        let same_account = |harness: &str| {
            history
                .last
                .as_ref()
                .filter(|(last, _)| last == harness)
                .map(|(_, account)| account.clone())
                .unwrap_or_default()
        };
        match history.failed.as_slice() {
            [] => {
                if let Some(requested) = &history.requested {
                    return Ok(requested.clone());
                }
                if let Some(last) = &history.last {
                    return Ok(last.clone());
                }
                self.default_harness
                    .clone()
                    .or_else(|| harnesses.iter().find(|h| h.available).map(|h| h.id.clone()))
                    .map(|harness| (harness, String::new()))
                    .ok_or_else(|| "no harness is available".to_owned())
            }
            failed => next_harness(harnesses, failed)
                .map(|harness| {
                    let account = same_account(&harness);
                    (harness, account)
                })
                .ok_or_else(|| "no other harness is available".to_owned()),
        }
    }

    async fn slot_hold(
        &self,
        harness: &str,
        account: &str,
    ) -> Result<Option<String>, SupervisorError> {
        // Limits and runs saved under the earlier host's harness ids count as the agent they
        // name ([`pane_agent`]).
        let limits: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT harness_id, account_id, max_running FROM supervisor_harness_limits
              WHERE account_id IN ('', ?)",
        )
        .bind(account)
        .fetch_all(&self.pool)
        .await?;
        let running: Vec<(String, String)> = sqlx::query_as(
            "SELECT harness_id, account_id FROM supervisor_goal_runs
              WHERE state = 'running' OR run_id IN
                    (SELECT run_id FROM supervisor_dispatches
                      WHERE state = 'claimed' AND run_id IS NOT NULL)",
        )
        .fetch_all(&self.pool)
        .await?;
        for (_, scope, max) in limits
            .into_iter()
            .filter(|(limited, _, _)| pane_agent(limited) == harness)
        {
            let running = running
                .iter()
                .filter(|(ran, ran_account)| {
                    pane_agent(ran) == harness && (scope.is_empty() || *ran_account == scope)
                })
                .count() as i64;
            if running >= max {
                let account = if scope.is_empty() {
                    String::new()
                } else {
                    format!(" account {scope}")
                };
                return Ok(Some(format!(
                    "harness {harness}{account} already runs its limit of {max}"
                )));
            }
        }
        Ok(None)
    }

    /// Whether the goal's latest run was given up because its pane's command guard could not be
    /// armed, less than its pause ago: it starts again only after that pause.
    async fn guard_waiting(&self, goal_id: &str) -> Result<bool, SupervisorError> {
        let runs = latest_runs(&self.pool, goal_id).await?;
        let streak = runs
            .iter()
            .take_while(|(failure, _)| guard_wait(failure.as_deref()))
            .count();
        Ok(runs.first().is_some_and(|(failure, ended_at)| {
            guard_paused(failure.as_deref(), ended_at.as_deref(), streak as u32)
        }))
    }

    /// A running sibling of the same parent whose write scope overlaps this goal's.
    async fn writing_sibling(&self, goal_id: &str) -> Result<Option<String>, SupervisorError> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT s.child_goal_id, mine.write_scope, s.write_scope
               FROM supervisor_goal_parts mine
               JOIN supervisor_goal_parts s
                 ON s.parent_goal_id = mine.parent_goal_id AND s.child_goal_id <> mine.child_goal_id
               JOIN supervisor_goal_runs r ON r.goal_id = s.child_goal_id
                AND (r.state = 'running' OR r.run_id IN
                     (SELECT run_id FROM supervisor_dispatches
                       WHERE state = 'claimed' AND run_id IS NOT NULL))
              WHERE mine.child_goal_id = ?",
        )
        .bind(goal_id)
        .fetch_all(&self.pool)
        .await?;
        let scope = |json: &str| {
            serde_json::from_str::<Vec<String>>(json).map_err(|error| {
                SupervisorError::Invalid(format!("a write scope is unreadable: {error}"))
            })
        };
        for (sibling, mine, theirs) in rows {
            if scopes_overlap(&scope(&mine)?, &scope(&theirs)?) {
                return Ok(Some(sibling));
            }
        }
        Ok(None)
    }

    /// Prepares the goal's own worktree, starts the run in its pane and follows it to its recorded
    /// end. The end is stored before the pane closes; a failed or uncertain run keeps its pane.
    pub async fn execute(self, mut run: AdmittedRun) {
        let outcome = self.drive(&mut run).await;
        let goal_id = run.goal.goal_id.clone();
        if let Err(error) = self.close_question(&run.goal, "the run ended").await {
            tracing::error!(%error, %goal_id, "an unanswered question was not reported closed");
        }
        if let Some(outcome) = outcome {
            let close = matches!(outcome, Outcome::Succeeded(_) | Outcome::Stopped(_));
            match self.finish(&run.run_id, &goal_id, outcome).await {
                Ok(_) => self.settle_pane(&run, close).await,
                Err(error) => {
                    tracing::error!(%error, %goal_id, run_id = %run.run_id, "the end of a run was not recorded");
                    // The pane stays recorded open, so the next sweep reads the result again.
                    if let Some(pane) = &run.pane {
                        pane.keep();
                    }
                }
            }
        }
        self.runtime.revocations().forget(&run.dispatch.request_id);
        self.runtime.changes().announce(&goal_id);
        self.runtime.poke_wakes();
        self.runtime.poke_dispatcher();
        #[cfg(any(test, feature = "test-support"))]
        if let Some(ended) = &self.ended {
            let _ = ended.send(goal_id);
        }
    }

    /// Closes the run's pane, or keeps it for the owner, and records which.
    async fn settle_pane(&self, run: &AdmittedRun, close: bool) {
        let Some(pane) = &run.pane else {
            return;
        };
        let state = if close {
            match pane.close().await {
                Ok(()) => pane_record::PaneState::Closed,
                Err(error) => {
                    tracing::warn!(%error, run_id = %run.run_id, "a finished worker pane was not closed; it is left for the owner");
                    pane_record::PaneState::Kept
                }
            }
        } else {
            pane.keep();
            pane_record::PaneState::Kept
        };
        self.set_pane(&run.run_id, state, pane.conversation()).await;
    }

    async fn set_pane(&self, run_id: &str, state: PaneState, conversation: Option<&str>) {
        let recorded = async {
            let mut conn = self.pool.acquire().await?;
            pane_record::set_pane_state(&mut conn, run_id, state, conversation)
                .await
                .map_err(work_apply::store_error)
        };
        if let Err(error) = recorded.await {
            tracing::warn!(%error, %run_id, ?state, "the state of a worker pane was not recorded");
        }
    }

    /// Gives up a pane nothing was typed into, and records what became of it.
    async fn discard(&self, run_id: &str, opened: pane::Opened) {
        if opened.discard().await {
            self.set_pane(run_id, pane_record::PaneState::Closed, None)
                .await;
            return;
        }
        self.release_pane(run_id).await;
    }

    /// A pane recorded open that was handed nothing holds no worker.
    async fn release_pane(&self, run_id: &str) {
        let released = async {
            let mut conn = self.pool.acquire().await?;
            pane_record::release_open(&mut conn, run_id)
                .await
                .map_err(work_apply::store_error)
        };
        if let Err(error) = released.await {
            tracing::warn!(%error, %run_id, "an unused worker pane was not released");
        }
    }

    /// What the run is started with, and its message.
    async fn request_of(
        &self,
        run: &AdmittedRun,
    ) -> Result<(pane::WorkerSpec, String), SupervisorError> {
        let lane: Option<(String, String)> =
            sqlx::query_as("SELECT cwd, title FROM lanes WHERE key = ?")
                .bind(&run.goal.lane_key)
                .fetch_optional(&self.pool)
                .await?;
        let (cwd, title) = lane.ok_or_else(|| SupervisorError::NotFound {
            kind: "lane",
            id: run.goal.lane_key.clone(),
        })?;
        // A cron goal fixes the live checkout its verifier runs; every other goal gets its own tree.
        let tree = if super::system_work::is_cron_goal(&self.pool, &run.goal.goal_id).await? {
            None
        } else {
            crate::lanes::worktree::create(&self.pool, &run.goal.lane_key, &cwd)
                .await
                .map_err(|error| {
                    SupervisorError::Storage(format!("the worktree was not created: {error}"))
                })?
        };
        let cwd = tree.unwrap_or(cwd);
        let instruction =
            super::admission::for_send(&self.pool, &run.goal.lane_key, &run.dispatch.instruction)
                .await?;
        let mut prompt = super::admission::for_hub_run(&instruction);
        prompt.push_str(&self.merge_parts(&run.goal, &cwd).await?);
        if let Some(cause) = &run.cause {
            prompt.push_str(&if cause.starts_with(RUN_CUT_OFF) {
                "\n\nAn update cut the previous attempt at this work off while it ran, so it may be partly done. Check first what is already done and keep it; do not repeat a step whose effect is already there.".to_owned()
            } else {
                format!(
                    "\n\nThe previous attempt at this work failed: {cause}\nDeal with that cause; keep what is already done."
                )
            });
        }
        // The owner's pin on the lane first, then the hub-wide lane model.
        let model = match crate::spend_guard::pinned_model(&self.pool, &run.goal.lane_key)
            .await
            .map_err(guard_error)?
        {
            Some(model) => Some(model),
            None => crate::spend_guard::hub_model_for(
                &self.pool,
                &run.harness.id,
                &run.harness.models,
                super::lane_launch::pinned_model(),
            )
            .await
            .map_err(guard_error)?,
        };
        // The daemon names the pane to `lane_report` and `lane_ask` (`FERRYX_SESSION_ID`, its own
        // session id), which the run records as its pane before the work is handed over.
        let env: BTreeMap<String, String> = run.account_env.iter().cloned().collect();
        let (reuse, resume) = self.continued(run).await?;
        let owner_ordered = vault_for(&self.pool, &run.goal.goal_id).await?;
        let spec = pane::WorkerSpec {
            request_id: run.run_id.clone(),
            agent: run.harness.id.clone(),
            cwd,
            role: PaneRole::Worker,
            title: format!("{title} ({})", run.goal.goal_id),
            env,
            vault: owner_ordered,
            memory: worker_memory(owner_ordered),
            args: Vec::new(),
            model,
            effort: None,
            permission: None,
            resume,
            reuse,
            goal_id: Some(run.goal.goal_id.clone()),
        };
        Ok((spec, prompt))
    }

    /// What the run continues of the goal's latest attempt, when that ran on the same harness and
    /// the harness can continue a conversation: its kept pane while the agent is still in it
    /// (session and guard), else its conversation in a new pane.
    async fn continued(
        &self,
        run: &AdmittedRun,
    ) -> Result<(Option<(String, String)>, Option<String>), SupervisorError> {
        if !run.harness.resume {
            return Ok((None, None));
        }
        type Last = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let last: Option<Last> = sqlx::query_as(
            "SELECT harness_id, fap_thread, pane_guard, pane_conversation, pane_state
               FROM supervisor_goal_runs
              WHERE goal_id = ? AND run_id <> ? AND state <> 'queued'
                AND instr(run_id, 'review:') <> 1
              ORDER BY attempt DESC LIMIT 1",
        )
        .bind(&run.goal.goal_id)
        .bind(&run.run_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some((harness, session, guard, conversation, state)) = last else {
            return Ok((None, None));
        };
        if harness != run.harness.id {
            return Ok((None, None));
        }
        if let (Some("kept"), Some(session), Some(guard)) = (state.as_deref(), session, guard) {
            // Its agent may have left since: an exit ends a run as well, and a daemon that
            // restarted brings the pane back without one. A pane that cannot be read is not given up.
            let left = match self.workers.launcher() {
                Some(launcher) => matches!(
                    launcher.host().read(&session).await,
                    Ok(reading) if reading.as_ref().is_none_or(|reading| !reading.agent_alive())
                ),
                None => false,
            };
            if !left {
                return Ok((Some((session, guard)), None));
            }
        }
        Ok((None, conversation))
    }

    /// Brings the work of the parts this part waited for into its own checkout `tree` and tells
    /// the worker about it; empty when it waited for none. Merging again changes nothing. The
    /// split goal itself is put together by [`super::parts_finish::integrate`].
    async fn merge_parts(
        &self,
        goal: &SupervisorGoal,
        tree: &str,
    ) -> Result<String, SupervisorError> {
        let branches: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT done.branch FROM supervisor_waits w
               JOIN supervisor_goals g ON g.goal_id = w.child_goal_id
               JOIN lane_owned_worktrees done ON done.lane_key = g.lane_key
               JOIN lane_owned_worktrees own ON own.lane_key = ? AND own.repo = done.repo
              WHERE w.goal_id = ? AND w.kind = 'child_goal' AND w.state = 'satisfied'
                AND EXISTS(SELECT 1 FROM supervisor_goal_parts p WHERE p.child_goal_id = w.goal_id)
                AND done.branch IS NOT NULL AND own.branch IS NOT NULL
              ORDER BY done.branch",
        )
        .bind(&goal.lane_key)
        .bind(&goal.goal_id)
        .fetch_all(&self.pool)
        .await?;
        if branches.is_empty() {
            return Ok(String::new());
        }
        let refused = crate::lanes::worktree::merge_branches(std::path::Path::new(tree), &branches)
            .await
            .map_err(|error| {
                SupervisorError::Storage(format!("the finished parts were not merged: {error}"))
            })?;
        let mut note = format!(
            "\n\nThe parts before this one are finished on the branches {}. Their work is merged into your starting directory.",
            branches.join(", ")
        );
        if !refused.is_empty() {
            note.push_str(&format!(
                " Except {}: git could not merge it. Merge it first, keep what both sides meant, and commit.",
                refused.join(", ")
            ));
        }
        Ok(note)
    }

    /// `None` when the claim was released before anything was sent.
    async fn drive(&self, run: &mut AdmittedRun) -> Option<Outcome> {
        let Some(launcher) = self.workers.launcher() else {
            return Some(Outcome::Failed(NO_PANES.to_owned()));
        };
        let (spec, prompt) = match self.request_of(run).await {
            Ok(request) => request,
            Err(error) => return Some(Outcome::Failed(error.to_string())),
        };
        if let Err(error) = self.launching(run, &spec).await {
            return Some(Outcome::Failed(format!(
                "the launch was not recorded: {error}"
            )));
        }
        let start = match pane::open(&launcher, spec).await {
            Ok(opened) => {
                // A hub that stops from here on finds the pane by its record ([`Self::recover`]).
                if let Err(error) = self.opened(run, opened.pane()).await {
                    self.discard(&run.run_id, opened).await;
                    return Some(Outcome::Failed(format!(
                        "the pane was not recorded: {error}"
                    )));
                }
                // The last check, and the durable record that typing begins: without it a
                // restart knows nothing was typed.
                if let Err(error) = self.handing(run).await {
                    self.discard(&run.run_id, opened).await;
                    return Some(Outcome::Stopped(error.to_string()));
                }
                pane::hand(opened, &prompt).await
            }
            Err(start) => start,
        };
        let mut pane = match start {
            pane::Start::Started(pane) => pane,
            // No hub control socket yet (a hub that is still starting): the run is given up
            // without counting against the goal or its agent, and the goal waits its turn again.
            pane::Start::Refused(error) if error.code == super::pane_host::GUARD_UNAVAILABLE => {
                self.release_pane(&run.run_id).await;
                return Some(Outcome::Stopped(format!("{GUARD_WAIT}{error}")));
            }
            pane::Start::Refused(error) => {
                self.release_pane(&run.run_id).await;
                return Some(Outcome::Failed(error.to_string()));
            }
            pane::Start::Uncertain { pane, why } => {
                if let Some(pane) = pane {
                    if let Err(error) = self.started(run, &pane).await {
                        tracing::warn!(%error, run_id = %run.run_id, "the pane of an uncertain start was not recorded");
                    }
                    run.pane = Some(pane);
                }
                return Some(Outcome::Uncertain(why));
            }
        };
        if let Err(error) = self.started(run, &pane).await {
            if let Err(stop) = pane.stop().await {
                tracing::warn!(error = %stop, run_id = %run.run_id, "a worker whose start was not recorded was not stopped");
                run.pane = Some(pane);
                return Some(Outcome::Uncertain(format!(
                    "the start was not recorded ({error}) and the worker was not stopped ({stop})"
                )));
            }
            return Some(Outcome::Failed(format!(
                "the start was not recorded: {error}"
            )));
        }
        let outcome = self.follow(run, &mut pane).await;
        run.pane = Some(pane);
        Some(outcome)
    }

    /// Follows the started run until its turn ends or the run is stopped.
    async fn follow(&self, run: &mut AdmittedRun, pane: &mut pane::WorkerPane) -> Outcome {
        if self.apply_changes(run, pane).await {
            return Outcome::Stopped("the run was stopped".into());
        }
        let mut failures = 0;
        let mut conversation = pane.conversation().map(str::to_owned);
        loop {
            let event = tokio::select! {
                read = pane.poll(&mut failures) => Ok(read),
                change = run.changes.recv() => Err(change),
            };
            match event {
                Ok(Ok(None)) => {
                    if pane.conversation() != conversation.as_deref() {
                        conversation = pane.conversation().map(str::to_owned);
                        self.note_conversation(&run.run_id, conversation.as_deref())
                            .await;
                    }
                }
                // B-B2: the owner is asked to answer the agent's own dialog and the run goes on.
                // Once he answers it in the pane the queue types the work, which is followed
                // and settled here: it runs once, and the goal needs no resume.
                Ok(Ok(Some(pane::Ended::StartDialog(why)))) => {
                    let question = crate::locale::text(
                        &format!("워커가 작업을 받기 전에 에이전트 자체의 확인 창에서 멈췄습니다. 이 컴퓨터의 Ferryx에서 그 터미널을 열어 답해 주세요. 답하면 작업이 자동으로 시작됩니다.\n({why})"),
                        &format!("{why}. The task starts by itself once it is answered."),
                    );
                    if let Err(error) = self
                        .ask_owner(&run.run_id, &run.goal.goal_id, &question)
                        .await
                    {
                        tracing::warn!(%error, run_id = %run.run_id, "a worker's start dialog was not told to the owner");
                    }
                }
                Ok(Ok(Some(ended))) => {
                    pane.keep();
                    return self.ended(run, pane, ended).await;
                }
                Ok(Err(why)) => {
                    pane.keep();
                    self.count_turns(run, pane, None).await;
                    return Outcome::Uncertain(why);
                }
                Err(change) => {
                    let mine = match change {
                        Ok(Change::Goal(goal_id)) => goal_id == run.goal.goal_id,
                        Ok(Change::Converse(_)) => false,
                        Err(broadcast::error::RecvError::Lagged(_)) => true,
                        Err(broadcast::error::RecvError::Closed) => false,
                    };
                    if mine && self.apply_changes(run, pane).await {
                        self.count_turns(run, pane, None).await;
                        return Outcome::Stopped("the run was stopped".into());
                    }
                }
            }
        }
    }

    /// The run's outcome from how its turn ended, with its usage recorded.
    async fn ended(
        &self,
        run: &AdmittedRun,
        pane: &pane::WorkerPane,
        ended: pane::Ended,
    ) -> Outcome {
        let usage = match &ended {
            pane::Ended::Settled(TurnOutcome::Finished { usage, .. }) => *usage,
            _ => None,
        };
        self.count_turns(run, pane, usage).await;
        match ended {
            pane::Ended::Settled(TurnOutcome::Finished { text, .. }) => {
                let observed =
                    crate::spend_guard::observe_success(&self.pool, &run.goal.goal_id, false);
                if let Err(error) = observed.await {
                    tracing::warn!(%error, run_id = %run.run_id, "the quota block of a lane was not lifted");
                }
                Outcome::Succeeded(text)
            }
            pane::Ended::Settled(TurnOutcome::Failed { code, message }) => {
                let observed = crate::spend_guard::observe_failure(
                    &self.pool,
                    &run.harness.id,
                    Some(run.goal.goal_id.as_str()),
                    &message,
                );
                if let Err(error) = observed.await {
                    tracing::warn!(%error, run_id = %run.run_id, "a failed run was not read for a spend signal");
                }
                failure(&code, &message)
            }
            pane::Ended::Settled(TurnOutcome::Stopped) => {
                Outcome::Stopped("the run was stopped".into())
            }
            pane::Ended::Settled(TurnOutcome::Unknown { reason }) => Outcome::Uncertain(format!(
                "the result of run {} is not known: {}",
                run.run_id,
                reason.as_deref().unwrap_or("no reason given")
            )),
            pane::Ended::Settled(TurnOutcome::Running | TurnOutcome::PaneGone) => {
                Outcome::Uncertain(format!("run {} reported no end", run.run_id))
            }
            pane::Ended::Gone(why) => Outcome::Failed(format!("{}: {why}", pane::PANE_GONE)),
            pane::Ended::TimedOut => {
                Outcome::Failed(format!("run {} passed its deadline", run.run_id))
            }
            // Held for the owner with the pane kept: only he can answer the agent's own dialog.
            pane::Ended::StartDialog(why) => Outcome::Uncertain(why),
        }
    }

    /// Records each turn the run typed, once: the current request with `usage` (`None` is unknown)
    /// and every earlier one that ran as a turn of its own.
    async fn count_turns(&self, run: &AdmittedRun, pane: &pane::WorkerPane, usage: Option<u64>) {
        let goal = Some(run.goal.goal_id.as_str());
        let host = self.workers.launcher();
        for earlier in &run.earlier {
            let tokens = match &host {
                Some(launcher) => match launcher.host().turn_result(earlier).await {
                    Ok(TurnOutcome::Finished { usage, .. }) => usage,
                    Ok(_) => None,
                    Err(error) => {
                        tracing::warn!(%error, request = %earlier, "the usage of an earlier turn was not read");
                        None
                    }
                },
                None => None,
            };
            if let Err(error) =
                record_turn(&self.pool, earlier, goal, &run.harness.id, tokens).await
            {
                tracing::warn!(%error, request = %earlier, "the usage of a run's turn was not recorded");
            }
        }
        if let Err(error) =
            record_turn(&self.pool, pane.request(), goal, &run.harness.id, usage).await
        {
            tracing::warn!(%error, run_id = %run.run_id, "run usage was not recorded");
        }
    }

    async fn note_conversation(&self, run_id: &str, conversation: Option<&str>) {
        let noted =
            sqlx::query("UPDATE supervisor_goal_runs SET pane_conversation = ? WHERE run_id = ?")
                .bind(conversation)
                .bind(run_id)
                .execute(&self.pool)
                .await;
        if let Err(error) = noted {
            tracing::warn!(%error, run_id, "the conversation of a worker was not recorded");
        }
    }

    /// Records the launch request before the launch, so a later hub knows a pane may exist.
    async fn launching(
        &self,
        run: &AdmittedRun,
        spec: &pane::WorkerSpec,
    ) -> Result<(), SupervisorError> {
        let launch = pane::launch_request(&run.run_id);
        let mut conn = self.pool.acquire().await?;
        pane_record::record_launch(
            &mut conn,
            &run.run_id,
            pane_record::Launch {
                launch: &launch,
                request: Some(&run.run_id),
                cwd: Some(&spec.cwd),
            },
        )
        .await
        .map_err(work_apply::store_error)
    }

    /// Records the pane opened for the run before the work is handed to it, so a hub that stops in
    /// between finds it again: [`Self::recover`] stops a turn it may have started and closes it,
    /// or holds the goal for the owner.
    async fn opened(
        &self,
        run: &AdmittedRun,
        pane: &pane::WorkerPane,
    ) -> Result<(), SupervisorError> {
        let mut tx = self.pool.begin_write().await?;
        Self::own_pane(&mut tx, run, pane).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Makes `pane` the open pane of `run`: a kept pane handed this attempt's work belongs to
    /// this run now.
    async fn own_pane(
        conn: &mut SqliteConnection,
        run: &AdmittedRun,
        pane: &pane::WorkerPane,
    ) -> Result<(), SupervisorError> {
        let record = pane_record::Pane {
            session: pane.session_id(),
            guard: Some(pane.guard_id()),
            conversation: pane.conversation(),
        };
        pane_record::record_pane(conn, &run.run_id, record)
            .await
            .map_err(work_apply::store_error)
    }

    async fn handing(&self, run: &AdmittedRun) -> Result<(), SupervisorError> {
        let request_id = &run.dispatch.request_id;
        self.runtime
            .revocations()
            .check_before_typing(request_id)
            .map_err(|why| SupervisorError::Invalid(why.to_owned()))?;
        let mut tx = self.pool.begin_write().await?;
        if work_apply::claim_expired(&mut tx, request_id).await? {
            return Err(SupervisorError::Invalid(
                work_apply::CLAIM_EXPIRED.to_owned(),
            ));
        }
        if let Some(why) = super::claim_moved(&mut tx, request_id).await?.2 {
            return Err(SupervisorError::Invalid(why));
        }
        pane_record::record_handed(&mut tx, &run.run_id, &now_rfc3339())
            .await
            .map_err(work_apply::store_error)?;
        tx.commit().await?;
        Ok(())
    }

    async fn started(
        &self,
        run: &AdmittedRun,
        pane: &pane::WorkerPane,
    ) -> Result<(), SupervisorError> {
        let mut tx = self.pool.begin_write().await?;
        Self::own_pane(&mut tx, run, pane).await?;
        tx.commit().await?;
        work_apply::started(
            &self.pool,
            &self.runtime,
            &run.goal.goal_id,
            &run.attempt,
            (&run.run_id, pane.session_id()),
        )
        .await
        .map_err(work_apply::store_error)?;
        super::dispatcher::record_dispatch_turn(&self.pool, &run.goal.lane_key, &run.dispatch)
            .await;
        Ok(())
    }

    async fn stop_if_held(&self, goal_id: &str, pane: &pane::WorkerPane) -> bool {
        match work_apply::load(&self.pool, goal_id).await {
            // A pause or a cancel stops the worker; any other block leaves it working.
            Ok(work) if work.has_pause() || work.phase == Phase::Cancelled => {
                stop_worker(pane).await
            }
            Ok(_) => false,
            Err(error) => {
                tracing::warn!(%error, goal_id, "the goal of a run was not read");
                false
            }
        }
    }

    /// Brings a live run up to what happened to its goal: an owner hold stops it, a correction
    /// reaches it. True once the run was stopped.
    async fn apply_changes(&self, run: &mut AdmittedRun, pane: &mut pane::WorkerPane) -> bool {
        if self.stop_if_held(&run.goal.goal_id, pane).await {
            return true;
        }
        match self.correct_live(run, pane).await {
            Ok(stopped) => stopped,
            Err(error) => {
                // The correction stays queued and is taken on the next change or after the run.
                tracing::warn!(%error, goal_id = %run.goal.goal_id, "a correction did not reach the live run");
                false
            }
        }
    }

    /// Steers a queued correction into the run when its harness can take one, which makes the
    /// correction the run's dispatch and its request the one whose result counts; otherwise stops
    /// the run, and the next one gets the stopped instruction together with the correction. True
    /// once the run was stopped.
    ///
    /// The store records the steer before a byte is typed. One whose outcome was never recorded
    /// is an unknown send when the run ends, and its request is never typed again.
    async fn correct_live(
        &self,
        run: &mut AdmittedRun,
        pane: &mut pane::WorkerPane,
    ) -> Result<bool, SupervisorError> {
        let goal_id = run.goal.goal_id.clone();
        let work = work_apply::load(&self.pool, &goal_id).await?;
        // While a send is unknown the worker goes on; the correction waits for the run's end.
        if work.phase != Phase::Running
            || work.attempt_revision >= work.request_revision
            || work.has_block(BlockKind::UnknownSend)
        {
            return Ok(false);
        }
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches
              WHERE goal_id = ? AND state = 'ready')",
        )
        .bind(&goal_id)
        .fetch_one(&self.pool)
        .await?;
        if !waiting {
            return Ok(false);
        }
        if !run.harness.steer {
            return Ok(stop_worker(pane).await);
        }
        let steer = Command::Steer {
            harness_can_steer: true,
        };
        let applied =
            match work_apply::apply(&self.pool, &self.runtime, &goal_id, vec![steer]).await {
                Ok(applied) => applied,
                // The goal moved on, or an earlier steer is still open.
                Err(store::StoreError::Refused(refusal)) => {
                    tracing::debug!(%refusal, %goal_id, "a correction waits");
                    return Ok(false);
                }
                Err(error) => return Err(work_apply::store_error(error)),
            };
        let Some(claimed) = applied
            .goals
            .iter()
            .find(|work| work.goal_id == goal_id)
            .and_then(|work| work.attempt())
        else {
            return Ok(false);
        };
        let attempt = Attempt {
            request: claimed.request,
            generation: claimed.generation,
            run_id: run.run_id.clone(),
        };
        let (request_id, instruction) = match self.steer_text(&goal_id, &run.goal.lane_key).await {
            Ok(prepared) => prepared,
            // Recorded as steered but nothing was typed: the next run carries the correction.
            Err(error) => {
                tracing::warn!(%error, %goal_id, "a correction was not read; the run is restarted");
                work_apply::steer_refused(&self.pool, &self.runtime, &goal_id, attempt)
                    .await
                    .map_err(work_apply::store_error)?;
                stop_worker(pane).await;
                return Ok(true);
            }
        };
        let text = super::admission::for_hub_run(&instruction);
        // Revoked since the record: nothing is typed, as for a refusal of the pane.
        let revoked = self
            .runtime
            .revocations()
            .check_before_typing(&request_id)
            .is_err();
        let handed = if revoked {
            None
        } else {
            Some(pane.steer(&request_id, &text).await)
        };
        let (result, earlier) = match handed {
            Some((Handover::Typed | Handover::Queued { .. }, earlier)) => {
                (Command::Steered { attempt }, earlier)
            }
            Some((Handover::Unknown { code, message }, earlier)) => {
                tracing::warn!(%code, %message, %request_id, "a correction may not have reached the run");
                (
                    Command::SteerUnknown {
                        attempt,
                        code: code.to_string(),
                    },
                    earlier,
                )
            }
            refused => {
                if let Some((Handover::Refused { code, message }, _)) = refused {
                    tracing::warn!(%code, %message, "a run was not steered; it is restarted");
                }
                work_apply::steer_refused(&self.pool, &self.runtime, &goal_id, attempt)
                    .await
                    .map_err(work_apply::store_error)?;
                // The sweep repeats a stop that fails; nothing is claimed until then.
                stop_worker(pane).await;
                return Ok(true);
            }
        };
        run.earlier.extend(earlier);
        match work_apply::steered(&self.pool, &self.runtime, &goal_id, result, &request_id).await {
            Ok(_) => {}
            Err(store::StoreError::Refused(refusal)) => {
                tracing::debug!(%refusal, %goal_id, "the run moved on while it was steered");
                return Ok(false);
            }
            Err(error) => return Err(work_apply::store_error(error)),
        }
        let mut conn = self.pool.acquire().await?;
        let steered = super::require_dispatch(&mut conn, &request_id).await?;
        self.runtime.revocations().forget(&run.dispatch.request_id);
        run.dispatch = steered;
        Ok(false)
    }

    /// The request and text of the correction the steer just claimed. Only that is typed: a later
    /// correction may have replaced the one seen before the claim.
    async fn steer_text(
        &self,
        goal_id: &str,
        lane_key: &str,
    ) -> Result<(String, String), SupervisorError> {
        let (request_id, instruction): (String, String) = sqlx::query_as(
            "SELECT request_id, instruction FROM supervisor_dispatches
              WHERE goal_id = ? AND state = 'claimed' ORDER BY id DESC LIMIT 1",
        )
        .bind(goal_id)
        .fetch_one(&self.pool)
        .await?;
        let instruction = super::admission::for_send(&self.pool, lane_key, &instruction).await?;
        Ok((request_id, instruction))
    }

    /// Records a run's end and what follows from it for its goal, in one transaction.
    /// Writes the end of the run `run_id` as one command: the run row, the dispatch, the goal
    /// and the response commit together. A run whose start was never recorded is given back
    /// when nothing was typed, and is an unknown send otherwise.
    async fn finish(
        &self,
        run_id: &str,
        goal_id: &str,
        outcome: Outcome,
    ) -> Result<bool, SupervisorError> {
        let work = work_apply::load(&self.pool, goal_id).await?;
        let claimed = work
            .attempt()
            .filter(|d| work.phase == Phase::Sending && d.run_id.as_deref() == Some(run_id));
        if let Some(claimed) = claimed {
            let attempt = Attempt {
                request: claimed.request,
                generation: claimed.generation,
                run_id: run_id.to_owned(),
            };
            self.finish_unstarted(goal_id, attempt, outcome).await?;
            return Ok(true);
        }
        let mut failed_for_good = None;
        let outcome = match outcome {
            Outcome::Succeeded(response) => {
                // Before the run ends: only a live run may ask for its lane.
                if let Some(question) = super::admission::owner_question(&response) {
                    self.ask_owner(run_id, goal_id, question).await?;
                }
                RunOutcome::Ok {
                    response,
                    waits: Vec::new(),
                }
            }
            Outcome::Failed(cause) => {
                let (failure, no_harness_left) = self.failure_of(run_id, goal_id, &cause).await?;
                failed_for_good = no_harness_left.then(|| run_failed(&cause));
                RunOutcome::Failed {
                    no_harness_left,
                    failure: code_only(failure),
                }
            }
            Outcome::RateLimited { cause, reset_at_ms } => RunOutcome::Limited {
                failure: code_only(format!("{RUN_RATE_LIMITED}: {cause}")),
                retry_at_ms: rate_limit_retry_at(
                    reset_at_ms,
                    chrono::Utc::now().timestamp_millis(),
                ),
            },
            Outcome::Stopped(why) => RunOutcome::Interrupted {
                failure: code_only(why),
            },
            Outcome::Uncertain(why) => {
                tracing::warn!(run_id, goal_id, %why, "the end of a run is not known");
                RunOutcome::Unknown {
                    code: format!("{RUN_UNCONFIRMED}: {why}"),
                }
            }
        };
        work_apply::end_run(
            &self.pool,
            &self.runtime,
            goal_id,
            run_id,
            outcome,
            failed_for_good,
        )
        .await
    }

    async fn finish_unstarted(
        &self,
        goal_id: &str,
        attempt: Attempt,
        outcome: Outcome,
    ) -> Result<(), SupervisorError> {
        let run_id = attempt.run_id.clone();
        let handed: bool = sqlx::query_scalar(
            "SELECT handed_at IS NOT NULL FROM supervisor_goal_runs WHERE run_id = ?",
        )
        .bind(&run_id)
        .fetch_one(&self.pool)
        .await?;
        let (reason, failure, block) = match outcome {
            // Refused before the first byte; the next attempt may use another agent.
            Outcome::Failed(cause) | Outcome::RateLimited { cause, .. } => {
                let (failure, none_left) = self.failure_of(&run_id, goal_id, &cause).await?;
                if none_left && pane::refused_agent(&cause) {
                    // No agent can be launched as things are set up: no try is counted, and no
                    // agent is marked as failed, so a retry after the fix starts this one.
                    let setup = Command::OpenBlock {
                        kind: BlockKind::SetupMissing,
                        reference: None,
                        detail: Some(cause.clone()),
                    };
                    (NotSentReason::Held, Some(cause), Some(setup))
                } else {
                    (
                        NotSentReason::Refused,
                        Some(format!("{NOT_SENT}{failure}")),
                        none_left.then(|| run_failed(&cause)),
                    )
                }
            }
            Outcome::Stopped(why) if !handed || guard_wait(Some(&why)) => {
                (NotSentReason::Held, Some(why), None)
            }
            Outcome::Stopped(why) | Outcome::Uncertain(why) | Outcome::Succeeded(why) => {
                let command = Command::SendUnknown {
                    attempt,
                    code: format!("{RUN_UNCONFIRMED}: {why}"),
                };
                work_apply::apply(&self.pool, &self.runtime, goal_id, vec![command])
                    .await
                    .map_err(work_apply::store_error)?;
                return Ok(());
            }
        };
        work_apply::not_sent(
            &self.pool,
            &self.runtime,
            goal_id,
            &attempt,
            reason,
            block,
            failure.as_deref(),
        )
        .await
        .map_err(work_apply::store_error)?;
        Ok(())
    }

    /// The failure text of a run, marked when no other agent can be tried.
    async fn failure_of(
        &self,
        run_id: &str,
        goal_id: &str,
        cause: &str,
    ) -> Result<(String, bool), SupervisorError> {
        let history = self.history(goal_id).await?;
        let harness: String =
            sqlx::query_scalar("SELECT harness_id FROM supervisor_goal_runs WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(&self.pool)
                .await?;
        let mut failed = history.failed;
        failed.push((pane_agent(&harness), cannot_work(cause)));
        let harnesses = self.workers.agents().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "no other harness can be named for the next attempt");
            Vec::new()
        });
        Ok(match next_harness(&harnesses, &failed) {
            Some(_) => (cause.to_owned(), false),
            None => (format!("{EXHAUSTED}{cause}"), true),
        })
    }

    async fn ask_owner(
        &self,
        run_id: &str,
        goal_id: &str,
        question: &str,
    ) -> Result<(), SupervisorError> {
        use crate::lanes::{ask, evidence};
        let lane: String =
            sqlx::query_scalar("SELECT lane_key FROM supervisor_goals WHERE goal_id = ?")
                .bind(goal_id)
                .fetch_one(&self.pool)
                .await?;
        let reporter = evidence::Reporter {
            host_id: crate::agent_control::LOCAL_HOST_ID.to_owned(),
            session_id: run_id.to_owned(),
        };
        let question: String = question.chars().take(ask::MAX_QUESTION_CHARS).collect();
        let now = chrono::Utc::now().timestamp_millis();
        ask::ask(
            &self.pool,
            &reporter,
            &evidence::GitRemote,
            &lane,
            &question,
            now,
        )
        .await
        .map_err(|error| {
            SupervisorError::Storage(format!(
                "a run's question for the owner was not recorded: {error}"
            ))
        })?;
        Ok(())
    }

    /// Settles the runs this queue left: every run it launched whose pane is still recorded
    /// open while its goal runs it, and every running run no task of this hub follows.
    async fn recover_claims(&self) -> Result<(), SupervisorError> {
        let steers = self.recover_steers().await;
        let asked = self.follow_asked().await;
        let left: Vec<Claimed> = sqlx::query_as(
            "SELECT d.goal_id, d.run_id, r.handed_at,
                    r.pane_launch IS NOT NULL AND r.fap_thread IS NULL,
                    COALESCE(r.pane_request, d.request_id),
                    COALESCE(r.fap_thread, (SELECT b.provider_session_id
                       FROM supervisor_execution_bindings b WHERE b.goal_id = d.goal_id)),
                    r.pane_request IS NOT NULL
               FROM supervisor_dispatches d
               JOIN supervisor_goals g ON g.goal_id = d.goal_id AND g.phase = 'sending'
               JOIN supervisor_goal_runs r ON r.run_id = d.run_id
              WHERE d.state = 'claimed'",
        )
        .fetch_all(&self.pool)
        .await?;
        let asks = left
            .into_iter()
            .map(|row| {
                Box::pin(async move {
                    let goal_id = row.0.clone();
                    self.recover_claim(row).await.inspect_err(|error| {
                        tracing::warn!(%error, %goal_id, "a claimed run was not recovered");
                    })
                })
            })
            .collect();
        let claims = join_bounded(asks, ASKS_AT_ONCE).await.into_iter().collect();
        steers.and(asked).and(claims)
    }

    async fn recover_claim(
        &self,
        (goal_id, run_id, handed_at, unanswered, request_id, session, launched): Claimed,
    ) -> Result<(), SupervisorError> {
        if self.live.holds(&run_id) {
            return Ok(());
        }
        let work = work_apply::load(&self.pool, &goal_id).await?;
        let Some(claimed) = work.attempt() else {
            return Ok(());
        };
        let attempt = Attempt {
            request: claimed.request,
            generation: claimed.generation,
            run_id,
        };
        let mut handed = handed_at.is_some();
        let mut unanswered = unanswered;
        if let Some(handed_at) = &handed_at {
            let sent = receipt::Sent {
                request_id: &request_id,
                host_id: None,
                handed_at,
            };
            let answer = self
                .ask_daemon((&goal_id, &attempt.run_id), launched, false, sent)
                .await?;
            let why = match &answer {
                Receipt::Waiting(why) => Some(why.as_str()),
                _ => None,
            };
            self.show_unanswered(&goal_id, SEND_UNANSWERED, why).await?;
            match answer {
                Receipt::Closed => {
                    handed = false;
                    unanswered = false;
                }
                Receipt::Held(outcome) => {
                    if let Some(session) = &session {
                        self.record_held(&goal_id, &attempt, session, &request_id)
                            .await?;
                        // A pane of this queue is ended by the pass over running runs.
                        if !launched {
                            self.end_held(&goal_id, &attempt.run_id, outcome).await?;
                        }
                        return Ok(());
                    }
                }
                Receipt::Waiting(why) => {
                    tracing::info!(%why, %request_id, "the daemon has not said whether a send arrived");
                    return Ok(());
                }
                Receipt::Unknown => {}
            }
        }
        if !handed {
            // A pane this claim opened holds no instruction: it is closed, never typed into.
            let launched: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM supervisor_goal_runs
                      WHERE run_id = ? AND pane_state = 'open' AND pane_request IS NOT NULL)",
            )
            .bind(&attempt.run_id)
            .fetch_one(&self.pool)
            .await?;
            if launched {
                let mut conn = self.pool.acquire().await?;
                pane_record::ask_stop(&mut conn, &attempt.run_id, &chrono::Utc::now().to_rfc3339())
                    .await
                    .map_err(work_apply::store_error)?;
            }
            let pane: Option<String> = sqlx::query_scalar(
                "SELECT fap_thread FROM supervisor_goal_runs
                      WHERE run_id = ? AND stop_asked_at IS NOT NULL AND pane_state = 'open'",
            )
            .bind(&attempt.run_id)
            .fetch_optional(&self.pool)
            .await?
            .flatten();
            if let Some(session) = pane {
                if let Err(error) = self.stop_pane(&session).await {
                    tracing::warn!(%error, %session, "a pane nothing was typed into was not stopped; the sweep repeats it");
                }
            }
        }
        let commands = if handed {
            vec![Command::SendUnknown {
                attempt,
                code: HUB_RESTARTED.to_owned(),
            }]
        } else if unanswered {
            // The daemon may have opened a pane nobody follows: the owner decides before a
            // second worker starts.
            vec![
                Command::NotSent {
                    attempt,
                    reason: NotSentReason::Held,
                },
                Command::OpenBlock {
                    kind: BlockKind::OwnerDecision,
                    reference: None,
                    detail: Some(
                        "the hub restarted while a pane was being opened; it may still run"
                            .to_owned(),
                    ),
                },
            ]
        } else {
            vec![Command::NotSent {
                attempt,
                reason: NotSentReason::LeaseLost,
            }]
        };
        match work_apply::apply(&self.pool, &self.runtime, &goal_id, commands).await {
            Ok(_) | Err(store::StoreError::Refused(_)) => {}
            Err(error) => return Err(work_apply::store_error(error)),
        }
        Ok(())
    }

    /// Asks the daemon that took the send of `run_id` what it knows of it. Without a way to ask,
    /// the send stays unknown. Failing asks are timed from the first of them, on the run row: a
    /// send not yet known to have arrived counts as unknown after the limit, while one the daemon
    /// already held keeps waiting.
    async fn ask_daemon(
        &self,
        (goal_id, run_id): (&str, &str),
        launched: bool,
        held: bool,
        mut sent: receipt::Sent<'_>,
    ) -> Result<Receipt, SupervisorError> {
        let Some((control, local_host)) = &self.control else {
            return Ok(Receipt::Unknown);
        };
        // A pane this queue launched is on this machine.
        let host = if launched {
            None
        } else {
            receipt::bound_host(&self.pool, goal_id).await?
        };
        sent.host_id = host.as_deref();
        let answer = receipt::ask(control.as_ref(), local_host, sent).await;
        let mut conn = self.pool.acquire().await?;
        if !matches!(answer, Receipt::Waiting(_)) {
            pane_record::clear_ask_failed(&mut conn, run_id)
                .await
                .map_err(work_apply::store_error)?;
            return Ok(answer);
        }
        let now = chrono::Utc::now();
        let first = pane_record::record_ask_failed(&mut conn, run_id, &now.to_rfc3339())
            .await
            .map_err(work_apply::store_error)?;
        let failing = chrono::DateTime::parse_from_rfc3339(&first)
            .ok()
            .and_then(|first| now.signed_duration_since(first).to_std().ok());
        Ok(match failing {
            Some(failing) if !held && failing >= receipt::UNANSWERED_LIMIT => Receipt::Unknown,
            _ => answer,
        })
    }

    /// Shows the owner why a send is waited for: opens the `host_unreachable` block named `code`
    /// while its daemon does not answer (`why`), and closes it on an answer.
    async fn show_unanswered(
        &self,
        goal_id: &str,
        code: &str,
        why: Option<&str>,
    ) -> Result<(), SupervisorError> {
        let reference = Some(BlockRef::Code(code.to_owned()));
        let open = work_apply::load(&self.pool, goal_id)
            .await?
            .blocks
            .iter()
            .any(|block| block.reference == reference);
        let command = match why {
            Some(why) if !open => Command::OpenBlock {
                kind: BlockKind::HostUnreachable,
                reference,
                detail: Some(format!("{code}: the daemon has not answered ({why})")),
            },
            None if open => Command::CloseBlock {
                kind: BlockKind::HostUnreachable,
                reference,
            },
            _ => return Ok(()),
        };
        work_apply::apply(&self.pool, &self.runtime, goal_id, vec![command])
            .await
            .map(drop)
            .map_err(work_apply::store_error)
    }

    /// A send the daemon holds was received: the run started. Its settle is read by asking.
    async fn record_held(
        &self,
        goal_id: &str,
        attempt: &Attempt,
        session: &str,
        request_id: &str,
    ) -> Result<(), SupervisorError> {
        let asked = format!("{ASKED_RUN}{request_id}");
        match work_apply::started(
            &self.pool,
            &self.runtime,
            goal_id,
            attempt,
            (&asked, session),
        )
        .await
        {
            Ok(_) | Err(store::StoreError::Refused(_)) => Ok(()),
            Err(error) => Err(work_apply::store_error(error)),
        }
    }

    /// Ends a run found by asking, once its turn has. Its pane is not this queue's to close.
    async fn end_held(
        &self,
        goal_id: &str,
        run_id: &str,
        outcome: TurnOutcome,
    ) -> Result<(), SupervisorError> {
        if let Some(ended) = end_of(run_id, outcome) {
            self.finish(run_id, goal_id, ended).await?;
        }
        Ok(())
    }

    /// Runs found started after a restart in a pane the queue did not launch: no watch follows
    /// them, so each sweep asks until their turn ended.
    async fn follow_asked(&self) -> Result<(), SupervisorError> {
        let rows: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT r.goal_id, r.run_id, r.target_run, r.handed_at FROM supervisor_goal_runs r
               JOIN supervisor_goals g ON g.goal_id = r.goal_id AND g.phase = 'running'
              WHERE r.state = 'running' AND r.pane_request IS NULL AND r.handed_at IS NOT NULL
                AND instr(r.target_run, ?) = 1",
        )
        .bind(ASKED_RUN)
        .fetch_all(&self.pool)
        .await?;
        let asks = rows
            .iter()
            .map(|row| {
                Box::pin(async move {
                    self.follow_one(row).await.inspect_err(|error| {
                        tracing::warn!(%error, goal_id = %row.0, "an asked run was not followed");
                    })
                })
            })
            .collect();
        join_bounded(asks, ASKS_AT_ONCE).await.into_iter().collect()
    }

    async fn follow_one(
        &self,
        (goal_id, run_id, target, handed_at): &(String, String, String, String),
    ) -> Result<(), SupervisorError> {
        let sent = receipt::Sent {
            request_id: target.trim_start_matches(ASKED_RUN),
            host_id: None,
            handed_at,
        };
        let answer = self
            .ask_daemon((goal_id, run_id), false, true, sent)
            .await?;
        let why = match &answer {
            Receipt::Waiting(why) => Some(why.as_str()),
            _ => None,
        };
        self.show_unanswered(goal_id, RUN_UNANSWERED, why).await?;
        let outcome = match answer {
            Receipt::Held(outcome) => outcome,
            Receipt::Waiting(_) => return Ok(()),
            // The record was there and is gone: what the run did is not known.
            Receipt::Closed | Receipt::Unknown => TurnOutcome::Unknown { reason: None },
        };
        self.end_held(goal_id, run_id, outcome).await
    }

    /// A correction claimed into a run nothing follows: the daemon says whether it arrived.
    async fn recover_steers(&self) -> Result<(), SupervisorError> {
        let rows: Vec<Steer> = sqlx::query_as(
            "SELECT d.goal_id, d.run_id, d.request_id, r.handed_at, r.pane_request IS NOT NULL
               FROM supervisor_dispatches d
               JOIN supervisor_goals g ON g.goal_id = d.goal_id AND g.phase = 'running'
               JOIN supervisor_goal_runs r ON r.run_id = d.run_id
              WHERE d.state = 'claimed' AND r.handed_at IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        let asks = rows
            .iter()
            .map(|row| {
                Box::pin(async move {
                    self.recover_steer(row).await.inspect_err(|error| {
                        tracing::warn!(%error, goal_id = %row.0, "a steer was not recovered");
                    })
                })
            })
            .collect();
        join_bounded(asks, ASKS_AT_ONCE).await.into_iter().collect()
    }

    async fn recover_steer(
        &self,
        (goal_id, run_id, request_id, handed_at, launched): &Steer,
    ) -> Result<(), SupervisorError> {
        if self.live.holds(run_id) {
            return Ok(());
        }
        let work = work_apply::load(&self.pool, goal_id).await?;
        let (Some(claimed), Some(handed_at)) = (work.attempt(), handed_at) else {
            return Ok(());
        };
        let attempt = Attempt {
            request: claimed.request,
            generation: claimed.generation,
            run_id: run_id.clone(),
        };
        let sent = receipt::Sent {
            request_id,
            host_id: None,
            handed_at,
        };
        let answer = self
            .ask_daemon((goal_id, run_id), *launched, false, sent)
            .await?;
        let why = match &answer {
            Receipt::Waiting(why) => Some(why.as_str()),
            _ => None,
        };
        self.show_unanswered(goal_id, STEER_UNANSWERED, why).await?;
        let applied = match answer {
            Receipt::Waiting(_) => return Ok(()),
            Receipt::Closed => {
                work_apply::steer_refused(&self.pool, &self.runtime, goal_id, attempt)
                    .await
                    .map(drop)
            }
            Receipt::Held(_) => {
                work_apply::steered(
                    &self.pool,
                    &self.runtime,
                    goal_id,
                    Command::Steered { attempt },
                    request_id,
                )
                .await
            }
            Receipt::Unknown => {
                work_apply::steered(
                    &self.pool,
                    &self.runtime,
                    goal_id,
                    Command::SteerUnknown {
                        attempt,
                        code: HUB_RESTARTED.to_owned(),
                    },
                    request_id,
                )
                .await
            }
        };
        match applied {
            Ok(()) | Err(store::StoreError::Refused(_)) => Ok(()),
            Err(error) => Err(work_apply::store_error(error)),
        }
    }

    /// A run row that ended while its goal still runs that run.
    pub async fn recover(&self) -> Result<(), SupervisorError> {
        let mut recovered = self.recover_claims().await;
        type Left = (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let rows: Vec<Left> = sqlx::query_as(
            "SELECT r.run_id, r.goal_id, r.harness_id, r.fap_thread, r.pane_state, r.pane_request
               FROM supervisor_goal_runs r
               JOIN supervisor_goals g ON g.goal_id = r.goal_id
              WHERE g.phase = 'running' AND instr(r.run_id, 'review:') <> 1
                AND r.fap_thread IS NOT NULL
                AND ((r.state = 'running' AND r.pane_state IN ('open','closed')
                        AND r.pane_request IS NOT NULL)
                  OR (r.state = 'running' AND r.pane_state IS NULL AND r.handed_at IS NULL))",
        )
        .fetch_all(&self.pool)
        .await?;
        for (run_id, goal_id, harness, thread, pane_state, request) in rows {
            let Some(thread) = thread else {
                continue;
            };
            if self.live.holds(&run_id) {
                continue;
            }
            let one = async {
                if pane_state.as_deref() == Some("closed") {
                    // The hub died between closing the pane and recording the run's end.
                    let stopped = Outcome::Stopped("the hub restarted during the run".into());
                    self.finish(&run_id, &goal_id, stopped).await?;
                } else if pane_state.is_some() {
                    let request = request.unwrap_or_else(|| run_id.clone());
                    self.recover_pane(&run_id, &goal_id, &harness, &thread, &request)
                        .await?;
                } else {
                    let cut = format!(
                        "{RUN_CUT_OFF}: the update to this version ended the run while it worked"
                    );
                    self.finish(&run_id, &goal_id, Outcome::Uncertain(cut))
                        .await?;
                }
                Ok::<(), SupervisorError>(())
            };
            recovered = recovered.and(one.await.inspect_err(|error| {
                tracing::warn!(%error, %goal_id, "a left run was not recovered");
            }));
        }
        recovered
    }

    /// What only a starting hub does: kept panes are guarded again and questions of an earlier
    /// process's runs are closed.
    pub async fn adopt(&self) -> Result<(), SupervisorError> {
        self.show_late_results().await?;
        self.adopt_kept().await?;
        // No run of an earlier process takes an answer any more.
        for goal_id in self.asking_goals().await? {
            if let Some(goal) = goal_of(&self.pool, &goal_id).await? {
                self.close_question(&goal, "the hub restarted").await?;
            }
        }
        Ok(())
    }

    async fn recover_pane(
        &self,
        run_id: &str,
        goal_id: &str,
        harness: &str,
        session: &str,
        request: &str,
    ) -> Result<(), SupervisorError> {
        let read = match self.workers.launcher() {
            Some(launcher) => match launcher.host().turn_result(request).await {
                Ok(outcome) => Ok((launcher, outcome)),
                Err(error) => Err(error.to_string()),
            },
            None => Err("the pane launcher is not installed yet".to_owned()),
        };
        let (launcher, outcome) = match read {
            Ok(read) => read,
            Err(why) => return self.await_result(run_id, goal_id, &why).await,
        };
        self.result_read(goal_id).await?;
        let usage = match &outcome {
            TurnOutcome::Finished { usage, .. } => *usage,
            _ => None,
        };
        let Some(ended) = end_of(run_id, outcome) else {
            // Keys that could not be sent leave the close to end the work.
            if let Err(error) = launcher
                .host()
                .interrupt(session, &format!("{request}:stop"))
                .await
            {
                tracing::warn!(%error, run_id, "a left run's interrupt failed; its pane is closed anyway");
            }
            let stopped = launcher.stop(session).await;
            if let Err(error) = stopped {
                tracing::warn!(%error, run_id, "a run left by an earlier process was not stopped");
                self.finish(run_id, goal_id, Outcome::Uncertain(left_live(run_id)))
                    .await?;
                return Ok(());
            }
            record_turn(&self.pool, request, Some(goal_id), harness, None)
                .await
                .map_err(guard_error)?;
            self.pane_closed(session).await?;
            self.finish(
                run_id,
                goal_id,
                Outcome::Stopped("the hub restarted during the run".into()),
            )
            .await?;
            return Ok(());
        };
        record_turn(&self.pool, request, Some(goal_id), harness, usage)
            .await
            .map_err(guard_error)?;
        let close = matches!(ended, Outcome::Succeeded(_) | Outcome::Stopped(_));
        // A result nothing recorded keeps its pane.
        if !self.finish(run_id, goal_id, ended).await? {
            return Ok(());
        }
        let state = if close {
            match launcher.close(session).await {
                Ok(()) => PaneState::Closed,
                Err(error) => {
                    tracing::warn!(%error, run_id, "a finished worker pane was not closed; it is left for the owner");
                    PaneState::Kept
                }
            }
        } else {
            PaneState::Kept
        };
        self.set_pane(run_id, state, None).await;
        Ok(())
    }

    /// Leaves a run whose result cannot be read yet alone, and says so on its goal. The block's
    /// own opening time bounds the wait; past it the owner is asked.
    async fn await_result(
        &self,
        run_id: &str,
        goal_id: &str,
        why: &str,
    ) -> Result<(), SupervisorError> {
        let work = work_apply::load(&self.pool, goal_id).await?;
        let reference = Some(BlockRef::Code(RESULT_UNREAD.to_owned()));
        let since = work
            .blocks
            .iter()
            .find(|block| block.reference == reference)
            .map(|block| block.opened_at_ms);
        let Some(since) = since else {
            let open = Command::OpenBlock {
                kind: BlockKind::HostUnreachable,
                reference,
                detail: Some(format!(
                    "{RESULT_UNREAD}: the result of the run is not readable yet ({why})"
                )),
            };
            return work_apply::apply(&self.pool, &self.runtime, goal_id, vec![open])
                .await
                .map(drop)
                .map_err(work_apply::store_error);
        };
        if chrono::Utc::now().timestamp_millis() - since < RESULT_UNREAD_LIMIT_MS {
            return Ok(());
        }
        tracing::warn!(
            run_id,
            goal_id,
            why,
            "the result of a run was not read in time"
        );
        // The block closes with the end it led to, or neither does.
        let unknown = RunOutcome::Unknown {
            code: format!("{RUN_UNCONFIRMED}: {}", left_live(run_id)),
        };
        let close = Command::CloseBlock {
            kind: BlockKind::HostUnreachable,
            reference: Some(BlockRef::Code(RESULT_UNREAD.to_owned())),
        };
        work_apply::end_run(
            &self.pool,
            &self.runtime,
            goal_id,
            run_id,
            unknown,
            Some(close),
        )
        .await?;
        Ok(())
    }

    /// Closes the block of a result that was awaited.
    async fn result_read(&self, goal_id: &str) -> Result<(), SupervisorError> {
        let reference = Some(BlockRef::Code(RESULT_UNREAD.to_owned()));
        let work = work_apply::load(&self.pool, goal_id).await?;
        if !work.blocks.iter().any(|block| block.reference == reference) {
            return Ok(());
        }
        let close = Command::CloseBlock {
            kind: BlockKind::HostUnreachable,
            reference,
        };
        work_apply::apply(&self.pool, &self.runtime, goal_id, vec![close])
            .await
            .map(drop)
            .map_err(work_apply::store_error)
    }

    /// A result that became readable after its run was given up settles nothing by itself: it is
    /// kept, and shown beside the open question whether the instruction arrived.
    async fn show_late_results(&self) -> Result<(), SupervisorError> {
        let Some(launcher) = self.workers.launcher() else {
            return Ok(());
        };
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT r.run_id, r.goal_id, r.pane_request FROM supervisor_goal_runs r
               JOIN work_blocks b ON b.goal_id = r.goal_id
              WHERE b.kind = 'unknown_send' AND b.closed_at_ms IS NULL
                AND r.state NOT IN ('queued','running') AND r.pane_request IS NOT NULL
                AND r.attempt = (SELECT MAX(attempt) FROM supervisor_goal_runs n
                     WHERE n.goal_id = r.goal_id AND instr(n.run_id, 'review:') <> 1)",
        )
        .fetch_all(&self.pool)
        .await?;
        for (run_id, goal_id, request) in rows {
            let Ok(TurnOutcome::Finished { text, .. }) =
                launcher.host().turn_result(&request).await
            else {
                continue;
            };
            sqlx::query(
                "INSERT INTO hub_meta(key, value) VALUES(?, ?)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind(response_key(&goal_id))
            .bind(&text)
            .execute(&self.pool)
            .await?;
            let body = crate::locale::text(
                &format!("전달 여부를 여쭌 작업이 뒤늦게 결과를 냈습니다. 확인하고 답해 주세요.\n{text}"),
                &format!("The run in question reported a result late. Read it and answer whether the instruction arrived.\n{text}"),
            );
            let key = format!("late-result:{run_id}");
            super::goal_report::report_line(&self.pool, &goal_id, &key, &body).await?;
        }
        Ok(())
    }

    /// Settles run `run_id`, which an earlier version started on a harness thread of its own and
    /// the update cut off mid-step. It may be partly done, so it is never started again by itself.
    /// This version has no harness host to stop that thread, so the owner is told to check that it
    /// no longer runs; the run is recorded cut off
    /// ([`RUN_CUT_OFF`]) and its claim released, and the goal held for the owner
    /// ([`RUN_UNCONFIRMED`]), who is told once what was cut off and how to go on. His approval runs
    /// the step once more, and its worker is told that it may be partly done.
    async fn adopt_kept(&self) -> Result<(), SupervisorError> {
        let Some(launcher) = self.workers.launcher() else {
            return Ok(());
        };
        type Kept = (String, String, String, String, Option<String>);
        let kept: Vec<Kept> = sqlx::query_as(
            "SELECT run_id, goal_id, fap_thread, pane_guard, pane_cwd FROM supervisor_goal_runs
              WHERE pane_state = 'kept' AND fap_thread IS NOT NULL AND pane_guard IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        for (run_id, goal_id, session, guard, cwd) in kept {
            let between_turns: super::command_guard::LiveRequest = Arc::new(|| None);
            let adopted = launcher
                .adopt(
                    &session,
                    &guard,
                    cwd.as_deref().unwrap_or_default(),
                    Some(goal_id),
                    between_turns,
                )
                .await;
            match adopted {
                Ok(true) => {}
                Ok(false) => self.pane_closed(&session).await?,
                Err(error) => {
                    tracing::warn!(%error, run_id, "the guard of a kept worker pane was not renewed");
                }
            }
        }
        Ok(())
    }
}

/// Stops a live run's pane. True once stopped.
async fn stop_worker(pane: &pane::WorkerPane) -> bool {
    match pane.stop().await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, session = pane.session_id(), "a run was not stopped");
            false
        }
    }
}

/// Whether `failure` says the harness itself cannot work here (nobody is signed in, or it lacks
/// something the run needs), so running it again would only fail again.
pub(super) fn cannot_work(failure: &str) -> bool {
    failure.contains("HARNESS_UNSUPPORTED")
        || pane::refused_agent(failure)
        || super::fault::is_sign_in(failure)
}

/// The agent memory of a worker: the folder's, as when the owner starts the agent there himself,
/// for work he ordered; none for work anyone else ordered.
pub(super) fn worker_memory(owner_ordered: bool) -> AgentMemory {
    if owner_ordered {
        AgentMemory::Folder
    } else {
        AgentMemory::Off
    }
}

/// Whether work of `goal_id` may use the vault: only work the owner ordered on his own surfaces.
/// Work a pane session submitted for a channel, another person or a webhook starts with the vault
/// off, and so do its parts.
pub(super) async fn vault_for(pool: &SqlitePool, goal_id: &str) -> Result<bool, SupervisorError> {
    let parent: Option<String> = sqlx::query_scalar(
        "SELECT parent_goal_id FROM supervisor_goal_parts WHERE child_goal_id = ?",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await?;
    for goal in [Some(goal_id.to_owned()), parent].into_iter().flatten() {
        let Some(origin) = super::pane_tools::work_origin(pool, &goal).await? else {
            continue;
        };
        let kind: Option<String> =
            sqlx::query_scalar("SELECT kind FROM supervisor_pane_sessions WHERE session = ?")
                .bind(&origin.session)
                .fetch_optional(pool)
                .await?;
        let owner_session =
            kind.as_deref() == Some(super::pane_session::SessionKind::Owner.as_str());
        let person = matches!(origin.requester, super::turns::Requester::Person(_));
        if !(owner_session && person) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What keeps each listed harness from taking a task, short enough for a message.
fn why_none(harnesses: &[HarnessInfo], failed: &[(String, bool)]) -> String {
    const HARNESSES: usize = 6;
    const REASON_CHARS: usize = 160;
    let mut lines: Vec<String> = harnesses
        .iter()
        .take(HARNESSES)
        .map(|harness| {
            let why = if failed.iter().any(|(id, _)| *id == harness.id) {
                crate::locale::text("이 작업에서 이미 실패함", "already failed this task")
            } else {
                harness.unavailable_reason.as_deref().map_or_else(
                    || crate::locale::text("이유 없음", "no reason given"),
                    plain_reason,
                )
            };
            let why: String = why.chars().take(REASON_CHARS).collect();
            format!("{}: {why}", harness.id)
        })
        .collect();
    if harnesses.len() > HARNESSES {
        lines.push(format!("+{}", harnesses.len() - HARNESSES));
    }
    if lines.is_empty() {
        return crate::locale::text(
            "이 컴퓨터에 설치된 에이전트가 없음",
            "no agent is installed on this computer",
        );
    }
    lines.join("; ")
}

/// A listing's unavailable reason in the owner's words. It reads `code` or `code: next action`
/// (the pane host's codes) per surface, joined by `; `; one that is already a sentence stays as it is.
fn plain_reason(reason: &str) -> String {
    let code = reason.split(':').next().unwrap_or(reason).trim();
    if code.contains(char::is_whitespace) {
        return reason.to_owned();
    }
    let mut parts: Vec<String> = Vec::new();
    for part in reason.split("; ") {
        let (code, action) = part.split_once(':').unwrap_or((part, ""));
        let words = code_words(code.trim());
        let part = match action.trim() {
            "" => words,
            action => format!("{words}: {action}"),
        };
        if !parts.contains(&part) {
            parts.push(part);
        }
    }
    parts.join("; ")
}

/// One unavailable code in plain words; an unknown code is never shown raw.
fn code_words(code: &str) -> String {
    let (korean, english) = match code {
        "not_located" => ("프로그램을 찾을 수 없음", "its program was not found"),
        "not_signed_in" | "sign_in_refused" => ("로그인이 필요함", "it needs a sign-in"),
        "not_runnable" => ("프로그램을 실행할 수 없음", "its program does not run"),
        "probe_failed" | "handshake_failed" => {
            ("상태 확인에 실패함", "it did not answer its check")
        }
        "no_running_server" => ("실행 중인 서버가 없음", "its server is not running"),
        "sdk_not_installed" | "hc_not_installed" => (
            "필요한 구성 요소가 설치되지 않음",
            "a part it needs is not installed",
        ),
        "sdk_unusable" | "sdk_version_unsupported" | "t3_too_old" => (
            "설치된 버전을 사용할 수 없음",
            "the installed version cannot be used",
        ),
        "device_offline" | "relay_only" => (
            "해당 컴퓨터에 연결할 수 없음",
            "its computer cannot be reached",
        ),
        _ => ("지금 사용할 수 없음", "it cannot be used now"),
    };
    crate::locale::text(korean, english)
}

/// The harness of the attempt after `failed`: the same one after a first real failure, else one
/// that was not tried. The third real failure ends the retries; a harness that cannot work at all
/// ([`cannot_work`]) does not count, so every usable harness gets its turn.
fn next_harness(harnesses: &[HarnessInfo], failed: &[(String, bool)]) -> Option<String> {
    let real = failed.iter().filter(|(_, unusable)| !unusable).count();
    match failed.last() {
        _ if real >= 3 => None,
        Some((last, false)) if real == 1 => Some(last.clone()),
        _ => harnesses
            .iter()
            .find(|harness| harness.available && failed.iter().all(|(id, _)| *id != harness.id))
            .map(|harness| harness.id.clone()),
    }
}

pub mod pane;
mod question;
mod receipt;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_classifier_recognizes_provider_limits_and_excludes_overage() {
        assert!(is_rate_limit_failure("QUOTA_EXCEEDED", "limit hit"));
        assert!(is_rate_limit_failure(
            "PROVIDER_ERROR",
            "You've hit your limit · resets 5pm (UTC)"
        ));
        assert!(is_rate_limit_failure(
            "PROVIDER_ERROR",
            "You've hit your usage limit. Try again in 2h."
        ));
        assert!(is_rate_limit_failure(
            "HTTP_ERROR",
            "API Error: 429 rate_limit_error"
        ));
        assert!(!is_rate_limit_failure("E_BOOM", "compilation failed"));
        // Overage billing must keep fencing the harness, never auto-resume.
        assert!(!is_rate_limit_failure(
            "PROVIDER_ERROR",
            "Account entered overage billing; pay as you go active"
        ));
    }

    #[test]
    fn a_limited_run_waits_for_the_reset_it_names_and_never_longer_than_a_limit_lasts() {
        let now = 1_800_000_000_000;
        let named = parse_reset_at_ms("usage limit reached, resets at 1800003600");
        assert_eq!(rate_limit_retry_at(named, now), now + 3_600_000);
        assert_eq!(rate_limit_retry_at(None, now), now + RATE_LIMIT_RETRY_MS);
        assert_eq!(rate_limit_retry_at(Some(now - 1), now), now);
        assert_eq!(
            rate_limit_retry_at(Some(i64::MAX), now),
            now + RATE_LIMIT_LONGEST_MS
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
            why_none(&[harness], &[])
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
}
