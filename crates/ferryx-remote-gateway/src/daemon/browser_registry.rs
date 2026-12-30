//! Daemon-owned browser tab, space, folder, and profile registry (`<data>/browser/registry.sqlite`).
//!
//! Owns the durable CRDT state from `ferryx_browser::browser::sync` plus device-only tables:
//! * `instances(tab_id, browser_id, owner, state, is_agent_tab, profile_id, url, title, updated_at)`
//! * `profile_dirs(profile_id, dir_id)`
//! * `meta(key, value)` (revision, persisted `HlcClock`, `app_seen`, import markers, sync metadata)
//!
//! Security & lifecycle invariants:
//! * Private tabs, private profiles, and cookies are NEVER stored here.
//! * Every disk and SQLite operation runs off the Tokio executor via `ferryx_foundation::blocking::run_blocking`.
//! * Single-daemon ownership is enforced by an exclusive advisory lock on
//!   `<data>/browser/registry.lock`. On daemon handover, the predecessor checkpoints the WAL,
//!   closes SQLite, and drops `registry.lock` before answering `CommitHandoverOk`; the successor
//!   acquires `registry.lock` afterwards and observes the exact same revision and state.
//! * `browserRegistryChanged { revision }` is emitted only after a SQLite transaction commits.
//! * No tab URL, title, favicon, or page text is ever written to logs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ferryx_browser::browser::sync::hlc::{HlcClock, HlcStamp};
use ferryx_browser::browser::sync::model::{
    is_safe_favicon_url, is_syncable_shared_tab_url, SharedBrowserState, SharedFolderRecord,
    SharedProfileRecord, SharedSpaceRecord, SharedSyncBatch, SharedTabRecord, SharedTabSection,
    TabPageState, DEFAULT_PROFILE_ID, DEFAULT_PROFILE_NAME, DEFAULT_SPACE_COLOR, DEFAULT_SPACE_ID,
    DEFAULT_SPACE_NAME, PRIVATE_PROFILE_ID,
};
use ferryx_browser::browser::sync::now_ms;
use ferryx_browser::browser::sync::rank::{is_valid_rank, rank_after, rank_initial};
use ferryx_browser::browser::sync::shared_merge::{
    close_tab, create_folder, create_profile, create_space, create_tab, delete_folder,
    delete_profile, delete_space, disambiguate_local_duplicate_profiles, merge_shared_batch,
    move_tab, navigate_tab, project_shared_browser, prune_expired_tombstones,
    reconcile_after_stale_offline_pull, reconcile_first_sync, update_folder, update_profile,
    update_space, NewSharedTab, ProjectedBrowserView, SharedMergeStats, SharedMutationError,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};

use crate::daemon::protocol::{
    AppSeenState, BrowserRegistryApplyResult, BrowserRegistryChangedEvent, BrowserRegistryOp,
    BrowserRegistryPageState, BrowserRegistrySnapshot, BrowserRegistryTabSection,
    DaemonRemoteEvent, ImportFolderInput, ImportProfileInput, ImportSpaceInput, ImportTabInput,
    InstanceOwner, InstanceState, TabInstance, BROWSER_REGISTRY_INVALID_OP_CODE,
    BROWSER_REGISTRY_NOT_FOUND_CODE, BROWSER_REGISTRY_PRIVATE_TAB_CODE,
    BROWSER_REGISTRY_PROTECTED_RECORD_CODE, BROWSER_REGISTRY_TAB_CLOSED_CODE,
    BROWSER_REGISTRY_UNAVAILABLE_CODE, BROWSER_REGISTRY_UNSAFE_URL_CODE,
    DAEMON_EVENT_BROWSER_REGISTRY_CHANGED,
};

const MAX_ID_LEN: usize = 128;
const HANDOVER_LOCK_WAIT: Duration = Duration::from_secs(10);
const COLD_BOOT_LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(25);

const META_SCHEMA_VERSION: &str = "schema_version";
const META_REVISION: &str = "revision";
const META_DEVICE_ID: &str = "device_id";
const META_HLC: &str = "hlc";
const META_APP_SEEN: &str = "app_seen";
const META_IMPORT_PREFIX: &str = "import_done:";

const SYNC_META_DAEMON_CURSOR: &str = "daemon_cursor";
const SYNC_META_DAEMON_KEY_ID: &str = "daemon_key_id";
const SYNC_META_OPT_OUT: &str = "sync_opt_out";
const SYNC_META_ACCOUNT_ID: &str = "sync_account_id";
const SYNC_META_ENABLED: &str = "sync_enabled";
const SYNC_META_LAST_SYNC_AT: &str = "last_sync_at";
const SYNC_META_FIRST_SYNC_DONE: &str = "first_sync_done";

type EventSink = Arc<dyn Fn(DaemonRemoteEvent) + Send + Sync>;

/// Typed errors returned by [`BrowserRegistryService`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrowserRegistryError {
    #[error("tab '{tab_id}' is closed")]
    TabClosed { tab_id: String },
    #[error("private tabs and private profiles are never stored in the browser registry")]
    PrivateTabRejected,
    #[error("only http:// and https:// URLs may be stored in the shared browser registry")]
    UnsafeUrl,
    #[error("protected built-in record cannot be deleted: {0}")]
    ProtectedRecord(&'static str),
    #[error("{kind} '{id}' not found")]
    NotFound { kind: &'static str, id: String },
    #[error("invalid browser registry operation: {0}")]
    InvalidOp(String),
    #[error("browser registry lock is held by another daemon")]
    LockHeld,
    #[error("browser registry unavailable: {0}")]
    Unavailable(String),
    #[error("browser registry storage error: {0}")]
    Storage(String),
}

impl BrowserRegistryError {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::TabClosed { .. } => BROWSER_REGISTRY_TAB_CLOSED_CODE,
            Self::PrivateTabRejected => BROWSER_REGISTRY_PRIVATE_TAB_CODE,
            Self::UnsafeUrl => BROWSER_REGISTRY_UNSAFE_URL_CODE,
            Self::ProtectedRecord(_) => BROWSER_REGISTRY_PROTECTED_RECORD_CODE,
            Self::NotFound { .. } => BROWSER_REGISTRY_NOT_FOUND_CODE,
            Self::InvalidOp(_) => BROWSER_REGISTRY_INVALID_OP_CODE,
            Self::LockHeld | Self::Unavailable(_) => BROWSER_REGISTRY_UNAVAILABLE_CODE,
            Self::Storage(_) => "INTERNAL_ERROR",
        }
    }

    #[must_use]
    pub fn to_daemon_error(&self) -> (String, Option<String>, Option<Value>) {
        let details = match self {
            Self::TabClosed { tab_id } => Some(json!({ "tabId": tab_id })),
            Self::ProtectedRecord(id) => Some(json!({ "id": id })),
            Self::NotFound { kind, id } => Some(json!({ "kind": kind, "id": id })),
            _ => None,
        };
        (self.to_string(), Some(self.code().to_string()), details)
    }

    fn from_mutation(error: SharedMutationError, kind: &'static str, id: &str) -> Self {
        match error {
            SharedMutationError::ProtectedRecord(protected) => Self::ProtectedRecord(protected),
            SharedMutationError::PrivateNotSyncable => Self::PrivateTabRejected,
            SharedMutationError::UnsafeUrl => Self::UnsafeUrl,
            SharedMutationError::NotFound => Self::NotFound {
                kind,
                id: id.to_string(),
            },
            SharedMutationError::AlreadyClosed => Self::TabClosed {
                tab_id: id.to_string(),
            },
            SharedMutationError::InvalidName => {
                Self::InvalidOp("record name cannot be empty".into())
            }
            SharedMutationError::InvalidRank(rank_err) => Self::InvalidOp(rank_err.to_string()),
            SharedMutationError::InvalidId => Self::InvalidOp("invalid record identifier".into()),
            SharedMutationError::InvalidPageState => Self::InvalidOp(
                "page state scroll and zoom values must be finite with positive zoom".into(),
            ),
        }
    }
}

/// Exclusive advisory file lock guarding `<data>/browser/registry.sqlite`.
#[cfg(unix)]
struct RegistryLockFile {
    file: File,
}

#[cfg(unix)]
impl RegistryLockFile {
    fn try_acquire(path: &Path) -> Result<Self, BrowserRegistryError> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;

        ensure_registry_parent(path)?;
        reject_symlink(path)?;

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| {
                BrowserRegistryError::Storage(format!("failed to open {}: {error}", path.display()))
            })?;

        // SAFETY: `file` owns a valid open file descriptor for the duration of this `flock` call.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let os_err = std::io::Error::last_os_error();
            if os_err.kind() == std::io::ErrorKind::WouldBlock
                || matches!(
                    os_err.raw_os_error(),
                    Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
                )
            {
                return Err(BrowserRegistryError::LockHeld);
            }
            return Err(BrowserRegistryError::Storage(format!(
                "failed to lock {}: {os_err}",
                path.display()
            )));
        }
        Ok(Self { file })
    }
}

#[cfg(unix)]
impl Drop for RegistryLockFile {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // SAFETY: `self.file` owns a valid open file descriptor until it is dropped after `Drop`.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(windows)]
struct RegistryLockFile {
    file: File,
}

#[cfg(windows)]
impl RegistryLockFile {
    fn try_acquire(path: &Path) -> Result<Self, BrowserRegistryError> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{
            LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;

        ensure_registry_parent(path)?;
        reject_symlink(path)?;

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)
            .map_err(|error| {
                BrowserRegistryError::Storage(format!("failed to open {}: {error}", path.display()))
            })?;

        let handle = file.as_raw_handle() as HANDLE;
        // SAFETY: zero-initialized `OVERLAPPED` locks byte offset 0 with null hEvent.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        // SAFETY: `handle` is valid and open for the duration of `LockFileEx`.
        let ok = unsafe {
            LockFileEx(
                handle,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if ok == 0 {
            return Err(BrowserRegistryError::LockHeld);
        }
        Ok(Self { file })
    }
}

#[cfg(windows)]
impl Drop for RegistryLockFile {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let handle = self.file.as_raw_handle() as HANDLE;
        // SAFETY: zero-initialized `OVERLAPPED` matches the offset locked in `try_acquire`.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        // SAFETY: `handle` is still valid until `self.file` drops after this destructor.
        unsafe {
            UnlockFileEx(handle, 0, 1, 0, &mut overlapped);
        }
    }
}

#[cfg(not(any(unix, windows)))]
struct RegistryLockFile {
    _file: File,
}

#[cfg(not(any(unix, windows)))]
impl RegistryLockFile {
    fn try_acquire(path: &Path) -> Result<Self, BrowserRegistryError> {
        ensure_registry_parent(path)?;
        reject_symlink(path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)
            .map_err(|error| {
                BrowserRegistryError::Storage(format!("failed to open {}: {error}", path.display()))
            })?;
        Ok(Self { _file: file })
    }
}

fn ensure_registry_parent(path: &Path) -> Result<(), BrowserRegistryError> {
    if let Some(parent) = path.parent() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent).map_err(|error| {
            BrowserRegistryError::Storage(format!("failed to create {}: {error}", parent.display()))
        })?;
    }
    Ok(())
}

fn reject_symlink(path: &Path) -> Result<(), BrowserRegistryError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(BrowserRegistryError::Storage(format!(
            "refusing to use symlink at {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(BrowserRegistryError::Storage(format!(
            "failed to inspect {}: {error}",
            path.display()
        ))),
    }
}

fn acquire_lock_with_wait(
    lock_path: &Path,
    timeout: Duration,
) -> Result<RegistryLockFile, BrowserRegistryError> {
    let deadline = Instant::now() + timeout;
    loop {
        match RegistryLockFile::try_acquire(lock_path) {
            Ok(lock) => return Ok(lock),
            Err(BrowserRegistryError::LockHeld) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(BrowserRegistryError::LockHeld);
                }
                std::thread::sleep(remaining.min(LOCK_RETRY_INTERVAL));
            }
            Err(other) => return Err(other),
        }
    }
}

/// Active SQLite connection paired with the exclusive `registry.lock` guard.
///
/// Field declaration order matters: `conn` drops before `_lock`, guaranteeing SQLite closes
/// completely before `registry.lock` is unlocked even on abnormal unwind.
struct RegistryStore {
    conn: Connection,
    _lock: RegistryLockFile,
}

