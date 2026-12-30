//! Production keeper integration: which owner each session belongs to, the gates that decide it,
//! and the keeper-backed data path itself.
//!
//! Ownership is persisted per session in a durable record, never inferred from the running process,
//! because it has to outlive the daemon that wrote it. Three rules follow from that and are enforced
//! here rather than at each call site:
//!
//! * the enable flag routes **new** sessions only; a session keeps the owner it was created with,
//!   and a live FD migration is a separate operation that never happens as a side effect of a flip;
//! * disabling the flag leaves keeper-owned sessions attachable, so a flip cannot orphan them;
//! * a rollback to a daemon without keeper support is refused while any keeper-owned session
//!   exists, with a typed error naming the count: such a daemon cannot discover or service them.
//!
//! The keeper is a separate binary reached only across [`KeeperClient`]'s wire, so nothing here
//! links keeper code and no terminal output is ever parsed on the keeper side.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::daemon::keeper_client::{
    KeeperClient, KeeperClientError, KeeperConnectionPool, ReplayReply, KEEPER_MAX_PAYLOAD_BYTES,
};

/// Who owns a session's PTY master. Recorded per session and never re-derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionOwner {
    /// The keeper holds the master. The session survives an abnormal daemon exit.
    Keeper,
    /// The daemon holds the master, as it did before the keeper existed. Lost with the daemon.
    Daemon,
}

impl SessionOwner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keeper => "keeper",
            Self::Daemon => "daemon",
        }
    }
}

/// One session's durable ownership record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnershipRecord {
    pub session_id: String,
    pub owner: SessionOwner,
    /// The monotonic attach epoch this daemon holds for the session. Zero for direct-owned sessions,
    /// which have no keeper to fence.
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub rows: u16,
    /// The child pid the keeper reported at spawn, for the pid+start-time identity acceptance check.
    #[serde(default)]
    pub pid: u32,
    /// The child's kernel start time, so a pid the OS reused is not mistaken for this session.
    #[serde(default)]
    pub process_start_time: Option<u64>,
    /// The keeper generation that holds the master, so retention can refuse to delete a directory
    /// that still owns a session.
    #[serde(default)]
    pub generation: Option<String>,
    #[serde(default)]
    pub created_at: u64,
    /// The newest output offset a checkpoint covers, so a reattach knows what it may skip.
    ///
    /// `0` when no checkpoint is known, which is the only honest answer for a session merely
    /// adopted from discovery: it has a head, not a checkpoint.
    #[serde(default)]
    pub checkpoint_offset: u64,
    /// The broker principal this pane's vault capability was minted for.
    ///
    /// The capability itself lives in the broker's store and survives a daemon exit, but the
    /// daemon that spawned the pane named it only in memory. A keeper-owned pane
    /// outlives the daemon generation that spawned it, so without this field the successor has no
    /// way to revoke the capability when the pane finally ends: it would stay live in the broker
    /// for the rest of that store's life. Only the principal is recorded; the token is never
    /// needed to revoke, because revocation is keyed by principal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_principal: Option<String>,
}

/// The durable ownership table. A missing file is an empty table: a user who never enabled the
/// keeper has no records, which is not an error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnershipTable {
    #[serde(default)]
    pub sessions: BTreeMap<String, OwnershipRecord>,
    /// The current enable flag, persisted next to the records so a restart cannot forget it.
    #[serde(default)]
    pub keeper_ownership_enabled: bool,
    /// The spawn request id each session was *first* dispatched under, keyed by session id.
    ///
    /// This is the durable half of spawn deduplication. The keeper retires a request id it has
    /// already forked, so a retry must present the same id it did the first time: a fresh uuid per
    /// attempt can never match that tombstone and, once the session has been killed, nothing stops
    /// the duplicate from forking a second child. Persisting the id here is what lets a retry after
    /// a daemon restart (the crash path this phase exists for) reuse it instead of minting again.
    ///
    /// Kept out of [`OwnershipRecord`] on purpose: the record is rewritten by reconcile and by
    /// checkpoint commits, and the request id must survive both untouched.
    #[serde(default)]
    pub spawn_requests: BTreeMap<String, String>,
    /// Principals whose vault capability is live but whose revocation no broker has confirmed.
    ///
    /// Security-critical: "enqueued" is not "revoked". An entry is written before the broker is
    /// asked and removed only on confirmation, so a daemon that dies mid-revocation cannot drop the
    /// last reference to a live capability. Ordered, so atomic-replace writes stay byte-stable.
    #[serde(default)]
    pub pending_vault_revocations: BTreeSet<String>,
}

impl OwnershipTable {
    pub fn owner_of(&self, session_id: &str) -> Option<SessionOwner> {
        self.sessions.get(session_id).map(|record| record.owner)
    }

    /// The request id a session's spawn was first dispatched under, when one was recorded.
    pub fn spawn_request_id(&self, session_id: &str) -> Option<&str> {
        self.spawn_requests.get(session_id).map(String::as_str)
    }

    /// Records the request id a spawn is dispatched under. First write wins: a retry of the same
    /// logical spawn must reuse the id already on disk, never replace it with a newer one.
    pub fn remember_spawn_request(&mut self, session_id: &str, request_id: &str) {
        self.spawn_requests
            .entry(session_id.to_string())
            .or_insert_with(|| request_id.to_string());
    }

    pub fn enqueue_vault_revocation(&mut self, principal: &str) {
        self.pending_vault_revocations.insert(principal.to_owned());
    }

    pub fn dequeue_vault_revocation(&mut self, principal: &str) {
        self.pending_vault_revocations.remove(principal);
    }

    pub fn keeper_owned(&self) -> Vec<&OwnershipRecord> {
        self.sessions
            .values()
            .filter(|record| record.owner == SessionOwner::Keeper)
            .collect()
    }

    pub fn keeper_owned_count(&self) -> usize {
        self.keeper_owned().len()
    }

    pub fn record(&mut self, record: OwnershipRecord) {
        self.sessions.insert(record.session_id.clone(), record);
    }

    pub fn forget(&mut self, session_id: &str) -> Option<OwnershipRecord> {
        self.spawn_requests.remove(session_id);
        self.sessions.remove(session_id)
    }

    /// The owner a **new** session gets under the current flag. This is the only place the flag is
    /// consulted for routing, which is what keeps it a new-session-only rule.
    pub fn new_session_owner(&self) -> SessionOwner {
        if self.keeper_ownership_enabled {
            SessionOwner::Keeper
        } else {
            SessionOwner::Daemon
        }
    }
}

/// Why an ownership-table operation could not be completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnershipError {
    /// The durable path could not be resolved (no data directory).
    NoDataDir,
    /// The durable file could not be read or written. The previous content is left in place.
    Io(String),
    /// The file parsed but its schema is not one this build understands.
    Corrupt(String),
}

impl std::fmt::Display for OwnershipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDataDir => write!(f, "no durable data directory for PTY ownership"),
            Self::Io(detail) => write!(f, "PTY ownership store io error: {detail}"),
            Self::Corrupt(detail) => write!(f, "PTY ownership store is unreadable: {detail}"),
        }
    }
}

impl std::error::Error for OwnershipError {}

/// A refusal to change the keeper-ownership flag or roll the daemon back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnershipRefusal {
    /// A rollback to a build without keeper support was requested while keeper sessions are live.
    /// `count` is the exact number the refusal names, so the operator can see what is at stake.
    RollbackWithKeeperSessions { count: usize },
    /// The flag asked for a state the store cannot reach.
    Unsupported { detail: String },
}

impl OwnershipRefusal {
    pub fn message(&self) -> String {
        match self {
            Self::RollbackWithKeeperSessions { count } => format!(
                "ROLLBACK_REFUSED_KEEPER_SESSIONS: {count} session(s) are owned by the PTY keeper; \
                 a daemon without keeper support cannot discover or service them, so the rollback \
                 is refused until those sessions end"
            ),
            Self::Unsupported { detail } => format!("OWNERSHIP_UNSUPPORTED: {detail}"),
        }
    }
}

impl std::fmt::Display for OwnershipRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for OwnershipRefusal {}

/// Name of the durable ownership file inside the private data directory.
pub const OWNERSHIP_FILE_NAME: &str = "pty-ownership.json";

/// The keeper's wire code for "this suffix does not fit one frame", which sends a reattach to the
/// framed `REPLAY` path instead of the inline one.
pub const FRAME_TOO_LARGE_CODE: &str = "FRAME_TOO_LARGE";

/// One page of a checkpoint download, matching the keeper's own clamp.
const CHECKPOINT_FETCH_PAGE_BYTES: u64 = 512 * 1024;

