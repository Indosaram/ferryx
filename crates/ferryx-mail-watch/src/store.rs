//! The watcher's own database. It holds no mail and no password in clear. It is never backed up:
//! after a loss the phones upload again. Calls block.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use ferryx_mail_seal::Protocol;
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension as _, Row};

use crate::keys::SealedRecord;
use crate::policy::Position;
use crate::relay::SyncAnswer;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchState {
    Active,
    LoginRejected,
    ProviderRefused,
    Disabled,
    Unreachable,
}

impl WatchState {
    pub(crate) const ALL: [Self; 5] = [
        Self::Active,
        Self::LoginRejected,
        Self::ProviderRefused,
        Self::Disabled,
        Self::Unreachable,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::LoginRejected => "login-rejected",
            Self::ProviderRefused => "provider-refused",
            Self::Disabled => "disabled",
            Self::Unreachable => "unreachable",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Record {
    pub handle: String,
    pub device_id: String,
    pub version: u64,
    pub protocol: Protocol,
    pub naver: bool,
    pub state: WatchState,
    pub position: Option<Position>,
    pub failing_since: Option<u64>,
    /// When a login got no answer about the password. The next such login is the last.
    pub unanswered_at: Option<u64>,
    pub last_checkin: u64,
    /// False once the password was discarded because it must not be tried again.
    pub has_credentials: bool,
}

pub struct NewRecord {
    pub handle: String,
    pub device_id: String,
    pub version: u64,
    pub protocol: Protocol,
    pub naver: bool,
    pub now: u64,
    pub secret: SealedRecord,
}

pub struct Store(Mutex<Connection>);

const RECORD_COLUMNS: &str = "handle, device_id, version, protocol, naver, state, position, \
     failing_since, last_checkin, sealed IS NOT NULL, unanswered_at";

fn protocol_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Imap => "imap",
        Protocol::Pop3 => "pop3",
    }
}

fn parse_watch_state(state: &str) -> WatchState {
    WatchState::ALL
        .into_iter()
        .find(|s| s.as_str() == state)
        .unwrap_or(WatchState::Disabled)
}

fn ensure_indexes(conn: &Connection) -> rusqlite::Result<()> {
    let cols: HashSet<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(watches)")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        rows
    };
    if cols.contains("last_checkin") {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_watches_last_checkin ON watches(last_checkin);",
        )?;
    }
    if cols.contains("handle") && cols.contains("state") && cols.contains("dirty") {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_watches_dirty ON watches(handle, state) WHERE dirty = 1;",
        )?;
    }
    Ok(())
}
fn record(row: &Row<'_>) -> rusqlite::Result<Record> {
    let protocol: String = row.get(3)?;
    let state: String = row.get(5)?;
    let position: Option<String> = row.get(6)?;
    Ok(Record {
        handle: row.get(0)?,
        device_id: row.get(1)?,
        version: row.get::<_, i64>(2)? as u64,
        protocol: if protocol == "pop3" {
            Protocol::Pop3
        } else {
            Protocol::Imap
        },
        naver: row.get(4)?,
        state: parse_watch_state(&state),
        position: position.and_then(|json| serde_json::from_str(&json).ok()),
        failing_since: row.get::<_, Option<i64>>(7)?.map(|v| v as u64),
        last_checkin: row.get::<_, i64>(8)? as u64,
        has_credentials: row.get(9)?,
        unanswered_at: row.get::<_, Option<i64>>(10)?.map(|v| v as u64),
    })
}

impl Store {
    pub fn open(dir: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(dir.join("mail-watch.sqlite3"))?;
        // `secure_delete` overwrites removed rows, so a deleted record does not linger in the file.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA secure_delete = ON;
             CREATE TABLE IF NOT EXISTS watches (
                 handle TEXT PRIMARY KEY,
                 device_id TEXT NOT NULL,
                 version INTEGER NOT NULL,
                 protocol TEXT NOT NULL,
                 naver INTEGER NOT NULL,
                 wrapped_key BLOB,
                 sealed BLOB,
                 state TEXT NOT NULL,
                 dirty INTEGER NOT NULL DEFAULT 0,
                 position TEXT,
                 failing_since INTEGER,
                 unanswered_at INTEGER,
                 last_checkin INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_watches_last_checkin
                 ON watches(last_checkin);
             CREATE INDEX IF NOT EXISTS idx_watches_dirty
                 ON watches(dirty) WHERE dirty = 1;
             -- Outlives its record, so a deleted mailbox cannot be replayed from an old envelope.
             CREATE TABLE IF NOT EXISTS versions (
                 handle TEXT PRIMARY KEY,
                 version INTEGER NOT NULL
             );",
        )?;
        ensure_indexes(&conn)?;
        Ok(Self(Mutex::new(conn)))
    }

