//! Verified completion of supervisor goals, driven by durable run completion.
//!
//! A run's settle is a durable receipt (a transport's settle notice, or the hub observer's idle
//! reading of a local PTY pane through [`super::receipts::record_pty_settle`]). The wake
//! scheduler turns it into a `turn_settled` wake and [`StateHandler`] moves the goal to
//! `verifying`; [`CompletionHandler`] then runs [`CompletionDriver::verify`] on that goal:
//!
//! - Only a settled run on the binding's current generation that no later instruction
//!   superseded is graded. Owner holds (pause, awaiting the owner) bump the goal revision but do
//!   not change what the worker was asked, so a run that outlived a pause is still graded. Only
//!   an instruction queued after the run (an owner correction, which also bumps the revision
//!   or the requirement set) makes it stale ([`STALE_SETTLE`]): that instruction goes out, or a
//!   fresh run against the current requirements is started within the turn budget.
//! - Before grading, the bound pane is re-read: a pane that is not idle (a quiet-timer idle
//!   that settled a run early) is not graded and the settle waits. A run during which the worker
//!   asked the owner through the typed `lane_ask` tool ([`crate::lanes::ask`]) is not graded
//!   either: the goal is held `awaiting_owner` with [`WORKER_BLOCKED`] and the question, and the
//!   settle report carries it to the goal's origin once per revision. Screen text never asks.
//! - Evidence is collected fresh from the bound worker session on its host, never from the
//!   lane's legacy pane, and the existing gap assessment grades it. `complete` is checked by the
//!   blind convergence evaluation, which gets the contract and attested evidence only (a fresh
//!   decision context, no earlier assessment). An agent claim or a cited ref Ferryx did not
//!   attest never proves a requirement.
//! - Each met requirement must also cite the check Ferryx itself ran from that requirement's
//!   verifier ([`evidence::requirement_check_ref`]), passing; observer state and the screen
//!   (worker-controlled text) never prove a requirement alone. A waived requirement needs no
//!   check. A verifier Ferryx cannot run holds the goal for the owner.
//! - Every unproven outcome with actionable work becomes one corrective run: the next ready
//!   intent at the same revision, counted as one continuation turn, without any owner input.
//!   A goal that is not `full`, or whose turn budget is spent, is held for the owner instead.
//!   Every corrective instruction carries the persisted grant (scope, allowed operations, what
//!   needs the owner); one that needs a withheld operation is held for the owner instead.
//! - Every write is fenced on the goal revision and state the decision was made against, the
//!   lane pause and (for completion) the execution generation, in one transaction. An owner
//!   correction, pause or cancel that commits while the judge runs writes nothing stale.
//! - A judge failure leaves the goal `verifying` with a visible [`JUDGE_UNAVAILABLE`] or
//!   [`SUPERVISOR_DEGRADED`] detail and keeps its wake pending; the wake scheduler re-offers
//!   it, but the judge is asked again only after [`JUDGE_RETRY`] (doubled per consecutive
//!   failure, capped at [`JUDGE_RETRY_MAX`]). Never completed, never a model call per tick.
//!   The streak lives on the goal row (`verify_judge_*`, migration 0083), so a restart keeps
//!   the backoff. A retry time further ahead than [`JUDGE_RETRY_MAX`] (a wall clock set back
//!   since it was written) is due at once. A grading fails when the assessment or the blind
//!   convergence check fails, and the streak ends only once the whole grading answered: an
//!   assessment that answers followed by a failing convergence check keeps counting. A
//!   cancelled grading (the hub stopped the engine, [`JUDGE_CANCELLED`]) neither counts nor
//!   ends the streak; a judge call whose task was lost (`MHC_TASK_LOST`) is a failure and backs
//!   off. A failure that lands after the goal moved records nothing and is a
//!   [`REVISION_CONFLICT`], so the moved goal is read again. The streak belongs to one revision
//!   in `verifying`: an owner correction or the goal leaving `verifying` clears it (the
//!   migration 0084 trigger), so a later run starts without the old delay, count or alert.
//! - After [`JUDGE_ALERT_FAILURES`] consecutive failures, or [`JUDGE_ALERT_AFTER`] since the
//!   first, the conversation the goal came from hears one line
//!   ([`super::goal_report::report_line`], keyed [`judge_failing_key`]). The time rule does not
//!   wait for another failure: every offer of the goal (the wake scheduler re-offers it each
//!   rescan while it backs off, its pane is busy or its lane is paused) checks it. The first
//!   grading that answers after the alert clears the streak and then tells the conversation
//!   once more ([`judge_recovered_key`]), best effort: a line that cannot be sent is logged
//!   and never undoes the grading. The goal stays `verifying` throughout: the alert changes
//!   no run state.
//! - A run whose instruction carried the final-report contract
//!   ([`super::admission::REPORT_CONTRACT`]) is graded only once its worker filed the typed
//!   final report (a `lane_report` of kind `finished`, [`crate::lanes::evidence::finished_report`])
//!   with all five parts ([`report_gaps`]); a missing report, or one with parts missing, goes
//!   back to the worker as a corrective run ([`REPORT_INCOMPLETE`]) before any model call. The
//!   screen is never read for it.
//! - A requirement whose check is `owner_confirms` is not graded by the model: once everything
//!   else converged, the goal is held for the owner with its question ([`OWNER_CONFIRMS`]); the
//!   owner's waiver is the confirmation.
//! - A converged goal is never completed on its grading. It becomes a done claim on its lane
//!   ([`super::settlement`]): the grading is recorded, the lane's objection window opens
//!   ([`crate::lanes::settle::claim_done`]) and the goal waits ([`SETTLE_PENDING`]). When the
//!   window closes, the settlement re-runs every requirement's check live, checks the worktree
//!   for unsent work and the lane for undelivered messages, and only then completes the goal and
//!   records the close intent in one transaction; a failure sends the goal back to the worker
//!   with the reasons, posted to the goal's thread.
//! - A split goal ([`super::parts_finish`]) is graded only once its parts completed and their
//!   branches are merged in its own worktree, and claims completion only after an independent
//!   review of that commit passed: defects go back to it once, then to the owner.
//! - Completion records its provenance (project, goal revision, host, run, request, session and
//!   source revision, the latter only for a run on this machine) in the goal's state detail and
//!   on every met requirement.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::admission::{goal_grant, OperationClass};
use super::dispatcher::{LANE_PAUSED, OWNER_APPROVAL_REQUIRED, TURN_LIMIT};
use super::orchestration::AgentHost;
use super::parts_finish::{self, Finisher, Integration, Review, REVIEW_MARKER};
use super::wakes::{StateHandler, WakeAck, WakeHandler, WakeTurn, STALE_SETTLE};
use super::{
    check_revision, execution_binding_of, insert_dispatch, require_binding, require_goal,
    transition_goal, transition_goal_in, ExecutionBinding, RunState, SupervisorError,
    SupervisorGoal, SupervisorRuntime, WakeCause,
};
use crate::agent_control::{AgentControl, AgentOp};
use crate::goals::contract::{self, Contract};
use crate::goals::converge::{self, ConvergenceOutcome, RequirementVerdict};
use crate::goals::evidence::{requirement_check_ref, verifier_signal, EvidenceBundle};
use crate::goals::loop_driver::{verification_instruction, wrap_instruction};
use crate::goals::types::{Decision, GoalError, GoalMode, RequirementStatus, StopReason};
use crate::goals::{assess, evidence, turns};
use crate::judge::Judge;
use crate::lanes::signals::DoneSignal;
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::fault::SupervisorFault;

