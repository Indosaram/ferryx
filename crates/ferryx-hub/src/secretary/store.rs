//! Durable owner jobs (`secretary_jobs`, migration 0081) and the occurrences the timer handled.
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::SqlitePool;

use super::tools::{stamp, unstamp, JobKind, NewJob};
use crate::error::Result;
use crate::storage::WriteTx;

/// States in which the timer still looks at a job.
pub const LIVE_STATES: [&str; 2] = ["active", "pending_approval"];

/// Where the owner asked: every delivery of the job goes back there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// The owner principal of the turn (`slack:T1:U1`, the installation owner for the app).
    pub principal: String,
    /// The adapter of the turn (`slack`, `telegram`, `discord`, `desktop`, `phone`, ...).
    pub adapter: String,
    pub message_id: String,
    /// The channel binding of a chat turn; `None` for the app.
    pub binding_id: Option<String>,
}

impl Origin {
    pub fn of_actor(actor: &crate::supervisor::admission::ActorContext) -> Self {
        Self {
            principal: actor.principal.clone(),
            adapter: actor.source_adapter.as_str().to_owned(),
            message_id: actor.source_message_id.clone(),
            binding_id: actor.channel_binding_id.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct JobRow {
    pub job_id: String,
    pub kind: String,
    pub owner_principal: String,
    pub origin_adapter: String,
    pub origin_message_id: String,
    pub origin_binding_id: Option<String>,
    pub title: String,
    pub spec_json: String,
    pub state: String,
    pub next_at: Option<String>,
    pub fired_count: i64,
    pub last_fired_at: Option<String>,
    pub last_note: Option<String>,
    pub watch_state: Option<String>,
    pub consecutive_errors: i64,
    pub created_at: String,
    pub updated_at: String,
}

impl JobRow {
    pub fn kind(&self) -> Option<JobKind> {
        JobKind::parse(&self.kind)
    }

    pub fn spec(&self) -> Value {
        serde_json::from_str(&self.spec_json).unwrap_or(Value::Null)
    }

    pub fn origin(&self) -> Origin {
        Origin {
            principal: self.owner_principal.clone(),
            adapter: self.origin_adapter.clone(),
            message_id: self.origin_message_id.clone(),
            binding_id: self.origin_binding_id.clone(),
        }
    }

    pub fn next_at(&self) -> Option<DateTime<Utc>> {
        self.next_at.as_deref().and_then(unstamp)
    }

    pub fn is_live(&self) -> bool {
        LIVE_STATES.contains(&self.state.as_str())
    }
}

const COLUMNS: &str = "job_id, kind, owner_principal, origin_adapter, origin_message_id, \
    origin_binding_id, title, spec_json, state, next_at, fired_count, last_fired_at, last_note, \
    watch_state, consecutive_errors, created_at, updated_at";

/// Stores `job` for `origin`. A replay of the same request finds the job it stored and returns
/// it with `false`.
pub async fn insert(
    pool: &SqlitePool,
    job: &NewJob,
    origin: &Origin,
    now: DateTime<Utc>,
) -> Result<(JobRow, bool)> {
    let stamp_now = stamp(now);
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO secretary_jobs(job_id, kind, owner_principal, origin_adapter,
                origin_message_id, origin_binding_id, title, spec_json, state, next_at,
                created_at, updated_at)
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
    )
    .bind(&job.job_id)
    .bind(job.kind.as_str())
    .bind(&origin.principal)
    .bind(&origin.adapter)
    .bind(&origin.message_id)
    .bind(&origin.binding_id)
    .bind(&job.title)
    .bind(job.spec.to_string())
    .bind(job.state)
    .bind(stamp(job.next_at))
    .bind(&stamp_now)
    .bind(&stamp_now)
    .execute(pool)
    .await?
    .rows_affected();
    let row = get(pool, &job.job_id)
        .await?
        .ok_or_else(|| crate::error::HubError::message("the stored job vanished"))?;
    Ok((row, inserted == 1))
}

pub async fn get(pool: &SqlitePool, job_id: &str) -> Result<Option<JobRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM secretary_jobs WHERE job_id = ?"
    ))
    .bind(job_id)
    .fetch_optional(pool)
    .await?)
}

