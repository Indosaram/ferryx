//! SQLite WAL storage backend for [`super::machine_operation_journal::MachineOperationJournal`].
//!
//! Replaces full-file JSON rewrites with O(1) indexed row mutations in SQLite WAL mode:
//! - Power-loss durable commits (`begin`, `commit_spawn`, `complete`, `mark_unknown`,
//!   `save_session`, `pending_inputs`, `reconcile_with_companion`) run under
//!   `PRAGMA synchronous = FULL` inside `BEGIN IMMEDIATE` transactions.
//! - High-frequency live state (`record_journal` for agent stamps/observations and
//!   `update_session_metadata` for terminal title/cwd) runs under `PRAGMA synchronous = NORMAL`,
//!   surviving process crashes (`SIGKILL`, daemon restart, rolling handover) without `F_FULLFSYNC`
//!   stalls.
//! - On first open, a legacy `machine-operations.v1.json` is imported atomically into
//!   `machine-operations.v1.sqlite` and archived beside it as `machine-operations.v1.json.migrated`.

use super::machine_operation_journal::{classify_replay_kind, MachineSession, Record, ReplayClass};
use super::machine_protocol::{ExitMetadata, Operation, RemoteTerminalTarget, Session};
use crate::agent_control::events::{
    DurableObservation, ObservationHistory, SessionStamps, AGENT_EVENT_RETAIN,
};
use crate::agent_control::pending_input::PendingInput;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Retention horizon for completed operation receipts before becoming `ResultExpired` tombstones.
pub const COMPLETED_RECORD_TTL_SECS: u64 = 7 * 86_400;
/// Maximum number of active (non-`ResultExpired`) operation records allowed.
pub const MAX_ACTIVE_RECORDS: usize = 10_000;
/// Maximum number of `ResultExpired` tombstones retained; oldest are pruned first.
pub const MAX_EXPIRED_TOMBSTONES: usize = 500;
/// Retention window for exited sessions in `sessions`.
pub const EXITED_SESSION_TTL_SECS: u64 = 7 * 86_400;
/// Maximum number of exited sessions retained (newest first).
pub const MAX_EXITED_SESSIONS: usize = 64;
/// How long an answered or vanished pending-input card is kept after settlement.
pub const RESOLVED_PENDING_INPUT_TTL_SECS: u64 = 24 * 60 * 60;
/// At most this many settled pending-input cards are kept, newest first.
pub const RESOLVED_PENDING_INPUT_KEEP: usize = 100;

const META_SESSION_REVISION: &str = "session_revision";
const META_SCHEMA: &str = "schema";
const META_OBS_INSTANCE: &str = "obs_instance";
const META_OBS_HEAD: &str = "obs_head";
const META_OBS_EVICTED_THROUGH: &str = "obs_evicted_through";

/// Derives the SQLite WAL path for a journal path (e.g. `machine-operations.v1.json` ->
/// `machine-operations.v1.sqlite`).
pub fn sqlite_path_for(path: &Path) -> PathBuf {
    if path.extension().and_then(|e| e.to_str()) == Some("sqlite") {
        path.to_path_buf()
    } else {
        path.with_extension("sqlite")
    }
}

/// Derives the migrated backup path for a legacy JSON file (`*.json` -> `*.json.migrated`).
pub fn migrated_backup_path_for(legacy_path: &Path) -> PathBuf {
    let mut os = legacy_path.as_os_str().to_os_string();
    os.push(".migrated");
    PathBuf::from(os)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyStore {
    version: u32,
    records: BTreeMap<String, Record>,
    #[serde(default)]
    sessions: BTreeMap<String, MachineSession>,
    #[serde(default)]
    session_revision: u64,
    #[serde(default)]
    schema: u32,
    #[serde(default)]
    pending_inputs: BTreeMap<String, PendingInput>,
    #[serde(default, skip_serializing_if = "ObservationHistory::is_empty")]
    observation_history: ObservationHistory,
    #[serde(default)]
    agent_stamps: BTreeMap<String, SessionStamps>,
}

pub fn operation_state_tag(operation: &Operation) -> &'static str {
    match operation {
        Operation::Pending { .. } => "pending",
        Operation::Completed { .. } => "completed",
        Operation::OutcomeUnknown { .. } => "outcomeUnknown",
        Operation::ResultExpired { .. } => "resultExpired",
    }
}

pub fn extract_target_session_id(kind: &str, resource: &str) -> Option<String> {
    if kind != "createSession" {
        return None;
    }
    serde_json::from_str::<RemoteTerminalTarget>(resource)
        .ok()
        .map(|target| target.session_id)
}

fn ensure_private_parent(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if !parent.as_os_str().is_empty() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(parent).map_err(|error| {
            tracing::warn!(%error, path = %parent.display(), "machine journal parent dir failed");
            "MACHINE_SERVICE_UNAVAILABLE".to_string()
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            tracing::warn!(path = %path.display(), "refusing symlinked machine journal path");
            Err("MACHINE_SERVICE_UNAVAILABLE".into())
        }
        Ok(meta) if meta.is_dir() => {
            tracing::warn!(path = %path.display(), "machine journal path is a directory");
            Err("MACHINE_SERVICE_UNAVAILABLE".into())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "machine journal metadata check failed");
            Err("MACHINE_SERVICE_UNAVAILABLE".into())
        }
    }
}

fn restrict_db_permissions(db_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(0o600);
        let _ = std::fs::set_permissions(db_path, mode.clone());
        for suffix in ["-wal", "-shm"] {
            let mut side = db_path.as_os_str().to_os_string();
            side.push(suffix);
            let side_path = PathBuf::from(side);
            if side_path.exists() {
                let _ = std::fs::set_permissions(&side_path, mode.clone());
            }
        }
    }
    #[cfg(not(unix))]
    let _ = db_path;
}