/// State-detail prefix of a completed goal; the rest is its [`RunEvidence`] as JSON.
pub const VERIFIED: &str = "VERIFIED";
/// State-detail prefix of a goal sent back to work after its run failed verification.
pub const VERIFIER_FAILED: &str = "VERIFIER_FAILED";
/// The judge could not grade the run; the goal is held degraded, never completed.
pub const JUDGE_UNAVAILABLE: &str = "JUDGE_UNAVAILABLE";
/// The supervisor engine reported a typed fault while grading.
pub const SUPERVISOR_DEGRADED: &str = "SUPERVISOR_DEGRADED";
/// Skip code of a decision whose goal moved (revision or state) while it was made.
pub const REVISION_CONFLICT: &str = "REVISION_CONFLICT";
/// The worktree still has uncommitted or untracked files after verification.
pub const UNCOMMITTED_CHANGES: &str = "UNCOMMITTED_CHANGES";
/// Opens the correction sent to a goal when its worktree has uncommitted or untracked files.
const UNCOMMITTED_CHANGES_MARKER: &str = "The worktree still has uncommitted changes";
/// Skip code of a settle whose pane is not idle when it is about to be graded.
pub const PANE_NOT_IDLE: &str = "PANE_NOT_IDLE";
/// Skip code of a degraded goal whose judge retry is not due yet.
pub const RETRY_NOT_DUE: &str = "RETRY_NOT_DUE";
/// State-detail prefix of a goal whose convergence the settlement gate refused: the model's
/// grading is advisory, and the lane went `not_done` naming the reasons.
pub const SETTLE_REFUSED: &str = "SETTLE_REFUSED";
/// Hold code: a requirement's verifier is not a check Ferryx can run, so only the owner can
/// accept it (waive it, or give a runnable verifier).
pub const VERIFIER_NOT_RUNNABLE: &str = "VERIFIER_NOT_RUNNABLE";
/// Hold code: a corrective instruction needs an operation the grant withholds.
pub const GRANT_EXCEEDED: &str = "GRANT_EXCEEDED";
/// Hold code: the run is on another host, where Ferryx cannot run the requirement checks from
/// this hub (its checkout at the same path is not that host's), so only the owner can accept it.
pub const REMOTE_CHECK_UNAVAILABLE: &str = "REMOTE_CHECK_UNAVAILABLE";
/// Hold code: the worker asked the owner a question during its run (the typed `lane_ask`).
pub const WORKER_BLOCKED: &str = "WORKER_BLOCKED";
/// Skip code and state-detail prefix of a goal whose done claim waits out its lane's objection
/// window; the settlement completes or refuses it.
pub const SETTLE_PENDING: &str = "SETTLE_PENDING";
/// State-detail prefix of a goal sent back because its final report misses parts.
pub const REPORT_INCOMPLETE: &str = "REPORT_INCOMPLETE";
/// Hold code: a requirement's check is the owner's confirmation; everything else converged.
pub const OWNER_CONFIRMS: &str = "OWNER_CONFIRMS";
/// Skip code of a split goal whose parts are still open.
pub const PARTS_PENDING: &str = "PARTS_PENDING";
/// Skip code of a split goal whose independent review has not answered yet.
pub const REVIEW_PENDING: &str = "REVIEW_PENDING";
/// State-detail prefix of a split goal sent back, or held, over the review's defects.
pub const REVIEW_DEFECTS: &str = "REVIEW_DEFECTS";
/// Hold code: the split goal's change could not be reviewed.
pub const REVIEW_UNAVAILABLE: &str = "REVIEW_UNAVAILABLE";
/// First judge retry delay after a failure; doubled per consecutive failure up to
/// [`JUDGE_RETRY_MAX`].
pub const JUDGE_RETRY: Duration = Duration::from_secs(30);
pub const JUDGE_RETRY_MAX: Duration = Duration::from_secs(30 * 60);
/// Consecutive judge failures of one goal after which its conversation is told, once.
pub const JUDGE_ALERT_FAILURES: i64 = 5;
/// Time since a goal's first judge failure after which its conversation is told, once, however
/// few failures there were.
pub const JUDGE_ALERT_AFTER: Duration = Duration::from_secs(15 * 60);
/// Skip code of a grading the hub cancelled by stopping the engine: not a judge failure, so
/// nothing is counted or written and the wake stays pending. A judge call whose task was lost
/// (`MHC_TASK_LOST`) is a failure instead.
pub const JUDGE_CANCELLED: &str = "JUDGE_CANCELLED";

/// The key of the line telling a goal's conversation that its grading keeps failing: one per
/// failure streak, named by when the streak began.
pub fn judge_failing_key(goal_id: &str, first_failed_at_ms: i64) -> String {
    format!("goal-judge-failing:{goal_id}:{first_failed_at_ms}")
}

/// The key of the line telling a goal's conversation that grading works again after
/// [`judge_failing_key`] of the same streak.
pub fn judge_recovered_key(goal_id: &str, first_failed_at_ms: i64) -> String {
    format!("goal-judge-recovered:{goal_id}:{first_failed_at_ms}")
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// When a failure streak's first failure happened, as the owner reads it.
fn since_text(at_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(at_ms).map_or_else(
        || at_ms.to_string(),
        |at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}

/// What a completion is attached to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunEvidence {
    pub project_id: String,
    pub goal_id: String,
    pub goal_revision: i64,
    pub host_id: String,
    pub run_id: String,
    pub request_id: String,
    pub provider_session_id: Option<String>,
    /// `git rev-parse HEAD` of the lane's worktree when it was verified.
    pub source_revision: Option<String>,
    /// The attested refs the convergence verdicts cited.
    pub evidence_refs: Vec<String>,
}

impl RunEvidence {
    /// The provenance ref stored next to a met requirement's evidence refs.
    pub(super) fn provenance_ref(&self) -> String {
        format!(
            "run:{}/{}/{}@r{}{}",
            self.project_id,
            self.host_id,
            self.run_id,
            self.goal_revision,
            self.source_revision
                .as_deref()
                .map(|head| format!("#{head}"))
                .unwrap_or_default()
        )
    }
}

/// What one verification pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    /// Every requirement is proven by attested evidence of the current run: a done claim is
    /// open on the lane until `close_at`, when the settlement re-checks and completes it.
    Claimed {
        close_at: chrono::DateTime<chrono::Utc>,
    },
    /// The run failed verification; one corrective run is ready at the same revision.
    Corrective {
        request_id: String,
        unmet: Vec<String>,
        turns_used: u32,
    },
    /// The settled run answered an older revision; the owner's ready instruction at the
    /// current revision goes out instead.
    Resumed { request_id: String },
    /// Held for the owner, or degraded, with this detail.
    Held { state: RunState, detail: String },
    /// Nothing written: the goal is not verifying, its lane is paused, or it moved while the
    /// decision was made ([`REVISION_CONFLICT`]).
    Skipped { code: String },
}

fn skipped(code: &str) -> Verification {
    Verification::Skipped {
        code: code.to_owned(),
    }
}

/// The newest settled dispatch of a goal, and its instruction.
#[derive(Debug, Clone, sqlx::FromRow)]
struct SettledRun {
    id: i64,
    request_id: String,
    goal_revision: i64,
    generation: i64,
    run_id: Option<String>,
    provider_session_id: Option<String>,
    instruction: String,
}

/// What a grading that answered decided: the assessment's stop or continue, or for its
/// `complete` the blind convergence check's outcome.
enum Judged {
    Stop(StopReason),
    Continue {
        instruction: String,
        gap_ids: Vec<String>,
        operations: Vec<OperationClass>,
    },
    Converge(ConvergenceOutcome),
}

pub struct CompletionDriver {
    pool: SqlitePool,
    /// The hub generation it grades in: its corrections wake that generation's dispatcher.
    runtime: Arc<SupervisorRuntime>,
    judge: Arc<Judge>,
    control: Arc<dyn AgentControl>,
    /// The host id agent control reaches without a host argument.
    local_host_id: String,
    /// Reviews split goals; without an agent host they are held for the owner.
    finisher: Option<Finisher>,
}

impl CompletionDriver {
    pub fn new(
        pool: SqlitePool,
        runtime: Arc<SupervisorRuntime>,
        judge: Arc<Judge>,
        control: Arc<dyn AgentControl>,
        local_host_id: impl Into<String>,
    ) -> Self {
        Self {
            pool,
            runtime,
            judge,
            control,
            local_host_id: local_host_id.into(),
            finisher: None,
        }
    }

    /// The host that runs the independent review of split goals.
    pub fn with_agent_host(mut self, host: Arc<dyn AgentHost>) -> Self {
        self.finisher = Some(Finisher::new(
            self.pool.clone(),
            Arc::clone(&self.runtime),
            host,
        ));
        self
    }