/// The owner's jobs, newest first: the live ones, and the finished ones when asked.
pub async fn list(
    pool: &SqlitePool,
    principal: &str,
    include_finished: bool,
) -> Result<Vec<JobRow>> {
    let sql = if include_finished {
        format!("SELECT {COLUMNS} FROM secretary_jobs WHERE owner_principal = ? ORDER BY created_at DESC LIMIT 50")
    } else {
        format!(
            "SELECT {COLUMNS} FROM secretary_jobs WHERE owner_principal = ?
               AND state IN ('active','pending_approval') ORDER BY created_at DESC LIMIT 50"
        )
    };
    Ok(sqlx::query_as(&sql).bind(principal).fetch_all(pool).await?)
}

/// Every owner's jobs, newest first (the local `ferryx-cli secretary jobs`).
pub async fn list_all(pool: &SqlitePool, include_finished: bool) -> Result<Vec<JobRow>> {
    let filter = if include_finished {
        ""
    } else {
        "WHERE state IN ('active','pending_approval')"
    };
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM secretary_jobs {filter} ORDER BY created_at DESC LIMIT 100"
    ))
    .fetch_all(pool)
    .await?)
}

/// Live jobs due at `now`, oldest due first.
pub async fn due(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Vec<JobRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM secretary_jobs
          WHERE state IN ('active','pending_approval') AND next_at IS NOT NULL AND next_at <= ?
          ORDER BY next_at LIMIT 100"
    ))
    .bind(stamp(now))
    .fetch_all(pool)
    .await?)
}

/// The earliest `next_at` of a live job.
pub async fn next_due(pool: &SqlitePool) -> Result<Option<DateTime<Utc>>> {
    let next: Option<String> = sqlx::query_scalar(
        "SELECT MIN(next_at) FROM secretary_jobs WHERE state IN ('active','pending_approval')",
    )
    .fetch_one(pool)
    .await?;
    Ok(next.as_deref().and_then(unstamp))
}

/// Moves a live job of `principal` to `state`. False when it is not that owner's or not live.
pub async fn finish_owned(
    pool: &SqlitePool,
    job_id: &str,
    principal: &str,
    state: &str,
    note: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let changed = sqlx::query(
        "UPDATE secretary_jobs SET state = ?, next_at = NULL, last_note = COALESCE(?, last_note),
                updated_at = ?
          WHERE job_id = ? AND owner_principal = ? AND state IN ('active','pending_approval')",
    )
    .bind(state)
    .bind(note)
    .bind(stamp(now))
    .bind(job_id)
    .bind(principal)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(changed == 1)
}

/// How a timer pass leaves a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advance {
    pub state: String,
    pub next_at: Option<DateTime<Utc>>,
    pub fired: bool,
    pub note: Option<String>,
    pub watch_state: Option<String>,
    pub errors: i64,
}

/// Writes `advance` for `job`, only while the job is still in the state the timer read (a
/// cancel that landed meanwhile wins).
pub async fn advance(
    pool: &SqlitePool,
    job: &JobRow,
    advance: &Advance,
    now: DateTime<Utc>,
) -> Result<bool> {
    let changed = sqlx::query(
        "UPDATE secretary_jobs
            SET state = ?, next_at = ?, fired_count = fired_count + ?,
                last_fired_at = CASE WHEN ? THEN ? ELSE last_fired_at END,
                last_note = COALESCE(?, last_note), watch_state = ?, consecutive_errors = ?,
                updated_at = ?
          WHERE job_id = ? AND state = ?",
    )
    .bind(&advance.state)
    .bind(advance.next_at.map(stamp))
    .bind(i64::from(advance.fired))
    .bind(advance.fired)
    .bind(stamp(now))
    .bind(&advance.note)
    .bind(&advance.watch_state)
    .bind(advance.errors)
    .bind(stamp(now))
    .bind(&job.job_id)
    .bind(&job.state)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(changed == 1)
}

/// Whether occurrence `due_at` of `job_id` was handled already.
pub async fn occurrence_done(pool: &SqlitePool, job_id: &str, due_at: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM secretary_occurrences WHERE job_id = ? AND due_at = ?)",
    )
    .bind(job_id)
    .bind(due_at)
    .fetch_one(pool)
    .await?)
}

