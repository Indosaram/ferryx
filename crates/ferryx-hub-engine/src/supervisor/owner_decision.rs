//! The owner's last "stop everything" or "resume" as every computer of the bot keeps it. The newest
//! one wins wherever two databases or two computers meet: a checkpoint, a take-over, the link
//! between a standby and the holder. The row of `supervisor_stop`, which every start reads, only
//! follows it.
//!
//! Each computer says a decision by its own clock. What was said here stays marked ([`Unheard`])
//! until a holder agreed to it, so a standby can tell its time by the holder's clock first
//! ([`agree`]).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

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

/// The last decision said on this computer that no holder has agreed to yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Unheard {
    /// This computer's clock when it was said.
    clock_ms: i64,
    stopped: bool,
    /// The `said_at_ms` of the last decision known here then.
    after_ms: i64,
}

impl Unheard {
    /// It as this computer records it.
    fn recorded(&self) -> OwnerDecision {
        OwnerDecision {
            said_at_ms: self.clock_ms.max(self.after_ms.saturating_add(1)),
            stopped: self.stopped,
            counted: true,
        }
    }

    /// The later of this one and the holder's, in the holder's time. A stop wins when the clocks
    /// cannot tell.
    fn settle(&self, holders: &OwnerDecision, clock: &MeasuredClock) -> OwnerDecision {
        if *holders == self.recorded() {
            return *holders;
        }
        let said = self.clock_ms.saturating_add(clock.ahead_ms);
        let theirs = clock.said_ms.unwrap_or(holders.said_at_ms);
        // What the holder took from another computer has that one's time, which only counts beside
        // the last decision known here.
        let known = holders.said_at_ms == self.after_ms
            || (self.stopped && clock.said_ms.is_none() && holders.said_at_ms < self.after_ms);
        let later = if self.stopped {
            said.saturating_add(clock.uncertainty_ms) >= theirs
        } else {
            said.saturating_sub(clock.uncertainty_ms) > theirs
        };
        if !known && !later {
            return *holders;
        }
        let last = holders.said_at_ms.max(self.after_ms);
        OwnerDecision {
            said_at_ms: said.max(last.saturating_add(1)),
            stopped: self.stopped,
            counted: true,
        }
    }
}

/// The holder's clock, as it answers it to a standby beside its decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HolderClock {
    pub now_ms: i64,
    /// When its decision was said by that clock; none when it was said on another computer.
    pub said_ms: Option<i64>,
}

impl HolderClock {
    /// It against this computer's clock, which read `sent_ms` before the holder was asked and
    /// `received_ms` once it had answered.
    pub fn measured(self, sent_ms: i64, received_ms: i64) -> MeasuredClock {
        let half = received_ms.saturating_sub(sent_ms).saturating_abs() / 2 + 1;
        let asked_ms = sent_ms.min(received_ms).saturating_add(half);
        MeasuredClock {
            ahead_ms: self.now_ms.saturating_sub(asked_ms),
            uncertainty_ms: half,
            said_ms: self.said_ms,
        }
    }
}

/// How far the holder's clock is ahead of this computer's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeasuredClock {
    ahead_ms: i64,
    /// The most `ahead_ms` can be wrong by.
    uncertainty_ms: i64,
    said_ms: Option<i64>,
}

/// What [`merge`] or [`agree`] left in the database.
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
    let said = Unheard {
        clock_ms: Utc::now().timestamp_millis(),
        stopped,
        after_ms: last.said_at_ms,
    };
    sqlx::query(
        "INSERT OR REPLACE INTO main.supervisor_stop_unheard(id, clock_ms, stopped, after_ms)
         VALUES(1, ?, ?, ?)",
    )
    .bind(said.clock_ms)
    .bind(said.stopped)
    .bind(said.after_ms)
    .execute(&mut *conn)
    .await?;
    keep(conn, &said.recorded()).await
}