    /// Whether the goal may be graded: it has no failure streak, or the streak's persisted
    /// retry time has passed. A retry time more than [`JUDGE_RETRY_MAX`] ahead was written
    /// against a wall clock that has since been set back, so it is due too.
    async fn retry_due(&self, goal_id: &str) -> Result<bool, SupervisorError> {
        let retry_at = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT verify_judge_retry_at_ms FROM supervisor_goals WHERE goal_id = ?",
        )
        .bind(goal_id)
        .fetch_optional(&self.pool)
        .await?
        .flatten();
        let now = super::transcript::now_ms();
        let skewed = |due: i64| due.saturating_sub(now) > millis(JUDGE_RETRY_MAX);
        Ok(retry_at.is_none_or(|due| now >= due || skewed(due)))
    }

    /// Announces a failure streak that has run for [`JUDGE_ALERT_AFTER`] without waiting for
    /// another failure: called on every offer of a verifying goal. Only the lease holder
    /// writes; a line that cannot be sent is logged and tried again on the next offer.
    async fn alert_overdue(&self, goal: &SupervisorGoal) -> Result<(), SupervisorError> {
        let streak: Option<(i64, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT verify_judge_failures, verify_judge_first_failed_at_ms,
                    verify_judge_alerted_at_ms
               FROM supervisor_goals
              WHERE goal_id = ? AND revision = ? AND run_state = 'verifying'",
        )
        .bind(&goal.goal_id)
        .bind(goal.revision)
        .fetch_optional(&self.pool)
        .await?;
        let Some((failures, Some(first_failed_at_ms), None)) = streak else {
            return Ok(());
        };
        if super::require_holder(&goal.goal_id).is_err() {
            return Ok(());
        }
        let code = match goal.state_detail.as_deref() {
            Some(detail) if detail.starts_with(SUPERVISOR_DEGRADED) => SUPERVISOR_DEGRADED,
            _ => JUDGE_UNAVAILABLE,
        };
        let now = super::transcript::now_ms();
        self.alert_if_due(goal, failures, first_failed_at_ms, now, code)
            .await;
        Ok(())
    }

    /// Grades the goal's settled run once, if the goal is `verifying` (or `degraded` by an
    /// earlier judge failure whose retry is due). See the module docs.
    pub async fn verify(&self, goal_id: &str) -> Result<Verification, SupervisorError> {
        let Some(goal) = crate::lanes::view_by_goal(&self.pool, goal_id)
            .await
            .map_err(|error| match error {
                crate::error::HubError::Sql(sql) => SupervisorError::Sql(sql),
                other => SupervisorError::Storage(other.to_string()),
            })?
            .and_then(|view| view.supervisor_goal)
        else {
            return Ok(skipped("NOT_FOUND"));
        };
        if goal.run_state != RunState::Verifying {
            return Ok(skipped(goal.run_state.as_str()));
        }
        // A done claim is open: the settlement decides it when the window closes.
        if super::settlement::claim_open(&self.pool, &goal).await? {
            return Ok(skipped(SETTLE_PENDING));
        }
        self.alert_overdue(&goal).await?;
        if !self.retry_due(goal_id).await? {
            return Ok(skipped(RETRY_NOT_DUE));
        }
        let Some(binding) = execution_binding_of(&self.pool, goal_id).await? else {
            return Ok(skipped("NOT_FOUND"));
        };
        // A person's lane pause gates ongoing decisions as well as unsent work.
        if crate::lanes::pause::is_paused(&self.pool, &goal.lane_key)
            .await
            .unwrap_or(true)
        {
            return Ok(skipped(LANE_PAUSED));
        }
        let Some(contract) = contract::contract_of(&self.pool, &goal.lane_key).await? else {
            let detail = format!(
                "{OWNER_APPROVAL_REQUIRED}: lane {} has no goal contract",
                goal.lane_key
            );
            return self.hold(&goal, RunState::AwaitingOwner, detail).await;
        };
        let settled: Option<SettledRun> = sqlx::query_as(
            "SELECT id, request_id, goal_revision, generation, run_id, provider_session_id,
                    instruction
               FROM supervisor_dispatches
              WHERE goal_id = ? AND state = 'settled'
              ORDER BY id DESC LIMIT 1",
        )
        .bind(goal_id)
        .fetch_optional(&self.pool)
        .await?;
        let current = match settled {
            Some(run)
                if run.generation == binding.generation
                    && run.run_id.is_some()
                    && !self.superseded(&goal, &run).await? =>
            {
                Some(run)
            }
            _ => None,
        };
        let Some(run) = current else {
            return match parts_finish::integrate(&self.pool, &goal).await? {
                Integration::NotParent => self.stale(&goal, &contract, None).await,
                Integration::Waiting => Ok(skipped(PARTS_PENDING)),
                Integration::Blocked(detail) => {
                    self.hold(&goal, RunState::AwaitingOwner, detail).await
                }
                Integration::Ready { brief, .. } => {
                    self.stale(&goal, &contract, Some(&brief)).await
                }
            };
        };
        let host = (binding.host_id != self.local_host_id).then_some(binding.host_id.as_str());
        // A worker that asked the owner a question during this run (the typed `lane_ask`, or a
        // `waiting` lane report) is the owner's to answer: its run is never graded and no other
        // hold hides it. Screen text never asks: a `BLOCKED:` line on the pane is not read.
        let started_ms = self.run_started_ms(&run).await?;
        if let Some(question) =
            crate::lanes::ask::open_question(&self.pool, &goal.lane_key, started_ms).await?
        {
            let detail = format!("{WORKER_BLOCKED}: {question}");
            return self.hold(&goal, RunState::AwaitingOwner, detail).await;
        }
        // The bound pane's agent-control read (its observer state), for the idle check below.
        // A hub run's thread is not a pane: it ended with the run, and nothing is read from it.
        let pane_session = match run.provider_session_id.clone() {
            Some(session) if !super::run_queue::is_run_thread(&self.pool, &session).await? => {
                Some(session)
            }
            _ => None,
        };
        let pane = match pane_session.as_deref() {
            Some(session_id) => Some(self.read_pane(host, session_id).await),
            None => None,
        };
        // A split goal is graded on the merged parts, and not while its review reads them or
        // its agent is still working in the tree.
        if self
            .finisher
            .as_ref()
            .is_some_and(|finisher| finisher.reviewing(&goal.goal_id))
        {
            return Ok(skipped(REVIEW_PENDING));
        }
        if pane.as_ref().is_none_or(|read| pane_idle(read.as_ref())) {
            match parts_finish::integrate(&self.pool, &goal).await? {
                Integration::NotParent | Integration::Ready { merged: true, .. } => {}
                Integration::Waiting => return Ok(skipped(PARTS_PENDING)),
                Integration::Blocked(detail) => {
                    return self.hold(&goal, RunState::AwaitingOwner, detail).await;
                }
                Integration::Ready { brief, .. } => {
                    return self.correct(&goal, &brief, Vec::new()).await;
                }
            }
        }
        // Every requirement that is not waived needs a check Ferryx itself can run.
        let unrunnable: Vec<&str> = contract
            .requirements
            .iter()
            .filter(|requirement| requirement.status != RequirementStatus::Waived)
            .filter(|requirement| verifier_signal(&requirement.verifier).is_none())
            .map(|requirement| requirement.id.as_str())
            .collect();
        if !unrunnable.is_empty() {
            let detail = format!(
                "{VERIFIER_NOT_RUNNABLE}: Ferryx cannot run the verifier of {}; the owner waives it or gives a command or file check",
                unrunnable.join(", ")
            );
            return self.hold(&goal, RunState::AwaitingOwner, detail).await;
        }
        // `owner_confirms` requirements are the owner's to answer, never graded or run here.
        let confirms = owner_confirms(&contract);
        let checked: Vec<&str> = contract
            .requirements
            .iter()
            .filter(|requirement| requirement.status != RequirementStatus::Waived)
            .filter(|requirement| !confirms.iter().any(|(id, _)| id == &requirement.id))
            .map(|requirement| requirement.id.as_str())
            .collect();
        // A run on a paired host is checked on that host; one that cannot run checks (an old
        // host, or no paired-host transport here) holds the run with its reason, never graded
        // from this hub's checkout.
        if let (Some(host), false) = (host, checked.is_empty()) {
            if let Err(refusal) = crate::paired_lane::current().check_capability(host).await {
                let detail = format!(
                    "{REMOTE_CHECK_UNAVAILABLE}: the run is on host {host}, which cannot run the checks of {} ({refusal})",
                    checked.join(", ")
                );
                return self.hold(&goal, RunState::AwaitingOwner, detail).await;
            }
        }
        // A verifier script runs as it was at admission; one that cannot be (no admitted
        // revision, or the script is not in it) is held, never run as the worker left it.
        let unpinned =
            evidence::unpinned_verifiers(&self.pool, &goal.lane_key, host, &contract.requirements)
                .await?;
        if !unpinned.is_empty() {
            let detail = format!(
                "{}; the owner waives the requirement or commits its verifier",
                unpinned.join("; ")
            );
            return self.hold(&goal, RunState::AwaitingOwner, detail).await;
        }
        // An early settle (a quiet-timer idle) is not graded: the pane must read idle now.
        if let Some(read) = &pane {
            if !pane_idle(read.as_ref()) {
                return Ok(skipped(PANE_NOT_IDLE));
            }
        }
        // A worker run told to end with the final report is graded only with all of it filed as
        // its typed `finished` report; the screen is never read for it.
        let mut report =
            crate::lanes::evidence::finished_report(&self.pool, &goal.lane_key, started_ms).await?;
        // A hub run that filed none still ended with its final response.
        if report.is_none() {
            report = super::run_queue::final_response(&self.pool, &goal.goal_id).await?;
        }
        if run.provider_session_id.is_some()
            && run.instruction.contains(super::admission::REPORT_CONTRACT)
        {
            let gaps = report_gaps(report.as_deref().unwrap_or(""));
            if !gaps.is_empty() {
                return self
                    .correct_with(
                        &goal,
                        &report_instruction(&gaps),
                        Vec::new(),
                        REPORT_INCOMPLETE,
                    )
                    .await;
            }
        }
        // The claim's evidence: the report scrubbed for an external reader, at most 2000 characters.
        let report = report.map(|text| {
            crate::judge::scrub_for_external(text.trim())
                .chars()
                .take(2000)
                .collect::<String>()
        });
        // The model grades only what it can: an `owner_confirms` requirement is the owner's.
        let graded = without(&contract, &confirms);
        if !graded
            .requirements
            .iter()
            .any(|requirement| requirement.status != RequirementStatus::Waived)
        {
            return self
                .claim(&goal, &binding, &run, &contract, &[], &confirms, report)
                .await;
        }
        let contract = graded;
        let bundle = evidence::collect_for_run(
            &self.pool,
            self.control.as_ref(),
            &goal.lane_key,
            host,
            pane_session,
            &contract.requirements,
        )
        .await?;
        let recent = turns::turns_of(&self.pool, &goal.lane_key).await?;
        let assessment = match assess::assess(&self.judge, &contract, &bundle, &recent).await {
            Ok(assessment) => assessment,
            Err(error) => return self.judge_failed(&goal, error).await,
        };
        // The blind check of a `complete` is part of the grading: contract and attested
        // evidence only, in a fresh context. Only once it answered too does a failure streak end.
        let judged = match assessment.decision {
            Decision::Stop { reason } => Judged::Stop(reason),
            Decision::Continue {
                instruction,
                gap_ids,
                operations,
                ..
            } => Judged::Continue {
                instruction,
                gap_ids,
                operations,
            },
            Decision::Complete => match converge::converge(&self.judge, &contract, &bundle).await {
                Ok(outcome) => Judged::Converge(outcome),
                Err(error) => return self.judge_failed(&goal, error).await,
            },
        };
        self.judge_answered(&goal).await?;
        match judged {
            Judged::Stop(reason) => {
                let gaps: Vec<&str> = assessment
                    .gaps
                    .iter()
                    .map(|gap| gap.summary.as_str())
                    .collect();
                let summary = gaps.join("; ");
                let detail = format!("{}: {summary}", reason.as_str());
                let held = self.hold(&goal, RunState::AwaitingOwner, detail).await;
                // The model gave up on the goal: it ends unconverged. A stop for the owner's
                // decision (high stakes) is not a failure of the lessons.
                if reason == StopReason::NoFurtherProgress
                    && matches!(held, Ok(Verification::Held { .. }))
                {
                    self.lessons_hurt(&goal.goal_id, &summary, Some(&run.request_id))
                        .await;
                }
                held
            }
            Judged::Continue {
                instruction,
                gap_ids,
                operations,
            } => {
                let mut unmet: Vec<String> = assessment
                    .gaps
                    .iter()
                    .filter(|gap| gap_ids.contains(&gap.id))
                    .flat_map(|gap| gap.requirement_ids.iter().cloned())
                    .collect();
                unmet.sort();
                unmet.dedup();
                correct_goal(
                    &self.pool,
                    &self.runtime,
                    Some(&self.judge),
                    &goal,
                    &instruction,
                    &operations,
                    unmet,
                    VERIFIER_FAILED,
                )
                .await
            }
            Judged::Converge(ConvergenceOutcome::Diverged { unmet_ids, .. }) => {
                self.correct(&goal, &verification_instruction(&unmet_ids), unmet_ids)
                    .await
            }
            Judged::Converge(ConvergenceOutcome::Converged { verdicts }) => {
                let unchecked = unproven_by_ferryx(&contract, &verdicts, &bundle);
                if unchecked.is_empty() {
                    self.claim(
                        &goal, &binding, &run, &contract, &verdicts, &confirms, report,
                    )
                    .await
                } else {
                    self.correct(&goal, &verification_instruction(&unchecked), unchecked)
                        .await
                }
            }
        }
    }

    /// True when an instruction of a later goal revision was queued after `run` (an owner
    /// correction; a requirement change arrives as one too): the run no longer answers what the
    /// worker is asked now. An owner hold alone bumps the goal revision but queues nothing, and
    /// a resume's re-queue of a never-sent intent comes only when no run settled after it.
    async fn superseded(
        &self,
        goal: &SupervisorGoal,
        run: &SettledRun,
    ) -> Result<bool, SupervisorError> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches
                WHERE goal_id = ? AND id > ? AND goal_revision > ?)",
        )
        .bind(&goal.goal_id)
        .bind(run.id)
        .bind(run.goal_revision)
        .fetch_one(&self.pool)
        .await?)
    }

    /// When the settled run's dispatch was created, in epoch ms: a question asked before it
    /// belongs to an earlier run. An unparsable time counts from the epoch (every question).
    async fn run_started_ms(&self, run: &SettledRun) -> Result<i64, SupervisorError> {
        let created: Option<String> =
            sqlx::query_scalar("SELECT created_at FROM supervisor_dispatches WHERE id = ?")
                .bind(run.id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(created
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
            .map_or(0, |at| at.timestamp_millis()))
    }

    /// The bound pane's agent-control read, or `None` when it could not be read.
    async fn read_pane(&self, host: Option<&str>, session_id: &str) -> Option<serde_json::Value> {
        let read = self
            .control
            .execute(
                host,
                AgentOp::Read {
                    session_id: session_id.to_owned(),
                },
            )
            .await;
        match read {
            Ok(value) => Some(value),
            Err(error) => {
                tracing::debug!(%error, session_id, "the settled pane was not read; grading waits");
                None
            }
        }
    }

    /// The settled run is not evidence for the current revision. The owner's instruction at
    /// this revision goes out when there is one; otherwise a fresh run works against the
    /// current requirements, within the turn budget.
    async fn stale(
        &self,
        goal: &SupervisorGoal,
        contract: &Contract,
        integration: Option<&str>,
    ) -> Result<Verification, SupervisorError> {
        let ready: Option<String> = sqlx::query_scalar(
            "SELECT request_id FROM supervisor_dispatches
              WHERE goal_id = ? AND state = 'ready' AND goal_revision = ?
              ORDER BY id LIMIT 1",
        )
        .bind(&goal.goal_id)
        .bind(goal.revision)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(request_id) = ready {
            if let Some(brief) = integration {
                sqlx::query(
                    "UPDATE supervisor_dispatches SET instruction = instruction || char(10, 10) || ?
                      WHERE request_id = ? AND state = 'ready' AND instr(instruction, ?) = 0",
                )
                .bind(brief)
                .bind(&request_id)
                .bind(brief)
                .execute(&self.pool)
                .await?;
            }
            let detail = format!(
                "{STALE_SETTLE}: the last run answered an older revision; {request_id} at revision {} goes out",
                goal.revision
            );
            return match transition_goal(
                &self.pool,
                &self.runtime,
                &goal.goal_id,
                goal.revision,
                RunState::Verifying,
                RunState::Ready,
                Some(&detail),
            )
            .await
            {
                Ok(_) => {
                    self.runtime.poke_dispatcher();
                    Ok(Verification::Resumed { request_id })
                }
                Err(error) => conflict_or(error),
            };
        }
        let unmet: Vec<String> = contract
            .requirements
            .iter()
            .map(|requirement| requirement.id.clone())
            .collect();
        let listed: Vec<String> = contract
            .requirements
            .iter()
            .map(|requirement| {
                format!(
                    "{} ({}; verify with: {})",
                    requirement.id, requirement.text, requirement.verifier
                )
            })
            .collect();
        let instruction = format!(
            "No finished run answers the current goal (revision {}), so earlier work does not count as verified. Work against the current requirements: {}. Run each verifier and report the exact commands and results.",
            goal.revision,
            listed.join("; ")
        );
        let instruction = match integration {
            Some(brief) => format!("{brief}\n\n{instruction}"),
            None => instruction,
        };
        self.correct(goal, &instruction, unmet).await
    }

    /// The independent review a reviewable goal needs before it claims completion. `None`: not
    /// reviewable, or the review passed.
    async fn review_gate(
        &self,
        goal: &SupervisorGoal,
    ) -> Result<Option<Verification>, SupervisorError> {
        if !super::parts_finish::reviewable(&self.pool, goal).await? {
            return Ok(None);
        }
        let dirty = super::parts_finish::uncommitted_files(&self.pool, &goal.lane_key).await?;
        if !dirty.is_empty() {
            let dirty = super::parts_finish::named_files(&dirty);
            let sent: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches
                  WHERE goal_id = ? AND instr(instruction, ?) > 0)",
            )
            .bind(&goal.goal_id)
            .bind(UNCOMMITTED_CHANGES_MARKER)
            .fetch_one(&self.pool)
            .await?;
            if sent {
                return Ok(Some(
                    self.hold(
                        goal,
                        RunState::AwaitingOwner,
                        format!(
                            "{UNCOMMITTED_CHANGES}: {UNCOMMITTED_CHANGES_MARKER}: {dirty}; \
                             commit, delete or ignore them"
                        ),
                    )
                    .await?,
                ));
            }
            let instruction = format!(
                "{UNCOMMITTED_CHANGES_MARKER}: {dirty}. Commit them, delete them, or add them \
                 to .gitignore before the change is reviewed."
            );
            return Ok(Some(
                self.correct_with(goal, &instruction, Vec::new(), UNCOMMITTED_CHANGES)
                    .await?,
            ));
        }
        let review = match &self.finisher {
            Some(finisher) => finisher.review(goal).await?,
            None => Review::Unavailable("this hub has no agent host".into()),
        };
        let held = |detail: String| self.hold(goal, RunState::AwaitingOwner, detail);
        Ok(match review {
            Review::Passed => None,
            Review::Pending => Some(skipped(REVIEW_PENDING)),
            Review::Unavailable(why) => Some(held(format!("{REVIEW_UNAVAILABLE}: {why}")).await?),
            Review::Defects {
                defects,
                first: false,
            } => Some(
                held(format!(
                    "{REVIEW_DEFECTS}: the review still finds: {}",
                    defects.join("; ")
                ))
                .await?,
            ),
            Review::Defects {
                defects,
                first: true,
            } => {
                let instruction = format!(
                    "{REVIEW_MARKER}. Fix each one, commit, and run every check again: {}",
                    defects.join("; ")
                );
                Some(
                    self.correct_with(goal, &instruction, Vec::new(), REVIEW_DEFECTS)
                        .await?,
                )
            }
        })
    }

    /// The goal ended without converging: its injected lessons hurt, and the judge is asked
    /// once whether `summary` teaches a lesson. Lesson bookkeeping never fails the decision.
    async fn lessons_hurt(&self, goal_id: &str, summary: &str, turn_ref: Option<&str>) {
        lessons_hurt(&self.pool, Some(&self.judge), goal_id, summary, turn_ref).await
    }

    /// Moves a still-verifying goal at the decision's revision to a hold.
    async fn hold(
        &self,
        goal: &SupervisorGoal,
        to: RunState,
        detail: String,
    ) -> Result<Verification, SupervisorError> {
        match transition_goal(
            &self.pool,
            &self.runtime,
            &goal.goal_id,
            goal.revision,
            RunState::Verifying,
            to,
            Some(&detail),
        )
        .await
        {
            Ok(_) => Ok(Verification::Held { state: to, detail }),
            Err(error) => conflict_or(error),
        }
    }

    /// Records one failed grading on the goal row: the visible reason, the failure count, the
    /// streak's start and the next retry time (doubling from [`JUDGE_RETRY`] up to
    /// [`JUDGE_RETRY_MAX`]), fenced on the decision's revision and `verifying`. A cancelled
    /// grading is not a failure and writes nothing. A goal that moved meanwhile records
    /// nothing either and answers [`REVISION_CONFLICT`], so the new revision is read before
    /// the judge is asked again. Past an alert threshold the goal's conversation is told once
    /// ([`Self::alert_judge_failing`]).
    async fn judge_failed(
        &self,
        goal: &SupervisorGoal,
        error: GoalError,
    ) -> Result<Verification, SupervisorError> {
        let (code, detail) = match error {
            GoalError::SupervisorFault(SupervisorFault::Cancelled) => {
                return Ok(skipped(JUDGE_CANCELLED));
            }
            GoalError::JudgeUnavailable => (
                JUDGE_UNAVAILABLE,
                format!(
                    "{JUDGE_UNAVAILABLE}: the run could not be graded yet; it is not completed"
                ),
            ),
            GoalError::SupervisorFault(fault) => (
                SUPERVISOR_DEGRADED,
                format!("{SUPERVISOR_DEGRADED}: {fault}"),
            ),
            other => return Err(SupervisorError::Goal(other)),
        };
        // The visible reason is a supervisor write too: only the lease holder records it.
        super::require_holder(&goal.goal_id)?;
        // The goal stays verifying with a visible reason; its wake stays pending and the judge
        // is asked again only once the backoff is due. SQLite evaluates every assignment
        // against the old row: the first failure waits JUDGE_RETRY, and the delay then doubles.
        let now = super::transcript::now_ms();
        let streak: Option<(i64, i64, Option<i64>)> = sqlx::query_as(
            "UPDATE supervisor_goals
                SET verify_judge_retry_at_ms =
                        ? + min(? * (1 << min(verify_judge_failures, 10)), ?),
                    verify_judge_failures = verify_judge_failures + 1,
                    verify_judge_first_failed_at_ms = coalesce(verify_judge_first_failed_at_ms, ?),
                    state_detail = ?, updated_at = ?
              WHERE goal_id = ? AND revision = ? AND run_state = 'verifying'
              RETURNING verify_judge_failures, verify_judge_first_failed_at_ms,
                        verify_judge_alerted_at_ms",
        )
        .bind(now)
        .bind(millis(JUDGE_RETRY))
        .bind(millis(JUDGE_RETRY_MAX))
        .bind(now)
        .bind(&detail)
        .bind(now_rfc3339())
        .bind(&goal.goal_id)
        .bind(goal.revision)
        .fetch_optional(&self.pool)
        .await?;
        let Some((failures, first_failed_at_ms, alerted)) = streak else {
            return Ok(skipped(REVISION_CONFLICT));
        };
        if alerted.is_none() {
            self.alert_if_due(goal, failures, first_failed_at_ms, now, code)
                .await;
        }
        Ok(skipped(code))
    }

    /// Announces an unannounced streak once it crossed [`JUDGE_ALERT_FAILURES`] or
    /// [`JUDGE_ALERT_AFTER`]. A line that cannot be sent is logged; the streak stays
    /// unannounced, so the next failure or offer tries again under the same key.
    async fn alert_if_due(
        &self,
        goal: &SupervisorGoal,
        failures: i64,
        first_failed_at_ms: i64,
        now: i64,
        code: &str,
    ) {
        if failures < JUDGE_ALERT_FAILURES
            && now.saturating_sub(first_failed_at_ms) < millis(JUDGE_ALERT_AFTER)
        {
            return;
        }
        if let Err(error) = self
            .alert_judge_failing(goal, failures, first_failed_at_ms, code)
            .await
        {
            tracing::warn!(%error, goal = %goal.goal_id, "a goal's failing grading was not announced; it is tried again");
        }
    }

    /// Tells the goal's conversation once that its grading keeps failing, then records the
    /// alert on the goal row so the streak is not announced again, across restarts too. The
    /// line is keyed by the streak ([`judge_failing_key`]), so a crash between the two writes
    /// cannot repeat it. The goal's run state is untouched.
    async fn alert_judge_failing(
        &self,
        goal: &SupervisorGoal,
        failures: i64,
        first_failed_at_ms: i64,
        code: &str,
    ) -> Result<(), SupervisorError> {
        let title = self.lane_title(goal).await?;
        let since = since_text(first_failed_at_ms);
        let body = crate::locale::text(
            &format!("\"{title}\" 채점이 `{since}` 이후 {failures}번 실패했습니다 (`{code}`). 목표는 검증 대기 상태로 남고 자동으로 다시 채점됩니다."),
            &format!("Grading of \"{title}\" has failed {failures} times since `{since}` (`{code}`). The goal stays verifying and is graded again automatically."),
        );
        let key = judge_failing_key(&goal.goal_id, first_failed_at_ms);
        super::goal_report::report_line(&self.pool, &goal.goal_id, &key, &body).await?;
        tracing::warn!(goal = %goal.goal_id, failures, code, "a goal's grading keeps failing; its conversation was told");
        sqlx::query(
            "UPDATE supervisor_goals SET verify_judge_alerted_at_ms = ?
              WHERE goal_id = ? AND verify_judge_first_failed_at_ms = ?
                AND verify_judge_alerted_at_ms IS NULL",
        )
        .bind(super::transcript::now_ms())
        .bind(&goal.goal_id)
        .bind(first_failed_at_ms)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The whole grading answered: the goal's failure streak ends and all four `verify_judge_*`
    /// columns are cleared first, so the grading is applied whatever happens to the line. When
    /// the cleared streak was announced, its conversation is then told once that grading works
    /// again ([`judge_recovered_key`]), best effort: only the caller that cleared the streak
    /// sends, and the key keeps a repeat out. A line that cannot be sent is logged.
    async fn judge_answered(&self, goal: &SupervisorGoal) -> Result<(), SupervisorError> {
        let streak: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT verify_judge_first_failed_at_ms, verify_judge_alerted_at_ms
               FROM supervisor_goals WHERE goal_id = ?",
        )
        .bind(&goal.goal_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some((Some(first_failed_at_ms), alerted)) = streak else {
            return Ok(());
        };
        super::require_holder(&goal.goal_id)?;
        let cleared = sqlx::query(
            "UPDATE supervisor_goals
                SET verify_judge_failures = 0, verify_judge_retry_at_ms = NULL,
                    verify_judge_first_failed_at_ms = NULL, verify_judge_alerted_at_ms = NULL
              WHERE goal_id = ? AND verify_judge_first_failed_at_ms = ?",
        )
        .bind(&goal.goal_id)
        .bind(first_failed_at_ms)
        .execute(&self.pool)
        .await?;
        if cleared.rows_affected() == 1 && alerted.is_some() {
            if let Err(error) = self.report_recovered(goal, first_failed_at_ms).await {
                tracing::warn!(%error, goal = %goal.goal_id, "a goal's grading recovered but its conversation was not told");
            } else {
                tracing::info!(goal = %goal.goal_id, "a goal's grading recovered; its conversation was told");
            }
        }
        Ok(())
    }

    /// The line telling a goal's conversation that grading works again after the announced
    /// streak that began at `first_failed_at_ms`.
    async fn report_recovered(
        &self,
        goal: &SupervisorGoal,
        first_failed_at_ms: i64,
    ) -> Result<(), SupervisorError> {
        let title = self.lane_title(goal).await?;
        let body = crate::locale::text(
            &format!("\"{title}\" 채점이 다시 정상으로 돌아왔습니다. 목표는 계속 진행됩니다."),
            &format!("Grading of \"{title}\" works again; the goal continues."),
        );
        let key = judge_recovered_key(&goal.goal_id, first_failed_at_ms);
        super::goal_report::report_line(&self.pool, &goal.goal_id, &key, &body).await?;
        Ok(())
    }

    /// The title of the goal's lane, as its conversation knows the goal; its key without one.
    async fn lane_title(&self, goal: &SupervisorGoal) -> Result<String, SupervisorError> {
        let title: Option<String> = sqlx::query_scalar("SELECT title FROM lanes WHERE key = ?")
            .bind(&goal.lane_key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(title
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| goal.lane_key.clone()))
    }

    /// One corrective run ([`correct_goal`]) with the [`VERIFIER_FAILED`] detail.
    async fn correct(
        &self,
        goal: &SupervisorGoal,
        instruction: &str,
        unmet: Vec<String>,
    ) -> Result<Verification, SupervisorError> {
        self.correct_with(goal, instruction, unmet, VERIFIER_FAILED)
            .await
    }

    async fn correct_with(
        &self,
        goal: &SupervisorGoal,
        instruction: &str,
        unmet: Vec<String>,
        code: &str,
    ) -> Result<Verification, SupervisorError> {
        correct_goal(
            &self.pool,
            &self.runtime,
            Some(&self.judge),
            goal,
            instruction,
            &[],
            unmet,
            code,
        )
        .await
    }

    /// The goal converged: a cron publish or an `owner_confirms` requirement holds it for the
    /// owner; otherwise its grading becomes a done claim on the lane ([`super::settlement`]),
    /// fenced on the decision's goal revision, the run's execution generation and the lane
    /// pause. Nothing is completed here: the claim's objection window closes first. The source
    /// revision is read only for a run on this machine.
    #[allow(clippy::too_many_arguments)]
    async fn claim(
        &self,
        goal: &SupervisorGoal,
        binding: &ExecutionBinding,
        run: &SettledRun,
        contract: &Contract,
        verdicts: &[RequirementVerdict],
        confirms: &[(String, String)],
        report: Option<String>,
    ) -> Result<Verification, SupervisorError> {
        let cwd: Option<String> = sqlx::query_scalar("SELECT cwd FROM lanes WHERE key = ?")
            .bind(&goal.lane_key)
            .fetch_optional(&self.pool)
            .await?;
        // A publishing cron job's staged fix is never published by its worker: the goal waits
        // for the owner's approved rerun (`ferryx hub cron approve-rerun`), which releases it.
        if let Some(detail) = crate::cron_remediate::publish_hold(&self.pool, &goal.lane_key)
            .await
            .map_err(|error| SupervisorError::Invalid(error.to_string()))?
        {
            return self.hold(goal, RunState::AwaitingOwner, detail).await;
        }
        if !confirms.is_empty() {
            let questions: Vec<String> = confirms
                .iter()
                .map(|(id, question)| format!("{id}: {question}"))
                .collect();
            let detail = format!(
                "{OWNER_CONFIRMS}: {}; the owner waives a requirement to confirm it",
                questions.join("; ")
            );
            return self.hold(goal, RunState::AwaitingOwner, detail).await;
        }
        if let Some(verification) = self.review_gate(goal).await? {
            return Ok(verification);
        }
        let source_revision = match cwd.as_deref() {
            Some(cwd) if binding.host_id == self.local_host_id => {
                evidence::source_revision(cwd).await
            }
            _ => None,
        };
        let mut refs: Vec<String> = verdicts
            .iter()
            .flat_map(|verdict| verdict.evidence_refs.iter().cloned())
            .collect();
        refs.sort();
        refs.dedup();
        let record = RunEvidence {
            project_id: goal.project_id.clone(),
            goal_id: goal.goal_id.clone(),
            goal_revision: goal.revision,
            host_id: binding.host_id.clone(),
            run_id: run.run_id.clone().unwrap_or_default(),
            request_id: run.request_id.clone(),
            provider_session_id: run.provider_session_id.clone(),
            source_revision,
            evidence_refs: refs,
        };
        let claim = super::settlement::ClaimRecord {
            goal_id: goal.goal_id.clone(),
            goal_revision: goal.revision,
            contract_revision: contract.revision,
            generation: run.generation,
            run: record,
            verdicts: verdicts
                .iter()
                .map(|verdict| (verdict.req_id.clone(), verdict.evidence_refs.clone()))
                .collect(),
        };
        let evidence = report.unwrap_or_else(|| {
            format!(
                "the supervisor graded run {} as converged",
                claim.run.request_id
            )
        });
        let claimed = super::settlement::record_claim(
            &self.pool,
            &self.runtime,
            goal,
            &claim,
            &evidence,
            cwd.as_deref().unwrap_or(""),
        )
        .await?;
        Ok(match claimed {
            super::settlement::Claimed::Open { close_at } => Verification::Claimed { close_at },
            super::settlement::Claimed::Skipped(code) => skipped(code),
        })
    }
}