fn keeper_signal_name(signal: crate::terminal::TerminalSignal) -> &'static str {
    use crate::terminal::TerminalSignal as S;
    match signal {
        S::Interrupt => "interrupt",
        S::Terminate => "terminate",
        S::Kill => "kill",
        S::Stop => "stop",
        S::Continue => "continue",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnershipFileStamp {
    exists: bool,
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

#[derive(Debug, Clone)]
struct CachedOwnership {
    stamp: OwnershipFileStamp,
    table: OwnershipTable,
}

/// The durable ownership store: one file, atomic replace, owner-only mode.
pub struct OwnershipStore {
    path: PathBuf,
    cache: parking_lot::RwLock<Option<CachedOwnership>>,
}

impl OwnershipStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            cache: parking_lot::RwLock::new(None),
        }
    }

    /// `~/.ferryx/pty-ownership.json`, beside the daemon's other durable state.
    pub fn for_runtime() -> Result<Self, OwnershipError> {
        let base = crate::daemon::logging::logs_dir()
            .map_err(|_| OwnershipError::NoDataDir)?
            .parent()
            .map(Path::to_path_buf)
            .ok_or(OwnershipError::NoDataDir)?;
        Ok(Self::at(base.join(OWNERSHIP_FILE_NAME)))
    }

    /// A table inside `runtime_dir` itself. Isolation is a different *binding*, never a disabled
    /// feature: an isolated runtime activates ownership in its own directory and leaves the user's
    /// production table untouched.
    pub fn in_runtime_dir(runtime_dir: impl AsRef<Path>) -> Self {
        Self::at(runtime_dir.as_ref().join(OWNERSHIP_FILE_NAME))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn current_file_stamp(&self) -> Result<OwnershipFileStamp, OwnershipError> {
        match fs::metadata(&self.path) {
            Ok(meta) => {
                #[cfg(unix)]
                let ino = {
                    use std::os::unix::fs::MetadataExt as _;
                    meta.ino()
                };
                Ok(OwnershipFileStamp {
                    exists: true,
                    len: meta.len(),
                    modified: meta.modified().ok(),
                    #[cfg(unix)]
                    ino,
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(OwnershipFileStamp {
                exists: false,
                len: 0,
                modified: None,
                #[cfg(unix)]
                ino: 0,
            }),
            Err(error) => Err(OwnershipError::Io(error.to_string())),
        }
    }

    fn with_table<R>(&self, f: impl FnOnce(&OwnershipTable) -> R) -> Result<R, OwnershipError> {
        let stamp = self.current_file_stamp()?;
        {
            let guard = self.cache.read();
            if let Some(cached) = guard.as_ref() {
                if cached.stamp == stamp {
                    let result = f(&cached.table);
                    return Ok(result);
                }
            }
        }
        let table = if !stamp.exists {
            OwnershipTable::default()
        } else {
            match fs::read(&self.path) {
                Ok(bytes) => serde_json::from_slice(&bytes)
                    .map_err(|error| OwnershipError::Corrupt(error.to_string()))?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    OwnershipTable::default()
                }
                Err(error) => return Err(OwnershipError::Io(error.to_string())),
            }
        };
        let result = f(&table);
        if self.current_file_stamp().ok().as_ref() == Some(&stamp) {
            *self.cache.write() = Some(CachedOwnership { stamp, table });
        } else {
            *self.cache.write() = None;
        }
        Ok(result)
    }

    pub fn load(&self) -> Result<OwnershipTable, OwnershipError> {
        self.with_table(Clone::clone)
    }

    /// Publishes the table atomically: a reader either sees the previous document or this one.
    pub fn save(&self, table: &OwnershipTable) -> Result<(), OwnershipError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|error| OwnershipError::Io(error.to_string()))?;
        }
        let json = serde_json::to_vec_pretty(table)
            .map_err(|error| OwnershipError::Io(error.to_string()))?;
        static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
        // The staging name is only unique per process *and* per counter, so a pid reused after a
        // killed process can collide with a stale `tmp-<pid>-0` it left behind. A collision is
        // therefore retried with the next ticket instead of failing `save` once and for all.
        const SAVE_ATTEMPTS: u32 = 64;
        let mut attempt = 0u32;
        let (tmp, file) = loop {
            let tmp = self.path.with_extension(format!(
                "tmp-{}-{}",
                std::process::id(),
                TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            use std::io::Write as _;
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            match options.open(&tmp) {
                Ok(mut file) => {
                    let write = file.write_all(&json).and_then(|()| file.sync_all());
                    match write {
                        Ok(()) => break (tmp, file),
                        Err(error) => {
                            drop(file);
                            let _ = fs::remove_file(&tmp);
                            return Err(OwnershipError::Io(error.to_string()));
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    attempt += 1;
                    if attempt >= SAVE_ATTEMPTS {
                        return Err(OwnershipError::Io(format!(
                            "no free staging file for {} after {SAVE_ATTEMPTS} attempts: {error}",
                            self.path.display()
                        )));
                    }
                    continue;
                }
                Err(error) => return Err(OwnershipError::Io(error.to_string())),
            }
        };
        drop(file);
        if let Err(error) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            *self.cache.write() = None;
            return Err(OwnershipError::Io(error.to_string()));
        }
        if let Ok(stamp) = self.current_file_stamp() {
            *self.cache.write() = Some(CachedOwnership {
                stamp,
                table: table.clone(),
            });
        } else {
            *self.cache.write() = None;
        }
        Ok(())
    }

    /// Serializes every load -> modify -> save transaction in this process. Hold the guard across
    /// the whole sequence; `record`, `forget` and `set_keeper_enabled` take it themselves, so never
    /// call them while holding it (the lock is not reentrant).
    pub fn transaction(&self) -> parking_lot::MutexGuard<'static, ()> {
        static OWNERSHIP_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        OWNERSHIP_LOCK.lock()
    }

    /// Records one session's owner and persists it.
    pub fn record(&self, record: OwnershipRecord) -> Result<OwnershipTable, OwnershipError> {
        let _guard = self.transaction();
        let mut table = self.load()?;
        table.record(record);
        self.save(&table)?;
        Ok(table)
    }

    pub fn forget(&self, session_id: &str) -> Result<OwnershipTable, OwnershipError> {
        let _guard = self.transaction();
        let mut table = self.load()?;
        table.forget(session_id);
        self.save(&table)?;
        Ok(table)
    }

    /// Records the broker principal a keeper-owned pane's capability was minted for.
    ///
    /// A no-op when the table holds no record for the session: the record is written by the spawn
    /// that created the pane, and inventing one here would claim ownership this generation does
    /// not have. A session whose record already names a principal keeps the newer value, because
    /// the only writer is the spawn that minted it.
    pub fn record_vault_principal(
        &self,
        session_id: &str,
        principal: &str,
    ) -> Result<(), OwnershipError> {
        let _guard = self.transaction();
        let mut table = self.load()?;
        let Some(record) = table.sessions.get_mut(session_id) else {
            return Ok(());
        };
        record.vault_principal = Some(principal.to_owned());
        self.save(&table)
    }

    /// The principal recorded for a keeper-owned session, when one was.
    pub fn vault_principal(&self, session_id: &str) -> Option<String> {
        self.with_table(|table| {
            table
                .sessions
                .get(session_id)
                .and_then(|record| record.vault_principal.clone())
        })
        .ok()
        .flatten()
    }

    /// Drops a session's recorded principal once its capability has been revoked.
    ///
    /// A no-op when the table holds no record, so clearing an already-forgotten session cannot
    /// resurrect an entry or fail a close.
    pub fn clear_vault_principal(&self, session_id: &str) -> Result<(), OwnershipError> {
        let _guard = self.transaction();
        let mut table = self.load()?;
        let Some(record) = table.sessions.get_mut(session_id) else {
            return Ok(());
        };
        if record.vault_principal.take().is_none() {
            return Ok(());
        }
        self.save(&table)
    }

    /// Records that `principal` still needs revoking. Called before any broker request.
    pub fn enqueue_vault_revocation(&self, principal: &str) -> Result<(), OwnershipError> {
        let _guard = self.transaction();
        let mut table = self.load()?;
        if !table.pending_vault_revocations.insert(principal.to_owned()) {
            return Ok(());
        }
        self.save(&table)
    }

    /// Drops `principal` from the queue once a broker confirmed its revocation.
    pub fn dequeue_vault_revocation(&self, principal: &str) -> Result<(), OwnershipError> {
        let _guard = self.transaction();
        let mut table = self.load()?;
        if !table.pending_vault_revocations.remove(principal) {
            return Ok(());
        }
        self.save(&table)
    }

    /// Every principal whose revocation is still owed, in sorted order.
    pub fn pending_vault_revocations(&self) -> Vec<String> {
        self.with_table(|table| table.pending_vault_revocations.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Flips the enable flag. Existing sessions keep their recorded owner: the flip is a routing
    /// rule for new sessions, never a migration.
    pub fn set_keeper_enabled(&self, enabled: bool) -> Result<OwnershipTable, OwnershipError> {
        let _guard = self.transaction();
        let mut table = self.load()?;
        table.keeper_ownership_enabled = enabled;
        self.save(&table)?;
        Ok(table)
    }

    /// The rollback gate. Refused, with the exact count, while any keeper-owned session is recorded.
    pub fn refuse_rollback_if_keeper_sessions(&self) -> Result<(), OwnershipRefusal> {
        let count = self
            .with_table(OwnershipTable::keeper_owned_count)
            .map_err(|error| OwnershipRefusal::Unsupported {
                detail: error.to_string(),
            })?;
        if count > 0 {
            return Err(OwnershipRefusal::RollbackWithKeeperSessions { count });
        }
        Ok(())
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

/// Checkpoint cadence: at most one checkpoint per 2 MiB of session output or 60 s, whichever first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointCadence {
    pub max_bytes: u64,
    pub max_interval: Duration,
}

impl Default for CheckpointCadence {
    fn default() -> Self {
        Self {
            max_bytes: 2 * 1024 * 1024,
            max_interval: Duration::from_secs(60),
        }
    }
}

/// The first wait after a checkpoint install failed. A failed install must not be retried on the
/// next frame: that re-serializes the whole terminal state and re-uploads it, which under budget
/// pressure turns one refusal into a per-frame hot loop.
pub const CHECKPOINT_RETRY_BASE: Duration = Duration::from_secs(5);
/// The longest wait between retries of a failing checkpoint.
pub const CHECKPOINT_RETRY_MAX: Duration = Duration::from_secs(300);
/// How many consecutive retryable failures are absorbed with a growing wait before the cadence goes
/// quiet. Recovery continues on the last committed checkpoint plus the replay log throughout.
pub const CHECKPOINT_FAILURES_BEFORE_QUIET: u32 = 6;

/// The wait before the next attempt after `failures` consecutive failures: an exponential backoff
/// off a floor, capped at a ceiling.
///
/// The floor is [`CHECKPOINT_RETRY_BASE`] or an eighth of the cadence, whichever is longer: a longer
/// cadence means a longer tolerable gap, and retrying faster than that would defeat the cadence the
/// plan set. The ceiling is [`CHECKPOINT_RETRY_MAX`], but **never below the floor** -- clamping a
/// long cadence's floor down to the cap would retry *faster* than the cadence, which is the exact
/// hot loop this backoff exists to prevent.
///
/// Typed and pure, so the retry rate is testable without a clock, a keeper or a sleep.
pub fn checkpoint_retry_delay(failures: u32, cadence: CheckpointCadence) -> Duration {
    if failures == 0 {
        return Duration::ZERO;
    }
    let floor = CHECKPOINT_RETRY_BASE.max(cadence.max_interval / 8);
    let ceiling = CHECKPOINT_RETRY_MAX.max(floor);
    if failures >= CHECKPOINT_FAILURES_BEFORE_QUIET {
        return ceiling;
    }
    floor
        .saturating_mul(1u32 << (failures - 1).min(6))
        .min(ceiling)
}

/// Per-session cadence state: how many bytes and how long since the last committed checkpoint.
#[derive(Debug, Clone)]
pub struct CheckpointClock {
    cadence: CheckpointCadence,
    bytes_since: u64,
    last_at: Instant,
    committed_offset: u64,
    /// Consecutive failed installs. Reset by any commit, and what the retry backoff is derived from.
    consecutive_failures: u32,
    /// Nothing is attempted before this instant. `None` means the cadence alone governs.
    retry_after: Option<Instant>,
}

impl CheckpointClock {
    pub fn new(cadence: CheckpointCadence, now: Instant) -> Self {
        Self {
            cadence,
            bytes_since: 0,
            last_at: now,
            committed_offset: 0,
            consecutive_failures: 0,
            retry_after: None,
        }
    }

    pub fn committed_offset(&self) -> u64 {
        self.committed_offset
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// Whether the backoff (rather than the cadence) is currently holding attempts back.
    fn ready(&self, now: Instant) -> bool {
        match self.retry_after {
            Some(retry_at) => now >= retry_at,
            None => true,
        }
    }

    /// Counts produced bytes and reports whether a checkpoint is now due.
    pub fn observe(&mut self, produced: u64, now: Instant) -> bool {
        self.bytes_since = self.bytes_since.saturating_add(produced);
        self.ready(now)
            && (self.bytes_since >= self.cadence.max_bytes
                || now.saturating_duration_since(self.last_at) >= self.cadence.max_interval)
    }

    /// Records a committed checkpoint at `offset` and resets both counters.
    pub fn committed(&mut self, offset: u64, now: Instant) {
        self.committed_offset = offset;
        self.bytes_since = 0;
        self.last_at = now;
        self.consecutive_failures = 0;
        self.retry_after = None;
    }

    /// Records that a checkpoint was due but there was nothing new to commit: no serialized state
    /// yet, or a state that has not advanced past the committed offset.
    ///
    /// Neither is a failure, but both thresholds still reset. Leaving `bytes_since` over the limit
    /// would re-serialize the state on every frame while a session produces nothing committable.
    pub fn postponed(&mut self, now: Instant) {
        self.bytes_since = 0;
        self.last_at = now;
    }

    /// Records that a checkpoint was *attempted* and did not commit, so neither counter keeps
    /// tripping on the same accumulated output.
    ///
    /// Without this a failed install (the keeper's `CHECKPOINT_BUDGET_EXHAUSTED` is sanctioned by
    /// the plan) leaves `bytes_since` above the threshold, and the next frame re-serializes the
    /// whole state and re-uploads up to the cap again: a per-frame hot loop under budget pressure.
    /// `committed_offset` is deliberately untouched, so recovery still resumes from the last state
    /// that really committed and the replay log covers the rest.
    ///
    /// `retryable` comes from the keeper's typed wire code, never from its message. A refusal that
    /// cannot improve (a stale checkpoint, a fenced epoch) still waits out the cadence -- a hot loop
    /// is never the answer -- but is treated as settled at once instead of climbing the backoff.
    pub fn skipped(&mut self, now: Instant, retryable: bool) {
        self.bytes_since = 0;
        self.last_at = now;
        self.consecutive_failures = if retryable {
            self.consecutive_failures.saturating_add(1)
        } else {
            CHECKPOINT_FAILURES_BEFORE_QUIET
        };
        self.retry_after = now.checked_add(checkpoint_retry_delay(
            self.consecutive_failures,
            self.cadence,
        ));
    }

    /// Whether the wall-clock half of the cadence has elapsed since the last commit or skip.
    ///
    /// This exists so an idle session can checkpoint on time. It is evaluated by a timer that is
    /// independent of frame reads: a socket read timeout would have to resume a frame whose header
    /// or payload was only partly read, and reframing from the middle of a frame desynchronizes the
    /// protocol permanently.
    pub fn interval_elapsed(&self, now: Instant) -> bool {
        self.ready(now) && now.saturating_duration_since(self.last_at) >= self.cadence.max_interval
    }

    /// The first instant at which [`Self::interval_elapsed`] holds: the interval after the last
    /// commit or attempt, or the end of a retry backoff if that is later. `None` when it never does.
    pub fn interval_deadline(&self) -> Option<Instant> {
        let due = self.last_at.checked_add(self.cadence.max_interval)?;
        Some(self.retry_after.map_or(due, |retry_at| retry_at.max(due)))
    }
}

/// What one bounded tail read produced.
struct TailRead {
    bytes: Vec<u8>,
    end: u64,
    gap: Option<ReplayGapKind>,
}

/// Where a recovery must start reading, and whether that is past the caller's own offset.
///
/// The keeper's log is authoritative and usually far longer than anything one recovery can hand a
/// reader, whose hub ring is `tail_bytes`. Starting at the caller's offset reads the oldest retained
/// bytes and leaves the ring evicting its own tail as the pump pages forward -- so the history a
/// client is served is a prefix of the stream that ends before the bytes it cares about. Starting at
/// `head - tail_bytes` reads exactly what the ring keeps, so one chunk covers the whole of it.
///
/// `skipped` says the caller's offset was before that window. Nothing was lost: the prefix was never
/// going to fit. The caller still records that its history begins mid-stream.
pub fn recovery_read_start(after_sequence: u64, head: u64, tail_bytes: u64) -> (u64, bool) {
    let window_start = head.saturating_sub(tail_bytes);
    if after_sequence >= window_start {
        return (after_sequence, false);
    }
    (window_start, true)
}

/// What a reattach recovered, and whether the keeper had to drop bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredSession {
    pub session_id: String,
    pub epoch: u64,
    /// The offset the replay/checkpoint data ends at; the next read resumes here.
    pub sequence_offset: u64,
    /// The committed checkpoint the keeper still holds, if any.
    pub checkpoint_id: Option<String>,
    /// The checkpoint's own bytes: the serialized terminal state the retained suffix continues
    /// from. Absent when the keeper holds no checkpoint, or nothing has committed one yet.
    pub checkpoint_bytes: Option<Vec<u8>>,
    /// Bytes replayed after the checkpoint, in order.
    pub replayed: Vec<u8>,
    /// Set when the retained log no longer reached the caller's offset. `replayed` is then empty
    /// and the caller **must** reset its parser before consuming any later byte: this is the
    /// plan's explicitly lossy reset, not a preserved display state.
    pub replay_gap: Option<ReplayGapKind>,
    /// The caller's offset was below the tail this recovery read, so the bytes before the tail were
    /// never read at all. Distinct from [`Self::replay_gap`]: nothing was *lost* by the keeper -- the
    /// prefix was simply beyond what one recovery can retain -- so no parser reset is due, only a
    /// note that this hub's history begins mid-stream.
    pub prefix_skipped: bool,
}

/// The gap offsets, kept separate from `keeper_client::ReplayGap` so this module's public surface
/// does not leak the wire type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayGapKind {
    pub requested_after_sequence: u64,
    pub available_from_sequence: u64,
}

impl RecoveredSession {
    /// True when the caller must reset its terminal parser before applying later output.
    pub fn requires_parser_reset(&self) -> bool {
        self.replay_gap.is_some()
    }
}

/// One item a keeper pump delivers to its reader.
///
/// The gap is an *item in the stream*, not a side channel. The keeper's bytes and the seam that
/// says "output was dropped here" share one ordered channel, so a reader can never apply a post-gap
/// byte to parser state that has not been reset: the only way to reach the bytes is past the seam.
/// Publishing the seam from the pump thread while earlier bytes were still queued made the
/// ordering cosmetic, which is what this type removes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeeperOutput {
    /// Bytes from the keeper's output log, in log order, starting at absolute log `offset`. The
    /// receiver records the offset with the publish, which is what a checkpoint later names.
    Bytes { offset: u64, data: Vec<u8> },
    /// The keeper no longer holds the bytes before this point: reset the parser here.
    Gap,
}

/// Where a pump's output goes: one ordered channel for the bytes (with their log offsets) and the
/// seams between them, for spawned and reattached sessions alike.
#[derive(Debug)]
pub struct PumpSink(pub tokio::sync::mpsc::Sender<KeeperOutput>);

impl PumpSink {
    /// Queues the seam without waiting (the caller is a Tokio worker). `false` means the
    /// receiver is gone.
    pub fn try_gap(&self) -> bool {
        self.0.try_send(KeeperOutput::Gap).is_ok()
    }

    /// Queues the first chunk without waiting. `false` means the receiver is gone.
    pub fn try_bytes(&self, offset: u64, data: Vec<u8>) -> bool {
        self.0
            .try_send(KeeperOutput::Bytes { offset, data })
            .is_ok()
    }

    /// Queues the seam, blocking on a full channel: the pump must not run ahead of its reader's
    /// knowledge that the stream is discontinuous. `false` means the receiver is gone.
    fn blocking_gap(&self) -> bool {
        self.0.blocking_send(KeeperOutput::Gap).is_ok()
    }

    /// Queues bytes, blocking on a full channel. `false` means the receiver is gone.
    fn blocking_bytes(&self, offset: u64, data: Vec<u8>) -> bool {
        self.0
            .blocking_send(KeeperOutput::Bytes { offset, data })
            .is_ok()
    }
}

/// Why a keeper-backed session operation failed.
#[derive(Debug)]
pub enum KeeperSessionError {
    /// The keeper connection failed or refused. The keeper's code is preserved verbatim.
    Keeper(KeeperClientError),
    /// No keeper generation is installed or none can serve this daemon. The existing keeper and its
    /// sessions are preserved: nothing here replaces or prunes one.
    Incompatible(String),
    /// The session is not owned by the keeper, so no keeper verb may act on it.
    NotKeeperOwned { session_id: String },
    /// The keeper accepted only part of a write. The remaining bytes are not in the PTY, so the
    /// caller is told instead of being handed a success that produces no echo.
    ShortWrite {
        session_id: String,
        accepted: usize,
        offered: usize,
    },
    /// The caller's authority no longer held once a keeper connection was free, so no verb was
    /// sent. The caller's refusal is preserved verbatim.
    Unauthorized(String),
}

impl std::fmt::Display for KeeperSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Keeper(error) => write!(f, "{error}"),
            Self::Incompatible(detail) => write!(f, "keeper incompatible: {detail}"),
            Self::NotKeeperOwned { session_id } => {
                write!(f, "session {session_id} is not owned by the keeper")
            }
            Self::ShortWrite {
                session_id,
                accepted,
                offered,
            } => write!(
                f,
                "session {session_id}: the keeper accepted {accepted} of {offered} input bytes"
            ),
            Self::Unauthorized(refusal) => write!(f, "{refusal}"),
        }
    }
}

impl std::error::Error for KeeperSessionError {}

impl From<KeeperClientError> for KeeperSessionError {
    fn from(error: KeeperClientError) -> Self {
        Self::Keeper(error)
    }
}