fn init_schema(conn: &Connection) -> Result<(), String> {
    conn.busy_timeout(Duration::from_secs(5)).map_err(|error| {
        tracing::warn!(%error, "machine journal busy_timeout failed");
        "MACHINE_SERVICE_UNAVAILABLE".to_string()
    })?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA foreign_keys = OFF;

         CREATE TABLE IF NOT EXISTS meta (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS records (
             slot TEXT PRIMARY KEY,
             device_id TEXT NOT NULL,
             request_id TEXT NOT NULL,
             kind TEXT NOT NULL,
             digest TEXT NOT NULL,
             resource TEXT NOT NULL,
             target_session_id TEXT,
             created_at INTEGER NOT NULL,
             completed_at INTEGER,
             status INTEGER NOT NULL,
             outcome_summary TEXT,
             operation_state TEXT NOT NULL,
             operation_json TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_records_target_session
             ON records(target_session_id) WHERE target_session_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_records_state_completed
             ON records(operation_state, completed_at);

         CREATE TABLE IF NOT EXISTS sessions (
             session_id TEXT PRIMARY KEY,
             creator_device TEXT NOT NULL,
             session_json TEXT NOT NULL,
             exit_json TEXT,
             running INTEGER NOT NULL,
             updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_sessions_running_updated
             ON sessions(running, updated_at);

         CREATE TABLE IF NOT EXISTS pending_inputs (
             slot TEXT PRIMARY KEY,
             prompt_id TEXT NOT NULL,
             session_id TEXT NOT NULL,
             is_open INTEGER NOT NULL,
             resolved_at INTEGER,
             payload_json TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_pending_inputs_prompt ON pending_inputs(prompt_id);
         CREATE INDEX IF NOT EXISTS idx_pending_inputs_open
             ON pending_inputs(is_open) WHERE is_open = 1;

         CREATE TABLE IF NOT EXISTS agent_stamps (
             session_id TEXT PRIMARY KEY,
             payload_json TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS observation_rows (
             seq INTEGER PRIMARY KEY,
             session_id TEXT NOT NULL,
             instance TEXT NOT NULL,
             payload_json TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_observation_rows_session
             ON observation_rows(session_id);",
    )
    .map_err(|error| {
        tracing::warn!(%error, "machine journal schema initialization failed");
        "MACHINE_SERVICE_UNAVAILABLE".to_string()
    })?;
    Ok(())
}

fn meta_get(conn: &Connection, key: &str) -> Result<Option<String>, String> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
        row.get(0)
    })
    .optional()
    .map_err(|error| {
        tracing::warn!(%error, key, "machine journal meta read failed");
        "MACHINE_SERVICE_UNAVAILABLE".to_string()
    })
}

fn meta_set(tx: &Transaction<'_>, key: &str, value: &str) -> Result<(), String> {
    tx.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(|error| {
        tracing::warn!(%error, key, "machine journal meta write failed");
        "MACHINE_SERVICE_UNAVAILABLE".to_string()
    })?;
    Ok(())
}

fn meta_delete(tx: &Transaction<'_>, key: &str) -> Result<(), String> {
    tx.execute("DELETE FROM meta WHERE key = ?1", [key])
        .map_err(|error| {
            tracing::warn!(%error, key, "machine journal meta delete failed");
            "MACHINE_SERVICE_UNAVAILABLE".to_string()
        })?;
    Ok(())
}

fn data_version(conn: &Connection) -> Result<i64, String> {
    conn.query_row("PRAGMA data_version", [], |row| row.get(0))
        .map_err(|error| {
            tracing::warn!(%error, "machine journal data_version read failed");
            "MACHINE_SERVICE_UNAVAILABLE".to_string()
        })
}

pub struct SqliteStore {
    db_path: PathBuf,
    conn: Connection,
    /// Slots found in `pending` state at startup whose `ReplayClass` is unsafe
    /// (`DispatchedInput` / `ExternalSideEffect`). Projected as `OutcomeUnknown` on reads
    /// without mutating disk on read-only open, matching the legacy JSON recovery contract.
    startup_unknown_slots: HashSet<String>,
    /// Cached `(PRAGMA data_version, agent_stamps)` so unchanged `record_journal` batches skip
    /// SQLite writes while automatically detecting cross-connection writes.
    stamps_cache: Option<(i64, BTreeMap<String, SessionStamps>)>,
}

impl SqliteStore {
    /// Opens an existing SQLite DB, or migrates a legacy JSON file into a new SQLite DB, or
    /// creates a fresh DB when `create_if_missing` is true.
    ///
    /// Returns `Ok(None)` when `create_if_missing` is false and neither file exists yet (so
    /// read-only opens never create files on disk).
    pub fn open(
        legacy_path: &Path,
        db_path: &Path,
        create_if_missing: bool,
    ) -> Result<Option<Self>, String> {
        let db_exists = match std::fs::symlink_metadata(db_path) {
            Ok(meta) if meta.file_type().is_symlink() || meta.is_dir() => {
                return Err("MACHINE_SERVICE_UNAVAILABLE".into());
            }
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => return Err("MACHINE_SERVICE_UNAVAILABLE".into()),
        };

        let legacy_exists = if legacy_path != db_path {
            match std::fs::symlink_metadata(legacy_path) {
                Ok(meta) if meta.is_dir() => {
                    if !db_exists {
                        return Err("MACHINE_SERVICE_UNAVAILABLE".into());
                    }
                    false
                }
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => return Err("MACHINE_SERVICE_UNAVAILABLE".into()),
            }
        } else {
            false
        };

        if !db_exists && !legacy_exists && !create_if_missing {
            return Ok(None);
        }

        if !db_exists && legacy_exists {
            return Self::migrate_legacy(legacy_path, db_path).map(Some);
        }

        ensure_private_parent(db_path)?;
        reject_symlink(db_path)?;
        let conn = Connection::open(db_path).map_err(|error| {
            tracing::warn!(%error, path = %db_path.display(), "machine journal sqlite open failed");
            "MACHINE_SERVICE_UNAVAILABLE".to_string()
        })?;
        init_schema(&conn)?;
        restrict_db_permissions(db_path);

        // Ensure baseline meta defaults exist on newly created DBs.
        if meta_get(&conn, META_SCHEMA)?.is_none() {
            let mut store = Self {
                db_path: db_path.to_path_buf(),
                conn,
                startup_unknown_slots: HashSet::new(),
                stamps_cache: None,
            };
            let step = crate::agent_control::pending_input::schema_step();
            store.normal_tx(|tx| {
                meta_set(tx, META_SCHEMA, &step.to_string())?;
                if tx
                    .query_row(
                        "SELECT value FROM meta WHERE key = ?1",
                        [META_SESSION_REVISION],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?
                    .is_none()
                {
                    meta_set(tx, META_SESSION_REVISION, "0")?;
                }
                Ok(())
            })?;
            return Ok(Some(store));
        }

        let startup_unknown_slots = Self::scan_unsafe_pending_slots(&conn)?;
        Ok(Some(Self {
            db_path: db_path.to_path_buf(),
            conn,
            startup_unknown_slots,
            stamps_cache: None,
        }))
    }

    fn scan_unsafe_pending_slots(conn: &Connection) -> Result<HashSet<String>, String> {
        let mut stmt = conn
            .prepare("SELECT slot, kind FROM records WHERE operation_state = 'pending'")
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let mut slots = HashSet::new();
        for row in rows {
            let (slot, kind) = row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            if matches!(
                classify_replay_kind(&kind),
                ReplayClass::DispatchedInput | ReplayClass::ExternalSideEffect
            ) {
                slots.insert(slot);
            }
        }
        Ok(slots)
    }

    fn migrate_legacy(legacy_path: &Path, db_path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(legacy_path).map_err(|error| {
            tracing::warn!(%error, path = %legacy_path.display(), "legacy machine journal read failed");
            "MACHINE_SERVICE_UNAVAILABLE".to_string()
        })?;
        let mut legacy: LegacyStore = serde_json::from_slice(&bytes).map_err(|error| {
            tracing::warn!(%error, path = %legacy_path.display(), "legacy machine journal parse failed");
            "MACHINE_SERVICE_UNAVAILABLE".to_string()
        })?;
        if legacy.version != 1 {
            return Err("MACHINE_SERVICE_UNAVAILABLE".into());
        }
        let step = legacy
            .schema
            .max(crate::agent_control::pending_input::schema_step());
        legacy.schema = step;

        let mut startup_unknown_slots = HashSet::new();
        for (slot, record) in &mut legacy.records {
            if matches!(record.operation, Operation::Pending { .. })
                && matches!(
                    classify_replay_kind(&record.kind),
                    ReplayClass::DispatchedInput | ReplayClass::ExternalSideEffect
                )
            {
                record.operation = Operation::OutcomeUnknown {
                    request_id: record.request_id.clone(),
                };
                startup_unknown_slots.insert(slot.clone());
            }
        }

        ensure_private_parent(db_path)?;
        reject_symlink(db_path)?;
        let conn = Connection::open(db_path).map_err(|error| {
            tracing::warn!(%error, path = %db_path.display(), "machine journal sqlite open failed during migration");
            "MACHINE_SERVICE_UNAVAILABLE".to_string()
        })?;
        init_schema(&conn)?;
        restrict_db_permissions(db_path);

        let mut store = Self {
            db_path: db_path.to_path_buf(),
            conn,
            startup_unknown_slots,
            stamps_cache: None,
        };

        let import_result = store.durable_tx(|tx| {
            // Re-check inside exclusive write tx in case another process migrated first.
            let already_migrated = tx
                .query_row(
                    "SELECT value FROM meta WHERE key = ?1",
                    [META_SCHEMA],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?
                .is_some();
            if already_migrated {
                return Ok(());
            }

            meta_set(tx, META_SCHEMA, &legacy.schema.to_string())?;
            meta_set(
                tx,
                META_SESSION_REVISION,
                &legacy.session_revision.to_string(),
            )?;

            for (slot, record) in &legacy.records {
                upsert_record_tx(tx, slot, record)?;
            }

            let mut merged_stamps: BTreeMap<String, SessionStamps> = BTreeMap::new();
            for (session_id, ms) in &legacy.sessions {
                if let Some(stamps) = &ms.agent_stamps {
                    merged_stamps.insert(session_id.clone(), stamps.clone());
                }
                let mut clean = ms.clone();
                clean.agent_stamps = None;
                upsert_session_tx(tx, session_id, &clean, 0)?;
            }
            merged_stamps.extend(legacy.agent_stamps.clone());
            for (session_id, stamps) in &merged_stamps {
                upsert_agent_stamp_tx(tx, session_id, stamps)?;
            }

            for (slot, input) in &legacy.pending_inputs {
                upsert_pending_input_tx(tx, slot, input)?;
            }

            if !legacy.observation_history.is_empty() {
                if let Some(instance) = &legacy.observation_history.instance {
                    meta_set(tx, META_OBS_INSTANCE, instance)?;
                }
                meta_set(
                    tx,
                    META_OBS_HEAD,
                    &legacy.observation_history.head.to_string(),
                )?;
                meta_set(
                    tx,
                    META_OBS_EVICTED_THROUGH,
                    &legacy.observation_history.evicted_through.to_string(),
                )?;
                for row in &legacy.observation_history.retained {
                    insert_observation_row_tx(tx, row)?;
                }
            }
            Ok(())
        });

        if let Err(err) = import_result {
            drop(store);
            let _ = std::fs::remove_file(db_path);
            return Err(err);
        }

        // Archive the legacy JSON file as a one-time backup (best-effort; never clobbers an
        // existing backup file).
        let backup = migrated_backup_path_for(legacy_path);
        if !backup.exists() {
            if let Err(error) = std::fs::rename(legacy_path, &backup) {
                tracing::debug!(
                    %error,
                    from = %legacy_path.display(),
                    to = %backup.display(),
                    "legacy machine journal backup rename skipped"
                );
            }
        }
        tracing::info!(
            records = legacy.records.len(),
            sessions = legacy.sessions.len(),
            db = %db_path.display(),
            "migrated legacy machine operation journal to SQLite WAL"
        );
        Ok(store)
    }

    /// Runs `work` in an immediate transaction with `PRAGMA synchronous = FULL` so the commit
    /// survives sudden power loss as well as process crashes. Restores `synchronous = NORMAL`
    /// unconditionally before returning.
    pub fn durable_tx<T>(
        &mut self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        self.conn
            .execute_batch("PRAGMA synchronous = FULL;")
            .map_err(|error| {
                tracing::warn!(%error, "machine journal PRAGMA synchronous=FULL failed");
                "MACHINE_SERVICE_UNAVAILABLE".to_string()
            })?;
        let outcome = (|| {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|error| {
                    tracing::warn!(%error, "machine journal BEGIN IMMEDIATE failed");
                    "MACHINE_SERVICE_UNAVAILABLE".to_string()
                })?;
            let value = work(&tx)?;
            tx.commit().map_err(|error| {
                tracing::warn!(%error, "machine journal commit failed");
                "MACHINE_SERVICE_UNAVAILABLE".to_string()
            })?;
            Ok(value)
        })();
        let _ = self.conn.execute_batch("PRAGMA synchronous = NORMAL;");
        restrict_db_permissions(&self.db_path);
        outcome
    }

    /// Runs `work` in an immediate transaction under `PRAGMA synchronous = NORMAL` (process-crash
    /// safe in WAL mode, ~0.1-0.3 ms without per-commit `F_FULLFSYNC`).
    pub fn normal_tx<T>(
        &mut self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                tracing::warn!(%error, "machine journal BEGIN IMMEDIATE (normal) failed");
                "MACHINE_SERVICE_UNAVAILABLE".to_string()
            })?;
        let value = work(&tx)?;
        tx.commit().map_err(|error| {
            tracing::warn!(%error, "machine journal commit (normal) failed");
            "MACHINE_SERVICE_UNAVAILABLE".to_string()
        })?;
        restrict_db_permissions(&self.db_path);
        Ok(value)
    }

    pub fn schema_step(&self) -> Result<u32, String> {
        let stored = meta_get(&self.conn, META_SCHEMA)?
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        Ok(stored.max(crate::agent_control::pending_input::schema_step()))
    }

    pub fn session_revision(&self) -> Result<u64, String> {
        Ok(meta_get(&self.conn, META_SESSION_REVISION)?
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0))
    }

    pub fn get_record(&self, slot: &str) -> Result<Option<Record>, String> {
        let mut record = load_record_conn(&self.conn, slot)?;
        if let Some(ref mut r) = record {
            if matches!(r.operation, Operation::Pending { .. })
                && self.startup_unknown_slots.contains(slot)
            {
                r.operation = Operation::OutcomeUnknown {
                    request_id: r.request_id.clone(),
                };
            }
        }
        Ok(record)
    }

    pub fn mark_slot_resolved(&mut self, slot: &str) {
        self.startup_unknown_slots.remove(slot);
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<MachineSession>, String> {
        let row = self
            .conn
            .query_row(
                "SELECT s.creator_device, s.session_json, s.exit_json, a.payload_json
                 FROM sessions s
                 LEFT JOIN agent_stamps a ON a.session_id = s.session_id
                 WHERE s.session_id = ?1",
                [session_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        row.map(decode_machine_session).transpose()
    }

    pub fn list_sessions(&self) -> Result<Vec<MachineSession>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.creator_device, s.session_json, s.exit_json, a.payload_json
                 FROM sessions s
                 LEFT JOIN agent_stamps a ON a.session_id = s.session_id
                 ORDER BY s.session_id ASC",
            )
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let mut out = Vec::new();
        for row in rows {
            let tuple = row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            out.push(decode_machine_session(tuple)?);
        }
        Ok(out)
    }

    pub fn owns_session(&self, id: &str) -> Result<bool, String> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM sessions WHERE session_id = ?1
                 UNION ALL
                 SELECT 1 FROM records WHERE target_session_id = ?1
                 LIMIT 1",
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        Ok(found.is_some())
    }

    pub fn count_owned_sessions(&self, ids: &[String]) -> Result<usize, String> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut owned = HashSet::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT session_id FROM sessions")
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            for row in rows {
                owned.insert(row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?);
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT DISTINCT target_session_id FROM records WHERE target_session_id IS NOT NULL",
                )
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            for row in rows {
                owned.insert(row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?);
            }
        }
        Ok(ids.iter().filter(|id| owned.contains(*id)).count())
    }

    pub fn load_agent_stamps(&self) -> Result<BTreeMap<String, SessionStamps>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT session_id, payload_json FROM agent_stamps ORDER BY session_id ASC")
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let mut map = BTreeMap::new();
        for row in rows {
            let (id, json) = row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            let stamps: SessionStamps = serde_json::from_str(&json)
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            map.insert(id, stamps);
        }
        Ok(map)
    }

    /// Returns cached agent stamps when `PRAGMA data_version` has not changed since the last load,
    /// and notifies `on_refresh` when a cross-connection write invalidated the cache.
    pub fn cached_agent_stamps(
        &mut self,
        on_refresh: impl FnOnce(),
    ) -> Result<&BTreeMap<String, SessionStamps>, String> {
        let ver = data_version(&self.conn)?;
        let stale = match &self.stamps_cache {
            Some((cached_ver, _)) => *cached_ver != ver,
            None => true,
        };
        if stale {
            if self.stamps_cache.is_some() {
                on_refresh();
            }
            let loaded = self.load_agent_stamps()?;
            self.stamps_cache = Some((ver, loaded));
        }
        Ok(&self.stamps_cache.as_ref().expect("populated").1)
    }

    pub fn update_stamps_cache_after_write(&mut self, map: BTreeMap<String, SessionStamps>) {
        if let Ok(ver) = data_version(&self.conn) {
            self.stamps_cache = Some((ver, map));
        } else {
            self.stamps_cache = None;
        }
    }

    pub fn invalidate_stamps_cache(&mut self) {
        self.stamps_cache = None;
    }

    pub fn load_observation_history(&self) -> Result<ObservationHistory, String> {
        load_observation_history_conn(&self.conn)
    }

    pub fn list_pending_inputs(&self) -> Result<BTreeMap<String, PendingInput>, String> {
        load_pending_inputs_conn(&self.conn)
    }

    pub fn open_pending_inputs(&self) -> Result<Vec<PendingInput>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT payload_json FROM pending_inputs WHERE is_open = 1")
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let mut open = Vec::new();
        for row in rows {
            let json = row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            let input: PendingInput = serde_json::from_str(&json)
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            if input.is_open() {
                open.push(input);
            }
        }
        open.sort_by_key(|input| (input.opened_at, input.prompt_id.clone()));
        Ok(open)
    }

    pub fn pending_inputs_by_prompt(
        &self,
        prompt_id: &str,
    ) -> Result<Vec<(String, PendingInput)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT slot, payload_json FROM pending_inputs WHERE prompt_id = ?1 ORDER BY slot ASC",
            )
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let rows = stmt
            .query_map([prompt_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let mut out = Vec::new();
        for row in rows {
            let (slot, json) = row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            let input: PendingInput = serde_json::from_str(&json)
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            out.push((slot, input));
        }
        Ok(out)
    }

    pub fn pending_input_at_slot(&self, slot: &str) -> Result<Option<PendingInput>, String> {
        let row = self
            .conn
            .query_row(
                "SELECT payload_json FROM pending_inputs WHERE slot = ?1",
                [slot],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        row.map(|json| {
            serde_json::from_str(&json).map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())
        })
        .transpose()
    }

    pub fn list_records_for_reconcile(&self) -> Result<Vec<(String, Record)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT slot, device_id, request_id, kind, digest, resource,
                        created_at, completed_at, status, outcome_summary, operation_json
                 FROM records ORDER BY slot ASC",
            )
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let rows = stmt
            .query_map([], decode_record_row)
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let mut out = Vec::new();
        for row in rows {
            let (slot, mut record) = row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            if matches!(record.operation, Operation::Pending { .. })
                && self.startup_unknown_slots.contains(&slot)
            {
                record.operation = Operation::OutcomeUnknown {
                    request_id: record.request_id.clone(),
                };
            }
            out.push((slot, record));
        }
        Ok(out)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_record_completed_at(&mut self, slot: &str, completed_at: u64) -> Result<(), String> {
        self.durable_tx(|tx| {
            tx.execute(
                "UPDATE records SET completed_at = ?1 WHERE slot = ?2",
                params![completed_at as i64, slot],
            )
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            Ok(())
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_all_completed_at(&mut self, completed_at: u64) -> Result<(), String> {
        self.durable_tx(|tx| {
            tx.execute(
                "UPDATE records SET completed_at = ?1",
                params![completed_at as i64],
            )
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            Ok(())
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn count_records_by_state(&self, state: &str) -> Result<usize, String> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM records WHERE operation_state = ?1",
                [state],
                |row| row.get(0),
            )
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        Ok(count.max(0) as usize)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn count_sessions_by_running(&self, running: bool) -> Result<usize, String> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE running = ?1",
                [if running { 1i64 } else { 0i64 }],
                |row| row.get(0),
            )
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        Ok(count.max(0) as usize)
    }
}

fn decode_record_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, Record)> {
    let slot: String = row.get(0)?;
    let device_id: String = row.get(1)?;
    let request_id: String = row.get(2)?;
    let kind: String = row.get(3)?;
    let digest: String = row.get(4)?;
    let resource: String = row.get(5)?;
    let created_at: i64 = row.get(6)?;
    let completed_at: Option<i64> = row.get(7)?;
    let status: i64 = row.get(8)?;
    let outcome_summary: Option<String> = row.get(9)?;
    let operation_json: String = row.get(10)?;
    let operation: Operation = match serde_json::from_str::<Operation>(&operation_json) {
        Ok(op) => op,
        Err(orig_err) => {
            // `Operation`'s wire deserializer enforces UUID `requestId`; internal or test callers
            // that recorded a non-UUID `request_id` directly through `journal.begin(...)` must
            // still round-trip cleanly just as the previous in-memory store allowed.
            let value: serde_json::Value =
                serde_json::from_str(&operation_json).map_err(|_| {
                    rusqlite::Error::FromSqlConversionFailure(
                        10,
                        rusqlite::types::Type::Text,
                        Box::new(orig_err),
                    )
                })?;
            let state = value.get("state").and_then(serde_json::Value::as_str);
            let stored_req = value
                .get("requestId")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(&request_id)
                .to_string();
            match state {
                Some("pending") => Operation::Pending {
                    request_id: stored_req,
                },
                Some("outcomeUnknown") => Operation::OutcomeUnknown {
                    request_id: stored_req,
                },
                Some("resultExpired") => Operation::ResultExpired {
                    request_id: stored_req,
                },
                Some("completed") => {
                    let outcome: super::machine_protocol::OperationOutcome =
                        serde_json::from_value(
                            value
                                .get("outcome")
                                .cloned()
                                .unwrap_or(serde_json::Value::Null),
                        )
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                10,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?;
                    Operation::Completed {
                        request_id: stored_req,
                        outcome: Box::new(outcome),
                    }
                }
                _ => {
                    return Err(rusqlite::Error::FromSqlConversionFailure(
                        10,
                        rusqlite::types::Type::Text,
                        Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "invalid operation state",
                        )),
                    ));
                }
            }
        }
    };
    Ok((
        slot,
        Record {
            device_id,
            request_id,
            kind,
            digest,
            resource,
            created_at: created_at.max(0) as u64,
            completed_at: completed_at.map(|v| v.max(0) as u64),
            status: u16::try_from(status).unwrap_or(500),
            operation,
            outcome_summary,
        },
    ))
}

