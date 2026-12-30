//! Per-device sync bookkeeping in `<data>/browser/sync/state.sqlite`.
//!
//! * `meta`: whether sync is on, the account and key ids, the feed cursor, this device's id and
//!   name, the last sync time and the last error.
//! * `mirror`: per record, the server version this device last saw or wrote and a hash of its
//!   plaintext. A local record whose hash differs is uploaded with that version as
//!   `expectedVersion`.
//! * `settings`: the synced browser settings with their last-writer-wins clocks.
//! * `own_tabs` / `remote_tabs`: this device's published Spaces and tabs, and other devices'.
//!
//! Every call does blocking I/O; open one handle per operation from a blocking thread. SQLite's
//! WAL lets the background sync and an IPC call use separate handles at once.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::hlc::HlcClock;
use super::model::{newer, SettingRecord, TabsRecord, MAX_SETTING_BYTES, SYNCED_SETTING_KEYS};
use super::SyncError;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncConfig {
    pub enabled: bool,
    pub account_id: String,
    pub account_origin: String,
    pub key_id: String,
    pub cursor: i64,
    pub device_id: String,
    pub device_name: String,
    pub last_sync_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LastError {
    pub code: String,
    pub message: String,
    pub at: i64,
}

pub struct SyncState {
    conn: Connection,
}

impl SyncState {
    /// `<data>/browser/sync/state.sqlite`.
    #[must_use]
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("browser").join("sync").join("state.sqlite")
    }

    /// # Errors
    /// [`SyncError::Local`] when the database cannot be opened or created.
    pub fn open(path: &Path) -> Result<Self, SyncError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(SyncError::local)?;
        }
        Self::with_connection(Connection::open(path).map_err(SyncError::local)?)
    }

    fn with_connection(conn: Connection) -> Result<Self, SyncError> {
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(SyncError::local)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS mirror (
                 collection TEXT NOT NULL,
                 id TEXT NOT NULL,
                 version INTEGER NOT NULL,
                 hash TEXT NOT NULL,
                 PRIMARY KEY (collection, id)
             );
             CREATE TABLE IF NOT EXISTS settings (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL,
                 updated_at INTEGER NOT NULL,
                 device_id TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE IF NOT EXISTS remote_tabs (device_id TEXT PRIMARY KEY, record TEXT NOT NULL);",
        )
        .map_err(SyncError::local)?;
        Ok(Self { conn })
    }

    fn meta(&self, key: &str) -> Result<Option<String>, SyncError> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()
            .map_err(SyncError::local)
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<(), SyncError> {
        self.conn
            .execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(SyncError::local)?;
        Ok(())
    }

    fn delete_meta(&self, key: &str) -> Result<(), SyncError> {
        self.conn
            .execute("DELETE FROM meta WHERE key = ?1", [key])
            .map_err(SyncError::local)?;
        Ok(())
    }

    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn config(&self) -> Result<SyncConfig, SyncError> {
        Ok(match self.meta("config")? {
            Some(text) => serde_json::from_str(&text).unwrap_or_default(),
            None => SyncConfig::default(),
        })
    }

    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn set_config(&self, config: &SyncConfig) -> Result<(), SyncError> {
        let text = serde_json::to_string(config).map_err(SyncError::local)?;
        self.set_meta("config", &text)
    }

    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn last_error(&self) -> Result<Option<LastError>, SyncError> {
        Ok(self
            .meta("last_error")?
            .and_then(|text| serde_json::from_str(&text).ok()))
    }

    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn set_last_error(&self, error: Option<&LastError>) -> Result<(), SyncError> {
        match error {
            Some(error) => self.set_meta(
                "last_error",
                &serde_json::to_string(error).map_err(SyncError::local)?,
            ),
            None => self.delete_meta("last_error"),
        }
    }

    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn mirror(&self, collection: &str, id: &str) -> Result<Option<(i64, String)>, SyncError> {
        self.conn
            .query_row(
                "SELECT version, hash FROM mirror WHERE collection = ?1 AND id = ?2",
                params![collection, id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(SyncError::local)
    }

    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn set_mirror(
        &self,
        collection: &str,
        id: &str,
        version: i64,
        hash: &str,
    ) -> Result<(), SyncError> {
        self.conn
            .execute(
                "INSERT INTO mirror (collection, id, version, hash) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(collection, id) DO UPDATE SET version = excluded.version, hash = excluded.hash",
                params![collection, id, version, hash],
            )
            .map_err(SyncError::local)?;
        Ok(())
    }

    /// Loads every mirrored `(id -> (version, hash))` entry for `collection` in a single scan.
    ///
    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn load_mirror_map(
        &self,
        collection: &str,
    ) -> Result<HashMap<String, (i64, String)>, SyncError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT id, version, hash FROM mirror WHERE collection = ?1")
            .map_err(SyncError::local)?;
        let rows = statement
            .query_map([collection], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, i64>(1)?, row.get::<_, String>(2)?),
                ))
            })
            .map_err(SyncError::local)?;
        let mut map = HashMap::new();
        for row in rows {
            let (id, entry) = row.map_err(SyncError::local)?;
            map.insert(id, entry);
        }
        Ok(map)
    }
    /// Persists a batch of `(collection, id, version, hash)` mirror updates and optionally
    /// advances `config.cursor` (when `cursor > config.cursor`) atomically in one `IMMEDIATE`
    /// transaction.
    ///
    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn set_mirrors_batch(
        &self,
        entries: &[(String, String, i64, String)],
        cursor: Option<i64>,
    ) -> Result<(), SyncError> {
        if entries.is_empty() {
            let Some(next_cursor) = cursor else {
                return Ok(());
            };
            let mut config = self.config()?;
            if next_cursor <= config.cursor {
                return Ok(());
            }
            config.cursor = next_cursor;
            return self.set_config(&config);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(SyncError::local)?;
        {
            let mut statement = tx
                .prepare_cached(
                    "INSERT INTO mirror (collection, id, version, hash) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(collection, id) DO UPDATE SET version = excluded.version, hash = excluded.hash",
                )
                .map_err(SyncError::local)?;
            for (collection, id, version, hash) in entries {
                statement
                    .execute(params![collection, id, version, hash])
                    .map_err(SyncError::local)?;
            }
        }
        if let Some(next_cursor) = cursor {
            let current: Option<String> = tx
                .query_row("SELECT value FROM meta WHERE key = 'config'", [], |row| {
                    row.get(0)
                })
                .optional()
                .map_err(SyncError::local)?;
            let mut config = match current {
                Some(text) => serde_json::from_str(&text).unwrap_or_default(),
                None => SyncConfig::default(),
            };
            if next_cursor > config.cursor {
                config.cursor = next_cursor;
                let text = serde_json::to_string(&config).map_err(SyncError::local)?;
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES ('config', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    [text],
                )
                .map_err(SyncError::local)?;
            }
        }
        tx.commit().map_err(SyncError::local)?;
        Ok(())
    }

    /// Forgets everything learned from the server (cursor, mirror, other devices' tabs), as when
    /// the account's key changed or sync was turned off. Local settings and own tabs stay.
    ///
    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn forget_server(&self) -> Result<(), SyncError> {
        self.conn
            .execute_batch("DELETE FROM mirror; DELETE FROM remote_tabs;")
            .map_err(SyncError::local)?;
        let mut config = self.config()?;
        config.cursor = 0;
        config.last_sync_at = None;
        self.set_config(&config)
    }

    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn settings(&self) -> Result<Vec<SettingRecord>, SyncError> {
        let mut statement = self
            .conn
            .prepare("SELECT key, value, updated_at, device_id FROM settings ORDER BY key")
            .map_err(SyncError::local)?;
        let rows = statement
            .query_map([], |row| {
                let value: String = row.get(1)?;
                Ok(SettingRecord {
                    key: row.get(0)?,
                    value: serde_json::from_str(&value).unwrap_or(Value::Null),
                    updated_at: row.get(2)?,
                    device_id: row.get(3)?,
                    deleted: false,
                })
            })
            .map_err(SyncError::local)?;
        rows.collect::<Result<_, _>>().map_err(SyncError::local)
    }

    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn setting(&self, key: &str) -> Result<Option<SettingRecord>, SyncError> {
        Ok(self
            .settings()?
            .into_iter()
            .find(|record| record.key == key))
    }

    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn put_setting(&self, record: &SettingRecord) -> Result<(), SyncError> {
        self.conn
            .execute(
                "INSERT INTO settings (key, value, updated_at, device_id) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at,
                     device_id = excluded.device_id",
                params![
                    record.key,
                    serde_json::to_string(&record.value).map_err(SyncError::local)?,
                    record.updated_at,
                    record.device_id
                ],
            )
            .map_err(SyncError::local)?;
        Ok(())
    }

    /// Records the settings the UI currently has. A key whose value changed gets `now` as its
    /// clock. A key seen for the first time gets clock 0 when it still holds its default, so a
    /// fresh device never overrides the account's settings with its defaults. Unknown keys and
    /// oversized values are ignored. Returns whether anything changed.
    ///
    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn publish_settings(
        &self,
        values: &Map<String, Value>,
        defaults: &Map<String, Value>,
        now: i64,
    ) -> Result<bool, SyncError> {
        let mut changed = false;
        for key in SYNCED_SETTING_KEYS {
            let Some(value) = values.get(*key) else {
                continue;
            };
            if serde_json::to_vec(value)
                .map(|bytes| bytes.len())
                .unwrap_or(usize::MAX)
                > MAX_SETTING_BYTES
            {
                continue;
            }
            let record = match self.setting(key)? {
                Some(existing) if existing.value == *value => continue,
                Some(_) => SettingRecord {
                    key: (*key).to_string(),
                    value: value.clone(),
                    updated_at: now,
                    device_id: String::new(),
                    deleted: false,
                },
                None => SettingRecord {
                    key: (*key).to_string(),
                    value: value.clone(),
                    updated_at: if defaults.get(*key) == Some(value) {
                        0
                    } else {
                        now
                    },
                    device_id: String::new(),
                    deleted: false,
                },
            };
            self.put_setting(&record)?;
            changed = true;
        }
        Ok(changed)
    }

    /// The synced settings as a key -> value object for the UI.
    ///
    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn settings_object(&self) -> Result<Map<String, Value>, SyncError> {
        Ok(self
            .settings()?
            .into_iter()
            .map(|record| (record.key, record.value))
            .collect())
    }

    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn own_tabs(&self) -> Result<Option<TabsRecord>, SyncError> {
        Ok(self
            .meta("own_tabs")?
            .and_then(|text| serde_json::from_str(&text).ok()))
    }

    /// Stores this device's tabs; returns whether they changed.
    ///
    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn publish_own_tabs(&self, record: &TabsRecord) -> Result<bool, SyncError> {
        if let Some(existing) = self.own_tabs()? {
            if existing.spaces == record.spaces && existing.device_name == record.device_name {
                return Ok(false);
            }
        }
        self.set_meta(
            "own_tabs",
            &serde_json::to_string(record).map_err(SyncError::local)?,
        )?;
        Ok(true)
    }

    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn remote_tabs(&self) -> Result<Vec<TabsRecord>, SyncError> {
        let mut statement = self
            .conn
            .prepare("SELECT record FROM remote_tabs ORDER BY device_id")
            .map_err(SyncError::local)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(SyncError::local)?;
        let mut out = Vec::new();
        for text in rows {
            if let Ok(record) = serde_json::from_str::<TabsRecord>(&text.map_err(SyncError::local)?)
            {
                out.push(record);
            }
        }
        Ok(out)
    }

    /// Keeps the newer of the stored and the given record for that device.
    ///
    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn put_remote_tabs(&self, record: &TabsRecord) -> Result<bool, SyncError> {
        let existing = self
            .remote_tabs()?
            .into_iter()
            .find(|tabs| tabs.device_id == record.device_id);
        if existing.is_some_and(|existing| {
            !newer(
                (record.updated_at, &record.device_id),
                (existing.updated_at, &existing.device_id),
            )
        }) {
            return Ok(false);
        }
        self.conn
            .execute(
                "INSERT INTO remote_tabs (device_id, record) VALUES (?1, ?2)
                 ON CONFLICT(device_id) DO UPDATE SET record = excluded.record",
                params![
                    record.device_id,
                    serde_json::to_string(record).map_err(SyncError::local)?
                ],
            )
            .map_err(SyncError::local)?;
        Ok(true)
    }

    /// Loads this device's persisted hybrid logical clock, binding it to `device_id`.
    ///
    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn hlc_clock(&self, device_id: &str) -> Result<HlcClock, SyncError> {
        let mut clock = match self.meta("hlc")? {
            Some(text) => serde_json::from_str(&text).unwrap_or_else(|_| HlcClock::new(device_id)),
            None => HlcClock::new(device_id),
        };
        if !device_id.is_empty() && clock.device_id != device_id {
            clock.device_id = device_id.to_string();
        }
        Ok(clock)
    }

    /// Persists this device's hybrid logical clock.
    ///
    /// # Errors
    /// [`SyncError::Local`] on a database failure.
    pub fn set_hlc_clock(&self, clock: &HlcClock) -> Result<(), SyncError> {
        let text = serde_json::to_string(clock).map_err(SyncError::local)?;
        self.set_meta("hlc", &text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal_synchronous_normal_and_batched_mirrors_update_cursor_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let state = SyncState::open(&SyncState::default_path(dir.path())).unwrap();

        let sync_mode: i64 = state
            .conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sync_mode, 1, "expected PRAGMA synchronous = NORMAL (1)");

        let batch: Vec<(String, String, i64, String)> = (0..1_000)
            .map(|i| {
                (
                    "history".to_string(),
                    format!("rec-{i}"),
                    i + 1,
                    format!("hash-{i}"),
                )
            })
            .collect();
        state.set_mirrors_batch(&batch, Some(500)).unwrap();

        assert_eq!(state.config().unwrap().cursor, 500);
        assert_eq!(
            state.mirror("history", "rec-0").unwrap(),
            Some((1, "hash-0".to_string()))
        );
        assert_eq!(
            state.mirror("history", "rec-999").unwrap(),
            Some((1_000, "hash-999".to_string()))
        );

        // Upserting existing mirrors with a lower cursor must not regress cursor.
        state
            .set_mirrors_batch(
                &[("history".into(), "rec-0".into(), 2, "hash-0-v2".into())],
                Some(250),
            )
            .unwrap();
        assert_eq!(state.config().unwrap().cursor, 500);
        assert_eq!(
            state.mirror("history", "rec-0").unwrap(),
            Some((2, "hash-0-v2".to_string()))
        );

        // Single-item API remains compatible.
        state.set_mirror("bookmarks", "bm-1", 7, "bm-hash").unwrap();
        assert_eq!(
            state.mirror("bookmarks", "bm-1").unwrap(),
            Some((7, "bm-hash".to_string()))
        );
    }

    #[test]
    fn set_mirrors_batch_empty_entries_only_advances_cursor_when_higher() {
        let dir = tempfile::tempdir().unwrap();
        let state = SyncState::open(&SyncState::default_path(dir.path())).unwrap();
        state.set_mirrors_batch(&[], None).unwrap();
        assert_eq!(state.config().unwrap().cursor, 0);
        state.set_mirrors_batch(&[], Some(42)).unwrap();
        assert_eq!(state.config().unwrap().cursor, 42);
        state.set_mirrors_batch(&[], Some(10)).unwrap();
        assert_eq!(state.config().unwrap().cursor, 42);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_sync_state_set_mirrors_batch_2k() {
        let dir = tempfile::tempdir().unwrap();
        let state = SyncState::open(&SyncState::default_path(dir.path())).unwrap();
        let batch: Vec<(String, String, i64, String)> = (0..2_000)
            .map(|i| {
                (
                    "history".to_string(),
                    format!("rec-{i}"),
                    i + 1,
                    format!("sha256-{i:064x}"),
                )
            })
            .collect();

        let start = std::time::Instant::now();
        state.set_mirrors_batch(&batch, Some(2_000)).unwrap();
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(state.config().unwrap().cursor, 2_000);
        println!(
            "10WH_BENCH sync_state_set_mirrors_batch_2k records={} elapsed_ms={:.2}",
            batch.len(),
            elapsed_ms
        );
    }
}