/// Claims occurrence `due_at` of `job_id` inside `conn`'s write. False when it was claimed
/// before: the caller must then not deliver it again.
pub async fn claim_in(
    conn: &mut sqlx::SqliteConnection,
    job_id: &str,
    due_at: &str,
    outcome: &str,
    note: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO secretary_occurrences(job_id, due_at, outcome, note, recorded_at)
         VALUES(?,?,?,?,?)",
    )
    .bind(job_id)
    .bind(due_at)
    .bind(outcome)
    .bind(note)
    .bind(stamp(now))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// [`claim_in`] in a write of its own.
pub async fn claim(
    pool: &SqlitePool,
    job_id: &str,
    due_at: &str,
    outcome: &str,
    note: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
    let claimed = claim_in(&mut tx, job_id, due_at, outcome, note, now).await?;
    tx.commit().await?;
    Ok(claimed)
}

/// The outcome recorded for occurrence `due_at` of `job_id`.
pub async fn occurrence_outcome(
    pool: &SqlitePool,
    job_id: &str,
    due_at: &str,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT outcome FROM secretary_occurrences WHERE job_id = ? AND due_at = ?",
    )
    .bind(job_id)
    .bind(due_at)
    .fetch_optional(pool)
    .await?)
}

pub async fn state_get(pool: &SqlitePool, key: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT value FROM secretary_state WHERE key = ?")
            .bind(key)
            .fetch_optional(pool)
            .await?,
    )
}

pub async fn state_set(
    pool: &SqlitePool,
    key: &str,
    value: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO secretary_state(key, value, updated_at) VALUES(?,?,?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
    )
    .bind(key)
    .bind(value)
    .bind(stamp(now))
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secretary::tools::{parse, plan};
    use serde_json::json;

    fn now() -> DateTime<Utc> {
        unstamp("2026-12-10T00:00:00Z").unwrap()
    }

    fn origin() -> Origin {
        Origin {
            principal: "slack:T1:U1".into(),
            adapter: "slack".into(),
            message_id: "C1/1.2".into(),
            binding_id: None,
        }
    }

    #[tokio::test]
    async fn a_replayed_job_is_stored_once_and_cancel_is_owner_scoped() {
        let pool = crate::storage::memory().await.unwrap();
        let call = parse("remind", json!({"text": "x", "inSeconds": 600})).unwrap();
        let job = plan(&call, "C1/1.2", now(), chrono_tz::Asia::Seoul)
            .unwrap()
            .unwrap();
        let (row, created) = insert(&pool, &job, &origin(), now()).await.unwrap();
        assert!(created);
        let (again, created) = insert(&pool, &job, &origin(), now()).await.unwrap();
        assert!(!created);
        assert_eq!(row, again);
        assert_eq!(next_due(&pool).await.unwrap(), Some(job.next_at));
        assert!(due(&pool, now()).await.unwrap().is_empty());
        assert_eq!(due(&pool, job.next_at).await.unwrap().len(), 1);
        assert!(
            !finish_owned(&pool, &job.job_id, "slack:T1:U2", "cancelled", None, now())
                .await
                .unwrap()
        );
        assert!(
            finish_owned(&pool, &job.job_id, "slack:T1:U1", "cancelled", None, now())
                .await
                .unwrap()
        );
        assert!(
            !finish_owned(&pool, &job.job_id, "slack:T1:U1", "cancelled", None, now())
                .await
                .unwrap()
        );
        assert_eq!(next_due(&pool).await.unwrap(), None);
        assert_eq!(list(&pool, "slack:T1:U1", false).await.unwrap().len(), 0);
        assert_eq!(list(&pool, "slack:T1:U1", true).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_occurrence_is_claimed_once() {
        let pool = crate::storage::memory().await.unwrap();
        assert!(claim(
            &pool,
            "rem-1",
            "2026-12-10T00:00:00.000Z",
            "delivered",
            None,
            now()
        )
        .await
        .unwrap());
        assert!(!claim(
            &pool,
            "rem-1",
            "2026-12-10T00:00:00.000Z",
            "failed",
            None,
            now()
        )
        .await
        .unwrap());
        assert_eq!(
            occurrence_outcome(&pool, "rem-1", "2026-12-10T00:00:00.000Z")
                .await
                .unwrap()
                .as_deref(),
            Some("delivered")
        );
        state_set(&pool, "k", "1", now()).await.unwrap();
        state_set(&pool, "k", "2", now()).await.unwrap();
        assert_eq!(state_get(&pool, "k").await.unwrap().as_deref(), Some("2"));
    }
}