impl KeeperSessionError {
    /// Whether retrying the same operation could succeed, decided from typed values only.
    ///
    /// Never from a message: the keeper's refusals carry a wire code, and the codes that describe a
    /// condition which will not improve (a fenced epoch, a stale checkpoint, a frame this client
    /// built wrong) are exactly the ones a retry loop must not keep paying for.
    pub fn is_transient(&self) -> bool {
        match self {
            // A dropped or refused connection may come back; a protocol mismatch cannot.
            Self::Keeper(KeeperClientError::Io(_)) => true,
            Self::Keeper(KeeperClientError::Protocol(_)) => false,
            Self::Keeper(error @ KeeperClientError::Refused { .. }) => {
                !error.is_epoch_mismatch() && !error.is_stale_checkpoint()
            }
            // A missing generation, an unowned session or a truncated write is not fixed by
            // trying again: the bytes are gone either way, and the caller must hear about it.
            // A revoked authority is a decision, not a fault: retrying would only be refused again.
            Self::Incompatible(_)
            | Self::NotKeeperOwned { .. }
            | Self::ShortWrite { .. }
            | Self::Unauthorized(_) => false,
        }
    }
}

/// The spec a new keeper-owned session is spawned from: exactly what a keeper `SPAWN` carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeeperSpawnSpec {
    pub session_id: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub cols: u16,
    pub rows: u16,
    /// The idempotency key of this logical spawn, stable across every retry of it.
    pub request_id: String,
}

/// The daemon-side keeper session host. Every method is a real keeper verb; nothing is simulated.
///
/// Every verb is issued on a connection borrowed from [`Self::pool`], never on a connection of its
/// own. The keeper refuses the ninth simultaneous peer, so a host that opened a connection per call
/// (or per session) would put the daemon's own session count against a keeper cap it cannot raise.
/// One pool per runtime keeps the daemon's footprint constant instead.
pub struct KeeperSessionHost {
    runtime_dir: PathBuf,
    pool: Arc<KeeperConnectionPool>,
}

impl KeeperSessionHost {
    pub fn new(runtime_dir: impl Into<PathBuf>) -> Self {
        let runtime_dir = runtime_dir.into();
        let pool = Arc::new(KeeperConnectionPool::new(runtime_dir.clone()));
        Self { runtime_dir, pool }
    }

    /// A host over an existing pool, for a component that must share the runtime's bounded
    /// connection budget instead of opening a second set.
    pub fn sharing_pool(&self) -> Self {
        Self {
            runtime_dir: self.runtime_dir.clone(),
            pool: Arc::clone(&self.pool),
        }
    }

    pub fn for_runtime() -> Self {
        Self::new(crate::daemon::server::get_runtime_dir())
    }

    /// The bounded connections every verb of this host is issued on.
    pub fn pool(&self) -> &Arc<KeeperConnectionPool> {
        &self.pool
    }

    fn with_client<T>(
        &self,
        verb: impl FnOnce(&mut KeeperClient) -> Result<T, KeeperClientError>,
    ) -> Result<T, KeeperSessionError> {
        self.pool
            .with_client(verb)
            .map_err(KeeperSessionError::Keeper)
    }

    /// Spawns a keeper-owned session and records its ownership durably. The spawn is idempotent on
    /// the spec's request id, so a retry after a lost reply returns the existing PTY.
    ///
    /// The request id is written to the durable table **before** the frame is sent, and an id
    /// already on disk wins over the one in `spec`. That ordering is what makes a retry safe across
    /// a daemon restart: the retry reads the id the first attempt dispatched under instead of
    /// minting a new one the keeper's tombstone cannot recognise.
    pub fn spawn(
        &self,
        store: &OwnershipStore,
        spec: &KeeperSpawnSpec,
        epoch: u64,
    ) -> Result<OwnershipRecord, KeeperSessionError> {
        let request_id = self.record_spawn_request(store, &spec.session_id, &spec.request_id)?;
        // The fenced-by-request-id form, always. `spawn` mints an id per call, which is correct
        // only for a spawn that cannot be retried; this path can be retried all the way across a
        // daemon restart, so it must present the id the first attempt dispatched under.
        let reply = self.with_client(|client| {
            client.spawn_with_request_id(
                &spec.session_id,
                &spec.argv,
                &spec.env,
                spec.cwd.as_deref(),
                spec.cols,
                spec.rows,
                epoch,
                Some(request_id.as_str()),
            )
        })?;
        let record = OwnershipRecord {
            session_id: reply.session_id.clone(),
            owner: SessionOwner::Keeper,
            epoch: reply.epoch,
            cols: reply.cols,
            rows: reply.rows,
            pid: reply.pid,
            process_start_time: reply.process_start_time,
            generation: None,
            created_at: now_millis(),
            checkpoint_offset: reply.sequence_offset,
            vault_principal: None,
        };
        store.record(record.clone()).map_err(|error| {
            KeeperSessionError::Incompatible(format!("ownership not persisted: {error}"))
        })?;
        Ok(record)
    }

    /// Records the request id this spawn dispatches under and returns the id to actually send.
    ///
    /// A crash between this write and the reply leaves the id on disk with a `Reserved` admission
    /// slot, which is exactly the state a retry must resume from: it re-sends the same id, so the
    /// keeper answers from the child it already forked or refuses the retired id by name. Neither
    /// outcome forks a second child.
    fn record_spawn_request(
        &self,
        store: &OwnershipStore,
        session_id: &str,
        request_id: &str,
    ) -> Result<String, KeeperSessionError> {
        let _guard = store.transaction();
        let mut table = store.load().map_err(|error| {
            KeeperSessionError::Incompatible(format!("ownership not readable: {error}"))
        })?;
        if let Some(recorded) = table.spawn_request_id(session_id) {
            return Ok(recorded.to_string());
        }
        table.remember_spawn_request(session_id, request_id);
        store.save(&table).map_err(|error| {
            KeeperSessionError::Incompatible(format!("spawn request not persisted: {error}"))
        })?;
        Ok(request_id.to_string())
    }

    pub fn write_input(
        &self,
        session_id: &str,
        epoch: u64,
        data: &[u8],
    ) -> Result<u64, KeeperSessionError> {
        self.with_client(|client| client.write(session_id, epoch, data))
    }

    pub fn resize(
        &self,
        session_id: &str,
        epoch: u64,
        cols: u16,
        rows: u16,
    ) -> Result<(), KeeperSessionError> {
        self.with_client(|client| client.resize(session_id, epoch, cols, rows))
    }

    pub fn signal(
        &self,
        session_id: &str,
        epoch: u64,
        signal: &str,
    ) -> Result<(), KeeperSessionError> {
        self.with_client(|client| client.signal(session_id, epoch, signal))
    }

    /// Ends the session's child and forgets it, then drops the durable record.
    ///
    /// `authorize` runs once a pooled connection is held, immediately before `KILL`: the wait for
    /// that connection can last [`crate::daemon::keeper_client::KEEPER_POOL_WAIT`], and a caller
    /// whose authority was revoked during it must not end the child.
    pub fn close(
        &self,
        store: &OwnershipStore,
        session_id: &str,
        epoch: u64,
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), KeeperSessionError> {
        let refusal = self.with_client(|client| match authorize() {
            Ok(()) => client.kill(session_id, epoch).map(|()| None),
            Err(refusal) => Ok(Some(refusal)),
        })?;
        if let Some(refusal) = refusal {
            return Err(KeeperSessionError::Unauthorized(refusal));
        }
        store.forget(session_id).map_err(|error| {
            KeeperSessionError::Incompatible(format!("ownership not cleared: {error}"))
        })?;
        Ok(())
    }

    /// Reads one page of the session's output from `from_sequence`, fenced at `epoch`.
    ///
    /// This is the whole live-output path: the keeper answers with the retained bytes the reader has
    /// not taken yet, or a gap event when the log no longer reaches that offset. Polling it from a
    /// small shared pool is what keeps the daemon's keeper connections bounded, where a permanent
    /// tap per session made the keeper's connection cap the daemon's session cap.
    pub fn replay_page(
        &self,
        session_id: &str,
        epoch: u64,
        from_sequence: u64,
    ) -> Result<ReplayReply, KeeperSessionError> {
        self.with_client(|client| client.replay_fenced(session_id, epoch, from_sequence))
    }

    /// Attaches the session at `epoch` and recovers everything the caller missed: the committed
    /// checkpoint, then the retained suffix the attach carried, or an explicit replay gap.
    ///
    /// One attach does all of it. The keeper fences the epoch on `ATTACH` and refuses anything at or
    /// below the newest one, so this is the call that establishes which reader owns the session. It
    /// deliberately asks for **no** live tap: the connection goes back to the pool as soon as the
    /// answer is read, and output is drained from then on with [`Self::replay_page`], so N sessions
    /// cost a bounded number of keeper connections instead of one each.
    pub fn attach_and_recover(
        &self,
        session_id: &str,
        epoch: u64,
        after_sequence: u64,
        tail_bytes: Option<u64>,
    ) -> Result<RecoveredSession, KeeperSessionError> {
        let (reply, replayed, delivered) =
            self.with_client(|client| client.attach_recovering(session_id, epoch, after_sequence))?;
        let checkpoint_bytes = self.fetch_checkpoint(session_id, epoch, &reply)?;
        let gap = reply.gap.map(|gap| ReplayGapKind {
            requested_after_sequence: gap.requested_after_sequence,
            available_from_sequence: gap.available_from_sequence,
        });
        // The attach answers with the session head and one page of the suffix. When the caller's
        // offset is further back than a single recovery can retain, that page is the *wrong* page:
        // it is the oldest retained bytes, and the ring would evict most of everything the pump
        // added after it. Reading the tail instead makes the first chunk the pump publishes the
        // whole history a reader can be served, so the first attach after recovery is already
        // correct rather than a prefix that only becomes the history once the last page lands.
        //
        // Only without a checkpoint. A restored checkpoint is the terminal state the *next* byte
        // continues from, so the feed must start exactly where it ends; skipping part of that
        // suffix would apply post-skip bytes to state that never saw them. With no checkpoint the
        // parser starts empty, and a tail it parses from its first byte is a history that begins
        // mid-stream rather than a corrupted one.
        if gap.is_none() && checkpoint_bytes.is_none() {
            if let Some(tail) = tail_bytes {
                let (start, skipped) =
                    recovery_read_start(after_sequence, reply.sequence_offset, tail);
                if skipped {
                    let tail = self.read_tail(session_id, epoch, start, reply.sequence_offset)?;
                    return Ok(RecoveredSession {
                        session_id: reply.session_id,
                        epoch: reply.epoch,
                        sequence_offset: tail.end,
                        checkpoint_id: reply.checkpoint_id,
                        checkpoint_bytes,
                        replayed: tail.bytes,
                        replay_gap: tail.gap,
                        prefix_skipped: tail.gap.is_none(),
                    });
                }
            }
        }
        Ok(RecoveredSession {
            session_id: reply.session_id,
            epoch: reply.epoch,
            sequence_offset: delivered,
            checkpoint_id: reply.checkpoint_id,
            checkpoint_bytes,
            replayed,
            replay_gap: gap,
            prefix_skipped: false,
        })
    }

    /// Reads the recovered tail from `start`, following `more` until the keeper has nothing past the
    /// page or `head` is reached.
    ///
    /// Bounded by `head`, not by a page count: the keeper pages in `REPLAY_CHUNK_BYTES` steps, and a
    /// recovery has already decided how much it wants. A gap inside the tail is surfaced rather than
    /// partly applied, because a partial history would be indistinguishable from a complete one.
    fn read_tail(
        &self,
        session_id: &str,
        epoch: u64,
        start: u64,
        head: u64,
    ) -> Result<TailRead, KeeperSessionError> {
        let mut bytes = Vec::new();
        let mut offset = start;
        loop {
            let page = self.replay_page(session_id, epoch, offset)?;
            if let Some(gap) = page.gap {
                return Ok(TailRead {
                    bytes: Vec::new(),
                    end: gap.available_from_sequence,
                    gap: Some(ReplayGapKind {
                        requested_after_sequence: gap.requested_after_sequence,
                        available_from_sequence: gap.available_from_sequence,
                    }),
                });
            }
            let mut forwarded = 0u64;
            for (sequence_offset, data) in &page.chunks {
                let data = decode_base64(data);
                if data.is_empty() {
                    continue;
                }
                offset = sequence_offset.saturating_add(data.len() as u64);
                forwarded = forwarded.saturating_add(data.len() as u64);
                bytes.extend_from_slice(&data);
            }
            // No progress and nothing past this point: the keeper has no more retained output, so
            // the tail is what has been read.
            if forwarded == 0 || !page.more || offset >= head {
                return Ok(TailRead {
                    bytes,
                    end: offset,
                    gap: None,
                });
            }
        }
    }

    /// Reads the committed checkpoint's bytes, which are the terminal state the retained suffix
    /// continues from.
    ///
    /// A session the keeper holds **without** a checkpoint is not a failure: the suffix and a gap
    /// cover it, so `Ok(None)` is the answer. A checkpoint the keeper advertises but cannot deliver
    /// is a failure, and it is returned as one. Flattening it to `None` used to be silent data loss:
    /// the attach succeeds with no gap (the requested offset is inside the retained window), the
    /// pump queues only the post-checkpoint suffix, and it then commits a checkpoint of that
    /// incomplete state over the good one -- permanently. A refusal here leaves the durable record
    /// intact so the next startup pass retries the attach.
    fn fetch_checkpoint(
        &self,
        session_id: &str,
        epoch: u64,
        reply: &crate::daemon::keeper_client::AttachReply,
    ) -> Result<Option<Vec<u8>>, KeeperSessionError> {
        let Some((checkpoint_id, sequence_offset)) = checkpoint_to_fetch(reply) else {
            return Ok(None);
        };
        self.with_client(|client| {
            client.checkpoint_fetch(
                session_id,
                epoch,
                checkpoint_id,
                sequence_offset,
                CHECKPOINT_FETCH_PAGE_BYTES,
            )
        })
        .map(Some)
    }