pub fn load_record_conn(conn: &Connection, slot: &str) -> Result<Option<Record>, String> {
    conn.query_row(
        "SELECT slot, device_id, request_id, kind, digest, resource,
                created_at, completed_at, status, outcome_summary, operation_json
         FROM records WHERE slot = ?1",
        [slot],
        decode_record_row,
    )
    .optional()
    .map(|opt| opt.map(|(_, r)| r))
    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())
}

fn decode_machine_session(
    (creator_device, session_json, exit_json, stamps_json): (
        String,
        String,
        Option<String>,
        Option<String>,
    ),
) -> Result<MachineSession, String> {
    let session: Session = serde_json::from_str(&session_json)
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    let exit: Option<ExitMetadata> = exit_json
        .map(|raw| serde_json::from_str(&raw))
        .transpose()
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    let agent_stamps: Option<SessionStamps> = stamps_json
        .map(|raw| serde_json::from_str(&raw))
        .transpose()
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    Ok(MachineSession {
        creator_device,
        session,
        exit,
        agent_stamps,
    })
}

pub fn upsert_record_tx(tx: &Transaction<'_>, slot: &str, record: &Record) -> Result<(), String> {
    let state_tag = operation_state_tag(&record.operation);
    let op_json =
        serde_json::to_string(&record.operation).map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
    let target_session_id = extract_target_session_id(&record.kind, &record.resource);
    tx.execute(
        "INSERT INTO records (
             slot, device_id, request_id, kind, digest, resource, target_session_id,
             created_at, completed_at, status, outcome_summary, operation_state, operation_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(slot) DO UPDATE SET
             device_id = excluded.device_id,
             request_id = excluded.request_id,
             kind = excluded.kind,
             digest = excluded.digest,
             resource = excluded.resource,
             target_session_id = excluded.target_session_id,
             created_at = excluded.created_at,
             completed_at = excluded.completed_at,
             status = excluded.status,
             outcome_summary = excluded.outcome_summary,
             operation_state = excluded.operation_state,
             operation_json = excluded.operation_json",
        params![
            slot,
            record.device_id,
            record.request_id,
            record.kind,
            record.digest,
            record.resource,
            target_session_id,
            record.created_at as i64,
            record.completed_at.map(|v| v as i64),
            i64::from(record.status),
            record.outcome_summary,
            state_tag,
            op_json,
        ],
    )
    .map_err(|error| {
        tracing::warn!(%error, slot, "machine journal record upsert failed");
        "MACHINE_SERVICE_UNAVAILABLE".to_string()
    })?;
    Ok(())
}