/// The requirements whose check is the owner's confirmation and not waived: (id, question).
fn owner_confirms(contract: &Contract) -> Vec<(String, String)> {
    contract
        .requirements
        .iter()
        .filter(|requirement| requirement.status != RequirementStatus::Waived)
        .filter_map(|requirement| match verifier_signal(&requirement.verifier) {
            Some(DoneSignal::OwnerConfirms { question }) => {
                Some((requirement.id.clone(), question))
            }
            _ => None,
        })
        .collect()
}

/// `contract` without the requirements named in `confirms`.
fn without(contract: &Contract, confirms: &[(String, String)]) -> Contract {
    let mut graded = contract.clone();
    graded
        .requirements
        .retain(|requirement| !confirms.iter().any(|(id, _)| id == &requirement.id));
    graded
}

/// The corrective instruction of a final report with `gaps`.
fn report_instruction(gaps: &[&str]) -> String {
    format!(
        "Your final report is missing {}. Check the work again and file all five lines (Result, Changes, Checks run, Checks not run and Handoff), each label at the start of its own line followed by a colon.",
        gaps.join(", ")
    )
}

/// The five labels of a worker's final report, in order: what the run achieved, what it changed,
/// the checks it actually ran with their results, the checks it did not run and why, and what
/// the next person needs to know.
pub const REPORT_LABELS: [&str; 5] = [
    "Result",
    "Changes",
    "Checks run",
    "Checks not run",
    "Handoff",
];

