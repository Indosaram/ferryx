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

use serde_json::Value;
use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::{broadcast, Mutex};

use super::changes::Change;
use super::orchestration::HarnessInfo;
use super::pane_host::{AgentMemory, Handover, PaneLauncher, PaneRole, TurnOutcome};
use super::receipts::PAIRED_SETTLE_UNOBSERVED;
use super::usage_limits::record_turn;
use super::{
    attach_session, claim_dispatch, confirm_claim_before_transmit, goal_of, record_start,
    require_goal, transition_goal_in, Dispatch, ExecutionBinding, ExecutionKind, Receipt, RunState,
    SupervisorError, SupervisorGoal, SupervisorRuntime,
};
use crate::paired_lane::PAIRED_HOST_UNREACHABLE;
use crate::storage::{now_rfc3339, WriteTx};
use ferryx_hub_proto::harness::pane_agent;

/// The goal is waiting for a run slot; the reason follows the code.
pub const RUN_QUEUED: &str = "RUN_QUEUED";
pub use super::RUN_HELD;
/// A run failed; the cause follows the code.
pub const RUN_FAILED: &str = "RUN_FAILED";
/// A run paused because its provider hit a usage/rate limit; transitions `RateLimited -> Ready`
/// on quota reset, early quota recovery, or owner-approved fallback handoff.
pub const RUN_RATE_LIMITED: &str = "RUN_RATE_LIMITED";
/// The harness is waiting for an answer ([`RunQueue::answer`]).
pub const RUN_NEEDS_ANSWER: &str = "RUN_NEEDS_ANSWER";
/// A run left by an earlier process could not be confirmed stopped.
pub const RUN_UNCONFIRMED: &str = "RUN_UNCONFIRMED";
/// Ends the record of a run an earlier version started on a harness thread and the update cut off
/// mid-step: it may be partly done, so the next attempt is told so.
pub const RUN_CUT_OFF: &str = "RUN_CUT_OFF";
/// Marks the failure that used up a goal's retries; counting starts again after it.
const EXHAUSTED: &str = "EXHAUSTED: ";

/// Whether a goal's run failed with no harness left to try: the queue then holds it for the
/// owner with a [`RUN_FAILED`] detail. Any other hold waits for the owner's answer.
pub fn run_failed_for_good(state: RunState, detail: Option<&str>) -> bool {
    state == RunState::AwaitingOwner && detail.is_some_and(|detail| detail.starts_with(RUN_FAILED))
}

/// Whether `goal` failed for good, so nothing but a new goal gets past it: `degraded` with no
/// launch retry to come and no paired host that may still finish it, or held for a run that
/// failed with no harness left.
pub(crate) async fn failed_for_good(
    pool: &SqlitePool,
    goal: &SupervisorGoal,
) -> Result<bool, SupervisorError> {
    let detail = goal.state_detail.as_deref();
    if goal.run_state != RunState::Degraded {
        return Ok(run_failed_for_good(goal.run_state, detail));
    }
    let paired = detail.is_some_and(|detail| {
        detail.starts_with(PAIRED_HOST_UNREACHABLE) || detail.starts_with(PAIRED_SETTLE_UNOBSERVED)
    });
    let rate_limited = detail.is_some_and(|detail| detail.starts_with(RUN_RATE_LIMITED));
    Ok(!paired
        && !rate_limited
        && !super::launch_retry_pending(pool, &goal.goal_id, detail).await?)
}

/// Lifecycle state of a rate-limited supervisor run in [`RunQueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitRunState {
    /// Paused on a provider usage limit or rate limit, awaiting quota reset or fallback handoff.
    RateLimited,
    /// Quota reset observed (or fallback selected); run transitioned back to Ready.
    Ready,
    /// Cancelled before reset due to owner hold, revision change, or manual dismissal.
    Cancelled,
}

/// Durable metadata persisted in `hub_meta` (`supervisor.rate_limited.<goal_id>`) for a
/// supervisor goal paused on a provider usage/rate limit.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitedRunRecord {
    pub goal_id: String,
    pub run_id: String,
    pub harness_id: String,
    pub account_id: String,
    pub state: RateLimitRunState,
    pub detected_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_reset_at_ms: Option<i64>,
    pub reason: String,
    /// Goal revision captured when entering `RateLimited`: an owner pause/cancel/correction
    /// bumps the revision and prevents automatic reset-resume from overriding the owner.
    pub goal_revision: i64,
}

/// Outcome of attempting to transition a rate-limited run from `RateLimited` to `Ready`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimitTransition {
    TransitionedToReady {
        goal_id: String,
        from: RateLimitRunState,
        to: RateLimitRunState,
        harness_id: String,
        account_id: String,
    },
    StillWaiting {
        goal_id: String,
        expected_reset_at_ms: Option<i64>,
    },
    CancelledByOwnerOrRevision {
        goal_id: String,
    },
    NotRateLimited {
        goal_id: String,
    },
}

const RATE_LIMITED_KEY_PREFIX: &str = "supervisor.rate_limited.";

fn rate_limited_key(goal_id: &str) -> String {
    format!("{RATE_LIMITED_KEY_PREFIX}{goal_id}")
}

/// Returns `true` when a worker turn failure represents a recoverable provider usage/rate limit
/// (and NOT an overage billing refusal, which must stay fenced).
pub fn is_rate_limit_failure(code: &str, message: &str) -> bool {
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

/// Names the harness (and account, `''` for none) a goal asks to run on, inside the caller's
/// transaction. Without it the goal runs on the default harness.
pub async fn request_harness(
    conn: &mut SqliteConnection,
    goal_id: &str,
    harness_id: &str,
    account_id: &str,
) -> Result<(), SupervisorError> {
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, account_id, state, created_at)
         SELECT ?, ?, COALESCE(MAX(attempt), 0) + 1, ?, ?, 'queued', ?
           FROM supervisor_goal_runs WHERE goal_id = ?",
    )
    .bind(new_run_id())
    .bind(goal_id)
    .bind(harness_id)
    .bind(account_id)
    .bind(now_rfc3339())
    .bind(goal_id)
    .execute(&mut *conn)
    .await?;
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
    Ok(
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_goal_runs WHERE fap_thread = ?)",
        )
        .bind(session)
        .fetch_one(pool)
        .await?,
    )
}

/// The goal waits for something its owner is told of.
fn held(why: &str) -> Result<RunAdmission, SupervisorError> {
    Ok(RunAdmission::Waiting(format!("{RUN_HELD}{why}")))
}

