//! The owner's last "stop everything" or "resume" as every computer of the bot keeps it. Wherever
//! two databases or two computers meet (a checkpoint, a take-over, the link between a standby and
//! the holder) the two are settled the same way ([`merge`]). The row of `supervisor_stop`, which
//! every start reads, only follows it.
//!
//! No clock takes part: each computer counts the decisions said to it, and every copy carries the
//! highest count it knows of each computer. A copy that knows all the other does is the later one.
//! Of two said apart nothing tells which came last, so a stop stays until a "resume" that knew it,
//! and the owner is told once that a "resume" of his did not count.
//!
//! A harness fence ([`crate::spend_guard`]) is settled the same way: each computer counts those it
//! raised, and a "resume" lifts the ones known where it was said, on whichever computer they stand.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use crate::error::{HubError, Result};
use crate::storage::now_rfc3339;

/// Starts the name of a stop recorded by a build without decisions; its `stopped_at` follows. Each
/// such stop is counted as a computer of its own.
const UNRECORDED_STOP: &str = "stopped_at:";

/// What is known of the owner's decisions; the default when he never said one here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerDecision {
    /// How many of the decisions said to each computer are known.
    pub known: BTreeMap<String, u64>,
    /// The stops among them that no "resume" has lifted, each by its computer and its count there.
    pub stops: BTreeMap<String, u64>,
    /// How many harness fences each computer raised, as far as known.
    #[serde(default)]
    pub fences: BTreeMap<String, u64>,
    /// Up to which of its fences a "resume" lifted those of each computer.
    #[serde(default)]
    pub lifted: BTreeMap<String, u64>,
}

/// Raises each of `counts` to the one in `others`.
fn raise(counts: &mut BTreeMap<String, u64>, others: &BTreeMap<String, u64>) {
    for (computer, other) in others {
        let count = counts.entry(computer.clone()).or_default();
        *count = (*count).max(*other);
    }
}

impl OwnerDecision {
    pub fn stopped(&self) -> bool {
        !self.stops.is_empty()
    }

    /// Whether the owner said a stop that counts to a build that records decisions.
    pub fn recorded_stop(&self) -> bool {
        self.stops
            .keys()
            .any(|computer| !computer.starts_with(UNRECORDED_STOP))
    }

    /// Whether a harness fence no "resume" has lifted is known, of whichever computer.
    pub fn fenced(&self) -> bool {
        self.fences
            .iter()
            .any(|(computer, number)| !self.lifts(computer, *number))
    }

    /// Whether a "resume" lifted the harness fence `number` of `computer`.
    pub fn lifts(&self, computer: &str, number: u64) -> bool {
        self.lifted
            .get(computer)
            .is_some_and(|last| *last >= number)
    }

    /// Whether this one, known after `before`, has a "resume" that was not known then.
    pub fn resumed_since(&self, before: &Self) -> bool {
        !self.stopped() && self.known != before.known
    }

    /// Whether the decision `count` of `computer` is known here.
    fn knows(&self, computer: &str, count: u64) -> bool {
        self.known.get(computer).is_some_and(|last| *last >= count)
    }

    /// The stops here that `other` has too or never heard of; the rest it knows to be lifted.
    fn stops_left_by<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = (String, u64)> + 'a {
        self.stops
            .iter()
            .filter(move |(computer, count)| {
                other.stops.get(*computer) == Some(*count) || !other.knows(computer, **count)
            })
            .map(|(computer, count)| (computer.clone(), *count))
    }

    /// What both know together, in whichever order copies meet, and the name of a resume that a
    /// stop said apart from it won over.
    fn settle(holders: &Self, standbys: &Self) -> (Self, Option<String>) {
        let mut last = Self {
            known: holders.known.clone(),
            stops: holders
                .stops_left_by(standbys)
                .chain(standbys.stops_left_by(holders))
                .collect(),
            fences: holders.fences.clone(),
            lifted: holders.lifted.clone(),
        };
        raise(&mut last.known, &standbys.known);
        raise(&mut last.fences, &standbys.fences);
        raise(&mut last.lifted, &standbys.lifted);
        // A holder of a build without decisions tells of a "resume" by having no stop. That lifts
        // the stops such a build left here.
        if holders.known.is_empty() {
            last.stops
                .retain(|computer, _| !computer.starts_with(UNRECORDED_STOP));
        }
        let (resume, stop) = if holders.stopped() {
            (standbys, holders)
        } else {
            (holders, standbys)
        };
        if !last.stopped() || resume.stopped() {
            return (last, None);
        }
        // Named by what the stop did not know, so two computers that both find out say it once.
        let apart: Vec<String> = resume
            .known
            .iter()
            .filter(|(computer, count)| !stop.knows(computer, **count))
            .map(|(computer, count)| format!("{computer}:{count}"))
            .collect();
        (last, (!apart.is_empty()).then(|| apart.join(",")))
    }
}