pub fn upsert_session_tx(
    tx: &Transaction<'_>,
    session_id: &str,
    ms: &MachineSession,
    updated_at: u64,
) -> Result<(), String> {
    let session_json =
        serde_json::to_string(&ms.session).map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
    let exit_json = ms
        .exit
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
    let running = if ms.exit.is_none() && ms.session.running {
        1i64
    } else {
        0i64
    };
    tx.execute(
        "INSERT INTO sessions (
             session_id, creator_device, session_json, exit_json, running, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(session_id) DO UPDATE SET
             creator_device = excluded.creator_device,
             session_json = excluded.session_json,
             exit_json = excluded.exit_json,
             running = excluded.running,
             updated_at = excluded.updated_at",
        params![
            session_id,
            ms.creator_device,
            session_json,
            exit_json,
            running,
            updated_at as i64,
        ],
    )
    .map_err(|error| {
        tracing::warn!(%error, session_id, "machine journal session upsert failed");
        "MACHINE_SERVICE_UNAVAILABLE".to_string()
    })?;
    Ok(())
}

pub fn bump_session_revision_tx(tx: &Transaction<'_>) -> Result<u64, String> {
    let current = tx
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_SESSION_REVISION],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let next = current.checked_add(1).ok_or("CAPACITY_EXCEEDED")?;
    meta_set(tx, META_SESSION_REVISION, &next.to_string())?;
    Ok(next)
}

