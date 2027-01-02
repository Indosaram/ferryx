//! The outbox of owner notices, and the clock of everything that is due.

use ferryx_hub_core::supervisor::SupervisorError;
use sqlx::{Row, SqliteConnection};

use super::codec::{self, uint};
use super::StoreError;
use crate::{limits, NoticeKind};

/// Why a notice counts as accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acceptance {
    /// The report gate took it, or the app transcript holds it.
    Told,
    /// The owner's own rule mutes it.
    Muted,
    /// A plan part finished; its parent reports once.
    SpokenByParent,
    /// The backlog waiting on the goal reports the failure.
    SpokenByBacklog,
    /// The hub retries the setup by itself and says so; the owner was asked at the first failure
    /// and is asked again after the last retry.
    SpokenByRetry,
    /// The block it was about is closed, so there is nothing left to say.
    Settled,
}

impl Acceptance {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Told => "told",
            Self::Muted => "muted",
            Self::SpokenByParent => "spoken_by_parent",
            Self::SpokenByBacklog => "spoken_by_backlog",
            Self::SpokenByRetry => "spoken_by_retry",
            Self::Settled => "settled",
        }
    }
}

/// What a stored notice is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subject {
    Work(NoticeKind),
    /// The cut-over stopped it; one message per conversation names all of them.
    StoppedAtUpgrade,
    /// One line its writer worded; the payload's `body` is sent as it is.
    Line,
}

/// Queues one worded line about a goal, once per `key`, inside the transaction of what it
/// tells of.
///
/// # Errors
/// Storage errors.
pub async fn tell_in(
    conn: &mut SqliteConnection,
    goal_id: &str,
    key: &str,
    body: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT OR IGNORE INTO work_outbox(notice_key, goal_id, goal_revision, kind, payload,
                created_at_ms, next_attempt_at_ms)
         SELECT ?1, goal_id, revision, 'line', json_object('body', ?3), ?4, ?4
           FROM supervisor_goals WHERE goal_id = ?2",
    )
    .bind(key)
    .bind(goal_id)
    .bind(body)
    .bind(now_ms)
    .execute(conn)
    .await?;
    Ok(())
}

/// A notice nobody took yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueNotice {
    pub key: String,
    pub goal_id: String,
    pub goal_revision: u64,
    pub subject: Subject,
    pub payload: serde_json::Value,
    pub created_at_ms: i64,
    pub attempts: u32,
}

/// The notices to hand over at `now_ms`, oldest first.
///
/// # Errors
/// Storage errors and unreadable rows.
pub async fn due_notices(
    conn: &mut SqliteConnection,
    now_ms: i64,
) -> Result<Vec<DueNotice>, StoreError> {
    let rows = sqlx::query(
        "SELECT notice_key, goal_id, goal_revision, kind, payload, created_at_ms, attempts
           FROM work_outbox
          WHERE accepted_at_ms IS NULL AND next_attempt_at_ms <= ?
          ORDER BY created_at_ms, notice_key",
    )
    .bind(now_ms)
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .map(|row| {
            let payload: &str = row.try_get("payload")?;
            Ok(DueNotice {
                key: row.try_get("notice_key")?,
                goal_id: row.try_get("goal_id")?,
                goal_revision: uint(row.try_get("goal_revision")?)?,
                subject: codec::subject(row.try_get("kind")?)?,
                payload: serde_json::from_str(payload).map_err(|error| {
                    SupervisorError::Storage(format!("unreadable notice payload: {error}"))
                })?,
                created_at_ms: row.try_get("created_at_ms")?,
                attempts: codec::count(row.try_get("attempts")?)?,
            })
        })
        .collect()
}

/// Marks a notice as taken, inside the transaction that stores its message. `false` when
/// somebody else already did: the caller then writes no message.
///
/// # Errors
/// Storage errors.
pub async fn accept_in(
    conn: &mut SqliteConnection,
    notice_key: &str,
    acceptance: Acceptance,
    now_ms: i64,
) -> Result<bool, StoreError> {
    let accepted = sqlx::query(
        "UPDATE work_outbox SET accepted_at_ms = ?, last_error = NULL,
                payload = json_set(payload, '$.accepted', ?)
          WHERE notice_key = ? AND accepted_at_ms IS NULL",
    )
    .bind(now_ms)
    .bind(acceptance.as_str())
    .bind(notice_key)
    .execute(conn)
    .await?;
    Ok(accepted.rows_affected() == 1)
}

/// Keeps a notice that could not be handed over for a later try. It is never dropped.
///
/// # Errors
/// Storage errors.
pub async fn notice_failed(
    conn: &mut SqliteConnection,
    notice: &DueNotice,
    error: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    let step = usize::try_from(notice.attempts).unwrap_or(usize::MAX);
    let delay = limits::NOTICE_RETRY_MS
        .get(step)
        .copied()
        .unwrap_or(limits::NOTICE_RETRY_LAST_MS);
    sqlx::query(
        "UPDATE work_outbox SET attempts = attempts + 1, next_attempt_at_ms = ?, last_error = ?
          WHERE notice_key = ? AND accepted_at_ms IS NULL",
    )
    .bind(now_ms.saturating_add(delay))
    .bind(error)
    .bind(&notice.key)
    .execute(conn)
    .await?;
    Ok(())
}

/// The earliest time after `now_ms` at which a limit, a window, a reminder, a phase deadline, a
/// spaced retry or a notice falls due. What is due already is listed by [`super::overdue`],
/// [`super::runnable`] and [`due_notices`].
///
/// # Errors
/// Storage errors.
pub async fn next_due(conn: &mut SqliteConnection, now_ms: i64) -> Result<Option<i64>, StoreError> {
    Ok(sqlx::query_scalar(
        "SELECT min(at) FROM (
           SELECT escalate_at_ms AS at FROM work_blocks WHERE closed_at_ms IS NULL
           UNION ALL
           SELECT coalesce((SELECT o.created_at_ms FROM work_outbox o
                             WHERE o.goal_id = b.goal_id
                               AND o.notice_key LIKE '%:' || b.block_id || ':late'),
                           CASE WHEN b.releaser = 'owner' AND b.kind <> 'owner_pause'
                                THEN b.opened_at_ms END) + ?1
             FROM work_blocks b WHERE b.closed_at_ms IS NULL
           UNION ALL
           SELECT phase_deadline_ms FROM supervisor_goals
            WHERE phase NOT IN ('done','cancelled')
           UNION ALL
           SELECT retry_not_before_ms FROM supervisor_goals WHERE phase = 'queued'
           UNION ALL
           SELECT next_attempt_at_ms FROM work_outbox WHERE accepted_at_ms IS NULL)
          WHERE at > ?2",
    )
    .bind(limits::effective_ms(limits::REMINDER_DELAY_MS))
    .bind(now_ms)
    .fetch_one(conn)
    .await?)
}