/// What [`merge`] left in the database.
#[derive(Debug, Clone)]
pub struct Merged {
    pub decision: OwnerDecision,
    /// More is known now than before.
    pub changed: bool,
    /// The bot stopped or resumed with it.
    pub moved: bool,
    /// The scheduler has something to do: a line for the owner that a "resume" did not count, or a
    /// harness whose fence was lifted.
    pub wake: bool,
}

/// The decision in the database attached as `schema`.
pub async fn read(conn: &mut SqliteConnection, schema: &str) -> Result<OwnerDecision> {
    let row: Option<(String, String, String, String)> = sqlx::query_as(&format!(
        "SELECT known_json, stops_json, fences_json, lifted_json
           FROM {schema}.supervisor_stop_decision"
    ))
    .fetch_optional(conn)
    .await?;
    let Some((known, stops, fences, lifted)) = row else {
        return Ok(OwnerDecision::default());
    };
    let counts = |json: &str| {
        serde_json::from_str(json)
            .map_err(|error| HubError::message(format!("the owner's last decision: {error}")))
    };
    Ok(OwnerDecision {
        known: counts(&known)?,
        stops: counts(&stops)?,
        fences: counts(&fences)?,
        lifted: counts(&lifted)?,
    })
}

/// What the database attached as `other`, of a build without the record, tells of the stop.
pub async fn read_unrecorded_other(conn: &mut SqliteConnection) -> Result<OwnerDecision> {
    let stopped_at: Option<String> =
        sqlx::query_scalar("SELECT stopped_at FROM other.supervisor_stop")
            .fetch_optional(conn)
            .await?;
    let stops: BTreeMap<String, u64> = stopped_at
        .map(|at| (format!("{UNRECORDED_STOP}{at}"), 1))
        .into_iter()
        .collect();
    Ok(OwnerDecision {
        known: stops.clone(),
        stops,
        ..OwnerDecision::default()
    })
}

/// The name this computer counts its decisions under. It is random and kept with the database, so
/// one that lost its database does not count from the start again under a name others know.
pub async fn this_computer(conn: &mut SqliteConnection) -> Result<String> {
    sqlx::query("INSERT OR IGNORE INTO main.supervisor_computer(id, computer) VALUES(1, ?)")
        .bind(uuid::Uuid::new_v4().to_string())
        .execute(&mut *conn)
        .await?;
    Ok(
        sqlx::query_scalar("SELECT computer FROM main.supervisor_computer")
            .fetch_one(conn)
            .await?,
    )
}

