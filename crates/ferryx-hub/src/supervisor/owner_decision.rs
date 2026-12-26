//! The owner's last "stop everything" or "resume" as every computer of the bot keeps it. The newest
//! one wins wherever two databases or two computers meet: a checkpoint, a take-over, the link
//! between a standby and the holder. The row of `supervisor_stop`, which every start reads, only
//! follows it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use crate::error::Result;

/// One decision, or the default when the owner never said one here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerDecision {
    /// When it was said, and always later than the last decision known there, whatever its clock
    /// says ([`say`]). It alone orders decisions, so one said while out of reach of the others
    /// never beats a later one said elsewhere.
    pub said_at_ms: i64,
    pub stopped: bool,
    /// False for what a build without this record left behind: it has only its time, and a missing
    /// stop may be a resume or nothing at all.
    pub counted: bool,
}

impl OwnerDecision {
    /// Whether this one is newer than `other`. At the very same time a stop wins.
    pub fn supersedes(&self, other: &Self) -> bool {
        (self.said_at_ms, self.stopped) > (other.said_at_ms, other.stopped)
    }
}

/// What [`merge`] left in the database.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Merged {
    pub decision: OwnerDecision,
    /// The record changed.
    pub changed: bool,
    /// The bot stopped or resumed with it.
    pub moved: bool,
}

/// The decision in the database attached as `schema`.
pub(crate) async fn read(conn: &mut SqliteConnection, schema: &str) -> Result<OwnerDecision> {
    let row: Option<(i64, bool, bool)> = sqlx::query_as(&format!(
        "SELECT said_at_ms, stopped, counted FROM {schema}.supervisor_stop_decision"
    ))
    .fetch_optional(conn)
    .await?;
    let (said_at_ms, stopped, counted) = row.unwrap_or_default();
    Ok(OwnerDecision {
        said_at_ms,
        stopped,
        counted,
    })
}

/// What the database attached as `other`, of a build without the record, tells of the stop.
pub(crate) async fn read_uncounted_other(conn: &mut SqliteConnection) -> Result<OwnerDecision> {
    let stopped_at: Option<i64> = sqlx::query_scalar(
        "SELECT COALESCE(
                    CAST(ROUND((julianday(stopped_at) - 2440587.5) * 86400000) AS INTEGER), 0)
           FROM other.supervisor_stop",
    )
    .fetch_optional(conn)
    .await?;
    Ok(OwnerDecision {
        said_at_ms: stopped_at.unwrap_or_default(),
        stopped: stopped_at.is_some(),
        ..OwnerDecision::default()
    })
}

/// Records what the owner says now. Returns whether the bot stopped or resumed with it.
pub(crate) async fn say(conn: &mut SqliteConnection, stopped: bool) -> Result<bool> {
    let last = read(conn, "main").await?;
    let said = OwnerDecision {
        said_at_ms: Utc::now()
            .timestamp_millis()
            .max(last.said_at_ms.saturating_add(1)),
        stopped,
        counted: true,
    };
    keep(conn, &said).await
}

/// Keeps the newer of this database's decision and `theirs`. With `follows`, `theirs` is the
/// holder's and also replaces one of this machine that is not counted.
pub(crate) async fn merge(
    conn: &mut SqliteConnection,
    theirs: OwnerDecision,
    follows: bool,
) -> Result<Merged> {
    let mine = read(conn, "main").await?;
    let taken = theirs.supersedes(&mine) || (follows && !mine.counted);
    let decision = if taken { theirs } else { mine };
    let changed = decision != mine;
    Ok(Merged {
        decision,
        changed,
        moved: changed && keep(conn, &decision).await?,
    })
}

async fn keep(conn: &mut SqliteConnection, decision: &OwnerDecision) -> Result<bool> {
    sqlx::query(
        "INSERT INTO main.supervisor_stop_decision(id, said_at_ms, stopped, counted)
         VALUES(1, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET
             said_at_ms = excluded.said_at_ms, stopped = excluded.stopped,
             counted = excluded.counted",
    )
    .bind(decision.said_at_ms)
    .bind(decision.stopped)
    .bind(decision.counted)
    .execute(&mut *conn)
    .await?;
    let moved = if decision.stopped {
        let at = DateTime::<Utc>::from_timestamp_millis(decision.said_at_ms).unwrap_or_default();
        sqlx::query("INSERT OR IGNORE INTO main.supervisor_stop(id, stopped_at) VALUES(1, ?)")
            .bind(at.to_rfc3339())
            .execute(conn)
            .await?
    } else {
        sqlx::query("DELETE FROM main.supervisor_stop")
            .execute(conn)
            .await?
    };
    Ok(moved.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_later_decision_wins_and_a_stop_wins_a_tie() {
        let said = |said_at_ms, stopped, counted| OwnerDecision {
            said_at_ms,
            stopped,
            counted,
        };
        let stop = said(1_000, true, true);
        for counted in [true, false] {
            let resume = said(1_001, false, counted);
            assert!(resume.supersedes(&stop));
            assert!(!stop.supersedes(&resume));
        }
        assert!(stop.supersedes(&said(1_000, false, true)));
        assert!(!stop.supersedes(&stop));
        assert!(stop.supersedes(&OwnerDecision::default()));
    }

    /// A clock behind the last decision known here still says a later one.
    #[tokio::test]
    async fn a_decision_said_on_a_slow_clock_is_later_than_the_last_one_known() {
        let pool = crate::storage::memory().await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let heard = OwnerDecision {
            said_at_ms: Utc::now().timestamp_millis() + 3_600_000,
            stopped: true,
            counted: true,
        };
        merge(&mut conn, heard, true).await.unwrap();
        for (nth, stopped) in [(1, false), (2, true)] {
            assert!(say(&mut conn, stopped).await.unwrap());
            let said = read(&mut conn, "main").await.unwrap();
            assert_eq!(said.said_at_ms, heard.said_at_ms + nth);
            assert_eq!(said.stopped, stopped);
        }
    }
}