    /// Installs a daemon-produced checkpoint at `offset`, chunking it when it exceeds the frame cap
    /// so installation stays atomic and a partial upload is discarded by the keeper.
    ///
    /// Abandonment is structural, not a verb. The whole install runs on **one** pooled connection,
    /// and any failure throws that connection away instead of returning it to the pool: the keeper
    /// scopes staged uploads to the connection (`serve_connection` builds its `OpenUploads` from the
    /// shared keeper state and drops it when the connection ends, which aborts every upload that
    /// did not reach `CHECKPOINT_COMMIT`). So a mid-chunk failure cannot leave staging behind for a
    /// *later* attempt to collide with, and no cancel frame is needed here. A committed upload has
    /// nothing left to abort, so reusing the connection is safe on the success path.
    pub fn install_checkpoint(
        &self,
        session_id: &str,
        epoch: u64,
        checkpoint_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, KeeperSessionError> {
        self.with_client(|client| {
            if client.supports(ferryx_ptykeeper::CAPABILITY_CHECKPOINT_FD) {
                return client
                    .checkpoint_install_fd(session_id, epoch, checkpoint_id, offset, bytes)
                    .map(|reply| reply.stored_bytes);
            }
            if bytes.len() <= KEEPER_MAX_PAYLOAD_BYTES as usize / 2 {
                let reply = client.checkpoint_install(
                    session_id,
                    epoch,
                    checkpoint_id,
                    offset,
                    bytes.len() as u64,
                    Some(bytes),
                )?;
                return Ok(reply.stored_bytes);
            }
            client.checkpoint_install(
                session_id,
                epoch,
                checkpoint_id,
                offset,
                bytes.len() as u64,
                None,
            )?;
            let mut stored = 0;
            for (index, chunk) in bytes
                .chunks(KEEPER_MAX_PAYLOAD_BYTES as usize / 2)
                .enumerate()
            {
                let reply = client.checkpoint_chunk(
                    session_id,
                    epoch,
                    checkpoint_id,
                    index as u32,
                    chunk,
                )?;
                stored = reply.stored_bytes;
            }
            let committed = client.checkpoint_commit(session_id, epoch, checkpoint_id, offset)?;
            Ok(committed.stored_bytes.max(stored))
        })
    }

    /// The offset the keeper's committed checkpoint covers, or `0` when it holds none.
    ///
    /// Deliberately unfenced: this is asked *before* the `ATTACH` that fences the epoch, so it must
    /// not present one. The keeper answers `0` for a session with no committed checkpoint
    /// (see `CheckpointInfo`), which is the same answer its log would give for a replay from the
    /// floor.
    pub fn committed_checkpoint_offset(&self, session_id: &str) -> Result<u64, KeeperSessionError> {
        let reply = self.with_client(|client| client.checkpoint_query(session_id))?;
        Ok(reply.sequence_offset)
    }

    /// Releases the attachment without ending the session, leaving the PTY for the successor.
    pub fn detach(&self, session_id: &str, epoch: u64) -> Result<(), KeeperSessionError> {
        self.with_client(|client| client.detach(session_id, epoch))
    }

    /// Authoritative discovery. The keeper is the source of truth for which sessions exist, so this
    /// is what reconciles a restarting daemon's view instead of a persisted list alone.
    pub fn discover(&self) -> Result<Vec<KeeperSessionView>, KeeperSessionError> {
        let entries = self.with_client(|client| client.ownership())?;
        Ok(entries
            .into_iter()
            .map(|entry| KeeperSessionView {
                session_id: entry.session_id,
                pid: entry.pid,
                epoch: entry.epoch,
                sequence_offset: entry.sequence_offset,
                cols: entry.cols,
                rows: entry.rows,
                owner: entry.owner,
                generation: entry.generation,
            })
            .collect())
    }

    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }
}

/// One session as the keeper reports it during discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeeperSessionView {
    pub session_id: String,
    pub pid: u32,
    pub epoch: u64,
    pub sequence_offset: u64,
    pub cols: u16,
    pub rows: u16,
    pub owner: String,
    /// The keeper generation that owns the session, as the keeper reports it. This is what makes
    /// "may this generation be deleted" answerable: retention must never remove a directory whose
    /// binary is still running someone's session.
    pub generation: String,
}

/// Everything the daemon learns at startup about keeper-held sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupDiscovery {
    pub sessions: Vec<KeeperSessionView>,
    /// Sessions the durable table expected but the keeper no longer holds: reported, never silently
    /// dropped, because their processes are gone with the keeper.
    pub vanished: Vec<String>,
    /// The broker principals of those vanished sessions.
    ///
    /// Reconcile forgets a vanished record, which drops the only durable reference to its
    /// capability. Returning the principals lets the caller revoke them while the broker still
    /// holds the entries; without it a pane that died with its keeper would leave a live
    /// capability behind forever.
    ///
    /// Reconcile also queues each of them in `pending_vault_revocations` in the same atomic save
    /// that forgets the record, so the obligation is durable before any caller sees this list.
    pub vanished_principals: Vec<String>,
}

impl StartupDiscovery {
    pub fn keeper_session_count(&self) -> usize {
        self.sessions.len()
    }
}

/// Reconciles the durable table against the keeper's authoritative list.
///
/// A keeper session missing from the keeper's list is reported in `vanished` and its record is
/// removed: the PTY is gone, so keeping the record would claim a survival that did not happen. A
/// session the keeper holds that the daemon has no record of is adopted as keeper-owned, because
/// the keeper's registry is authoritative.
pub fn reconcile_startup(
    store: &OwnershipStore,
    views: Vec<KeeperSessionView>,
) -> Result<StartupDiscovery, OwnershipError> {
    let _guard = store.transaction();
    let mut table = store.load()?;
    let live: std::collections::BTreeSet<&str> =
        views.iter().map(|view| view.session_id.as_str()).collect();
    let vanished: Vec<String> = table
        .keeper_owned()
        .iter()
        .map(|record| record.session_id.clone())
        .filter(|session_id| !live.contains(session_id.as_str()))
        .collect();
    // Collected before the forget below drops them: `forget` removes the record, and with it the
    // only durable reference to a vanished pane's capability.
    let vanished_principals: Vec<String> = vanished
        .iter()
        .filter_map(|session_id| table.sessions.get(session_id)?.vault_principal.clone())
        .collect();
    // Queued in the same save that forgets the records below. A crash right after this reconcile
    // would otherwise leave the capabilities named only in the returned value, which is memory:
    // the obligation has to outlive the process that discovered it.
    for principal in &vanished_principals {
        table.enqueue_vault_revocation(principal);
    }
    for session_id in &vanished {
        table.forget(session_id);
    }
    for view in &views {
        let entry = table
            .sessions
            .entry(view.session_id.clone())
            .or_insert_with(|| OwnershipRecord {
                session_id: view.session_id.clone(),
                owner: SessionOwner::Keeper,
                epoch: view.epoch,
                cols: view.cols,
                rows: view.rows,
                pid: view.pid,
                process_start_time: None,
                generation: Some(view.generation.clone()),
                created_at: now_millis(),
                // A discovery view reports the keeper's **head**: how much output exists, not how
                // much of it a serialized state covers. Recording the head here claimed a
                // checkpoint over the whole log, so the first reattach resumed at the head and the
                // keeper, holding nothing past it, had nothing left to send. That is the Darwin
                // run14b failure: `attached=1` with an empty history for the session's whole life
                // while the keeper still held all 720 KiB of it. A newly adopted record knows of no
                // checkpoint, and `0` is the value that says so -- the replay then starts at
                // whatever the keeper retains, and a real checkpoint, if one exists, arrives with
                // its own bytes and the gap that names where the suffix resumes.
                checkpoint_offset: 0,
                // Only a record the table never had reaches this branch. An existing record keeps
                // the principal its spawning generation persisted, because the block below
                // rewrites only the fields discovery reports.
                vault_principal: None,
            });
        entry.owner = SessionOwner::Keeper;
        entry.epoch = view.epoch;
        entry.cols = view.cols;
        entry.rows = view.rows;
        entry.pid = view.pid;
        entry.generation = Some(view.generation.clone());
    }
    store.save(&table)?;
    Ok(StartupDiscovery {
        sessions: views,
        vanished,
        vanished_principals,
    })
}

/// The production startup pass: discover the keeper's sessions and reconcile the durable table.
///
/// Absent keeper is not an error at this level: a runtime with no keeper simply has no
/// keeper-owned sessions, and supervised restart stays off through `crash_supervisor`.
pub fn startup_discovery(store: &OwnershipStore) -> Result<StartupDiscovery, KeeperSessionError> {
    let host = KeeperSessionHost::for_runtime();
    let views = host.discover()?;
    reconcile_startup(store, views)
        .map_err(|error| KeeperSessionError::Incompatible(error.to_string()))
}

/// What one activation attempt did to the new-session routing flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationOutcome {
    /// The flag now routes new sessions to the keeper, naming the keeper that proved live.
    Activated { keeper_pid: Option<u32> },
    /// The flag already routed new sessions to the keeper; nothing was rewritten.
    AlreadyActive,
    /// No keeper answered this runtime's socket, so the flag was left exactly as it was.
    NotProven,
    /// New sessions stay direct-owned on purpose, and `keeper_sessions` sessions the keeper still
    /// holds were discovered and attached anyway.
    ///
    /// This is the disable half of the flag, and it is deliberately a success rather than a refusal:
    /// the flag is a rule for *new* sessions only, so turning it off must not be read as "the keeper
    /// is not serving this runtime". Reporting the count is what makes the distinction auditable --
    /// a zero here means the disable stranded nothing, and a non-zero one names how much is still
    /// being served by the keeper after the flag was turned off.
    Suppressed { keeper_sessions: usize },
}

impl ActivationOutcome {
    /// Whether the flag routes new sessions to the keeper here.
    ///
    /// `Suppressed` answers `false` on purpose: supervised restart needs the flag *set*, and a
    /// disable that reported itself active would let the next startup pass believe durability is
    /// on for new sessions when the operator asked for the opposite.
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Activated { .. } | Self::AlreadyActive)
    }
}

/// Routes new sessions to the keeper, but only once `proof` proves a live keeper for this runtime.
///
/// `proof` must be bound to the same runtime as `store`; that binding is the isolation, not a
/// disabled path. An isolated runtime activates its own table against its own keeper, so a harness
/// exercises real keeper-owned sessions while the user's production table is never read or written.
///
/// Not proving a keeper is not an error and never clears the flag: a runtime that has lost sight of
/// its keeper for a moment must not silently re-route future panes to the weaker owner.
pub fn activate_ownership(
    store: &OwnershipStore,
    proof: &dyn crate::daemon::crash_supervisor::KeeperPresence,
) -> Result<ActivationOutcome, OwnershipError> {
    let status = proof.live_keeper();
    if !status.is_live() {
        return Ok(ActivationOutcome::NotProven);
    }
    let _guard = store.transaction();
    let mut table = store.load()?;
    if table.keeper_ownership_enabled {
        return Ok(ActivationOutcome::AlreadyActive);
    }
    table.keeper_ownership_enabled = true;
    store.save(&table)?;
    Ok(ActivationOutcome::Activated {
        keeper_pid: status.pid(),
    })
}

fn decode_base64(text: &str) -> Vec<u8> {
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine as _;
    BASE64.decode(text).unwrap_or_default()
}

/// The checkpoint id one commit at `offset` uses.
///
/// Derived, not random, so a retried install of the same state names the same upload: the keeper
/// keys an open upload by `(session, checkpoint_id)`, and a retry under the same id releases the
/// superseded attempt instead of charging a second buffer against the aggregate cap.
pub fn checkpoint_id_for(epoch: u64, offset: u64) -> String {
    format!("cp-{epoch:x}-{offset:x}")
}

/// Runs one checkpoint attempt against the keeper: read the serialized state, name the offset that
/// state covers, and install it.
///
/// The offset comes from the same observation as the bytes (see [`CheckpointSource`]): the
/// absolute offset in the keeper's output log just past the last byte the state applied, clamped to
/// what this pump has actually delivered. A commit only advances the
/// session's durable offset; a failure records the backoff so the next frame does not immediately
/// re-serialize and re-upload the whole state.
fn run_checkpoint(
    ownership: &KeeperOwnership,
    checkpoints: &parking_lot::RwLock<Option<Arc<dyn CheckpointSource>>>,
    host: &KeeperSessionHost,
    session_id: &str,
    epoch: u64,
    delivered_offset: u64,
) {
    let now = Instant::now();
    let Some(source) = checkpoints.read().clone() else {
        // No producer installed: there is nothing to commit, and that is not a failure.
        ownership.checkpoint_postponed(session_id, now);
        return;
    };
    let Some(snapshot) = source.checkpoint_bytes(session_id) else {
        ownership.checkpoint_postponed(session_id, now);
        return;
    };
    // The hub can never have applied more than this pump delivered; clamping keeps a source that
    // misreports from committing an offset that covers bytes the state never saw.
    let offset = snapshot.log_offset.min(delivered_offset);
    let committed = ownership.committed_offset(session_id);
    if offset == 0 || offset <= committed || snapshot.bytes.is_empty() {
        ownership.checkpoint_postponed(session_id, now);
        return;
    }
    let checkpoint_id = checkpoint_id_for(epoch, offset);
    finish_checkpoint(
        ownership,
        session_id,
        offset,
        now,
        host.install_checkpoint(session_id, epoch, &checkpoint_id, offset, &snapshot.bytes),
    );
}

pub fn finish_checkpoint(
    ownership: &KeeperOwnership,
    session_id: &str,
    offset: u64,
    now: Instant,
    result: Result<u64, KeeperSessionError>,
) {
    let committed = ownership.committed_offset(session_id);
    if let Err(KeeperSessionError::Keeper(error)) = &result {
        if let Some(committed_offset) = error.already_committed_offset(offset) {
            ownership.checkpoint_committed(session_id, committed_offset, now);
            tracing::debug!(
                session_id,
                offset,
                committed_offset,
                "keeper checkpoint already committed"
            );
            return;
        }
    }
    match result {
        Ok(_) => ownership.checkpoint_committed(session_id, offset, now),
        Err(error) => {
            let retryable = error.is_transient();
            let failures = ownership.checkpoint_skipped(session_id, now, retryable);
            tracing::warn!(
                session_id,
                offset,
                committed,
                failures,
                retryable,
                %error,
                "keeper checkpoint did not commit; continuing on the last committed state plus replay"
            );
        }
    }
}

/// One page of a session's output turned into the events the pump applies.
///
/// A page is what `REPLAY` answers: the retained bytes from a cursor, or a single gap when the log
/// no longer reaches it. Events keep the shape the pump matches on -- `Output { sequence_offset,
/// data }` and `Gap { .. }` -- in the order the keeper numbered them.
pub fn replay_events(reply: ReplayReply) -> Vec<AttachedEvent> {
    if let Some(gap) = reply.gap {
        // A gap carries no bytes: partial chunks are dropped by the client rather than passed off
        // as a complete history, so the parser is reset before anything else is applied.
        return vec![AttachedEvent::Gap {
            requested_after_sequence: gap.requested_after_sequence,
            available_from_sequence: gap.available_from_sequence,
        }];
    }
    reply
        .chunks
        .into_iter()
        .map(|(sequence_offset, data)| AttachedEvent::Output {
            sequence_offset,
            data: decode_base64(&data),
        })
        .filter(|event| match event {
            // A chunk that decodes to nothing is indistinguishable from no chunk, and queueing it
            // would move nothing forward while looking like progress.
            AttachedEvent::Output { data, .. } => !data.is_empty(),
            AttachedEvent::Gap { .. } => true,
        })
        .collect()
}

/// One thing a reader got out of the keeper's output: a page's bytes, or the gap that says the
/// keeper no longer holds what the reader asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachedEvent {
    /// Terminal bytes at `sequence_offset`, to be fed to the parser as-is.
    Output { sequence_offset: u64, data: Vec<u8> },
    /// The keeper dropped bytes past `available_from_sequence`, so the parser must be reset before
    /// the next `Output`. This is the plan's lossy reset, surfaced rather than hidden.
    Gap {
        requested_after_sequence: u64,
        available_from_sequence: u64,
    },
}

/// The epoch source for attaches. A process-wide counter seeded from the wall clock keeps successive
/// daemons strictly increasing, so a stalled predecessor cannot consume output after a successor
/// attached.
#[derive(Debug)]
pub struct EpochSource {
    next: AtomicU64,
}

impl EpochSource {
    pub fn seeded(value: u64) -> Self {
        Self {
            next: AtomicU64::new(value.max(1)),
        }
    }

    /// A new epoch, seeded from the clock so a fresh process still outranks its predecessor.
    pub fn new() -> Self {
        Self::seeded(now_millis().saturating_mul(1000))
    }

    pub fn acquire(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst) + 1
    }
}

impl Default for EpochSource {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared state the daemon holds for the keeper path: the durable table, the epoch source and the
/// cadence clocks.
pub struct KeeperOwnership {
    store: OwnershipStore,
    epochs: EpochSource,
    clocks: parking_lot::Mutex<BTreeMap<String, CheckpointClock>>,
    cadence: CheckpointCadence,
}

impl KeeperOwnership {
    pub fn new(store: OwnershipStore, cadence: CheckpointCadence) -> Self {
        Self {
            store,
            epochs: EpochSource::new(),
            clocks: parking_lot::Mutex::new(BTreeMap::new()),
            cadence,
        }
    }