pub fn upsert_agent_stamp_tx(
    tx: &Transaction<'_>,
    session_id: &str,
    stamps: &SessionStamps,
) -> Result<(), String> {
    let json = serde_json::to_string(stamps).map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
    tx.execute(
        "INSERT INTO agent_stamps (session_id, payload_json) VALUES (?1, ?2)
         ON CONFLICT(session_id) DO UPDATE SET payload_json = excluded.payload_json",
        params![session_id, json],
    )
    .map_err(|error| {
        tracing::warn!(%error, session_id, "machine journal agent_stamps upsert failed");
        "MACHINE_SERVICE_UNAVAILABLE".to_string()
    })?;
    Ok(())
}

pub fn delete_agent_stamp_tx(tx: &Transaction<'_>, session_id: &str) -> Result<bool, String> {
    let deleted = tx
        .execute(
            "DELETE FROM agent_stamps WHERE session_id = ?1",
            [session_id],
        )
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    Ok(deleted > 0)
}

pub fn upsert_pending_input_tx(
    tx: &Transaction<'_>,
    slot: &str,
    input: &PendingInput,
) -> Result<(), String> {
    let json = serde_json::to_string(input).map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
    let is_open = if input.is_open() { 1i64 } else { 0i64 };
    let resolved_at = input.resolution.as_ref().map(|r| r.at as i64);
    tx.execute(
        "INSERT INTO pending_inputs (slot, prompt_id, session_id, is_open, resolved_at, payload_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(slot) DO UPDATE SET
             prompt_id = excluded.prompt_id,
             session_id = excluded.session_id,
             is_open = excluded.is_open,
             resolved_at = excluded.resolved_at,
             payload_json = excluded.payload_json",
        params![
            slot,
            input.prompt_id,
            input.session_id,
            is_open,
            resolved_at,
            json,
        ],
    )
    .map_err(|error| {
        tracing::warn!(%error, slot, "machine journal pending_inputs upsert failed");
        "MACHINE_SERVICE_UNAVAILABLE".to_string()
    })?;
    Ok(())
}