    pub fn highest_version(&self, handle: &str) -> rusqlite::Result<u64> {
        let found: Option<i64> = self
            .0
            .lock()
            .query_row(
                "SELECT version FROM versions WHERE handle = ?1",
                params![handle],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.unwrap_or(0) as u64)
    }

    pub fn count(&self) -> rusqlite::Result<u64> {
        self.0
            .lock()
            .query_row("SELECT COUNT(*) FROM watches", [], |r| r.get::<_, i64>(0))
            .map(|n| n as u64)
    }

    /// Inserts or replaces the watch and returns it as stored. The position survives a replacement
    /// over the same protocol, so mail that arrived while the old password failed still gives a
    /// signal.
    pub fn put(&self, new: &NewRecord) -> rusqlite::Result<Record> {
        let mut conn = self.0.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO versions (handle, version) VALUES (?1, ?2)
             ON CONFLICT(handle) DO UPDATE SET version = excluded.version",
            params![new.handle, new.version as i64],
        )?;
        tx.execute(
            "INSERT INTO watches (handle, device_id, version, protocol, naver, wrapped_key,
                                  sealed, state, last_checkin)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', ?8)
             ON CONFLICT(handle) DO UPDATE SET
                 device_id = excluded.device_id, version = excluded.version,
                 position = CASE WHEN protocol = excluded.protocol THEN position END,
                 protocol = excluded.protocol, naver = excluded.naver,
                 wrapped_key = excluded.wrapped_key, sealed = excluded.sealed,
                 state = 'active', dirty = 0, failing_since = NULL, unanswered_at = NULL,
                 last_checkin = excluded.last_checkin",
            params![
                new.handle,
                new.device_id,
                new.version as i64,
                protocol_name(new.protocol),
                new.naver,
                new.secret.wrapped_key,
                new.secret.sealed,
                new.now as i64,
            ],
        )?;
        let stored = tx.query_row(
            &format!("SELECT {RECORD_COLUMNS} FROM watches WHERE handle = ?1"),
            params![new.handle],
            record,
        )?;
        tx.commit()?;
        Ok(stored)
    }

    pub fn load(&self, handle: &str) -> rusqlite::Result<Option<Record>> {
        self.0
            .lock()
            .query_row(
                &format!("SELECT {RECORD_COLUMNS} FROM watches WHERE handle = ?1"),
                params![handle],
                record,
            )
            .optional()
    }

    pub fn list(&self) -> rusqlite::Result<Vec<Record>> {
        let conn = self.0.lock();
        let mut stmt = conn.prepare(&format!("SELECT {RECORD_COLUMNS} FROM watches"))?;
        let rows = stmt.query_map([], record)?.collect();
        rows
    }

    /// Returns only the handles whose `last_checkin` is strictly older than `cutoff`,
    /// backed by `idx_watches_last_checkin` so expiry does not load or deserialize active watches.
    pub fn expired_handles(&self, cutoff: u64) -> rusqlite::Result<Vec<String>> {
        let conn = self.0.lock();
        let mut stmt = conn.prepare("SELECT handle FROM watches WHERE last_checkin < ?1")?;
        let rows = stmt
            .query_map(params![cutoff.min(i64::MAX as u64) as i64], |r| {
                r.get::<_, String>(0)
            })?
            .collect();
        rows
    }

    pub fn secret(&self, handle: &str, version: u64) -> rusqlite::Result<Option<SealedRecord>> {
        self.0
            .lock()
            .query_row(
                "SELECT wrapped_key, sealed FROM watches
                 WHERE handle = ?1 AND version = ?2 AND sealed IS NOT NULL",
                params![handle, version as i64],
                |r| {
                    Ok(SealedRecord {
                        wrapped_key: r.get(0)?,
                        sealed: r.get(1)?,
                    })
                },
            )
            .optional()
    }

    /// Every write of a watch task names the version it works for, so a replaced task changes
    /// nothing.
    pub fn set_position(
        &self,
        handle: &str,
        version: u64,
        position: &Position,
    ) -> rusqlite::Result<()> {
        let json = serde_json::to_string(position)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        self.0.lock().execute(
            "UPDATE watches SET position = ?3 WHERE handle = ?1 AND version = ?2",
            params![handle, version as i64, json],
        )?;
        Ok(())
    }

    /// Returns whether the state changed; a change is reported to the relay until it answers.
    pub fn set_state(
        &self,
        handle: &str,
        version: u64,
        state: WatchState,
    ) -> rusqlite::Result<bool> {
        let changed = self.0.lock().execute(
            "UPDATE watches SET state = ?3, dirty = 1
             WHERE handle = ?1 AND version = ?2 AND state <> ?3",
            params![handle, version as i64, state.as_str()],
        )?;
        Ok(changed > 0)
    }

    pub fn discard_credentials(&self, handle: &str, version: u64) -> rusqlite::Result<()> {
        self.0.lock().execute(
            "UPDATE watches SET wrapped_key = NULL, sealed = NULL
             WHERE handle = ?1 AND version = ?2",
            params![handle, version as i64],
        )?;
        Ok(())
    }

    pub fn set_failing_since(
        &self,
        handle: &str,
        version: u64,
        since: Option<u64>,
    ) -> rusqlite::Result<()> {
        self.0.lock().execute(
            "UPDATE watches SET failing_since = ?3 WHERE handle = ?1 AND version = ?2",
            params![handle, version as i64, since.map(|v| v as i64)],
        )?;
        Ok(())
    }

    pub fn set_unanswered_at(
        &self,
        handle: &str,
        version: u64,
        at: Option<u64>,
    ) -> rusqlite::Result<()> {
        self.0.lock().execute(
            "UPDATE watches SET unanswered_at = ?3 WHERE handle = ?1 AND version = ?2",
            params![handle, version as i64, at.map(|v| v as i64)],
        )?;
        Ok(())
    }

    /// Mailbox counts grouped by `WatchState`, plus the count of unreported (`dirty = 1`) rows.
    /// Avoids reading or deserializing the `position` JSON column on every metrics scrape.
    pub fn state_counts(&self) -> rusqlite::Result<(BTreeMap<WatchState, u64>, u64)> {
        let conn = self.0.lock();
        let mut counts = BTreeMap::new();
        for state in WatchState::ALL {
            counts.insert(state, 0);
        }
        {
            let mut stmt = conn.prepare("SELECT state, COUNT(*) FROM watches GROUP BY state")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
            })?;
            for row in rows {
                let (raw_state, count) = row?;
                *counts.entry(parse_watch_state(&raw_state)).or_insert(0) += count;
            }
        }
        let dirty = conn.query_row("SELECT COUNT(*) FROM watches WHERE dirty = 1", [], |r| {
            r.get::<_, i64>(0)
        })? as u64;
        Ok((counts, dirty))
    }

    /// Handles whose `last_checkin` is strictly older than `cutoff`, using `idx_watches_last_checkin`
    /// without reading or deserializing `position`.
    pub fn expired_handles(&self, cutoff: u64) -> rusqlite::Result<Vec<String>> {
        let conn = self.0.lock();
        let mut stmt = conn.prepare("SELECT handle FROM watches WHERE last_checkin < ?1")?;
        let rows = stmt.query_map(params![cutoff as i64], |r| r.get(0))?;
        rows.collect()
    }

    /// Applies one answer of the relay in one transaction: deletes what it deleted, takes over its
    /// check-ins and marks the records whose state it has wrong. Rows that stay the same are not
    /// written. Returns the mailboxes it believes watched that have no record.
    pub fn apply(&self, answer: &SyncAnswer) -> rusqlite::Result<Vec<String>> {
        let mut conn = self.0.lock();
        let tx = conn.transaction()?;
        let deletions = &answer.deletions;
        let deleted_handles: HashSet<&str> = deletions
            .iter()
            .map(|d| d.mailbox_handle.as_str())
            .collect();
        let mut missing = Vec::new();
        {
            let mut delete = tx.prepare("DELETE FROM watches WHERE handle = ?1")?;
            for deletion in deletions {
                delete.execute(params![deletion.mailbox_handle])?;
            }
            let deleted_handles: HashSet<&str> = deletions
                .iter()
                .map(|d| d.mailbox_handle.as_str())
                .collect();
            let mut check_in = tx.prepare(
                "UPDATE watches
                 SET last_checkin = MAX(last_checkin, ?2), dirty = MAX(dirty, state <> ?3)
                 WHERE handle = ?1 AND (last_checkin < ?2 OR (state <> ?3 AND dirty = 0))",
            )?;
            let mut stored = tx.prepare("SELECT 1 FROM watches WHERE handle = ?1")?;
            for checkin in &answer.checkins {
                let handle = &checkin.mailbox_handle;
                let changed = check_in.execute(params![
                    handle,
                    checkin.last_checkin_at as i64,
                    checkin.watch_state
                ])?;
                if changed > 0 || stored.exists(params![handle])? {
                    continue;
                }
                let deleted = deleted_handles.contains(handle.as_str());
                // `pending`: the relay marked it watched and the upload may still be on its way.
                if !deleted && !matches!(checkin.watch_state.as_str(), "missing" | "pending") {
                    missing.push(handle.clone());
                }
            }
        }
        tx.commit()?;
        Ok(missing)
    }

    pub fn dirty(&self) -> rusqlite::Result<Vec<(String, WatchState)>> {
        let conn = self.0.lock();
        let mut stmt = conn.prepare("SELECT handle, state FROM watches WHERE dirty = 1")?;
        let rows = stmt.query_map([], |row| {
            let handle: String = row.get(0)?;
            let state: String = row.get(1)?;
            Ok((handle, parse_watch_state(&state)))
        })?;
        rows.collect()
    }

    pub fn reported(&self, handle: &str, state: WatchState) -> rusqlite::Result<()> {
        self.0.lock().execute(
            "UPDATE watches SET dirty = 0 WHERE handle = ?1 AND state = ?2",
            params![handle, state.as_str()],
        )?;
        Ok(())
    }

    /// Deletes the record unless it was replaced meanwhile.
    pub fn delete_version(&self, handle: &str, version: u64) -> rusqlite::Result<()> {
        self.0.lock().execute(
            "DELETE FROM watches WHERE handle = ?1 AND version = ?2",
            params![handle, version as i64],
        )?;
        Ok(())
    }

    pub fn delete(&self, handle: &str) -> rusqlite::Result<()> {
        self.0
            .lock()
            .execute("DELETE FROM watches WHERE handle = ?1", params![handle])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::Checkin;

    fn checkins(seen: [(&str, u64); 3]) -> SyncAnswer {
        SyncAnswer {
            deletions: Vec::new(),
            checkins: seen
                .into_iter()
                .map(|(handle, at)| Checkin {
                    mailbox_handle: handle.into(),
                    last_checkin_at: at,
                    watch_state: "active".into(),
                })
                .collect(),
        }
    }

    #[test]
    fn check_ins_are_one_transaction_that_writes_only_changed_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for handle in ["m1", "m2"] {
            store
                .put(&NewRecord {
                    handle: handle.into(),
                    device_id: "device-1".into(),
                    version: 1,
                    protocol: Protocol::Imap,
                    naver: false,
                    now: 10,
                    secret: SealedRecord {
                        wrapped_key: vec![1],
                        sealed: vec![1],
                    },
                })
                .unwrap();
        }
        // From here on every write of m2 fails.
        store
            .0
            .lock()
            .execute_batch(
                "CREATE TRIGGER broken BEFORE UPDATE ON watches WHEN old.handle = 'm2'
                 BEGIN SELECT RAISE(ABORT, 'broken'); END;",
            )
            .unwrap();
        let last_checkin = |handle: &str| store.load(handle).unwrap().unwrap().last_checkin;

        let both = checkins([("m1", 20), ("m2", 20), ("gone", 20)]);
        assert!(store.apply(&both).is_err());
        assert_eq!(last_checkin("m1"), 10, "a failed answer changes nothing");

        let one = checkins([("m1", 20), ("m2", 10), ("gone", 20)]);
        assert_eq!(store.apply(&one).unwrap(), ["gone"]);
        assert_eq!(last_checkin("m1"), 20);
    }

    #[test]
    fn expired_handles_uses_index_respects_boundary_and_ignores_corrupt_position() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for (handle, checkin) in [("old-1", 99), ("boundary", 100), ("fresh", 500)] {
            store
                .put(&NewRecord {
                    handle: handle.into(),
                    device_id: "d1".into(),
                    version: 1,
                    protocol: Protocol::Imap,
                    naver: false,
                    now: checkin,
                    secret: SealedRecord {
                        wrapped_key: vec![1],
                        sealed: vec![2],
                    },
                })
                .unwrap();
        }
        // Corrupt JSON in `position` must not break indexed expiry or dirty queries.
        store
            .0
            .lock()
            .execute(
                "UPDATE watches SET position = '{not-valid-json', dirty = 1 WHERE handle = 'old-1'",
                [],
            )
            .unwrap();

        let expired = store.expired_handles(100).unwrap();
        assert_eq!(expired, vec!["old-1".to_string()]);
        assert!(store.expired_handles(0).unwrap().is_empty());

        let dirty = store.dirty().unwrap();
        assert_eq!(dirty, vec![("old-1".to_string(), WatchState::Active)]);

        // Verify SQLite uses both indexes.
        let plan_expire: Vec<String> = {
            let conn = store.0.lock();
            let mut stmt = conn
                .prepare("EXPLAIN QUERY PLAN SELECT handle FROM watches WHERE last_checkin < ?1")
                .unwrap();
            let rows = stmt
                .query_map(params![100_i64], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            rows
        };
        assert!(
            plan_expire
                .iter()
                .any(|line| line.contains("idx_watches_last_checkin")),
            "expected idx_watches_last_checkin in plan: {plan_expire:?}"
        );

        let plan_dirty: Vec<String> = {
            let conn = store.0.lock();
            let mut stmt = conn
                .prepare("EXPLAIN QUERY PLAN SELECT handle, state FROM watches WHERE dirty = 1")
                .unwrap();
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            rows
        };
        assert!(
            plan_dirty
                .iter()
                .any(|line| line.contains("idx_watches_dirty")),
            "expected idx_watches_dirty in plan: {plan_dirty:?}"
        );
    }

    #[test]
    fn dirty_maps_unknown_state_to_disabled_and_apply_handles_large_deletion_sets() {
        use crate::relay::Deletion;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for i in 0..20 {
            store
                .put(&NewRecord {
                    handle: format!("h-{i}"),
                    device_id: "d1".into(),
                    version: 1,
                    protocol: Protocol::Imap,
                    naver: false,
                    now: 10,
                    secret: SealedRecord {
                        wrapped_key: vec![1],
                        sealed: vec![2],
                    },
                })
                .unwrap();
        }
        store
            .0
            .lock()
            .execute(
                "UPDATE watches SET state = 'mystery-future-state', dirty = 1 WHERE handle = 'h-0'",
                [],
            )
            .unwrap();
        assert_eq!(
            store.dirty().unwrap(),
            vec![("h-0".to_string(), WatchState::Disabled)]
        );

        let deletions: Vec<Deletion> = (1..15)
            .map(|i| Deletion {
                deletion_id: format!("del-{i}"),
                mailbox_handle: format!("h-{i}"),
            })
            .collect();
        let mut checkins_vec: Vec<Checkin> = (1..15)
            .map(|i| Checkin {
                mailbox_handle: format!("h-{i}"),
                last_checkin_at: 20,
                watch_state: "active".into(),
            })
            .collect();
        checkins_vec.push(Checkin {
            mailbox_handle: "never-uploaded".into(),
            last_checkin_at: 20,
            watch_state: "active".into(),
        });
        checkins_vec.push(Checkin {
            mailbox_handle: "still-pending".into(),
            last_checkin_at: 20,
            watch_state: "pending".into(),
        });

        let missing = store
            .apply(&SyncAnswer {
                deletions,
                checkins: checkins_vec,
            })
            .unwrap();
        assert_eq!(missing, vec!["never-uploaded".to_string()]);
        assert!(store.load("h-5").unwrap().is_none());
        assert!(store.load("h-15").unwrap().is_some());
    }

    #[test]
    fn ensure_indexes_tolerates_legacy_partial_watches_table() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE watches (handle TEXT PRIMARY KEY, last_checkin INTEGER NOT NULL);",
        )
        .unwrap();
        // Should create idx_watches_last_checkin and silently skip idx_watches_dirty (missing columns).
        ensure_indexes(&conn).unwrap();
    }

    #[test]
    fn state_counts_expired_handles_dirty_and_apply_parity_with_pop3_positions() {
        use crate::relay::Deletion;
        use std::collections::BTreeSet;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let make_record = |handle: &str, protocol: Protocol, now: u64| NewRecord {
            handle: handle.into(),
            device_id: "device-1".into(),
            version: 1,
            protocol,
            naver: false,
            now,
            secret: SealedRecord {
                wrapped_key: vec![1],
                sealed: vec![2],
            },
        };

        store
            .put(&make_record("pop-old", Protocol::Pop3, 100))
            .unwrap();
        store
            .put(&make_record("pop-fresh", Protocol::Pop3, 500))
            .unwrap();
        store
            .put(&make_record("imap-rej", Protocol::Imap, 500))
            .unwrap();
        store
            .put(&make_record("imap-unk", Protocol::Imap, 200))
            .unwrap();

        // Populate large POP3 seen sets to verify queries never need to deserialize them.
        let seen: BTreeSet<String> = (0..1_000).map(|i| format!("{i:032x}")).collect();
        store
            .set_position("pop-old", 1, &Position::Pop3 { seen: seen.clone() })
            .unwrap();
        store
            .set_position("pop-fresh", 1, &Position::Pop3 { seen })
            .unwrap();
        store
            .set_state("imap-rej", 1, WatchState::LoginRejected)
            .unwrap();
        // Force an unknown state string to verify Disabled fallback matches `record()`.
        store
            .0
            .lock()
            .execute(
                "UPDATE watches SET state = 'legacy-unknown', dirty = 1 WHERE handle = 'imap-unk'",
                [],
            )
            .unwrap();

        let records = store.list().unwrap();
        let (counts, dirty_count) = store.state_counts().unwrap();
        for state in WatchState::ALL {
            let expected = records.iter().filter(|r| r.state == state).count() as u64;
            assert_eq!(counts[&state], expected, "state mismatch for {state:?}");
        }
        let mut dirty = store.dirty().unwrap();
        dirty.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(dirty_count, dirty.len() as u64);
        assert_eq!(
            dirty,
            vec![
                ("imap-rej".to_string(), WatchState::LoginRejected),
                ("imap-unk".to_string(), WatchState::Disabled),
            ]
        );

        let mut expired = store.expired_handles(300).unwrap();
        expired.sort();
        assert_eq!(expired, vec!["imap-unk".to_string(), "pop-old".to_string()]);

        // Verify SQLite uses our additive indexes for both hot paths.
        {
            let conn = store.0.lock();
            let mut plan_stmt = conn
                .prepare("EXPLAIN QUERY PLAN SELECT handle FROM watches WHERE last_checkin < ?1")
                .unwrap();
            let plan: Vec<String> = plan_stmt
                .query_map(params![300i64], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(
                plan.iter().any(|p| p.contains("idx_watches_last_checkin")),
                "expected idx_watches_last_checkin in plan: {plan:?}"
            );

            let mut dirty_stmt = conn
                .prepare("EXPLAIN QUERY PLAN SELECT handle, state FROM watches WHERE dirty = 1")
                .unwrap();
            let dirty_plan: Vec<String> = dirty_stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(
                dirty_plan.iter().any(|p| p.contains("idx_watches_dirty")),
                "expected idx_watches_dirty in plan: {dirty_plan:?}"
            );
        }

        // Verify HashSet-backed apply() deletion + missing + pending behavior.
        let answer = SyncAnswer {
            deletions: vec![Deletion {
                deletion_id: "d1".into(),
                mailbox_handle: "pop-old".into(),
            }],
            checkins: vec![
                Checkin {
                    mailbox_handle: "pop-old".into(),
                    last_checkin_at: 999,
                    watch_state: "active".into(),
                },
                Checkin {
                    mailbox_handle: "ghost-active".into(),
                    last_checkin_at: 999,
                    watch_state: "active".into(),
                },
                Checkin {
                    mailbox_handle: "ghost-pending".into(),
                    last_checkin_at: 999,
                    watch_state: "pending".into(),
                },
            ],
        };
        let missing = store.apply(&answer).unwrap();
        assert_eq!(missing, vec!["ghost-active".to_string()]);
        assert!(store.load("pop-old").unwrap().is_none());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_expire_and_dirty_50k_watches() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        {
            let mut conn = store.0.lock();
            let tx = conn.transaction().unwrap();
            let mut stmt = tx
                .prepare(
                    "INSERT INTO watches (handle, device_id, version, protocol, naver, state, dirty, position, last_checkin)
                     VALUES (?1, 'dev', 1, 'imap', 0, 'active', ?2, '{\"uidvalidity\":1,\"uidnext\":42}', ?3)",
                )
                .unwrap();
            for i in 0..50_000_i64 {
                let dirty = i64::from(i < 2);
                let checkin = if i < 5 { 100 } else { 1_700_000_000 };
                stmt.execute(params![format!("m-{i}"), dirty, checkin])
                    .unwrap();
            }
            drop(stmt);
            tx.commit().unwrap();
        }
        let t0 = std::time::Instant::now();
        for _ in 0..100 {
            let expired = store.expired_handles(1_699_000_000).unwrap();
            assert_eq!(expired.len(), 5);
        }
        let expire_us = t0.elapsed().as_micros() as f64 / 100.0;

        let t1 = std::time::Instant::now();
        for _ in 0..100 {
            let dirty = store.dirty().unwrap();
            assert_eq!(dirty.len(), 2);
        }
        let dirty_us = t1.elapsed().as_micros() as f64 / 100.0;

        println!(
            "10WH_BENCH mail_watch_50k expire_avg_us={expire_us:.2} dirty_avg_us={dirty_us:.2}"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_mail_watch_store_hot_paths() {
        use crate::relay::Deletion;
        use std::collections::BTreeSet;
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let big_seen: BTreeSet<String> = (0..5_000).map(|i| format!("{i:032x}")).collect();
        for i in 0..200u64 {
            let handle = format!("watch-{i:04}");
            let is_pop3 = i < 40;
            store
                .put(&NewRecord {
                    handle: handle.clone(),
                    device_id: "dev".into(),
                    version: 1,
                    protocol: if is_pop3 {
                        Protocol::Pop3
                    } else {
                        Protocol::Imap
                    },
                    naver: false,
                    now: 1_000 + i,
                    secret: SealedRecord {
                        wrapped_key: vec![1; 16],
                        sealed: vec![2; 32],
                    },
                })
                .unwrap();
            if is_pop3 {
                store
                    .set_position(
                        &handle,
                        1,
                        &Position::Pop3 {
                            seen: big_seen.clone(),
                        },
                    )
                    .unwrap();
            }
            if i % 20 == 0 {
                store
                    .set_state(&handle, 1, WatchState::Unreachable)
                    .unwrap();
            }
        }

        let t_list = Instant::now();
        let _ = store.list().unwrap();
        let list_ms = t_list.elapsed().as_secs_f64() * 1_000.0;

        let t_counts = Instant::now();
        let _ = store.state_counts().unwrap();
        let counts_ms = t_counts.elapsed().as_secs_f64() * 1_000.0;

        let t_exp = Instant::now();
        let _ = store.expired_handles(1_010).unwrap();
        let exp_ms = t_exp.elapsed().as_secs_f64() * 1_000.0;

        let t_dirty = Instant::now();
        let _ = store.dirty().unwrap();
        let dirty_ms = t_dirty.elapsed().as_secs_f64() * 1_000.0;

        let answer = SyncAnswer {
            deletions: (0..500)
                .map(|i| Deletion {
                    deletion_id: format!("del-{i}"),
                    mailbox_handle: format!("gone-{i}"),
                })
                .collect(),
            checkins: (0..2_000)
                .map(|i| Checkin {
                    mailbox_handle: format!("missing-{i}"),
                    last_checkin_at: 2_000,
                    watch_state: "active".into(),
                })
                .collect(),
        };
        let t_apply = Instant::now();
        let _ = store.apply(&answer).unwrap();
        let apply_ms = t_apply.elapsed().as_secs_f64() * 1_000.0;

        println!(
            "10WH_BENCH mail_watch list_ms={list_ms:.3} state_counts_ms={counts_ms:.3} expired_handles_ms={exp_ms:.3} dirty_ms={dirty_ms:.3} apply_ms={apply_ms:.3}"
        );
    }
}