    pub fn store(&self) -> &OwnershipStore {
        &self.store
    }

    /// The epoch a new keeper session is spawned or attached at.
    pub fn next_epoch(&self) -> u64 {
        self.epochs.acquire()
    }

    /// Counts output for a session and reports whether a checkpoint is due now.
    pub fn checkpoint_due(&self, session_id: &str, produced: u64, now: Instant) -> bool {
        let mut clocks = self.clocks.lock();
        clocks
            .entry(session_id.to_string())
            .or_insert_with(|| CheckpointClock::new(self.cadence, now))
            .observe(produced, now)
    }

    /// The newest offset a committed checkpoint for `session_id` covers.
    pub fn committed_offset(&self, session_id: &str) -> u64 {
        self.clocks
            .lock()
            .get(session_id)
            .map(CheckpointClock::committed_offset)
            .unwrap_or(0)
    }

    /// Records a failed attempt so the cadence waits a full threshold before retrying.
    ///
    /// `retryable` must come from [`KeeperClientError::wire_code`], never from a message. Returns
    /// how many consecutive failures this session has now accumulated.
    pub fn checkpoint_skipped(&self, session_id: &str, now: Instant, retryable: bool) -> u32 {
        let mut clocks = self.clocks.lock();
        let clock = clocks
            .entry(session_id.to_string())
            .or_insert_with(|| CheckpointClock::new(self.cadence, now));
        clock.skipped(now, retryable);
        clock.consecutive_failures()
    }

    /// Records that a checkpoint was due but had nothing new to commit. Not a failure: the retry
    /// backoff is left exactly as it was, only the cadence counters reset.
    pub fn checkpoint_postponed(&self, session_id: &str, now: Instant) {
        self.clocks
            .lock()
            .entry(session_id.to_string())
            .or_insert_with(|| CheckpointClock::new(self.cadence, now))
            .postponed(now);
    }

    /// Whether the wall-clock half of the cadence has elapsed for an idle session.
    pub fn checkpoint_interval_elapsed(&self, session_id: &str, now: Instant) -> bool {
        let mut clocks = self.clocks.lock();
        clocks
            .entry(session_id.to_string())
            .or_insert_with(|| CheckpointClock::new(self.cadence, now))
            .interval_elapsed(now)
    }

    /// When [`Self::checkpoint_interval_elapsed`] next turns true for `session_id`.
    pub fn checkpoint_interval_deadline(&self, session_id: &str, now: Instant) -> Option<Instant> {
        let mut clocks = self.clocks.lock();
        clocks
            .entry(session_id.to_string())
            .or_insert_with(|| CheckpointClock::new(self.cadence, now))
            .interval_deadline()
    }

    /// How many checkpoint attempts in a row have failed for `session_id`.
    pub fn checkpoint_failures(&self, session_id: &str) -> u32 {
        self.clocks
            .lock()
            .get(session_id)
            .map(CheckpointClock::consecutive_failures)
            .unwrap_or(0)
    }

    /// Seeds a session's clock with the offset the keeper already holds a checkpoint at.
    ///
    /// Call this when a pump starts. A fresh process has no clock, so without the seed its first
    /// commit would name an offset at or below the one the keeper already stores, and the keeper
    /// would answer `STALE_CHECKPOINT` -- a refusal that reads like a bug and costs a full
    /// serialize-and-upload to discover. The seed is the smallest offset the keeper will accept.
    pub fn checkpoint_anchor(&self, session_id: &str, offset: u64, now: Instant) {
        if offset == 0 {
            return;
        }
        let mut clocks = self.clocks.lock();
        let clock = clocks
            .entry(session_id.to_string())
            .or_insert_with(|| CheckpointClock::new(self.cadence, now));
        if clock.committed_offset() < offset {
            clock.committed(offset, now);
        }
    }

    /// Marks a checkpoint committed at `offset`, advancing the session's durable offset.
    pub fn checkpoint_committed(&self, session_id: &str, offset: u64, now: Instant) {
        self.clocks
            .lock()
            .entry(session_id.to_string())
            .or_insert_with(|| CheckpointClock::new(self.cadence, now))
            .committed(offset, now);
        let _guard = self.store.transaction();
        if let Ok(mut table) = self.store.load() {
            if let Some(record) = table.sessions.get_mut(session_id) {
                record.checkpoint_offset = offset;
                let _ = self.store.save(&table);
            }
        }
    }

    /// Forgets a session's cadence state when it ends.
    pub fn forget(&self, session_id: &str) {
        self.clocks.lock().remove(session_id);
    }
}

/// Supplies the bytes of the terminal state a checkpoint commits.
///
/// The daemon cannot derive them: a checkpoint is serialized terminal state, which only the
/// embedder holding the parser can produce. Implementors run on the keeper path's own thread and
/// must be cheap, because a slow source delays the session's output pump.
pub trait CheckpointSource: Send + Sync {
    /// The serialized terminal state of `session_id` **and** the absolute keeper log offset just
    /// past the last byte that state has applied, or `None` when this runtime has no state for the
    /// session yet or no log position describes it (the checkpoint is then skipped, never faked).
    ///
    /// The offset is returned by the same call that serializes the state, and both are taken under
    /// whatever lock the implementor already holds while publishing, so the pair is one atomic
    /// observation. A caller may not substitute the pump's byte count: the pump is ahead of the hub
    /// by however much sits in the channel, so committing `delivered_offset` against `state@X` makes
    /// the keeper truncate replay at `delivered_offset` while recovery resumes from `X` -- silently
    /// dropping `X..delivered_offset`.
    fn checkpoint_bytes(&self, session_id: &str) -> Option<CheckpointSnapshot>;
}

impl<F> CheckpointSource for F
where
    F: Fn(&str) -> Option<CheckpointSnapshot> + Send + Sync,
{
    fn checkpoint_bytes(&self, session_id: &str) -> Option<CheckpointSnapshot> {
        self(session_id)
    }
}

/// A serialized terminal state together with the keeper log offset it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointSnapshot {
    /// The serialized terminal state.
    pub bytes: Vec<u8>,
    /// Absolute offset in the session's keeper output log: every log byte below it is reflected
    /// in `bytes`; none at or above it is. This is the offset the checkpoint is committed at.
    pub log_offset: u64,
}

/// What one keeper-backed session is doing right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeeperSessionStatus {
    pub session_id: String,
    pub epoch: u64,
    /// True once a `REPLAY_GAP` was surfaced and a parser reset is required before the next byte.
    pub parser_reset_required: bool,
    pub sequence_offset: u64,
    /// The child pid and its kernel start time, so a keeper-owned session reports the same identity
    /// a direct one does and a reused pid cannot be mistaken for it.
    pub pid: u32,
    /// Epoch MICROseconds, exactly as the keeper reports it: convert with
    /// `terminal::keeper_start_time_ms` before putting it in a milliseconds field.
    pub process_start_time: Option<u64>,
}

/// The hook that applies a fetched checkpoint's bytes to a recovered session.
///
/// Fallible on purpose. A checkpoint that cannot be applied is not a cosmetic warning: the pump
/// would then queue the retained suffix onto parser state that never saw the checkpoint, and
/// commit that incomplete state back over the good one. Returning the error fails the attach, which
/// keeps the durable record so the next startup pass retries.
type RestoreHook = Arc<dyn Fn(&str, &[u8]) -> Result<(), String> + Send + Sync>;

/// The reader of the receiver's cumulative published-byte counter for a session.
type HubPublishedReader = Arc<dyn Fn(&str) -> Option<u64> + Send + Sync>;

/// How a keeper session's vault capability is retired when the pane finally ends.
///
/// The vault module owns that knowledge, and this module must not depend on it: `vault` already
/// depends on the daemon's runtime directory, so a direct call here would close a module cycle.
/// The daemon wires the implementation in at startup instead.
pub type KeeperVaultRevoker = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The live keeper session runtime: one output pump per keeper-owned session, the checkpoint
/// cadence, and the recovery path.
///
/// Output is **polled**, not pushed. A keeper connection has exactly one role and carries at most
/// one session's live tap, so a connection per attached session would make the daemon's session
/// count into the keeper's connection count -- and the keeper refuses the ninth peer by contract.
/// Instead each session's pump asks for the bytes its reader has not taken yet with a fenced
/// `REPLAY`, over connections borrowed from one small pool shared by every verb this runtime
/// issues. A `REPLAY_GAP` answer still sets the session's reset flag, and the pump then drops every
/// byte until one arrives at or past the resume offset: a discontinuous suffix is never fed to a
/// parser.
pub struct KeeperRuntime {
    pub host: KeeperSessionHost,
    ownership: Arc<KeeperOwnership>,
    /// How the committed checkpoint's bytes are applied on recovery, before the retained suffix
    /// that continues from them.
    restore: RestoreHook,
    checkpoints: Arc<parking_lot::RwLock<Option<Arc<dyn CheckpointSource>>>>,
    pub statuses: Arc<parking_lot::Mutex<BTreeMap<String, KeeperSessionStatus>>>,
    /// The epoch each session's pump holds. Newer than the spawn's, because the keeper refuses an
    /// attach at or below the newest epoch it has seen for the session, and the pump names it on
    /// every fenced poll.
    pub pump_epochs: Arc<parking_lot::Mutex<BTreeMap<String, u64>>>,
    /// One nudge per pump, so a keystroke is drained at once instead of at the next idle interval.
    /// A send carries no payload and a full channel is not an error: it means the pump is already
    /// awake and will read the bytes the nudge was about. Removing the entry is how a pump learns
    /// its session closed.
    pub wakes: Arc<parking_lot::Mutex<BTreeMap<String, PumpWake>>>,
    /// How many trailing bytes a recovery reads from the keeper's log, when the runtime knows.
    ///
    /// Set from the hub the recovered bytes are published into, so the first chunk a recovery
    /// publishes is already everything that hub can hold. `None` leaves the keeper's own page as the
    /// only bound, which is what a runtime with no hub behind it needs.
    ring_capacity_bytes: Option<u64>,
    /// How many bytes the receiver's hub has already published for a session, `None` when it holds
    /// no state for it. Only presence is used: it decides whether a pump resumes from the recorded
    /// offset (the hub already holds the bytes before it) or recovers the whole retained log.
    hub_published: HubPublishedReader,
    /// How a keeper pane's vault capability is retired when the pane ends. A no-op until the daemon
    /// wires the vault in, so a runtime with no vault simply revokes nothing.
    vault_revoker: KeeperVaultRevoker,
    /// This daemon's claim on the PTYs its pumps read directly.
    pub handoff: Arc<PtyHandoff>,
}

/// The receiver a keeper session's bytes are pushed into, sized like a direct PTY's read channel.
const KEEPER_OUTPUT_CAPACITY: usize = 1024;

/// How long direct input waits for a PTY that is not draining, like the keeper's own `WRITE`.
const DIRECT_INPUT_BUDGET: Duration = Duration::from_secs(2);

/// What the runtime holds for one pump, dropped together when the session closes: the nudge, and
/// the write end of a socket pair whose read end the pump polls beside the PTY. Its close is what
/// wakes an idle direct reader, which otherwise sleeps in `poll` with no timeout.
pub struct PumpWake {
    pub nudge: SyncSender<()>,
    pub _closed: std::os::unix::net::UnixStream,
}

/// Most bytes one catch-up page copies out of the shared log after an acquire.
const DIRECT_CATCH_UP_BYTES: usize = 512 * 1024;

/// First and longest wait between `ACQUIRE_PTY` attempts for a session that is being paged. A
/// refusal usually means a predecessor still holds the PTY; it is retried until that one is gone.
const ACQUIRE_RETRY_FIRST: Duration = Duration::from_secs(1);
const ACQUIRE_RETRY_MAX: Duration = Duration::from_secs(30);

/// How long a handover waits for every direct reader to give its PTY back.
const RELEASE_ALL_WAIT: Duration = Duration::from_secs(5);

/// This daemon's claim on the PTYs it reads directly (`fd-handoff-v1`).
///
/// One keeper connection carries every acquire, and its lifetime is the claim: if this daemon dies
/// the keeper sees the connection close and takes every PTY back. A keeper without the capability
/// is detected once and never asked again, so its sessions keep the `REPLAY` pump.
///
/// Because closing the connection hands every PTY on it back to the keeper, which then reads them
/// itself, a live daemon never closes it while a direct reader still holds one: a connection that
/// broke or lost track of its replies is poisoned instead, every reader is told to stop, and the
/// last one to give its PTY back closes it. Two readers of one PTY can then only happen when the
/// daemon process is gone.
pub struct PtyHandoff {
    socket: PathBuf,
    pub client: parking_lot::Mutex<HandoffConnection>,
    /// Cleared by a handover: readers give their PTYs back and no new acquire starts.
    enabled: std::sync::atomic::AtomicBool,
    /// Becomes readable when `release_all` runs; every direct reader polls it with the master.
    stop: Option<(
        std::os::unix::net::UnixStream,
        std::os::unix::net::UnixStream,
    )>,
    pub active: parking_lot::Mutex<usize>,
    released: parking_lot::Condvar,
    /// Input writers for the PTYs held right now, so keystrokes go straight to the master instead
    /// of through a keeper `WRITE`. An entry lives exactly as long as the acquire it came from.
    inputs: parking_lot::Mutex<BTreeMap<String, Arc<ferryx_ptykeeper::handoff::DirectInput>>>,
}

pub enum HandoffConnection {
    Unknown,
    Unsupported,
    Open(ferryx_ptykeeper::handoff::HandoffClient),
    /// Broken or desynchronised (a call timed out or failed mid-reply) while direct readers held
    /// PTYs on it. Nothing more is sent; it is closed when the last of them gives its PTY back.
    Poisoned(ferryx_ptykeeper::handoff::HandoffClient),
}

impl PtyHandoff {
    pub fn new(runtime_dir: &Path) -> Self {
        let stop = std::os::unix::net::UnixStream::pair()
            .and_then(|(read, write)| {
                read.set_nonblocking(true)?;
                write.set_nonblocking(true)?;
                Ok((read, write))
            })
            .map_err(|error| tracing::warn!(%error, "no stop channel; keeper PTYs stay paged"))
            .ok();
        Self {
            socket: KeeperClient::socket_path(runtime_dir),
            client: parking_lot::Mutex::new(HandoffConnection::Unknown),
            enabled: std::sync::atomic::AtomicBool::new(stop.is_some()),
            stop,
            active: parking_lot::Mutex::new(0),
            released: parking_lot::Condvar::new(),
            inputs: parking_lot::Mutex::new(BTreeMap::new()),
        }
    }

