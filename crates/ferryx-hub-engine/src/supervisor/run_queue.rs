//! Runs a goal's worker on a registered harness through [`AgentHost`], one row of
//! `supervisor_goal_runs` per attempt.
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
use std::sync::Arc;

use serde_json::Value;
use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::{broadcast, Mutex};

use super::autonomy::DecisionGate;
use super::changes::Change;
use super::orchestration::{AgentHost, HarnessInfo, RunEnd, RunEvent, RunRequest};
use super::receipts::PAIRED_SETTLE_UNOBSERVED;
use super::usage_limits::record_usage;
use super::{
    attach_session, claim_dispatch, confirm_claim_before_transmit, goal_of, record_start,
    require_goal, transition_goal_in, Dispatch, ExecutionBinding, ExecutionKind, Receipt, RunState,
    SupervisorError, SupervisorGoal, SupervisorRuntime,
};
use crate::paired_lane::PAIRED_HOST_UNREACHABLE;
use crate::storage::{now_rfc3339, WriteTx};

/// The goal is waiting for a run slot; the reason follows the code.
pub const RUN_QUEUED: &str = "RUN_QUEUED";
/// Leads the lane's queued reason while a limit, a fence, a pin or a missing agent holds the goal's
/// run or review: the owner is told of it as long as it stands
/// ([`crate::spend_guard::send_notices`]).
pub const RUN_HELD: &str = "RUN_HELD: ";
/// A run failed; the cause follows the code.
pub const RUN_FAILED: &str = "RUN_FAILED";
/// The harness is waiting for an answer ([`RunQueue::answer`]).
pub const RUN_NEEDS_ANSWER: &str = "RUN_NEEDS_ANSWER";
/// A run left by an earlier process could not be confirmed stopped.
pub const RUN_UNCONFIRMED: &str = "RUN_UNCONFIRMED";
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
    Ok(!paired && !super::launch_retry_pending(pool, &goal.goal_id, detail).await?)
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

/// The environment variable naming a worker's session to the hub tools.
const SESSION_ENV: &str = "FERRYX_SESSION_ID";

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

/// Whether `session` is the thread of a hub run. A thread is not a terminal pane: nothing may
/// read, stop or watch it through agent control.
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
    thread: Option<String>,
    cause: Option<String>,
    changes: broadcast::Receiver<Change>,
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

enum Outcome {
    /// With the harness's final response.
    Succeeded(String),
    Failed(String),
    Stopped(String),
}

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
    host: Arc<dyn AgentHost>,
    default_harness: Option<String>,
    /// Answers harness questions as it answers session prompts; `None` asks the owner all.
    gate: Option<Arc<DecisionGate>>,
    /// Held from counting slots until the run row says `running`.
    admission: Arc<Mutex<()>>,
    /// Commands of live runs waiting for the owner, by question request id.
    commands: question::Commands,
    /// Told the goal id after each run's end is recorded.
    #[cfg(any(test, feature = "test-support"))]
    pub ended: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

impl RunQueue {
    pub fn new(
        pool: SqlitePool,
        runtime: Arc<SupervisorRuntime>,
        host: Arc<dyn AgentHost>,
    ) -> Self {
        Self {
            pool,
            runtime,
            host,
            default_harness: None,
            gate: None,
            admission: Arc::new(Mutex::new(())),
            commands: question::Commands::default(),
            #[cfg(any(test, feature = "test-support"))]
            ended: None,
        }
    }

    /// The host this queue runs workers on; delivery reviews run there too.
    pub(super) fn agent_host(&self) -> Arc<dyn AgentHost> {
        Arc::clone(&self.host)
    }

    /// The harness of goals that name none; otherwise the first available one.
    pub fn with_default_harness(mut self, harness_id: impl Into<String>) -> Self {
        self.default_harness = Some(harness_id.into());
        self
    }