pub fn delete_pending_input_tx(tx: &Transaction<'_>, slot: &str) -> Result<(), String> {
    tx.execute("DELETE FROM pending_inputs WHERE slot = ?1", [slot])
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    Ok(())
}

pub fn prune_resolved_pending_inputs_tx(tx: &Transaction<'_>, now: u64) -> Result<(), String> {
    let cutoff = now.saturating_sub(RESOLVED_PENDING_INPUT_TTL_SECS) as i64;
    tx.execute(
        "DELETE FROM pending_inputs WHERE resolved_at IS NOT NULL AND resolved_at <= ?1",
        [cutoff],
    )
    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    tx.execute(
        "DELETE FROM pending_inputs
         WHERE resolved_at IS NOT NULL
           AND slot NOT IN (
               SELECT slot FROM pending_inputs
               WHERE resolved_at IS NOT NULL
               ORDER BY resolved_at DESC, slot DESC
               LIMIT ?1
           )",
        [RESOLVED_PENDING_INPUT_KEEP as i64],
    )
    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    Ok(())
}

pub fn expire_and_prune_records_tx(tx: &Transaction<'_>, now: u64) -> Result<(), String> {
    let expire_before = now.saturating_sub(COMPLETED_RECORD_TTL_SECS) as i64;
    let expired_rows: Vec<(String, String)> = {
        let mut stmt = tx
            .prepare(
                "SELECT slot, request_id FROM records
                 WHERE operation_state = 'completed'
                   AND completed_at IS NOT NULL
                   AND completed_at <= ?1",
            )
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let rows = stmt
            .query_map([expire_before], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let mut collected = Vec::new();
        for row in rows {
            collected.push(row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?);
        }
        collected
    };
    for (slot, request_id) in expired_rows {
        let expired = Operation::ResultExpired { request_id };
        let op_json = serde_json::to_string(&expired).map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
        tx.execute(
            "UPDATE records SET operation_state = 'resultExpired', operation_json = ?1
             WHERE slot = ?2",
            params![op_json, slot],
        )
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    }

    // Bound `ResultExpired` tombstones to keep DB compact while retaining recent dedup proof.
    let tombstone_count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM records WHERE operation_state = 'resultExpired'",
            [],
            |row| row.get(0),
        )
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    if tombstone_count > MAX_EXPIRED_TOMBSTONES as i64 {
        let excess = tombstone_count - MAX_EXPIRED_TOMBSTONES as i64;
        tx.execute(
            "DELETE FROM records WHERE slot IN (
                 SELECT slot FROM records
                 WHERE operation_state = 'resultExpired'
                 ORDER BY COALESCE(completed_at, created_at) ASC, slot ASC
                 LIMIT ?1
             )",
            [excess],
        )
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    }
    Ok(())
}