/// The labels missing from a worker's typed final report: each must start a line (list marks,
/// headings and markdown emphasis before it are ignored), followed by a colon.
pub fn report_gaps(report: &str) -> Vec<&'static str> {
    let labelled: Vec<String> = report
        .lines()
        .map(|line| {
            line.trim_start_matches(|ch: char| {
                matches!(ch, '-' | '*' | '+' | '•' | '#' | '>' | '⏺') || ch.is_whitespace()
            })
            .trim_start_matches(['*', '_', '`'])
            .to_lowercase()
        })
        .collect();
    REPORT_LABELS
        .into_iter()
        .filter(|label| {
            let label = label.to_lowercase();
            !labelled.iter().any(|line| {
                line.strip_prefix(label.as_str())
                    .map(|rest| rest.trim_start_matches(['*', '_', '`']))
                    .is_some_and(|rest| rest.starts_with(':'))
            })
        })
        .collect()
}

/// The goal ended without converging: its injected lessons hurt, and the judge (when there is
/// one) is asked once whether `summary` teaches a lesson. Never fails the decision.
async fn lessons_hurt(
    pool: &SqlitePool,
    judge: Option<&Arc<Judge>>,
    goal_id: &str,
    summary: &str,
    turn_ref: Option<&str>,
) {
    let Some(judge) = judge else {
        return;
    };
    match super::lessons::goal_failed(pool, judge, goal_id, summary, turn_ref).await {
        Ok(Some(lesson)) => {
            tracing::info!(goal = %goal_id, lesson = %lesson.id, "a lesson was recorded");
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(%error, goal = %goal_id, "lesson outcome or reflection failed");
        }
    }
}

