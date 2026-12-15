//! Round-robin cursor and audit trail of automatic account routing (migration 0076).
//!
//! This module is the only reader and writer of `account_routing_state` and
//! `account_routing_events`. It stores no account profile: the daemon's
//! `agent-accounts.json` stays the one authority for accounts, and the hub only remembers where
//! the round robin stands and which automatic switches happened.
use serde::Serialize;
use sqlx::{Row, SqlitePool};

use crate::error::Result;
use crate::storage::WriteTx;

/// Reason recorded for a selection made by the weighted round robin.
pub const AUTOMATIC_ROUND_ROBIN_REASON: &str = "automatic_round_robin";

/// One recorded automatic selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRoutingEvent {
    pub id: i64,
    pub provider: String,
    pub lane_id: Option<String>,
    pub from_account_id: Option<String>,
    pub to_account_id: String,
    pub reason: String,
    pub created_at_ms: i64,
}

/// What to record for one automatic launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountSelection<'a> {
    pub provider: &'a str,
    pub lane_id: Option<&'a str>,
    pub from_account_id: Option<&'a str>,
    pub to_account_id: &'a str,
    pub reason: &'a str,
    pub next_cursor: u64,
}

fn to_db(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// The provider's round-robin cursor; 0 before its first automatic selection.
pub async fn read_cursor(pool: &SqlitePool, provider: &str) -> Result<u64> {
    let cursor: Option<i64> = sqlx::query_scalar(
        "SELECT round_robin_cursor FROM account_routing_state WHERE provider = ?1",
    )
    .bind(provider)
    .fetch_optional(pool)
    .await?;
    Ok(cursor.map_or(0, |cursor| u64::try_from(cursor).unwrap_or(0)))
}

/// Stores the next cursor and the audit row of one automatic selection in one transaction, so
/// the cursor never advances without its audit row (or the other way round).
pub async fn record_selection(
    pool: &SqlitePool,
    selection: AccountSelection<'_>,
    now_ms: i64,
) -> Result<i64> {
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "INSERT INTO account_routing_state (provider, round_robin_cursor, updated_at_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT(provider) DO UPDATE SET round_robin_cursor = excluded.round_robin_cursor, updated_at_ms = excluded.updated_at_ms",
    )
    .bind(selection.provider)
    .bind(to_db(selection.next_cursor))
    .bind(now_ms)
    .execute(&mut *tx)
    .await?;
    let id = sqlx::query(
        "INSERT INTO account_routing_events (provider, lane_id, from_account_id, to_account_id, reason, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(selection.provider)
    .bind(selection.lane_id)
    .bind(selection.from_account_id)
    .bind(selection.to_account_id)
    .bind(selection.reason)
    .bind(now_ms)
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    tx.commit().await?;
    Ok(id)
}

/// The provider's most recent automatic selections, newest first.
pub async fn recent_events(
    pool: &SqlitePool,
    provider: &str,
    limit: u32,
) -> Result<Vec<AccountRoutingEvent>> {
    let rows = sqlx::query(
        "SELECT id, provider, lane_id, from_account_id, to_account_id, reason, created_at_ms
         FROM account_routing_events WHERE provider = ?1 ORDER BY id DESC LIMIT ?2",
    )
    .bind(provider)
    .bind(i64::from(limit))
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(AccountRoutingEvent {
                id: row.try_get("id")?,
                provider: row.try_get("provider")?,
                lane_id: row.try_get("lane_id")?,
                from_account_id: row.try_get("from_account_id")?,
                to_account_id: row.try_get("to_account_id")?,
                reason: row.try_get("reason")?,
                created_at_ms: row.try_get("created_at_ms")?,
            })
        })
        .collect::<std::result::Result<Vec<_>, sqlx::Error>>()
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection<'a>(provider: &'a str, to: &'a str, next_cursor: u64) -> AccountSelection<'a> {
        AccountSelection {
            provider,
            lane_id: Some("lane-1"),
            from_account_id: None,
            to_account_id: to,
            reason: AUTOMATIC_ROUND_ROBIN_REASON,
            next_cursor,
        }
    }

    #[tokio::test]
    async fn the_cursor_starts_at_zero_and_advances_per_provider() {
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(read_cursor(&pool, "codex").await.unwrap(), 0);
        record_selection(&pool, selection("codex", "x1", 1), 10)
            .await
            .unwrap();
        record_selection(&pool, selection("codex", "x2", 2), 20)
            .await
            .unwrap();
        record_selection(&pool, selection("claude", "c1", 7), 30)
            .await
            .unwrap();
        assert_eq!(read_cursor(&pool, "codex").await.unwrap(), 2);
        assert_eq!(read_cursor(&pool, "claude").await.unwrap(), 7);
        let updated: i64 = sqlx::query_scalar(
            "SELECT updated_at_ms FROM account_routing_state WHERE provider = 'codex'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(updated, 20);
    }

    #[tokio::test]
    async fn every_selection_leaves_one_audit_row() {
        let pool = crate::storage::memory().await.unwrap();
        let first = record_selection(&pool, selection("codex", "x1", 1), 10)
            .await
            .unwrap();
        let second = record_selection(
            &pool,
            AccountSelection {
                lane_id: None,
                from_account_id: Some("x1"),
                ..selection("codex", "x2", 2)
            },
            20,
        )
        .await
        .unwrap();
        assert!(second > first);
        record_selection(&pool, selection("claude", "c1", 1), 30)
            .await
            .unwrap();

        let events = recent_events(&pool, "codex", 10).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].to_account_id, "x2");
        assert_eq!(events[0].from_account_id.as_deref(), Some("x1"));
        assert_eq!(events[0].lane_id, None);
        assert_eq!(events[1].to_account_id, "x1");
        assert_eq!(events[1].lane_id.as_deref(), Some("lane-1"));
        assert_eq!(events[1].reason, AUTOMATIC_ROUND_ROBIN_REASON);
        assert_eq!(recent_events(&pool, "codex", 1).await.unwrap().len(), 1);
        assert!(recent_events(&pool, "other", 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_cursor_beyond_sqlite_range_is_clamped() {
        let pool = crate::storage::memory().await.unwrap();
        record_selection(&pool, selection("codex", "x1", u64::MAX), 10)
            .await
            .unwrap();
        assert_eq!(read_cursor(&pool, "codex").await.unwrap(), i64::MAX as u64);
    }
}
