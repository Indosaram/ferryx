//! Crash-safe delivery of finished, reviewable supervisor goals.
//!
//! The row in `supervisor_deliveries` is written before the effect it stands for, and every
//! state re-reads git or GitHub before it acts, so a restart after any step neither lands a
//! change twice nor starts a second repair. One [`Driver`] runs per hub generation in its own
//! task ([`Driver::run`]); [`Driver::pass`] advances every row until it waits for something.
//! Per repository one row, the oldest, may be syncing, checking, reviewing or landing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use sqlx::SqlitePool;
use tokio::sync::broadcast::error::TryRecvError;

use super::admission::{self, OperationClass, SubmitOutcome, SubmitWork};
use super::autonomy_rules::{self, Action, Decision};
use super::delivery_git::{self, is_ancestor, ref_exists, LandOutcome, PushOutcome, SyncOutcome};
use super::delivery_pr::{self, GreenObservation, PrStatus};
use super::delivery_report;
use super::goal_delivery::{self, Approval, DeliveryRecord, Mode, State};
use super::orchestration::AgentHost;
use super::parts_finish::{self, Finisher, Review};
use super::request::{self, FAILED_GOAL_CANCELLED};
use super::run_queue::failed_for_good;
use super::system_work::SYSTEM_TURNS;
use super::{settlement, RunState, SupervisorError, SupervisorGoal, SupervisorRuntime};
use crate::goals::contract::RequirementSpec;
use crate::lanes::signals;
use crate::lanes::worktree::{self, git};
use crate::storage::now_rfc3339;

const MAX_REPAIRS: i64 = 2;
/// The move that reaches this count asks the owner instead of syncing again.
const MAX_MOVED: i64 = 5;
/// The failed attempt that reaches this count asks the owner instead of retrying.
const MAX_TRANSIENT_ERRORS: i64 = 5;
/// Between retries, CI polls, and the longest the driver sleeps without a wake.
const POLL_SECS: i64 = 60;
const CI_WAIT_LIMIT_HOURS: i64 = 24;
/// A bound on the steps of one row in one pass; reached only if a head keeps changing.
const MAX_STEPS: usize = 32;
const MERGE_QUEUED: &str = "merge_queued";

fn storage(err: impl std::fmt::Display) -> SupervisorError {
    SupervisorError::Storage(err.to_string())
}

/// The delivery a goal about to be completed needs: its mode and reviewed head. `None` for a
/// goal that is not reviewable, is a part, or has no worktree of its own on this machine. Runs
/// git, so it is called before the completing transaction opens.
pub(super) async fn pending_for(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Option<(Mode, String)>, SupervisorError> {
    let Some(goal) = super::goal_of(pool, goal_id).await? else {
        return Ok(None);
    };
    if !parts_finish::reviewable(pool, &goal).await? {
        return Ok(None);
    }
    let Some((tree, _)) = parts_finish::parent_tree(pool, &goal.lane_key).await? else {
        return Ok(None);
    };
    let head = git(&tree, &["rev-parse", "HEAD"]).await.map_err(storage)?;
    let mode = goal_delivery::mode_for(pool, &goal.project_id)
        .await
        .map_err(storage)?;
    Ok(Some((mode, head)))
}

/// Owner approval (`deliver yes <goal>` or panel). Approving the opening of a pull request
/// does not approve its merge. A merge approval given for an open pull request goes back to
/// waiting for CI, so the unchanged head is not checked and reviewed again.
pub async fn approve(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
) -> Result<bool, SupervisorError> {
    let done = sqlx::query(
        "UPDATE supervisor_deliveries
            SET approval = CASE reason_code
                    WHEN 'awaiting_open_approval' THEN 'open' ELSE 'merge' END,
                state = CASE WHEN pr_url IS NOT NULL AND mode = 'pr'
                    AND reason_code = 'awaiting_merge_approval'
                    THEN 'waiting_ci' ELSE 'pending' END,
                ci_wait_started_at = NULL, next_retry_at = NULL,
                reason_code = NULL, reason = NULL, updated_at = ?
          WHERE goal_id = ? AND state = 'asking'",
    )
    .bind(now_rfc3339())
    .bind(goal_id)
    .execute(pool)
    .await?;
    let changed = done.rows_affected() > 0;
    if changed {
        rt.changes().announce(goal_id);
    }
    Ok(changed)
}

/// Owner decline (`deliver no <goal>` or panel). The tree and branch are kept.
pub async fn decline(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
) -> Result<bool, SupervisorError> {
    let asking = goal_delivery::get_delivery(pool, goal_id)
        .await
        .map_err(storage)?
        .filter(|row| row.state == State::Asking);
    let changed = match asking {
        Some(row) => close_refused(pool, &row, "owner_declined", "declined by owner").await?,
        None => false,
    };
    if changed {
        rt.changes().announce(goal_id);
    }
    Ok(changed)
}

/// Owner retry (`retry delivery <goal>` or panel): from the start, with fresh checks and a
/// new review round. A diff a review already passed is not reviewed again.
pub async fn retry(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
) -> Result<bool, SupervisorError> {
    let done = sqlx::query(
        "UPDATE supervisor_deliveries
            SET state = 'pending', repairs = 0, moved_count = 0, transient_errors = 0,
                next_retry_at = NULL, ci_wait_started_at = NULL, checked_head = NULL,
                repair_goal_id = NULL, repair_body = NULL, review_round = review_round + 1,
                reason_code = NULL, reason = NULL, updated_at = ?
          WHERE goal_id = ? AND state = 'needs_owner'",
    )
    .bind(now_rfc3339())
    .bind(goal_id)
    .execute(pool)
    .await?;
    let changed = done.rows_affected() > 0;
    if changed {
        rt.changes().announce(goal_id);
    }
    Ok(changed)
}

/// The lane whose admitted worktree `lane_key` works in: itself, or for a delivery repair the
/// repaired goal's lane, followed back to the first. The relation is the admission the hub
/// recorded for the repair ([`Driver::submit_repair`]) naming a stored delivery, so neither a
/// shared path nor anything a worker writes can claim it.
pub(crate) async fn tree_lane(pool: &SqlitePool, lane_key: &str) -> Result<String, sqlx::Error> {
    let mut lane = lane_key.to_owned();
    while let Some(repaired) = sqlx::query_scalar::<_, String>(
        "SELECT source.lane_key FROM supervisor_goals repair
           JOIN supervisor_requests r ON r.id =
                (SELECT MIN(id) FROM supervisor_requests WHERE goal_id = repair.goal_id)
           JOIN supervisor_deliveries d
                ON instr(r.source_message_id, 'system:delivery:' || d.goal_id || ':') = 1
           JOIN supervisor_goals source ON source.goal_id = d.goal_id
          WHERE repair.lane_key = ? AND r.source_adapter = 'system'",
    )
    .bind(&lane)
    .fetch_optional(pool)
    .await?
    {
        lane = repaired;
    }
    Ok(lane)
}

/// The worktree Ferryx recorded for a run of the goal on `lane_key` (a repair's is the repaired
/// goal's) and the checkout it was made from; `None` when the goal has no worktree of its own.
/// The flag says whether it is on a paired host.
pub(super) async fn run_tree(
    pool: &SqlitePool,
    lane_key: &str,
) -> Result<Option<(String, String, bool)>, sqlx::Error> {
    let lane = tree_lane(pool, lane_key).await?;
    sqlx::query_as(
        "SELECT path, COALESCE(origin_cwd, repo), host_id IS NOT NULL FROM lane_owned_worktrees
          WHERE lane_key = ? AND COALESCE(origin_cwd, repo) IS NOT NULL
          ORDER BY rowid DESC LIMIT 1",
    )
    .bind(lane)
    .fetch_optional(pool)
    .await
}

/// What `git diff <base>...<head>` compares, as commit ids.
async fn diff_of(tree: &Path, base: &str, head: &str) -> Result<String, SupervisorError> {
    let from = git(tree, &["merge-base", base, head])
        .await
        .map_err(storage)?;
    Ok(format!("{} {head}", from.trim()))
}

/// Whether the stored pass of diff `passed` still answers for `head`: the diff is the same, or
/// `base` already holds the head that passed, as after a landing whose push failed, so nothing
/// new can land.
async fn pass_covers(
    tree: &Path,
    passed: &str,
    base: &str,
    head: &str,
) -> Result<bool, SupervisorError> {
    if passed == diff_of(tree, base, head).await? {
        return Ok(true);
    }
    let same_head = passed.split_once(' ').is_some_and(|(_, at)| at == head);
    Ok(same_head && is_ancestor(tree, head, base).await.map_err(storage)?)
}

/// What a delivery review is told of Ferryx's own part, from the row and the delivery mode: a
/// push is named from the mode, as a crash can lose the record of one.
fn delivery_actions(row: &DeliveryRecord, merges: &[String]) -> String {
    let mut text =
        "Delivering this change (merging it into the target branch, pushing, opening or \
        updating a pull request) is Ferryx's job under the owner's delivery settings, never the \
        worker's action. \"Do not merge\" or \"do not push\" in the owner's words is an \
        instruction to the worker. Judge the content of the change, not where the branch or its \
        refs are."
            .to_owned();
    match row.mode {
        Mode::Local => {}
        Mode::LocalPush => text.push_str(
            " Ferryx pushes the target branch to origin for this delivery and may already have \
             done so; do not report that push.",
        ),
        Mode::Pr => text.push_str(
            " Ferryx pushes this branch to origin and opens or updates its pull request for this \
             delivery, and may already have done so; do not report that push or pull request.",
        ),
    }
    if !merges.is_empty() {
        text.push_str(&format!(
            " Ferryx itself merged the target branch into this branch while delivering it, in \
             merge commit {}, and had any conflict of that merge resolved. That merge is not the \
             worker's action and breaks no request not to merge: judge the change against the \
             target and the combined result. A conflict resolved wrongly, or content lost in the \
             merge, is still a defect, and so is any other merge the worker made.",
            merges.join(", ")
        ));
    }
    text
}

/// Why a repair may commit a merge although its goal's request says not to merge.
const OWN_MERGE: &str = "Ferryx started this merge; committing it is part of this task, even \
                         where the request says not to merge.";

/// The commit that reached the target, stored before the row is moved to `delivered`.
async fn record_merged(
    pool: &SqlitePool,
    row: &DeliveryRecord,
    commit: &str,
) -> Result<(), SupervisorError> {
    sqlx::query(
        "UPDATE supervisor_deliveries SET merged_commit = ?
          WHERE goal_id = ? AND state = ?",
    )
    .bind(commit)
    .bind(&row.goal_id)
    .bind(row.state.as_str())
    .execute(pool)
    .await?;
    Ok(())
}

/// Ends a delivery that may not go on. A change that already landed locally and was only not
/// pushed is delivered, never declined: the target holds it.
async fn close_refused(
    pool: &SqlitePool,
    row: &DeliveryRecord,
    code: &str,
    reason: &str,
) -> Result<bool, SupervisorError> {
    let mut landed = None;
    if let (Mode::LocalPush, Some(target)) = (row.mode, row.target.as_deref()) {
        if let Some(goal) = super::goal_of(pool, &row.goal_id).await? {
            if let Some((tree, _)) = parts_finish::parent_tree(pool, &goal.lane_key).await? {
                // The head, else the commit an earlier push attempt had already landed.
                let commits = [row.head.as_deref(), row.merged_commit.as_deref()];
                for commit in commits.into_iter().flatten() {
                    if contained(&tree, commit, &format!("refs/heads/{target}")).await? {
                        landed = Some((commit, target));
                        break;
                    }
                }
            }
        }
    }
    let (next, code, reason) = match landed {
        Some((commit, target)) => {
            record_merged(pool, row, commit).await?;
            let reason = if row.head.as_deref() == Some(commit) {
                format!("local {target} has the change; it was not pushed")
            } else {
                format!(
                    "local {target} holds the earlier version; the later update was not \
                     merged; nothing was pushed"
                )
            };
            (State::Delivered, "landed_not_pushed", reason)
        }
        None => (State::Declined, code, reason.to_owned()),
    };
    goal_delivery::compare_and_set_state(
        pool,
        &row.goal_id,
        row.state,
        next,
        Some((code, reason.as_str())),
    )
    .await
    .map_err(storage)
}

fn holds_repo_slot(state: State) -> bool {
    matches!(
        state,
        State::Syncing | State::Checking | State::Reviewing | State::Landing
    )
}

fn retry_at(row: &DeliveryRecord) -> Option<DateTime<Utc>> {
    parse_time(row.next_retry_at.as_deref())
}

fn parse_time(value: Option<&str>) -> Option<DateTime<Utc>> {
    value
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.with_timezone(&Utc))
}