impl RegistryStore {
    fn open(
        db_path: &Path,
        lock_path: &Path,
        default_device_id: Option<&str>,
        lock_wait: Duration,
    ) -> Result<Self, BrowserRegistryError> {
        let lock = acquire_lock_with_wait(lock_path, lock_wait)?;
        ensure_registry_parent(db_path)?;
        reject_symlink(db_path)?;

        let conn = Connection::open(db_path).map_err(|error| {
            BrowserRegistryError::Storage(format!("failed to open {}: {error}", db_path.display()))
        })?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|error| BrowserRegistryError::Storage(error.to_string()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = OFF;
             CREATE TABLE IF NOT EXISTS meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS profiles (
                 profile_id TEXT PRIMARY KEY,
                 record_json TEXT NOT NULL,
                 updated_rev INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS spaces (
                 space_id TEXT PRIMARY KEY,
                 record_json TEXT NOT NULL,
                 updated_rev INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS folders (
                 folder_id TEXT PRIMARY KEY,
                 record_json TEXT NOT NULL,
                 updated_rev INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS shared_tabs (
                 tab_id TEXT PRIMARY KEY,
                 record_json TEXT NOT NULL,
                 updated_rev INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_profiles_updated_rev
                 ON profiles(updated_rev, profile_id, record_json);
             CREATE INDEX IF NOT EXISTS idx_spaces_updated_rev
                 ON spaces(updated_rev, space_id, record_json);
             CREATE INDEX IF NOT EXISTS idx_folders_updated_rev
                 ON folders(updated_rev, folder_id, record_json);
             CREATE INDEX IF NOT EXISTS idx_shared_tabs_updated_rev
                 ON shared_tabs(updated_rev, tab_id, record_json);
             CREATE TABLE IF NOT EXISTS instances (
                 tab_id TEXT PRIMARY KEY,
                 browser_id TEXT NOT NULL,
                 owner TEXT NOT NULL,
                 state TEXT NOT NULL,
                 is_agent_tab INTEGER NOT NULL DEFAULT 0,
                 profile_id TEXT,
                 url TEXT,
                 title TEXT,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS profile_dirs (
                 profile_id TEXT PRIMARY KEY,
                 dir_id TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sync_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sync_mirror (
                 collection TEXT NOT NULL,
                 record_id TEXT NOT NULL,
                 version INTEGER NOT NULL,
                 hash TEXT NOT NULL,
                 updated_at INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (collection, record_id)
             );
             CREATE TABLE IF NOT EXISTS sync_unseen_collections (
                 collection TEXT PRIMARY KEY,
                 first_unseen_seq INTEGER NOT NULL
             );",
        )
        .map_err(|error| BrowserRegistryError::Storage(error.to_string()))?;

        let mut store = Self { conn, _lock: lock };
        store.bootstrap_meta(default_device_id)?;
        Ok(store)
    }

    fn bootstrap_meta(
        &mut self,
        default_device_id: Option<&str>,
    ) -> Result<(), BrowserRegistryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        if tx_get_meta(&tx, META_SCHEMA_VERSION)?.is_none() {
            tx_set_meta(&tx, META_SCHEMA_VERSION, "1")?;
        }
        if tx_get_meta(&tx, META_REVISION)?.is_none() {
            tx_set_meta(&tx, META_REVISION, "0")?;
        }
        let device_id = match tx_get_meta(&tx, META_DEVICE_ID)? {
            Some(existing) if is_valid_id(&existing) => existing,
            _ => {
                let candidate = default_device_id
                    .filter(|id| is_valid_id(id))
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("dev-{}", uuid::Uuid::new_v4()));
                tx_set_meta(&tx, META_DEVICE_ID, &candidate)?;
                candidate
            }
        };
        if tx_get_meta(&tx, META_HLC)?.is_none() {
            let clock = HlcClock::new(&device_id);
            let serialized = serde_json::to_string(&clock).map_err(storage_err)?;
            tx_set_meta(&tx, META_HLC, &serialized)?;
        }
        if tx_get_meta(&tx, META_APP_SEEN)?.is_none() {
            tx_set_meta(&tx, META_APP_SEEN, AppSeenState::None.as_str())?;
        }
        tx.commit().map_err(storage_err)?;
        Ok(())
    }

    fn close_cleanly(self) {
        let Self { conn, _lock } = self;
        let checkpoint = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        });
        match checkpoint {
            Ok((busy, log, checkpointed)) => {
                tracing::debug!(
                    busy,
                    log,
                    checkpointed,
                    "Checkpointed browser registry WAL before handover"
                );
            }
            Err(error) => {
                tracing::warn!(%error, "Browser registry WAL checkpoint reported an error");
            }
        }
        if let Err((_, error)) = conn.close() {
            tracing::warn!(%error, "Browser registry SQLite close reported an error");
        }
        drop(_lock);
    }

    fn get_snapshot(
        &self,
        since: Option<u64>,
    ) -> Result<BrowserRegistrySnapshot, BrowserRegistryError> {
        let revision = conn_revision(&self.conn)?;
        let app_seen = conn_app_seen(&self.conn)?;
        if since == Some(revision) {
            return Ok(BrowserRegistrySnapshot {
                revision,
                unchanged: true,
                projected: None,
                raw_state: None,
                instances: Vec::new(),
                agent_tabs: Vec::new(),
                profile_dirs: BTreeMap::new(),
                app_seen,
            });
        }
        let state = conn_load_shared_state(&self.conn)?;
        let instances = conn_load_instances(&self.conn)?;
        let profile_dirs = conn_load_profile_dirs(&self.conn)?;
        build_snapshot(revision, &state, instances, profile_dirs, app_seen)
    }

    fn read_shared_state(
        &self,
    ) -> Result<(u64, SharedBrowserState, HlcClock), BrowserRegistryError> {
        let revision = conn_revision(&self.conn)?;
        let state = conn_load_shared_state(&self.conn)?;
        let device_id = conn_device_id(&self.conn)?;
        let clock = conn_hlc_clock(&self.conn, &device_id)?;
        Ok((revision, state, clock))
    }

    fn changes_since(
        &self,
        since_rev: u64,
    ) -> Result<(u64, SharedSyncBatch), BrowserRegistryError> {
        let revision = conn_revision(&self.conn)?;
        let since_i64 = i64::try_from(since_rev).unwrap_or(i64::MAX);
        // Query in index order `(updated_rev, <id>)` so SQLite always seeks via the covering
        // `idx_*_updated_rev` index without a temp B-tree or `ANALYZE`, then sort the small
        // delta slice in Rust to preserve exact primary-key order.
        let mut profiles = query_records_since::<SharedProfileRecord>(
            &self.conn,
            "SELECT record_json FROM profiles WHERE updated_rev > ?1 ORDER BY updated_rev, profile_id",
            since_i64,
        )?;
        profiles.sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
        let mut spaces = query_records_since::<SharedSpaceRecord>(
            &self.conn,
            "SELECT record_json FROM spaces WHERE updated_rev > ?1 ORDER BY updated_rev, space_id",
            since_i64,
        )?;
        spaces.sort_by(|a, b| a.space_id.cmp(&b.space_id));
        let mut folders = query_records_since::<SharedFolderRecord>(
            &self.conn,
            "SELECT record_json FROM folders WHERE updated_rev > ?1 ORDER BY updated_rev, folder_id",
            since_i64,
        )?;
        folders.sort_by(|a, b| a.folder_id.cmp(&b.folder_id));
        let mut tabs = query_records_since::<SharedTabRecord>(
            &self.conn,
            "SELECT record_json FROM shared_tabs WHERE updated_rev > ?1 ORDER BY updated_rev, tab_id",
            since_i64,
        )?;
        tabs.sort_by(|a, b| a.tab_id.cmp(&b.tab_id));
        Ok((
            revision,
            SharedSyncBatch {
                profiles,
                spaces,
                folders,
                tabs,
            },
        ))
    }

    fn apply_ops(
        &mut self,
        ops: Vec<BrowserRegistryOp>,
        base_revision: Option<u64>,
        now: i64,
    ) -> Result<(BrowserRegistryApplyResult, bool), BrowserRegistryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        let current_revision = tx_revision(&tx)?;
        if let Some(base) = base_revision {
            if base > current_revision {
                return Err(BrowserRegistryError::InvalidOp(format!(
                    "baseRevision ({base}) exceeds current revision ({current_revision})"
                )));
            }
        }
        let rebased = base_revision.is_some_and(|base| base < current_revision);
        let device_id = tx_device_id(&tx)?;
        let mut clock = tx_hlc_clock(&tx, &device_id)?;
        let mut state = tx_load_shared_state(&tx)?;
        let mut instances_map: BTreeMap<String, TabInstance> = tx_load_instances(&tx)?
            .into_iter()
            .map(|inst| (inst.tab_id.clone(), inst))
            .collect();
        let mut profile_dirs = tx_load_profile_dirs(&tx)?;
        let mut app_seen = tx_app_seen(&tx)?;

        if ops.is_empty() {
            let instances: Vec<TabInstance> = instances_map.into_values().collect();
            let snapshot =
                build_snapshot(current_revision, &state, instances, profile_dirs, app_seen)?;
            tx.commit().map_err(storage_err)?;
            return Ok((
                BrowserRegistryApplyResult {
                    revision: current_revision,
                    rebased: false,
                    applied_count: 0,
                    created_ids: Vec::new(),
                    snapshot,
                },
                false,
            ));
        }

        let mut dirty = DirtySet::default();
        let mut created_ids = Vec::new();
        let mut applied_count = 0usize;

        for op in ops {
            let applied = apply_single_op(
                &tx,
                op,
                now,
                &device_id,
                &mut clock,
                &mut state,
                &mut instances_map,
                &mut profile_dirs,
                &mut app_seen,
                &mut dirty,
                &mut created_ids,
            )?;
            if applied {
                applied_count += 1;
            }
        }

        let mutated = dirty.any_changes();
        let final_revision = if mutated {
            let next_rev = current_revision.saturating_add(1);
            let rev_i64 = i64::try_from(next_rev).unwrap_or(i64::MAX);
            persist_dirty(
                &tx,
                rev_i64,
                next_rev,
                &clock,
                app_seen,
                &state,
                &instances_map,
                &profile_dirs,
                &dirty,
            )?;
            next_rev
        } else {
            current_revision
        };

        tx.commit().map_err(storage_err)?;

        let instances: Vec<TabInstance> = instances_map.into_values().collect();
        let snapshot = build_snapshot(final_revision, &state, instances, profile_dirs, app_seen)?;
        Ok((
            BrowserRegistryApplyResult {
                revision: final_revision,
                rebased,
                applied_count,
                created_ids,
                snapshot,
            },
            mutated,
        ))
    }

    fn merge_remote_batch(
        &mut self,
        batch: &SharedSyncBatch,
        now: i64,
    ) -> Result<(u64, SharedMergeStats, bool), BrowserRegistryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        let current_revision = tx_revision(&tx)?;
        let device_id = tx_device_id(&tx)?;
        let mut clock = tx_hlc_clock(&tx, &device_id)?;
        let before = tx_load_shared_state(&tx)?;
        let mut after = before.clone();

        let stats = merge_shared_batch(&mut after, Some(&mut clock), batch, now);
        let before_profile_dirs = tx_load_profile_dirs(&tx)?;
        let mut after_profile_dirs = before_profile_dirs.clone();
        let is_first_sync = tx_get_sync_meta(&tx, SYNC_META_FIRST_SYNC_DONE)?.is_none()
            && tx_get_sync_meta(&tx, SYNC_META_LAST_SYNC_AT)?.is_none();
        let first_sync_changed = if is_first_sync {
            let outcome =
                reconcile_first_sync(&mut after, &mut after_profile_dirs, &mut clock, now);
            tx_set_sync_meta(&tx, SYNC_META_FIRST_SYNC_DONE, "1")?;
            outcome.changed
        } else {
            false
        };
        if stats.applied() == 0 && !first_sync_changed {
            let clock_json = serde_json::to_string(&clock).map_err(storage_err)?;
            tx_set_meta(&tx, META_HLC, &clock_json)?;
            tx.commit().map_err(storage_err)?;
            return Ok((current_revision, stats, false));
        }

        let next_rev = current_revision.saturating_add(1);
        let rev_i64 = i64::try_from(next_rev).unwrap_or(i64::MAX);

        for (id, record) in &after.profiles {
            if before.profiles.get(id) != Some(record) {
                tx_upsert_profile(&tx, record, rev_i64)?;
            }
        }
        for (id, record) in &after.spaces {
            if before.spaces.get(id) != Some(record) {
                tx_upsert_space(&tx, record, rev_i64)?;
            }
        }
        for (id, record) in &after.folders {
            if before.folders.get(id) != Some(record) {
                tx_upsert_folder(&tx, record, rev_i64)?;
            }
        }
        for (id, record) in &after.tabs {
            if before.tabs.get(id) != Some(record) {
                tx_upsert_tab(&tx, record, rev_i64)?;
                if record.is_closed() {
                    // Remote close removes asleep instances while preserving any active live local
                    // instance so the desktop UI can keep unsaved work open ("Closed on <peer>").
                    tx.execute(
                        "DELETE FROM instances WHERE tab_id = ?1 AND is_agent_tab = 0 AND state != 'live'",
                        params![id],
                    )
                    .map_err(storage_err)?;
                }
            }
        }
        for (profile_id, dir_id) in &after_profile_dirs {
            if before_profile_dirs.get(profile_id) != Some(dir_id) {
                tx.execute(
                    "INSERT INTO profile_dirs (profile_id, dir_id) VALUES (?1, ?2)
                     ON CONFLICT(profile_id) DO UPDATE SET dir_id = excluded.dir_id",
                    params![profile_id, dir_id],
                )
                .map_err(storage_err)?;
            }
        }
        tx_set_meta(&tx, META_REVISION, &next_rev.to_string())?;
        let clock_json = serde_json::to_string(&clock).map_err(storage_err)?;
        tx_set_meta(&tx, META_HLC, &clock_json)?;
        tx.commit().map_err(storage_err)?;
        Ok((next_rev, stats, true))
    }

    fn reconcile_stale_offline_pull(
        &mut self,
        full_pull_remote: &SharedBrowserState,
        last_sync_at: i64,
        now: i64,
    ) -> Result<(u64, SharedSyncBatch, SharedMergeStats, bool), BrowserRegistryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        let current_revision = tx_revision(&tx)?;
        let device_id = tx_device_id(&tx)?;
        let mut clock = tx_hlc_clock(&tx, &device_id)?;
        let before = tx_load_shared_state(&tx)?;

        let (reconciled, outbound, stats) =
            reconcile_after_stale_offline_pull(&before, full_pull_remote, &device_id, last_sync_at);

        for record in reconciled.profiles.values() {
            clock.receive(&record.updated_stamp, now);
            if let Some(deleted) = &record.deleted_stamp {
                clock.receive(deleted, now);
            }
        }
        for record in reconciled.spaces.values() {
            clock.receive(&record.updated_stamp, now);
            if let Some(deleted) = &record.deleted_stamp {
                clock.receive(deleted, now);
            }
        }
        for record in reconciled.folders.values() {
            clock.receive(&record.updated_stamp, now);
            if let Some(deleted) = &record.deleted_stamp {
                clock.receive(deleted, now);
            }
        }
        for record in reconciled.tabs.values() {
            clock.receive(&record.placement_stamp, now);
            clock.receive(&record.content_stamp, now);
            if let Some(closed) = &record.closed_stamp {
                clock.receive(closed, now);
            }
        }

        if reconciled == before {
            let clock_json = serde_json::to_string(&clock).map_err(storage_err)?;
            tx_set_meta(&tx, META_HLC, &clock_json)?;
            tx.commit().map_err(storage_err)?;
            return Ok((current_revision, outbound, stats, false));
        }

        let next_rev = current_revision.saturating_add(1);
        let rev_i64 = i64::try_from(next_rev).unwrap_or(i64::MAX);