fn guard_error(error: crate::error::HubError) -> SupervisorError {
    SupervisorError::Storage(error.to_string())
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
    /// Provider hit a usage/rate limit: pause in `RateLimited` without spending a failure retry.
    RateLimited {
        cause: String,
        expected_reset_at_ms: Option<i64>,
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
    pool: SqlitePool,
    runtime: Arc<SupervisorRuntime>,
    workers: Workers,
    default_harness: Option<String>,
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
            pool,
            runtime,
            workers: Workers::default(),
            default_harness: None,
            admission: Arc::new(Mutex::new(())),
            commands: question::Commands::default(),
            #[cfg(any(test, feature = "test-support"))]
            ended: None,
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
        sqlx::query(
            "UPDATE supervisor_goal_runs SET pane_state = 'closed'
              WHERE fap_thread = ? AND pane_state IN ('open','kept')",
        )
        .bind(session)
        .execute(&self.pool)
        .await?;
        Ok(())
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
    ) -> Result<(), SupervisorError> {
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
        binding: &ExecutionBinding,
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
                crate::spend_guard::tell_no_harness(&self.pool, &goal.goal_id, &listed)
                    .await
                    .map_err(guard_error)?;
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
        crate::spend_guard::harness_available(&self.pool)
            .await
            .map_err(guard_error)?;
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
        // The slot is taken before the claim, so a failed write never strands a claim.
        let mut tx = self.pool.begin_write().await?;
        clear_session(&mut tx, &goal.goal_id).await?;
        let run_id = queued_run(&mut tx, &goal.goal_id).await?;
        sqlx::query(
            "UPDATE supervisor_goal_runs SET state = 'running', harness_id = ?, account_id = ?,
                    queued_reason = NULL, fap_thread = NULL
              WHERE run_id = ?",
        )
        .bind(&harness_id)
        .bind(&account)
        .bind(&run_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let claimed = claim_dispatch(
            &self.pool,
            &self.runtime,
            &dispatch.request_id,
            goal.revision,
            binding.generation,
        )
        .await;
        let claimed = match claimed {
            Ok(claimed) => claimed,
            Err(error) => {
                sqlx::query(
                    "UPDATE supervisor_goal_runs SET state = 'queued', fap_thread = NULL WHERE run_id = ?",
                )
                .bind(&run_id)
                .execute(&self.pool)
                .await?;
                return Err(error);
            }
        };
        Ok(RunAdmission::Admitted(Box::new(AdmittedRun {
            run_id,
            goal: goal.clone(),
            dispatch: claimed,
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
            let exhausted = failure.as_deref().is_some_and(|f| f.starts_with(EXHAUSTED));
            if state == "succeeded" || exhausted {
                history.failed.clear();
                history.cause = None;
            } else if state == "failed" {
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
            "SELECT harness_id, account_id FROM supervisor_goal_runs WHERE state = 'running'",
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
               JOIN supervisor_goal_runs r ON r.goal_id = s.child_goal_id AND r.state = 'running'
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
            match self
                .finish(&run.run_id, &goal_id, &run.dispatch, outcome)
                .await
            {
                Ok(()) => self.settle_pane(&run, close).await,
                Err(error) => {
                    tracing::error!(%error, %goal_id, run_id = %run.run_id, "the end of a run was not recorded");
                    // Nothing is closed that the stored record does not account for.
                    self.settle_pane(&run, false).await;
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
                Ok(()) => "closed",
                Err(error) => {
                    tracing::warn!(%error, run_id = %run.run_id, "a finished worker pane was not closed; it is left for the owner");
                    "kept"
                }
            }
        } else {
            pane.keep();
            "kept"
        };
        let recorded = sqlx::query(
            "UPDATE supervisor_goal_runs SET pane_state = ?, pane_conversation = COALESCE(?, pane_conversation)
              WHERE run_id = ?",
        )
        .bind(state)
        .bind(pane.conversation())
        .bind(&run.run_id)
        .execute(&self.pool)
        .await;
        if let Err(error) = recorded {
            tracing::warn!(%error, run_id = %run.run_id, state, "the state of a worker pane was not recorded");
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
            return Ok((Some((session, guard)), None));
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
                    opened.discard().await;
                    return Some(Outcome::Failed(format!(
                        "the pane was not recorded: {error}"
                    )));
                }
                // The last check; the hand-over follows with no other await in between.
                if let Err(error) = confirm_claim_before_transmit(
                    &self.pool,
                    &self.runtime,
                    &run.dispatch.request_id,
                )
                .await
                {
                    opened.discard().await;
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
                return Some(Outcome::Stopped(format!("{GUARD_WAIT}{error}")))
            }
            pane::Start::Refused(error) => return Some(Outcome::Failed(error.to_string())),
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
                let cause = format!("{code}: {message}");
                if is_rate_limit_failure(&code, &message) {
                    Outcome::RateLimited {
                        expected_reset_at_ms: parse_reset_at_ms(&message),
                        cause,
                    }
                } else {
                    Outcome::Failed(cause)
                }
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
        sqlx::query(
            "UPDATE supervisor_goal_runs SET pane_launch = ?, pane_request = ?, pane_cwd = ?
              WHERE run_id = ?",
        )
        .bind(pane::launch_request(&run.run_id))
        .bind(&run.run_id)
        .bind(&spec.cwd)
        .bind(&run.run_id)
        .execute(&self.pool)
        .await?;
        Ok(())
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
        let session = pane.session_id();
        sqlx::query(
            "UPDATE supervisor_goal_runs SET pane_state = 'closed'
              WHERE fap_thread = ? AND run_id <> ? AND pane_state = 'kept'",
        )
        .bind(session)
        .bind(&run.run_id)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE supervisor_goal_runs SET fap_thread = ?, pane_guard = ?, pane_state = 'open',
                    pane_conversation = COALESCE(?, pane_conversation)
              WHERE run_id = ?",
        )
        .bind(session)
        .bind(pane.guard_id())
        .bind(pane.conversation())
        .bind(&run.run_id)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    async fn started(
        &self,
        run: &AdmittedRun,
        pane: &pane::WorkerPane,
    ) -> Result<(), SupervisorError> {
        let generation = run.dispatch.generation;
        let session = pane.session_id();
        attach_session(&self.pool, &run.goal.goal_id, generation, session).await?;
        let mut tx = self.pool.begin_write().await?;
        Self::own_pane(&mut tx, run, pane).await?;
        tx.commit().await?;
        record_start(
            &self.pool,
            &self.runtime,
            &run.dispatch.request_id,
            generation,
            &run.run_id,
            session,
        )
        .await?;
        super::dispatcher::record_dispatch_turn(&self.pool, &run.goal.lane_key, &run.dispatch)
            .await;
        Ok(())
    }

    /// Stops the run of a goal the owner paused, cancelled or took over. True once stopped.
    async fn stop_if_held(&self, goal_id: &str, pane: &pane::WorkerPane) -> bool {
        match goal_of(&self.pool, goal_id).await {
            Ok(Some(goal)) if goal.run_state.is_owner_hold() => stop_worker(pane).await,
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
    async fn correct_live(
        &self,
        run: &mut AdmittedRun,
        pane: &mut pane::WorkerPane,
    ) -> Result<bool, SupervisorError> {
        let waiting: Option<(String, String)> = sqlx::query_as(
            "SELECT d.request_id, d.instruction FROM supervisor_dispatches d
               JOIN supervisor_goals g ON g.goal_id = d.goal_id AND g.revision = d.goal_revision
              WHERE d.goal_id = ? AND d.state = 'ready' AND g.run_state = 'running'",
        )
        .bind(&run.goal.goal_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some((request_id, instruction)) = waiting else {
            return Ok(false);
        };
        let now = now_rfc3339();
        if run.harness.steer {
            let instruction =
                super::admission::for_send(&self.pool, &run.goal.lane_key, &instruction).await?;
            let text = super::admission::for_hub_run(&instruction);
            let (handed, earlier) = pane.steer(&request_id, &text).await;
            match handed {
                Handover::Typed | Handover::Queued { .. } | Handover::Unknown { .. } => {
                    if let Handover::Unknown { code, message } = &handed {
                        // It may be in the turn: it is never typed again, and its result counts.
                        tracing::warn!(
                            code,
                            message,
                            request_id,
                            "a correction may not have reached the run"
                        );
                    }
                    run.earlier.extend(earlier);
                    let mut tx = self.pool.begin_write().await?;
                    sqlx::query(
                        "UPDATE supervisor_dispatches SET state = 'superseded', updated_at = ?
                          WHERE request_id = ?",
                    )
                    .bind(&now)
                    .bind(&run.dispatch.request_id)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query(
                        "UPDATE supervisor_dispatches SET state = 'started', updated_at = ?1,
                                (run_id, provider_session_id, claimed_at, accepted_at, started_at) =
                                (SELECT run_id, provider_session_id, claimed_at, accepted_at, started_at
                                   FROM supervisor_dispatches WHERE request_id = ?2)
                          WHERE request_id = ?3",
                    )
                    .bind(&now)
                    .bind(&run.dispatch.request_id)
                    .bind(&request_id)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query(
                        "UPDATE supervisor_goal_runs SET pane_request = ? WHERE run_id = ?",
                    )
                    .bind(&request_id)
                    .bind(&run.run_id)
                    .execute(&mut *tx)
                    .await?;
                    let steered = super::require_dispatch(&mut tx, &request_id).await?;
                    tx.commit().await?;
                    self.runtime.revocations().forget(&run.dispatch.request_id);
                    run.dispatch = steered;
                    return Ok(false);
                }
                Handover::Refused { code, message } => {
                    tracing::warn!(code, message, "a run was not steered; it is restarted");
                }
            }
        }
        if !stop_worker(pane).await {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE supervisor_dispatches SET updated_at = ?, instruction =
                    (SELECT instruction FROM supervisor_dispatches WHERE request_id = ?)
                    || char(10, 10) || instruction
              WHERE request_id = ? AND state = 'ready'",
        )
        .bind(&now)
        .bind(&run.dispatch.request_id)
        .bind(&request_id)
        .execute(&self.pool)
        .await?;
        Ok(true)
    }

    /// Records a run's end and what follows from it for its goal, in one transaction.
    async fn finish(
        &self,
        run_id: &str,
        goal_id: &str,
        dispatch: &Dispatch,
        outcome: Outcome,
    ) -> Result<(), SupervisorError> {
        match outcome {
            Outcome::Succeeded(response) => {
                self.succeed(run_id, goal_id, dispatch, &response).await
            }
            Outcome::Failed(cause) => {
                self.fail(run_id, goal_id, &dispatch.request_id, &cause)
                    .await
            }
            Outcome::RateLimited {
                cause,
                expected_reset_at_ms,
            } => {
                self.pause_rate_limited(
                    run_id,
                    goal_id,
                    &dispatch.request_id,
                    &cause,
                    expected_reset_at_ms,
                )
                .await
            }
            Outcome::Stopped(why) => {
                self.interrupt(run_id, goal_id, &dispatch.request_id, &why)
                    .await
            }
            Outcome::Uncertain(why) => {
                self.unconfirmed(run_id, goal_id, &dispatch.request_id, &why)
                    .await
            }
        }
    }

    /// Records a run paused on a provider usage/rate limit (`RateLimitRunState::RateLimited`)
    /// without consuming the goal's failure-retry budget. The goal stays `Degraded` with
    /// [`RUN_RATE_LIMITED`] detail until [`Self::resume_rate_limited`] transitions it cleanly
    /// back to `Ready` on reset, early quota recovery, or fallback handoff.
    pub async fn pause_rate_limited(
        &self,
        run_id: &str,
        goal_id: &str,
        request_id: &str,
        cause: &str,
        expected_reset_at_ms: Option<i64>,
    ) -> Result<(), SupervisorError> {
        let detail = format!("{RUN_RATE_LIMITED}: {cause}");
        let detected_at_ms = chrono::Utc::now().timestamp_millis();
        let (harness_id, account_id): (String, String) = sqlx::query_as(
            "SELECT harness_id, account_id FROM supervisor_goal_runs WHERE run_id = ?",
        )
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await?
        .unwrap_or_default();

        let mut tx = self.pool.begin_write().await?;
        end_run(&mut tx, run_id, "stopped", Some(&detail)).await?;
        let goal = require_goal(&mut tx, goal_id).await?;
        release_dispatch(&mut tx, goal_id, request_id).await?;
        let mut paused_revision = goal.revision;
        if matches!(goal.run_state, RunState::Dispatching | RunState::Running) {
            let degraded = transition_goal_in(
                &mut tx,
                &self.runtime,
                goal_id,
                goal.revision,
                goal.run_state,
                RunState::Degraded,
                Some(&detail),
            )
            .await?;
            paused_revision = degraded.revision;
        }
        let record = RateLimitedRunRecord {
            goal_id: goal_id.to_owned(),
            run_id: run_id.to_owned(),
            harness_id: if harness_id.is_empty() {
                harness_id
            } else {
                pane_agent(&harness_id)
            },
            account_id,
            state: RateLimitRunState::RateLimited,
            detected_at_ms,
            expected_reset_at_ms,
            reason: cause.to_owned(),
            goal_revision: paused_revision,
        };
        let encoded = serde_json::to_string(&record)
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(rate_limited_key(goal_id))
        .bind(encoded)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Reads the durable [`RateLimitedRunRecord`] for `goal_id`, if any.
    pub async fn rate_limited_record(
        &self,
        goal_id: &str,
    ) -> Result<Option<RateLimitedRunRecord>, SupervisorError> {
        let raw: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(rate_limited_key(goal_id))
            .fetch_optional(&self.pool)
            .await?;
        raw.map(|text| {
            serde_json::from_str::<RateLimitedRunRecord>(&text)
                .map_err(|error| SupervisorError::Storage(error.to_string()))
        })
        .transpose()
    }

    /// Explicitly cancels a rate-limited pause record (e.g. on user dismissal or manual typing).
    pub async fn cancel_rate_limited(&self, goal_id: &str) -> Result<bool, SupervisorError> {
        let mut tx = self.pool.begin_write().await?;
        let raw: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(rate_limited_key(goal_id))
            .fetch_optional(&mut *tx)
            .await?;
        let Some(text) = raw else {
            tx.commit().await?;
            return Ok(false);
        };
        let mut record: RateLimitedRunRecord = serde_json::from_str(&text)
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        if record.state != RateLimitRunState::RateLimited {
            tx.commit().await?;
            return Ok(false);
        }
        record.state = RateLimitRunState::Cancelled;
        let encoded = serde_json::to_string(&record)
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        sqlx::query("UPDATE hub_meta SET value = ? WHERE key = ?")
            .bind(encoded)
            .bind(rate_limited_key(goal_id))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Transitions a paused supervisor run from `RateLimited -> Ready` when its reset window
    /// arrives (`now_ms >= expected_reset_at_ms`), an early fresh quota probe shows recovery
    /// (`early_quota_recovered = true`), or an owner-approved `fallback_account` is supplied.
    ///
    /// If the owner paused, cancelled, or corrected the goal in the meantime (revision changed
    /// or state moved out of `Degraded` / `RUN_RATE_LIMITED`), marks the record `Cancelled` and
    /// leaves the goal untouched.
    pub async fn resume_rate_limited(
        &self,
        goal_id: &str,
        now_ms: i64,
        early_quota_recovered: bool,
        fallback_account: Option<&str>,
    ) -> Result<RateLimitTransition, SupervisorError> {
        let mut tx = self.pool.begin_write().await?;
        let raw: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(rate_limited_key(goal_id))
            .fetch_optional(&mut *tx)
            .await?;
        let Some(text) = raw else {
            tx.commit().await?;
            return Ok(RateLimitTransition::NotRateLimited {
                goal_id: goal_id.to_owned(),
            });
        };
        let mut record: RateLimitedRunRecord = serde_json::from_str(&text)
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        if record.state != RateLimitRunState::RateLimited {
            tx.commit().await?;
            return Ok(RateLimitTransition::NotRateLimited {
                goal_id: goal_id.to_owned(),
            });
        }

        let goal = require_goal(&mut tx, goal_id).await?;
        let still_rate_limited = goal.run_state == RunState::Degraded
            && goal.revision == record.goal_revision
            && goal
                .state_detail
                .as_deref()
                .is_some_and(|detail| detail.starts_with(RUN_RATE_LIMITED));
        if !still_rate_limited {
            record.state = RateLimitRunState::Cancelled;
            let encoded = serde_json::to_string(&record)
                .map_err(|error| SupervisorError::Storage(error.to_string()))?;
            sqlx::query("UPDATE hub_meta SET value = ? WHERE key = ?")
                .bind(encoded)
                .bind(rate_limited_key(goal_id))
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(RateLimitTransition::CancelledByOwnerOrRevision {
                goal_id: goal_id.to_owned(),
            });
        }

        let reset_due = record
            .expected_reset_at_ms
            .is_some_and(|reset_at| now_ms >= reset_at);
        if !early_quota_recovered && fallback_account.is_none() && !reset_due {
            tx.commit().await?;
            return Ok(RateLimitTransition::StillWaiting {
                goal_id: goal_id.to_owned(),
                expected_reset_at_ms: record.expected_reset_at_ms,
            });
        }

        let target_account = fallback_account
            .map(str::to_owned)
            .unwrap_or_else(|| record.account_id.clone());
        if let Some(account) = fallback_account {
            if !record.harness_id.is_empty() {
                let queued_id = queued_run(&mut tx, goal_id).await?;
                sqlx::query(
                    "UPDATE supervisor_goal_runs SET harness_id = ?, account_id = ? WHERE run_id = ?",
                )
                .bind(&record.harness_id)
                .bind(account)
                .bind(queued_id)
                .execute(&mut *tx)
                .await?;
            }
        }
        // Clear the lane's quota_blocked bit inside the same transaction so the ready run can start.
        sqlx::query("UPDATE lanes SET quota_blocked = 0 WHERE key = ?")
            .bind(&goal.lane_key)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE spend_guard_sessions SET quota_blocked = 0, notice_count = 0
              WHERE session_key = (SELECT lead_session_key FROM lanes WHERE key = ?)
                AND NOT EXISTS(SELECT 1 FROM lanes l
                     WHERE l.lead_session_key = spend_guard_sessions.session_key
                       AND l.quota_blocked = 1)",
        )
        .bind(&goal.lane_key)
        .execute(&mut *tx)
        .await?;

        self.requeue(&mut tx, goal_id, goal.revision).await?;
        record.state = RateLimitRunState::Ready;
        record.account_id = target_account.clone();
        let encoded = serde_json::to_string(&record)
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        sqlx::query("UPDATE hub_meta SET value = ? WHERE key = ?")
            .bind(encoded)
            .bind(rate_limited_key(goal_id))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;

        self.runtime.changes().announce(goal_id);
        self.runtime.poke_wakes();
        self.runtime.poke_dispatcher();

        Ok(RateLimitTransition::TransitionedToReady {
            goal_id: goal_id.to_owned(),
            from: RateLimitRunState::RateLimited,
            to: RateLimitRunState::Ready,
            harness_id: record.harness_id,
            account_id: target_account,
        })
    }

    /// Sweeps every `RateLimited` supervisor run whose `expected_reset_at_ms <= now_ms` and
    /// transitions due runs cleanly from `RateLimited -> Ready`.
    pub async fn resume_due_rate_limited(
        &self,
        now_ms: i64,
    ) -> Result<Vec<RateLimitTransition>, SupervisorError> {
        let keys: Vec<String> =
            sqlx::query_scalar("SELECT key FROM hub_meta WHERE key LIKE ? ORDER BY key")
                .bind(format!("{RATE_LIMITED_KEY_PREFIX}%"))
                .fetch_all(&self.pool)
                .await?;
        let mut transitions = Vec::new();
        for key in keys {
            let Some(goal_id) = key.strip_prefix(RATE_LIMITED_KEY_PREFIX) else {
                continue;
            };
            let transition = self
                .resume_rate_limited(goal_id, now_ms, false, None)
                .await?;
            if matches!(
                transition,
                RateLimitTransition::TransitionedToReady { .. }
                    | RateLimitTransition::CancelledByOwnerOrRevision { .. }
            ) {
                transitions.push(transition);
            }
        }
        Ok(transitions)
    }

    /// A run whose start or result is not known. It is not a failed attempt and is never started
    /// again by itself: the goal is held for the owner, with the pane kept for him to read.
    async fn unconfirmed(
        &self,
        run_id: &str,
        goal_id: &str,
        request_id: &str,
        why: &str,
    ) -> Result<(), SupervisorError> {
        let detail = format!("{RUN_UNCONFIRMED}: run {run_id}: {why}");
        let mut tx = self.pool.begin_write().await?;
        end_run(&mut tx, run_id, "stopped", Some(&detail)).await?;
        let goal = require_goal(&mut tx, goal_id).await?;
        release_dispatch(&mut tx, goal_id, request_id).await?;
        let held = matches!(goal.run_state, RunState::Dispatching | RunState::Running);
        if held {
            transition_goal_in(
                &mut tx,
                &self.runtime,
                goal_id,
                goal.revision,
                goal.run_state,
                RunState::AwaitingOwner,
                Some(&detail),
            )
            .await?;
        }
        tx.commit().await?;
        if held {
            super::after_settle(&self.pool, &self.runtime, goal_id, RunState::AwaitingOwner).await;
            self.tell_unconfirmed(goal_id, run_id, why).await;
        }
        Ok(())
    }

    /// 3a/3b: a goal held on a run whose end is not known reaches the owner's messenger, not only
    /// the app's transcript.
    async fn tell_unconfirmed(&self, goal_id: &str, run_id: &str, why: &str) {
        if let Err(error) =
            crate::spend_guard::tell_run_unconfirmed(&self.pool, goal_id, run_id, why).await
        {
            tracing::warn!(%error, run_id, "a held run was not told to the owner");
        }
    }

    async fn succeed(
        &self,
        run_id: &str,
        goal_id: &str,
        dispatch: &Dispatch,
        response: &str,
    ) -> Result<(), SupervisorError> {
        let session: Option<String> =
            sqlx::query_scalar("SELECT fap_thread FROM supervisor_goal_runs WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(&self.pool)
                .await?;
        // Before the run ends: only a live run may ask for its lane.
        if let Some(question) = super::admission::owner_question(response) {
            self.ask_owner(run_id, goal_id, question).await?;
        }
        let mut tx = self.pool.begin_write().await?;
        end_run(&mut tx, run_id, "succeeded", None).await?;
        sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(response_key(goal_id))
        .bind(response)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        // Committed first: a succeeded run is never run again, whatever the receipt meets.
        let settled = Receipt::Settled {
            run_id: run_id.to_owned(),
            provider_session_id: session.unwrap_or_default(),
        };
        super::record_receipt(
            &self.pool,
            &self.runtime,
            &dispatch.request_id,
            dispatch.generation,
            &settled,
        )
        .await?;
        Ok(())
    }

    /// Records the question the run ended with, as the `lane_ask` tool would, so the settled run
    /// is held for the owner instead of graded.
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
        if let Err(error) = ask::ask(
            &self.pool,
            &reporter,
            &evidence::GitRemote,
            &lane,
            &question,
            now,
        )
        .await
        {
            tracing::warn!(%error, goal_id, "a run's question for the owner was not recorded");
        }
        Ok(())
    }

    async fn fail(
        &self,
        run_id: &str,
        goal_id: &str,
        request_id: &str,
        cause: &str,
    ) -> Result<(), SupervisorError> {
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
        let retry = next_harness(&harnesses, &failed).is_some();
        let failure = if retry {
            cause.to_owned()
        } else {
            format!("{EXHAUSTED}{cause}")
        };
        let detail = format!("{RUN_FAILED}: {cause}");
        let mut tx = self.pool.begin_write().await?;
        end_run(&mut tx, run_id, "failed", Some(&failure)).await?;
        let goal = require_goal(&mut tx, goal_id).await?;
        release_dispatch(&mut tx, goal_id, request_id).await?;
        let mut held = false;
        if matches!(goal.run_state, RunState::Dispatching | RunState::Running) {
            let degraded = transition_goal_in(
                &mut tx,
                &self.runtime,
                goal_id,
                goal.revision,
                goal.run_state,
                RunState::Degraded,
                Some(&detail),
            )
            .await?;
            if retry {
                self.requeue(&mut tx, goal_id, degraded.revision).await?;
            } else {
                transition_goal_in(
                    &mut tx,
                    &self.runtime,
                    goal_id,
                    degraded.revision,
                    RunState::Degraded,
                    RunState::AwaitingOwner,
                    Some(&detail),
                )
                .await?;
                held = true;
            }
        }
        tx.commit().await?;
        if held {
            super::after_settle(&self.pool, &self.runtime, goal_id, RunState::AwaitingOwner).await;
        }
        Ok(())
    }

    /// Gives a `degraded` goal its next intent; one a correction already wrote is used as it is.
    async fn requeue(
        &self,
        conn: &mut SqliteConnection,
        goal_id: &str,
        revision: i64,
    ) -> Result<(), SupervisorError> {
        let pending: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches WHERE goal_id = ? AND state = 'ready')",
        )
        .bind(goal_id)
        .fetch_one(&mut *conn)
        .await?;
        if pending {
            transition_goal_in(
                conn,
                &self.runtime,
                goal_id,
                revision,
                RunState::Degraded,
                RunState::Ready,
                None,
            )
            .await?;
        } else {
            super::requeue_degraded_in(conn, &self.runtime, goal_id, revision, &now_rfc3339())
                .await?;
        }
        Ok(())
    }

    /// A run that ended neither way (stopped, or lost with its process). The goal goes back to
    /// the queue unless the owner holds it; this is not a failed attempt.
    async fn interrupt(
        &self,
        run_id: &str,
        goal_id: &str,
        request_id: &str,
        why: &str,
    ) -> Result<(), SupervisorError> {
        let mut tx = self.pool.begin_write().await?;
        end_run(&mut tx, run_id, "stopped", Some(why)).await?;
        let goal = require_goal(&mut tx, goal_id).await?;
        release_dispatch(&mut tx, goal_id, request_id).await?;
        if matches!(goal.run_state, RunState::Dispatching | RunState::Running) {
            let degraded = transition_goal_in(
                &mut tx,
                &self.runtime,
                goal_id,
                goal.revision,
                goal.run_state,
                RunState::Degraded,
                Some(why),
            )
            .await?;
            self.requeue(&mut tx, goal_id, degraded.revision).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Settles what an earlier process left running, before the first dispatch.
    ///
    /// - A run records its pane before the work is handed to it ([`Self::opened`]), so a pane
    ///   opened just before a restart is settled below like any pane run. A run with a launch
    ///   request but no recorded pane may still have one the daemon opened: its goal is held for
    ///   the owner, and restart reconciliation holds its claim as an uncertain delivery, never
    ///   started again.
    /// - A pane run whose turn ended meanwhile is recorded as it ended, and its pane closed or kept
    ///   as for a run that ended here. One still running is stopped (interrupt, then the pane's
    ///   exit) before its goal is queued again. One whose result or stop is not known holds the
    ///   goal for the owner ([`RUN_UNCONFIRMED`]).
    /// - A run on a harness thread with no pane was started by an earlier version: this one records
    ///   a pane with every run it starts ([`Self::opened`]). The update cut it off mid-step, so it
    ///   is never started again by itself ([`Self::cut_off_left`]).
    /// - Every kept pane's guard is taken over by this hub; a pane gone meanwhile is recorded.
    pub async fn recover(&self) -> Result<(), SupervisorError> {
        type Left = (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let rows: Vec<Left> = sqlx::query_as(
            "SELECT run_id, goal_id, harness_id, fap_thread, pane_state, pane_request, pane_launch
               FROM supervisor_goal_runs
              WHERE state = 'running' AND instr(run_id, 'review:') <> 1",
        )
        .fetch_all(&self.pool)
        .await?;
        for (run_id, goal_id, harness, thread, pane_state, request, launch) in rows {
            let Some(thread) = thread else {
                let mut conn = self.pool.acquire().await?;
                end_run(
                    &mut conn,
                    &run_id,
                    "stopped",
                    Some("the hub restarted before the run reported a thread"),
                )
                .await?;
                drop(conn);
                // The daemon may have opened its pane without the answer reaching this record: a
                // live agent nobody follows, so the owner decides.
                if launch.is_some() {
                    self.unconfirmed_left(&run_id, &goal_id).await?;
                }
                continue;
            };
            let request_id: Option<String> = sqlx::query_scalar(
                "SELECT request_id FROM supervisor_dispatches
                  WHERE goal_id = ? AND state IN ('claimed','accepted','started')
                  ORDER BY id DESC LIMIT 1",
            )
            .bind(&goal_id)
            .fetch_optional(&self.pool)
            .await?;
            let request_id = request_id.unwrap_or_default();
            if pane_state.is_some() {
                let request = request.unwrap_or_else(|| run_id.clone());
                self.recover_pane(&run_id, &goal_id, &harness, &thread, &request, &request_id)
                    .await?;
                continue;
            }
            self.cut_off_left(&run_id, &goal_id, &request_id).await?;
        }
        self.adopt_kept().await?;
        // No run of an earlier process takes an answer any more.
        for goal_id in self.asking_goals().await? {
            if let Some(goal) = goal_of(&self.pool, &goal_id).await? {
                self.close_question(&goal, "the hub restarted").await?;
            }
        }
        Ok(())
    }

    /// Settles the pane run `run_id` an earlier process left running.
    async fn recover_pane(
        &self,
        run_id: &str,
        goal_id: &str,
        harness: &str,
        session: &str,
        request: &str,
        request_id: &str,
    ) -> Result<(), SupervisorError> {
        let Some(launcher) = self.workers.launcher() else {
            return self.unconfirmed_left(run_id, goal_id).await;
        };
        let outcome = match launcher.host().turn_result(request).await {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(%error, run_id, "the result of a run left by an earlier process was not read");
                return self.unconfirmed_left(run_id, goal_id).await;
            }
        };
        let usage = match &outcome {
            TurnOutcome::Finished { usage, .. } => *usage,
            _ => None,
        };
        let ended = match outcome {
            TurnOutcome::Running => {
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
                    return self.unconfirmed_left(run_id, goal_id).await;
                }
                record_turn(&self.pool, request, Some(goal_id), harness, None)
                    .await
                    .map_err(guard_error)?;
                self.pane_closed(session).await?;
                return self
                    .interrupt(
                        run_id,
                        goal_id,
                        request_id,
                        "the hub restarted during the run",
                    )
                    .await;
            }
            TurnOutcome::Finished { text, .. } => Outcome::Succeeded(text),
            TurnOutcome::Failed { code, message } => {
                let cause = format!("{code}: {message}");
                if is_rate_limit_failure(&code, &message) {
                    Outcome::RateLimited {
                        expected_reset_at_ms: parse_reset_at_ms(&message),
                        cause,
                    }
                } else {
                    Outcome::Failed(cause)
                }
            }
            TurnOutcome::Stopped => Outcome::Stopped("the run was stopped".into()),
            TurnOutcome::PaneGone => Outcome::Failed(format!(
                "{}: the pane of run {run_id} closed before its turn ended",
                pane::PANE_GONE
            )),
            TurnOutcome::Unknown { reason } => Outcome::Uncertain(format!(
                "the result of run {run_id} is not known: {}",
                reason.as_deref().unwrap_or("no reason given")
            )),
        };
        record_turn(&self.pool, request, Some(goal_id), harness, usage)
            .await
            .map_err(guard_error)?;
        let close = matches!(ended, Outcome::Succeeded(_) | Outcome::Stopped(_));
        let dispatch = {
            let mut conn = self.pool.acquire().await?;
            super::require_dispatch(&mut conn, request_id).await
        };
        match dispatch {
            Ok(dispatch) => self.finish(run_id, goal_id, &dispatch, ended).await?,
            // No claim is left to settle: the goal is held, the result stays in the pane.
            Err(error) => {
                tracing::warn!(%error, run_id, "a finished run left by an earlier process has no dispatch");
                return self.unconfirmed_left(run_id, goal_id).await;
            }
        }
        let state = if close {
            match launcher.close(session).await {
                Ok(()) => "closed",
                Err(error) => {
                    tracing::warn!(%error, run_id, "a finished worker pane was not closed; it is left for the owner");
                    "kept"
                }
            }
        } else {
            "kept"
        };
        sqlx::query("UPDATE supervisor_goal_runs SET pane_state = ? WHERE run_id = ?")
            .bind(state)
            .bind(run_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Settles run `run_id`, which an earlier version started on a harness thread of its own and
    /// the update cut off mid-step. It may be partly done, so it is never started again by itself.
    /// This version has no harness host to stop that thread, so the owner is told to check that it
    /// no longer runs; the run is recorded cut off
    /// ([`RUN_CUT_OFF`]) and its claim released, and the goal held for the owner
    /// ([`RUN_UNCONFIRMED`]), who is told once what was cut off and how to go on. His approval runs
    /// the step once more, and its worker is told that it may be partly done.
    async fn cut_off_left(
        &self,
        run_id: &str,
        goal_id: &str,
        request_id: &str,
    ) -> Result<(), SupervisorError> {
        let asked: Option<String> = sqlx::query_scalar(
            "SELECT instruction FROM supervisor_dispatches WHERE request_id = ?",
        )
        .bind(request_id)
        .fetch_optional(&self.pool)
        .await?;
        let mut tx = self.pool.begin_write().await?;
        end_run(
            &mut tx,
            run_id,
            "stopped",
            Some(&format!(
                "{RUN_CUT_OFF}: the update to this version ended the run while it worked"
            )),
        )
        .await?;
        release_dispatch(&mut tx, goal_id, request_id).await?;
        let goal = require_goal(&mut tx, goal_id).await?;
        let hold = !goal.run_state.is_owner_hold() && !goal.run_state.is_terminal();
        if hold {
            transition_goal_in(
                &mut tx,
                &self.runtime,
                goal_id,
                goal.revision,
                goal.run_state,
                RunState::AwaitingOwner,
                Some(&format!(
                    "{RUN_UNCONFIRMED}: run {run_id} was cut off by the update and may be partly done"
                )),
            )
            .await?;
        }
        tx.commit().await?;
        if hold {
            if let Err(error) =
                crate::spend_guard::tell_run_cut_off(&self.pool, goal_id, run_id, asked.as_deref())
                    .await
            {
                tracing::warn!(%error, run_id, "a run the update cut off was not told to the owner");
            }
        }
        Ok(())
    }

    /// Holds the goal of a run an earlier process left, which may still be live.
    async fn unconfirmed_left(&self, run_id: &str, goal_id: &str) -> Result<(), SupervisorError> {
        let goal = goal_of(&self.pool, goal_id).await?;
        if let Some(goal) =
            goal.filter(|goal| !goal.run_state.is_owner_hold() && !goal.run_state.is_terminal())
        {
            super::transition_goal(
                &self.pool,
                &self.runtime,
                goal_id,
                goal.revision,
                goal.run_state,
                RunState::AwaitingOwner,
                Some(&format!(
                    "{RUN_UNCONFIRMED}: run {run_id} may still be live and was not stopped"
                )),
            )
            .await?;
            self.tell_unconfirmed(
                goal_id,
                run_id,
                "Ferryx stopped while it ran, and it may still be running",
            )
            .await;
        }
        Ok(())
    }

    /// Takes over the guards of the panes failed runs kept for the owner; one gone meanwhile is
    /// recorded closed. A guard that cannot be renewed leaves its pane's governed commands refused.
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

async fn end_run(
    conn: &mut SqliteConnection,
    run_id: &str,
    state: &str,
    failure: Option<&str>,
) -> Result<(), SupervisorError> {
    sqlx::query(
        "UPDATE supervisor_goal_runs SET state = ?, failure = ?, ended_at = ? WHERE run_id = ?",
    )
    .bind(state)
    .bind(failure)
    .bind(now_rfc3339())
    .bind(run_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn clear_session(conn: &mut SqliteConnection, goal_id: &str) -> Result<(), SupervisorError> {
    sqlx::query(
        "UPDATE supervisor_execution_bindings SET provider_session_id = NULL, run_id = NULL, updated_at = ?
          WHERE goal_id = ?",
    )
    .bind(now_rfc3339())
    .bind(goal_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Takes an ended run's dispatch out of flight, so the goal can be given a new one.
async fn release_dispatch(
    conn: &mut SqliteConnection,
    goal_id: &str,
    request_id: &str,
) -> Result<(), SupervisorError> {
    sqlx::query(
        "UPDATE supervisor_dispatches SET state = 'superseded', updated_at = ?
          WHERE request_id = ? AND state IN ('claimed','accepted','started')",
    )
    .bind(now_rfc3339())
    .bind(request_id)
    .execute(&mut *conn)
    .await?;
    clear_session(conn, goal_id).await
}

pub mod pane;
mod question;

#[cfg(test)]
mod tests {
    use super::*;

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

    async fn seed_running_goal(
        pool: &SqlitePool,
        runtime: &SupervisorRuntime,
        run_id: &str,
    ) -> (String, String, String) {
        let identity = crate::supervisor::ensure_identity(pool, "desktop:owner")
            .await
            .unwrap();
        let project = crate::supervisor::create_project(
            pool,
            &identity.supervisor_id,
            "ferryx",
            "github.com/example/ferryx",
        )
        .await
        .unwrap();
        crate::supervisor::bind_project_host(
            pool,
            &project.project_id,
            crate::agent_control::LOCAL_HOST_ID,
            "/tmp/ferryx-test/.git",
        )
        .await
        .unwrap();
        let admission = crate::supervisor::admit_request(
            pool,
            runtime,
            &crate::supervisor::AdmitRequest {
                supervisor_id: identity.supervisor_id,
                owner_principal: identity.owner_principal,
                source_adapter: crate::supervisor::ChannelProvider::DESKTOP,
                source_message_id: format!("msg-{run_id}"),
                body: format!("run {run_id}"),
                project_id: project.project_id,
                channel_binding_id: None,
                target: crate::supervisor::ExecutionTarget {
                    kind: ExecutionKind::Pty,
                    host_id: crate::agent_control::LOCAL_HOST_ID.to_owned(),
                },
                title: format!("Test Goal {run_id}"),
                cwd: "/tmp/ferryx-test".to_owned(),
                instruction: "Continue work".to_owned(),
                requirements: vec![crate::goals::contract::RequirementSpec {
                    id: "r1".into(),
                    text: "tests pass".into(),
                    verifier: "manual:ok".into(),
                }],
                mode: crate::goals::types::GoalMode::Supervised,
                turn_limit: 5,
                operation_grant: crate::supervisor::OperationClass::BASELINE.to_vec(),
            },
        )
        .await
        .unwrap();
        let goal_id = admission.receipt.goal_id;
        let lane_key = admission.receipt.lane_key;
        let request_id = admission.receipt.dispatch_request_id;
        let session_id = format!("sess-{run_id}");
        claim_dispatch(pool, runtime, &request_id, admission.receipt.revision, 1)
            .await
            .unwrap();
        attach_session(pool, &goal_id, 1, &session_id)
            .await
            .unwrap();
        record_start(pool, runtime, &request_id, 1, run_id, &session_id)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, account_id, state, created_at)
             VALUES(?, ?, 1, 'codex', 'codex-a', 'running', ?)",
        )
        .bind(run_id)
        .bind(&goal_id)
        .bind(now_rfc3339())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("UPDATE lanes SET quota_blocked = 1 WHERE key = ?")
            .bind(&lane_key)
            .execute(pool)
            .await
            .unwrap();
        (goal_id, lane_key, request_id)
    }

    #[tokio::test]
    async fn rate_limited_run_transitions_cleanly_to_ready_on_reset_or_early_recovery() {
        let pool = crate::storage::memory().await.unwrap();
        let runtime = SupervisorRuntime::of_test_thread();
        let queue = RunQueue::new(pool.clone(), Arc::clone(&runtime));
        let (goal_id, lane_key, request_id) = seed_running_goal(&pool, &runtime, "run-1").await;

        let reset_at = 1_800_000_000_000i64;
        queue
            .pause_rate_limited(
                "run-1",
                &goal_id,
                &request_id,
                "QUOTA_EXCEEDED: usage limit reached",
                Some(reset_at),
            )
            .await
            .unwrap();

        let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
        assert_eq!(goal.run_state, RunState::Degraded);
        assert!(goal
            .state_detail
            .as_deref()
            .unwrap()
            .starts_with(RUN_RATE_LIMITED));
        assert!(
            !failed_for_good(&pool, &goal).await.unwrap(),
            "rate-limited goals are resumable, not failed for good"
        );
        let rec = queue.rate_limited_record(&goal_id).await.unwrap().unwrap();
        assert_eq!(rec.state, RateLimitRunState::RateLimited);
        assert_eq!(rec.expected_reset_at_ms, Some(reset_at));

        // Before reset time without early recovery -> still waiting.
        assert_eq!(
            queue
                .resume_rate_limited(&goal_id, reset_at - 1, false, None)
                .await
                .unwrap(),
            RateLimitTransition::StillWaiting {
                goal_id: goal_id.clone(),
                expected_reset_at_ms: Some(reset_at),
            }
        );

        // At reset time -> transitions cleanly RateLimited -> Ready and lifts lane quota_blocked!
        let transitioned = queue.resume_due_rate_limited(reset_at).await.unwrap();
        assert_eq!(
            transitioned,
            vec![RateLimitTransition::TransitionedToReady {
                goal_id: goal_id.clone(),
                from: RateLimitRunState::RateLimited,
                to: RateLimitRunState::Ready,
                harness_id: "codex".into(),
                account_id: "codex-a".into(),
            }]
        );
        let resumed_goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
        assert_eq!(resumed_goal.run_state, RunState::Ready);
        assert!(!crate::spend_guard::lane_quota_blocked(&pool, &lane_key).await);
        let ready_dispatches: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM supervisor_dispatches WHERE goal_id = ? AND state = 'ready'",
        )
        .bind(&goal_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(ready_dispatches, 1);

        // Second sweep is a no-op (idempotent).
        assert!(queue
            .resume_due_rate_limited(reset_at + 5_000)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn rate_limited_run_supports_early_recovery_fallback_account_and_owner_cancel() {
        let pool = crate::storage::memory().await.unwrap();
        let runtime = SupervisorRuntime::of_test_thread();
        let queue = RunQueue::new(pool.clone(), Arc::clone(&runtime));

        // Case 1: Fallback account handoff before reset time queues the new account.
        let (g1, _, req1) = seed_running_goal(&pool, &runtime, "run-fb").await;
        queue
            .pause_rate_limited("run-fb", &g1, &req1, "429", Some(1_900_000_000_000))
            .await
            .unwrap();
        let moved = queue
            .resume_rate_limited(&g1, 1_800_000_000_000, false, Some("codex-backup"))
            .await
            .unwrap();
        assert_eq!(
            moved,
            RateLimitTransition::TransitionedToReady {
                goal_id: g1.clone(),
                from: RateLimitRunState::RateLimited,
                to: RateLimitRunState::Ready,
                harness_id: "codex".into(),
                account_id: "codex-backup".into(),
            }
        );
        let queued_account: String = sqlx::query_scalar(
            "SELECT account_id FROM supervisor_goal_runs WHERE goal_id = ? AND state = 'queued'",
        )
        .bind(&g1)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(queued_account, "codex-backup");

        // Case 2: Owner pauses goal before reset -> revision bumps -> auto-resume cancels cleanly.
        let (g2, _, req2) = seed_running_goal(&pool, &runtime, "run-own").await;
        queue
            .pause_rate_limited("run-own", &g2, &req2, "429", Some(1_800_000_000_000))
            .await
            .unwrap();
        let degraded = goal_of(&pool, &g2).await.unwrap().unwrap();
        crate::supervisor::transition_goal(
            &pool,
            &runtime,
            &g2,
            degraded.revision,
            RunState::Degraded,
            RunState::Paused,
            Some("owner paused"),
        )
        .await
        .unwrap();
        let cancelled = queue
            .resume_rate_limited(&g2, 1_900_000_000_000, true, None)
            .await
            .unwrap();
        assert_eq!(
            cancelled,
            RateLimitTransition::CancelledByOwnerOrRevision {
                goal_id: g2.clone(),
            }
        );
        assert_eq!(
            goal_of(&pool, &g2).await.unwrap().unwrap().run_state,
            RunState::Paused
        );

        // Case 3: Explicit cancel_rate_limited marks the record Cancelled and blocks auto-resume.
        let (g3, _, req3) = seed_running_goal(&pool, &runtime, "run-dismiss").await;
        queue
            .pause_rate_limited("run-dismiss", &g3, &req3, "429", Some(1_800_000_000_000))
            .await
            .unwrap();
        assert!(queue.cancel_rate_limited(&g3).await.unwrap());
        assert!(!queue.cancel_rate_limited(&g3).await.unwrap());
        assert_eq!(
            queue.rate_limited_record(&g3).await.unwrap().unwrap().state,
            RateLimitRunState::Cancelled
        );
        assert_eq!(
            queue
                .resume_rate_limited(&g3, 1_900_000_000_000, true, None)
                .await
                .unwrap(),
            RateLimitTransition::NotRateLimited { goal_id: g3 }
        );
    }
}
