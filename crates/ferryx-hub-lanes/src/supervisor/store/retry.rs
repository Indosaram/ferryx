use super::*;

/// Most automatic retries of one goal held for a configuration launch failure.
pub const AUTO_RETRY_LIMIT: u32 = 3;

/// Least time between two automatic retries of one goal.
pub const AUTO_RETRY_COOLDOWN: chrono::Duration = chrono::Duration::seconds(60);

/// The `hub_meta` key of a goal's automatic retry record.
pub fn auto_retry_key(goal_id: &str) -> String {
    format!("supervisor.auto_retry.{goal_id}")
}

pub async fn retry_record_in(
    conn: &mut SqliteConnection,
    goal_id: &str,
) -> Result<RetryRecord, SupervisorError> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(auto_retry_key(goal_id))
        .fetch_optional(&mut *conn)
        .await?;
    match stored {
        None => Ok(RetryRecord::default()),
        Some(text) => serde_json::from_str(&text).map_err(|error| {
            SupervisorError::Storage(format!("auto retry record of goal {goal_id}: {error}"))
        }),
    }
}

/// Why `record` allows no retry at `now`, or `None` when one is due.
pub fn retry_refusal(
    record: &RetryRecord,
    now: DateTime<Utc>,
) -> Option<String> {
    if record.count >= AUTO_RETRY_LIMIT {
        return Some(format!(
            "all {AUTO_RETRY_LIMIT} automatic retries were used"
        ));
    }
    let last = record.last_at.as_deref()?;
    match DateTime::parse_from_rfc3339(last) {
        Ok(last) if now - last.with_timezone(&Utc) >= AUTO_RETRY_COOLDOWN => None,
        Ok(_) => Some(format!("the last retry at {last} is too recent")),
        Err(_) => Some(format!("the last retry time {last:?} is unreadable")),
    }
}

/// Whether a degraded goal's `state_detail` is a configuration launch failure: the
/// [`LAUNCH_FAILED_CONFIG`] code, or the text launches failed with before that code
/// existed, when no workspace was configured.
pub fn is_config_launch_failure(detail: &str) -> bool {
    detail
        .strip_prefix(LAUNCH_FAILED_CONFIG)
        .is_some_and(|rest| rest.starts_with(':'))
        || detail == LEGACY_WORKSPACE_LAUNCH_FAILURE
}

/// How a goal held `degraded` for a launch failure reads to the owner: a configuration hold
/// ([`is_config_launch_failure`], which the sweep retries) waits on setup, and any other
/// `LAUNCH_FAILED` hold failed. Neither is ever shown as running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchHold {
    /// Waiting on setup; the reason after the code.
    Setup(String),
    /// The launch failed and only the owner brings it back; the reason after the code.
    Failed(String),
}

/// The launch hold `detail` (a degraded goal's `state_detail`) records, or `None` when it is not
/// a launch failure.
pub fn launch_hold(detail: &str) -> Option<LaunchHold> {
    let reason = |code: &str| {
        detail
            .strip_prefix(code)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(|rest| rest.lines().next().unwrap_or("").trim().to_owned())
    };
    if is_config_launch_failure(detail) {
        let setup =
            reason(LAUNCH_FAILED_CONFIG).or_else(|| reason(LAUNCH_FAILED));
        return Some(LaunchHold::Setup(setup.unwrap_or_default()));
    }
    reason(LAUNCH_FAILED).map(LaunchHold::Failed)
}

/// [`launch_hold`] as it stands for `goal_id` now: a configuration hold whose automatic retries
/// are used up has failed, as its goal report says.
pub async fn current_launch_hold(
    pool: &SqlitePool,
    goal_id: &str,
    detail: &str,
) -> Result<Option<LaunchHold>, SupervisorError> {
    Ok(match launch_hold(detail) {
        Some(LaunchHold::Setup(reason))
            if auto_retry_count(pool, goal_id).await? >= AUTO_RETRY_LIMIT =>
        {
            Some(LaunchHold::Failed(reason))
        }
        hold => hold,
    })
}

impl LaunchHold {
    pub fn status(&self) -> crate::lanes::threads::ThreadStatus {
        use crate::lanes::threads::ThreadStatus;
        match self {
            Self::Setup(_) => ThreadStatus::Waiting,
            Self::Failed(_) => ThreadStatus::Failed,
        }
    }