    /// Lets `gate` answer what the owner's rules and past answers settle.
    pub fn with_prompt_gate(mut self, gate: Arc<DecisionGate>) -> Self {
        self.gate = Some(gate);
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

    /// Sends the harness the answer to a question a live run of `goal_id` asked.
    pub async fn answer(
        &self,
        goal_id: &str,
        request_id: &str,
        answer: Value,
    ) -> Result<(), SupervisorError> {
        if request_id.starts_with(question::COMMAND_REQUEST) {
            return self.answer_command(goal_id, request_id, &answer).await;
        }
        let thread: Option<String> = sqlx::query_scalar(
            "SELECT fap_thread FROM supervisor_goal_runs
              WHERE goal_id = ? AND state = 'running' AND fap_thread IS NOT NULL",
        )
        .bind(goal_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(thread) = thread else {
            return Err(SupervisorError::NotFound {
                kind: "live run",
                id: goal_id.to_owned(),
            });
        };
        self.host
            .answer(&thread, request_id, answer)
            .await
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        self.answered(goal_id, request_id).await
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
        let harnesses = match self.host.harnesses().await {
            Ok(harnesses) => harnesses,
            Err(error) => {
                return Ok(RunAdmission::Waiting(format!(
                    "{RUN_QUEUED}: the agent host did not list its harnesses: {error}"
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
        let account_env = if account.is_empty() {
            Vec::new()
        } else {
            match self.host.account_env(&harness_id, &account).await {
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
        if let Some(sibling) = self.writing_sibling(&goal.goal_id).await? {
            return Ok(RunAdmission::Waiting(format!(
                "{RUN_QUEUED}: goal {sibling} is writing the same paths"
            )));
        }
        // Subscribe before the claim, so no hold committed after it is missed.
        let changes = self.runtime.changes().subscribe();
        let thread = binding.provider_session_id.clone().filter(|_| {
            harness.resume
                && history
                    .last
                    .as_ref()
                    .is_some_and(|(last, _)| *last == harness_id)
        });
        // The slot is taken before the claim, so a failed write never strands a claim.
        let mut tx = self.pool.begin_write().await?;
        if thread.is_none() {
            clear_session(&mut tx, &goal.goal_id).await?;
        }
        let run_id = queued_run(&mut tx, &goal.goal_id).await?;
        sqlx::query(
            "UPDATE supervisor_goal_runs SET state = 'running', harness_id = ?, account_id = ?,
                    queued_reason = NULL, fap_thread = ?
              WHERE run_id = ?",
        )
        .bind(&harness_id)
        .bind(&account)
        .bind(&thread)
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
            thread,
            cause: history.cause,
            changes,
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
        let limits: Vec<(String, i64)> = sqlx::query_as(
            "SELECT account_id, max_running FROM supervisor_harness_limits
              WHERE harness_id = ? AND account_id IN ('', ?)",
        )
        .bind(harness)
        .bind(account)
        .fetch_all(&self.pool)
        .await?;
        for (scope, max) in limits {
            let running: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM supervisor_goal_runs
                  WHERE harness_id = ? AND state = 'running' AND (? = '' OR account_id = ?)",
            )
            .bind(harness)
            .bind(&scope)
            .bind(&scope)
            .fetch_one(&self.pool)
            .await?;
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

    /// Prepares the goal's own worktree, starts the run and follows it to its recorded end.
    pub async fn execute(self, mut run: AdmittedRun) {
        let outcome = self.drive(&mut run).await;
        let goal_id = run.goal.goal_id.clone();
        if let Err(error) = self.close_question(&run.goal, "the run ended").await {
            tracing::error!(%error, %goal_id, "an unanswered question was not reported closed");
        }
        if let Some(outcome) = outcome {
            if let Err(error) = self
                .finish(&run.run_id, &goal_id, &run.dispatch, outcome)
                .await
            {
                tracing::error!(%error, %goal_id, run_id = %run.run_id, "the end of a run was not recorded");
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

    async fn request_of(&self, run: &AdmittedRun) -> Result<RunRequest, SupervisorError> {
        let cwd: Option<String> = sqlx::query_scalar("SELECT cwd FROM lanes WHERE key = ?")
            .bind(&run.goal.lane_key)
            .fetch_optional(&self.pool)
            .await?;
        let cwd = cwd.ok_or_else(|| SupervisorError::NotFound {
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
            prompt.push_str(&format!(
                "\n\nThe previous attempt at this work failed: {cause}\nDeal with that cause; keep what is already done."
            ));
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
        // Who the worker is to `lane_report` and `lane_ask`, which also refuse the owner's own
        // actions to anything that names a session.
        let mut env = vec![(SESSION_ENV.to_owned(), run.run_id.clone())];
        env.extend(run.account_env.iter().cloned());
        Ok(RunRequest {
            run_id: run.run_id.clone(),
            harness_id: run.harness.id.clone(),
            model,
            cwd,
            prompt,
            thread: run.thread.clone(),
            image_paths: Vec::new(),
            env,
            permission: None,
            effort: None,
            vault_access: true,
        })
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
        let request = match self.request_of(run).await {
            Ok(request) => request,
            Err(error) => return Some(Outcome::Failed(error.to_string())),
        };
        // The last check; the run follows with no other await in between.
        if let Err(error) =
            confirm_claim_before_transmit(&self.pool, &self.runtime, &run.dispatch.request_id).await
        {
            return Some(Outcome::Stopped(error.to_string()));
        }
        let cwd = request.cwd.clone();
        let mut events = match self.host.run(request).await {
            Ok(events) => events,
            Err(error) => return Some(Outcome::Failed(error.to_string())),
        };
        let mut thread = None;
        let mut stopping = false;
        // Every driver reports a turn's usage when it ends (one that answers several messages
        // reports each), so the run's total is their sum.
        let mut used = 0_u64;
        loop {
            tokio::select! {
                event = events.recv() => match event {
                    Some(RunEvent::Started { thread: started }) => {
                        if let Err(error) = self.started(run, &started).await {
                            self.stop(&started).await;
                            return Some(Outcome::Failed(format!("the start was not recorded: {error}")));
                        }
                        thread = Some(started);
                        stopping = self.apply_changes(run, thread.as_deref()).await;
                    }
                    Some(RunEvent::NeedsAnswer { request_id, prompt }) => {
                        let offered = crate::spend_guard::observe_question(
                            &self.pool,
                            &run.harness.id,
                            &request_id,
                            &prompt,
                        );
                        let refused = match offered.await {
                            Ok(refused) => refused.map(|refusal| refusal.message().to_owned()),
                            Err(error) => Some(format!("a question was not checked for a spend offer: {error}")),
                        };
                        if let Some(why) = refused {
                            if let Some(thread) = thread.as_deref() {
                                self.stop(thread).await;
                            }
                            return Some(Outcome::Failed(why));
                        }
                        let asked = self.needs_answer(
                            &run.goal.goal_id,
                            &run.run_id,
                            thread.as_deref().unwrap_or_default(),
                            &cwd,
                            &request_id,
                            &prompt,
                        );
                        if let Err(error) = asked.await {
                            tracing::error!(%error, goal_id = %run.goal.goal_id, "a question of a run was not recorded");
                        }
                    }
                    Some(RunEvent::Usage { tokens }) => {
                        used = used.saturating_add(tokens);
                        if let Err(error) = record_usage(&self.pool, &run.run_id, used).await {
                            tracing::warn!(%error, run_id = %run.run_id, "run usage was not recorded");
                        }
                    }
                    Some(RunEvent::Text(_) | RunEvent::Tool { .. }) => {}
                    Some(RunEvent::Ended(RunEnd::Succeeded { response })) if thread.is_some() => {
                        let observed = crate::spend_guard::observe_success(
                            &self.pool,
                            &run.goal.goal_id,
                            false,
                        );
                        if let Err(error) = observed.await {
                            tracing::warn!(%error, run_id = %run.run_id, "the quota block of a lane was not lifted");
                        }
                        return Some(Outcome::Succeeded(response))
                    }
                    Some(RunEvent::Ended(RunEnd::Succeeded { .. })) => {
                        return Some(Outcome::Failed("the harness ended without starting a thread".into()))
                    }
                    Some(RunEvent::Ended(RunEnd::Failed { code, message })) => {
                        let observed = crate::spend_guard::observe_failure(
                            &self.pool,
                            &run.harness.id,
                            Some(run.goal.goal_id.as_str()),
                            &message,
                        );
                        if let Err(error) = observed.await {
                            tracing::warn!(%error, run_id = %run.run_id, "a failed run was not read for a spend signal");
                        }
                        return Some(Outcome::Failed(format!("{code}: {message}")))
                    }
                    Some(RunEvent::Ended(RunEnd::Stopped)) => {
                        return Some(Outcome::Stopped("the run was stopped".into()))
                    }
                    None => return Some(Outcome::Failed("the harness closed the run without an end".into())),
                },
                change = run.changes.recv() => {
                    let mine = match change {
                        Ok(Change::Goal(goal_id)) => goal_id == run.goal.goal_id,
                        Ok(Change::Converse(_)) => false,
                        Err(broadcast::error::RecvError::Lagged(_)) => true,
                        Err(broadcast::error::RecvError::Closed) => false,
                    };
                    if mine && !stopping {
                        stopping = self.apply_changes(run, thread.as_deref()).await;
                    }
                }
            }
        }
    }

    async fn started(&self, run: &AdmittedRun, thread: &str) -> Result<(), SupervisorError> {
        let generation = run.dispatch.generation;
        attach_session(&self.pool, &run.goal.goal_id, generation, thread).await?;
        sqlx::query("UPDATE supervisor_goal_runs SET fap_thread = ? WHERE run_id = ?")
            .bind(thread)
            .bind(&run.run_id)
            .execute(&self.pool)
            .await?;
        record_start(
            &self.pool,
            &self.runtime,
            &run.dispatch.request_id,
            generation,
            &run.run_id,
            thread,
        )
        .await?;
        super::dispatcher::record_dispatch_turn(&self.pool, &run.goal.lane_key, &run.dispatch)
            .await;
        Ok(())
    }

    async fn stop(&self, thread: &str) -> bool {
        match self.host.stop(thread).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, thread, "a run was not stopped");
                false
            }
        }
    }

    /// Stops the run of a goal the owner paused, cancelled or took over. True once asked.
    async fn stop_if_held(&self, goal_id: &str, thread: Option<&str>) -> bool {
        let Some(thread) = thread else {
            return false;
        };
        match goal_of(&self.pool, goal_id).await {
            Ok(Some(goal)) if goal.run_state.is_owner_hold() => self.stop(thread).await,
            Ok(_) => false,
            Err(error) => {
                tracing::warn!(%error, goal_id, "the goal of a run was not read");
                false
            }
        }
    }

    /// Brings a live run up to what happened to its goal: an owner hold stops it, a correction
    /// reaches it. True once the run was told to stop.
    async fn apply_changes(&self, run: &mut AdmittedRun, thread: Option<&str>) -> bool {
        let Some(thread) = thread else {
            return false;
        };
        if self.stop_if_held(&run.goal.goal_id, Some(thread)).await {
            return true;
        }
        match self.correct_live(run, thread).await {
            Ok(stopped) => stopped,
            Err(error) => {
                // The correction stays queued and is taken on the next change or after the run.
                tracing::warn!(%error, goal_id = %run.goal.goal_id, "a correction did not reach the live run");
                false
            }
        }
    }

    /// Steers a queued correction into the run when its harness can take one, which makes the
    /// correction the run's dispatch; otherwise stops the run, and the next one gets the
    /// stopped instruction together with the correction. True once the run was told to stop.
    async fn correct_live(
        &self,
        run: &mut AdmittedRun,
        thread: &str,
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
            match self.host.steer(thread, &text).await {
                Ok(()) => {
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
                    let steered = super::require_dispatch(&mut tx, &request_id).await?;
                    tx.commit().await?;
                    self.runtime.revocations().forget(&run.dispatch.request_id);
                    run.dispatch = steered;
                    return Ok(false);
                }
                Err(error) => {
                    tracing::warn!(%error, thread, "a run was not steered; it is restarted");
                }
            }
        }
        if !self.stop(thread).await {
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
            Outcome::Stopped(why) => {
                self.interrupt(run_id, goal_id, &dispatch.request_id, &why)
                    .await
            }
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
        failed.push((harness, cannot_work(cause)));
        let harnesses = self.host.harnesses().await.unwrap_or_else(|error| {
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

    /// Settles what an earlier process left running, before the first dispatch. A run with a
    /// thread is stopped before its goal is queued again. One that never reported a thread is
    /// closed, and restart reconciliation holds its claim as an uncertain delivery.
    pub async fn recover(&self) -> Result<(), SupervisorError> {
        let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT run_id, goal_id, fap_thread FROM supervisor_goal_runs
              WHERE state = 'running' AND instr(run_id, 'review:') <> 1",
        )
        .fetch_all(&self.pool)
        .await?;
        for (run_id, goal_id, thread) in rows {
            let Some(thread) = thread else {
                let mut conn = self.pool.acquire().await?;
                end_run(
                    &mut conn,
                    &run_id,
                    "stopped",
                    Some("the hub restarted before the run reported a thread"),
                )
                .await?;
                continue;
            };
            if !self.stop(&thread).await {
                let goal = goal_of(&self.pool, &goal_id).await?;
                if let Some(goal) = goal
                    .filter(|goal| !goal.run_state.is_owner_hold() && !goal.run_state.is_terminal())
                {
                    super::transition_goal(
                        &self.pool,
                        &self.runtime,
                        &goal_id,
                        goal.revision,
                        goal.run_state,
                        RunState::AwaitingOwner,
                        Some(&format!(
                            "{RUN_UNCONFIRMED}: run {run_id} may still be live and was not stopped"
                        )),
                    )
                    .await?;
                }
                continue;
            }
            let request_id: Option<String> = sqlx::query_scalar(
                "SELECT request_id FROM supervisor_dispatches
                  WHERE goal_id = ? AND state IN ('claimed','accepted','started')
                  ORDER BY id DESC LIMIT 1",
            )
            .bind(&goal_id)
            .fetch_optional(&self.pool)
            .await?;
            self.interrupt(
                &run_id,
                &goal_id,
                request_id.as_deref().unwrap_or_default(),
                "the hub restarted during the run",
            )
            .await?;
        }
        // No run of an earlier process takes an answer any more.
        for goal_id in self.asking_goals().await? {
            if let Some(goal) = goal_of(&self.pool, &goal_id).await? {
                self.close_question(&goal, "the hub restarted").await?;
            }
        }
        Ok(())
    }
}

/// Whether `failure` says the harness itself cannot work here (nobody is signed in, or it lacks
/// something the run needs), so running it again would only fail again.
pub(super) fn cannot_work(failure: &str) -> bool {
    failure.contains("HARNESS_UNSUPPORTED") || super::fault::is_sign_in(failure)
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
            "에이전트 호스트에 등록된 에이전트가 없음",
            "the agent host lists no harness",
        );
    }
    lines.join("; ")
}

/// A listing's unavailable reason in the owner's words. It reads `code` or `code: next action`
/// (fap-drivers' codes) per surface, joined by `; `; one that is already a sentence stays as it is.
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
}