    pub fn stop_fd(&self) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd;
        self.stop.as_ref().map(|(read, _)| read.as_raw_fd())
    }

    /// Acquires the session's PTY, or `None` when this session must keep being paged for now.
    pub fn acquire(
        &self,
        session_id: &str,
        epoch: u64,
    ) -> Option<ferryx_ptykeeper::handoff::DirectPty> {
        use ferryx_ptykeeper::handoff::HandoffClient;
        let mut connection = self.client.lock();
        // Checked under the connection lock, which `release_all` takes to clear it, so no acquire
        // can start after a handover began releasing.
        if !self.enabled.load(Ordering::Acquire) {
            return None;
        }
        if matches!(*connection, HandoffConnection::Unknown) {
            *connection = match HandoffClient::connect(&self.socket) {
                Ok(client) if client.supports_handoff() => HandoffConnection::Open(client),
                Ok(_) => HandoffConnection::Unsupported,
                Err(error) => {
                    tracing::debug!(session_id, %error, "keeper handoff connection failed");
                    return None;
                }
            };
        }
        let HandoffConnection::Open(client) = &mut *connection else {
            return None;
        };
        match client.acquire(session_id, epoch) {
            Ok(pty) => {
                *self.active.lock() += 1;
                match pty.input() {
                    Ok(input) => {
                        self.inputs
                            .lock()
                            .insert(session_id.to_string(), Arc::new(input));
                    }
                    Err(error) => {
                        tracing::debug!(session_id, %error, "no direct input; keystrokes go through the keeper");
                    }
                }
                Some(pty)
            }
            Err(error) => {
                tracing::debug!(session_id, %error, "ACQUIRE_PTY refused; the session stays paged");
                if error.code().is_none() {
                    // A broken connection, or one whose replies no longer match its requests.
                    self.poison(&mut connection);
                }
                None
            }
        }
    }

    /// Retires a connection that can no longer be trusted. With no PTY held on it, it is closed at
    /// once; otherwise every direct reader is told to stop and the last one closes it (`release`),
    /// so the keeper never takes a PTY back while this daemon may still be reading it.
    fn poison(&self, connection: &mut HandoffConnection) {
        use std::io::Write;
        let client = match std::mem::replace(connection, HandoffConnection::Unknown) {
            HandoffConnection::Open(client) | HandoffConnection::Poisoned(client) => client,
            other => {
                *connection = other;
                return;
            }
        };
        if *self.active.lock() == 0 {
            return;
        }
        *connection = HandoffConnection::Poisoned(client);
        if let Some((_, write)) = &self.stop {
            let _ = (&*write).write(&[1]);
        }
    }

    /// Gives the PTY back: the writer role first, then `RELEASE_PTY`. A fenced reader has nothing
    /// to give back, because the keeper already took the PTY. The last reader on a poisoned
    /// connection closes it.
    pub fn release(&self, mut pty: ferryx_ptykeeper::handoff::DirectPty, fenced: bool) {
        use std::io::Read;
        // Input stops going to the master before the keeper can take it back.
        self.inputs.lock().remove(pty.session_id());
        pty.stop_writing();
        let mut connection = self.client.lock();
        if !fenced {
            if let HandoffConnection::Open(client) = &mut *connection {
                match client.release(pty.session_id()) {
                    Ok(_) => {}
                    // `close` sends `KILL` while this reader still holds the PTY, so the keeper
                    // retires the session before the reader sees the hang-up and gives the PTY
                    // back. Nothing is left to take back, and the refusal was read as the answer
                    // to this call, so the connection is still in step and stays open.
                    Err(error) if release_found_session_retired(&error) => {
                        tracing::debug!(
                            session_id = pty.session_id(),
                            "RELEASE_PTY after the keeper retired the session; nothing to give back"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(session_id = pty.session_id(), %error, "RELEASE_PTY failed");
                        // Its reply may still arrive and be read as the answer to the next call.
                        self.poison(&mut connection);
                    }
                }
            }
        }
        drop(pty);
        let mut active = self.active.lock();
        *active = active.saturating_sub(1);
        if *active == 0 && matches!(*connection, HandoffConnection::Poisoned(_)) {
            // Every reader stopped: the keeper may take the PTYs back now. The stop request was
            // this connection's, unless a handover is releasing too, which `resume` drains.
            *connection = HandoffConnection::Unknown;
            if self.enabled.load(Ordering::Acquire) {
                if let Some((read, _)) = &self.stop {
                    let mut drain = [0u8; 64];
                    while matches!((&*read).read(&mut drain), Ok(n) if n > 0) {}
                }
            }
        }
        drop(active);
        drop(connection);
        self.released.notify_all();
    }

    /// Stops every direct reader and waits until each gave its PTY back (handover, before commit).
    fn release_all(&self) -> bool {
        use std::io::Write;
        {
            let _connection = self.client.lock();
            self.enabled.store(false, Ordering::Release);
        }
        if let Some((_, write)) = &self.stop {
            let _ = (&*write).write(&[1]);
        }
        let mut active = self.active.lock();
        let deadline = Instant::now() + RELEASE_ALL_WAIT;
        let mut all_released = true;
        while *active > 0 {
            if self.released.wait_until(&mut active, deadline).timed_out() {
                all_released = *active == 0;
                break;
            }
        }
        drop(active);
        // Closing the connection frees its keeper slot for the successor. A reader that did not
        // stop in time keeps it open: closing it would let the keeper read that PTY concurrently.
        // The straggler closes it when it stops, or the keeper sees EOF when this process exits.
        let mut connection = self.client.lock();
        self.poison(&mut connection);
        all_released
    }

    /// The direct input writer of a PTY this daemon holds, if any.
    fn input(&self, session_id: &str) -> Option<Arc<ferryx_ptykeeper::handoff::DirectInput>> {
        self.inputs.lock().get(session_id).cloned()
    }

    /// Lets readers acquire again (a handover that did not commit).
    fn resume(&self) {
        use std::io::Read;
        if let Some((read, _)) = &self.stop {
            let mut drain = [0u8; 64];
            while matches!((&*read).read(&mut drain), Ok(n) if n > 0) {}
            self.enabled.store(true, Ordering::Release);
        }
    }
}

/// How a direct-read phase of a pump ended.
enum DirectEnd {
    /// The receiver is gone or the session was closed: the pump ends.
    Closed,
    /// The PTY went back to the keeper (child exit, handover, fence or a failed read); the pump
    /// keeps paging the keeper's log, which also reports whatever ended the session.
    Paged,
}

/// One keeper session's output pump: forwards the session's bytes, in order and once, to its
/// receiver, and runs the checkpoint cadence at the offsets it forwarded.
///
/// Bytes reach it two ways over the same byte axis. With `fd-handoff-v1` the pump acquires the PTY
/// and reads it directly into the keeper's shared log, so output never crosses the keeper socket.
/// Without it (an older keeper, a handover in progress, a refused acquire) it pages the log with
/// fenced `REPLAY`s. A gap from either source resets the receiver's parser before any later byte.
struct KeeperPump {
    session_id: String,
    epoch: u64,
    sink: PumpSink,
    ownership: Arc<KeeperOwnership>,
    checkpoints: Arc<parking_lot::RwLock<Option<Arc<dyn CheckpointSource>>>>,
    statuses: Arc<parking_lot::Mutex<BTreeMap<String, KeeperSessionStatus>>>,
    host: KeeperSessionHost,
    floor: Option<u64>,
    offset: u64,
    /// Whether the wall-clock half of the checkpoint cadence still has work: output was forwarded
    /// since the last attempt, or that attempt left something to retry. A direct reader arms a
    /// timer only while it is set, so a quiet session sleeps without one.
    checkpoint_armed: bool,
    /// Set when the pump ended because the keeper answered `UNKNOWN_SESSION`: the child exited and
    /// every byte it wrote was delivered. The pump thread then retires the session
    /// ([`retire_ended_pump`]) instead of leaving it listed as running.
    session_gone: bool,
}

impl KeeperPump {
    fn run(
        &mut self,
        wake_rx: &std::sync::mpsc::Receiver<()>,
        closed: &std::os::unix::net::UnixStream,
        handoff: &PtyHandoff,
    ) {
        // Start responsive: a session that just spawned usually has a prompt to deliver.
        let mut wait = KEEPER_POLL_BUSY;
        // A pooled connection that fails once is replaced by the next poll. A run of them means the
        // keeper itself is gone or refusing this daemon, which is the same seam the old permanent
        // tap's close named: the pump ends instead of polling a dead socket for the life of the
        // process.
        let mut consecutive_failures = 0u32;
        let mut acquire_at = Instant::now();
        let mut acquire_backoff = ACQUIRE_RETRY_FIRST;
        loop {
            if Instant::now() >= acquire_at {
                match handoff.acquire(&self.session_id, self.epoch) {
                    Some(pty) => {
                        if matches!(
                            self.read_direct(pty, handoff, wake_rx, closed),
                            DirectEnd::Closed
                        ) {
                            return;
                        }
                        acquire_backoff = ACQUIRE_RETRY_FIRST;
                        wait = KEEPER_POLL_BUSY;
                    }
                    None => acquire_backoff = (acquire_backoff * 2).min(ACQUIRE_RETRY_MAX),
                }
                acquire_at = Instant::now() + acquire_backoff;
            }
            let Some((forwarded, backlog)) = self.poll_once(&mut consecutive_failures) else {
                return;
            };
            // The wall-clock half of the cadence is evaluated on every turn, busy or not: a session
            // that produced output and then went quiet still checkpoints on time.
            self.checkpoint_on_interval();
            wait = if forwarded {
                KEEPER_POLL_BUSY
            } else {
                (wait * 2).min(KEEPER_POLL_IDLE_MAX)
            };
            // Only a page that actually moved bytes skips the wait. A `more` with nothing forwarded
            // is not progress, and continuing on it would spin this pump without advancing the
            // cursor the keeper is paging from.
            if backlog && forwarded {
                continue;
            }
            match wake_rx.recv_timeout(
                wait.min(
                    acquire_at
                        .saturating_duration_since(Instant::now())
                        .max(KEEPER_POLL_BUSY),
                ),
            ) {
                Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                // The runtime dropped this session's nudge, which happens exactly when the session
                // was closed: nothing left to pump.
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// Reads the acquired PTY until it has to go back to the keeper. First delivers what the keeper
    /// published before the handoff, from this pump's offset, so nothing between the last page and
    /// the acquire is skipped.
    ///
    /// Event-driven: the reader sleeps in `poll` on the master, the handoff's stop channel and the
    /// session's close, with a timeout only while a checkpoint is pending, so an idle session costs
    /// no wakeup. A keeper that took the PTY back is noticed at the next readiness, before any read.
    fn read_direct(
        &mut self,
        mut pty: ferryx_ptykeeper::handoff::DirectPty,
        handoff: &PtyHandoff,
        wake_rx: &std::sync::mpsc::Receiver<()>,
        closed: &std::os::unix::net::UnixStream,
    ) -> DirectEnd {
        use ferryx_ptykeeper::handoff::DirectRead;
        use std::os::fd::AsRawFd;
        while self.offset < pty.head() {
            let event = match pty.log().read(self.offset, DIRECT_CATCH_UP_BYTES) {
                Ok(page) if page.data.is_empty() => break,
                Ok(page) => AttachedEvent::Output {
                    sequence_offset: self.offset,
                    data: page.data,
                },
                Err(gap) => AttachedEvent::Gap {
                    requested_after_sequence: self.offset,
                    available_from_sequence: gap.resumed_at_offset,
                },
            };
            if self.apply(event).is_none() {
                handoff.release(pty, false);
                return DirectEnd::Closed;
            }
        }
        let stops: Vec<std::os::fd::RawFd> = handoff
            .stop_fd()
            .into_iter()
            .chain([closed.as_raw_fd()])
            .collect();
        loop {
            let (fenced, end) = match pty.read_once(&stops, self.checkpoint_wait()) {
                Ok(DirectRead::Data { offset, bytes }) => {
                    if self
                        .apply(AttachedEvent::Output {
                            sequence_offset: offset,
                            data: bytes,
                        })
                        .is_none()
                    {
                        (false, DirectEnd::Closed)
                    } else {
                        continue;
                    }
                }
                // The checkpoint timer, or a signal: nothing else ends a wait without readiness.
                Ok(DirectRead::Idle) => {
                    self.checkpoint_on_interval();
                    continue;
                }
                // The session's close and the handoff's stop share the stop set; a dropped nudge
                // tells them apart, because it goes with the close.
                Ok(DirectRead::Stopped) => {
                    let closed = loop {
                        match wake_rx.try_recv() {
                            Ok(()) => continue,
                            Err(std::sync::mpsc::TryRecvError::Empty) => break false,
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => break true,
                        }
                    };
                    (
                        false,
                        if closed {
                            DirectEnd::Closed
                        } else {
                            DirectEnd::Paged
                        },
                    )
                }
                Ok(DirectRead::Eof) => (false, DirectEnd::Paged),
                Ok(DirectRead::Fenced) => (true, DirectEnd::Paged),
                Err(error) => {
                    tracing::warn!(session_id = %self.session_id, %error, "direct PTY read failed; paging the keeper instead");
                    (false, DirectEnd::Paged)
                }
            };
            handoff.release(pty, fenced);
            return end;
        }
    }

    /// One fenced `REPLAY` page. `None` ends the pump; otherwise whether bytes were forwarded and
    /// whether the keeper holds more.
    fn poll_once(&mut self, consecutive_failures: &mut u32) -> Option<(bool, bool)> {
        match self
            .host
            .replay_page(&self.session_id, self.epoch, self.offset)
        {
            Ok(reply) => {
                *consecutive_failures = 0;
                // `more` says the keeper still holds bytes past this page, so a page that arrives
                // with a backlog is drained at once instead of waiting, and the idle backoff only
                // applies to a genuinely quiet session.
                let backlog = reply.more;
                let mut forwarded = false;
                for event in replay_events(reply) {
                    forwarded |= self.apply(event)?;
                }
                Some((forwarded, backlog))
            }
            // The keeper has no such session any more: its child exited, or a successor retired
            // it. Nothing this pump can poll will change that, so it ends and drops the receiver,
            // which is how the session's output stream closes.
            Err(error) if keeper_reports_session_gone(&error) => {
                tracing::info!(
                    session_id = %self.session_id,
                    %error,
                    "keeper no longer holds this session; ending its pump"
                );
                self.session_gone = true;
                None
            }
            // A dropped pooled connection says nothing about the session: the next poll
            // reconnects, so the pump waits and tries again rather than ending a live session's
            // reader over one socket.
            Err(error) if error.is_transient() => {
                *consecutive_failures += 1;
                tracing::warn!(
                    session_id = %self.session_id,
                    %error,
                    consecutive_failures = *consecutive_failures,
                    "keeper replay poll failed; retrying on a fresh connection"
                );
                (*consecutive_failures < KEEPER_POLL_FAILURES_BEFORE_END).then_some((false, false))
            }
            // A fenced epoch, a session the keeper no longer holds or a protocol this client
            // cannot read is not a condition a retry improves. Ending here is what keeps a
            // superseded daemon from polling a session a successor owns.
            Err(error) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    %error,
                    "keeper replay poll ended this session's pump"
                );
                None
            }
        }
    }

    /// Applies one event. `None` when the receiver is gone (the pump's reason to end), otherwise
    /// whether bytes were forwarded.
    fn apply(&mut self, event: AttachedEvent) -> Option<bool> {
        match event {
            AttachedEvent::Gap {
                available_from_sequence,
                ..
            } => {
                // The reset is signalled *before* any post-gap byte can be forwarded: the Output arm
                // below is the only thing that queues bytes, and after a gap it only lets through
                // bytes at or after `floor`, so the sink always runs first. That is the ordering
                // plan rev5 requires: reset the parser, then consume.
                self.offset = available_from_sequence;
                self.floor = Some(available_from_sequence);
                // Queued on the reader's own channel, so it lands between exactly the bytes
                // forwarded before the keeper dropped them and the bytes after. The receiver
                // forgets its log position at the seam, so no checkpoint names one until the next
                // bytes arrive with theirs.
                if !self.sink.blocking_gap() {
                    return None;
                }
                if let Some(status) = self.statuses.lock().get_mut(&self.session_id) {
                    status.parser_reset_required = true;
                    status.sequence_offset = self.offset;
                }
                Some(false)
            }
            AttachedEvent::Output {
                sequence_offset,
                data,
            } => {
                if let Some(reachable) = self.floor {
                    if sequence_offset < reachable {
                        return Some(false);
                    }
                    self.floor = None;
                    if let Some(status) = self.statuses.lock().get_mut(&self.session_id) {
                        status.parser_reset_required = false;
                    }
                }
                self.offset = sequence_offset.saturating_add(data.len() as u64);
                if let Some(status) = self.statuses.lock().get_mut(&self.session_id) {
                    status.sequence_offset = self.offset;
                }
                let produced = data.len() as u64;
                self.checkpoint_armed = true;
                // A dropped receiver means nobody will read this session again.
                if !self.sink.blocking_bytes(sequence_offset, data) {
                    return None;
                }
                if self
                    .ownership
                    .checkpoint_due(&self.session_id, produced, Instant::now())
                {
                    self.checkpoint();
                }
                Some(true)
            }
        }
    }

    fn checkpoint_on_interval(&mut self) {
        if self
            .ownership
            .checkpoint_interval_elapsed(&self.session_id, Instant::now())
        {
            self.checkpoint();
        }
    }

    /// How long a direct reader may sleep before the wall-clock cadence needs it; `None` (no
    /// timeout) when nothing is pending.
    fn checkpoint_wait(&self) -> Option<Duration> {
        if !self.checkpoint_armed {
            return None;
        }
        let now = Instant::now();
        self.ownership
            .checkpoint_interval_deadline(&self.session_id, now)
            .map(|deadline| deadline.saturating_duration_since(now))
    }

    /// One attempt. It leaves the cadence armed only when another attempt can still change
    /// something without new output: a failure the backoff retries, or a commit that advanced but
    /// did not reach what this pump delivered (the state lagged). A postponement, which nothing but
    /// new output can change, disarms it.
    fn checkpoint(&mut self) {
        let failures = self.ownership.checkpoint_failures(&self.session_id);
        let committed = self.ownership.committed_offset(&self.session_id);
        run_checkpoint(
            &self.ownership,
            &self.checkpoints,
            &self.host,
            &self.session_id,
            self.epoch,
            self.offset,
        );
        let failures_now = self.ownership.checkpoint_failures(&self.session_id);
        let committed_now = self.ownership.committed_offset(&self.session_id);
        let retry = failures_now > failures && failures_now < CHECKPOINT_FAILURES_BEFORE_QUIET;
        let lagged = committed_now > committed && committed_now < self.offset;
        self.checkpoint_armed = retry || lagged;
    }
}

/// How long a pump waits for new output while the session is active.
///
/// Each poll is a round trip through the shared pool, so this is a latency/CPU trade: it bounds how
/// late a keystroke's echo can be when no nudge reaches the pump first. Input nudges the pump, so in
/// steady state this is the cost of noticing output the daemon did not cause.
const KEEPER_POLL_BUSY: Duration = Duration::from_millis(10);

/// The longest a quiet pump waits between correcting polls.
///
/// This is the latency a session's spontaneous output can be late by: bytes it produced on its own,
/// with no daemon write to nudge the pump. Kept just under a tenth of a second so it stays below what
/// a reader perceives, while a hundred idle sessions cost about ten polls a second each against a pool
/// whose permits are repaid by a single round trip.
const KEEPER_POLL_IDLE_MAX: Duration = Duration::from_millis(100);

/// How many consecutive failed polls end a session's pump.
///
/// One failed poll is a socket, not a session: the next poll reconnects. A run of them is the
/// keeper being gone or refusing this daemon, and a pump that kept polling would hold a reader that
/// can never deliver anything again -- which is what the old permanent tap's close reported.
const KEEPER_POLL_FAILURES_BEFORE_END: u32 = 8;

/// The keeper's wire code for a session it no longer holds.
///
/// It matters more under polling than it did on a tap: a tap's socket simply closed, whereas a poll
/// keeps asking a registry that no longer has the session. Retrying that is not a transient socket
/// problem, so the pump reads the code and ends instead of spending a backoff on every turn.
pub const KEEPER_CODE_UNKNOWN_SESSION: &str = "UNKNOWN_SESSION";

/// The checkpoint an attach reply obliges the caller to fetch, if any.
///
/// Separated from [`KeeperRuntime::fetch_checkpoint`] so the *decision* is testable without a keeper
/// socket: `Some` means a fetch that must succeed (its failure fails the attach), `None` means the
/// session genuinely has no checkpoint and the suffix plus a gap cover it.
pub fn checkpoint_to_fetch(
    reply: &crate::daemon::keeper_client::AttachReply,
) -> Option<(&str, u64)> {
    reply
        .checkpoint_id
        .as_deref()
        .map(|checkpoint_id| (checkpoint_id, reply.checkpoint_sequence_offset))
}

/// Whether a close may drop the runtime's entries for a session.
///
/// Only success, or the keeper answering that it no longer holds the session, is proof the child is
/// gone. Every other failure leaves the entries in place so the session stays addressable and a
/// retried close reaches the same keeper child instead of a `PtySession` that never existed.
pub fn close_clears_runtime(result: &Result<(), KeeperSessionError>) -> bool {
    match result {
        Ok(()) => true,
        Err(error) => keeper_reports_session_gone(error),
    }
}

/// Drops what a runtime holds for a session whose pump ended on `UNKNOWN_SESSION`, then retires the
/// keeper's entry for it.
///
/// The keeper keeps an exited child's session (and its log) until a `KILL`, and answers a reader
/// that has caught up with `UNKNOWN_SESSION` precisely so the pane stops reporting `running: true`.
/// The runtime entries are what `owns`, `owned_sessions` and every listing read, so a pump that
/// ended without dropping them left the pane listed as running for the life of the process (live
/// fleet QA 2026.1215.90, O1). The entries go only while they are still this pump's: a newer
/// attach at a higher epoch replaced them, and that pump owns the session now.
///
/// The durable ownership record is kept here: it still names the pane's vault principal, which the
/// receiver revokes when the output ends, and only then drops the record
/// ([`KeeperRuntime::forget_ended_session`]).
pub fn retire_ended_pump(
    host: &KeeperSessionHost,
    statuses: &parking_lot::Mutex<BTreeMap<String, KeeperSessionStatus>>,
    pump_epochs: &parking_lot::Mutex<BTreeMap<String, u64>>,
    wakes: &parking_lot::Mutex<BTreeMap<String, PumpWake>>,
    session_id: &str,
    epoch: u64,
) {
    {
        let mut epochs = pump_epochs.lock();
        if epochs.get(session_id) != Some(&epoch) {
            return;
        }
        epochs.remove(session_id);
        wakes.lock().remove(session_id);
        statuses.lock().remove(session_id);
    }
    match host.with_client(|client| client.kill(session_id, epoch)) {
        Ok(()) => {}
        Err(error) if keeper_reports_session_gone(&error) => {}
        Err(error) => tracing::warn!(
            session_id,
            %error,
            "the keeper kept an exited session; the next close or daemon start retires it"
        ),
    }
}

/// Whether a `RELEASE_PTY` was refused only because the keeper already retired the session.
///
/// That is the normal end of a closed pane: the keeper's `KILL` removes the session before its
/// direct reader can give the PTY back. Treating it like a broken call poisoned the handoff
/// connection and told every other direct reader to give its PTY back as well.
fn release_found_session_retired(error: &ferryx_ptykeeper::handoff::HandoffError) -> bool {
    error.code() == Some(KEEPER_CODE_UNKNOWN_SESSION)
}

/// Whether a poll failed because the keeper no longer holds this session at all.
pub fn keeper_reports_session_gone(error: &KeeperSessionError) -> bool {
    matches!(
        error,
        KeeperSessionError::Keeper(client)
            if client.wire_code() == Some(KEEPER_CODE_UNKNOWN_SESSION)
    )
}

/// Refuses an input write the keeper only partly accepted.
///
/// `WRITE` is answered with the byte count the keeper took. Anything short of the offered frame
/// means part of the input is not in the PTY, so returning success would hand the caller a
/// keystroke that produces no echo and nothing downstream could tell that apart from a slow
/// program. The count is checked here, at the boundary, rather than trusted from the caller.
pub fn demand_full_write(
    session_id: &str,
    offered: usize,
    accepted: u64,
) -> Result<(), KeeperSessionError> {
    let accepted = usize::try_from(accepted).unwrap_or(usize::MAX);
    if accepted == offered {
        return Ok(());
    }
    Err(KeeperSessionError::ShortWrite {
        session_id: session_id.to_string(),
        accepted,
        offered,
    })
}

impl KeeperRuntime {
    pub fn new(host: KeeperSessionHost, ownership: Arc<KeeperOwnership>) -> Self {
        let handoff = Arc::new(PtyHandoff::new(host.runtime_dir()));
        Self {
            host,
            ownership,
            restore: Arc::new(|_, _| Ok(())),
            ring_capacity_bytes: None,
            checkpoints: Arc::new(parking_lot::RwLock::new(None)),
            statuses: Arc::new(parking_lot::Mutex::new(BTreeMap::new())),
            pump_epochs: Arc::new(parking_lot::Mutex::new(BTreeMap::new())),
            wakes: Arc::new(parking_lot::Mutex::new(BTreeMap::new())),
            hub_published: Arc::new(|_| None),
            vault_revoker: Arc::new(|_| true),
            handoff,
        }
    }

