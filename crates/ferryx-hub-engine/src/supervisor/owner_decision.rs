//! The owner's last "stop everything" or "resume" as every computer of the bot keeps it. Wherever
//! two databases or two computers meet (a checkpoint, a take-over, the link between a standby and
//! the holder) the two are settled the same way ([`merge`]). The row of `supervisor_stop`, which
//! every start reads, only follows it.
//!
//! No clock takes part: each decision names those known where it was said. One that knew the other
//! is the later one. Of two said apart nothing tells which came last, so a stop wins, and the owner
//! is told once that a "resume" of his did not count.

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use crate::error::{HubError, Result};
use crate::storage::now_rfc3339;

/// The most earlier decisions one names. Against an older one than these, a stop wins.
const KNOWN_MAX: usize = 32;

/// Starts the id of a stop recorded by a build without decisions; its `stopped_at` follows.
const UNRECORDED_STOP: &str = "stopped_at:";

/// One decision, or the default when the owner never said one here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerDecision {
    /// Empty when none is recorded: the owner never said one, or he said "resume" to a build
    /// without decisions.
    pub id: String,
    /// The ids of the decisions known where it was said, newest first, and of those it was
    /// preferred to since.
    pub known: Vec<String>,
    pub stopped: bool,
}

impl OwnerDecision {
    /// Whether the owner said it to a build that records decisions.
    pub fn recorded(&self) -> bool {
        !self.id.is_empty() && !self.id.starts_with(UNRECORDED_STOP)
    }

    /// Whether it was said by someone who knew `earlier`.
    fn follows(&self, earlier: &Self) -> bool {
        self.known.contains(&earlier.id)
            || (earlier.id.is_empty() && !earlier.known.contains(&self.id))
    }

    /// Whether a computer that has `other` learns something from it.
    pub(crate) fn is_news_to(&self, other: &Self) -> bool {
        !self.id.is_empty()
            && (self.id != other.id || self.known.iter().any(|id| !other.known.contains(id)))
    }

    /// The one of the two that counts, which then knows the other as well, and the id of a resume
    /// that a stop said apart from it won over.
    fn settle(holders: &Self, standbys: &Self) -> (Self, Option<String>) {
        let same = holders.id == standbys.id;
        // A holder of a build without decisions tells of a "resume" by having no stop. That lifts
        // the stop such a build left here.
        let lifted = holders.id.is_empty() && standbys.stopped && !standbys.recorded();
        let apart = !same && !lifted && !holders.follows(standbys) && !standbys.follows(holders);
        let standbys_counts = if apart {
            (standbys.stopped, &standbys.id) > (holders.stopped, &holders.id)
        } else {
            !same && !lifted && !holders.follows(standbys)
        };
        let (last, other) = if standbys_counts {
            (standbys, holders)
        } else {
            (holders, standbys)
        };
        let mut last = last.clone();
        if !same && !other.id.is_empty() && !last.known.contains(&other.id) {
            last.known.insert(0, other.id.clone());
        }
        for id in &other.known {
            if *id != last.id && !last.known.contains(id) {
                last.known.push(id.clone());
            }
        }
        last.known.truncate(KNOWN_MAX);
        let overruled = apart && last.stopped && !other.stopped;
        (last, overruled.then(|| other.id.clone()))
    }
}

/// What [`merge`] left in the database.
#[derive(Debug, Clone)]
pub(crate) struct Merged {
    pub decision: OwnerDecision,
    /// Another decision counts now.
    pub changed: bool,
    /// The bot stopped or resumed with it.
    pub moved: bool,
    /// The owner has to hear that a "resume" did not count; the line is kept for him.
    pub told: bool,
}

/// The decision in the database attached as `schema`.
pub(crate) async fn read(conn: &mut SqliteConnection, schema: &str) -> Result<OwnerDecision> {
    let row: Option<(String, String, bool)> = sqlx::query_as(&format!(
        "SELECT decision_id, known_json, stopped FROM {schema}.supervisor_stop_decision"
    ))
    .fetch_optional(conn)
    .await?;
    let Some((id, known, stopped)) = row else {
        return Ok(OwnerDecision::default());
    };
    let known = serde_json::from_str(&known)
        .map_err(|error| HubError::message(format!("the owner's last decision: {error}")))?;
    Ok(OwnerDecision { id, known, stopped })
}

/// What the database attached as `other`, of a build without the record, tells of the stop.
pub(crate) async fn read_unrecorded_other(conn: &mut SqliteConnection) -> Result<OwnerDecision> {
    let stopped_at: Option<String> =
        sqlx::query_scalar("SELECT stopped_at FROM other.supervisor_stop")
            .fetch_optional(conn)
            .await?;
    let Some(stopped_at) = stopped_at else {
        return Ok(OwnerDecision::default());
    };
    Ok(OwnerDecision {
        id: format!("{UNRECORDED_STOP}{stopped_at}"),
        known: Vec::new(),
        stopped: true,
    })
}

/// Records what the owner says now. Returns whether the bot stopped or resumed with it.
pub(crate) async fn say(conn: &mut SqliteConnection, stopped: bool) -> Result<bool> {
    let last = read(conn, "main").await?;
    let mut known = last.known;
    if !last.id.is_empty() {
        known.insert(0, last.id);
        known.truncate(KNOWN_MAX);
    }
    let said = OwnerDecision {
        id: uuid::Uuid::new_v4().to_string(),
        known,
        stopped,
    };
    keep(conn, &said).await
}