        replace_shared_state(&tx, &before, &reconciled, rev_i64)?;
        tx_set_meta(&tx, META_REVISION, &next_rev.to_string())?;
        let clock_json = serde_json::to_string(&clock).map_err(storage_err)?;
        tx_set_meta(&tx, META_HLC, &clock_json)?;
        tx.commit().map_err(storage_err)?;
        Ok((next_rev, outbound, stats, true))
    }

    fn prune_expired_tombstones(
        &mut self,
        now: i64,
    ) -> Result<(u64, usize, bool), BrowserRegistryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        let current_revision = tx_revision(&tx)?;
        let before = tx_load_shared_state(&tx)?;
        let mut after = before.clone();
        let pruned = prune_expired_tombstones(&mut after, now);
        if pruned == 0 {
            tx.commit().map_err(storage_err)?;
            return Ok((current_revision, 0, false));
        }
        let next_rev = current_revision.saturating_add(1);
        let rev_i64 = i64::try_from(next_rev).unwrap_or(i64::MAX);
        replace_shared_state(&tx, &before, &after, rev_i64)?;
        tx_set_meta(&tx, META_REVISION, &next_rev.to_string())?;
        tx.commit().map_err(storage_err)?;
        Ok((next_rev, pruned, true))
    }

    fn load_daemon_sync_meta(
        &self,
    ) -> Result<crate::browser::sync::DaemonSyncMeta, BrowserRegistryError> {
        let daemon_cursor = conn_get_sync_meta(&self.conn, SYNC_META_DAEMON_CURSOR)?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0)
            .max(0);
        let daemon_key_id = conn_get_sync_meta(&self.conn, SYNC_META_DAEMON_KEY_ID)?
            .filter(|value| !value.is_empty());
        let sync_opt_out = conn_get_sync_meta(&self.conn, SYNC_META_OPT_OUT)?
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
        let sync_account_id =
            conn_get_sync_meta(&self.conn, SYNC_META_ACCOUNT_ID)?.filter(|value| !value.is_empty());
        let sync_enabled = conn_get_sync_meta(&self.conn, SYNC_META_ENABLED)?
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
        let last_sync_at = conn_get_sync_meta(&self.conn, SYNC_META_LAST_SYNC_AT)?
            .and_then(|value| value.parse::<i64>().ok());

        let mut stmt = self
            .conn
            .prepare(
                "SELECT collection, first_unseen_seq FROM sync_unseen_collections ORDER BY collection",
            )
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(storage_err)?;
        let mut unseen_collection_seq = BTreeMap::new();
        for row in rows {
            let (collection, seq) = row.map_err(storage_err)?;
            unseen_collection_seq.insert(collection, seq);
        }

        Ok(crate::browser::sync::DaemonSyncMeta {
            daemon_cursor,
            daemon_key_id,
            sync_opt_out,
            sync_account_id,
            sync_enabled,
            last_sync_at,
            unseen_collection_seq,
        })
    }

    fn set_daemon_sync_meta(
        &mut self,
        meta: &crate::browser::sync::DaemonSyncMeta,
    ) -> Result<(), BrowserRegistryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        tx_set_sync_meta(
            &tx,
            SYNC_META_DAEMON_CURSOR,
            &meta.daemon_cursor.max(0).to_string(),
        )?;
        match meta.daemon_key_id.as_deref().filter(|s| !s.is_empty()) {
            Some(key_id) => tx_set_sync_meta(&tx, SYNC_META_DAEMON_KEY_ID, key_id)?,
            None => tx_delete_sync_meta(&tx, SYNC_META_DAEMON_KEY_ID)?,
        }
        tx_set_sync_meta(
            &tx,
            SYNC_META_OPT_OUT,
            if meta.sync_opt_out { "1" } else { "0" },
        )?;
        match meta.sync_account_id.as_deref().filter(|s| !s.is_empty()) {
            Some(account_id) => tx_set_sync_meta(&tx, SYNC_META_ACCOUNT_ID, account_id)?,
            None => tx_delete_sync_meta(&tx, SYNC_META_ACCOUNT_ID)?,
        }
        tx_set_sync_meta(
            &tx,
            SYNC_META_ENABLED,
            if meta.sync_enabled { "1" } else { "0" },
        )?;
        match meta.last_sync_at {
            Some(at) => tx_set_sync_meta(&tx, SYNC_META_LAST_SYNC_AT, &at.to_string())?,
            None => tx_delete_sync_meta(&tx, SYNC_META_LAST_SYNC_AT)?,
        }
        tx.execute("DELETE FROM sync_unseen_collections", [])
            .map_err(storage_err)?;
        for (collection, seq) in &meta.unseen_collection_seq {
            tx.execute(
                "INSERT INTO sync_unseen_collections (collection, first_unseen_seq) VALUES (?1, ?2)",
                params![collection, seq],
            )
            .map_err(storage_err)?;
        }
        tx.commit().map_err(storage_err)?;
        Ok(())
    }

    fn sync_key_id_or_reset(&mut self, key_id: &str) -> Result<bool, BrowserRegistryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        let existing =
            tx_get_sync_meta(&tx, SYNC_META_DAEMON_KEY_ID)?.filter(|value| !value.is_empty());
        if existing.as_deref() == Some(key_id) {
            tx.commit().map_err(storage_err)?;
            return Ok(false);
        }
        tx.execute("DELETE FROM sync_mirror", [])
            .map_err(storage_err)?;
        tx.execute("DELETE FROM sync_unseen_collections", [])
            .map_err(storage_err)?;
        tx_set_sync_meta(&tx, SYNC_META_DAEMON_CURSOR, "0")?;
        tx_set_sync_meta(&tx, SYNC_META_DAEMON_KEY_ID, key_id)?;
        tx.commit().map_err(storage_err)?;
        Ok(true)
    }

    fn clear_daemon_sync_cursor_and_mirror(&mut self) -> Result<(), BrowserRegistryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        tx.execute("DELETE FROM sync_mirror", [])
            .map_err(storage_err)?;
        tx.execute("DELETE FROM sync_unseen_collections", [])
            .map_err(storage_err)?;
        tx_set_sync_meta(&tx, SYNC_META_DAEMON_CURSOR, "0")?;
        tx_delete_sync_meta(&tx, SYNC_META_DAEMON_KEY_ID)?;
        tx.commit().map_err(storage_err)?;
        Ok(())
    }

    fn get_sync_mirror(
        &self,
        collection: &str,
        record_id: &str,
    ) -> Result<Option<(i64, String)>, BrowserRegistryError> {
        self.conn
            .query_row(
                "SELECT version, hash FROM sync_mirror WHERE collection = ?1 AND record_id = ?2",
                params![collection, record_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(storage_err)
    }

    fn set_sync_mirror(
        &self,
        collection: &str,
        record_id: &str,
        version: i64,
        hash: &str,
        updated_at: i64,
    ) -> Result<(), BrowserRegistryError> {
        self.conn
            .execute(
                "INSERT INTO sync_mirror (collection, record_id, version, hash, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(collection, record_id) DO UPDATE SET
                     version = excluded.version,
                     hash = excluded.hash,
                     updated_at = excluded.updated_at",
                params![collection, record_id, version, hash, updated_at],
            )
            .map_err(storage_err)?;
        Ok(())
    }

    fn clear_sync_mirror_collection(
        &self,
        collection: &str,
    ) -> Result<usize, BrowserRegistryError> {
        self.conn
            .execute(
                "DELETE FROM sync_mirror WHERE collection = ?1",
                params![collection],
            )
            .map_err(storage_err)
    }

    fn commit_daemon_pull(
        &mut self,
        mirrors: &[crate::browser::sync::DaemonSyncMirrorEntry],
        new_cursor: i64,
        newly_unseen: &BTreeMap<String, i64>,
        replayed_collections: &[String],
    ) -> Result<(), BrowserRegistryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        for entry in mirrors {
            tx.execute(
                "INSERT INTO sync_mirror (collection, record_id, version, hash, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(collection, record_id) DO UPDATE SET
                     version = excluded.version,
                     hash = excluded.hash,
                     updated_at = excluded.updated_at",
                params![
                    entry.collection,
                    entry.record_id,
                    entry.version,
                    entry.hash,
                    entry.updated_at
                ],
            )
            .map_err(storage_err)?;
        }
        let current_cursor = tx_get_sync_meta(&tx, SYNC_META_DAEMON_CURSOR)?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0)
            .max(0);
        let next_cursor = new_cursor.max(current_cursor);
        if next_cursor != current_cursor {
            tx_set_sync_meta(&tx, SYNC_META_DAEMON_CURSOR, &next_cursor.to_string())?;
        }
        for (collection, seq) in newly_unseen {
            tx.execute(
                "INSERT INTO sync_unseen_collections (collection, first_unseen_seq)
                 VALUES (?1, ?2)
                 ON CONFLICT(collection) DO UPDATE SET
                     first_unseen_seq = MIN(sync_unseen_collections.first_unseen_seq, excluded.first_unseen_seq)",
                params![collection, seq],
            )
            .map_err(storage_err)?;
        }
        for collection in replayed_collections {
            tx.execute(
                "DELETE FROM sync_unseen_collections WHERE collection = ?1",
                params![collection],
            )
            .map_err(storage_err)?;
        }
        tx.commit().map_err(storage_err)?;
        Ok(())
    }
}

enum RegistrySlot {
    Unopened,
    Open(Box<RegistryStore>),
    ClosedForHandover,
    Failed(String),
}

struct ServiceInner {
    data_dir: PathBuf,
    default_device_id: Option<String>,
    event_sink: EventSink,
    change_notify: Arc<tokio::sync::Notify>,
    op_gate: tokio::sync::Mutex<()>,
    store: Arc<Mutex<RegistrySlot>>,
    available: AtomicBool,
}

/// Daemon-owned browser registry service backed by `<data>/browser/registry.sqlite` and guarded
/// by `<data>/browser/registry.lock`.
pub struct BrowserRegistryService {
    inner: Arc<ServiceInner>,
}

impl BrowserRegistryService {
    /// Creates a lazily-opened registry service rooted at `data_dir`.
    ///
    /// No files are created until [`Self::open_for_serving`], [`Self::open_with_wait`],
    /// [`Self::try_open_now`], or the first request touches it, so a handover successor does not
    /// contend on `registry.lock` before its predecessor commits.
    #[must_use]
    pub fn new(
        data_dir: PathBuf,
        default_device_id: Option<String>,
        event_sink: EventSink,
    ) -> Self {
        Self {
            inner: Arc::new(ServiceInner {
                data_dir,
                default_device_id,
                event_sink,
                change_notify: Arc::new(tokio::sync::Notify::new()),
                op_gate: tokio::sync::Mutex::new(()),
                store: Arc::new(Mutex::new(RegistrySlot::Unopened)),
                available: AtomicBool::new(true),
            }),
        }
    }

    /// Creates a registry service backed by a daemon remote-event broadcast sender.
    #[must_use]
    pub fn with_broadcast(
        data_dir: PathBuf,
        default_device_id: Option<String>,
        remote_event_tx: tokio::sync::broadcast::Sender<DaemonRemoteEvent>,
    ) -> Self {
        Self::new(
            data_dir,
            default_device_id,
            Arc::new(move |event| {
                let _ = remote_event_tx.send(event);
            }),
        )
    }

    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }

    #[must_use]
    pub fn db_path(&self) -> PathBuf {
        Self::default_db_path(&self.inner.data_dir)
    }

    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        Self::default_lock_path(&self.inner.data_dir)
    }

    #[must_use]
    pub fn default_db_path(data_dir: &Path) -> PathBuf {
        data_dir.join("browser").join("registry.sqlite")
    }

    #[must_use]
    pub fn default_lock_path(data_dir: &Path) -> PathBuf {
        data_dir.join("browser").join("registry.lock")
    }

    /// Whether this daemon currently advertises `browserRegistryV1`.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.inner.available.load(Ordering::Acquire)
    }

    /// Whether `<data>/browser/registry.sqlite` is currently open and holding `registry.lock`.
    #[must_use]
    pub fn is_open(&self) -> bool {
        let guard = self
            .inner
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        matches!(*guard, RegistrySlot::Open(_))
    }

    /// Opens the registry on daemon boot (or handover takeover), waiting for the predecessor's
    /// lock release when `is_handover` is true.
    pub async fn open_for_serving(&self, is_handover: bool) -> Result<(), BrowserRegistryError> {
        let wait = if is_handover {
            HANDOVER_LOCK_WAIT
        } else {
            COLD_BOOT_LOCK_WAIT
        };
        let result = self.open_with_wait(wait).await;
        if let Err(ref error) = result {
            tracing::warn!(
                %error,
                is_handover,
                "Failed to open daemon browser registry; withdrawing browserRegistryV1"
            );
        }
        result
    }

    /// Non-blocking open attempt: fails immediately with [`BrowserRegistryError::LockHeld`] if
    /// another daemon currently holds `registry.lock`.
    pub async fn try_open_now(&self) -> Result<(), BrowserRegistryError> {
        self.open_with_wait(Duration::ZERO).await
    }

    /// Opens the registry, retrying `registry.lock` for up to `timeout` if held by a retiring
    /// predecessor.
    pub async fn open_with_wait(&self, timeout: Duration) -> Result<(), BrowserRegistryError> {
        let _gate = self.inner.op_gate.lock().await;
        let store_slot = Arc::clone(&self.inner.store);
        let db_path = self.db_path();
        let lock_path = self.lock_path();
        let default_device_id = self.inner.default_device_id.clone();
        let opened = ferryx_foundation::blocking::run_blocking(move || {
            let mut slot = store_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &*slot {
                RegistrySlot::Open(_) => return Ok(Ok(())),
                RegistrySlot::ClosedForHandover => {
                    return Ok(Err(BrowserRegistryError::Unavailable(
                        "browser registry is closed for handover".into(),
                    )));
                }
                RegistrySlot::Unopened | RegistrySlot::Failed(_) => {}
            }
            match RegistryStore::open(&db_path, &lock_path, default_device_id.as_deref(), timeout) {
                Ok(store) => {
                    *slot = RegistrySlot::Open(Box::new(store));
                    Ok(Ok(()))
                }
                Err(error) => {
                    *slot = RegistrySlot::Failed(error.to_string());
                    Ok(Err(error))
                }
            }
        })
        .await
        .map_err(|error| BrowserRegistryError::Storage(error.to_string()))?;

        match opened {
            Ok(()) => {
                self.inner.available.store(true, Ordering::Release);
                Ok(())
            }
            Err(error) => {
                self.inner.available.store(false, Ordering::Release);
                Err(error)
            }
        }
    }

    /// Checkpoints the WAL, closes SQLite, and releases `registry.lock` so a handover successor
    /// (or clean shutdown) can take ownership cleanly. Idempotent.
    pub async fn close_for_handover(&self) {
        self.inner.available.store(false, Ordering::Release);
        let _gate = self.inner.op_gate.lock().await;
        let store_slot = Arc::clone(&self.inner.store);
        let _ = ferryx_foundation::blocking::run_blocking(move || {
            let mut slot = store_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let prev = std::mem::replace(&mut *slot, RegistrySlot::ClosedForHandover);
            if let RegistrySlot::Open(store) = prev {
                store.close_cleanly();
            }
            Ok(())
        })
        .await;
    }

    /// Re-acquires `registry.lock` and reopens `registry.sqlite` if a handover was aborted after
    /// closing the registry.
    pub async fn reopen_after_abort(&self) -> Result<(), BrowserRegistryError> {
        let _gate = self.inner.op_gate.lock().await;
        let store_slot = Arc::clone(&self.inner.store);
        let db_path = self.db_path();
        let lock_path = self.lock_path();
        let default_device_id = self.inner.default_device_id.clone();
        let reopened = ferryx_foundation::blocking::run_blocking(move || {
            let mut slot = store_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &*slot {
                RegistrySlot::Open(_) | RegistrySlot::Unopened => return Ok(Ok(())),
                RegistrySlot::ClosedForHandover | RegistrySlot::Failed(_) => {}
            }
            match RegistryStore::open(
                &db_path,
                &lock_path,
                default_device_id.as_deref(),
                COLD_BOOT_LOCK_WAIT,
            ) {
                Ok(store) => {
                    *slot = RegistrySlot::Open(Box::new(store));
                    Ok(Ok(()))
                }
                Err(error) => {
                    *slot = RegistrySlot::Failed(error.to_string());
                    Ok(Err(error))
                }
            }
        })
        .await
        .map_err(|error| BrowserRegistryError::Storage(error.to_string()))?;

        match reopened {
            Ok(()) => {
                self.inner.available.store(true, Ordering::Release);
                Ok(())
            }
            Err(error) => {
                self.inner.available.store(false, Ordering::Release);
                Err(error)
            }
        }
    }

    /// Runs `operation` against the open [`RegistryStore`] inside `ferryx_foundation::blocking::run_blocking`,
    /// lazily opening the database on first use if still `Unopened`.
    async fn with_store<T, F>(&self, operation: F) -> Result<T, BrowserRegistryError>
    where
        T: Send + 'static,
        F: FnOnce(&mut RegistryStore) -> Result<T, BrowserRegistryError> + Send + 'static,
    {
        let _gate = self.inner.op_gate.lock().await;
        let store_slot = Arc::clone(&self.inner.store);
        let db_path = self.db_path();
        let lock_path = self.lock_path();
        let default_device_id = self.inner.default_device_id.clone();
        let result = ferryx_foundation::blocking::run_blocking(move || {
            let mut slot = store_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &mut *slot {
                RegistrySlot::Open(store) => Ok(operation(store)),
                RegistrySlot::ClosedForHandover => Ok(Err(BrowserRegistryError::Unavailable(
                    "browser registry is closed for daemon handover".into(),
                ))),
                RegistrySlot::Failed(reason) => {
                    Ok(Err(BrowserRegistryError::Unavailable(reason.clone())))
                }
                RegistrySlot::Unopened => {
                    match RegistryStore::open(
                        &db_path,
                        &lock_path,
                        default_device_id.as_deref(),
                        Duration::ZERO,
                    ) {
                        Ok(mut store) => {
                            let res = operation(&mut store);
                            *slot = RegistrySlot::Open(Box::new(store));
                            Ok(res)
                        }
                        Err(error) => Ok(Err(error)),
                    }
                }
            }
        })
        .await
        .map_err(|error| BrowserRegistryError::Storage(error.to_string()))?;
        result
    }

    fn emit_changed(&self, revision: u64) {
        let payload = serde_json::to_value(BrowserRegistryChangedEvent { revision })
            .unwrap_or_else(|_| json!({ "revision": revision }));
        (self.inner.event_sink)(DaemonRemoteEvent {
            event: DAEMON_EVENT_BROWSER_REGISTRY_CHANGED.to_owned(),
            payload,
        });
    }

    /// Reads the browser registry snapshot (`BrowserRegistryGet`).
    pub async fn get(
        &self,
        since: Option<u64>,
    ) -> Result<BrowserRegistrySnapshot, BrowserRegistryError> {
        self.with_store(move |store| store.get_snapshot(since))
            .await
    }

    /// Applies intent operations atomically (`BrowserRegistryApply`), rebasing stale
    /// `base_revision` ops onto the latest state, stamping with the persisted `HlcClock`, and
    /// emitting `browserRegistryChanged { revision }` after commit.
    pub async fn apply(
        &self,
        ops: Vec<BrowserRegistryOp>,
        base_revision: Option<u64>,
    ) -> Result<BrowserRegistryApplyResult, BrowserRegistryError> {
        self.apply_at(ops, base_revision, now_ms()).await
    }

    /// Deterministic-clock variant of [`Self::apply`] (useful for tests and sync).
    pub async fn apply_at(
        &self,
        ops: Vec<BrowserRegistryOp>,
        base_revision: Option<u64>,
        now: i64,
    ) -> Result<BrowserRegistryApplyResult, BrowserRegistryError> {
        let (result, mutated) = self
            .with_store(move |store| store.apply_ops(ops, base_revision, now))
            .await?;
        if mutated {
            self.emit_changed(result.revision);
            self.inner.change_notify.notify_one();
        }
        Ok(result)
    }

    /// Merges a batch of remote synced records into `registry.sqlite` (for the sync engine),
    /// advances the persisted HLC, bumps revision if anything changed, and emits
    /// `browserRegistryChanged { revision }` after commit.
    pub async fn merge_remote_batch(
        &self,
        batch: &SharedSyncBatch,
        now: i64,
    ) -> Result<(u64, SharedMergeStats), BrowserRegistryError> {
        let batch = batch.clone();
        let (revision, stats, mutated) = self
            .with_store(move |store| store.merge_remote_batch(&batch, now))
            .await?;
        if mutated {
            self.emit_changed(revision);
        }
        Ok((revision, stats))
    }

    /// Reconciles local shared state after a >180-day offline full pull without resurrecting
    /// expired tombstones.
    pub async fn reconcile_stale_offline_pull(
        &self,
        full_pull_remote: &SharedBrowserState,
        last_sync_at: i64,
        now: i64,
    ) -> Result<(u64, SharedSyncBatch, SharedMergeStats), BrowserRegistryError> {
        let remote = full_pull_remote.clone();
        let (revision, outbound, stats, mutated) = self
            .with_store(move |store| store.reconcile_stale_offline_pull(&remote, last_sync_at, now))
            .await?;
        if mutated {
            self.emit_changed(revision);
        }
        Ok((revision, outbound, stats))
    }

    /// Prunes tombstones older than `SHARED_TOMBSTONE_TTL_MS` (180 days) from `registry.sqlite`.
    pub async fn prune_expired_tombstones(
        &self,
        now: i64,
    ) -> Result<(u64, usize), BrowserRegistryError> {
        let (revision, pruned, mutated) = self
            .with_store(move |store| store.prune_expired_tombstones(now))
            .await?;
        if mutated {
            self.emit_changed(revision);
        }
        Ok((revision, pruned))
    }

    /// Reads the raw CRDT [`SharedBrowserState`], current revision, and persisted [`HlcClock`].
    pub async fn read_shared_state(
        &self,
    ) -> Result<(u64, SharedBrowserState, HlcClock), BrowserRegistryError> {
        self.with_store(|store| store.read_shared_state()).await
    }

    /// Reads the unstamped projected sidebar view alongside the current revision.
    pub async fn read_projected(
        &self,
    ) -> Result<(u64, ProjectedBrowserView), BrowserRegistryError> {
        self.with_store(|store| {
            let revision = conn_revision(&store.conn)?;
            let state = conn_load_shared_state(&store.conn)?;
            Ok((revision, project_shared_browser(&state)))
        })
        .await
    }

    /// Extracts shared records modified strictly after `since_rev` (for incremental sync upload).
    pub async fn changes_since(
        &self,
        since_rev: u64,
    ) -> Result<(u64, SharedSyncBatch), BrowserRegistryError> {
        self.with_store(move |store| store.changes_since(since_rev))
            .await
    }

    /// Current monotonic registry revision.
    pub async fn revision(&self) -> Result<u64, BrowserRegistryError> {
        self.with_store(|store| conn_revision(&store.conn)).await
    }

    /// Persisted local device id used to stamp HLC edits.
    pub async fn device_id(&self) -> Result<String, BrowserRegistryError> {
        self.with_store(|store| conn_device_id(&store.conn)).await
    }

    /// Updates the persisted local device id (for aligning with the account sync device id).
    pub async fn set_device_id(&self, device_id: &str) -> Result<(), BrowserRegistryError> {
        if !is_valid_id(device_id) {
            return Err(BrowserRegistryError::InvalidOp("invalid device_id".into()));
        }
        let device_id = device_id.to_string();
        self.with_store(move |store| {
            let tx = store
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage_err)?;
            let mut clock = tx_hlc_clock(&tx, &device_id)?;
            clock.device_id = device_id.clone();
            tx_set_meta(&tx, META_DEVICE_ID, &device_id)?;
            let serialized = serde_json::to_string(&clock).map_err(storage_err)?;
            tx_set_meta(&tx, META_HLC, &serialized)?;
            tx.commit().map_err(storage_err)?;
            Ok(())
        })
        .await
    }

    /// Reads one arbitrary `meta` key (used by downstream sync metadata such as `sync_cursor`,
    /// `sync_key_id`, `sync_opt_out`, `sync_account_id`).
    pub async fn get_meta(&self, key: &str) -> Result<Option<String>, BrowserRegistryError> {
        let key = key.to_string();
        self.with_store(move |store| conn_get_meta(&store.conn, &key))
            .await
    }

    /// Writes one arbitrary `meta` key.
    pub async fn set_meta(&self, key: &str, value: &str) -> Result<(), BrowserRegistryError> {
        let key = key.to_string();
        let value = value.to_string();
        self.with_store(move |store| {
            store
                .conn
                .execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![key, value],
                )
                .map_err(storage_err)?;
            Ok(())
        })
        .await
    }

    /// Deletes one arbitrary `meta` key.
    pub async fn delete_meta(&self, key: &str) -> Result<(), BrowserRegistryError> {
        let key = key.to_string();
        self.with_store(move |store| {
            store
                .conn
                .execute("DELETE FROM meta WHERE key = ?1", params![key])
                .map_err(storage_err)?;
            Ok(())
        })
        .await
    }

    /// Reads the device-local storage directory id mapped to `profile_id` (`profile_dirs` table).
    pub async fn profile_dir_for(
        &self,
        profile_id: &str,
    ) -> Result<Option<String>, BrowserRegistryError> {
        let profile_id = profile_id.to_string();
        self.with_store(move |store| {
            store
                .conn
                .query_row(
                    "SELECT dir_id FROM profile_dirs WHERE profile_id = ?1",
                    params![profile_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_err)
        })
        .await
    }

    /// Maps a shared `profile_id` to its device-local storage directory id.
    pub async fn set_profile_dir(
        &self,
        profile_id: &str,
        dir_id: &str,
    ) -> Result<u64, BrowserRegistryError> {
        let result = self
            .apply(
                vec![BrowserRegistryOp::SetProfileDir {
                    profile_id: profile_id.to_string(),
                    dir_id: dir_id.to_string(),
                }],
                None,
            )
            .await?;
        Ok(result.revision)
    }

    /// Reads the device-local `appSeen` state (`none`, `old`, `aware`).
    pub async fn app_seen(&self) -> Result<AppSeenState, BrowserRegistryError> {
        self.with_store(|store| conn_app_seen(&store.conn)).await
    }

    /// Updates the device-local `appSeen` state (`none`, `old`, `aware`).
    pub async fn set_app_seen(&self, state: AppSeenState) -> Result<u64, BrowserRegistryError> {
        let result = self
            .apply(vec![BrowserRegistryOp::SetAppSeen { state }], None)
            .await?;
        Ok(result.revision)
    }

    /// Inserts or updates a device-local tab instance (including agent-opened tabs).
    pub async fn upsert_instance(
        &self,
        instance: TabInstance,
    ) -> Result<u64, BrowserRegistryError> {
        let result = self
            .apply(
                vec![BrowserRegistryOp::UpsertInstance {
                    tab_id: instance.tab_id,
                    browser_id: instance.browser_id,
                    owner: instance.owner,
                    state: instance.state,
                    is_agent_tab: instance.is_agent_tab,
                    profile_id: instance.profile_id,
                    url: instance.url,
                    title: instance.title,
                }],
                None,
            )
            .await?;
        Ok(result.revision)
    }

    /// Removes a device-local tab instance.
    pub async fn remove_instance(&self, tab_id: &str) -> Result<u64, BrowserRegistryError> {
        let result = self
            .apply(
                vec![BrowserRegistryOp::RemoveInstance {
                    tab_id: tab_id.to_string(),
                }],
                None,
            )
            .await?;
        Ok(result.revision)
    }

    /// Lists all device-local runtime tab instances.
    pub async fn list_instances(&self) -> Result<Vec<TabInstance>, BrowserRegistryError> {
        self.with_store(|store| conn_load_instances(&store.conn))
            .await
    }

    /// Lists device-local agent-opened tabs (the machine's "Agents" group: `is_agent_tab == true`).
    pub async fn list_agent_tabs(&self) -> Result<Vec<TabInstance>, BrowserRegistryError> {
        let instances = self.list_instances().await?;
        Ok(instances
            .into_iter()
            .filter(|inst| inst.is_agent_tab)
            .collect())
    }

    /// Notification triggered whenever a local `apply` commits a mutation to `registry.sqlite`.
    #[must_use]
    pub fn change_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.inner.change_notify)
    }
}