/// One corrective run at the decision's revision, counted as one continuation turn, in
/// one transaction with the goal's move back to `ready`. Without `full` mode, or with the
/// turn budget spent, or when `operations` holds one the grant withholds, the
/// goal is held for the owner instead. A lane pause or an owner instruction already queued
/// at this revision writes nothing. The instruction carries the persisted grant.
#[allow(clippy::too_many_arguments)]
pub(super) async fn correct_goal(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    judge: Option<&Arc<Judge>>,
    goal: &SupervisorGoal,
    instruction: &str,
    operations: &[OperationClass],
    unmet: Vec<String>,
    code: &str,
) -> Result<Verification, SupervisorError> {
    let grant = goal_grant(pool, &goal.goal_id).await?;
    let withheld: Vec<&str> = operations
        .iter()
        .filter(|operation| !grant.contains(operation))
        .map(|operation| operation.as_str())
        .collect();
    let cwd: Option<String> = sqlx::query_scalar("SELECT cwd FROM lanes WHERE key = ?")
        .bind(&goal.lane_key)
        .fetch_optional(pool)
        .await?;
    let binding_host = execution_binding_of(pool, &goal.goal_id)
        .await?
        .map(|binding| binding.host_id)
        .unwrap_or_default();
    let asked = instruction.trim().to_owned();
    let mut instruction = format!(
        "{}\n\n{}\n\n{}",
        instruction.trim(),
        grant_text(cwd.as_deref().unwrap_or(""), &binding_host, &grant),
        super::admission::REPORT_CONTRACT
    );
    let turn_block = match super::lessons::injection_block_with_ids_for_turn(
        pool,
        super::lessons::LessonDomain::Goal,
        &goal.project_id,
        &[&asked],
    )
    .await
    {
        Ok(block) => block,
        Err(error) => {
            tracing::warn!(%error, "turn lessons were not injected");
            None
        }
    };
    let mut injected_lessons = Vec::new();
    if let Some((block, ids)) = turn_block {
        instruction.push_str("\n\n");
        instruction.push_str(&block);
        injected_lessons = ids;
    }
    // What the owner told the supervisor before, relevant to this correction (advisory).
    if let Some(block) = super::owner_memory::context_block(
        pool,
        &[&asked],
        Some(goal.project_id.as_str()),
        super::owner_memory::CONTEXT_LINES,
    )
    .await
    {
        instruction.push_str("\n\n");
        instruction.push_str(&block);
    }
    let mut tx = pool.begin_write().await?;
    let now = require_goal(&mut tx, &goal.goal_id).await?;
    if check_revision(&now, goal.revision).is_err() || now.run_state != RunState::Verifying {
        return Ok(skipped(REVISION_CONFLICT));
    }
    if lane_paused_in(&mut tx, &goal.lane_key).await? {
        return Ok(skipped(LANE_PAUSED));
    }
    let queued: Option<String> = sqlx::query_scalar(
        "SELECT request_id FROM supervisor_dispatches
          WHERE goal_id = ? AND state = 'ready' AND goal_revision = ?
          ORDER BY id LIMIT 1",
    )
    .bind(&goal.goal_id)
    .bind(goal.revision)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(request_id) = queued {
        // An instruction is already waiting at this revision (an owner's): it goes out
        // instead of a second one, and no turn is counted.
        let detail =
            format!("{request_id} was already queued; it goes out instead of a correction");
        transition_goal_in(
            &mut tx,
            rt,
            &goal.goal_id,
            goal.revision,
            RunState::Verifying,
            RunState::Ready,
            Some(&detail),
        )
        .await?;
        tx.commit().await?;
        rt.changes().announce(&goal.goal_id);
        rt.poke_wakes();
        rt.poke_dispatcher();
        return Ok(Verification::Resumed { request_id });
    }
    let terms: Option<(String, i64, i64)> =
        sqlx::query_as("SELECT mode, turn_limit, turns_used FROM lane_goal WHERE lane_key = ?")
            .bind(&goal.lane_key)
            .fetch_optional(&mut *tx)
            .await?;
    let unproven = if unmet.is_empty() {
        "the goal".to_owned()
    } else {
        unmet.join(", ")
    };
    let hold = match terms {
        None => Some(format!(
            "{OWNER_APPROVAL_REQUIRED}: lane {} has no goal contract",
            goal.lane_key
        )),
        Some((mode, _, _)) if mode != GoalMode::Full.as_str() => Some(format!(
            "{OWNER_APPROVAL_REQUIRED}: unproven {unproven}; a {mode} goal does not continue without the owner"
        )),
        Some((_, limit, used)) if used >= limit => Some(format!(
            "{TURN_LIMIT}: {used} of {limit} turns are used; unproven {unproven}"
        )),
        Some(_) if !withheld.is_empty() => Some(format!(
            "{GRANT_EXCEEDED}: the corrective instruction for {unproven} needs {}, which the grant withholds; the owner decides",
            withheld.join(", ")
        )),
        Some(_) => None,
    };
    if let Some(detail) = hold {
        transition_goal_in(
            &mut tx,
            rt,
            &goal.goal_id,
            goal.revision,
            RunState::Verifying,
            RunState::AwaitingOwner,
            Some(&detail),
        )
        .await?;
        tx.commit().await?;
        super::after_settle(pool, rt, &goal.goal_id, RunState::AwaitingOwner).await;
        rt.changes().announce(&goal.goal_id);
        rt.poke_wakes();
        // The turn budget ran out with requirements unproven: the goal ends unconverged.
        if detail.starts_with(TURN_LIMIT) {
            let summary = format!("{asked} (the turn budget ran out with {unproven} unproven)");
            let turn_ref: Option<String> = sqlx::query_scalar(
                "SELECT request_id FROM supervisor_dispatches
                 WHERE goal_id = ? AND state = 'settled' ORDER BY id DESC LIMIT 1",
            )
            .bind(&goal.goal_id)
            .fetch_optional(pool)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "the lesson turn reference was not found");
                None
            });
            lessons_hurt(pool, judge, &goal.goal_id, &summary, turn_ref.as_deref()).await;
        }
        return Ok(Verification::Held {
            state: RunState::AwaitingOwner,
            detail,
        });
    }
    let turns_used: i64 = sqlx::query_scalar(
        "UPDATE lane_goal SET turns_used = turns_used + 1, updated_at = ?
          WHERE lane_key = ? RETURNING turns_used",
    )
    .bind(now_rfc3339())
    .bind(&goal.lane_key)
    .fetch_one(&mut *tx)
    .await?;
    let generation = require_binding(&mut tx, &goal.goal_id).await?.generation;
    let dispatch = insert_dispatch(
        &mut tx,
        &goal.goal_id,
        goal.revision,
        generation,
        &wrap_instruction(&instruction),
        &now_rfc3339(),
    )
    .await?;
    if let Err(error) =
        super::lessons::count_turn_injected(&mut tx, &dispatch.request_id, &injected_lessons).await
    {
        tracing::warn!(%error, request_id = %dispatch.request_id, "turn lessons were not recorded");
    }
    let detail = format!(
        "{code}: unproven {unproven}; corrective run {}",
        dispatch.request_id
    );
    transition_goal_in(
        &mut tx,
        rt,
        &goal.goal_id,
        goal.revision,
        RunState::Verifying,
        RunState::Ready,
        Some(&detail),
    )
    .await?;
    tx.commit().await?;
    rt.changes().announce(&goal.goal_id);
    rt.poke_wakes();
    rt.poke_dispatcher();
    Ok(Verification::Corrective {
        request_id: dispatch.request_id,
        unmet,
        turns_used: u32::try_from(turns_used).unwrap_or(u32::MAX),
    })
}

