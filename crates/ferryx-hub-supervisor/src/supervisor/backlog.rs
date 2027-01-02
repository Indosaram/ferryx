//! Owner-queued backlog store: add, list, reprioritise, cancel, answer, next, claim, and settle.

use std::sync::Arc;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::agent_control::AgentControl;
use crate::error::HubError;
use crate::goals::contract;
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::usage_limits::{self, Scope};
use crate::supervisor::{
    goal_delivery, goal_of, goal_report::plain_reason, owner_commands, request, require_text,
    SupervisorError, SupervisorRuntime, DEFAULT_TURN_LIMIT, MAX_BODY_CHARS,
};
use ferryx_hub_proto::supervisor::SubmitWork;

pub const DEFAULT_PRIORITY: i64 = 2;

/// A failed hub-level read, as the backlog reports it.
pub(super) fn storage_error(error: HubError) -> SupervisorError {
    SupervisorError::Storage(error.to_string())
}

pub fn start_source_id(item_id: &str, start_no: i64) -> String {
    format!("backlog:{item_id}:{start_no}")
}

pub fn system_source_message_id(item_id: &str, start_no: i64) -> String {
    format!(
        "{}:{}",
        crate::supervisor::system_work::SYSTEM_CHANNEL,
        start_source_id(item_id, start_no)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Started,
    Question,
    Done,
    Cancelled,
}

impl State {
    pub const ALL: [Self; 5] = [
        Self::Queued,
        Self::Started,
        Self::Question,
        Self::Done,
        Self::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Started => "started",
            Self::Question => "question",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == value)
    }

    pub fn is_open(self) -> bool {
        matches!(self, Self::Queued | Self::Started | Self::Question)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BacklogItem {
    pub item_id: String,
    pub project_id: String,
    pub title: String,
    pub work: SubmitWork,
    pub priority: i64,
    pub state: State,
    pub attempts: i64,
    pub start_no: i64,
    pub goal_id: Option<String>,
    pub reason: Option<String>,
    pub source_message_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BacklogSettings {
    pub max_open: i64,
    pub paused: bool,
}

impl Default for BacklogSettings {
    fn default() -> Self {
        Self {
            max_open: 2,
            paused: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalEndState {
    Completed {
        delivery: Option<goal_delivery::State>,
        reason: Option<String>,
    },
    Cancelled {
        reason: Option<String>,
    },
    Failed {
        reason: String,
    },
}

type BacklogRow = (
    String,
    String,
    String,
    String,
    i64,
    String,
    i64,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
);

const SELECT_COLUMNS: &str = "item_id, project_id, title, work, priority, state, attempts,
    start_no, goal_id, reason, source_message_id, created_at, updated_at";

fn decode_row(row: BacklogRow) -> Result<BacklogItem, SupervisorError> {
    let (
        item_id,
        project_id,
        title,
        work_json,
        priority,
        state_str,
        attempts,
        start_no,
        goal_id,
        reason,
        source_message_id,
        created_at,
        updated_at,
    ) = row;
    let state = State::parse(&state_str).ok_or_else(|| SupervisorError::Unknown {
        kind: "backlog state",
        value: state_str,
    })?;
    let work: SubmitWork = serde_json::from_str(&work_json)
        .map_err(|error| SupervisorError::Storage(format!("invalid backlog work json: {error}")))?;
    Ok(BacklogItem {
        item_id,
        project_id,
        title,
        work,
        priority,
        state,
        attempts,
        start_no,
        goal_id,
        reason,
        source_message_id,
        created_at,
        updated_at,
    })
}

fn validate_priority(priority: i64) -> Result<(), SupervisorError> {
    if !(0..=3).contains(&priority) {
        return Err(SupervisorError::Invalid(format!(
            "backlog priority must be between 0 and 3, got {priority}"
        )));
    }
    Ok(())
}

fn validate_work(work: &SubmitWork) -> Result<(), SupervisorError> {
    require_text("lane title", &work.title, 256)?;
    require_text("instruction", &work.instruction, MAX_BODY_CHARS)?;
    contract::validate(
        &work.requirements,
        work.turn_limit.unwrap_or(DEFAULT_TURN_LIMIT),
    )?;
    Ok(())
}

/// The goal admitted for one start of an item, whether or not the item records it yet.
pub async fn admitted_goal(
    pool: &SqlitePool,
    item_id: &str,
    start_no: i64,
) -> Result<Option<String>, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_requests
         WHERE source_adapter = ? AND source_message_id = ?",
    )
    .bind(crate::supervisor::ChannelProvider::SYSTEM.as_str())
    .bind(system_source_message_id(item_id, start_no))
    .fetch_optional(pool)
    .await?)
}

/// What one more failed start leaves of an item that had `attempts` of them: its new count, and
/// whether it queues once more or asks the owner.
fn after_failure(attempts: i64) -> (i64, State) {
    let state = if attempts == 0 {
        State::Queued
    } else {
        State::Question
    };
    (attempts + 1, state)
}

pub async fn add(
    pool: &SqlitePool,
    work: &SubmitWork,
    priority: i64,
    source_message_id: Option<&str>,
) -> Result<BacklogItem, SupervisorError> {
    validate_priority(priority)?;
    validate_work(work)?;
    let work_json = serde_json::to_string(work)
        .map_err(|error| SupervisorError::Storage(format!("serialize backlog work: {error}")))?;
    let project_id = work.project_id.clone().unwrap_or_default();
    let title = work.title.trim().to_owned();

    let mut tx = pool.begin_write().await?;
    if let Some(source_id) = source_message_id {
        let query =
            format!("SELECT {SELECT_COLUMNS} FROM supervisor_backlog WHERE source_message_id = ?");
        if let Some(existing) = sqlx::query_as::<_, BacklogRow>(&query)
            .bind(source_id)
            .fetch_optional(&mut *tx)
            .await?
        {
            return decode_row(existing);
        }
    }

    let item_id = Uuid::new_v4().to_string();
    let now = now_rfc3339();
    sqlx::query(
        "INSERT INTO supervisor_backlog(
            item_id, project_id, title, work, priority, state, attempts, start_no,
            goal_id, reason, source_message_id, created_at, updated_at
         ) VALUES(?, ?, ?, ?, ?, 'queued', 0, 0, NULL, NULL, ?, ?, ?)",
    )
    .bind(&item_id)
    .bind(&project_id)
    .bind(&title)
    .bind(&work_json)
    .bind(priority)
    .bind(source_message_id)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(BacklogItem {
        item_id,
        project_id,
        title,
        work: work.clone(),
        priority,
        state: State::Queued,
        attempts: 0,
        start_no: 0,
        goal_id: None,
        reason: None,
        source_message_id: source_message_id.map(str::to_owned),
        created_at: now.clone(),
        updated_at: now,
    })
}

pub async fn get(pool: &SqlitePool, item_id: &str) -> Result<Option<BacklogItem>, SupervisorError> {
    let query = format!("SELECT {SELECT_COLUMNS} FROM supervisor_backlog WHERE item_id = ?");
    let row = sqlx::query_as::<_, BacklogRow>(&query)
        .bind(item_id)
        .fetch_optional(pool)
        .await?;
    row.map(decode_row).transpose()
}

pub async fn list(
    pool: &SqlitePool,
    include_closed: bool,
) -> Result<Vec<BacklogItem>, SupervisorError> {
    let query = if include_closed {
        format!(
            "SELECT {SELECT_COLUMNS} FROM supervisor_backlog
             ORDER BY priority ASC, created_at ASC, item_id ASC"
        )
    } else {
        format!(
            "SELECT {SELECT_COLUMNS} FROM supervisor_backlog
             WHERE state IN ('queued', 'started', 'question')
             ORDER BY priority ASC, created_at ASC, item_id ASC"
        )
    };
    let rows = sqlx::query_as::<_, BacklogRow>(&query)
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(decode_row).collect()
}

pub async fn reprioritise(
    pool: &SqlitePool,
    item_id: &str,
    priority: i64,
) -> Result<bool, SupervisorError> {
    validate_priority(priority)?;
    let now = now_rfc3339();
    let result = sqlx::query(
        "UPDATE supervisor_backlog
         SET priority = ?, updated_at = ?
         WHERE item_id = ? AND state IN ('queued', 'started', 'question')",
    )
    .bind(priority)
    .bind(&now)
    .bind(item_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn cancel(
    pool: &SqlitePool,
    item_id: &str,
    reason: Option<&str>,
) -> Result<bool, SupervisorError> {
    let now = now_rfc3339();
    let result = sqlx::query(
        "UPDATE supervisor_backlog
         SET state = 'cancelled', reason = COALESCE(?, reason), updated_at = ?
         WHERE item_id = ? AND state IN ('queued', 'started', 'question')",
    )
    .bind(reason)
    .bind(&now)
    .bind(item_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Moves a `question` item back to `queued` with `attempts` reset to 0 and appends the owner's
/// answer to the stored `work.instruction` in the same write. Never resets `start_no`.
pub async fn answer(
    pool: &SqlitePool,
    item_id: &str,
    reason: Option<&str>,
) -> Result<bool, SupervisorError> {
    let now = now_rfc3339();
    let mut tx = pool.begin_write().await?;
    let work_json: Option<String> = sqlx::query_scalar(
        "SELECT work FROM supervisor_backlog WHERE item_id = ? AND state = 'question'",
    )
    .bind(item_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(work_json) = work_json else {
        return Ok(false);
    };
    let mut work: SubmitWork = serde_json::from_str(&work_json)
        .map_err(|error| SupervisorError::Storage(format!("invalid backlog work json: {error}")))?;
    if let Some(ans) = reason.map(str::trim).filter(|s| !s.is_empty()) {
        work.instruction = format!("{}\n\nOwner answer: {ans}", work.instruction);
        require_text("instruction", &work.instruction, MAX_BODY_CHARS)?;
    }
    let updated_work = serde_json::to_string(&work)
        .map_err(|error| SupervisorError::Storage(format!("serialize backlog work: {error}")))?;
    let result = sqlx::query(
        "UPDATE supervisor_backlog
         SET state = 'queued', attempts = 0, goal_id = NULL, work = ?, reason = ?, updated_at = ?
         WHERE item_id = ? AND state = 'question'",
    )
    .bind(&updated_work)
    .bind(reason)
    .bind(&now)
    .bind(item_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// Cancels a backlog item, and if it is `started`, cancels its goal first via
/// [`request::cancel_goal`]. If the goal cannot be cancelled, the item is kept open.
pub async fn cancel_item_and_goal(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    item_id: &str,
    reason: Option<&str>,
    control: Option<&Arc<dyn AgentControl>>,
) -> Result<bool, SupervisorError> {
    let Some(item) = get(pool, item_id).await? else {
        return Ok(false);
    };
    if !item.state.is_open() {
        return Ok(false);
    }
    if item.state == State::Started {
        let goal_id = match item.goal_id {
            Some(id) => Some(id),
            None => admitted_goal(pool, &item.item_id, item.start_no).await?,
        };
        if let Some(goal_id) = goal_id {
            if let Some(goal) = goal_of(pool, &goal_id).await? {
                if !goal.run_state.is_terminal() {
                    let detail = reason.unwrap_or("cancelled by owner");
                    let by = request::CancelCause::Owner;
                    request::cancel_goal(pool, rt, &goal, goal.revision, by, detail, control)
                        .await
                        .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
                }
            }
        }
    }
    cancel(pool, item_id, reason).await
}

/// Returns why automatic backlog start is currently blocked, or `None` when it may start.
pub async fn start_block_reason(pool: &SqlitePool) -> Result<Option<String>, SupervisorError> {
    if owner_commands::is_stopped(pool)
        .await
        .map_err(storage_error)?
    {
        return Ok(Some(crate::locale::text(
            "모두 멈춘 상태입니다.",
            "Everything is stopped.",
        )));
    }
    let cfg = settings(pool).await?;
    if cfg.paused {
        return Ok(Some(crate::locale::text(
            "백로그 자동 시작이 일시정지되어 있습니다.",
            "Backlog automatic start is paused.",
        )));
    }
    if let Some(day_limit) = usage_limits::limit(pool, Scope::Day)
        .await
        .map_err(storage_error)?
    {
        let used = usage_limits::today(pool, Utc::now())
            .await
            .map_err(storage_error)?;
        if used.total() >= day_limit {
            return Ok(Some(crate::locale::text(
                "일일 토큰 한도에 도달했습니다.",
                "Daily token limit reached.",
            )));
        }
    }
    let open = count_open_started_goals(pool).await?;
    if open >= cfg.max_open {
        return Ok(Some(crate::locale::text(
            &format!("동시 실행 한도({}개)에 도달했습니다.", cfg.max_open),
            &format!("Open backlog goal limit ({}) reached.", cfg.max_open),
        )));
    }
    Ok(None)
}

pub async fn next(pool: &SqlitePool) -> Result<Option<BacklogItem>, SupervisorError> {
    let query = format!(
        "SELECT {SELECT_COLUMNS} FROM supervisor_backlog
         WHERE state = 'queued'
         ORDER BY priority ASC, created_at ASC, item_id ASC
         LIMIT 1"
    );
    let row = sqlx::query_as::<_, BacklogRow>(&query)
        .fetch_optional(pool)
        .await?;
    row.map(decode_row).transpose()
}

/// Atomically claims a `queued` item by raising `start_no` and setting `state = 'started'`
/// in one conditional write, so two concurrent claims of the same item cannot both succeed.
pub async fn claim(
    pool: &SqlitePool,
    item_id: &str,
) -> Result<Option<BacklogItem>, SupervisorError> {
    let now = now_rfc3339();
    let mut tx = pool.begin_write().await?;
    let result = sqlx::query(
        "UPDATE supervisor_backlog
         SET state = 'started', start_no = start_no + 1, goal_id = NULL, reason = NULL,
             updated_at = ?
         WHERE item_id = ? AND state = 'queued'",
    )
    .bind(&now)
    .bind(item_id)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        return Ok(None);
    }
    let query = format!("SELECT {SELECT_COLUMNS} FROM supervisor_backlog WHERE item_id = ?");
    let row = sqlx::query_as::<_, BacklogRow>(&query)
        .bind(item_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(decode_row(row)?))
}

pub async fn set_goal_id(
    pool: &SqlitePool,
    item_id: &str,
    goal_id: &str,
) -> Result<bool, SupervisorError> {
    let now = now_rfc3339();
    let result = sqlx::query(
        "UPDATE supervisor_backlog
         SET goal_id = ?, updated_at = ?
         WHERE item_id = ? AND state = 'started'",
    )
    .bind(goal_id)
    .bind(&now)
    .bind(item_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Whether a started item or a repairing delivery is waiting on `goal_id`, and so will answer for
/// its failure itself.
pub async fn waits_on(pool: &SqlitePool, goal_id: &str) -> Result<bool, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_backlog
          WHERE goal_id = ?1 AND state = 'started')
          OR EXISTS(SELECT 1 FROM supervisor_deliveries
          WHERE repair_goal_id = ?1 AND state = 'repairing')",
    )
    .bind(goal_id)
    .fetch_one(pool)
    .await?)
}

pub async fn fail_unadmitted(
    pool: &SqlitePool,
    item_id: &str,
    reason: &str,
) -> Result<bool, SupervisorError> {
    let reason = plain_reason(reason);
    let now = now_rfc3339();
    let mut tx = pool.begin_write().await?;
    let attempts: Option<i64> = sqlx::query_scalar(
        "SELECT attempts FROM supervisor_backlog
         WHERE item_id = ? AND state = 'started' AND goal_id IS NULL",
    )
    .bind(item_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(attempts) = attempts else {
        return Ok(false);
    };
    let (next_attempts, next_state) = after_failure(attempts);
    sqlx::query(
        "UPDATE supervisor_backlog
         SET state = ?, attempts = ?, reason = ?, updated_at = ?
         WHERE item_id = ?",
    )
    .bind(next_state.as_str())
    .bind(next_attempts)
    .bind(&reason)
    .bind(&now)
    .bind(item_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Keeps why a started item's goal failed, before that goal is cancelled.
pub async fn note_failure(
    pool: &SqlitePool,
    item_id: &str,
    reason: &str,
) -> Result<(), SupervisorError> {
    sqlx::query(
        "UPDATE supervisor_backlog SET reason = ?, updated_at = ?
         WHERE item_id = ? AND state = 'started'",
    )
    .bind(plain_reason(reason))
    .bind(now_rfc3339())
    .bind(item_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn settle_from_goal(
    pool: &SqlitePool,
    goal_id: &str,
    end_state: GoalEndState,
) -> Result<bool, SupervisorError> {
    let now = now_rfc3339();
    let mut tx = pool.begin_write().await?;
    let row: Option<(String, i64, Option<String>)> = sqlx::query_as(
        "SELECT item_id, attempts, reason FROM supervisor_backlog
         WHERE goal_id = ? AND state = 'started'",
    )
    .bind(goal_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((item_id, attempts, existing_reason)) = row else {
        return Ok(false);
    };

    match end_state {
        GoalEndState::Completed { delivery, reason } => match delivery {
            None | Some(goal_delivery::State::Delivered) => {
                sqlx::query(
                    "UPDATE supervisor_backlog
                     SET state = 'done', reason = NULL, updated_at = ?
                     WHERE item_id = ?",
                )
                .bind(&now)
                .bind(&item_id)
                .execute(&mut *tx)
                .await?;
            }
            Some(goal_delivery::State::Declined | goal_delivery::State::NeedsOwner) => {
                let reason = reason.as_deref().map(plain_reason);
                if existing_reason == reason {
                    return Ok(false);
                }
                sqlx::query(
                    "UPDATE supervisor_backlog
                     SET reason = ?, updated_at = ?
                     WHERE item_id = ?",
                )
                .bind(reason)
                .bind(&now)
                .bind(&item_id)
                .execute(&mut *tx)
                .await?;
            }
            Some(_) => return Ok(false),
        },
        GoalEndState::Cancelled { reason } => {
            let reason = reason.as_deref().map(plain_reason);
            sqlx::query(
                "UPDATE supervisor_backlog
                 SET state = 'cancelled', reason = ?, updated_at = ?
                 WHERE item_id = ?",
            )
            .bind(reason)
            .bind(&now)
            .bind(&item_id)
            .execute(&mut *tx)
            .await?;
        }
        GoalEndState::Failed { reason } => {
            let reason = plain_reason(&reason);
            let (next_attempts, next_state) = after_failure(attempts);
            sqlx::query(
                "UPDATE supervisor_backlog
                 SET state = ?, attempts = ?, goal_id = NULL, reason = ?, updated_at = ?
                 WHERE item_id = ?",
            )
            .bind(next_state.as_str())
            .bind(next_attempts)
            .bind(&reason)
            .bind(&now)
            .bind(&item_id)
            .execute(&mut *tx)
            .await?;
        }
    }

    tx.commit().await?;
    Ok(true)
}

pub async fn list_started(pool: &SqlitePool) -> Result<Vec<BacklogItem>, SupervisorError> {
    let query = format!(
        "SELECT {SELECT_COLUMNS} FROM supervisor_backlog
         WHERE state = 'started'
         ORDER BY priority ASC, created_at ASC, item_id ASC"
    );
    let rows = sqlx::query_as::<_, BacklogRow>(&query)
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(decode_row).collect()
}

pub async fn count_open_started_goals(pool: &SqlitePool) -> Result<i64, SupervisorError> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_backlog b
         JOIN supervisor_goals g ON g.goal_id = b.goal_id
         WHERE b.state = 'started'
           AND g.run_state NOT IN ('completed', 'cancelled', 'awaiting_owner')",
    )
    .fetch_one(pool)
    .await?;
    Ok(count)
}

pub async fn settings(pool: &SqlitePool) -> Result<BacklogSettings, SupervisorError> {
    let row: Option<(i64, i64)> =
        sqlx::query_as("SELECT max_open, paused FROM supervisor_backlog_settings WHERE id = 1")
            .fetch_optional(pool)
            .await?;
    Ok(match row {
        Some((max_open, paused)) => BacklogSettings {
            max_open,
            paused: paused != 0,
        },
        None => BacklogSettings::default(),
    })
}

pub async fn set_paused(pool: &SqlitePool, paused: bool) -> Result<(), SupervisorError> {
    sqlx::query(
        "INSERT INTO supervisor_backlog_settings(id, paused) VALUES(1, ?)
         ON CONFLICT(id) DO UPDATE SET paused = excluded.paused",
    )
    .bind(i64::from(paused))
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_max_open(pool: &SqlitePool, max_open: i64) -> Result<(), SupervisorError> {
    if max_open <= 0 {
        return Err(SupervisorError::Invalid(
            "backlog max_open must be greater than 0".into(),
        ));
    }
    sqlx::query(
        "INSERT INTO supervisor_backlog_settings(id, max_open) VALUES(1, ?)
         ON CONFLICT(id) DO UPDATE SET max_open = excluded.max_open",
    )
    .bind(max_open)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goals::contract::RequirementSpec;

    fn sample_work(title: &str) -> SubmitWork {
        SubmitWork {
            project_id: Some("proj-1".into()),
            host_id: None,
            kind: None,
            title: title.into(),
            instruction: "Implement the requested change.".into(),
            requirements: vec![RequirementSpec {
                id: "R1".into(),
                text: "Unit tests pass".into(),
                verifier: "cargo test".into(),
            }],
            cwd: None,
            operations: Vec::new(),
            turn_limit: None,
        }
    }

    #[tokio::test]
    async fn next_orders_by_priority_then_created_at_then_item_id() {
        let pool = crate::storage::memory().await.unwrap();
        let a = add(&pool, &sample_work("p2"), 2, None).await.unwrap();
        let b = add(&pool, &sample_work("p0-older"), 0, None).await.unwrap();
        let c = add(&pool, &sample_work("p0-newer"), 0, None).await.unwrap();

        sqlx::query(
            "UPDATE supervisor_backlog SET created_at = '2026-12-26T00:00:01Z' WHERE item_id = ?",
        )
        .bind(&b.item_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE supervisor_backlog SET created_at = '2026-12-26T00:00:02Z' WHERE item_id = ?",
        )
        .bind(&c.item_id)
        .execute(&pool)
        .await
        .unwrap();

        let ordered = list(&pool, false).await.unwrap();
        let ids: Vec<&str> = ordered.iter().map(|item| item.item_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![b.item_id.as_str(), c.item_id.as_str(), a.item_id.as_str()]
        );
        assert_eq!(next(&pool).await.unwrap().unwrap().item_id, b.item_id);
    }

    #[tokio::test]
    async fn replayed_add_returns_same_item_and_leaves_one_row() {
        let pool = crate::storage::memory().await.unwrap();
        let first = add(&pool, &sample_work("first"), 1, Some("msg-1"))
            .await
            .unwrap();
        let second = add(&pool, &sample_work("first"), 1, Some("msg-1"))
            .await
            .unwrap();
        assert_eq!(first.item_id, second.item_id);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_backlog")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn invalid_work_is_refused_with_admission_reason() {
        let pool = crate::storage::memory().await.unwrap();
        let mut work = sample_work("bad");
        work.requirements.clear();
        let err = add(&pool, &work, 1, None).await.unwrap_err();
        assert!(matches!(err, SupervisorError::Goal(_)));
    }

    #[tokio::test]
    async fn claim_is_conditional_and_answer_resets_attempts_not_start_no() {
        let pool = crate::storage::memory().await.unwrap();
        let item = add(&pool, &sample_work("task"), 0, None).await.unwrap();

        let claimed = claim(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(claimed.state, State::Started);
        assert_eq!(claimed.start_no, 1);
        assert!(claim(&pool, &item.item_id).await.unwrap().is_none());

        assert!(set_goal_id(&pool, &item.item_id, "goal-1").await.unwrap());
        assert!(settle_from_goal(
            &pool,
            "goal-1",
            GoalEndState::Failed {
                reason: "first failure".into()
            }
        )
        .await
        .unwrap());
        let after_first_fail = get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(after_first_fail.state, State::Queued);
        assert_eq!(after_first_fail.attempts, 1);
        assert_eq!(after_first_fail.start_no, 1);

        let claimed_again = claim(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(claimed_again.start_no, 2);
        assert!(set_goal_id(&pool, &item.item_id, "goal-2").await.unwrap());
        assert!(settle_from_goal(
            &pool,
            "goal-2",
            GoalEndState::Failed {
                reason: "second failure".into()
            }
        )
        .await
        .unwrap());
        let after_second_fail = get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(after_second_fail.state, State::Question);
        assert_eq!(after_second_fail.attempts, 2);
        assert_eq!(after_second_fail.start_no, 2);

        assert!(answer(&pool, &item.item_id, Some("fixed")).await.unwrap());
        let after_answer = get(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(after_answer.state, State::Queued);
        assert_eq!(after_answer.attempts, 0);
        assert_eq!(after_answer.start_no, 2);

        let claimed_third = claim(&pool, &item.item_id).await.unwrap().unwrap();
        assert_eq!(claimed_third.start_no, 3);
    }

    #[tokio::test]
    async fn settings_default_when_missing_and_persist_updates() {
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(
            settings(&pool).await.unwrap(),
            BacklogSettings {
                max_open: 2,
                paused: false
            }
        );
        set_paused(&pool, true).await.unwrap();
        set_max_open(&pool, 4).await.unwrap();
        assert_eq!(
            settings(&pool).await.unwrap(),
            BacklogSettings {
                max_open: 4,
                paused: true
            }
        );
    }
}