impl ferryx_browser_host::remote::headless_browser_backend::HeadlessRegistryAdapter
    for BrowserRegistryService
{
    fn is_open(&self) -> bool {
        BrowserRegistryService::is_open(self)
    }

    fn remove_instance<'a>(&'a self, tab_id: &'a str) -> ferryx_browser_host::BoxFuture<'a, ()> {
        Box::pin(async move {
            let _ = BrowserRegistryService::remove_instance(self, tab_id).await;
        })
    }

    fn app_seen(&self) -> ferryx_browser_host::BoxFuture<'_, Option<AppSeenState>> {
        Box::pin(async move { BrowserRegistryService::app_seen(self).await.ok() })
    }

    fn profile_dirs(&self) -> ferryx_browser_host::BoxFuture<'_, BTreeMap<String, String>> {
        Box::pin(async move {
            BrowserRegistryService::get(self, None)
                .await
                .map(|snapshot| snapshot.profile_dirs)
                .unwrap_or_default()
        })
    }

    fn set_profile_dir<'a>(
        &'a self,
        profile_id: &'a str,
        dir_id: &'a str,
    ) -> ferryx_browser_host::BoxFuture<'a, ()> {
        Box::pin(async move {
            let _ = BrowserRegistryService::set_profile_dir(self, profile_id, dir_id).await;
        })
    }

    fn upsert_instance(&self, instance: TabInstance) -> ferryx_browser_host::BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = BrowserRegistryService::upsert_instance(self, instance).await;
        })
    }

    fn projected_profiles(&self) -> ferryx_browser_host::BoxFuture<'_, Vec<(String, String)>> {
        Box::pin(async move {
            BrowserRegistryService::read_projected(self)
                .await
                .map(|(_, projected)| {
                    projected
                        .profiles
                        .into_iter()
                        .map(|p| (p.profile_id, p.name))
                        .collect()
                })
                .unwrap_or_default()
        })
    }
}

impl BrowserRegistryService {
    /// Runs `operation` synchronously against `RegistryStore` from a blocking worker thread
    /// (`ferryx_foundation::blocking::run_blocking`). Must NOT be called directly on a Tokio executor thread.
    fn with_store_blocking<T, F>(&self, operation: F) -> Result<T, BrowserRegistryError>
    where
        F: FnOnce(&mut RegistryStore) -> Result<T, BrowserRegistryError>,
    {
        let _gate = self.inner.op_gate.blocking_lock();
        let mut slot = self
            .inner
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &mut *slot {
            RegistrySlot::Open(store) => operation(store),
            RegistrySlot::ClosedForHandover => Err(BrowserRegistryError::Unavailable(
                "browser registry is closed for daemon handover".into(),
            )),
            RegistrySlot::Failed(reason) => Err(BrowserRegistryError::Unavailable(reason.clone())),
            RegistrySlot::Unopened => {
                let mut store = RegistryStore::open(
                    &self.db_path(),
                    &self.lock_path(),
                    self.inner.default_device_id.as_deref(),
                    Duration::ZERO,
                )?;
                let result = operation(&mut store);
                *slot = RegistrySlot::Open(Box::new(store));
                result
            }
        }
    }

    /// Reads the daemon-only sync metadata (`daemon_cursor`, `daemon_key_id`, `sync_opt_out`,
    /// `sync_account_id`, `sync_enabled`, `last_sync_at`, `unseen_collection_seq`) from
    /// `registry.sqlite`.
    pub async fn daemon_sync_meta(
        &self,
    ) -> Result<crate::browser::sync::DaemonSyncMeta, BrowserRegistryError> {
        self.with_store(|store| store.load_daemon_sync_meta()).await
    }

    /// Replaces the daemon-only sync metadata atomically in `registry.sqlite`.
    pub async fn set_daemon_sync_meta(
        &self,
        meta: &crate::browser::sync::DaemonSyncMeta,
    ) -> Result<(), BrowserRegistryError> {
        let meta = meta.clone();
        self.with_store(move |store| store.set_daemon_sync_meta(&meta))
            .await
    }

    /// Persists the explicit user opt-out flag (`sync_opt_out`) in `registry.sqlite` so restarts
    /// never auto-rejoin after `disable`.
    pub async fn set_sync_opt_out(&self, opt_out: bool) -> Result<(), BrowserRegistryError> {
        self.with_store(move |store| {
            conn_set_sync_meta(
                &store.conn,
                SYNC_META_OPT_OUT,
                if opt_out { "1" } else { "0" },
            )
        })
        .await
    }

    /// Persists whether daemon sync is currently enabled in `registry.sqlite`.
    pub async fn set_sync_enabled(&self, enabled: bool) -> Result<(), BrowserRegistryError> {
        self.with_store(move |store| {
            conn_set_sync_meta(
                &store.conn,
                SYNC_META_ENABLED,
                if enabled { "1" } else { "0" },
            )
        })
        .await
    }

    /// Persists the owning account id (`sync_account_id`) in `registry.sqlite`.
    pub async fn set_sync_account_id(
        &self,
        account_id: Option<&str>,
    ) -> Result<(), BrowserRegistryError> {
        let account_id = account_id.map(str::to_string);
        self.with_store(
            move |store| match account_id.as_deref().filter(|s| !s.is_empty()) {
                Some(id) => conn_set_sync_meta(&store.conn, SYNC_META_ACCOUNT_ID, id),
                None => conn_delete_sync_meta(&store.conn, SYNC_META_ACCOUNT_ID),
            },
        )
        .await
    }

    /// Updates `daemon_key_id`; if it differs from stored `daemon_key_id`, clears `daemon_cursor`
    /// to `0`, clears `sync_mirror` and `sync_unseen_collections`, and stores `key_id`.
    pub async fn sync_key_id_or_reset(&self, key_id: &str) -> Result<bool, BrowserRegistryError> {
        let key_id = key_id.to_string();
        self.with_store(move |store| store.sync_key_id_or_reset(&key_id))
            .await
    }

    /// Clears `daemon_cursor`, `daemon_key_id`, `sync_mirror`, and `sync_unseen_collections`
    /// while preserving `sync_opt_out` and `sync_account_id`.
    pub async fn clear_daemon_sync_cursor_and_mirror(&self) -> Result<(), BrowserRegistryError> {
        self.with_store(|store| store.clear_daemon_sync_cursor_and_mirror())
            .await
    }

    /// Reads `(version, hash)` for `(collection, record_id)` from daemon-only `sync_mirror`.
    pub async fn get_sync_mirror(
        &self,
        collection: &str,
        record_id: &str,
    ) -> Result<Option<(i64, String)>, BrowserRegistryError> {
        let collection = collection.to_string();
        let record_id = record_id.to_string();
        self.with_store(move |store| store.get_sync_mirror(&collection, &record_id))
            .await
    }

    /// Upserts one entry in daemon-only `sync_mirror` (reusable by Todo 12 `vault` collection).
    pub async fn set_sync_mirror(
        &self,
        collection: &str,
        record_id: &str,
        version: i64,
        hash: &str,
        updated_at: i64,
    ) -> Result<(), BrowserRegistryError> {
        let collection = collection.to_string();
        let record_id = record_id.to_string();
        let hash = hash.to_string();
        self.with_store(move |store| {
            store.set_sync_mirror(&collection, &record_id, version, &hash, updated_at)
        })
        .await
    }

    /// Clears every `sync_mirror` row for one collection (for example after `delete_collection`).
    pub async fn clear_sync_mirror_collection(
        &self,
        collection: &str,
    ) -> Result<usize, BrowserRegistryError> {
        let collection = collection.to_string();
        self.with_store(move |store| store.clear_sync_mirror_collection(&collection))
            .await
    }