/// The pane reads idle with no pending prompt (`session.pending`). An unreadable pane counts as
/// not idle.
fn pane_idle(read: Option<&serde_json::Value>) -> bool {
    let Some(value) = read else {
        return false;
    };
    let state = value
        .pointer("/session/state")
        .and_then(|state| state.as_str());
    let prompt = value
        .pointer("/session/pending")
        .is_some_and(|pending| !pending.is_null() && pending != &serde_json::json!([]));
    matches!(state, Some("idle" | "done")) && !prompt
}

/// A transition the goal's movement refused is a skip, not an error.
fn conflict_or(error: SupervisorError) -> Result<Verification, SupervisorError> {
    match error {
        SupervisorError::RevisionConflict { .. }
        | SupervisorError::StateConflict { .. }
        | SupervisorError::IllegalTransition { .. }
        | SupervisorError::GoalClosed { .. } => Ok(skipped(REVISION_CONFLICT)),
        other => Err(other),
    }
}

/// The lane has an active pause, read inside the caller's write transaction.
async fn lane_paused_in(
    conn: &mut sqlx::SqliteConnection,
    lane_key: &str,
) -> Result<bool, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lane_pauses WHERE lane_key = ? AND resumed_at IS NULL)",
    )
    .bind(lane_key)
    .fetch_one(&mut *conn)
    .await?)
}