    /// `⏸ 설정 대기: <reason>` or `⛔ 실행 실패: <reason>`, in Korean or English.
    pub fn owner_line_in(&self, korean: bool) -> String {
        let (korean_label, english_label, reason) = match self {
            Self::Setup(reason) => ("설정 대기", "waiting on setup", reason),
            Self::Failed(reason) => ("실행 실패", "launch failed", reason),
        };
        let label = if korean { korean_label } else { english_label };
        let prefix = self.status().prefix();
        if reason.is_empty() {
            format!("{prefix}{label}")
        } else {
            format!("{prefix}{label}: {reason}")
        }
    }

    /// [`Self::owner_line_in`] in the owner's configured language.
    pub fn owner_line(&self) -> String {
        self.owner_line_in(crate::locale::current().is_korean())
    }
}

/// Whether an automatic retry of a configuration launch failure is still to come for a goal held
/// `degraded` with `detail`.
pub async fn launch_retry_pending(
    pool: &SqlitePool,
    goal_id: &str,
    detail: Option<&str>,
) -> Result<bool, SupervisorError> {
    Ok(detail.is_some_and(is_config_launch_failure)
        && auto_retry_count(pool, goal_id).await? < AUTO_RETRY_LIMIT)
}

/// How many automatic retries `goal_id` has used (0 when it has none or its record was removed
/// at a terminal state).
pub async fn auto_retry_count(pool: &SqlitePool, goal_id: &str) -> Result<u32, SupervisorError> {
    let mut conn = pool.acquire().await?;
    Ok(retry_record_in(&mut conn, goal_id).await?.count)
}

/// Degraded goals held for a configuration launch failure whose retry record allows a retry
/// now, as (goal id, revision). Only a filter: [`requeue_after_launch_failure`] decides again
/// inside its transaction.
pub async fn config_failures_due(pool: &SqlitePool) -> Result<Vec<(String, i64)>, SupervisorError> {
    let rows: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT goal_id, revision, state_detail FROM supervisor_goals
         WHERE run_state = 'degraded' AND instr(state_detail, 'LAUNCH_FAILED') = 1
         ORDER BY updated_at, goal_id",
    )
    .fetch_all(pool)
    .await?;
    let now = Utc::now();
    let mut due = Vec::new();
    let mut conn = pool.acquire().await?;
    for (goal_id, revision, detail) in rows {
        if !is_config_launch_failure(&detail) {
            continue;
        }
        if retry_refusal(&retry_record_in(&mut conn, &goal_id).await?, now).is_none() {
            due.push((goal_id, revision));
        }
    }
    Ok(due)
}

/// Automatic retry of a goal held `degraded` for a configuration launch failure: in one write
/// transaction it re-reads the goal (still `degraded` at `expected_revision`, still held for that
/// cause) and its retry record (fewer than [`AUTO_RETRY_LIMIT`] retries, the last one at least
/// [`AUTO_RETRY_COOLDOWN`] ago; otherwise [`SupervisorError::RetryNotDue`]), moves the goal back
/// to `ready`, writes a new ready intent carrying the instruction of its latest dispatch at the
/// binding's current generation, and counts the retry. A refusal writes nothing.
///
/// The record is the decision, not the revision: `degraded -> ready -> degraded` keeps the
/// revision, so a concurrent or stale sweep is stopped only by the count and cooldown read here.
/// After commit it announces the goal and pokes the dispatcher.
pub async fn requeue_after_launch_failure(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    expected_revision: i64,
) -> Result<Dispatch, SupervisorError> {
    let now = Utc::now();
    let mut tx = pool.begin_write().await?;
    let goal = require_goal(&mut tx, goal_id).await?;
    check_revision(&goal, expected_revision)?;
    if goal.run_state != RunState::Degraded {
        return Err(SupervisorError::StateConflict {
            goal_id: goal_id.to_owned(),
            expected: RunState::Degraded,
            actual: goal.run_state,
        });
    }
    if !goal
        .state_detail
        .as_deref()
        .is_some_and(is_config_launch_failure)
    {
        return Err(SupervisorError::RetryNotDue {
            goal_id: goal_id.to_owned(),
            why: "the goal is not held for a configuration launch failure".into(),
        });
    }
    let record = retry_record_in(&mut tx, goal_id).await?;
    if let Some(why) = retry_refusal(&record, now) {
        return Err(SupervisorError::RetryNotDue {
            goal_id: goal_id.to_owned(),
            why,
        });
    }
    let stamp = now.to_rfc3339();
    let dispatch = requeue_degraded_in(&mut tx, rt, goal_id, expected_revision, &stamp).await?;
    let record = RetryRecord {
        count: record.count + 1,
        last_at: Some(stamp),
    };
    let value = serde_json::to_string(&record)
        .map_err(|error| SupervisorError::Storage(error.to_string()))?;
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(auto_retry_key(goal_id))
    .bind(value)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    rt.changes().announce(goal_id);
    rt.poke_wakes();
    rt.poke_dispatcher();
    Ok(dispatch)
}