/// Keeps the name of this computer across a take-over, from its replaced database attached as
/// `other`.
pub async fn keep_computer(conn: &mut SqliteConnection) -> Result<()> {
    sqlx::query(
        "INSERT OR REPLACE INTO main.supervisor_computer(id, computer)
         SELECT id, computer FROM other.supervisor_computer",
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Counts a harness fence raised on this computer and returns the computer's name and that count,
/// which name the fence everywhere.
pub async fn count_fence(conn: &mut SqliteConnection) -> Result<(String, u64)> {
    let computer = this_computer(conn).await?;
    let mut last = read(conn, "main").await?;
    let count = last.fences.entry(computer.clone()).or_default();
    *count += 1;
    let number = *count;
    keep(conn, &last).await?;
    Ok((computer, number))
}

/// Makes the harness fence `number` of `computer` known here, so that a "resume" said here lifts
/// it. Returns what is known then and whether the fence is news.
pub async fn know_fence(
    conn: &mut SqliteConnection,
    computer: &str,
    number: u64,
) -> Result<(OwnerDecision, bool)> {
    let mut last = read(conn, "main").await?;
    let count = last.fences.entry(computer.to_owned()).or_default();
    let news = *count < number;
    if news {
        *count = number;
        keep(conn, &last).await?;
    }
    Ok((last, news))
}

/// Records what the owner says now. Returns whether the bot stopped or resumed with it.
pub async fn say(conn: &mut SqliteConnection, stopped: bool) -> Result<bool> {
    let computer = this_computer(conn).await?;
    let mut said = read(conn, "main").await?;
    let count = said.known.entry(computer.clone()).or_default();
    *count += 1;
    // Either one knew every stop before it.
    said.stops = stopped.then_some((computer, *count)).into_iter().collect();
    if !stopped {
        said.lifted = said.fences.clone();
    }
    let moved = keep(conn, &said).await?;
    if moved && !stopped {
        crate::spend_guard::drop_overruled_lines(conn).await?;
    }
    crate::spend_guard::lift_fences(conn, &said).await?;
    if !stopped {
        crate::spend_guard::lift_quota_blocks(conn).await?;
    }
    Ok(moved)
}

/// Settles this database's decision with `theirs`, which is the holder's (`from_holder`) or, on the
/// holder, a standby's.
pub async fn merge(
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
    let changed = decision != mine;
    let moved = changed && keep(conn, &decision).await?;
    if let Some(resume) = &overruled {
        crate::spend_guard::tell_resume_overruled(conn, resume).await?;
    }
    if (mine.stopped() || theirs.stopped()) && !decision.stopped() {
        crate::spend_guard::drop_overruled_lines(conn).await?;
    }
    let mut wake = overruled.is_some();
    wake |= crate::spend_guard::lift_fences(conn, &decision).await?;
    if decision.resumed_since(&mine) {
        crate::spend_guard::lift_quota_blocks(conn).await?;
        wake |= crate::spend_guard::tell_fences_kept(conn).await?;
    }
    Ok(Merged {
        changed,
        moved,
        wake,
        decision,
    })
}

async fn keep(conn: &mut SqliteConnection, decision: &OwnerDecision) -> Result<bool> {
    sqlx::query(
        "INSERT INTO main.supervisor_stop_decision(
             id, known_json, stops_json, fences_json, lifted_json) VALUES(1, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET
             known_json = excluded.known_json, stops_json = excluded.stops_json,
             fences_json = excluded.fences_json, lifted_json = excluded.lifted_json",
    )
    .bind(serde_json::json!(decision.known).to_string())
    .bind(serde_json::json!(decision.stops).to_string())
    .bind(serde_json::json!(decision.fences).to_string())
    .bind(serde_json::json!(decision.lifted).to_string())
    .execute(&mut *conn)
    .await?;
    let moved = if decision.stopped() {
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

    fn counts(of: &[(&str, u64)]) -> BTreeMap<String, u64> {
        of.iter()
            .map(|(computer, count)| ((*computer).to_owned(), *count))
            .collect()
    }

    fn said(known: &[(&str, u64)], stops: &[(&str, u64)]) -> OwnerDecision {
        OwnerDecision {
            known: counts(known),
            stops: counts(stops),
            ..OwnerDecision::default()
        }
    }

    /// A "resume" lifts the fences known where it was said and no later one, in whichever order the
    /// copies meet, and fences alone say nothing to the owner of a stop.
    #[test]
    fn a_resume_lifts_the_fences_it_knew() {
        let fences = |fences: &[(&str, u64)], lifted: &[(&str, u64)]| OwnerDecision {
            fences: counts(fences),
            lifted: counts(lifted),
            ..said(&[("a", 1)], &[])
        };
        let resumed = fences(&[("a", 2), ("b", 1)], &[("a", 2), ("b", 1)]);
        let raised = fences(&[("b", 2)], &[]);
        let settled = fences(&[("a", 2), ("b", 2)], &[("a", 2), ("b", 1)]);
        for (one, two) in [(&resumed, &raised), (&raised, &resumed)] {
            assert_eq!(OwnerDecision::settle(one, two), (settled.clone(), None));
        }
        assert!(settled.lifts("b", 1) && !settled.lifts("b", 2));
        assert!(settled.fenced() && !resumed.fenced());
    }

    /// Whichever side has it, and nothing is said to the owner.
    #[test]
    fn a_decision_said_in_knowledge_of_the_other_wins() {
        let stop = said(&[("a", 1)], &[("a", 1)]);
        let resume = said(&[("a", 1), ("b", 1)], &[]);
        let again = said(&[("a", 2), ("b", 1)], &[("a", 2)]);
        for (earlier, later) in [(&stop, &resume), (&resume, &again), (&stop, &again)] {
            let settled = (later.clone(), None);
            assert_eq!(OwnerDecision::settle(earlier, later), settled);
            assert_eq!(OwnerDecision::settle(later, earlier), settled);
            assert_eq!(OwnerDecision::settle(later, later), settled);
        }
    }

    #[test]
    fn a_stop_wins_over_a_resume_said_apart_and_then_knows_it() {
        let stop = said(&[("a", 2), ("c", 1)], &[("a", 2)]);
        let resume = said(&[("a", 1), ("b", 3), ("c", 1)], &[]);
        let settled = said(&[("a", 2), ("b", 3), ("c", 1)], &[("a", 2)]);
        let told = Some("b:3".to_owned());
        assert_eq!(
            OwnerDecision::settle(&stop, &resume),
            (settled.clone(), told.clone())
        );
        assert_eq!(
            OwnerDecision::settle(&resume, &stop),
            (settled.clone(), told)
        );
        // The computer that said the resume hears it as settled.
        assert_eq!(
            OwnerDecision::settle(&resume, &settled),
            (settled.clone(), None)
        );
    }

    /// Two alike said apart both count, and nobody is told; a resume lifts the ones it knew.
    #[test]
    fn a_resume_lifts_only_the_stops_it_knew() {
        let one = said(&[("a", 1)], &[("a", 1)]);
        let two = said(&[("b", 1)], &[("b", 1)]);
        let both = said(&[("a", 1), ("b", 1)], &[("a", 1), ("b", 1)]);
        assert_eq!(OwnerDecision::settle(&one, &two), (both.clone(), None));
        assert_eq!(OwnerDecision::settle(&two, &one), (both.clone(), None));
        let knew_two = said(&[("b", 2)], &[]);
        let (last, told) = OwnerDecision::settle(&both, &knew_two);
        assert_eq!(last, said(&[("a", 1), ("b", 2)], &[("a", 1)]));
        assert_eq!(told.as_deref(), Some("b:2"));
        let knew_both = said(&[("a", 1), ("b", 1), ("c", 1)], &[]);
        let settled = (knew_both.clone(), None);
        assert_eq!(OwnerDecision::settle(&both, &knew_both), settled);
    }

    /// A stop, a resume that knew it and one that did not: the same comes out whoever meets first.
    #[test]
    fn the_order_in_which_copies_meet_does_not_matter() {
        let copies = [
            said(&[("a", 1)], &[("a", 1)]),
            said(&[("b", 1)], &[]),
            said(&[("a", 1), ("c", 1)], &[]),
        ];
        for [x, y, z] in [[0, 1, 2], [0, 2, 1], [1, 2, 0]] {
            let (met, _) = OwnerDecision::settle(&copies[x], &copies[y]);
            let (last, _) = OwnerDecision::settle(&met, &copies[z]);
            assert_eq!(last, said(&[("a", 1), ("b", 1), ("c", 1)], &[]));
        }
    }

    /// A stop without a record counts as said apart from everything that does not know it; only a
    /// holder that has none lifts it, and an older copy of it does not bring it back.
    #[test]
    fn a_stop_without_a_record_yields_to_who_knew_it_and_to_a_holder_without_one() {
        let stop = said(&[("stopped_at:t", 1)], &[("stopped_at:t", 1)]);
        let nothing = OwnerDecision::default();
        let resume = said(&[("r", 1)], &[]);
        assert!(OwnerDecision::settle(&resume, &stop).0.stopped());
        assert!(OwnerDecision::settle(&stop, &resume).0.stopped());
        assert_eq!(OwnerDecision::settle(&stop, &nothing).0, stop);
        let (lifted, _) = OwnerDecision::settle(&nothing, &stop);
        assert_eq!(lifted, said(&[("stopped_at:t", 1)], &[]));
        assert_eq!(OwnerDecision::settle(&stop, &lifted).0, lifted);
        assert_eq!(OwnerDecision::settle(&nothing, &lifted).0, lifted);
        let recorded = said(&[("s", 1)], &[("s", 1)]);
        assert_eq!(OwnerDecision::settle(&nothing, &recorded).0, recorded);
        // Of a recorded one and one without a record, that holder lifts only the latter.
        let (both, _) = OwnerDecision::settle(&stop, &recorded);
        let (kept, _) = OwnerDecision::settle(&nothing, &both);
        assert_eq!(kept.stops, recorded.stops);
    }
}