pub fn check_record_capacity_tx(tx: &Transaction<'_>) -> Result<(), String> {
    let active_count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM records WHERE operation_state != 'resultExpired'",
            [],
            |row| row.get(0),
        )
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    if active_count >= MAX_ACTIVE_RECORDS as i64 {
        return Err("CAPACITY_EXCEEDED".into());
    }
    Ok(())
}

pub fn prune_exited_sessions_tx(tx: &Transaction<'_>, now: u64) -> Result<(), String> {
    let cutoff = now.saturating_sub(EXITED_SESSION_TTL_SECS) as i64;
    let to_prune: Vec<String> = {
        let mut stmt = tx
            .prepare(
                "SELECT session_id FROM sessions
                 WHERE running = 0
                   AND (
                       (updated_at > 0 AND updated_at <= ?1)
                       OR session_id NOT IN (
                           SELECT session_id FROM sessions
                           WHERE running = 0
                           ORDER BY updated_at DESC, session_id DESC
                           LIMIT ?2
                       )
                   )",
            )
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let rows = stmt
            .query_map(params![cutoff, MAX_EXITED_SESSIONS as i64], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?);
        }
        ids
    };
    for id in to_prune {
        tx.execute("DELETE FROM sessions WHERE session_id = ?1", [&id])
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        tx.execute("DELETE FROM agent_stamps WHERE session_id = ?1", [&id])
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    }
    Ok(())
}