    /// Gives every directly read PTY back to the keeper and stops new acquires, so a successor can
    /// take them over (handover, before commit). `false` when a reader did not stop in time.
    pub fn release_direct_readers(&self) -> bool {
        self.handoff.release_all()
    }

    /// Lets pumps acquire their PTYs again (a handover that did not commit).
    pub fn resume_direct_readers(&self) {
        self.handoff.resume();
    }

    /// Declares how many trailing bytes a recovery may read: the capacity of the hub it feeds.
    pub fn set_ring_capacity_bytes(&mut self, capacity: usize) {
        self.ring_capacity_bytes = u64::try_from(capacity).ok().filter(|bytes| *bytes > 0);
    }

    /// Installs the hook that applies a fetched checkpoint's bytes to a recovered session.
    pub fn set_restore(&mut self, restore: RestoreHook) {
        self.restore = restore;
    }

    /// Installs the reader of the receiver's published-byte counter for a session (see
    /// `hub_published`).
    pub fn set_hub_published(&mut self, read: HubPublishedReader) {
        self.hub_published = read;
    }

    /// Installs the hook that retires a keeper pane's vault capability when the pane ends.
    pub fn set_vault_revoker(&mut self, revoker: KeeperVaultRevoker) {
        self.vault_revoker = revoker;
    }

    /// Retires the recorded capability of a keeper pane that has just ended.
    ///
    /// The principal comes from the durable record, not from this process's memory, so a successor
    /// that inherited the pane can revoke what a predecessor minted. The principal record is
    /// dropped only after the revocation has been handed off durably, so a broker that is
    /// momentarily unavailable leaves it in place for a retry rather than losing it.
    ///
    /// The principal is queued in `pending_vault_revocations` *before* the revoker runs, and
    /// dequeued only when the revoker has taken durable ownership of the obligation. A revoker
    /// that merely spawns asynchronous work reports `false`, so the entry stays queued and a crash
    /// before the broker applies the revocation is retried rather than forgotten.
    ///
    /// Returns whether this runtime held a recorded principal for the session.
    pub fn revoke_vault_capability(&self, session_id: &str) -> bool {
        let store = self.ownership.store();
        let Some(principal) = store.vault_principal(session_id) else {
            return false;
        };
        if let Err(error) = store.enqueue_vault_revocation(&principal) {
            // No durable queue entry, so this path cannot promise a retry. Report "not handled" so
            // the caller falls back to its own in-memory principal instead of treating it as done.
            tracing::warn!(
                session_id,
                %error,
                "keeper pane vault revocation could not be queued durably"
            );
            return false;
        }
        if !(self.vault_revoker)(&principal) {
            tracing::warn!(
                session_id,
                principal,
                "keeper pane vault revocation was not handed off durably; it stays queued for retry"
            );
            return true;
        }
        if let Err(error) = store.dequeue_vault_revocation(&principal) {
            tracing::warn!(
                session_id,
                %error,
                "keeper pane vault revocation was handed off but could not be dequeued"
            );
        }
        if let Err(error) = store.clear_vault_principal(session_id) {
            tracing::warn!(
                session_id,
                %error,
                "keeper pane vault principal could not be cleared after revocation"
            );
        }
        true
    }

    /// Retries every revocation this table still owes, dropping each entry only once the revoker
    /// accepted durable ownership of it.
    ///
    /// Runs at startup after the broker is published, because the queue is the only surviving
    /// record of a capability whose pane and ownership record are both gone. A revoker that cannot
    /// take the obligation leaves the entry in place for the next attempt instead of losing it.
    ///
    /// Returns the principals this pass handed off. It is not a claim that the broker applied them:
    /// the revoker records them in the broker's own durable queue, which is what a crash now loses
    /// nothing to, and that queue retries them.
    pub fn replay_pending_vault_revocations(&self) -> Vec<String> {
        let store = self.ownership.store();
        let mut handed_off = Vec::new();
        for principal in store.pending_vault_revocations() {
            if !(self.vault_revoker)(&principal) {
                tracing::warn!(
                    principal,
                    "a queued vault revocation could not be handed off; it stays queued"
                );
                continue;
            }
            if let Err(error) = store.dequeue_vault_revocation(&principal) {
                tracing::warn!(
                    principal,
                    %error,
                    "a handed-off vault revocation could not be dequeued"
                );
                continue;
            }
            handed_off.push(principal);
        }
        handed_off
    }

    /// Installs the producer that supplies checkpoint state.
    pub fn set_checkpoint_source(&self, source: Arc<dyn CheckpointSource>) {
        *self.checkpoints.write() = Some(source);
    }

    pub fn ownership(&self) -> &Arc<KeeperOwnership> {
        &self.ownership
    }

    pub fn status(&self, session_id: &str) -> Option<KeeperSessionStatus> {
        self.statuses.lock().get(session_id).cloned()
    }

    pub fn statuses(&self) -> Vec<KeeperSessionStatus> {
        self.statuses.lock().values().cloned().collect()
    }

    /// Registers a status without a keeper behind it, so `describe_live_sessions` can be driven
    /// through its real keeper loop. Test-only: production inserts a status exactly when
    /// `begin_pump` starts the pump thread.
    #[cfg(feature = "test-support")]
    pub fn install_status_for_test(&self, status: KeeperSessionStatus) {
        self.statuses
            .lock()
            .insert(status.session_id.clone(), status);
    }

    pub fn owned_sessions(&self) -> Vec<String> {
        self.statuses.lock().keys().cloned().collect()
    }

    /// Spawns a keeper-owned session and starts its output pump. The receiver carries the same
    /// [`KeeperOutput`] items as a reattached session's, so every byte reaches the hub with its log
    /// offset and every seam in band.
    pub fn spawn(
        &self,
        spec: &KeeperSpawnSpec,
    ) -> Result<(OwnershipRecord, tokio::sync::mpsc::Receiver<KeeperOutput>), KeeperSessionError>
    {
        let record = self
            .host
            .spawn(self.ownership.store(), spec, self.ownership.next_epoch())?;
        let (tx, rx) = tokio::sync::mpsc::channel::<KeeperOutput>(KEEPER_OUTPUT_CAPACITY);
        self.start_pump(
            &record.session_id,
            record.checkpoint_offset,
            record.pid,
            record.process_start_time,
            PumpSink(tx),
        )?;
        Ok((record, rx))
    }

