//! The watcher's own database. It holds no mail and no password in clear. It is never backed up:
//! after a loss the phones upload again. Calls block.

use std::path::Path;

use ferryx_mail_seal::Protocol;
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension as _, Row};

use crate::keys::SealedRecord;
use crate::policy::Position;
use crate::relay::SyncAnswer;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
        state: WatchState::ALL
            .into_iter()
            .find(|s| s.as_str() == state)
            .unwrap_or(WatchState::Disabled),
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
             -- Outlives its record, so a deleted mailbox cannot be replayed from an old envelope.
             CREATE TABLE IF NOT EXISTS versions (
                 handle TEXT PRIMARY KEY,
                 version INTEGER NOT NULL
             );",
        )?;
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

    /// Applies one answer of the relay in one transaction: deletes what it deleted, takes over its
    /// check-ins and marks the records whose state it has wrong. Rows that stay the same are not
    /// written. Returns the mailboxes it believes watched that have no record.
    pub fn apply(&self, answer: &SyncAnswer) -> rusqlite::Result<Vec<String>> {
        let mut conn = self.0.lock();
        let tx = conn.transaction()?;
        let deletions = &answer.deletions;
        let mut missing = Vec::new();
        {
            let mut delete = tx.prepare("DELETE FROM watches WHERE handle = ?1")?;
            for deletion in deletions {
                delete.execute(params![deletion.mailbox_handle])?;
            }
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
                let deleted = deletions.iter().any(|d| d.mailbox_handle == *handle);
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
        let mut stmt = conn.prepare(&format!(
            "SELECT {RECORD_COLUMNS} FROM watches WHERE dirty = 1"
        ))?;
        let rows = stmt
            .query_map([], record)?
            .map(|r| r.map(|r| (r.handle, r.state)))
            .collect();
        rows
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
}