/// The repository a goal's tree belongs to, read from the record so a broken repository cannot
/// fail here.
async fn repo_of(pool: &SqlitePool, goal_id: &str) -> Result<String, SupervisorError> {
    let repo: Option<String> = sqlx::query_scalar(
        "SELECT o.repo FROM lane_owned_worktrees o
           JOIN supervisor_goals g ON g.lane_key = o.lane_key
          WHERE g.goal_id = ? AND o.branch IS NOT NULL AND o.host_id IS NULL
            AND o.repo IS NOT NULL
          ORDER BY o.rowid DESC LIMIT 1",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await?;
    let Some(repo) = repo else {
        return Ok(format!("goal:{goal_id}"));
    };
    Ok(match tokio::fs::canonicalize(&repo).await {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(_) => repo,
    })
}

/// The goal's own worktree, restored when it was removed.
async fn tree_of(
    pool: &SqlitePool,
    goal: &SupervisorGoal,
) -> Result<Option<(PathBuf, Option<String>)>, SupervisorError> {
    let tree = parts_finish::parent_tree(pool, &goal.lane_key).await?;
    if tree.is_some() {
        worktree::restore(pool, &goal.lane_key)
            .await
            .map_err(storage)?;
    }
    Ok(tree)
}

async fn head_of(tree: &Path) -> Result<String, SupervisorError> {
    git(tree, &["rev-parse", "HEAD"]).await.map_err(storage)
}

/// Whether the ref `name` exists and contains `commit`. An unknown answer is an error.
async fn contained(repo: &Path, commit: &str, name: &str) -> Result<bool, SupervisorError> {
    if !ref_exists(repo, name).await.map_err(storage)? {
        return Ok(false);
    }
    is_ancestor(repo, commit, name).await.map_err(storage)
}

async fn origin_reachable(repo: &Path) -> bool {
    git(repo, &["ls-remote", "origin"]).await.is_ok()
}

/// The commit a delivery review diffs against (`git diff <base>...<head>`): the target ref
/// that already holds other people's work, so their commits are not judged as this goal's.
async fn review_base(
    tree: &Path,
    target: &str,
    mode: Mode,
) -> Result<Option<String>, SupervisorError> {
    let local = format!("refs/heads/{target}");
    let remote = format!("refs/remotes/origin/{target}");
    let base = match (
        ref_exists(tree, &local).await.map_err(storage)?,
        ref_exists(tree, &remote).await.map_err(storage)?,
    ) {
        (false, false) => return Ok(None),
        (true, false) => local,
        (false, true) => remote,
        (true, true)
            if mode != Mode::Pr && is_ancestor(tree, &remote, &local).await.map_err(storage)? =>
        {
            local
        }
        (true, true) => remote,
    };
    Ok(Some(
        git(tree, &["rev-parse", &base]).await.map_err(storage)?,
    ))
}

/// Delivers for one hub generation. Holds what lives only as long as the process: the review
/// runs in flight and the first green CI reading of each waiting pull request.
pub struct Driver {
    pool: SqlitePool,
    runtime: Arc<SupervisorRuntime>,
    /// `None` without an agent host: nothing can be reviewed, so the owner is asked.
    finisher: Option<Finisher>,
    gh: String,
    green: HashMap<String, GreenObservation>,
}

impl Driver {
    pub fn new(
        pool: SqlitePool,
        runtime: Arc<SupervisorRuntime>,
        host: Option<Arc<dyn AgentHost>>,
    ) -> Self {
        let finisher = host.map(|host| Finisher::new(pool.clone(), Arc::clone(&runtime), host));
        Self {
            pool,
            runtime,
            finisher,
            gh: "gh".to_owned(),
            green: HashMap::new(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_gh(mut self, program: impl Into<String>) -> Self {
        self.gh = program.into();
        self
    }

    /// One pass at start, then one per goal change (completion, owner answer, review result,
    /// repair goal) or when the next retry or CI poll is due, until the generation ends.
    pub async fn run(mut self) {
        let mut changes = self.runtime.changes().subscribe();
        let mut cancel = self.runtime.generation_cancel_rx();
        while !*cancel.borrow() {
            if let Err(error) = self.pass(Utc::now()).await {
                tracing::warn!(%error, "the delivery pass failed");
            }
            let wait = self.next_wait(Utc::now()).await;
            tokio::select! {
                _ = changes.recv() => {
                    // Everything announced so far is covered by the next pass.
                    while !matches!(
                        changes.try_recv(),
                        Err(TryRecvError::Empty | TryRecvError::Closed)
                    ) {}
                }
                () = tokio::time::sleep(wait) => {}
                _ = cancel.changed() => {}
            }
        }
    }

    async fn next_wait(&self, now: DateTime<Utc>) -> std::time::Duration {
        let longest = Duration::seconds(POLL_SECS);
        let due = goal_delivery::list_open_deliveries(&self.pool)
            .await
            .unwrap_or_default()
            .iter()
            .filter_map(retry_at)
            .filter(|at| *at > now)
            .map(|at| at - now)
            .min()
            .map_or(longest, |wait| wait.min(longest));
        due.to_std()
            .unwrap_or(std::time::Duration::from_secs(1))
            .max(std::time::Duration::from_secs(1))
    }

    /// Whether nothing may move or be published now: the owner said stop, or this process no
    /// longer holds the lease. Read before every step and again before every effect.
    async fn halted(&self) -> Result<bool, SupervisorError> {
        if !crate::holder::is_holder_now() {
            return Ok(true);
        }
        super::owner_commands::is_stopped(&self.pool)
            .await
            .map_err(storage)
    }

    /// Advances every open delivery until it waits for something, then removes the trees of
    /// delivered goals and tells the owner what ended. Does nothing while the hub is stopped. An
    /// error of a delivery touches its own row.
    pub async fn pass(&mut self, now: DateTime<Utc>) -> Result<(), SupervisorError> {
        if self.halted().await? {
            return Ok(());
        }
        let open = goal_delivery::list_open_deliveries(&self.pool)
            .await
            .map_err(storage)?;
        let mut repos = Vec::with_capacity(open.len());
        // The oldest row already in a slot state holds its repository.
        let mut holders: HashMap<String, String> = HashMap::new();
        for row in &open {
            let repo = repo_of(&self.pool, &row.goal_id).await?;
            if holds_repo_slot(row.state) {
                holders
                    .entry(repo.clone())
                    .or_insert_with(|| row.goal_id.clone());
            }
            repos.push(repo);
        }
        for (row, repo) in open.into_iter().zip(repos) {
            self.advance(row, &repo, &mut holders, now).await;
        }
        self.clean_delivered(now).await?;
        delivery_report::post_ends(&self.pool).await?;
        super::goal_report::announce_uncertain(&self.pool).await
    }

    async fn advance(
        &mut self,
        mut row: DeliveryRecord,
        repo: &str,
        holders: &mut HashMap<String, String>,
        now: DateTime<Utc>,
    ) {
        for _ in 0..MAX_STEPS {
            if retry_at(&row).is_some_and(|at| now < at) {
                break;
            }
            if holds_repo_slot(row.state) {
                let holder = holders
                    .entry(repo.to_owned())
                    .or_insert_with(|| row.goal_id.clone());
                if *holder != row.goal_id {
                    break;
                }
            }
            let stepped = match self.halted().await {
                Ok(true) => break,
                Ok(false) => self.step(&row, now).await,
                Err(error) => Err(error),
            };
            if let Err(error) = stepped {
                let failed = self.transient(&row, "error", &error.to_string(), now).await;
                if let Err(error) = failed {
                    tracing::warn!(%error, goal = %row.goal_id, "a delivery error was not stored");
                }
            }
            let next = match goal_delivery::get_delivery(&self.pool, &row.goal_id).await {
                Ok(Some(next)) => next,
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(%error, goal = %row.goal_id, "a delivery was not read");
                    break;
                }
            };
            let moved = next.state != row.state;
            row = next;
            if !moved {
                break;
            }
        }
        if !holds_repo_slot(row.state) && holders.get(repo) == Some(&row.goal_id) {
            holders.remove(repo);
        }
        if row.state != State::WaitingCi && row.state != State::Asking {
            self.green.remove(&row.goal_id);
        }
    }

    async fn step(
        &mut self,
        row: &DeliveryRecord,
        now: DateTime<Utc>,
    ) -> Result<(), SupervisorError> {
        let Some(goal) = super::goal_of(&self.pool, &row.goal_id).await? else {
            return Ok(());
        };
        match row.state {
            State::Asking | State::NeedsOwner | State::Delivered | State::Declined => Ok(()),
            State::Pending => self.pending(row, &goal).await,
            State::Repairing => self.repairing(row, &goal).await,
            state => {
                let Some((tree, start)) = tree_of(&self.pool, &goal).await? else {
                    return self
                        .needs_owner(row, "no_worktree", "the goal has no worktree")
                        .await;
                };
                match state {
                    State::Syncing => self.syncing(row, &tree, start, now).await,
                    State::Checking => self.checking(row, &goal, &tree).await,
                    State::Reviewing => self.reviewing(row, &goal, &tree).await,
                    State::Landing => self.landing(row, &goal, &tree, now).await,
                    _ => self.waiting_ci(row, &goal, &tree, now).await,
                }
            }
        }
    }

    /// A state move that ends a successful step.
    async fn move_to(
        &self,
        row: &DeliveryRecord,
        state: State,
        why: Option<(&str, &str)>,
    ) -> Result<(), SupervisorError> {
        if goal_delivery::compare_and_set_state(&self.pool, &row.goal_id, row.state, state, why)
            .await
            .map_err(storage)?
        {
            self.runtime.changes().announce(&row.goal_id);
        }
        Ok(())
    }

    async fn needs_owner(
        &self,
        row: &DeliveryRecord,
        code: &str,
        reason: &str,
    ) -> Result<(), SupervisorError> {
        self.move_to(row, State::NeedsOwner, Some((code, reason)))
            .await
    }

    /// Retries after [`POLL_SECS`]; the attempt that reaches the limit asks the owner under
    /// the same `code`.
    async fn transient(
        &self,
        row: &DeliveryRecord,
        code: &str,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<(), SupervisorError> {
        // Re-read: the failed step may already have moved the row or counted.
        let Some(current) = goal_delivery::get_delivery(&self.pool, &row.goal_id)
            .await
            .map_err(storage)?
        else {
            return Ok(());
        };
        // The cause of a failed repair is already stored: the error that stopped the move to
        // the owner must not replace it.
        let (code, reason) = match (current.reason_code.as_deref(), current.reason.as_deref()) {
            (Some("repair_failed"), Some(stored)) => ("repair_failed", stored),
            _ => (code, reason),
        };
        let count = current.transient_errors + 1;
        if count >= MAX_TRANSIENT_ERRORS {
            return self.needs_owner(&current, code, reason).await;
        }
        sqlx::query(
            "UPDATE supervisor_deliveries
                SET transient_errors = ?, next_retry_at = ?,
                    reason_code = CASE WHEN reason_code = 'merge_queued'
                        THEN reason_code ELSE ? END,
                    reason = ?, updated_at = ?
              WHERE goal_id = ? AND state = ?",
        )
        .bind(count)
        .bind((now + Duration::seconds(POLL_SECS)).to_rfc3339())
        .bind(code)
        .bind(reason)
        .bind(now_rfc3339())
        .bind(&current.goal_id)
        .bind(current.state.as_str())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Sends the owner the question, then records it: a crash between the two asks again.
    async fn ask(
        &self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
        code: &str,
    ) -> Result<(), SupervisorError> {
        let title = self.title_of(goal).await?;
        let id = &goal.goal_id;
        let line = delivery_report::question(&title, code, row.pr_url.as_deref(), id);
        let key = format!("delivery-ask:{id}:{code}:{}", row.review_round);
        if let Err(error) = super::goal_report::report_line(&self.pool, id, &key, &line).await {
            tracing::warn!(%error, goal = %id, "the delivery question was not posted");
        }
        self.move_to(
            row,
            State::Asking,
            Some((code, "waiting for the owner's answer")),
        )
        .await
    }

    async fn title_of(&self, goal: &SupervisorGoal) -> Result<String, SupervisorError> {
        Ok(sqlx::query_scalar("SELECT title FROM lanes WHERE key = ?")
            .bind(&goal.lane_key)
            .fetch_one(&self.pool)
            .await?)
    }

    async fn decision(
        &self,
        goal: &SupervisorGoal,
        action: Action,
    ) -> Result<Decision, SupervisorError> {
        autonomy_rules::decide(&self.pool, &goal.project_id, action)
            .await
            .map_err(storage)
    }

    /// Whether the merge may go ahead now; otherwise the row is declined or asking.
    async fn may_merge(
        &self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
    ) -> Result<bool, SupervisorError> {
        match self.decision(goal, Action::Merge).await? {
            Decision::Deny => {
                let reason = match row.pr_url.as_deref() {
                    Some(url) => format!("merging is denied by the owner's rules; PR {url}"),
                    None => "merging is denied by the owner's rules".to_owned(),
                };
                if close_refused(&self.pool, row, "permission_denied", &reason).await? {
                    self.runtime.changes().announce(&row.goal_id);
                }
                Ok(false)
            }
            Decision::Ask if row.approval != Some(Approval::Merge) => {
                self.ask(row, goal, "awaiting_merge_approval").await?;
                Ok(false)
            }
            _ => Ok(true),
        }
    }

    /// Whether the pull request may be pushed and opened now.
    async fn may_open(
        &self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
    ) -> Result<bool, SupervisorError> {
        let push = self.decision(goal, Action::PushBranch).await?;
        let open = self.decision(goal, Action::OpenPr).await?;
        if push == Decision::Deny || open == Decision::Deny {
            let place = parts_finish::parent_branch(&self.pool, &goal.goal_id)
                .await?
                .map_or_else(String::new, |(_, branch)| format!("; branch {branch}"));
            let reason = format!("pushing or opening a PR is denied by the owner's rules{place}");
            self.move_to(row, State::Declined, Some(("permission_denied", &reason)))
                .await?;
            return Ok(false);
        }
        if row.approval.is_none() && (push == Decision::Ask || open == Decision::Ask) {
            self.ask(row, goal, "awaiting_open_approval").await?;
            return Ok(false);
        }
        Ok(true)
    }

    async fn pending(
        &self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
    ) -> Result<(), SupervisorError> {
        let allowed = match row.mode {
            Mode::Local | Mode::LocalPush => self.may_merge(row, goal).await?,
            Mode::Pr => self.may_open(row, goal).await?,
        };
        if allowed {
            self.move_to(row, State::Syncing, None).await?;
        }
        Ok(())
    }

    async fn syncing(
        &self,
        row: &DeliveryRecord,
        tree: &Path,
        start: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<(), SupervisorError> {
        // Without the start commit nothing proves the branch holds only this goal's commits.
        let Some(start) = start else {
            return self
                .needs_owner(
                    row,
                    "no_start_commit",
                    "the worktree's start commit is not recorded; merge the branch yourself",
                )
                .await;
        };
        if row.mode != Mode::Local
            && !delivery_git::has_origin_remote(tree)
                .await
                .map_err(storage)?
        {
            return self
                .needs_owner(row, "no_origin", "no origin remote is configured")
                .await;
        }
        let Some(target) = delivery_git::target_branch(tree).await.map_err(storage)? else {
            return self
                .needs_owner(row, "no_target", "no target branch was found")
                .await;
        };
        sqlx::query(
            "UPDATE supervisor_deliveries SET target = ?, updated_at = ? WHERE goal_id = ?",
        )
        .bind(&target)
        .bind(now_rfc3339())
        .bind(&row.goal_id)
        .execute(&self.pool)
        .await?;

        // Kept from before a sync a crash cut short, so its merge is still recorded as ours.
        sqlx::query(
            "UPDATE supervisor_deliveries SET sync_from = COALESCE(sync_from, ?)
              WHERE goal_id = ?",
        )
        .bind(head_of(tree).await?)
        .bind(&row.goal_id)
        .execute(&self.pool)
        .await?;
        let outcome = delivery_git::sync(tree, &target, &start, row.mode).await;
        // A conflicted merge is committed by its repair: it stays open until the next sync.
        let done = !matches!(outcome, Ok(SyncOutcome::Conflict { .. }));
        self.record_hub_merges(&row.goal_id, tree, &target, done)
            .await?;
        let outcome = outcome.map_err(storage)?;
        let head = match outcome {
            SyncOutcome::UpToDate { head } | SyncOutcome::Merged { head } => head,
            SyncOutcome::Offline { head, .. } if row.mode == Mode::Local => head,
            SyncOutcome::Offline { .. } => {
                let local = format!("refs/heads/{target}");
                let landed = match row.head.as_deref() {
                    Some(head) => contained(tree, head, &local).await?,
                    None => false,
                };
                let (code, reason) = if landed {
                    (
                        "push_offline",
                        format!("local {target} has the change; origin is unreachable"),
                    )
                } else {
                    ("offline", "origin is unreachable".to_owned())
                };
                return self.transient(row, code, &reason, now).await;
            }
            SyncOutcome::Conflict { files } => {
                let body = if files.is_empty() {
                    format!(
                        "Commit the resolved merge left unfinished in this worktree. {OWN_MERGE}"
                    )
                } else {
                    format!(
                        "Resolve the merge conflicts with {target} in {} and commit. {OWN_MERGE}",
                        files.join(", ")
                    )
                };
                return self.repair(row, "conflict", &body).await;
            }
            SyncOutcome::ForeignBase { commits } => {
                let reason = format!(
                    "the branch carries commits this goal did not make: {}",
                    commits.join(", ")
                );
                return self.needs_owner(row, "foreign_base", &reason).await;
            }
        };
        sqlx::query(
            "UPDATE supervisor_deliveries
                SET head = ?1,
                    checked_head = CASE WHEN checked_head = ?1 THEN checked_head END,
                    updated_at = ?2
              WHERE goal_id = ?3",
        )
        .bind(&head)
        .bind(now_rfc3339())
        .bind(&row.goal_id)
        .execute(&self.pool)
        .await?;
        self.move_to(row, State::Checking, None).await
    }

    /// Adds the target merges made since `sync_from` to the row's own record; `done` closes
    /// that window.
    async fn record_hub_merges(
        &self,
        goal_id: &str,
        tree: &Path,
        target: &str,
        done: bool,
    ) -> Result<(), SupervisorError> {
        let (from, recorded): (Option<String>, String) = sqlx::query_as(
            "SELECT sync_from, hub_merges FROM supervisor_deliveries WHERE goal_id = ?",
        )
        .bind(goal_id)
        .fetch_one(&self.pool)
        .await?;
        let Some(from) = from else {
            return Ok(());
        };
        let mut merges: Vec<String> = recorded.split_whitespace().map(str::to_owned).collect();
        for merge in delivery_git::target_merges(tree, &from, target)
            .await
            .map_err(storage)?
        {
            if !merges.contains(&merge) {
                merges.push(merge);
            }
        }
        sqlx::query(
            "UPDATE supervisor_deliveries
                SET hub_merges = ?, sync_from = CASE WHEN ? THEN NULL ELSE sync_from END
              WHERE goal_id = ?",
        )
        .bind(merges.join(" "))
        .bind(done)
        .bind(goal_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The recorded hub merges that are part of the change `base...head`.
    async fn hub_merges_under_review(
        &self,
        goal_id: &str,
        tree: &Path,
        base: &str,
        head: &str,
    ) -> Result<Vec<String>, SupervisorError> {
        let recorded: String =
            sqlx::query_scalar("SELECT hub_merges FROM supervisor_deliveries WHERE goal_id = ?")
                .bind(goal_id)
                .fetch_one(&self.pool)
                .await?;
        let mut merges = Vec::new();
        for merge in recorded.split_whitespace() {
            if is_ancestor(tree, merge, head).await.map_err(storage)?
                && !is_ancestor(tree, merge, base).await.map_err(storage)?
            {
                merges.push(merge.to_owned());
            }
        }
        Ok(merges)
    }

    async fn checking(
        &self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
        tree: &Path,
    ) -> Result<(), SupervisorError> {
        // A file a check left behind shows up here the next time: one of the two repairs ignores
        // or removes it, and a check that keeps writing it ends in `needs_owner`.
        let dirty = parts_finish::uncommitted_files(&self.pool, &goal.lane_key).await?;
        if !dirty.is_empty() {
            let body = format!(
                "Commit, delete or ignore these files in this worktree: {}",
                parts_finish::named_files(&dirty)
            );
            return self.repair(row, "uncommitted_changes", &body).await;
        }
        let head = head_of(tree).await?;
        if row.checked_head.as_deref() != Some(head.as_str()) {
            let (checks, unverifiable) = settlement::contract_checks(&self.pool, &goal.lane_key)
                .await
                .map_err(storage)?
                .unwrap_or_else(|| (Vec::new(), vec!["the goal has no contract".to_owned()]));
            if !unverifiable.is_empty() {
                return self
                    .needs_owner(row, "unverifiable_check", &unverifiable.join("; "))
                    .await;
            }
            let failed: Vec<String> = signals::check_signals_for_host(&checks, tree, None)
                .await
                .into_iter()
                .filter(|result| !result.passed)
                .map(|result| format!("{}: {}", result.signal, result.detail))
                .collect();
            if !failed.is_empty() {
                let body = format!("Fix the failing checks and commit:\n{}", failed.join("\n"));
                return self.repair(row, "check_failed", &body).await;
            }
            // A check that committed leaves a head nobody checked: run them on it next.
            if head_of(tree).await? != head {
                return Ok(());
            }
        }
        sqlx::query(
            "UPDATE supervisor_deliveries
                SET head = ?1, checked_head = ?1, updated_at = ?2
              WHERE goal_id = ?3",
        )
        .bind(&head)
        .bind(now_rfc3339())
        .bind(&row.goal_id)
        .execute(&self.pool)
        .await?;
        self.move_to(row, State::Reviewing, None).await
    }

    async fn reviewing(
        &self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
        tree: &Path,
    ) -> Result<(), SupervisorError> {
        let head = head_of(tree).await?;
        if row.checked_head.as_deref() != Some(head.as_str()) {
            return self.move_to(row, State::Checking, None).await;
        }
        let target = row.target.as_deref().unwrap_or_default();
        let Some(base) = review_base(tree, target, row.mode).await? else {
            return self
                .needs_owner(row, "no_target", "the target branch is gone")
                .await;
        };
        let diff = diff_of(tree, &base, &head).await?;
        let (asked, passed) = self.review_diffs(&row.goal_id).await?;
        if let Some(passed) = passed {
            if pass_covers(tree, &passed, &base, &head).await? {
                return self.move_to(row, State::Landing, None).await;
            }
        }
        let mut round = row.review_round;
        if asked.is_some_and(|asked| asked != diff) {
            // A run of this round, finished or not, judged another diff: ask under a new one.
            sqlx::query(
                "UPDATE supervisor_deliveries SET review_round = review_round + 1
                  WHERE goal_id = ? AND state = 'reviewing'",
            )
            .bind(&row.goal_id)
            .execute(&self.pool)
            .await?;
            round += 1;
        } else if parts_finish::passed_review(&self.pool, goal, &head, round).await? {
            return self.review_passed(row, &diff).await;
        }
        let Some(finisher) = &self.finisher else {
            return self
                .needs_owner(row, "review_unavailable", "no agent harness can review")
                .await;
        };
        sqlx::query("UPDATE supervisor_deliveries SET review_asked = ? WHERE goal_id = ?")
            .bind(&diff)
            .bind(&row.goal_id)
            .execute(&self.pool)
            .await?;
        let merges = self
            .hub_merges_under_review(&row.goal_id, tree, &base, &head)
            .await?;
        let actions = delivery_actions(row, &merges);
        match finisher
            .review_for_delivery(goal, &base, round, &actions)
            .await?
        {
            Review::Pending => Ok(()),
            Review::Passed => self.review_passed(row, &diff).await,
            Review::Defects { defects, .. } => {
                let body = format!(
                    "Address the review defects and commit:\n{}",
                    defects.join("\n")
                );
                self.repair(row, "review_defects", &body).await
            }
            Review::Unavailable(why) => self.needs_owner(row, "review_unavailable", &why).await,
        }
    }

    /// The diffs a review was last asked for and last passed.
    async fn review_diffs(
        &self,
        goal_id: &str,
    ) -> Result<(Option<String>, Option<String>), SupervisorError> {
        Ok(sqlx::query_as(
            "SELECT review_asked, review_passed FROM supervisor_deliveries WHERE goal_id = ?",
        )
        .bind(goal_id)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn review_passed(&self, row: &DeliveryRecord, diff: &str) -> Result<(), SupervisorError> {
        sqlx::query("UPDATE supervisor_deliveries SET review_passed = ? WHERE goal_id = ?")
            .bind(diff)
            .bind(&row.goal_id)
            .execute(&self.pool)
            .await?;
        self.move_to(row, State::Landing, None).await
    }

    /// The head that may land: the tree's, checked and passed by a review of exactly it.
    /// Otherwise the row goes back to the step that is missing.
    async fn approved_head(
        &self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
        tree: &Path,
    ) -> Result<Option<String>, SupervisorError> {
        let head = head_of(tree).await?;
        if row.head.as_deref() != Some(head.as_str())
            || row.checked_head.as_deref() != Some(head.as_str())
        {
            self.move_to(row, State::Checking, None).await?;
            return Ok(None);
        }
        let target = row.target.as_deref().unwrap_or_default();
        let passed = match self.review_diffs(&row.goal_id).await?.1 {
            Some(passed) => match review_base(tree, target, row.mode).await? {
                Some(base) => pass_covers(tree, &passed, &base, &head).await?,
                None => false,
            },
            None => parts_finish::passed_review(&self.pool, goal, &head, row.review_round).await?,
        };
        if !passed {
            self.move_to(row, State::Reviewing, None).await?;
            return Ok(None);
        }
        Ok(Some(head))
    }

    async fn landing(
        &self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
        tree: &Path,
        now: DateTime<Utc>,
    ) -> Result<(), SupervisorError> {
        let Some(head) = self.approved_head(row, goal, tree).await? else {
            return Ok(());
        };
        let Some(target) = row.target.as_deref() else {
            return self.move_to(row, State::Syncing, None).await;
        };
        let local = format!("refs/heads/{target}");
        let remote = format!("refs/remotes/origin/{target}");
        if row.mode == Mode::Pr {
            return self.open_pr(row, goal, tree, &head, target, now).await;
        }

        let publish = row.mode == Mode::LocalPush && !contained(tree, &head, &remote).await?;
        let land = !contained(tree, &head, &local).await?;
        // A push of an already landed head needs the permission as much as the landing does.
        if (land || publish) && !self.may_merge(row, goal).await? {
            return Ok(());
        }
        if land {
            if self.halted().await? {
                return Ok(());
            }
            match delivery_git::land_local(tree, &head, target)
                .await
                .map_err(storage)?
            {
                LandOutcome::Landed => {}
                LandOutcome::Overlap { files } => {
                    let reason = format!(
                        "uncommitted files in the {target} checkout overlap: {}",
                        files.join(", ")
                    );
                    return self.needs_owner(row, "overlap", &reason).await;
                }
                LandOutcome::Moved => {
                    return self
                        .moved(row, "moved_limit", "the target branch moved")
                        .await;
                }
                LandOutcome::Busy => {
                    return self
                        .transient(row, "busy", "another git process holds the lock", now)
                        .await;
                }
            }
        }

        if publish {
            if self.halted().await? {
                return Ok(());
            }
            // Kept in case a later head is refused: the target already holds this one.
            record_merged(&self.pool, row, &head).await?;
            let landed = format!("local {target} moved to {head} but was not pushed");
            match delivery_git::push_target(tree, &head, target).await {
                Ok(PushOutcome::Pushed) => {}
                Ok(PushOutcome::Moved) => {
                    let reason = format!("{landed}: origin/{target} moved");
                    return self.moved(row, "push_moved", &reason).await;
                }
                Ok(PushOutcome::Rejected { reason }) => {
                    let reason = format!("{landed}: {reason}");
                    return if origin_reachable(tree).await {
                        self.needs_owner(row, "push_rejected", &reason).await
                    } else {
                        self.transient(row, "push_offline", &reason, now).await
                    };
                }
                Err(error) => {
                    let reason = format!("{landed}: {error}");
                    return self.transient(row, "push_offline", &reason, now).await;
                }
            }
        }
        self.delivered(row, &head).await
    }

    async fn open_pr(
        &self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
        tree: &Path,
        head: &str,
        target: &str,
        now: DateTime<Utc>,
    ) -> Result<(), SupervisorError> {
        // Already in the target: the pull request was merged before this row recorded it.
        if contained(tree, head, &format!("refs/remotes/origin/{target}")).await? {
            return self.delivered(row, head).await;
        }
        if !self.may_open(row, goal).await? {
            return Ok(());
        }
        let branch = git(tree, &["branch", "--show-current"])
            .await
            .map_err(storage)?;
        if branch.is_empty() || branch == target {
            return self
                .needs_owner(row, "no_branch", "the worktree is not on the goal's branch")
                .await;
        }
        // Stored before the push, so a restart still knows GitHub may be catching up.
        sqlx::query(
            "UPDATE supervisor_deliveries SET last_pushed_at = ?, updated_at = ?
              WHERE goal_id = ?",
        )
        .bind(now.to_rfc3339())
        .bind(now_rfc3339())
        .bind(&row.goal_id)
        .execute(&self.pool)
        .await?;
        if self.halted().await? {
            return Ok(());
        }
        match delivery_git::push_target(tree, head, &branch)
            .await
            .map_err(storage)?
        {
            PushOutcome::Pushed => {}
            PushOutcome::Moved => {
                return self
                    .moved(row, "moved_limit", "the remote branch moved")
                    .await;
            }
            PushOutcome::Rejected { reason } => {
                return if origin_reachable(tree).await {
                    self.needs_owner(row, "branch_rejected", &reason).await
                } else {
                    self.transient(row, "offline", &reason, now).await
                };
            }
        }
        let requirements: Vec<String> = sqlx::query_scalar(
            "SELECT text FROM lane_goal_requirements
              WHERE lane_key = ? AND status <> 'waived' ORDER BY rowid",
        )
        .bind(&goal.lane_key)
        .fetch_all(&self.pool)
        .await?;
        let title = self.title_of(goal).await?;
        if self.halted().await? {
            return Ok(());
        }
        let pr = delivery_pr::ensure_pr(
            &self.gh,
            tree,
            &branch,
            target,
            &title,
            &requirements,
            &format!("Independent review passed at commit {head}."),
        )
        .await
        .map_err(storage)?;
        sqlx::query(
            "UPDATE supervisor_deliveries
                SET pr_url = ?, ci_wait_started_at = ?, updated_at = ?
              WHERE goal_id = ?",
        )
        .bind(&pr.url)
        .bind(now.to_rfc3339())
        .bind(now_rfc3339())
        .bind(&row.goal_id)
        .execute(&self.pool)
        .await?;
        self.move_to(row, State::WaitingCi, None).await
    }

    async fn waiting_ci(
        &mut self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
        tree: &Path,
        now: DateTime<Utc>,
    ) -> Result<(), SupervisorError> {
        let (Some(url), Some(head)) = (row.pr_url.as_deref(), row.head.as_deref()) else {
            return self.move_to(row, State::Landing, None).await;
        };
        let started = match parse_time(row.ci_wait_started_at.as_deref()) {
            Some(started) => started,
            None => {
                sqlx::query(
                    "UPDATE supervisor_deliveries SET ci_wait_started_at = ?
                      WHERE goal_id = ?",
                )
                .bind(now.to_rfc3339())
                .bind(&row.goal_id)
                .execute(&self.pool)
                .await?;
                now
            }
        };
        let mut status = delivery_pr::poll_pr_status(
            &self.gh,
            tree,
            url,
            head,
            self.green.get(&row.goal_id),
            parse_time(row.last_pushed_at.as_deref()),
            now,
        )
        .await;
        if !matches!(status, PrStatus::Merged { .. })
            && now - started > Duration::hours(CI_WAIT_LIMIT_HOURS)
        {
            let reason = format!("CI has not finished in {CI_WAIT_LIMIT_HOURS} hours: {url}");
            return self.needs_owner(row, "ci_timeout", &reason).await;
        }
        let queued = row.reason_code.as_deref() == Some(MERGE_QUEUED);
        if let PrStatus::Ready { pr } = &status {
            if !queued {
                if self.approved_head(row, goal, tree).await?.is_none()
                    || !self.may_merge(row, goal).await?
                {
                    return Ok(());
                }
                if self.halted().await? {
                    return Ok(());
                }
                status = delivery_pr::merge_pr(&self.gh, tree, pr.number, head)
                    .await
                    .map_err(storage)?;
            }
        }
        match status {
            PrStatus::Merged { merge_commit, .. } => self.delivered(row, &merge_commit).await,
            // `Ready` is left only for a merge already queued: GitHub finishes it.
            PrStatus::Ready { .. } => self.wait_for_ci(row, queued, now).await,
            PrStatus::Queued { .. } => self.wait_for_ci(row, true, now).await,
            PrStatus::WaitingCi { first_green, .. } => {
                match first_green {
                    Some(seen) => self.green.insert(row.goal_id.clone(), seen),
                    None => self.green.remove(&row.goal_id),
                };
                self.wait_for_ci(row, queued, now).await
            }
            PrStatus::Unreadable { reason } => {
                self.transient(row, "pr_unreadable", &reason, now).await
            }
            PrStatus::Moved { reason, .. } => {
                let reason = format!("GitHub reports the pull request {reason}: {url}");
                self.moved(row, "moved_limit", &reason).await
            }
            PrStatus::ChecksFailed { failed_checks, .. } => {
                let body = format!(
                    "Fix the failing CI checks and commit:\n{}",
                    failed_checks.join("\n")
                );
                self.repair(row, "ci_failed", &body).await
            }
            PrStatus::MergedOtherHead {
                actual_head, url, ..
            } => {
                let reason = format!("{url} was merged at {actual_head}, not the reviewed head");
                self.needs_owner(row, "merged_other_head", &reason).await
            }
            PrStatus::HeadChanged { actual_head, .. } => {
                let reason = format!("{url} now points at {actual_head}");
                self.needs_owner(row, "head_changed", &reason).await
            }
            PrStatus::Blocked { .. } => {
                let reason = format!("GitHub blocks the merge: {url}");
                self.needs_owner(row, "pr_blocked", &reason).await
            }
            PrStatus::Draft { .. } => {
                let reason = format!("the pull request is a draft: {url}");
                self.needs_owner(row, "pr_draft", &reason).await
            }
            PrStatus::ReviewRequired { .. } => {
                let reason = format!("GitHub requires a review: {url}");
                self.needs_owner(row, "review_required", &reason).await
            }
            PrStatus::ChangesRequested { .. } => {
                let reason = format!("a reviewer requested changes: {url}");
                self.needs_owner(row, "changes_requested", &reason).await
            }
            PrStatus::Closed { .. } => {
                let reason = format!("the pull request was closed: {url}");
                self.needs_owner(row, "pr_closed", &reason).await
            }
            PrStatus::NoChecks { .. } => {
                let reason = format!("the pull request has no CI checks: {url}");
                self.needs_owner(row, "no_checks", &reason).await
            }
        }
    }

    async fn wait_for_ci(
        &self,
        row: &DeliveryRecord,
        queued: bool,
        now: DateTime<Utc>,
    ) -> Result<(), SupervisorError> {
        sqlx::query(
            "UPDATE supervisor_deliveries
                SET next_retry_at = ?, transient_errors = 0, reason_code = ?, reason = NULL,
                    updated_at = ?
              WHERE goal_id = ? AND state = 'waiting_ci'",
        )
        .bind((now + Duration::seconds(POLL_SECS)).to_rfc3339())
        .bind(queued.then_some(MERGE_QUEUED))
        .bind(now_rfc3339())
        .bind(&row.goal_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Back to syncing after something moved under the delivery, at most [`MAX_MOVED`] times
    /// over the life of the row.
    async fn moved(
        &self,
        row: &DeliveryRecord,
        limit_code: &str,
        reason: &str,
    ) -> Result<(), SupervisorError> {
        let count = row.moved_count + 1;
        sqlx::query(
            "UPDATE supervisor_deliveries
                SET moved_count = ?, ci_wait_started_at = NULL,
                    updated_at = ?
              WHERE goal_id = ?",
        )
        .bind(count)
        .bind(now_rfc3339())
        .bind(&row.goal_id)
        .execute(&self.pool)
        .await?;
        if count >= MAX_MOVED {
            return self.needs_owner(row, limit_code, reason).await;
        }
        self.move_to(row, State::Syncing, Some((limit_code, reason)))
            .await
    }

    /// Records the next repair in one write; [`Self::repairing`] submits it from the row.
    async fn repair(
        &self,
        row: &DeliveryRecord,
        code: &str,
        body: &str,
    ) -> Result<(), SupervisorError> {
        if row.repairs >= MAX_REPAIRS {
            return self.needs_owner(row, code, body).await;
        }
        let done = sqlx::query(
            "UPDATE supervisor_deliveries
                SET state = 'repairing', repair_body = ?, repairs = repairs + 1,
                    repair_goal_id = NULL, checked_head = NULL, ci_wait_started_at = NULL,
                    transient_errors = 0, next_retry_at = NULL,
                    reason_code = ?, reason = ?, updated_at = ?
              WHERE goal_id = ? AND state = ?",
        )
        .bind(body)
        .bind(code)
        .bind(body)
        .bind(now_rfc3339())
        .bind(&row.goal_id)
        .bind(row.state.as_str())
        .execute(&self.pool)
        .await?;
        if done.rows_affected() > 0 {
            self.runtime.changes().announce(&row.goal_id);
        }
        Ok(())
    }

    async fn repairing(
        &self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
    ) -> Result<(), SupervisorError> {
        let Some(repair_id) = row.repair_goal_id.as_deref() else {
            return self.submit_repair(row, goal).await;
        };
        let Some(repair) = super::goal_of(&self.pool, repair_id).await? else {
            return self
                .needs_owner(row, "repair_refused", "the repair goal is gone")
                .await;
        };
        match repair.run_state {
            RunState::Completed => {
                // One write: a row left `repairing` without its goal would submit again.
                sqlx::query(
                    "UPDATE supervisor_deliveries
                        SET state = 'syncing', review_round = review_round + 1,
                            repair_goal_id = NULL, reason_code = NULL, reason = NULL,
                            updated_at = ?
                      WHERE goal_id = ? AND state = 'repairing'",
                )
                .bind(now_rfc3339())
                .bind(&row.goal_id)
                .execute(&self.pool)
                .await?;
                self.runtime.changes().announce(&row.goal_id);
                Ok(())
            }
            // Our own cancel of a failed repair: a crash stopped the pass before it ended the
            // delivery, whose row already holds the cause.
            RunState::Cancelled
                if repair.state_detail.as_deref() == Some(FAILED_GOAL_CANCELLED) =>
            {
                let reason = row.reason.as_deref().unwrap_or("the repair goal failed");
                self.needs_owner(row, "repair_failed", reason).await
            }
            RunState::Cancelled => {
                self.needs_owner(row, "repair_cancelled", "the repair goal was cancelled")
                    .await
            }
            _ => {
                if !failed_for_good(&self.pool, &repair).await? {
                    return Ok(());
                }
                let detail = repair.state_detail.as_deref();
                let reason = format!(
                    "the repair goal failed: {}",
                    detail.unwrap_or("no reason recorded")
                );
                // The cause, then the cancel, then the end: each step survives a crash after it.
                sqlx::query(
                    "UPDATE supervisor_deliveries SET reason_code = 'repair_failed', reason = ?
                      WHERE goal_id = ? AND state = 'repairing'",
                )
                .bind(&reason)
                .bind(&row.goal_id)
                .execute(&self.pool)
                .await?;
                request::cancel_failed_goal(&self.pool, &self.runtime, &repair).await?;
                self.needs_owner(row, "repair_failed", &reason).await
            }
        }
    }

    /// Admits the stored repair. The source id and body come from the row, so a repeat after a
    /// crash returns the goal already admitted.
    async fn submit_repair(
        &self,
        row: &DeliveryRecord,
        goal: &SupervisorGoal,
    ) -> Result<(), SupervisorError> {
        let Some((tree, _)) = tree_of(&self.pool, goal).await? else {
            return self
                .needs_owner(row, "no_worktree", "the goal has no worktree")
                .await;
        };
        let mut body = row.repair_body.clone().unwrap_or_default();
        if row.mode == Mode::Pr {
            // The worker and the completion grader both read this text.
            body.push_str(
                "\n\nFerryx itself pushes this branch to origin for its pull request and may \
                 already have done so. That push is not the worker's action and breaks no \
                 request not to push.",
            );
        }
        let requirements: Vec<RequirementSpec> = sqlx::query_as::<_, (String, String, String)>(
            "SELECT req_id, text, verifier FROM lane_goal_requirements
              WHERE lane_key = ? AND status <> 'waived' ORDER BY rowid",
        )
        .bind(&goal.lane_key)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .filter(|(_, _, verifier)| crate::goals::evidence::verifier_signal(verifier).is_some())
        .map(|(id, text, verifier)| RequirementSpec { id, text, verifier })
        .collect();
        let source_id = format!(
            "delivery:{}:{}:{}",
            row.goal_id, row.review_round, row.repairs
        );
        let mut actor = SYSTEM_TURNS.actor(&goal.owner_principal, &source_id, &body);
        actor.choices.project_id = Some(goal.project_id.clone());
        actor.choices.host_id = Some(
            super::execution_binding_of(&self.pool, &goal.goal_id)
                .await?
                .map_or_else(
                    || crate::agent_control::LOCAL_HOST_ID.to_owned(),
                    |binding| binding.host_id,
                ),
        );
        actor.choices.cwd = Some(tree.to_string_lossy().into_owned());
        let work = SubmitWork {
            project_id: None,
            host_id: None,
            kind: None,
            title: format!("Repair delivery of {}", self.title_of(goal).await?),
            instruction: body,
            requirements,
            cwd: None,
            operations: vec![
                OperationClass::Edit,
                OperationClass::Test,
                OperationClass::Commit,
            ],
            turn_limit: None,
        };
        let outcome = admission::submit_hub_work(
            &self.pool,
            &self.runtime,
            &actor,
            &work,
            uuid::Uuid::new_v4(),
            None,
        )
        .await;
        let repair_id = match outcome {
            Ok(SubmitOutcome::Admitted(work) | SubmitOutcome::AwaitingOwner(work)) => {
                work.receipt.goal_id
            }
            Ok(SubmitOutcome::NeedsChoice { detail, .. }) => {
                return self.needs_owner(row, "repair_refused", &detail).await;
            }
            Ok(SubmitOutcome::Conversational { reason }) => {
                return self.needs_owner(row, "repair_refused", &reason).await;
            }
            Err(error) => return Err(storage(error)),
        };
        sqlx::query(
            "UPDATE supervisor_deliveries
                SET repair_goal_id = ?, updated_at = ?
              WHERE goal_id = ? AND state = 'repairing'",
        )
        .bind(repair_id)
        .bind(now_rfc3339())
        .bind(&row.goal_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delivered(
        &self,
        row: &DeliveryRecord,
        merged_commit: &str,
    ) -> Result<(), SupervisorError> {
        record_merged(&self.pool, row, merged_commit).await?;
        self.move_to(row, State::Delivered, None).await
    }

    /// Removes the trees of delivered goals. It reads what is left to remove from the records,
    /// so a crash or an error only postpones it. A dirty tree stays and is named.
    async fn clean_delivered(&self, now: DateTime<Utc>) -> Result<(), SupervisorError> {
        let left: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT d.goal_id, o.lane_key, o.path, d.next_retry_at
               FROM supervisor_deliveries d
               JOIN supervisor_goals g ON g.goal_id = d.goal_id
               JOIN lane_owned_worktrees o ON o.lane_key = g.lane_key
              WHERE d.state = 'delivered' AND o.host_id IS NULL AND o.branch IS NOT NULL
                AND o.state <> 'removed'
                -- A newer head that never reached the target keeps its tree.
                AND NOT (d.reason_code IS 'landed_not_pushed' AND d.merged_commit IS NOT d.head)
                AND COALESCE(d.reason_code, '')
                    NOT IN ('worktree_kept', 'landed_not_pushed_kept')",
        )
        .fetch_all(&self.pool)
        .await?;
        if left.is_empty() {
            return Ok(());
        }
        let cwds: Vec<String> = sqlx::query_scalar(
            "SELECT l.cwd FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key
              WHERE g.run_state NOT IN ('completed', 'cancelled')",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut in_use = Vec::with_capacity(cwds.len());
        for cwd in cwds {
            in_use.push(
                tokio::fs::canonicalize(&cwd)
                    .await
                    .unwrap_or_else(|_| PathBuf::from(cwd)),
            );
        }
        for (goal_id, lane_key, path, next_retry_at) in left {
            if self.halted().await? {
                break;
            }
            if parse_time(next_retry_at.as_deref()).is_some_and(|at| now < at) {
                continue;
            }
            let tree = PathBuf::from(&path);
            let canonical = tokio::fs::canonicalize(&tree)
                .await
                .unwrap_or_else(|_| tree.clone());
            // A goal may work in a folder inside the tree.
            if in_use.iter().any(|used| used.starts_with(&canonical)) {
                continue;
            }
            let (code, reason, next) = match worktree::remove_delivered_tree(&tree).await {
                Ok(dirty) if dirty.is_empty() => {
                    sqlx::query(
                        "UPDATE lane_owned_worktrees SET state = 'removed'
                          WHERE lane_key = ? AND path = ?",
                    )
                    .bind(&lane_key)
                    .bind(&path)
                    .execute(&self.pool)
                    .await?;
                    (None, None, None)
                }
                Ok(dirty) => (
                    Some("worktree_kept"),
                    Some(format!(
                        "the worktree {path} was kept for these files: {}",
                        dirty.join(", ")
                    )),
                    None,
                ),
                Err(error) => (
                    Some("cleanup_failed"),
                    Some(format!("the worktree {path} was not removed: {error}")),
                    Some((now + Duration::seconds(POLL_SECS)).to_rfc3339()),
                ),
            };
            sqlx::query(
                "UPDATE supervisor_deliveries
                    SET reason_code = CASE
                            WHEN reason_code IS NOT 'landed_not_pushed' THEN ?1
                            WHEN ?1 = 'worktree_kept' THEN 'landed_not_pushed_kept'
                            ELSE reason_code END,
                        reason = CASE
                            WHEN reason_code IS NOT 'landed_not_pushed' OR ?1 = 'worktree_kept'
                            THEN ?2 ELSE reason END,
                        next_retry_at = ?3, updated_at = ?4
                  WHERE goal_id = ?5",
            )
            .bind(code)
            .bind(reason)
            .bind(next)
            .bind(now_rfc3339())
            .bind(&goal_id)
            .execute(&self.pool)
            .await?;
            self.runtime.changes().announce(&goal_id);
        }
        Ok(())
    }
}
