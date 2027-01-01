use super::*;

/// Most automatic retries of one goal held for a configuration launch failure.
pub const AUTO_RETRY_LIMIT: u32 = 3;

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
        let setup = reason(LAUNCH_FAILED_CONFIG).or_else(|| reason(LAUNCH_FAILED));
        return Some(LaunchHold::Setup(setup.unwrap_or_default()));
    }
    reason(LAUNCH_FAILED).map(LaunchHold::Failed)
}

/// [`launch_hold`] as it stands for `goal_id` now: waiting on setup while the clock still has a
/// retry to run, failed otherwise, as its goal report says.
pub async fn current_launch_hold(
    pool: &SqlitePool,
    goal_id: &str,
    detail: &str,
) -> Result<Option<LaunchHold>, SupervisorError> {
    let Some(LaunchHold::Setup(reason) | LaunchHold::Failed(reason)) = launch_hold(detail) else {
        return Ok(None);
    };
    Ok(Some(if launch_retry_pending(pool, goal_id).await? {
        LaunchHold::Setup(reason)
    } else {
        LaunchHold::Failed(reason)
    }))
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

/// Whether the clock still has a retry to run for `goal_id`: it is held by a `setup_missing` block
/// and has retries left.
pub async fn launch_retry_pending(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<bool, SupervisorError> {
    Ok(held_on_setup(pool, goal_id).await?
        && auto_retry_count(pool, goal_id).await? < AUTO_RETRY_LIMIT)
}

/// Whether `goal_id` has an open `setup_missing` block.
pub async fn held_on_setup(pool: &SqlitePool, goal_id: &str) -> Result<bool, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM work_blocks
          WHERE goal_id = ? AND kind = 'setup_missing' AND closed_at_ms IS NULL)",
    )
    .bind(goal_id)
    .fetch_one(pool)
    .await?)
}

/// How many automatic retries `goal_id` has used (0 when it has none or its record was removed
/// at a terminal state).
pub async fn auto_retry_count(pool: &SqlitePool, goal_id: &str) -> Result<u32, SupervisorError> {
    let count: Option<i64> =
        sqlx::query_scalar("SELECT setup_retries FROM supervisor_goals WHERE goal_id = ?")
            .bind(goal_id)
            .fetch_optional(pool)
            .await?;
    Ok(u32::try_from(count.unwrap_or_default()).unwrap_or(u32::MAX))
}

pub const LAUNCH_FAILED: &str = "LAUNCH_FAILED";

/// A launch the launcher refused for a setup cause (a [`HubError::Config`] error, or
/// [`AGENT_LAUNCH_UNAVAILABLE`]); [`Dispatcher::retry_config_failures`] retries it.
pub const LAUNCH_FAILED_CONFIG: &str = "LAUNCH_FAILED_CONFIG";

/// The detail launches failed with before [`LAUNCH_FAILED_CONFIG`] existed, when no hub
/// workspace was configured. Goals held with it are retried like a configuration failure.
pub const LEGACY_WORKSPACE_LAUNCH_FAILURE: &str =
    "LAUNCH_FAILED: FERRYX_HUB_WORKSPACE is required before the hub can launch a pane";