/// Settles this database's decision with `theirs`, which is the holder's (`from_holder`) or, on the
/// holder, a standby's.
pub(crate) async fn merge(
    conn: &mut SqliteConnection,
    theirs: &OwnerDecision,
    from_holder: bool,
) -> Result<Merged> {
    let mine = read(conn, "main").await?;
    let (decision, overruled) = if from_holder {
        OwnerDecision::settle(theirs, &mine)
    } else {
        OwnerDecision::settle(&mine, theirs)
    };
    let moved = decision != mine && keep(conn, &decision).await?;
    if let Some(resume) = &overruled {
        crate::spend_guard::tell_resume_overruled(conn, resume).await?;
    }
    Ok(Merged {
        changed: decision.id != mine.id,
        moved,
        told: overruled.is_some(),
        decision,
    })
}

async fn keep(conn: &mut SqliteConnection, decision: &OwnerDecision) -> Result<bool> {
    sqlx::query(
        "INSERT INTO main.supervisor_stop_decision(id, decision_id, known_json, stopped)
         VALUES(1, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET
             decision_id = excluded.decision_id, known_json = excluded.known_json,
             stopped = excluded.stopped",
    )
    .bind(&decision.id)
    .bind(serde_json::json!(decision.known).to_string())
    .bind(decision.stopped)
    .execute(&mut *conn)
    .await?;
    let moved = if decision.stopped {
        // When it stopped this computer, by the clock of its other rows.
        sqlx::query("INSERT OR IGNORE INTO main.supervisor_stop(id, stopped_at) VALUES(1, ?)")
            .bind(now_rfc3339())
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

    fn said(id: &str, stopped: bool, known: &[&str]) -> OwnerDecision {
        OwnerDecision {
            id: id.to_owned(),
            known: known.iter().map(|id| (*id).to_owned()).collect(),
            stopped,
        }
    }

    /// Whichever side has it, and with every decision either knew kept.
    #[test]
    fn a_decision_said_in_knowledge_of_the_other_wins() {
        for stopped in [true, false] {
            let earlier = said("b", !stopped, &["a"]);
            for known in [&["b", "a"][..], &["c", "b"]] {
                let later = said("d", stopped, known);
                for (holders, standbys) in [(&later, &earlier), (&earlier, &later)] {
                    let (last, overruled) = OwnerDecision::settle(holders, standbys);
                    assert_eq!((last.id.as_str(), last.stopped), ("d", stopped));
                    assert!(last.known.contains(&"a".to_owned()));
                    assert_eq!(overruled, None);
                }
            }
        }
    }

    #[test]
    fn a_stop_wins_over_a_resume_said_apart_and_then_knows_it() {
        for (stop, resume) in [("a", "b"), ("b", "a")] {
            let stop = said(stop, true, &["before"]);
            let resume = said(resume, false, &["lifted"]);
            let (last, overruled) = OwnerDecision::settle(&stop, &resume);
            assert_eq!(last, said(&stop.id, true, &[&resume.id, "before", "lifted"]));
            assert_eq!(overruled.as_ref(), Some(&resume.id));
            assert_eq!(OwnerDecision::settle(&resume, &stop), (last.clone(), overruled));
            // The computer that said the resume hears it as settled.
            assert!(last.is_news_to(&resume) && last.is_news_to(&stop));
            assert_eq!(OwnerDecision::settle(&resume, &last), (last.clone(), None));
            assert!(!last.is_news_to(&last));
        }
    }

    /// Two alike said apart end as the same one on both computers, and nobody is told.
    #[test]
    fn two_alike_said_apart_settle_on_one() {
        for stopped in [true, false] {
            let (a, b) = (said("a", stopped, &[]), said("b", stopped, &[]));
            let settled = (said("b", stopped, &["a"]), None);
            assert_eq!(OwnerDecision::settle(&a, &b), settled);
            assert_eq!(OwnerDecision::settle(&b, &a), settled);
        }
    }

    /// A stop without a record counts as said apart from everything that does not name it; only a
    /// holder that has none lifts it, and an older copy of it does not bring it back.
    #[test]
    fn a_stop_without_a_record_yields_to_who_knew_it_and_to_a_holder_without_one() {
        let stop = said("stopped_at:t", true, &[]);
        let nothing = OwnerDecision::default();
        let resume = said("r", false, &[]);
        assert!(OwnerDecision::settle(&resume, &stop).0.stopped);
        assert!(OwnerDecision::settle(&stop, &resume).0.stopped);
        assert_eq!(OwnerDecision::settle(&stop, &nothing).0, stop);
        let (lifted, _) = OwnerDecision::settle(&nothing, &stop);
        assert_eq!(lifted, said("", false, &["stopped_at:t"]));
        assert_eq!(OwnerDecision::settle(&stop, &lifted).0, lifted);
        assert_eq!(OwnerDecision::settle(&nothing, &lifted).0, lifted);
        let recorded = said("s", true, &[]);
        assert_eq!(OwnerDecision::settle(&nothing, &recorded).0, recorded);
    }

    #[tokio::test]
    async fn a_decision_names_its_parent_and_a_bounded_number_before_it() {
        let pool = crate::storage::memory().await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let mut last = OwnerDecision::default();
        for nth in 0..KNOWN_MAX + 3 {
            let stopped = nth % 2 == 0;
            assert!(say(&mut conn, stopped).await.unwrap());
            let now = read(&mut conn, "main").await.unwrap();
            assert_eq!(now.stopped, stopped);
            assert_eq!(now.known.len(), nth.min(KNOWN_MAX));
            if nth > 0 {
                assert_eq!(now.known[0], last.id);
            }
            last = now;
        }
    }
}
