//! When to check a mailbox and what counts as new mail.

use std::collections::BTreeSet;
use std::time::Duration;

use rand::Rng as _;
use serde::{Deserialize, Serialize};

use ferryx_mail_seal::Protocol;

/// Arrivals within this window become one signal.
pub const COALESCE: Duration = Duration::from_secs(10);
/// IDLE is reissued this often, well inside the 29 minutes of RFC 2177.
pub const IDLE_REFRESH: Duration = Duration::from_secs(5 * 60);
const NAVER_INTERVAL_SECS: u64 = 5 * 60;
const NAVER_JITTER_SECS: u64 = 30;
const NAVER_MAX_INTERVAL_SECS: u64 = 30 * 60;
const POP3_INTERVAL_SECS: u64 = 5 * 60;
const IMAP_RETRY_SECS: u64 = 30;
const IMAP_MAX_RETRY_SECS: u64 = 5 * 60;
/// A Naver mailbox without a successful check for this long stops as provider-refused.
pub const NAVER_GIVE_UP_SECS: u64 = 24 * 60 * 60;
/// Failed connections for this long make a mailbox unreachable.
pub const UNREACHABLE_AFTER_SECS: u64 = 15 * 60;
/// The watcher deletes a record the relay has not checked in for this long.
pub const EXPIRY_SECS: u64 = 30 * 24 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Naver over IMAP or POP3: a fixed five minutes, never IDLE.
    Naver,
    Imap,
    Pop3,
}

impl Kind {
    pub fn of(protocol: Protocol, naver: bool) -> Self {
        match (naver, protocol) {
            (true, _) => Self::Naver,
            (false, Protocol::Imap) => Self::Imap,
            (false, Protocol::Pop3) => Self::Pop3,
        }
    }

    pub fn idles(self) -> bool {
        self == Self::Imap
    }
}

#[derive(Debug)]
pub struct Schedule {
    kind: Kind,
    failures: u32,
}

impl Schedule {
    pub fn new(kind: Kind) -> Self {
        Self { kind, failures: 0 }
    }

    pub fn succeeded(&mut self) {
        self.failures = 0;
    }

    /// The wait after a successful check when the server cannot IDLE.
    pub fn poll(&self) -> Duration {
        let mut rng = rand::thread_rng();
        Duration::from_secs(match self.kind {
            Kind::Naver => NAVER_INTERVAL_SECS + rng.gen_range(0..=NAVER_JITTER_SECS),
            Kind::Imap => rng.gen_range(60..=90),
            Kind::Pop3 => POP3_INTERVAL_SECS,
        })
    }

    /// The wait after a failed check. Doubles with every failure up to the kind's limit.
    pub fn failed(&mut self) -> Duration {
        self.failures = self.failures.saturating_add(1);
        let (first, max) = match self.kind {
            Kind::Naver => (2 * NAVER_INTERVAL_SECS, NAVER_MAX_INTERVAL_SECS),
            Kind::Imap => (IMAP_RETRY_SECS, IMAP_MAX_RETRY_SECS),
            Kind::Pop3 => (POP3_INTERVAL_SECS, POP3_INTERVAL_SECS),
        };
        let doubled = first.saturating_mul(1 << (self.failures - 1).min(16));
        Duration::from_secs(doubled.min(max))
    }
}

/// The last position whose mail the phone has been told about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    #[serde(rename_all = "camelCase")]
    Imap { uid_validity: u32, uid_next: u32 },
    /// Hashes of the UIDL values in the maildrop.
    Pop3 { seen: BTreeSet<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The first position of a mailbox: nothing before it is news.
    Baseline,
    Same,
    /// The position moved without new mail.
    Moved,
    Arrived,
}

pub fn compare(saved: Option<&Position>, now: &Position) -> Change {
    let Some(saved) = saved else {
        return Change::Baseline;
    };
    if saved == now {
        return Change::Same;
    }
    match (saved, now) {
        (
            Position::Imap {
                uid_validity: old_validity,
                uid_next: old_next,
            },
            Position::Imap {
                uid_validity,
                uid_next,
            },
        ) => {
            if uid_validity != old_validity || uid_next > old_next {
                Change::Arrived
            } else {
                Change::Moved
            }
        }
        (Position::Pop3 { seen }, Position::Pop3 { seen: current }) => {
            if current.is_subset(seen) {
                Change::Moved
            } else {
                Change::Arrived
            }
        }
        // The user switched the mailbox between protocols.
        _ => Change::Baseline,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn naver_doubles_to_thirty_minutes_and_returns_to_five() {
        let mut naver = Schedule::new(Kind::Naver);
        for _ in 0..50 {
            assert!((300..=330).contains(&naver.poll().as_secs()));
        }
        let waits: Vec<u64> = (0..4).map(|_| naver.failed().as_secs()).collect();
        assert_eq!(waits, [600, 1200, 1800, 1800]);
        naver.succeeded();
        assert!((300..=330).contains(&naver.poll().as_secs()));
        assert_eq!(naver.failed().as_secs(), 600);
        assert!(!Kind::of(Protocol::Imap, true).idles());
    }

    #[test]
    fn only_a_grown_uidnext_a_new_validity_or_a_new_uidl_is_mail() {
        let imap = |uid_validity, uid_next| Position::Imap {
            uid_validity,
            uid_next,
        };
        assert_eq!(compare(None, &imap(1, 5)), Change::Baseline);
        assert_eq!(compare(Some(&imap(1, 5)), &imap(1, 5)), Change::Same);
        assert_eq!(compare(Some(&imap(1, 5)), &imap(1, 6)), Change::Arrived);
        assert_eq!(compare(Some(&imap(1, 5)), &imap(2, 1)), Change::Arrived);
        assert_eq!(compare(Some(&imap(1, 5)), &imap(1, 4)), Change::Moved);
        let pop = |ids: &[&str]| Position::Pop3 {
            seen: ids.iter().map(|s| s.to_string()).collect(),
        };
        assert_eq!(
            compare(Some(&pop(&["a", "b"])), &pop(&["a"])),
            Change::Moved
        );
        assert_eq!(compare(Some(&pop(&["a"])), &pop(&["b"])), Change::Arrived);
    }
}
