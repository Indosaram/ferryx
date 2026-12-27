//! Persisted supervisor action log (`supervisor_actions`, migration 0046).
//!
//! One row per incident: [`ActionLog::upsert_incident`] inserts the first event of an
//! `incident_key` and updates the same row in place afterwards.
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use sqlx::SqlitePool;

use super::panel_contract::{ActionEntry, ActionLog, SessionRef};
use crate::error::{HubError, Result};
use crate::storage::WriteTx;

/// [`ActionLog`] over the hub's SQLite pool.
#[derive(Clone)]
pub struct SqliteActionLog {
    pool: SqlitePool,
}

type Row = (
    i64,
    String,
    Option<String>,
    String,
    String,
    String,
    String,
    Option<String>,
    bool,
    i64,
    i64,
);

const COLUMNS: &str = "id, incident_key, session_ref, kind, summary, basis, evidence_json, \
                       undo_json, live, created_at, updated_at";

impl SqliteActionLog {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|error| HubError::message(error.to_string()))
}

fn from_json<T: DeserializeOwned>(text: &str) -> Result<T> {
    serde_json::from_str(text).map_err(|error| HubError::message(error.to_string()))
}

fn entry_of(row: Row) -> Result<ActionEntry> {
    let (
        id,
        incident_key,
        session_ref,
        kind,
        summary,
        basis,
        evidence,
        undo,
        live,
        created,
        updated,
    ) = row;
    Ok(ActionEntry {
        id,
        incident_key,
        session_ref: session_ref.as_deref().map(SessionRef::parse).transpose()?,
        kind: from_json(&to_json(&kind)?)?,
        summary,
        basis,
        evidence: from_json(&evidence)?,
        undo: undo.as_deref().map(from_json).transpose()?,
        live,
        created_at_ms: created,
        updated_at_ms: updated,
    })
}

fn kind_text(entry: &ActionEntry) -> Result<String> {
    from_json(&to_json(&entry.kind)?)
}

#[async_trait]
impl ActionLog for SqliteActionLog {
    async fn upsert_incident(&self, entry: ActionEntry) -> Result<ActionEntry> {
        let evidence = to_json(&entry.evidence)?;
        let undo = entry.undo.as_ref().map(to_json).transpose()?;
        let mut tx = self.pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO supervisor_actions(incident_key, session_ref, kind, summary, basis,
                 evidence_json, undo_json, live, created_at, updated_at)
             VALUES(?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT(incident_key) DO UPDATE SET
                 kind = excluded.kind, summary = excluded.summary, basis = excluded.basis,
                 evidence_json = excluded.evidence_json, undo_json = excluded.undo_json,
                 live = excluded.live, updated_at = excluded.updated_at",
        )
        .bind(&entry.incident_key)
        .bind(entry.session_ref.as_ref().map(SessionRef::as_str))
        .bind(kind_text(&entry)?)
        .bind(&entry.summary)
        .bind(&entry.basis)
        .bind(evidence)
        .bind(undo)
        .bind(entry.live)
        .bind(entry.created_at_ms)
        .bind(entry.updated_at_ms)
        .execute(&mut *tx)
        .await?;
        let row: Row = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_actions WHERE incident_key = ?"
        ))
        .bind(&entry.incident_key)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        entry_of(row)
    }

    async fn list_today(&self, since_ms: i64) -> Result<Vec<ActionEntry>> {
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_actions WHERE updated_at >= ?
             ORDER BY updated_at DESC, id DESC"
        ))
        .bind(since_ms)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(entry_of).collect()
    }

    async fn mark_undone(&self, id: i64, now_ms: i64) -> Result<()> {
        let done = sqlx::query(
            "UPDATE supervisor_actions SET undone_at = ?, undo_json = NULL, updated_at = ?
             WHERE id = ?",
        )
        .bind(now_ms)
        .bind(now_ms)
        .bind(id)
        .execute(&self.pool)
        .await?;
        if done.rows_affected() == 0 {
            return Err(HubError::message(format!("no supervisor action {id}")));
        }
        Ok(())
    }
}