    /// The offset a pump must resume reading from, given what the durable record claims.
    ///
    /// The record's `checkpoint_offset` names the newest byte a checkpoint covers, so it is only a
    /// valid place to start when **this process** holds the state that checkpoint describes. When
    /// the hub has published nothing for the session -- a successor daemon, or a retried spawn whose
    /// first attempt never started a pump -- the keeper's log is the only source of its history, and
    /// the record's offset cannot be trusted to describe what the hub holds, because a predecessor
    /// that adopted the session from discovery may have written the keeper's *head* there instead of
    /// a checkpoint offset. Resuming at a head reads a suffix that starts after everything the hub is
    /// missing: Darwin run14b, where the keeper held 720249 bytes, the pump registered an empty hub,
    /// and every client attach answered `historyBytes: 0` for the session's whole life.
    ///
    /// So the hub-absent case asks the keeper, which is authoritative about its own checkpoint: the
    /// committed offset when one exists (the log is truncated to it, so starting earlier would be a
    /// gap) and `0` when none does (the whole retained log is the history). A hub that already holds
    /// state keeps the recorded offset, because re-reading bytes it has would duplicate them.
    pub fn resume_offset(&self, session_id: &str, checkpoint_offset: u64) -> u64 {
        if (self.hub_published)(session_id).is_some() {
            return checkpoint_offset;
        }
        // A keeper that cannot answer leaves the full retained log as the answer: replaying too much
        // is recoverable, replaying from a head the hub never saw is not.
        self.host
            .committed_checkpoint_offset(session_id)
            .unwrap_or(0)
    }

    /// Reattaches a keeper session after a daemon restart and starts its pump.
    pub fn attach(
        &self,
        session_id: &str,
    ) -> Result<(RecoveredSession, tokio::sync::mpsc::Receiver<KeeperOutput>), KeeperSessionError>
    {
        let stored = self
            .ownership
            .store()
            .load()
            .ok()
            .and_then(|table| table.sessions.get(session_id).cloned())
            .ok_or_else(|| KeeperSessionError::NotKeeperOwned {
                session_id: session_id.to_string(),
            })?;
        if stored.owner != SessionOwner::Keeper {
            return Err(KeeperSessionError::NotKeeperOwned {
                session_id: session_id.to_string(),
            });
        }
        // A recovery can report a gap, and that gap must reach the reader *between* the bytes it
        // separates. One ordered channel is what makes that ordering structural rather than a race
        // between the pump thread and the task draining this channel.
        let (tx, rx) = tokio::sync::mpsc::channel::<KeeperOutput>(KEEPER_OUTPUT_CAPACITY);
        let (recovered, _) = self.start_pump(
            session_id,
            self.resume_offset(session_id, stored.checkpoint_offset),
            stored.pid,
            stored.process_start_time,
            PumpSink(tx),
        )?;
        Ok((recovered, rx))
    }

    /// Writes to the PTY and nudges the session's pump, so the echo is drained at once instead of
    /// at the next idle interval. The nudge is sent **after** the write: a pump woken before the
    /// bytes exist would find nothing and fall back to waiting.
    pub fn write_input(&self, session_id: &str, data: &[u8]) -> Result<(), KeeperSessionError> {
        let epoch = self.current_epoch(session_id)?;
        // While this daemon holds the PTY its input goes straight to the master: the keeper is not
        // woken per keystroke. A fenced writer falls back to the keeper, which fences the epoch.
        if let Some(input) = self.handoff.input(session_id) {
            match input.write_all(data, DIRECT_INPUT_BUDGET) {
                Ok(()) => {
                    self.wake(session_id);
                    return Ok(());
                }
                Err(ferryx_ptykeeper::handoff::DirectInputError::Fenced) => {}
                Err(ferryx_ptykeeper::handoff::DirectInputError::Io(error)) => {
                    return Err(KeeperSessionError::Keeper(KeeperClientError::Io(error)));
                }
            }
        }
        let accepted = self.host.write_input(session_id, epoch, data)?;
        demand_full_write(session_id, data.len(), accepted)?;
        self.wake(session_id);
        Ok(())
    }

    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), KeeperSessionError> {
        let epoch = self.current_epoch(session_id)?;
        self.host.resize(session_id, epoch, cols, rows)?;
        // A resize changes what the child redraws, so its answer is output like any other.
        self.wake(session_id);
        Ok(())
    }

    pub fn signal(
        &self,
        session_id: &str,
        signal: crate::terminal::TerminalSignal,
    ) -> Result<(), KeeperSessionError> {
        let epoch = self.current_epoch(session_id)?;
        self.host
            .signal(session_id, epoch, keeper_signal_name(signal))
    }

    /// Nudges the session's pump to poll now. A full channel is not a problem: it means the pump is
    /// already awake and will read the bytes this nudge was about.
    fn wake(&self, session_id: &str) {
        if let Some(wake) = self.wakes.lock().get(session_id) {
            let _ = wake.nudge.try_send(());
        }
    }

    pub fn close(&self, session_id: &str) -> Result<(), KeeperSessionError> {
        self.close_authorized(session_id, &|| Ok(()))
    }

    /// [`Self::close`] for a caller whose authority can be revoked while it waits for a keeper
    /// connection: `authorize` is checked again once the connection is held, right before `KILL`.
    pub fn close_authorized(
        &self,
        session_id: &str,
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), KeeperSessionError> {
        let epoch = self.current_epoch(session_id).unwrap_or_default();
        let result = self
            .host
            .close(self.ownership.store(), session_id, epoch, authorize);
        // The runtime entries are what make this daemon the session's owner: dropping them ends the
        // pump, ends output and makes `owns` false, so a retried close falls through to the direct
        // PTY path where the session does not exist. That is only correct when the child is really
        // gone. A failed KILL (a 30 s pool wait, a connect failure) leaves a live child with no
        // addressable owner until the next daemon start, so the entries are kept and the caller gets
        // the error -- except for the one refusal that *is* proof the session is gone.
        if close_clears_runtime(&result) {
            self.pump_epochs.lock().remove(session_id);
            self.wakes.lock().remove(session_id);
            self.statuses.lock().remove(session_id);
            self.ownership.forget(session_id);
        }
        result
    }

    /// True when this runtime serves the session, which is what makes the call sites' routing
    /// decision a lookup rather than a guess.
    pub fn owns(&self, session_id: &str) -> bool {
        self.statuses.lock().contains_key(session_id)
    }

    /// Drops the durable record of a pane whose output ended because its child exited, once the
    /// receiver has revoked the pane's vault capability (the record names its principal).
    ///
    /// A session this runtime still serves keeps its record: its pump ended for another reason (a
    /// fence, failed polls), and the child may still be running. Only a pump that ended on
    /// `UNKNOWN_SESSION` drops the runtime entries ([`retire_ended_pump`]), and a close drops the
    /// record itself, so this is a no-op for both of those. Returns whether a record was dropped.
    pub fn forget_ended_session(&self, session_id: &str) -> bool {
        if self.owns(session_id) || !self.holds_ownership_of(session_id) {
            return false;
        }
        match self.ownership.store().forget(session_id) {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(
                    session_id,
                    %error,
                    "an exited keeper pane's ownership record was not dropped; the next daemon start retries it"
                );
                false
            }
        }
    }

    /// True when the durable table records `session_id` as keeper-owned, whether or not this
    /// generation has a pump for it.
    ///
    /// `owns` answers "where do this session's bytes go", which is only true once a pump exists. A
    /// session reconciled from the durable table on this boot has no pump until it is attached, so
    /// asking `owns` about it reports a live pane as unowned and lets a spawn claim its id.
    pub fn holds_ownership_of(&self, session_id: &str) -> bool {
        self.ownership
            .store()
            .load()
            .ok()
            .and_then(|table| table.owner_of(session_id))
            == Some(SessionOwner::Keeper)
    }

    /// The epoch every verb for `session_id` must present: the one its pump holds.
    ///
    /// The keeper fences an epoch on `ATTACH`, and a pump always attaches, so for a served session
    /// the newest epoch in force is the pump's. Reading it from the status record instead is what
    /// let a write present an epoch the keeper had already superseded: the keeper refused it with
    /// `EPOCH_MISMATCH` and the keystroke vanished. `close` already preferred the pump's epoch for
    /// exactly this reason; every verb now reads the one source.
    pub fn current_epoch(&self, session_id: &str) -> Result<u64, KeeperSessionError> {
        if let Some(epoch) = self.pump_epochs.lock().get(session_id).copied() {
            return Ok(epoch);
        }
        // No pump: either one is about to start or it has ended. The status epoch is the best
        // knowledge left, and the keeper is the one that decides whether it still holds.
        self.statuses
            .lock()
            .get(session_id)
            .map(|status| status.epoch)
            .ok_or_else(|| KeeperSessionError::NotKeeperOwned {
                session_id: session_id.to_string(),
            })
    }

    /// Attaches the session at a fresh epoch and starts the pump that forwards its bytes into `rx`.
    ///
    /// The attach is what fences the epoch: the keeper refuses anything at or below the newest one
    /// it has seen, so this single call is what makes this runtime the session's reader. The attach
    /// asks for no live tap, so its connection returns to the shared pool and the pump drains output
    /// with fenced `REPLAY` pages from then on.
    fn start_pump(
        &self,
        session_id: &str,
        start_offset: u64,
        pid: u32,
        process_start_time: Option<u64>,
        sink: PumpSink,
    ) -> Result<(RecoveredSession, KeeperSessionStatus), KeeperSessionError> {
        let epoch = self.ownership.next_epoch();
        // How much history one recovery may read: the receiver's ring, which is the most a client
        // attach can be handed in one snapshot.
        //
        // Only when this process holds **nothing** for the session. A hub that already published
        // bytes keeps them, and its pump resumes from the recorded offset precisely so those bytes
        // are not read twice; clamping that read to the tail would re-publish a suffix the hub
        // already has. The empty-hub case is the only one where nothing is lost by skipping a
        // prefix, because there is nothing there to skip.
        let tail_bytes = match (self.hub_published)(session_id) {
            Some(_) => None,
            None => self.ring_capacity_bytes,
        };
        let recovered =
            self.host
                .attach_and_recover(session_id, epoch, start_offset, tail_bytes)?;
        self.begin_pump(session_id, epoch, recovered, pid, process_start_time, sink)
    }

    /// The half of [`Self::start_pump`] that runs once the keeper has answered: apply the
    /// checkpoint, queue the seam and the replay, then start the pump thread.
    ///
    /// Split out so the restore refusal -- the failure that must fail the pump *before* any runtime
    /// entry exists -- is exercised directly, without a keeper socket to produce a
    /// [`RecoveredSession`].
    pub fn begin_pump(
        &self,
        session_id: &str,
        epoch: u64,
        recovered: RecoveredSession,
        pid: u32,
        process_start_time: Option<u64>,
        sink: PumpSink,
    ) -> Result<(RecoveredSession, KeeperSessionStatus), KeeperSessionError> {
        let (wake_tx, wake_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (closed_tx, closed_rx) = std::os::unix::net::UnixStream::pair().map_err(|error| {
            KeeperSessionError::Incompatible(format!("no close channel for {session_id}: {error}"))
        })?;
        // Everything the reader must see, in the order it must see it, is queued *before* any
        // runtime entry exists. A failure here therefore needs no unwind: nothing was registered.
        //
        // The checkpoint is applied first and its failure is fatal, because the suffix that follows
        // continues from exactly that state. A swallowed restore error feeds post-checkpoint bytes
        // to parser state that never saw the checkpoint, and the pump then commits that incomplete
        // state over the good one.
        if let Some(bytes) = recovered.checkpoint_bytes.as_deref() {
            (self.restore)(session_id, bytes).map_err(KeeperSessionError::Incompatible)?;
        }
        // The seam is the first item on the same channel as the bytes it precedes, so the consumer
        // cannot observe a post-gap byte before the reset.
        //
        // `try_send`, not `blocking_send`: this runs on the spawn caller's thread, which is a Tokio
        // worker, where blocking on a channel panics. The channel is empty and sized for far more
        // than one chunk, so the only failure that can happen here is a dropped receiver.
        if recovered.requires_parser_reset() && !sink.try_gap() {
            return Err(KeeperSessionError::Incompatible(format!(
                "the recovery seam of {session_id} could not be queued for its reader"
            )));
        }
        let delivered = recovered.sequence_offset;
        let replayed_len = recovered.replayed.len() as u64;
        // The replay is the log suffix ending at `delivered`, so it starts at this log offset.
        let keeper_base = delivered.saturating_sub(replayed_len);
        if !recovered.replayed.is_empty()
            && !sink.try_bytes(keeper_base, recovered.replayed.clone())
        {
            return Err(KeeperSessionError::Incompatible(format!(
                "the recovered tail of {session_id} could not be queued for its reader"
            )));
        }
        self.pump_epochs
            .lock()
            .insert(session_id.to_string(), epoch);
        self.wakes.lock().insert(
            session_id.to_string(),
            PumpWake {
                nudge: wake_tx,
                _closed: closed_tx,
            },
        );
        let gap = recovered.replay_gap;
        // What the keeper already holds a checkpoint at, when that is knowable: the retained suffix
        // begins exactly where the committed state ends, so `delivered - replayed_len` is that
        // offset whenever a checkpoint exists and no gap truncated the suffix. Seeding the cadence
        // with it turns "this pump's first commit names the offset the keeper already stores" -- a
        // `STALE_CHECKPOINT` refusal that looks like a defect and costs a full serialize-and-upload
        // to discover -- into a postponement the cadence handles on its own.
        if recovered.checkpoint_id.is_some() && gap.is_none() && replayed_len > 0 {
            self.ownership
                .checkpoint_anchor(session_id, keeper_base, Instant::now());
        }
        let pump = KeeperPump {
            session_id: session_id.to_string(),
            epoch,
            sink,
            ownership: Arc::clone(&self.ownership),
            checkpoints: Arc::clone(&self.checkpoints),
            statuses: Arc::clone(&self.statuses),
            host: self.host.sharing_pool(),
            // The offset a gap named: bytes below it are the ones the keeper dropped, so the reader
            // resumes at it instead of waiting for a reattach that may never come.
            floor: gap.map(|gap| gap.available_from_sequence),
            offset: delivered,
            // Whatever was recovered may postdate the keeper's checkpoint: one interval attempt.
            checkpoint_armed: true,
            session_gone: false,
        };
        let status = KeeperSessionStatus {
            session_id: session_id.to_string(),
            epoch,
            parser_reset_required: gap.is_some(),
            sequence_offset: delivered,
            pid,
            process_start_time,
        };
        // Registered before the thread starts: a child that exits at once ends its pump on the first
        // poll, and the retirement that follows must find the status to drop, not race an insert
        // that would bring the exited pane back as running.
        self.statuses
            .lock()
            .insert(session_id.to_string(), status.clone());
        let handoff = Arc::clone(&self.handoff);
        let statuses = Arc::clone(&self.statuses);
        let pump_epochs = Arc::clone(&self.pump_epochs);
        let wakes = Arc::clone(&self.wakes);
        let spawned = std::thread::Builder::new()
            .name(format!("ferryx-keeper-replay-{session_id}"))
            .spawn(move || {
                let mut pump = pump;
                pump.run(&wake_rx, &closed_rx, &handoff);
                // This pump is the only publisher for the session, so its end is the seam where the
                // cadence state can no longer advance: dropping it keeps a later attach from
                // inheriting a stale backoff or a committed offset belonging to a dead pump.
                pump.ownership.forget(&pump.session_id);
                // Before `pump` (and with it the sink) drops: the receiver sees its channel close
                // only once the runtime no longer reports the exited pane as served.
                if pump.session_gone {
                    retire_ended_pump(
                        &pump.host,
                        &statuses,
                        &pump_epochs,
                        &wakes,
                        &pump.session_id,
                        pump.epoch,
                    );
                }
            });
        if let Err(error) = spawned {
            self.statuses.lock().remove(session_id);
            self.pump_epochs.lock().remove(session_id);
            self.wakes.lock().remove(session_id);
            return Err(KeeperSessionError::Incompatible(error.to_string()));
        }
        Ok((
            RecoveredSession {
                replayed: Vec::new(),
                ..recovered
            },
            status,
        ))
    }
}