/// Requirements a convergence verdict calls met without citing the passing check Ferryx ran
/// from that requirement's own verifier. Waived requirements need none.
fn unproven_by_ferryx(
    contract: &Contract,
    verdicts: &[RequirementVerdict],
    bundle: &EvidenceBundle,
) -> Vec<String> {
    contract
        .requirements
        .iter()
        .filter(|requirement| requirement.status != RequirementStatus::Waived)
        .filter(|requirement| {
            let check = requirement_check_ref(&requirement.id);
            let cited = verdicts.iter().any(|verdict| {
                verdict.req_id == requirement.id
                    && verdict.met
                    && verdict.evidence_refs.contains(&check)
            });
            let passed = bundle
                .get(&check)
                .is_some_and(|item| item.passed == Some(true));
            !(cited && passed)
        })
        .map(|requirement| requirement.id.clone())
        .collect()
}

/// The grant every corrective instruction carries, worded like the first instruction's.
fn grant_text(cwd: &str, host_id: &str, grant: &[OperationClass]) -> String {
    let allowed: Vec<&str> = grant.iter().map(|operation| operation.as_str()).collect();
    let withheld: Vec<&str> = OperationClass::ALL
        .iter()
        .filter(|operation| !grant.contains(operation))
        .map(|operation| operation.as_str())
        .collect();
    let allowed = if allowed.is_empty() {
        "none; this request is read-only: inspect and report, and change no files".to_owned()
    } else {
        allowed.join(", ")
    };
    let mut text = format!(
        "Scope: {cwd} on host {host_id}; work only inside your starting directory. Allowed operations: {allowed}."
    );
    if !withheld.is_empty() {
        text.push_str(&format!(
            " Ask the owner before any of: {}.",
            withheld.join(", ")
        ));
    }
    text
}

/// The daemon's wake handler: [`StateHandler`]'s deterministic moves, then a verification
/// pass for a goal they left `verifying` (a settle, met dependencies, or an owner correction
/// that landed while a decision was made). A goal that moved while it was graded, or a store
/// error, keeps the turn pending (`Busy`) so it is graded again against the new state; a
/// paused lane keeps it pending until the lane resumes.
pub struct CompletionHandler {
    state: StateHandler,
    driver: CompletionDriver,
}

impl CompletionHandler {
    pub fn new(pool: SqlitePool, driver: CompletionDriver) -> Self {
        Self {
            state: StateHandler::new(pool, Arc::clone(&driver.runtime)),
            driver,
        }
    }

    /// True when this turn's only work is a claim's objection window closing. The state handler
    /// already settled that lane; grading its goal again would re-decide a closed settlement.
    fn settlement_turn(turn: &WakeTurn) -> bool {
        turn.wakes
            .iter()
            .filter(|wake| wake.cause == WakeCause::Deadline)
            .all(|wake| crate::lanes::settle::settle_wake_lane(&wake.event_id).is_some())
            && turn
                .wakes
                .iter()
                .any(|wake| crate::lanes::settle::settle_wake_lane(&wake.event_id).is_some())
    }
}

#[async_trait]
impl WakeHandler for CompletionHandler {
    async fn handle(&self, turn: &WakeTurn) -> WakeAck {
        let ack = self.state.handle(turn).await;
        if ack != WakeAck::Done {
            return ack;
        }
        if Self::settlement_turn(turn) {
            // A crash between the completing commit and its report leaves this wake pending;
            // the report is idempotent, so it is raised again here.
            match super::goal_of(&self.driver.pool, &turn.goal_id).await {
                Ok(Some(goal)) => {
                    super::after_settle(
                        &self.driver.pool,
                        &self.driver.runtime,
                        &goal.goal_id,
                        goal.run_state,
                    )
                    .await;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, goal_id = %turn.goal_id, "a settled goal was not read");
                    return WakeAck::Busy;
                }
            }
            return ack;
        }
        match self.driver.verify(&turn.goal_id).await {
            Ok(Verification::Skipped { code }) if code == REVISION_CONFLICT => WakeAck::Busy,
            // Kept pending and re-offered: a paused lane until it resumes, a pane not idle
            // until it is, a judge failure until its backoff is due, a cancelled grading at once.
            Ok(Verification::Skipped { code })
                if [
                    LANE_PAUSED,
                    PANE_NOT_IDLE,
                    RETRY_NOT_DUE,
                    JUDGE_UNAVAILABLE,
                    SUPERVISOR_DEGRADED,
                    JUDGE_CANCELLED,
                    PARTS_PENDING,
                    REVIEW_PENDING,
                ]
                .contains(&code.as_str()) =>
            {
                WakeAck::NotApplicable
            }
            Ok(_) => WakeAck::Done,
            Err(error) => {
                tracing::warn!(%error, goal_id = %turn.goal_id, "a settled run was not verified; retrying later");
                WakeAck::Busy
            }
        }
    }
}