fn insert_observation_row_tx(tx: &Transaction<'_>, row: &DurableObservation) -> Result<(), String> {
    let json = serde_json::to_string(row).map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
    tx.execute(
        "INSERT OR REPLACE INTO observation_rows (seq, session_id, instance, payload_json)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            row.observation.sequence as i64,
            row.observation.session_id,
            row.instance,
            json,
        ],
    )
    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    Ok(())
}

pub fn load_observation_history_conn(conn: &Connection) -> Result<ObservationHistory, String> {
    let instance = meta_get(conn, META_OBS_INSTANCE)?;
    let head = meta_get(conn, META_OBS_HEAD)?
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let evicted_through = meta_get(conn, META_OBS_EVICTED_THROUGH)?
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let mut stmt = conn
        .prepare("SELECT payload_json FROM observation_rows ORDER BY seq ASC")
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    let mut retained = Vec::new();
    for row in rows {
        let json = row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let item: DurableObservation =
            serde_json::from_str(&json).map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        retained.push(item);
    }
    Ok(ObservationHistory {
        instance,
        head,
        evicted_through,
        retained,
    })
}

pub fn apply_observation_batch_tx(
    tx: &Transaction<'_>,
    removed: &std::collections::BTreeSet<String>,
    observations: &[(String, crate::agent_control::events::AgentObservation)],
) -> Result<bool, String> {
    let mut changed = false;
    for session_id in removed {
        let deleted = tx
            .execute(
                "DELETE FROM observation_rows WHERE session_id = ?1",
                [session_id],
            )
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        if deleted > 0 {
            changed = true;
        }
    }
    if observations.is_empty() {
        return Ok(changed);
    }

    let mut cur_instance = tx
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_OBS_INSTANCE],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    let mut cur_head = tx
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_OBS_HEAD],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let mut cur_evicted = tx
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_OBS_EVICTED_THROUGH],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let mut last_seq: Option<u64> = tx
        .query_row("SELECT MAX(seq) FROM observation_rows", [], |r| {
            r.get::<_, Option<i64>>(0)
        })
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?
        .map(|v| v.max(0) as u64);

    let capacity = AGENT_EVENT_RETAIN.max(1);
    let mut obs_meta_dirty = false;
    for (instance, observation) in observations {
        if cur_instance.as_deref() != Some(instance.as_str()) {
            tx.execute("DELETE FROM observation_rows", [])
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            cur_instance = Some(instance.clone());
            cur_head = 0;
            cur_evicted = 0;
            last_seq = None;
            obs_meta_dirty = true;
            changed = true;
        }
        if last_seq.is_some_and(|seq| seq >= observation.sequence) {
            continue;
        }
        cur_head = cur_head.max(observation.sequence);
        last_seq = Some(observation.sequence);
        let durable = DurableObservation {
            instance: instance.clone(),
            observation: observation.clone(),
        };
        insert_observation_row_tx(tx, &durable)?;
        obs_meta_dirty = true;
        changed = true;
    }

    if obs_meta_dirty {
        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM observation_rows", [], |r| r.get(0))
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        if count > capacity as i64 {
            let excess = count - capacity as i64;
            let max_evicted: Option<i64> = tx
                .query_row(
                    "SELECT MAX(seq) FROM (
                         SELECT seq FROM observation_rows ORDER BY seq ASC LIMIT ?1
                     )",
                    [excess],
                    |r| r.get(0),
                )
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
            if let Some(evicted) = max_evicted {
                cur_evicted = cur_evicted.max(evicted.max(0) as u64);
            }
            tx.execute(
                "DELETE FROM observation_rows WHERE seq IN (
                     SELECT seq FROM observation_rows ORDER BY seq ASC LIMIT ?1
                 )",
                [excess],
            )
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        }
        if let Some(instance) = &cur_instance {
            meta_set(tx, META_OBS_INSTANCE, instance)?;
        }
        meta_set(tx, META_OBS_HEAD, &cur_head.to_string())?;
        meta_set(tx, META_OBS_EVICTED_THROUGH, &cur_evicted.to_string())?;
    }
    Ok(changed)
}

#[cfg(any(test, feature = "test-support"))]
pub fn clear_observation_history_tx(tx: &Transaction<'_>) -> Result<bool, String> {
    let had_instance = tx
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_OBS_INSTANCE],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?
        .is_some();
    let had_head = tx
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_OBS_HEAD],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|v| v != 0);
    let deleted = tx
        .execute("DELETE FROM observation_rows", [])
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    if !had_instance && !had_head && deleted == 0 {
        return Ok(false);
    }
    meta_delete(tx, META_OBS_INSTANCE)?;
    meta_delete(tx, META_OBS_HEAD)?;
    meta_delete(tx, META_OBS_EVICTED_THROUGH)?;
    Ok(true)
}

pub fn load_pending_inputs_conn(
    conn: &Connection,
) -> Result<BTreeMap<String, PendingInput>, String> {
    let mut stmt = conn
        .prepare("SELECT slot, payload_json FROM pending_inputs ORDER BY slot ASC")
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (slot, json) = row.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        let input: PendingInput =
            serde_json::from_str(&json).map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
        map.insert(slot, input);
    }
    Ok(map)
}
