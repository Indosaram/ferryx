//! Per-project delivery mode and commit-bound delivery records for finished supervisor goals.

use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

use crate::error::{HubError, Result};
use crate::storage::now_rfc3339;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Local,
    LocalPush,
    Pr,
}

impl Mode {
    pub const ALL: [Self; 3] = [Self::Local, Self::LocalPush, Self::Pr];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::LocalPush => "local_push",
            Self::Pr => "pr",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.as_str() == value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Pending,
    Asking,
    Syncing,
    Checking,
    Reviewing,
    Landing,
    WaitingCi,
    Repairing,
    NeedsOwner,
    Delivered,
    Declined,
}

impl State {
    pub const ALL: [Self; 11] = [
        Self::Pending,
        Self::Asking,
        Self::Syncing,
        Self::Checking,
        Self::Reviewing,
        Self::Landing,
        Self::WaitingCi,
        Self::Repairing,
        Self::NeedsOwner,
        Self::Delivered,
        Self::Declined,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Asking => "asking",
            Self::Syncing => "syncing",
            Self::Checking => "checking",
            Self::Reviewing => "reviewing",
            Self::Landing => "landing",
            Self::WaitingCi => "waiting_ci",
            Self::Repairing => "repairing",
            Self::NeedsOwner => "needs_owner",
            Self::Delivered => "delivered",
            Self::Declined => "declined",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == value)
    }

    pub fn is_open(self) -> bool {
        !matches!(self, Self::Delivered | Self::Declined)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Approval {
    Open,
    Merge,
}

impl Approval {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Merge => "merge",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [Self::Open, Self::Merge]
            .into_iter()
            .find(|approval| approval.as_str() == value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryModeRule {
    pub project_id: String,
    pub mode: Mode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryRecord {
    pub goal_id: String,
    pub mode: Mode,
    pub state: State,
    pub head: Option<String>,
    pub checked_head: Option<String>,
    pub target: Option<String>,
    pub merged_commit: Option<String>,
    pub pr_url: Option<String>,
    pub approval: Option<Approval>,
    pub repairs: i64,
    pub review_round: i64,
    pub moved_count: i64,
    pub transient_errors: i64,
    pub next_retry_at: Option<String>,
    pub last_pushed_at: Option<String>,
    pub ci_wait_started_at: Option<String>,
    pub repair_body: Option<String>,
    pub repair_goal_id: Option<String>,
    pub reason_code: Option<String>,
    pub reason: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(sqlx::FromRow)]
struct DeliveryRow {
    goal_id: String,
    mode: String,
    state: String,
    head: Option<String>,
    checked_head: Option<String>,
    target: Option<String>,
    merged_commit: Option<String>,
    pr_url: Option<String>,
    approval: Option<String>,
    repairs: i64,
    review_round: i64,
    moved_count: i64,
    transient_errors: i64,
    next_retry_at: Option<String>,
    last_pushed_at: Option<String>,
    ci_wait_started_at: Option<String>,
    repair_body: Option<String>,
    repair_goal_id: Option<String>,
    reason_code: Option<String>,
    reason: Option<String>,
    created_at: String,
    updated_at: String,
}

const DELIVERY_COLUMNS: &str = "goal_id, mode, state, head, checked_head, target, \
     merged_commit, pr_url, approval, repairs, review_round, moved_count, transient_errors, \
     next_retry_at, last_pushed_at, ci_wait_started_at, repair_body, repair_goal_id, \
     reason_code, reason, created_at, updated_at";

fn decode_delivery_row(row: DeliveryRow) -> Result<DeliveryRecord> {
    let mode = Mode::parse(&row.mode)
        .ok_or_else(|| HubError::message(format!("unknown delivery mode: {}", row.mode)))?;
    let state = State::parse(&row.state)
        .ok_or_else(|| HubError::message(format!("unknown delivery state: {}", row.state)))?;
    let approval = row
        .approval
        .map(|value| {
            Approval::parse(&value)
                .ok_or_else(|| HubError::message(format!("unknown delivery approval: {value}")))
        })
        .transpose()?;
    Ok(DeliveryRecord {
        goal_id: row.goal_id,
        mode,
        state,
        head: row.head,
        checked_head: row.checked_head,
        target: row.target,
        merged_commit: row.merged_commit,
        pr_url: row.pr_url,
        approval,
        repairs: row.repairs,
        review_round: row.review_round,
        moved_count: row.moved_count,
        transient_errors: row.transient_errors,
        next_retry_at: row.next_retry_at,
        last_pushed_at: row.last_pushed_at,
        ci_wait_started_at: row.ci_wait_started_at,
        repair_body: row.repair_body,
        repair_goal_id: row.repair_goal_id,
        reason_code: row.reason_code,
        reason: row.reason,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

pub async fn mode_for(pool: &SqlitePool, project_id: &str) -> Result<Mode> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT mode FROM supervisor_delivery_modes
          WHERE project_id IN (?, '')
          ORDER BY project_id = '' LIMIT 1",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?;
    found
        .map(|value| {
            Mode::parse(&value)
                .ok_or_else(|| HubError::message(format!("unknown delivery mode: {value}")))
        })
        .transpose()
        .map(|opt| opt.unwrap_or(Mode::Local))
}

pub async fn list_modes(pool: &SqlitePool) -> Result<Vec<DeliveryModeRule>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT project_id, mode FROM supervisor_delivery_modes
          ORDER BY project_id",
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(project_id, mode)| {
            Mode::parse(&mode)
                .map(|mode| DeliveryModeRule { project_id, mode })
                .ok_or_else(|| HubError::message(format!("unknown delivery mode: {mode}")))
        })
        .collect()
}

pub(crate) async fn set_mode(pool: &SqlitePool, project_id: &str, mode: Mode) -> Result<()> {
    sqlx::query(
        "INSERT INTO supervisor_delivery_modes(project_id, mode, updated_at)
         VALUES(?, ?, ?)
         ON CONFLICT(project_id)
         DO UPDATE SET mode = excluded.mode, updated_at = excluded.updated_at",
    )
    .bind(project_id)
    .bind(mode.as_str())
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn remove_mode(pool: &SqlitePool, project_id: &str) -> Result<bool> {
    let removed = sqlx::query("DELETE FROM supervisor_delivery_modes WHERE project_id = ?")
        .bind(project_id)
        .execute(pool)
        .await?;
    Ok(removed.rows_affected() > 0)
}

/// A delivery that waits, without the completion that stores one.
#[cfg(any(test, feature = "test-support"))]
pub async fn insert_delivery_in(
    conn: &mut SqliteConnection,
    goal_id: &str,
    mode: Mode,
    head: &str,
) -> Result<()> {
    let now = now_rfc3339();
    sqlx::query(
        "INSERT INTO supervisor_deliveries(
             goal_id, mode, state, head, created_at, updated_at
         ) VALUES(?, ?, 'pending', ?, ?, ?)
         ON CONFLICT(goal_id) DO NOTHING",
    )
    .bind(goal_id)
    .bind(mode.as_str())
    .bind(head)
    .bind(&now)
    .bind(&now)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn get_delivery(pool: &SqlitePool, goal_id: &str) -> Result<Option<DeliveryRecord>> {
    let sql = format!("SELECT {DELIVERY_COLUMNS} FROM supervisor_deliveries WHERE goal_id = ?");
    let row: Option<DeliveryRow> = sqlx::query_as(&sql)
        .bind(goal_id)
        .fetch_optional(pool)
        .await?;
    row.map(decode_delivery_row).transpose()
}

/// Moves a row only from `expected`, with the reason code and text of the new state. A move
/// also ends the row's retry schedule.
pub async fn compare_and_set_state(
    pool: &SqlitePool,
    goal_id: &str,
    expected: State,
    next: State,
    why: Option<(&str, &str)>,
) -> Result<bool> {
    let res = sqlx::query(
        "UPDATE supervisor_deliveries
            SET state = ?, reason_code = ?, reason = ?, transient_errors = 0,
                next_retry_at = NULL, updated_at = ?
          WHERE goal_id = ? AND state = ?",
    )
    .bind(next.as_str())
    .bind(why.map(|(code, _)| code))
    .bind(why.map(|(_, reason)| reason))
    .bind(now_rfc3339())
    .bind(goal_id)
    .bind(expected.as_str())
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn list_open_deliveries(pool: &SqlitePool) -> Result<Vec<DeliveryRecord>> {
    let sql = format!(
        "SELECT {DELIVERY_COLUMNS} FROM supervisor_deliveries
          WHERE state NOT IN ('delivered', 'declined')
          ORDER BY created_at ASC, goal_id ASC"
    );
    let rows: Vec<DeliveryRow> = sqlx::query_as(&sql).fetch_all(pool).await?;
    rows.into_iter().map(decode_delivery_row).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A finished goal, admitted and ended through the store.
    async fn insert_goal(pool: &SqlitePool) -> String {
        let identity = crate::supervisor::ensure_identity(pool, "owner-1")
            .await
            .unwrap();
        let project = crate::supervisor::create_project(
            pool,
            &identity.supervisor_id,
            "proj",
            "github.com/example/proj",
        )
        .await
        .unwrap();
        crate::supervisor::bind_project_host(pool, &project.project_id, "local", "/tmp/wt/.git")
            .await
            .unwrap();
        let request = crate::supervisor::AdmitRequest {
            supervisor_id: identity.supervisor_id,
            owner_principal: "owner-1".into(),
            source_adapter: crate::supervisor::ChannelProvider::CLI,
            source_message_id: uuid::Uuid::new_v4().to_string(),
            body: "seed".into(),
            project_id: project.project_id,
            channel_binding_id: None,
            target: crate::supervisor::ExecutionTarget {
                kind: crate::supervisor::ExecutionKind::Pty,
                host_id: "local".into(),
            },
            title: "title".into(),
            cwd: "/tmp/wt".into(),
            instruction: "do it".into(),
            requirements: vec![crate::goals::contract::RequirementSpec {
                id: "r1".into(),
                text: "it works".into(),
                verifier: "owner".into(),
            }],
            mode: crate::goals::types::GoalMode::Full,
            turn_limit: 2,
            operation_grant: Vec::new(),
        };
        let goal_id = crate::supervisor::admit_request_with(
            pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            &request,
            &crate::supervisor::AdmitTerms::default(),
        )
        .await
        .unwrap()
        .receipt
        .goal_id;
        ferryx_hub_work::testkit::put(pool, &goal_id, ferryx_hub_work::Phase::Done, &[])
            .await
            .unwrap();
        goal_id
    }

    #[tokio::test]
    async fn delivery_mode_lookup_prefers_project_over_default_and_defaults_to_local() {
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(mode_for(&pool, "proj-a").await.unwrap(), Mode::Local);

        set_mode(&pool, "", Mode::LocalPush).await.unwrap();
        assert_eq!(mode_for(&pool, "proj-a").await.unwrap(), Mode::LocalPush);

        set_mode(&pool, "proj-a", Mode::Pr).await.unwrap();
        assert_eq!(mode_for(&pool, "proj-a").await.unwrap(), Mode::Pr);
        assert_eq!(mode_for(&pool, "proj-b").await.unwrap(), Mode::LocalPush);

        assert!(remove_mode(&pool, "proj-a").await.unwrap());
        assert_eq!(mode_for(&pool, "proj-a").await.unwrap(), Mode::LocalPush);
        assert!(!remove_mode(&pool, "proj-a").await.unwrap());
    }

    #[tokio::test]
    async fn unknown_delivery_mode_is_refused_by_check_constraint() {
        let pool = crate::storage::memory().await.unwrap();
        let err = sqlx::query(
            "INSERT INTO supervisor_delivery_modes(project_id, mode, updated_at)
             VALUES('proj-a', 'invalid_mode', ?)",
        )
        .bind(now_rfc3339())
        .execute(&pool)
        .await
        .unwrap_err();
        assert!(err.to_string().contains("CHECK"));
    }

    #[tokio::test]
    async fn delivery_insert_cas_and_open_list() {
        let pool = crate::storage::memory().await.unwrap();
        let goal_id = insert_goal(&pool).await;

        let mut conn = pool.acquire().await.unwrap();
        insert_delivery_in(&mut conn, &goal_id, Mode::Local, "abc123")
            .await
            .unwrap();
        drop(conn);

        let open = list_open_deliveries(&pool).await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].goal_id, goal_id);
        assert_eq!(open[0].state, State::Pending);

        assert!(
            !compare_and_set_state(&pool, &goal_id, State::Syncing, State::Checking, None)
                .await
                .unwrap()
        );
        assert_eq!(
            get_delivery(&pool, &goal_id).await.unwrap().unwrap().state,
            State::Pending
        );

        assert!(
            compare_and_set_state(&pool, &goal_id, State::Pending, State::Delivered, None)
                .await
                .unwrap()
        );
        assert!(list_open_deliveries(&pool).await.unwrap().is_empty());
    }
}