/// Moves a `degraded` goal back to `ready` with a new intent carrying the instruction of its
/// latest dispatch at the binding's current generation, inside the caller's transaction. Refused
/// while an intent already waits ([`SupervisorError::DispatchPending`]); a goal with a dispatch in
/// flight is refused by [`transition_goal_in`], so nothing that may have been sent is re-sent.
pub async fn requeue_degraded_in(
    tx: &mut SqliteConnection,
    rt: &SupervisorRuntime,
    goal_id: &str,
    expected_revision: i64,
    stamp: &str,
) -> Result<Dispatch, SupervisorError> {
    let goal = transition_goal_in(
        tx,
        rt,
        goal_id,
        expected_revision,
        RunState::Degraded,
        RunState::Ready,
        None,
    )
    .await?;
    let instruction: String = sqlx::query_scalar(
        "SELECT instruction FROM supervisor_dispatches WHERE goal_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(goal_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| SupervisorError::NotFound {
        kind: "dispatch",
        id: goal_id.to_owned(),
    })?;
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches WHERE goal_id = ? AND state = 'ready')",
    )
    .bind(goal_id)
    .fetch_one(&mut *tx)
    .await?;
    if pending {
        return Err(SupervisorError::DispatchPending {
            goal_id: goal_id.to_owned(),
        });
    }
    let generation = require_binding(&mut *tx, goal_id).await?.generation;
    insert_dispatch(
        &mut *tx,
        goal_id,
        goal.revision,
        generation,
        &instruction,
        stamp,
    )
    .await
}

/// A goal held `degraded` because its paired host was unreachable before anything was sent to
/// it ([`crate::paired_lane::PAIRED_HOST_UNREACHABLE`], no started run) goes back to `ready` with
/// a new intent once the host answers again, with no retry limit: an offline host is not the
/// work's fault. A goal whose run did start is never requeued here; the dispatcher watches that
/// run again instead.
pub async fn requeue_after_host_return(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    expected_revision: i64,
) -> Result<Dispatch, SupervisorError> {
    let mut tx = pool.begin_write().await?;
    let goal = require_goal(&mut tx, goal_id).await?;
    check_revision(&goal, expected_revision)?;
    let held_for_host = goal.run_state == RunState::Degraded
        && goal
            .state_detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with(crate::paired_lane::PAIRED_HOST_UNREACHABLE));
    if !held_for_host {
        return Err(SupervisorError::RetryNotDue {
            goal_id: goal_id.to_owned(),
            why: "the goal is not held for an unreachable paired host".into(),
        });
    }
    let dispatch = requeue_degraded_in(
        &mut tx,
        rt,
        goal_id,
        expected_revision,
        &Utc::now().to_rfc3339(),
    )
    .await?;
    tx.commit().await?;
    rt.changes().announce(goal_id);
    rt.poke_wakes();
    rt.poke_dispatcher();
    Ok(dispatch)
}

pub const LAUNCH_FAILED: &str = "LAUNCH_FAILED";

/// A launch the launcher refused for a setup cause (a [`HubError::Config`] error, or
/// [`AGENT_LAUNCH_UNAVAILABLE`]); [`Dispatcher::retry_config_failures`] retries it.
pub const LAUNCH_FAILED_CONFIG: &str = "LAUNCH_FAILED_CONFIG";

/// The detail launches failed with before [`LAUNCH_FAILED_CONFIG`] existed, when no hub
/// workspace was configured. Goals held with it are retried like a configuration failure.
pub const LEGACY_WORKSPACE_LAUNCH_FAILURE: &str =
    "LAUNCH_FAILED: FERRYX_HUB_WORKSPACE is required before the hub can launch a pane";