    /// Records the earliest unseen `seq` for an unknown collection without moving the cursor back.
    pub async fn record_unseen_collection(
        &self,
        collection: &str,
        seq: i64,
    ) -> Result<(), BrowserRegistryError> {
        let collection = collection.to_string();
        self.with_store(move |store| {
            store
                .conn
                .execute(
                    "INSERT INTO sync_unseen_collections (collection, first_unseen_seq)
                     VALUES (?1, ?2)
                     ON CONFLICT(collection) DO UPDATE SET
                         first_unseen_seq = MIN(sync_unseen_collections.first_unseen_seq, excluded.first_unseen_seq)",
                    params![collection, seq],
                )
                .map_err(storage_err)?;
            Ok(())
        })
        .await
    }

    /// Removes `collection` from `sync_unseen_collections` once replayed.
    pub async fn clear_unseen_collection(
        &self,
        collection: &str,
    ) -> Result<(), BrowserRegistryError> {
        let collection = collection.to_string();
        self.with_store(move |store| {
            store
                .conn
                .execute(
                    "DELETE FROM sync_unseen_collections WHERE collection = ?1",
                    params![collection],
                )
                .map_err(storage_err)?;
            Ok(())
        })
        .await
    }

    /// Returns this service as a [`crate::browser::sync::SharedSyncBackend`] for `SyncContext`.
    #[must_use]
    pub fn sync_backend(self: &Arc<Self>) -> Arc<dyn crate::browser::sync::SharedSyncBackend> {
        Arc::clone(self) as Arc<dyn crate::browser::sync::SharedSyncBackend>
    }
}

impl crate::browser::sync::SharedSyncBackend for BrowserRegistryService {
    fn load_daemon_sync_meta(
        &self,
    ) -> Result<crate::browser::sync::DaemonSyncMeta, crate::browser::sync::SyncError> {
        self.with_store_blocking(|store| store.load_daemon_sync_meta())
            .map_err(crate::browser::sync::SyncError::local)
    }

    fn sync_key_id_or_reset(&self, key_id: &str) -> Result<bool, crate::browser::sync::SyncError> {
        self.with_store_blocking(|store| store.sync_key_id_or_reset(key_id))
            .map_err(crate::browser::sync::SyncError::local)
    }

    fn get_mirror(
        &self,
        collection: &str,
        record_id: &str,
    ) -> Result<Option<(i64, String)>, crate::browser::sync::SyncError> {
        self.with_store_blocking(|store| store.get_sync_mirror(collection, record_id))
            .map_err(crate::browser::sync::SyncError::local)
    }

    fn set_mirror(
        &self,
        collection: &str,
        record_id: &str,
        version: i64,
        hash: &str,
        updated_at: i64,
    ) -> Result<(), crate::browser::sync::SyncError> {
        self.with_store_blocking(|store| {
            store.set_sync_mirror(collection, record_id, version, hash, updated_at)
        })
        .map_err(crate::browser::sync::SyncError::local)
    }

    fn commit_daemon_pull(
        &self,
        mirrors: &[crate::browser::sync::DaemonSyncMirrorEntry],
        new_cursor: i64,
        newly_unseen: &BTreeMap<String, i64>,
        replayed_collections: &[String],
    ) -> Result<(), crate::browser::sync::SyncError> {
        self.with_store_blocking(|store| {
            store.commit_daemon_pull(mirrors, new_cursor, newly_unseen, replayed_collections)
        })
        .map_err(crate::browser::sync::SyncError::local)
    }

    fn record_daemon_sync_time(
        &self,
        synced_at_ms: i64,
    ) -> Result<(), crate::browser::sync::SyncError> {
        self.with_store_blocking(|store| {
            conn_set_sync_meta(
                &store.conn,
                SYNC_META_LAST_SYNC_AT,
                &synced_at_ms.to_string(),
            )?;
            conn_set_sync_meta(&store.conn, SYNC_META_FIRST_SYNC_DONE, "1")
        })
        .map_err(crate::browser::sync::SyncError::local)
    }

    fn read_shared_state(&self) -> Result<SharedBrowserState, crate::browser::sync::SyncError> {
        self.with_store_blocking(|store| store.read_shared_state().map(|(_, state, _)| state))
            .map_err(crate::browser::sync::SyncError::local)
    }

    fn merge_remote_batch(
        &self,
        batch: &SharedSyncBatch,
        now_ms: i64,
    ) -> Result<bool, crate::browser::sync::SyncError> {
        let (revision, _stats, mutated) = self
            .with_store_blocking(|store| store.merge_remote_batch(batch, now_ms))
            .map_err(crate::browser::sync::SyncError::local)?;
        if mutated {
            self.emit_changed(revision);
        }
        Ok(mutated)
    }

    fn reconcile_stale_offline_pull(
        &self,
        remote: &SharedBrowserState,
        last_sync_at: i64,
        now_ms: i64,
    ) -> Result<(bool, SharedSyncBatch), crate::browser::sync::SyncError> {
        let (revision, outbound, _stats, mutated) = self
            .with_store_blocking(|store| {
                store.reconcile_stale_offline_pull(remote, last_sync_at, now_ms)
            })
            .map_err(crate::browser::sync::SyncError::local)?;
        if mutated {
            self.emit_changed(revision);
        }
        Ok((mutated, outbound))
    }

    fn prune_expired_tombstones(
        &self,
        now_ms: i64,
    ) -> Result<usize, crate::browser::sync::SyncError> {
        let (revision, pruned, mutated) = self
            .with_store_blocking(|store| store.prune_expired_tombstones(now_ms))
            .map_err(crate::browser::sync::SyncError::local)?;
        if mutated {
            self.emit_changed(revision);
        }
        Ok(pruned)
    }

    fn clear_collection_mirror(
        &self,
        collection: &str,
    ) -> Result<usize, crate::browser::sync::SyncError> {
        self.with_store_blocking(|store| store.clear_sync_mirror_collection(collection))
            .map_err(crate::browser::sync::SyncError::local)
    }

    fn record_unseen_collection_for_replay(
        &self,
        collection: &str,
        seq: i64,
    ) -> Result<(), crate::browser::sync::SyncError> {
        self.with_store_blocking(|store| {
            store
                .conn
                .execute(
                    "INSERT INTO sync_unseen_collections (collection, first_unseen_seq)
                     VALUES (?1, ?2)
                     ON CONFLICT(collection) DO UPDATE SET
                         first_unseen_seq = MIN(sync_unseen_collections.first_unseen_seq, excluded.first_unseen_seq)",
                    params![collection, seq],
                )
                .map_err(storage_err)?;
            Ok(())
        })
        .map_err(crate::browser::sync::SyncError::local)
    }
}

fn conn_get_sync_meta(
    conn: &Connection,
    key: &str,
) -> Result<Option<String>, BrowserRegistryError> {
    conn.query_row("SELECT value FROM sync_meta WHERE key = ?1", [key], |row| {
        row.get(0)
    })
    .optional()
    .map_err(storage_err)
}