async fn read_unheard(conn: &mut SqliteConnection) -> Result<Option<Unheard>> {
    let row: Option<(i64, bool, i64)> =
        sqlx::query_as("SELECT clock_ms, stopped, after_ms FROM main.supervisor_stop_unheard")
            .fetch_optional(conn)
            .await?;
    Ok(row.map(|(clock_ms, stopped, after_ms)| Unheard {
        clock_ms,
        stopped,
        after_ms,
    }))
}

/// Drops the mark of the decision said here: the bot's holder has decided on it.
pub(crate) async fn clear_unheard(conn: &mut SqliteConnection) -> Result<()> {
    sqlx::query("DELETE FROM main.supervisor_stop_unheard")
        .execute(conn)
        .await?;
    Ok(())
}

/// Takes the mark along from this computer's previous database, attached as `other`, whose
/// decision this one has now.
pub(crate) async fn carry_unheard(conn: &mut SqliteConnection) -> Result<()> {
    clear_unheard(&mut *conn).await?;
    sqlx::query(
        "INSERT INTO main.supervisor_stop_unheard(id, clock_ms, stopped, after_ms)
         SELECT id, clock_ms, stopped, after_ms FROM other.supervisor_stop_unheard",
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// This computer's clock beside `decision`, its last one, for the standby that asks for both.
pub async fn holder_clock(pool: &SqlitePool, decision: &OwnerDecision) -> Result<HolderClock> {
    let mut conn = pool.acquire().await?;
    let unheard = read_unheard(&mut conn).await?;
    Ok(HolderClock {
        now_ms: Utc::now().timestamp_millis(),
        said_ms: unheard
            .filter(|said| said.recorded() == *decision)
            .map(|said| said.clock_ms),
    })
}

/// The holder took `handed`, which this standby had from [`agree`].
pub async fn holder_took(pool: &SqlitePool, handed: &OwnerDecision) -> Result<()> {
    sqlx::query(
        "DELETE FROM supervisor_stop_unheard
          WHERE EXISTS(SELECT 1 FROM supervisor_stop_decision
                        WHERE said_at_ms = ? AND stopped = ?)",
    )
    .bind(handed.said_at_ms)
    .bind(handed.stopped)
    .execute(pool)
    .await?;
    Ok(())
}

/// Keeps, on a standby, the later of the holder's decision and this computer's. One said here that
/// no holder has agreed to is compared by the holder's `clock`; without it (an older holder) the
/// recorded times decide.
pub(crate) async fn agree(
    conn: &mut SqliteConnection,
    holders: OwnerDecision,
    clock: Option<MeasuredClock>,
) -> Result<Merged> {
    let merged = match read_unheard(conn).await?.zip(clock) {
        Some((said, clock)) => {
            let mine = read(conn, "main").await?;
            let decision = said.settle(&holders, &clock);
            let changed = decision != mine;
            Merged {
                decision,
                changed,
                moved: changed && keep(conn, &decision).await?,
            }
        }
        None => merge(conn, holders, true).await?,
    };
    if !merged.decision.supersedes(&holders) {
        clear_unheard(conn).await?;
    }
    Ok(merged)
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

    const MINUTE_MS: i64 = 60_000;
    /// The holder's time in the tests of two clocks.
    const AT_MS: i64 = 1_800_000_000_000;

    fn heard(said_at_ms: i64, stopped: bool) -> OwnerDecision {
        OwnerDecision {
            said_at_ms,
            stopped,
            counted: true,
        }
    }

    /// The holder's clock is `ahead_ms` ahead, known to within half a second.
    fn ahead(ahead_ms: i64, said_ms: Option<i64>) -> MeasuredClock {
        MeasuredClock {
            ahead_ms,
            uncertainty_ms: 500,
            said_ms,
        }
    }

    /// Two computers decide while out of reach of each other, one clock ten minutes off: the later
    /// one wins, and a stop wins where the measurement cannot tell.
    #[test]
    fn the_later_decision_wins_whichever_clock_is_wrong() {
        for ahead_ms in [-10 * MINUTE_MS, 10 * MINUTE_MS] {
            for stopped in [true, false] {
                let here = Unheard {
                    clock_ms: AT_MS - ahead_ms,
                    stopped,
                    after_ms: 0,
                };
                for (holder_later_ms, wins) in [
                    (-MINUTE_MS, true),
                    (-400, stopped),
                    (0, stopped),
                    (400, stopped),
                    (MINUTE_MS, false),
                ] {
                    let holders = heard(AT_MS + holder_later_ms, !stopped);
                    let clock = ahead(ahead_ms, Some(holders.said_at_ms));
                    let last = here.settle(&holders, &clock);
                    let case = format!("{ahead_ms} {stopped} {holder_later_ms}");
                    assert_eq!(last.stopped, stopped == wins, "{case}");
                    assert_eq!(last.supersedes(&holders), wins, "{case}");
                }
            }
        }
    }

    /// A decision that answers the holder's last one is later than it, whatever the clocks say.
    #[test]
    fn a_decision_after_the_holders_last_one_wins_over_it() {
        let holders = heard(AT_MS + 60 * MINUTE_MS, true);
        let here = Unheard {
            clock_ms: AT_MS,
            stopped: false,
            after_ms: holders.said_at_ms,
        };
        let last = here.settle(&holders, &ahead(0, None));
        assert_eq!(last, heard(holders.said_at_ms + 1, false));
        // The holder has it already.
        assert_eq!(here.settle(&here.recorded(), &ahead(0, None)), last);
    }

    #[test]
    fn the_offset_is_measured_from_the_middle_of_the_exchange() {
        let clock = HolderClock {
            now_ms: AT_MS + 10 * MINUTE_MS,
            said_ms: Some(1),
        };
        assert_eq!(
            clock.measured(AT_MS - 100, AT_MS + 98),
            MeasuredClock {
                ahead_ms: 10 * MINUTE_MS,
                uncertainty_ms: 100,
                said_ms: Some(1),
            }
        );
    }

    /// What was said here is told by the holder's clock until the holder took it; a holder without
    /// a clock is answered by the recorded times.
    #[tokio::test]
    async fn an_unheard_decision_is_kept_until_the_holder_took_it() {
        for stopped in [true, false] {
            let pool = crate::storage::memory().await.unwrap();
            let mut conn = pool.acquire().await.unwrap();
            say(&mut conn, stopped).await.unwrap();
            let said = read(&mut conn, "main").await.unwrap();
            drop(conn);
            let clock = holder_clock(&pool, &said).await.unwrap();
            assert_eq!(clock.said_ms, Some(said.said_at_ms));

            // The holder's clock is ten minutes behind; a minute later it heard the opposite.
            let behind = -10 * MINUTE_MS;
            let mut conn = pool.acquire().await.unwrap();
            let earlier = heard(said.said_at_ms + behind - MINUTE_MS, !stopped);
            let clock = Some(ahead(behind, Some(earlier.said_at_ms)));
            for _ in 0..2 {
                let handed = agree(&mut conn, earlier, clock).await.unwrap().decision;
                assert_eq!(handed, heard(said.said_at_ms + behind, stopped));
            }
            let later = heard(said.said_at_ms + behind + MINUTE_MS, !stopped);
            let clock = Some(ahead(behind, Some(later.said_at_ms)));
            let agreed = agree(&mut conn, later, clock).await.unwrap();
            assert_eq!(agreed.decision, later);
            assert_eq!(read_unheard(&mut conn).await.unwrap(), None);

            say(&mut conn, stopped).await.unwrap();
            let said = read(&mut conn, "main").await.unwrap();
            assert_eq!(agree(&mut conn, later, None).await.unwrap().decision, said);
            drop(conn);
            holder_took(&pool, &later).await.unwrap();
            let mut conn = pool.acquire().await.unwrap();
            assert!(read_unheard(&mut conn).await.unwrap().is_some());
            drop(conn);
            holder_took(&pool, &said).await.unwrap();
            let mut conn = pool.acquire().await.unwrap();
            assert_eq!(read_unheard(&mut conn).await.unwrap(), None);
        }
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
