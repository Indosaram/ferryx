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
    /// Higher than that of every decision known where it was said, whatever the clocks say.
    pub seq: i64,
    pub said_at_ms: i64,
    pub stopped: bool,
    /// False for what a build without this record left behind: it has only its time, and a missing
    /// stop may be a resume or nothing at all.
    pub counted: bool,
}

impl OwnerDecision {
    /// Whether this one is newer than `other`. At the very same time a stop wins.
    pub fn supersedes(&self, other: &Self) -> bool {
        let seq = |decision: &Self| {
            if self.counted && other.counted {
                decision.seq
            } else {
                0
            }
        };
        (seq(self), self.said_at_ms, self.stopped) > (seq(other), other.said_at_ms, other.stopped)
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
    let row: Option<(i64, i64, bool, bool)> = sqlx::query_as(&format!(
        "SELECT seq, said_at_ms, stopped, counted FROM {schema}.supervisor_stop_decision"
    ))
    .fetch_optional(conn)
    .await?;
    let (seq, said_at_ms, stopped, counted) = row.unwrap_or_default();
    Ok(OwnerDecision {
        seq,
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
        seq: last.seq.saturating_add(1),
        said_at_ms: Utc::now().timestamp_millis(),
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
    let mut decision = if taken { theirs } else { mine };
    decision.seq = mine.seq.max(theirs.seq);
    let changed = decision != mine;
    Ok(Merged {
        decision,
        changed,
        moved: changed && keep(conn, &decision).await?,
    })
}

async fn keep(conn: &mut SqliteConnection, decision: &OwnerDecision) -> Result<bool> {
    sqlx::query(
        "INSERT INTO main.supervisor_stop_decision(id, seq, said_at_ms, stopped, counted)
         VALUES(1, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET
             seq = excluded.seq, said_at_ms = excluded.said_at_ms,
             stopped = excluded.stopped, counted = excluded.counted",
    )
    .bind(decision.seq)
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
    fn the_counter_orders_decisions_and_the_time_breaks_a_tie() {
        let said = |seq, said_at_ms, stopped, counted| OwnerDecision {
            seq,
            said_at_ms,
            stopped,
            counted,
        };
        let stop = said(2, 1_000, true, true);
        for (newer, why) in [
            (said(3, 10, false, true), "said later on a slow clock"),
            (said(2, 1_001, false, true), "said later at the same count"),
            (said(0, 1_001, false, false), "an older build has only time"),
        ] {
            assert!(newer.supersedes(&stop), "{why}");
            assert!(!stop.supersedes(&newer), "{why}");
        }
        assert!(stop.supersedes(&said(2, 1_000, false, true)));
        assert!(!stop.supersedes(&stop));
        assert!(stop.supersedes(&OwnerDecision::default()));
    }
}