fn conn_set_sync_meta(
    conn: &Connection,
    key: &str,
    value: &str,
) -> Result<(), BrowserRegistryError> {
    conn.execute(
        "INSERT INTO sync_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(storage_err)?;
    Ok(())
}

fn conn_delete_sync_meta(conn: &Connection, key: &str) -> Result<(), BrowserRegistryError> {
    conn.execute("DELETE FROM sync_meta WHERE key = ?1", [key])
        .map_err(storage_err)?;
    Ok(())
}

fn tx_get_sync_meta(
    tx: &Transaction<'_>,
    key: &str,
) -> Result<Option<String>, BrowserRegistryError> {
    tx.query_row("SELECT value FROM sync_meta WHERE key = ?1", [key], |row| {
        row.get(0)
    })
    .optional()
    .map_err(storage_err)
}

fn tx_set_sync_meta(
    tx: &Transaction<'_>,
    key: &str,
    value: &str,
) -> Result<(), BrowserRegistryError> {
    tx.execute(
        "INSERT INTO sync_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(storage_err)?;
    Ok(())
}

fn tx_delete_sync_meta(tx: &Transaction<'_>, key: &str) -> Result<(), BrowserRegistryError> {
    tx.execute("DELETE FROM sync_meta WHERE key = ?1", [key])
        .map_err(storage_err)?;
    Ok(())
}

#[derive(Default)]
struct DirtySet {
    profiles: BTreeSet<String>,
    spaces: BTreeSet<String>,
    folders: BTreeSet<String>,
    tabs: BTreeSet<String>,
    instances: BTreeSet<String>,
    removed_instances: BTreeSet<String>,
    profile_dirs: BTreeSet<String>,
    app_seen: bool,
    meta: BTreeMap<String, String>,
}

impl DirtySet {
    fn any_changes(&self) -> bool {
        !self.profiles.is_empty()
            || !self.spaces.is_empty()
            || !self.folders.is_empty()
            || !self.tabs.is_empty()
            || !self.instances.is_empty()
            || !self.removed_instances.is_empty()
            || !self.profile_dirs.is_empty()
            || self.app_seen
            || !self.meta.is_empty()
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_single_op(
    tx: &Transaction<'_>,
    op: BrowserRegistryOp,
    now: i64,
    device_id: &str,
    clock: &mut HlcClock,
    state: &mut SharedBrowserState,
    instances: &mut BTreeMap<String, TabInstance>,
    profile_dirs: &mut BTreeMap<String, String>,
    app_seen: &mut AppSeenState,
    dirty: &mut DirtySet,
    created_ids: &mut Vec<String>,
) -> Result<bool, BrowserRegistryError> {
    match op {
        BrowserRegistryOp::OpenTab {
            tab_id,
            space_id,
            profile_id,
            section,
            folder_id,
            rank,
            url,
            title,
            favicon_url,
            engine_hint,
            origin_machine_id,
            origin_workspace_key,
            page_state,
            is_private,
        } => {
            if is_private {
                return Err(BrowserRegistryError::PrivateTabRejected);
            }
            if profile_id.as_deref().is_some_and(is_private_profile_id) {
                return Err(BrowserRegistryError::PrivateTabRejected);
            }
            let tab_id = match tab_id {
                Some(id) => {
                    if !is_valid_id(&id) {
                        return Err(BrowserRegistryError::InvalidOp("invalid tabId".into()));
                    }
                    if let Some(existing) = state.tabs.get(&id) {
                        if existing.is_closed() {
                            return Err(BrowserRegistryError::TabClosed { tab_id: id });
                        }
                        return Err(BrowserRegistryError::InvalidOp(format!(
                            "tab '{id}' already exists"
                        )));
                    }
                    id
                }
                None => format!("tab-{}", uuid::Uuid::new_v4()),
            };
            let resolved_space = resolve_live_space_id(state, space_id.as_deref());
            let resolved_profile = resolve_live_profile_id(
                state,
                profile_id
                    .as_deref()
                    .or_else(|| space_profile_id(state, &resolved_space)),
            )?;
            let shared_section = to_shared_section(section);
            let resolved_folder = if shared_section == SharedTabSection::Pinned {
                resolve_live_folder_id(state, &resolved_space, folder_id.as_deref())
            } else {
                None
            };
            let resolved_rank = match rank {
                Some(r) => {
                    if !is_valid_rank(&r) {
                        return Err(BrowserRegistryError::InvalidOp("invalid rank".into()));
                    }
                    r
                }
                None => next_tab_rank(
                    state,
                    &resolved_space,
                    shared_section,
                    resolved_folder.as_deref(),
                ),
            };
            let record = create_tab(
                state,
                clock,
                now,
                NewSharedTab {
                    tab_id: tab_id.clone(),
                    space_id: resolved_space,
                    profile_id: resolved_profile,
                    section: shared_section,
                    folder_id: resolved_folder,
                    rank: resolved_rank,
                    url,
                    title,
                    favicon_url,
                    engine_hint,
                    origin_machine_id: origin_machine_id.unwrap_or_else(|| device_id.to_string()),
                    origin_workspace_key,
                    page_state: page_state.map(to_shared_page_state),
                },
            )
            .map_err(|err| BrowserRegistryError::from_mutation(err, "tab", &tab_id))?;
            dirty.tabs.insert(record.tab_id.clone());
            created_ids.push(record.tab_id);
            Ok(true)
        }
        BrowserRegistryOp::MoveTab {
            tab_id,
            space_id,
            profile_id,
            section,
            folder_id,
            rank,
        } => {
            if profile_id.as_deref().is_some_and(is_private_profile_id) {
                return Err(BrowserRegistryError::PrivateTabRejected);
            }
            let existing = state
                .tabs
                .get(&tab_id)
                .ok_or_else(|| BrowserRegistryError::NotFound {
                    kind: "tab",
                    id: tab_id.clone(),
                })?
                .clone();
            if existing.is_closed() {
                return Err(BrowserRegistryError::TabClosed { tab_id });
            }
            let target_space = resolve_live_space_id(
                state,
                Some(space_id.as_deref().unwrap_or(&existing.space_id)),
            );
            let target_profile = resolve_live_profile_id(
                state,
                Some(profile_id.as_deref().unwrap_or(&existing.profile_id)),
            )?;
            let target_section = section.map(to_shared_section).unwrap_or(existing.section);
            let patched_folder = folder_id.apply_to(existing.folder_id.clone());
            let target_folder = if target_section == SharedTabSection::Pinned {
                resolve_live_folder_id(state, &target_space, patched_folder.as_deref())
            } else {
                None
            };
            let container_changed = target_space != existing.space_id
                || target_section != existing.section
                || target_folder != existing.folder_id;
            let target_rank = match rank {
                Some(r) => {
                    if !is_valid_rank(&r) {
                        return Err(BrowserRegistryError::InvalidOp("invalid rank".into()));
                    }
                    r
                }
                None if container_changed => next_tab_rank(
                    state,
                    &target_space,
                    target_section,
                    target_folder.as_deref(),
                ),
                None => existing.rank.clone(),
            };
            let updated = move_tab(
                state,
                clock,
                now,
                &tab_id,
                target_space,
                target_profile,
                target_section,
                target_folder,
                target_rank,
            )
            .map_err(|err| BrowserRegistryError::from_mutation(err, "tab", &tab_id))?;
            dirty.tabs.insert(updated.tab_id);
            Ok(true)
        }
        BrowserRegistryOp::NavigateTab {
            tab_id,
            url,
            title,
            favicon_url,
            page_state,
            engine_hint,
        } => {
            let existing = state
                .tabs
                .get(&tab_id)
                .ok_or_else(|| BrowserRegistryError::NotFound {
                    kind: "tab",
                    id: tab_id.clone(),
                })?
                .clone();
            if existing.is_closed() {
                return Err(BrowserRegistryError::TabClosed { tab_id });
            }
            let target_title = title.unwrap_or_else(|| existing.title.clone());
            let target_favicon = favicon_url.apply_to(existing.favicon_url.clone());
            let target_page_state = page_state
                .apply_to(existing.page_state.clone().map(from_shared_page_state))
                .map(to_shared_page_state);
            let target_engine = engine_hint.apply_to(existing.engine_hint.clone());
            let mut updated = navigate_tab(
                state,
                clock,
                now,
                &tab_id,
                url,
                target_title,
                target_favicon,
                target_page_state,
            )
            .map_err(|err| BrowserRegistryError::from_mutation(err, "tab", &tab_id))?;
            if updated.engine_hint != target_engine {
                updated.engine_hint = target_engine;
                state.tabs.insert(updated.tab_id.clone(), updated.clone());
            }
            dirty.tabs.insert(updated.tab_id);
            Ok(true)
        }
        BrowserRegistryOp::UpdateTabPageState { tab_id, page_state } => {
            let existing = state
                .tabs
                .get(&tab_id)
                .ok_or_else(|| BrowserRegistryError::NotFound {
                    kind: "tab",
                    id: tab_id.clone(),
                })?
                .clone();
            if existing.is_closed() {
                return Err(BrowserRegistryError::TabClosed { tab_id });
            }
            let updated = navigate_tab(
                state,
                clock,
                now,
                &tab_id,
                existing.url.clone(),
                existing.title.clone(),
                existing.favicon_url.clone(),
                page_state.map(to_shared_page_state),
            )
            .map_err(|err| BrowserRegistryError::from_mutation(err, "tab", &tab_id))?;
            dirty.tabs.insert(updated.tab_id);
            Ok(true)
        }
        BrowserRegistryOp::CloseTab { tab_id } => {
            let existing =
                state
                    .tabs
                    .get(&tab_id)
                    .ok_or_else(|| BrowserRegistryError::NotFound {
                        kind: "tab",
                        id: tab_id.clone(),
                    })?;
            if existing.is_closed() {
                return Err(BrowserRegistryError::TabClosed { tab_id });
            }
            let closed = close_tab(state, clock, now, &tab_id)
                .map_err(|err| BrowserRegistryError::from_mutation(err, "tab", &tab_id))?;
            dirty.tabs.insert(closed.tab_id.clone());
            if instances
                .get(&tab_id)
                .is_some_and(|inst| !inst.is_agent_tab)
            {
                instances.remove(&tab_id);
                dirty.instances.remove(&tab_id);
                dirty.removed_instances.insert(tab_id);
            }
            Ok(true)
        }
        BrowserRegistryOp::CreateSpace {
            space_id,
            name,
            color,
            icon,
            profile_id,
            rank,
        } => {
            if profile_id.as_deref().is_some_and(is_private_profile_id) {
                return Err(BrowserRegistryError::PrivateTabRejected);
            }
            let space_id = match space_id {
                Some(id) => {
                    if !is_valid_id(&id) {
                        return Err(BrowserRegistryError::InvalidOp("invalid spaceId".into()));
                    }
                    if let Some(existing) = state.spaces.get(&id) {
                        if existing.is_deleted() {
                            return Err(BrowserRegistryError::InvalidOp(format!(
                                "space '{id}' was deleted; create with a new spaceId"
                            )));
                        }
                        return Err(BrowserRegistryError::InvalidOp(format!(
                            "space '{id}' already exists"
                        )));
                    }
                    id
                }
                None => format!("space-{}", uuid::Uuid::new_v4()),
            };
            let resolved_profile = resolve_live_profile_id(state, profile_id.as_deref())?;
            let resolved_color = if color.trim().is_empty() {
                DEFAULT_SPACE_COLOR.to_string()
            } else {
                color
            };
            let resolved_rank = match rank {
                Some(r) => {
                    if !r.is_empty() && !is_valid_rank(&r) {
                        return Err(BrowserRegistryError::InvalidOp("invalid rank".into()));
                    }
                    if r.is_empty() {
                        next_space_rank(state)
                    } else {
                        r
                    }
                }
                None => next_space_rank(state),
            };
            let record = create_space(
                state,
                clock,
                now,
                space_id.clone(),
                name,
                resolved_color,
                icon,
                resolved_profile,
                resolved_rank,
            )
            .map_err(|err| BrowserRegistryError::from_mutation(err, "space", &space_id))?;
            dirty.spaces.insert(record.space_id.clone());
            created_ids.push(record.space_id);
            Ok(true)
        }
        BrowserRegistryOp::RenameSpace {
            space_id,
            name,
            color,
            icon,
            profile_id,
            rank,
        } => {
            if profile_id.as_deref().is_some_and(is_private_profile_id) {
                return Err(BrowserRegistryError::PrivateTabRejected);
            }
            if space_id == DEFAULT_SPACE_ID && !state.spaces.contains_key(DEFAULT_SPACE_ID) {
                state.spaces.insert(
                    DEFAULT_SPACE_ID.to_string(),
                    SharedSpaceRecord {
                        space_id: DEFAULT_SPACE_ID.to_string(),
                        name: DEFAULT_SPACE_NAME.to_string(),
                        color: DEFAULT_SPACE_COLOR.to_string(),
                        icon: None,
                        profile_id: DEFAULT_PROFILE_ID.to_string(),
                        rank: rank_initial(),
                        created_at: now,
                        updated_stamp: HlcStamp::zero(),
                        deleted_stamp: None,
                        extra: BTreeMap::new(),
                    },
                );
            }
            let existing = state
                .spaces
                .get(&space_id)
                .ok_or_else(|| BrowserRegistryError::NotFound {
                    kind: "space",
                    id: space_id.clone(),
                })?
                .clone();
            if existing.is_deleted() {
                return Err(BrowserRegistryError::NotFound {
                    kind: "space",
                    id: space_id,
                });
            }
            let target_name = name.unwrap_or_else(|| existing.name.clone());
            let target_color = color.unwrap_or_else(|| existing.color.clone());
            let target_icon = icon.apply_to(existing.icon.clone());
            let target_profile = resolve_live_profile_id(
                state,
                Some(profile_id.as_deref().unwrap_or(&existing.profile_id)),
            )?;
            let target_rank = rank.unwrap_or_else(|| existing.rank.clone());
            let updated = update_space(
                state,
                clock,
                now,
                &space_id,
                target_name,
                target_color,
                target_icon,
                target_profile,
                target_rank,
            )
            .map_err(|err| BrowserRegistryError::from_mutation(err, "space", &space_id))?;
            dirty.spaces.insert(updated.space_id);
            Ok(true)
        }
        BrowserRegistryOp::DeleteSpace { space_id } => {
            if space_id == DEFAULT_SPACE_ID {
                return Err(BrowserRegistryError::ProtectedRecord(DEFAULT_SPACE_ID));
            }
            if state
                .spaces
                .get(&space_id)
                .is_some_and(SharedSpaceRecord::is_deleted)
            {
                return Ok(false);
            }
            let deleted = delete_space(state, clock, now, &space_id)
                .map_err(|err| BrowserRegistryError::from_mutation(err, "space", &space_id))?;
            dirty.spaces.insert(deleted.space_id);
            Ok(true)
        }
        BrowserRegistryOp::CreateFolder {
            folder_id,
            space_id,
            name,
            parent_id,
            rank,
        } => {
            let folder_id = match folder_id {
                Some(id) => {
                    if !is_valid_id(&id) {
                        return Err(BrowserRegistryError::InvalidOp("invalid folderId".into()));
                    }
                    if let Some(existing) = state.folders.get(&id) {
                        if existing.is_deleted() {
                            return Err(BrowserRegistryError::InvalidOp(format!(
                                "folder '{id}' was deleted; create with a new folderId"
                            )));
                        }
                        return Err(BrowserRegistryError::InvalidOp(format!(
                            "folder '{id}' already exists"
                        )));
                    }
                    id
                }
                None => format!("folder-{}", uuid::Uuid::new_v4()),
            };
            let resolved_space = resolve_live_space_id(state, Some(&space_id));
            let resolved_parent =
                resolve_live_folder_id(state, &resolved_space, parent_id.as_deref())
                    .filter(|pid| pid != &folder_id);
            let resolved_rank = match rank {
                Some(r) => {
                    if !r.is_empty() && !is_valid_rank(&r) {
                        return Err(BrowserRegistryError::InvalidOp("invalid rank".into()));
                    }
                    if r.is_empty() {
                        next_folder_rank(state, &resolved_space, resolved_parent.as_deref())
                    } else {
                        r
                    }
                }
                None => next_folder_rank(state, &resolved_space, resolved_parent.as_deref()),
            };
            let record = create_folder(
                state,
                clock,
                now,
                folder_id.clone(),
                resolved_space,
                name,
                resolved_parent,
                resolved_rank,
            )
            .map_err(|err| BrowserRegistryError::from_mutation(err, "folder", &folder_id))?;
            dirty.folders.insert(record.folder_id.clone());
            created_ids.push(record.folder_id);
            Ok(true)
        }
        BrowserRegistryOp::RenameFolder {
            folder_id,
            name,
            space_id,
            parent_id,
            rank,
        } => {
            let existing = state
                .folders
                .get(&folder_id)
                .ok_or_else(|| BrowserRegistryError::NotFound {
                    kind: "folder",
                    id: folder_id.clone(),
                })?
                .clone();
            if existing.is_deleted() {
                return Err(BrowserRegistryError::NotFound {
                    kind: "folder",
                    id: folder_id,
                });
            }
            let target_space = resolve_live_space_id(
                state,
                Some(space_id.as_deref().unwrap_or(&existing.space_id)),
            );
            let patched_parent = parent_id.apply_to(existing.parent_id.clone());
            if patched_parent.as_deref() == Some(folder_id.as_str()) {
                return Err(BrowserRegistryError::InvalidOp(
                    "folder cannot be its own parent".into(),
                ));
            }
            let target_parent =
                resolve_live_folder_id(state, &target_space, patched_parent.as_deref());
            let target_name = name.unwrap_or_else(|| existing.name.clone());
            let target_rank = rank.unwrap_or_else(|| existing.rank.clone());
            let updated = update_folder(
                state,
                clock,
                now,
                &folder_id,
                target_space,
                target_name,
                target_parent,
                target_rank,
            )
            .map_err(|err| BrowserRegistryError::from_mutation(err, "folder", &folder_id))?;
            dirty.folders.insert(updated.folder_id);
            Ok(true)
        }
        BrowserRegistryOp::DeleteFolder { folder_id } => {
            if state
                .folders
                .get(&folder_id)
                .is_some_and(SharedFolderRecord::is_deleted)
            {
                return Ok(false);
            }
            let deleted = delete_folder(state, clock, now, &folder_id)
                .map_err(|err| BrowserRegistryError::from_mutation(err, "folder", &folder_id))?;
            dirty.folders.insert(deleted.folder_id);
            Ok(true)
        }
        BrowserRegistryOp::CreateProfile {
            profile_id,
            name,
            color,
            icon,
            rank,
        } => {
            if profile_id.as_deref().is_some_and(is_private_profile_id) {
                return Err(BrowserRegistryError::PrivateTabRejected);
            }
            let profile_id = match profile_id {
                Some(id) => {
                    if !is_valid_id(&id) {
                        return Err(BrowserRegistryError::InvalidOp("invalid profileId".into()));
                    }
                    if let Some(existing) = state.profiles.get(&id) {
                        if existing.is_deleted() {
                            return Err(BrowserRegistryError::InvalidOp(format!(
                                "profile '{id}' was deleted; create with a new profileId"
                            )));
                        }
                        return Err(BrowserRegistryError::InvalidOp(format!(
                            "profile '{id}' already exists"
                        )));
                    }
                    id
                }
                None => format!("profile-{}", uuid::Uuid::new_v4()),
            };
            let resolved_rank = match rank {
                Some(r) => {
                    if !r.is_empty() && !is_valid_rank(&r) {
                        return Err(BrowserRegistryError::InvalidOp("invalid rank".into()));
                    }
                    if r.is_empty() {
                        next_profile_rank(state)
                    } else {
                        r
                    }
                }
                None => next_profile_rank(state),
            };
            let record = create_profile(
                state,
                clock,
                now,
                profile_id.clone(),
                name,
                color,
                icon,
                resolved_rank,
            )
            .map_err(|err| BrowserRegistryError::from_mutation(err, "profile", &profile_id))?;
            dirty.profiles.insert(record.profile_id.clone());
            created_ids.push(record.profile_id);
            Ok(true)
        }
        BrowserRegistryOp::RenameProfile {
            profile_id,
            name,
            color,
            icon,
            rank,
        } => {
            if is_private_profile_id(&profile_id) {
                return Err(BrowserRegistryError::PrivateTabRejected);
            }
            if profile_id == DEFAULT_PROFILE_ID && !state.profiles.contains_key(DEFAULT_PROFILE_ID)
            {
                state.profiles.insert(
                    DEFAULT_PROFILE_ID.to_string(),
                    SharedProfileRecord {
                        profile_id: DEFAULT_PROFILE_ID.to_string(),
                        name: DEFAULT_PROFILE_NAME.to_string(),
                        color: None,
                        icon: None,
                        rank: String::new(),
                        created_at: now,
                        updated_stamp: HlcStamp::zero(),
                        deleted_stamp: None,
                        extra: BTreeMap::new(),
                    },
                );
            }
            let existing = state
                .profiles
                .get(&profile_id)
                .ok_or_else(|| BrowserRegistryError::NotFound {
                    kind: "profile",
                    id: profile_id.clone(),
                })?
                .clone();
            if existing.is_deleted() {
                return Err(BrowserRegistryError::NotFound {
                    kind: "profile",
                    id: profile_id,
                });
            }
            let target_name = name.unwrap_or_else(|| existing.name.clone());
            let target_color = color.apply_to(existing.color.clone());
            let target_icon = icon.apply_to(existing.icon.clone());
            let target_rank = rank.unwrap_or_else(|| existing.rank.clone());
            let updated = update_profile(
                state,
                clock,
                now,
                &profile_id,
                target_name,
                target_color,
                target_icon,
                target_rank,
            )
            .map_err(|err| BrowserRegistryError::from_mutation(err, "profile", &profile_id))?;
            dirty.profiles.insert(updated.profile_id);
            Ok(true)
        }
        BrowserRegistryOp::DeleteProfile { profile_id } => {
            if is_private_profile_id(&profile_id) {
                return Err(BrowserRegistryError::PrivateTabRejected);
            }
            if profile_id == DEFAULT_PROFILE_ID {
                return Err(BrowserRegistryError::ProtectedRecord(DEFAULT_PROFILE_ID));
            }
            if state
                .profiles
                .get(&profile_id)
                .is_some_and(SharedProfileRecord::is_deleted)
            {
                return Ok(false);
            }
            let deleted = delete_profile(state, clock, now, &profile_id)
                .map_err(|err| BrowserRegistryError::from_mutation(err, "profile", &profile_id))?;
            dirty.profiles.insert(deleted.profile_id);
            Ok(true)
        }
        BrowserRegistryOp::UpsertInstance {
            tab_id,
            browser_id,
            owner,
            state: inst_state,
            is_agent_tab,
            profile_id,
            url,
            title,
        } => {
            if !is_valid_id(&tab_id) || !is_valid_id(&browser_id) {
                return Err(BrowserRegistryError::InvalidOp(
                    "invalid tabId or browserId for instance".into(),
                ));
            }
            if profile_id.as_deref().is_some_and(is_private_profile_id) {
                return Err(BrowserRegistryError::PrivateTabRejected);
            }
            if let Some(shared) = state.tabs.get(&tab_id) {
                if shared.is_closed() {
                    return Err(BrowserRegistryError::TabClosed { tab_id });
                }
                if is_agent_tab {
                    return Err(BrowserRegistryError::InvalidOp(
                        "shared tab cannot be marked as an agent-only tab".into(),
                    ));
                }
            }
            let new_instance = TabInstance {
                tab_id: tab_id.clone(),
                browser_id,
                owner,
                state: inst_state,
                is_agent_tab,
                profile_id,
                url,
                title,
                updated_at: now,
            };
            let changed = instances.get(&tab_id).is_none_or(|prev| {
                prev.browser_id != new_instance.browser_id
                    || prev.owner != new_instance.owner
                    || prev.state != new_instance.state
                    || prev.is_agent_tab != new_instance.is_agent_tab
                    || prev.profile_id != new_instance.profile_id
                    || prev.url != new_instance.url
                    || prev.title != new_instance.title
            });
            if changed {
                instances.insert(tab_id.clone(), new_instance);
                dirty.removed_instances.remove(&tab_id);
                dirty.instances.insert(tab_id);
                Ok(true)
            } else {
                Ok(false)
            }
        }
        BrowserRegistryOp::RemoveInstance { tab_id } => {
            if instances.remove(&tab_id).is_some() {
                dirty.instances.remove(&tab_id);
                dirty.removed_instances.insert(tab_id);
                Ok(true)
            } else {
                Ok(false)
            }
        }
        BrowserRegistryOp::KeepAgentTab {
            tab_id,
            new_tab_id,
            space_id,
            profile_id,
            section,
            folder_id,
            rank,
            origin_machine_id,
            origin_workspace_key,
        } => {
            let agent_instance = instances
                .get(&tab_id)
                .filter(|inst| inst.is_agent_tab)
                .cloned()
                .ok_or_else(|| BrowserRegistryError::NotFound {
                    kind: "agentTab",
                    id: tab_id.clone(),
                })?;
            if profile_id
                .as_deref()
                .or(agent_instance.profile_id.as_deref())
                .is_some_and(is_private_profile_id)
            {
                return Err(BrowserRegistryError::PrivateTabRejected);
            }
            let target_tab_id = new_tab_id.unwrap_or_else(|| tab_id.clone());
            if !is_valid_id(&target_tab_id) {
                return Err(BrowserRegistryError::InvalidOp(
                    "invalid target tabId".into(),
                ));
            }
            if let Some(existing) = state.tabs.get(&target_tab_id) {
                if existing.is_closed() {
                    return Err(BrowserRegistryError::TabClosed {
                        tab_id: target_tab_id,
                    });
                }
                return Err(BrowserRegistryError::InvalidOp(format!(
                    "tab '{target_tab_id}' already exists"
                )));
            }
            let url = agent_instance.url.clone().unwrap_or_default();
            let title = agent_instance.title.clone().unwrap_or_default();
            let resolved_space = resolve_live_space_id(state, space_id.as_deref());
            let resolved_profile = resolve_live_profile_id(
                state,
                profile_id
                    .as_deref()
                    .or(agent_instance.profile_id.as_deref())
                    .or_else(|| space_profile_id(state, &resolved_space)),
            )?;
            let shared_section = to_shared_section(section);
            let resolved_folder = if shared_section == SharedTabSection::Pinned {
                resolve_live_folder_id(state, &resolved_space, folder_id.as_deref())
            } else {
                None
            };
            let resolved_rank = match rank {
                Some(r) => {
                    if !is_valid_rank(&r) {
                        return Err(BrowserRegistryError::InvalidOp("invalid rank".into()));
                    }
                    r
                }
                None => next_tab_rank(
                    state,
                    &resolved_space,
                    shared_section,
                    resolved_folder.as_deref(),
                ),
            };
            let record = create_tab(
                state,
                clock,
                now,
                NewSharedTab {
                    tab_id: target_tab_id.clone(),
                    space_id: resolved_space,
                    profile_id: resolved_profile,
                    section: shared_section,
                    folder_id: resolved_folder,
                    rank: resolved_rank,
                    url,
                    title,
                    favicon_url: None,
                    engine_hint: None,
                    origin_machine_id: origin_machine_id.unwrap_or_else(|| device_id.to_string()),
                    origin_workspace_key,
                    page_state: None,
                },
            )
            .map_err(|err| BrowserRegistryError::from_mutation(err, "tab", &target_tab_id))?;
            dirty.tabs.insert(record.tab_id.clone());
            created_ids.push(record.tab_id.clone());

            if target_tab_id != tab_id {
                instances.remove(&tab_id);
                dirty.instances.remove(&tab_id);
                dirty.removed_instances.insert(tab_id);
            }
            instances.insert(
                target_tab_id.clone(),
                TabInstance {
                    tab_id: target_tab_id.clone(),
                    browser_id: agent_instance.browser_id,
                    owner: agent_instance.owner,
                    state: agent_instance.state,
                    is_agent_tab: false,
                    profile_id: Some(record.profile_id),
                    url: Some(record.url),
                    title: Some(record.title),
                    updated_at: now,
                },
            );
            dirty.removed_instances.remove(&target_tab_id);
            dirty.instances.insert(target_tab_id);
            Ok(true)
        }
        BrowserRegistryOp::SetProfileDir { profile_id, dir_id } => {
            if is_private_profile_id(&profile_id) {
                return Err(BrowserRegistryError::PrivateTabRejected);
            }
            if !is_valid_id(&profile_id) || dir_id.trim().is_empty() || dir_id.len() > 512 {
                return Err(BrowserRegistryError::InvalidOp(
                    "invalid profileId or dirId".into(),
                ));
            }
            if profile_dirs.get(&profile_id).map(String::as_str) == Some(dir_id.as_str()) {
                return Ok(false);
            }
            profile_dirs.insert(profile_id.clone(), dir_id);
            dirty.profile_dirs.insert(profile_id);
            Ok(true)
        }
        BrowserRegistryOp::SetAppSeen { state: next_seen } => {
            if *app_seen == next_seen {
                return Ok(false);
            }
            *app_seen = next_seen;
            dirty.app_seen = true;
            Ok(true)
        }
        BrowserRegistryOp::ImportSnapshot {
            import_key,
            profiles,
            spaces,
            folders,
            tabs,
            profile_dirs: import_profile_dirs,
            app_seen: import_app_seen,
        } => apply_import_snapshot(
            tx,
            import_key,
            profiles,
            spaces,
            folders,
            tabs,
            import_profile_dirs,
            import_app_seen,
            now,
            device_id,
            clock,
            state,
            profile_dirs,
            app_seen,
            dirty,
            created_ids,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_import_snapshot(
    tx: &Transaction<'_>,
    import_key: String,
    profiles: Vec<ImportProfileInput>,
    spaces: Vec<ImportSpaceInput>,
    folders: Vec<ImportFolderInput>,
    tabs: Vec<ImportTabInput>,
    import_profile_dirs: BTreeMap<String, String>,
    import_app_seen: Option<AppSeenState>,
    now: i64,
    device_id: &str,
    clock: &mut HlcClock,
    state: &mut SharedBrowserState,
    profile_dirs: &mut BTreeMap<String, String>,
    app_seen: &mut AppSeenState,
    dirty: &mut DirtySet,
    created_ids: &mut Vec<String>,
) -> Result<bool, BrowserRegistryError> {
    if !import_key.is_empty() {
        let meta_key = format!("{META_IMPORT_PREFIX}{import_key}");
        if dirty.meta.contains_key(&meta_key) || tx_get_meta(tx, &meta_key)?.is_some() {
            return Ok(false);
        }
        dirty.meta.insert(meta_key, "1".to_string());
    }

    let mut imported_any = !import_key.is_empty();

    for profile in profiles {
        if is_private_profile_id(&profile.profile_id)
            || !is_valid_id(&profile.profile_id)
            || profile.name.trim().is_empty()
            || state.profiles.contains_key(&profile.profile_id)
        {
            continue;
        }
        let rank = profile
            .rank
            .filter(|r| r.is_empty() || is_valid_rank(r))
            .unwrap_or_else(|| next_profile_rank(state));
        if let Ok(record) = create_profile(
            state,
            clock,
            now,
            profile.profile_id,
            profile.name,
            profile.color,
            profile.icon,
            rank,
        ) {
            dirty.profiles.insert(record.profile_id.clone());
            created_ids.push(record.profile_id);
            imported_any = true;
        }
    }

    for space in spaces {
        if !is_valid_id(&space.space_id)
            || space.name.trim().is_empty()
            || space
                .profile_id
                .as_deref()
                .is_some_and(is_private_profile_id)
            || state.spaces.contains_key(&space.space_id)
        {
            continue;
        }
        let Ok(resolved_profile) = resolve_live_profile_id(state, space.profile_id.as_deref())
        else {
            continue;
        };
        let color = if space.color.trim().is_empty() {
            DEFAULT_SPACE_COLOR.to_string()
        } else {
            space.color
        };
        let rank = space
            .rank
            .filter(|r| !r.is_empty() && is_valid_rank(r))
            .unwrap_or_else(|| next_space_rank(state));
        if let Ok(record) = create_space(
            state,
            clock,
            now,
            space.space_id,
            space.name,
            color,
            space.icon,
            resolved_profile,
            rank,
        ) {
            dirty.spaces.insert(record.space_id.clone());
            created_ids.push(record.space_id);
            imported_any = true;
        }
    }

    for folder in folders {
        if !is_valid_id(&folder.folder_id)
            || folder.name.trim().is_empty()
            || state.folders.contains_key(&folder.folder_id)
        {
            continue;
        }
        let resolved_space = resolve_live_space_id(state, Some(&folder.space_id));
        let resolved_parent =
            resolve_live_folder_id(state, &resolved_space, folder.parent_id.as_deref())
                .filter(|pid| pid != &folder.folder_id);
        let rank = folder
            .rank
            .filter(|r| !r.is_empty() && is_valid_rank(r))
            .unwrap_or_else(|| {
                next_folder_rank(state, &resolved_space, resolved_parent.as_deref())
            });
        if let Ok(record) = create_folder(
            state,
            clock,
            now,
            folder.folder_id,
            resolved_space,
            folder.name,
            resolved_parent,
            rank,
        ) {
            dirty.folders.insert(record.folder_id.clone());
            created_ids.push(record.folder_id);
            imported_any = true;
        }
    }

    for tab in tabs {
        if tab.is_private
            || tab.profile_id.as_deref().is_some_and(is_private_profile_id)
            || !is_syncable_shared_tab_url(&tab.url)
        {
            continue;
        }
        let tab_id = match tab.tab_id {
            Some(id) if is_valid_id(&id) => {
                if state.tabs.contains_key(&id) {
                    continue;
                }
                id
            }
            Some(_) => continue,
            None => format!("tab-{}", uuid::Uuid::new_v4()),
        };
        let resolved_space = resolve_live_space_id(state, tab.space_id.as_deref());
        let Ok(resolved_profile) = resolve_live_profile_id(
            state,
            tab.profile_id
                .as_deref()
                .or_else(|| space_profile_id(state, &resolved_space)),
        ) else {
            continue;
        };
        let shared_section = to_shared_section(tab.section);
        let resolved_folder = if shared_section == SharedTabSection::Pinned {
            resolve_live_folder_id(state, &resolved_space, tab.folder_id.as_deref())
        } else {
            None
        };
        let rank = tab.rank.filter(|r| is_valid_rank(r)).unwrap_or_else(|| {
            next_tab_rank(
                state,
                &resolved_space,
                shared_section,
                resolved_folder.as_deref(),
            )
        });
        let safe_favicon = tab
            .favicon_url
            .filter(|u| u.is_empty() || is_safe_favicon_url(u));
        let safe_page_state = tab.page_state.map(to_shared_page_state).filter(|ps| {
            (ps.for_url.is_empty() || is_syncable_shared_tab_url(&ps.for_url))
                && ps.scroll_x.is_finite()
                && ps.scroll_y.is_finite()
                && ps.zoom.is_finite()
                && ps.zoom > 0.0
        });
        if let Ok(record) = create_tab(
            state,
            clock,
            now,
            NewSharedTab {
                tab_id,
                space_id: resolved_space,
                profile_id: resolved_profile,
                section: shared_section,
                folder_id: resolved_folder,
                rank,
                url: tab.url,
                title: tab.title,
                favicon_url: safe_favicon,
                engine_hint: tab.engine_hint,
                origin_machine_id: tab
                    .origin_machine_id
                    .unwrap_or_else(|| device_id.to_string()),
                origin_workspace_key: tab.origin_workspace_key,
                page_state: safe_page_state,
            },
        ) {
            dirty.tabs.insert(record.tab_id.clone());
            created_ids.push(record.tab_id);
            imported_any = true;
        }
    }

    for (profile_id, dir_id) in import_profile_dirs {
        if is_private_profile_id(&profile_id)
            || !is_valid_id(&profile_id)
            || dir_id.trim().is_empty()
            || dir_id.len() > 512
        {
            continue;
        }
        if profile_dirs.get(&profile_id).map(String::as_str) != Some(dir_id.as_str()) {
            profile_dirs.insert(profile_id.clone(), dir_id);
            dirty.profile_dirs.insert(profile_id);
            imported_any = true;
        }
    }

    // Number local duplicate profile names that BOTH have a directory on this machine before the
    // first push, because other machines cannot see which profile directories exist here.
    let disambiguated = disambiguate_local_duplicate_profiles(state, profile_dirs, clock, now);
    for profile_id in disambiguated.into_keys() {
        dirty.profiles.insert(profile_id);
        imported_any = true;
    }

    if let Some(seen) = import_app_seen {
        if *app_seen != seen {
            *app_seen = seen;
            dirty.app_seen = true;
            imported_any = true;
        }
    }

    Ok(imported_any)
}

#[allow(clippy::too_many_arguments)]
fn persist_dirty(
    tx: &Transaction<'_>,
    rev_i64: i64,
    next_rev: u64,
    clock: &HlcClock,
    app_seen: AppSeenState,
    state: &SharedBrowserState,
    instances: &BTreeMap<String, TabInstance>,
    profile_dirs: &BTreeMap<String, String>,
    dirty: &DirtySet,
) -> Result<(), BrowserRegistryError> {
    for id in &dirty.profiles {
        if let Some(record) = state.profiles.get(id) {
            tx_upsert_profile(tx, record, rev_i64)?;
        }
    }
    for id in &dirty.spaces {
        if let Some(record) = state.spaces.get(id) {
            tx_upsert_space(tx, record, rev_i64)?;
        }
    }
    for id in &dirty.folders {
        if let Some(record) = state.folders.get(id) {
            tx_upsert_folder(tx, record, rev_i64)?;
        }
    }
    for id in &dirty.tabs {
        if let Some(record) = state.tabs.get(id) {
            tx_upsert_tab(tx, record, rev_i64)?;
        }
    }
    for tab_id in &dirty.removed_instances {
        tx.execute("DELETE FROM instances WHERE tab_id = ?1", params![tab_id])
            .map_err(storage_err)?;
    }
    for tab_id in &dirty.instances {
        if let Some(inst) = instances.get(tab_id) {
            tx.execute(
                "INSERT INTO instances (tab_id, browser_id, owner, state, is_agent_tab, profile_id, url, title, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(tab_id) DO UPDATE SET
                     browser_id = excluded.browser_id,
                     owner = excluded.owner,
                     state = excluded.state,
                     is_agent_tab = excluded.is_agent_tab,
                     profile_id = excluded.profile_id,
                     url = excluded.url,
                     title = excluded.title,
                     updated_at = excluded.updated_at",
                params![
                    inst.tab_id,
                    inst.browser_id,
                    inst.owner.as_str(),
                    inst.state.as_str(),
                    if inst.is_agent_tab { 1i64 } else { 0i64 },
                    inst.profile_id,
                    inst.url,
                    inst.title,
                    inst.updated_at,
                ],
            )
            .map_err(storage_err)?;
        }
    }
    for profile_id in &dirty.profile_dirs {
        if let Some(dir_id) = profile_dirs.get(profile_id) {
            tx.execute(
                "INSERT INTO profile_dirs (profile_id, dir_id) VALUES (?1, ?2)
                 ON CONFLICT(profile_id) DO UPDATE SET dir_id = excluded.dir_id",
                params![profile_id, dir_id],
            )
            .map_err(storage_err)?;
        }
    }
    if dirty.app_seen {
        tx_set_meta(tx, META_APP_SEEN, app_seen.as_str())?;
    }
    for (key, value) in &dirty.meta {
        tx_set_meta(tx, key, value)?;
    }
    tx_set_meta(tx, META_REVISION, &next_rev.to_string())?;
    let clock_json = serde_json::to_string(clock).map_err(storage_err)?;
    tx_set_meta(tx, META_HLC, &clock_json)?;
    Ok(())
}

fn replace_shared_state(
    tx: &Transaction<'_>,
    before: &SharedBrowserState,
    after: &SharedBrowserState,
    rev_i64: i64,
) -> Result<(), BrowserRegistryError> {
    for id in before.profiles.keys() {
        if !after.profiles.contains_key(id) {
            tx.execute("DELETE FROM profiles WHERE profile_id = ?1", params![id])
                .map_err(storage_err)?;
        }
    }
    for (id, record) in &after.profiles {
        if before.profiles.get(id) != Some(record) {
            tx_upsert_profile(tx, record, rev_i64)?;
        }
    }
    for id in before.spaces.keys() {
        if !after.spaces.contains_key(id) {
            tx.execute("DELETE FROM spaces WHERE space_id = ?1", params![id])
                .map_err(storage_err)?;
        }
    }
    for (id, record) in &after.spaces {
        if before.spaces.get(id) != Some(record) {
            tx_upsert_space(tx, record, rev_i64)?;
        }
    }
    for id in before.folders.keys() {
        if !after.folders.contains_key(id) {
            tx.execute("DELETE FROM folders WHERE folder_id = ?1", params![id])
                .map_err(storage_err)?;
        }
    }
    for (id, record) in &after.folders {
        if before.folders.get(id) != Some(record) {
            tx_upsert_folder(tx, record, rev_i64)?;
        }
    }
    for id in before.tabs.keys() {
        if !after.tabs.contains_key(id) {
            tx.execute("DELETE FROM shared_tabs WHERE tab_id = ?1", params![id])
                .map_err(storage_err)?;
        }
    }
    for (id, record) in &after.tabs {
        if before.tabs.get(id) != Some(record) {
            tx_upsert_tab(tx, record, rev_i64)?;
        }
    }
    Ok(())
}

fn tx_upsert_profile(
    tx: &Transaction<'_>,
    record: &SharedProfileRecord,
    rev: i64,
) -> Result<(), BrowserRegistryError> {
    let json = serde_json::to_string(record).map_err(storage_err)?;
    tx.execute(
        "INSERT INTO profiles (profile_id, record_json, updated_rev) VALUES (?1, ?2, ?3)
         ON CONFLICT(profile_id) DO UPDATE SET record_json = excluded.record_json, updated_rev = excluded.updated_rev",
        params![record.profile_id, json, rev],
    )
    .map_err(storage_err)?;
    Ok(())
}

fn tx_upsert_space(
    tx: &Transaction<'_>,
    record: &SharedSpaceRecord,
    rev: i64,
) -> Result<(), BrowserRegistryError> {
    let json = serde_json::to_string(record).map_err(storage_err)?;
    tx.execute(
        "INSERT INTO spaces (space_id, record_json, updated_rev) VALUES (?1, ?2, ?3)
         ON CONFLICT(space_id) DO UPDATE SET record_json = excluded.record_json, updated_rev = excluded.updated_rev",
        params![record.space_id, json, rev],
    )
    .map_err(storage_err)?;
    Ok(())
}

fn tx_upsert_folder(
    tx: &Transaction<'_>,
    record: &SharedFolderRecord,
    rev: i64,
) -> Result<(), BrowserRegistryError> {
    let json = serde_json::to_string(record).map_err(storage_err)?;
    tx.execute(
        "INSERT INTO folders (folder_id, record_json, updated_rev) VALUES (?1, ?2, ?3)
         ON CONFLICT(folder_id) DO UPDATE SET record_json = excluded.record_json, updated_rev = excluded.updated_rev",
        params![record.folder_id, json, rev],
    )
    .map_err(storage_err)?;
    Ok(())
}

fn tx_upsert_tab(
    tx: &Transaction<'_>,
    record: &SharedTabRecord,
    rev: i64,
) -> Result<(), BrowserRegistryError> {
    let json = serde_json::to_string(record).map_err(storage_err)?;
    tx.execute(
        "INSERT INTO shared_tabs (tab_id, record_json, updated_rev) VALUES (?1, ?2, ?3)
         ON CONFLICT(tab_id) DO UPDATE SET record_json = excluded.record_json, updated_rev = excluded.updated_rev",
        params![record.tab_id, json, rev],
    )
    .map_err(storage_err)?;
    Ok(())
}

fn build_snapshot(
    revision: u64,
    state: &SharedBrowserState,
    instances: Vec<TabInstance>,
    profile_dirs: BTreeMap<String, String>,
    app_seen: AppSeenState,
) -> Result<BrowserRegistrySnapshot, BrowserRegistryError> {
    let projected_view = project_shared_browser(state);
    let projected = serde_json::to_value(&projected_view).map_err(storage_err)?;
    let raw_state = serde_json::to_value(state).map_err(storage_err)?;
    let agent_tabs: Vec<TabInstance> = instances
        .iter()
        .filter(|inst| inst.is_agent_tab)
        .cloned()
        .collect();
    Ok(BrowserRegistrySnapshot {
        revision,
        unchanged: false,
        projected: Some(projected),
        raw_state: Some(raw_state),
        instances,
        agent_tabs,
        profile_dirs,
        app_seen,
    })
}

fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn is_private_profile_id(id: &str) -> bool {
    id.trim().eq_ignore_ascii_case(PRIVATE_PROFILE_ID)
}

fn to_shared_section(section: BrowserRegistryTabSection) -> SharedTabSection {
    match section {
        BrowserRegistryTabSection::Favorite => SharedTabSection::Favorite,
        BrowserRegistryTabSection::Pinned => SharedTabSection::Pinned,
        BrowserRegistryTabSection::Today => SharedTabSection::Today,
    }
}

fn to_shared_page_state(ps: BrowserRegistryPageState) -> TabPageState {
    TabPageState {
        scroll_x: ps.scroll_x,
        scroll_y: ps.scroll_y,
        zoom: ps.zoom,
        for_url: ps.for_url,
        extra: ps.extra,
    }
}

fn from_shared_page_state(ps: TabPageState) -> BrowserRegistryPageState {
    BrowserRegistryPageState {
        scroll_x: ps.scroll_x,
        scroll_y: ps.scroll_y,
        zoom: ps.zoom,
        for_url: ps.for_url,
        extra: ps.extra,
    }
}

fn resolve_live_space_id(state: &SharedBrowserState, requested: Option<&str>) -> String {
    let projected = project_shared_browser(state);
    if let Some(req) = requested {
        if projected.spaces.iter().any(|s| s.space_id == req) {
            return req.to_string();
        }
    }
    projected
        .spaces
        .first()
        .map(|s| s.space_id.clone())
        .unwrap_or_else(|| DEFAULT_SPACE_ID.to_string())
}

fn space_profile_id<'a>(state: &'a SharedBrowserState, space_id: &str) -> Option<&'a str> {
    state
        .spaces
        .get(space_id)
        .filter(|s| !s.is_deleted())
        .map(|s| s.profile_id.as_str())
}

fn resolve_live_profile_id(
    state: &SharedBrowserState,
    requested: Option<&str>,
) -> Result<String, BrowserRegistryError> {
    if let Some(req) = requested {
        if is_private_profile_id(req) {
            return Err(BrowserRegistryError::PrivateTabRejected);
        }
        if req == DEFAULT_PROFILE_ID {
            return Ok(DEFAULT_PROFILE_ID.to_string());
        }
        if state
            .profiles
            .get(req)
            .is_some_and(|profile| !profile.is_deleted())
        {
            return Ok(req.to_string());
        }
    }
    Ok(DEFAULT_PROFILE_ID.to_string())
}

fn resolve_live_folder_id(
    state: &SharedBrowserState,
    space_id: &str,
    requested: Option<&str>,
) -> Option<String> {
    let folder_id = requested?;
    let folder = state.folders.get(folder_id)?;
    if !folder.is_deleted() && folder.space_id == space_id {
        Some(folder_id.to_string())
    } else {
        None
    }
}

fn next_profile_rank(state: &SharedBrowserState) -> String {
    let max_rank = state
        .profiles
        .values()
        .filter(|p| !p.is_deleted() && is_valid_rank(&p.rank))
        .map(|p| p.rank.as_str())
        .max();
    match max_rank {
        Some(rank) => rank_after(rank).unwrap_or_else(|_| rank_initial()),
        None => rank_initial(),
    }
}

fn next_space_rank(state: &SharedBrowserState) -> String {
    let default_rank = rank_initial();
    let max_rank = state
        .spaces
        .values()
        .filter(|s| !s.is_deleted() && is_valid_rank(&s.rank))
        .map(|s| s.rank.as_str())
        .max();
    match max_rank {
        Some(rank) => rank_after(rank).unwrap_or_else(|_| rank_initial()),
        None => rank_after(&default_rank).unwrap_or_else(|_| rank_initial()),
    }
}

fn next_folder_rank(state: &SharedBrowserState, space_id: &str, parent_id: Option<&str>) -> String {
    let max_rank = state
        .folders
        .values()
        .filter(|f| {
            !f.is_deleted()
                && f.space_id == space_id
                && f.parent_id.as_deref() == parent_id
                && is_valid_rank(&f.rank)
        })
        .map(|f| f.rank.as_str())
        .max();
    match max_rank {
        Some(rank) => rank_after(rank).unwrap_or_else(|_| rank_initial()),
        None => rank_initial(),
    }
}

fn next_tab_rank(
    state: &SharedBrowserState,
    space_id: &str,
    section: SharedTabSection,
    folder_id: Option<&str>,
) -> String {
    let max_rank = state
        .tabs
        .values()
        .filter(|t| {
            !t.is_closed()
                && t.space_id == space_id
                && t.section == section
                && t.folder_id.as_deref() == folder_id
                && is_valid_rank(&t.rank)
        })
        .map(|t| t.rank.as_str())
        .max();
    match max_rank {
        Some(rank) => rank_after(rank).unwrap_or_else(|_| rank_initial()),
        None => rank_initial(),
    }
}

fn storage_err(error: impl std::fmt::Display) -> BrowserRegistryError {
    BrowserRegistryError::Storage(error.to_string())
}

fn conn_get_meta(conn: &Connection, key: &str) -> Result<Option<String>, BrowserRegistryError> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
    .map_err(storage_err)
}

fn tx_get_meta(tx: &Transaction<'_>, key: &str) -> Result<Option<String>, BrowserRegistryError> {
    tx.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
    .map_err(storage_err)
}

fn tx_set_meta(tx: &Transaction<'_>, key: &str, value: &str) -> Result<(), BrowserRegistryError> {
    tx.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(storage_err)?;
    Ok(())
}

fn conn_revision(conn: &Connection) -> Result<u64, BrowserRegistryError> {
    Ok(conn_get_meta(conn, META_REVISION)?
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0))
}

fn tx_revision(tx: &Transaction<'_>) -> Result<u64, BrowserRegistryError> {
    Ok(tx_get_meta(tx, META_REVISION)?
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0))
}

fn conn_device_id(conn: &Connection) -> Result<String, BrowserRegistryError> {
    conn_get_meta(conn, META_DEVICE_ID)?
        .filter(|id| is_valid_id(id))
        .ok_or_else(|| BrowserRegistryError::Storage("missing registry device_id".into()))
}

fn tx_device_id(tx: &Transaction<'_>) -> Result<String, BrowserRegistryError> {
    tx_get_meta(tx, META_DEVICE_ID)?
        .filter(|id| is_valid_id(id))
        .ok_or_else(|| BrowserRegistryError::Storage("missing registry device_id".into()))
}

fn conn_hlc_clock(conn: &Connection, device_id: &str) -> Result<HlcClock, BrowserRegistryError> {
    let mut clock = match conn_get_meta(conn, META_HLC)? {
        Some(text) => serde_json::from_str(&text).unwrap_or_else(|_| HlcClock::new(device_id)),
        None => HlcClock::new(device_id),
    };
    if !device_id.is_empty() && clock.device_id != device_id {
        clock.device_id = device_id.to_string();
    }
    Ok(clock)
}

fn tx_hlc_clock(tx: &Transaction<'_>, device_id: &str) -> Result<HlcClock, BrowserRegistryError> {
    let mut clock = match tx_get_meta(tx, META_HLC)? {
        Some(text) => serde_json::from_str(&text).unwrap_or_else(|_| HlcClock::new(device_id)),
        None => HlcClock::new(device_id),
    };
    if !device_id.is_empty() && clock.device_id != device_id {
        clock.device_id = device_id.to_string();
    }
    Ok(clock)
}

fn conn_app_seen(conn: &Connection) -> Result<AppSeenState, BrowserRegistryError> {
    Ok(conn_get_meta(conn, META_APP_SEEN)?
        .as_deref()
        .and_then(AppSeenState::parse)
        .unwrap_or(AppSeenState::None))
}

fn tx_app_seen(tx: &Transaction<'_>) -> Result<AppSeenState, BrowserRegistryError> {
    Ok(tx_get_meta(tx, META_APP_SEEN)?
        .as_deref()
        .and_then(AppSeenState::parse)
        .unwrap_or(AppSeenState::None))
}

fn query_records_since<T: serde::de::DeserializeOwned>(
    conn: &Connection,
    sql: &str,
    since_rev: i64,
) -> Result<Vec<T>, BrowserRegistryError> {
    let mut stmt = conn.prepare_cached(sql).map_err(storage_err)?;
    let rows = stmt
        .query_map(params![since_rev], |row| row.get::<_, String>(0))
        .map_err(storage_err)?;
    let mut out = Vec::new();
    for text in rows {
        let text = text.map_err(storage_err)?;
        let record: T = serde_json::from_str(&text).map_err(storage_err)?;
        out.push(record);
    }
    Ok(out)
}

fn conn_load_shared_state(conn: &Connection) -> Result<SharedBrowserState, BrowserRegistryError> {
    load_shared_state_from(conn)
}

fn tx_load_shared_state(tx: &Transaction<'_>) -> Result<SharedBrowserState, BrowserRegistryError> {
    load_shared_state_from(tx)
}

fn load_shared_state_from(conn: &Connection) -> Result<SharedBrowserState, BrowserRegistryError> {
    let mut state = SharedBrowserState::default();

    {
        let mut stmt = conn
            .prepare("SELECT record_json FROM profiles ORDER BY profile_id")
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(storage_err)?;
        for text in rows {
            let record: SharedProfileRecord =
                serde_json::from_str(&text.map_err(storage_err)?).map_err(storage_err)?;
            state.profiles.insert(record.profile_id.clone(), record);
        }
    }
    {
        let mut stmt = conn
            .prepare("SELECT record_json FROM spaces ORDER BY space_id")
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(storage_err)?;
        for text in rows {
            let record: SharedSpaceRecord =
                serde_json::from_str(&text.map_err(storage_err)?).map_err(storage_err)?;
            state.spaces.insert(record.space_id.clone(), record);
        }
    }
    {
        let mut stmt = conn
            .prepare("SELECT record_json FROM folders ORDER BY folder_id")
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(storage_err)?;
        for text in rows {
            let record: SharedFolderRecord =
                serde_json::from_str(&text.map_err(storage_err)?).map_err(storage_err)?;
            state.folders.insert(record.folder_id.clone(), record);
        }
    }
    {
        let mut stmt = conn
            .prepare("SELECT record_json FROM shared_tabs ORDER BY tab_id")
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(storage_err)?;
        for text in rows {
            let record: SharedTabRecord =
                serde_json::from_str(&text.map_err(storage_err)?).map_err(storage_err)?;
            state.tabs.insert(record.tab_id.clone(), record);
        }
    }
    Ok(state)
}

fn conn_load_instances(conn: &Connection) -> Result<Vec<TabInstance>, BrowserRegistryError> {
    load_instances_from(conn)
}

fn tx_load_instances(tx: &Transaction<'_>) -> Result<Vec<TabInstance>, BrowserRegistryError> {
    load_instances_from(tx)
}

fn load_instances_from(conn: &Connection) -> Result<Vec<TabInstance>, BrowserRegistryError> {
    let mut stmt = conn
        .prepare(
            "SELECT tab_id, browser_id, owner, state, is_agent_tab, profile_id, url, title, updated_at
             FROM instances ORDER BY tab_id",
        )
        .map_err(storage_err)?;
    let rows = stmt
        .query_map([], |row| {
            let owner_text: String = row.get(2)?;
            let state_text: String = row.get(3)?;
            let is_agent_int: i64 = row.get(4)?;
            Ok(TabInstance {
                tab_id: row.get(0)?,
                browser_id: row.get(1)?,
                owner: InstanceOwner::parse(&owner_text).unwrap_or(InstanceOwner::Desktop),
                state: InstanceState::parse(&state_text).unwrap_or(InstanceState::Asleep),
                is_agent_tab: is_agent_int != 0,
                profile_id: row.get(5)?,
                url: row.get(6)?,
                title: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })
        .map_err(storage_err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(storage_err)?);
    }
    Ok(out)
}

fn conn_load_profile_dirs(
    conn: &Connection,
) -> Result<BTreeMap<String, String>, BrowserRegistryError> {
    load_profile_dirs_from(conn)
}

fn tx_load_profile_dirs(
    tx: &Transaction<'_>,
) -> Result<BTreeMap<String, String>, BrowserRegistryError> {
    load_profile_dirs_from(tx)
}

fn load_profile_dirs_from(
    conn: &Connection,
) -> Result<BTreeMap<String, String>, BrowserRegistryError> {
    let mut stmt = conn
        .prepare("SELECT profile_id, dir_id FROM profile_dirs ORDER BY profile_id")
        .map_err(storage_err)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(storage_err)?;
    let mut out = BTreeMap::new();
    for pair in rows {
        let (profile_id, dir_id) = pair.map_err(storage_err)?;
        out.insert(profile_id, dir_id);
    }
    Ok(out)
}

#[cfg(test)]
#[path = "browser_registry_tests.rs"]
mod tests;
