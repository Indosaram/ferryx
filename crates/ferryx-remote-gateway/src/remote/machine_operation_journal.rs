//! One daemon-owned durable journal. All methods are blocking; callers use run_blocking.
use super::machine_protocol::{Operation, OperationOutcome};
use crate::agent_control::events::{JournalBatch, ObservationHistory};
use crate::agent_control::pending_input::{PendingInput, PendingInputEntry};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReplayClass {
    PureStateMutation,
    QueuedInputIntent,
    DispatchedInput,
    ExternalSideEffect,
}

/// Only this closed allowlist can survive restart as replayable work. Unknown kinds are unsafe.
pub fn classify_replay_kind(kind: &str) -> ReplayClass {
    match kind {
        "settleSession" | "snoozeSession" | "markSessionSeen" => ReplayClass::PureStateMutation,
        "queueSend" => ReplayClass::QueuedInputIntent,
        "sendInput" | "answerInput" => ReplayClass::DispatchedInput,
        _ => ReplayClass::ExternalSideEffect,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Record {
    pub device_id: String,
    pub request_id: String,
    pub kind: String,
    pub digest: String,
    pub resource: String,
    pub created_at: u64,
    pub completed_at: Option<u64>,
    pub status: u16,
    pub operation: Operation,
    #[serde(default)]
    pub outcome_summary: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Store {
    version: u32,
    records: BTreeMap<String, Record>,
    #[serde(default)]
    sessions: BTreeMap<String, MachineSession>,
    #[serde(default)]
    session_revision: u64,
    /// Which journal schema step this file is at (`crate::agent_control::pending_input`). A file
    /// written before the field existed reads as `0` and is lifted to the current step in memory
    /// when it is loaded, then written out at that step by the next persist. Nothing has to be
    /// rewritten on a read-only open.
    #[serde(default)]
    schema: u32,
    /// Open and answered user-input requests an agent pane asked. A row a screen read observed is
    /// keyed by (public prompt id, pane), because a public id is the card's content hash and two
    /// panes can show the same card at once; a row written before that identity existed sits under
    /// the bare public id and names its pane in the row itself. See
    /// `crate::agent_control::pending_input` for the commit-intent/deliver/receipt protocol.
    /// Absent from a file written before step 55.
    #[serde(default)]
    pending_inputs: BTreeMap<String, crate::agent_control::pending_input::PendingInput>,
    /// The agent observer's durable tail: the bounded rows `replay(after)` serves, each stamped
    /// with the epoch that issued its sequence. This is the store of record for observation
    /// history; there is no second one. Absent in journals written before it existed.
    #[serde(default, skip_serializing_if = "ObservationHistory::is_empty")]
    observation_history: ObservationHistory,
    /// Observer stamps are independent of remote ownership: desktop panes have no MachineSession.
    #[serde(default)]
    agent_stamps: BTreeMap<String, crate::agent_control::events::SessionStamps>,
}

/// Lift a store read from disk to the journal schema step this build knows.
///
/// A JSON journal has no ALTER TABLE, so the step is stamped in memory at load and persisted by
/// the next write; every field a later step added carries `#[serde(default)]`, so an older file
/// still parses. See `journal_migrations/0055_pending_input_requests.md`.
fn lift_schema(store: &mut Store) {
    store.schema = store
        .schema
        .max(crate::agent_control::pending_input::schema_step());
}

/// Durable ownership survives output-hub cleanup and journal result compaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineSession {
    pub creator_device: String,
    pub session: super::machine_protocol::Session,
    pub exit: Option<super::machine_protocol::ExitMetadata>,
    /// The state and screen times the agent observer last measured, kept so a restarted daemon
    /// does not restart them. Absent in journals written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_stamps: Option<crate::agent_control::events::SessionStamps>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    mtime: std::time::SystemTime,
}

impl FileStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.modified().ok()?,
        })
    }
}

struct JournalState {
    store: Result<Store, String>,
    stamp: Option<FileStamp>,
    /// While `store` is an error: when the file may be loaded again, and the delay after that.
    reload: Option<(Instant, Duration)>,
}

/// First delay before an unreadable journal is loaded again; it doubles up to the cap.
const RELOAD_BACKOFF_MIN: Duration = Duration::from_millis(250);
const RELOAD_BACKOFF_MAX: Duration = Duration::from_secs(30);

impl JournalState {
    fn as_ref(&self) -> Result<&Store, &String> {
        self.store.as_ref()
    }
}

#[cfg(any(test, feature = "test-support"))]
pub type JournalProbe = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

pub struct MachineOperationJournal {
    path: PathBuf,
    state: parking_lot::Mutex<JournalState>,
    #[cfg(any(test, feature = "test-support"))]
    pub probe: parking_lot::RwLock<Option<JournalProbe>>,
}
pub enum Begin {
    New,
    Existing(Box<Record>),
}
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs()
}
/// How long an answered or vanished card is kept after it was settled.
const RESOLVED_PENDING_INPUT_TTL_SECS: u64 = 24 * 60 * 60;
/// At most this many settled cards are kept, newest first.
const RESOLVED_PENDING_INPUT_KEEP: usize = 100;

/// Bounds the settled rows of the pending-input table. Every pane poll that settles a card rewrites
/// the whole journal, so an unbounded tail of settled rows makes each of those writes grow. Settled
/// rows older than [`RESOLVED_PENDING_INPUT_TTL_SECS`] go, then only the newest
/// [`RESOLVED_PENDING_INPUT_KEEP`] stay. A card still open is never dropped: the agent is blocked
/// on it.
fn prune_resolved_pending_inputs(inputs: &mut BTreeMap<String, PendingInput>, now: u64) {
    inputs.retain(|_, input| {
        input.resolution.as_ref().is_none_or(|resolved| {
            now.saturating_sub(resolved.at) < RESOLVED_PENDING_INPUT_TTL_SECS
        })
    });
    let mut settled: Vec<(u64, String)> = inputs
        .iter()
        .filter_map(|(key, input)| Some((input.resolution.as_ref()?.at, key.clone())))
        .collect();
    if settled.len() <= RESOLVED_PENDING_INPUT_KEEP {
        return;
    }
    settled.sort_unstable_by(|a, b| b.cmp(a));
    for (_, key) in settled.into_iter().skip(RESOLVED_PENDING_INPUT_KEEP) {
        inputs.remove(&key);
    }
}
fn key(device: &str, request: &str) -> String {
    serde_json::to_string(&(device, request)).expect("string tuple")
}

/// The map key a row observed on `session_id` for `prompt_id` is stored under.
///
/// The encoding is a JSON tuple, which can never equal a bare public id, so pane-scoped rows and
/// rows written before this identity existed share one map with no schema change and no migration.
fn pending_key(prompt_id: &str, session_id: &str) -> String {
    serde_json::to_string(&(prompt_id, session_id)).expect("string tuple")
}

/// This pane's row for `prompt_id`, and the key it lives under.
///
/// The pane-scoped key wins. A row written before that identity existed is reused only when the row
/// itself records this pane, so no read and no write can select another pane's card.
fn pending_slot(
    store: &Store,
    prompt_id: &str,
    session_id: &str,
) -> (String, Option<PendingInput>) {
    let observed = pending_key(prompt_id, session_id);
    if let Some(row) = store.pending_inputs.get(&observed) {
        return (observed, Some(row.clone()));
    }
    if let Some(row) = store
        .pending_inputs
        .get(prompt_id)
        .filter(|row| row.prompt_id == prompt_id && row.session_id == session_id)
    {
        return (prompt_id.to_string(), Some(row.clone()));
    }
    (observed, None)
}

/// The one row this public id has, and the key it lives under, when the public id is unambiguous.
///
/// A pane-less write has no pane to scope by, so it may only act on a row that is the only
/// candidate for the public id - whichever key that row was written under. More than one candidate
/// means the caller's pane decides, and it gets nothing.
fn pending_unique_slot(store: &Store, prompt_id: &str) -> Option<(String, PendingInput)> {
    let mut rows = store
        .pending_inputs
        .iter()
        .filter(|(_, row)| row.prompt_id == prompt_id);
    let (slot, row) = rows.next()?;
    rows.next().is_none().then(|| (slot.clone(), row.clone()))
}

/// Whether some other pane holds a row for this public id.
///
/// Only asked when the asking pane has no row of its own, and only over the pending-input table,
/// which holds one row per card rather than per event.
fn another_pane_holds(store: &Store, prompt_id: &str, session_id: &str) -> bool {
    store
        .pending_inputs
        .values()
        .any(|row| row.prompt_id == prompt_id && row.session_id != session_id)
}

impl MachineOperationJournal {
    pub fn recover_catalog(&self, receipt: &Record) -> Result<(), String> {
        let pending = self
            .reconcile(&receipt.device_id, &receipt.request_id)?
            .ok_or("MACHINE_SERVICE_UNAVAILABLE")?;
        if pending.digest != receipt.digest
            || pending.kind != receipt.kind
            || pending.resource != receipt.resource
        {
            return Err("MACHINE_SERVICE_UNAVAILABLE".into());
        }
        if matches!(
            pending.operation,
            Operation::Pending { .. } | Operation::OutcomeUnknown { .. }
        ) {
            let Operation::Completed { outcome, .. } = &receipt.operation else {
                return Err("MACHINE_SERVICE_UNAVAILABLE".into());
            };
            self.complete(
                &receipt.device_id,
                &receipt.request_id,
                receipt.status,
                outcome.as_ref().clone(),
            )?;
        }
        Ok(())
    }
    pub fn catalog_receipt(
        &self,
        device: &str,
        request: &str,
        status: u16,
        outcome: OperationOutcome,
    ) -> Result<Record, String> {
        let mut record = self
            .reconcile(device, request)?
            .ok_or("OPERATION_NOT_FOUND")?;
        if !matches!(record.operation, Operation::Pending { .. }) {
            return Err("REQUEST_CONFLICT".into());
        }
        record.status = status;
        record.operation = Operation::Completed {
            request_id: request.into(),
            outcome: Box::new(outcome),
        };
        Ok(record)
    }
    pub fn open(path: PathBuf) -> Self {
        let state = Self::load(&path);
        Self {
            path,
            state: parking_lot::Mutex::new(state),
            #[cfg(any(test, feature = "test-support"))]
            probe: parking_lot::RwLock::new(None),
        }
    }

    /// The committed file as a fresh state. A pending dispatched input or external side effect
    /// in it becomes `OutcomeUnknown`: whoever began it may not have seen it through.
    fn load(path: &Path) -> JournalState {
        use std::io::Read as _;
        match std::fs::File::open(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => JournalState {
                store: Ok(Store {
                    version: 1,
                    records: BTreeMap::new(),
                    sessions: BTreeMap::new(),
                    session_revision: 0,
                    schema: crate::agent_control::pending_input::schema_step(),
                    pending_inputs: BTreeMap::new(),
                    observation_history: ObservationHistory::default(),
                    agent_stamps: BTreeMap::new(),
                }),
                stamp: None,
                reload: None,
            },
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "machine journal was not opened");
                JournalState {
                    store: Err("MACHINE_SERVICE_UNAVAILABLE".into()),
                    stamp: None,
                    reload: None,
                }
            }
            Ok(mut file) => {
                let file_stamp = file
                    .metadata()
                    .ok()
                    .and_then(|m| FileStamp::from_metadata(&m));
                let mut bytes = Vec::new();
                let store = file
                    .read_to_end(&mut bytes)
                    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())
                    .and_then(|_| {
                        serde_json::from_slice::<Store>(&bytes)
                            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".into())
                    })
                    .and_then(|mut s| {
                        if s.version != 1 {
                            return Err("MACHINE_SERVICE_UNAVAILABLE".into());
                        }
                        lift_schema(&mut s);
                        for r in s.records.values_mut() {
                            if matches!(r.operation, Operation::Pending { .. })
                                && matches!(
                                    classify_replay_kind(&r.kind),
                                    ReplayClass::DispatchedInput | ReplayClass::ExternalSideEffect
                                )
                            {
                                r.operation = Operation::OutcomeUnknown {
                                    request_id: r.request_id.clone(),
                                };
                            }
                        }
                        Ok(s)
                    });
                let stamp = if store.is_ok() { file_stamp } else { None };
                JournalState {
                    store,
                    stamp,
                    reload: None,
                }
            }
        }
    }

    /// The journal state, loaded again from the file when a failed open or write left it
    /// unavailable. The file is the store of record and every write replaces it atomically, so a
    /// write that failed (a full disk, an I/O error) left the last committed journal in place:
    /// reloading it is all recovery takes, and nothing else has to restart. While the file stays
    /// unreadable the load is retried with backoff instead of on every call.
    fn lock(&self) -> parking_lot::MutexGuard<'_, JournalState> {
        let mut state = self.state.lock();
        if state.store.is_err() {
            let now = Instant::now();
            if state.reload.is_none_or(|(at, _)| now >= at) {
                let fresh = Self::load(&self.path);
                if fresh.store.is_ok() {
                    tracing::info!(path = %self.path.display(), "machine journal recovered");
                    *state = fresh;
                } else {
                    let delay = state.reload.map_or(RELOAD_BACKOFF_MIN, |(_, delay)| {
                        delay.saturating_mul(2).min(RELOAD_BACKOFF_MAX)
                    });
                    state.reload = Some((now + delay, delay));
                }
            }
        }
        state
    }

    fn refresh_locked(&self, state: &mut JournalState) -> Result<std::fs::File, String> {
        state.store.as_ref().map_err(Clone::clone)?;
        // The first write of a new data directory may be this one.
        let mut directory = std::fs::DirBuilder::new();
        directory.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut directory, 0o700);
        directory
            .create(self.path.parent().expect("journal parent"))
            .map_err(|error| {
                tracing::warn!(%error, path = %self.path.display(), "no machine journal directory");
                "MACHINE_SERVICE_UNAVAILABLE"
            })?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = options
            .open(self.path.with_extension("tx.lock"))
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
        lock.lock().map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
        match std::fs::metadata(&self.path) {
            Ok(meta) => {
                let disk_stamp = FileStamp::from_metadata(&meta);
                if disk_stamp.is_some() && state.stamp == disk_stamp {
                    return Ok(lock);
                }
                #[cfg(any(test, feature = "test-support"))]
                self.probe("refresh_read");
                let mut file = match std::fs::File::open(&self.path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        state.stamp = None;
                        return Ok(lock);
                    }
                    Err(_) => return Err("MACHINE_SERVICE_UNAVAILABLE".into()),
                };
                let file_stamp = file
                    .metadata()
                    .ok()
                    .and_then(|m| FileStamp::from_metadata(&m));
                let mut bytes = Vec::new();
                use std::io::Read as _;
                file.read_to_end(&mut bytes)
                    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
                let mut current: Store =
                    serde_json::from_slice(&bytes).map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
                if current.version != 1 {
                    return Err("MACHINE_SERVICE_UNAVAILABLE".into());
                }
                lift_schema(&mut current);
                let previous = state.store.as_ref().map_err(Clone::clone)?;
                for (key, record) in &mut current.records {
                    if matches!(record.operation, Operation::Pending { .. })
                        && previous.records.get(key).is_some_and(|prior| {
                            matches!(prior.operation, Operation::OutcomeUnknown { .. })
                        })
                    {
                        record.operation = Operation::OutcomeUnknown {
                            request_id: record.request_id.clone(),
                        };
                    }
                }
                state.store = Ok(current);
                state.stamp = file_stamp;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                state.stamp = None;
            }
            Err(_) => return Err("MACHINE_SERVICE_UNAVAILABLE".into()),
        }
        Ok(lock)
    }

    fn persist(&self, state: &mut JournalState, candidate: Store) -> Result<(), String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("persist");
        let result = super::auth::write_private_json(&self.path, &candidate);
        #[cfg(unix)]
        let result = result.and_then(|()| {
            std::fs::File::open(self.path.parent().expect("journal parent"))
                .and_then(|f| f.sync_all())
        });
        let result = result.map_err(|error| {
            tracing::warn!(%error, path = %self.path.display(), "machine journal write failed");
            "MACHINE_SERVICE_UNAVAILABLE".to_string()
        });
        match result {
            Ok(()) => {
                state.store = Ok(candidate);
                state.stamp = std::fs::metadata(&self.path)
                    .ok()
                    .and_then(|m| FileStamp::from_metadata(&m));
                Ok(())
            }
            Err(e) => {
                // The candidate is dropped; the next `lock` reloads the committed file.
                state.store = Err(e.clone());
                state.stamp = None;
                state.reload = None;
                Err(e)
            }
        }
    }
    pub fn begin(
        &self,
        device_id: &str,
        request_id: &str,
        kind: &str,
        digest: &str,
        resource: &str,
    ) -> Result<Begin, String> {
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let mut s = state.as_ref().map_err(Clone::clone)?.clone();
        let k = key(device_id, request_id);
        if let Some(r) = s.records.get(&k) {
            if r.digest != digest || r.kind != kind {
                return Err("REQUEST_CONFLICT".into());
            }
            return Ok(Begin::Existing(Box::new(r.clone())));
        }
        let time = now();
        let mut tombstones = s
            .records
            .values()
            .filter(|r| matches!(r.operation, Operation::ResultExpired { .. }))
            .count();
        for r in s.records.values_mut() {
            if matches!(r.operation, Operation::Completed { .. })
                && r.completed_at
                    .is_some_and(|t| time.saturating_sub(t) >= 7 * 86400)
                && tombstones < 100_000
            {
                r.operation = Operation::ResultExpired {
                    request_id: r.request_id.clone(),
                };
                tombstones += 1;
            }
        }
        if s.records.len() - tombstones >= 10_000 || tombstones >= 100_000 {
            return Err("CAPACITY_EXCEEDED".into());
        }
        s.records.insert(
            k,
            Record {
                device_id: device_id.into(),
                request_id: request_id.into(),
                kind: kind.into(),
                digest: digest.into(),
                resource: resource.into(),
                created_at: time,
                completed_at: None,
                status: 202,
                outcome_summary: None,
                operation: Operation::Pending {
                    request_id: request_id.into(),
                },
            },
        );
        self.persist(&mut state, s)?;
        Ok(Begin::New)
    }
    pub fn reconcile(&self, device_id: &str, request_id: &str) -> Result<Option<Record>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("reconcile");
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        Ok(state
            .as_ref()
            .map_err(Clone::clone)?
            .records
            .get(&key(device_id, request_id))
            .cloned())
    }
    /// Blocking startup reconciliation. Holds the journal lock before the companion lock.
    /// Workers must reauthorize queued input; this method never dispatches terminal input.
    pub fn reconcile_with_companion(
        &self,
        companion: &super::companion_state::CompanionStateStore,
        now_ms: u64,
    ) -> Result<super::companion_state::CompanionReconcileReport, String> {
        use super::companion_state::{
            CompanionReconcileReport, CompanionStateError, ReplaySafeEntry, RETENTION_MS,
        };
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let mut candidate = state.as_ref().map_err(Clone::clone)?.clone();
        let horizon = now_ms.saturating_sub(RETENTION_MS);
        let mut journal_error = None;
        let result = companion.update(now_ms, |sidecar| {
            let epoch = sidecar
                .reconcile_epoch
                .checked_add(1)
                .ok_or(CompanionStateError::CapacityExceeded)?;
            let mut report = CompanionReconcileReport {
                reconcile_epoch: epoch,
                journal_revision: candidate.session_revision,
                ..Default::default()
            };
            // A legacy writer is authoritative for completion and session revisions. Never replay
            // an orphaned companion entry, or one whose baseline receipt is no longer pending.
            sidecar.replay_queue.retain(|slot, entry| {
                candidate.records.get(slot).is_some_and(|record| {
                    matches!(record.operation, Operation::Pending { .. })
                        && classify_replay_kind(&record.kind) == ReplayClass::PureStateMutation
                        && record.digest == entry.digest
                })
            });
            for (slot, send) in &mut sidecar.pending_sends {
                if !candidate.records.contains_key(slot) && send.completed_at_ms.is_none() {
                    send.awaiting_dispatch = false;
                    send.outcome_unknown = true;
                    report.outcome_unknown.push(slot.clone());
                }
            }
            let mut changed = false;
            for (slot, record) in &mut candidate.records {
                if matches!(record.operation, Operation::Completed { .. })
                    && record
                        .completed_at
                        .is_some_and(|at| at.saturating_mul(1000) < horizon)
                {
                    record.operation = Operation::ResultExpired {
                        request_id: record.request_id.clone(),
                    };
                    sidecar.expired_before_ms = sidecar.expired_before_ms.max(horizon);
                    changed = true;
                }
                if matches!(record.operation, Operation::ResultExpired { .. })
                    && record
                        .completed_at
                        .is_some_and(|at| at.saturating_mul(1000) < horizon)
                {
                    sidecar.expired_before_ms = sidecar.expired_before_ms.max(horizon);
                }
                let pending = matches!(record.operation, Operation::Pending { .. });
                let queued = sidecar.pending_sends.get_mut(slot);
                if let Some(send) = queued {
                    // The journal wins over a stale companion after a downgrade. A digest-bound
                    // baseline slot cannot authorize an intent for a different device/request.
                    let matching = send.device_id == record.device_id
                        && send.request_id == record.request_id
                        && send.digest == record.digest;
                    if matches!(
                        record.operation,
                        Operation::Completed { .. } | Operation::ResultExpired { .. }
                    ) {
                        send.awaiting_dispatch = false;
                        if matching {
                            send.completed_at_ms =
                                record.completed_at.map(|at| at.saturating_mul(1000));
                            send.outcome_unknown = false;
                            send.revision = candidate.session_revision;
                        } else {
                            send.outcome_unknown = true;
                        }
                    }
                }
                if !pending {
                    if matches!(record.operation, Operation::OutcomeUnknown { .. }) {
                        if record.status != 409 {
                            record.status = 409;
                            changed = true;
                        }
                        if let Some(send) = sidecar.pending_sends.get_mut(slot) {
                            send.awaiting_dispatch = false;
                            send.outcome_unknown = true;
                        }
                        report.outcome_unknown.push(slot.clone());
                    }
                    continue;
                }
                let unknown = match classify_replay_kind(&record.kind) {
                    ReplayClass::PureStateMutation => {
                        sidecar.replay_queue.insert(
                            slot.clone(),
                            ReplaySafeEntry {
                                device_id: record.device_id.clone(),
                                request_id: record.request_id.clone(),
                                kind: record.kind.clone(),
                                digest: record.digest.clone(),
                                resource: record.resource.clone(),
                                issued_at_ms: record.created_at.saturating_mul(1000),
                                journal_revision: candidate.session_revision,
                            },
                        );
                        report.requeued.push(slot.clone());
                        false
                    }
                    ReplayClass::QueuedInputIntent => match sidecar.pending_sends.get_mut(slot) {
                        Some(send)
                            if send.device_id == record.device_id
                                && send.request_id == record.request_id
                                && send.digest == record.digest
                                && send.awaiting_dispatch
                                && send.dispatch_started_at_ms.is_none()
                                && send.completed_at_ms.is_none()
                                && !send.outcome_unknown =>
                        {
                            send.revision = candidate.session_revision;
                            report.awaiting_dispatch.push(slot.clone());
                            false
                        }
                        Some(_) | None => true,
                    },
                    ReplayClass::DispatchedInput | ReplayClass::ExternalSideEffect => true,
                };
                if unknown {
                    record.status = 409;
                    record.operation = Operation::OutcomeUnknown {
                        request_id: record.request_id.clone(),
                    };
                    if let Some(send) = sidecar.pending_sends.get_mut(slot) {
                        send.awaiting_dispatch = false;
                        send.outcome_unknown = true;
                    }
                    report.outcome_unknown.push(slot.clone());
                    changed = true;
                }
            }
            // Commit terminal unknowns first: a crash between the two atomic writes must never
            // leave a dispatchable intent whose journal still appears safely pending.
            if changed {
                if let Err(error) = self.persist(&mut state, candidate) {
                    journal_error = Some(error);
                    return Err(CompanionStateError::Io(std::io::Error::other(
                        "journal persist failed",
                    )));
                }
            }
            sidecar.reconcile_epoch = epoch;
            Ok(report)
        });
        match journal_error {
            Some(error) => Err(error),
            None => result.map_err(|error| error.to_string()),
        }
    }
    pub fn sessions(&self) -> Result<Vec<MachineSession>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("sessions");
        Ok(self
            .lock()
            .as_ref()
            .map_err(Clone::clone)?
            .sessions
            .values()
            .cloned()
            .collect())
    }
    pub fn session_revision(&self) -> Result<crate::scoped_contracts::Epoch, String> {
        Ok(crate::scoped_contracts::Epoch(
            self.lock().as_ref().map_err(Clone::clone)?.session_revision,
        ))
    }
    /// Includes unacknowledged spawns, fencing mirror admission before metadata publication.
    pub fn owns_session(&self, id: &str) -> bool {
        let state = self.lock();
        let Ok(store) = state.as_ref() else {
            return true;
        };
        store.sessions.contains_key(id)
            || store.records.values().any(|record| {
                record.kind == "createSession"
                    && serde_json::from_str::<super::machine_protocol::RemoteTerminalTarget>(
                        &record.resource,
                    )
                    .is_ok_and(|target| target.session_id == id)
            })
    }
    /// Ownership and the original create receipt share one durable replacement.
    pub fn commit_spawn(
        &self,
        device: &str,
        request: &str,
        session: MachineSession,
    ) -> Result<(), String> {
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let mut candidate = state.as_ref().map_err(Clone::clone)?.clone();
        let record = candidate
            .records
            .get_mut(&key(device, request))
            .ok_or("OPERATION_NOT_FOUND")?;
        if record.kind != "createSession"
            || record.resource != serde_json::to_string(&session.session.target).expect("target")
            || !matches!(
                record.operation,
                Operation::Pending { .. } | Operation::OutcomeUnknown { .. }
            )
        {
            return Err("REQUEST_CONFLICT".into());
        }
        record.status = 201;
        record.completed_at = Some(now());
        record.outcome_summary = Some("session".into());
        record.operation = Operation::Completed {
            request_id: request.into(),
            outcome: Box::new(OperationOutcome::Session {
                session: session.session.clone(),
            }),
        };
        candidate
            .sessions
            .insert(session.session.target.session_id.clone(), session);
        candidate.session_revision = candidate
            .session_revision
            .checked_add(1)
            .ok_or("CAPACITY_EXCEEDED")?;
        self.persist(&mut state, candidate)
    }
    pub fn session(&self, id: &str) -> Result<Option<MachineSession>, String> {
        Ok(self
            .lock()
            .as_ref()
            .map_err(Clone::clone)?
            .sessions
            .get(id)
            .cloned())
    }
    /// The persisted agent stamps of every session that has them, by session id.
    pub fn agent_stamps(
        &self,
    ) -> Result<BTreeMap<String, crate::agent_control::events::SessionStamps>, String> {
        let state = self.lock();
        let store = state.as_ref().map_err(Clone::clone)?;
        let mut stamps: BTreeMap<_, _> = store
            .sessions
            .iter()
            .filter_map(|(id, session)| Some((id.clone(), session.agent_stamps.clone()?)))
            .collect();
        stamps.extend(store.agent_stamps.clone());
        Ok(stamps)
    }
    /// Stores the newest stamps of each named session in one write. A session this journal does
    /// not own (including a desktop pane) is included; it changes nothing else, so no
    /// session revision moves and no machine event is owed.
    #[cfg(any(test, feature = "test-support"))]
    pub fn record_agent_stamps(
        &self,
        stamps: &BTreeMap<String, crate::agent_control::events::SessionStamps>,
    ) -> Result<(), String> {
        self.record_journal(JournalBatch {
            stamps: stamps.clone(),
            observations: Vec::new(),
            removed: Default::default(),
        })
    }

    /// The durable observation tail a previous run persisted, if any.
    pub fn observation_history(&self) -> Result<ObservationHistory, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("observation_history");
        Ok(self
            .lock()
            .as_ref()
            .map_err(Clone::clone)?
            .observation_history
            .clone())
    }

    /// Applies one batch from the observation writer: the newest stamps per session and the
    /// observations to append, oldest first. One writer applies both, so the journal stays the
    /// single store of record; a second writer would need a precedence rule nobody has.
    ///
    /// Stamps and the observation tail include desktop panes: `replay` serves every
    /// session the observer watches, and a desktop pane's readings are exactly what a waiting
    /// supervisor replays.
    ///
    /// Neither write moves `session_revision` or emits a machine event: an observation is not a
    /// session metadata change.
    pub fn record_journal(&self, batch: JournalBatch) -> Result<(), String> {
        let JournalBatch {
            stamps,
            observations,
            removed,
        } = batch;
        if stamps.is_empty() && observations.is_empty() && removed.is_empty() {
            return Ok(());
        }
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let current = state.store.as_ref().map_err(Clone::clone)?;
        let stamps_differ = stamps
            .iter()
            .any(|(id, stamps)| current.agent_stamps.get(id) != Some(stamps));
        if !stamps_differ && observations.is_empty() && removed.is_empty() {
            return Ok(());
        }
        let mut candidate = current.clone();
        let mut changed = false;
        for id in &removed {
            changed |= candidate.agent_stamps.remove(id).is_some();
            if let Some(session) = candidate.sessions.get_mut(id) {
                changed |= session.agent_stamps.take().is_some();
            }
            let before = candidate.observation_history.retained.len();
            candidate
                .observation_history
                .retained
                .retain(|row| &row.observation.session_id != id);
            changed |= before != candidate.observation_history.retained.len();
        }
        for (id, stamps) in &stamps {
            if candidate.agent_stamps.get(id) != Some(stamps) {
                candidate.agent_stamps.insert(id.clone(), stamps.clone());
                changed = true;
            }
            if let Some(session) = candidate.sessions.get_mut(id) {
                session.agent_stamps = Some(stamps.clone());
            }
        }
        for (instance, observation) in &observations {
            changed |= candidate.observation_history.push(
                instance,
                observation,
                crate::agent_control::events::AGENT_EVENT_RETAIN,
            );
        }
        if !changed {
            return Ok(());
        }
        self.persist(&mut state, candidate)
    }

    /// Drops the durable observation tail, keeping the per-session stamps. Used by the durability
    /// test to prove the replay assertion depends on these rows; no production path deletes
    /// history, because a run that cannot resume it must not destroy it either.
    /// Returns whether any row was removed.
    #[cfg(any(test, feature = "test-support"))]
    pub fn clear_observation_history(&self) -> Result<bool, String> {
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let mut candidate = state.as_ref().map_err(Clone::clone)?.clone();
        if candidate.observation_history.is_empty() {
            return Ok(false);
        }
        candidate.observation_history = ObservationHistory::default();
        self.persist(&mut state, candidate)?;
        Ok(true)
    }
    /// One screen read against the pending-input table: the card this read found is opened (or its
    /// revision refreshed), and every other open card of the same pane is settled as `gone`.
    ///
    /// One write for the whole read, so a poll cannot leave the pane half reconciled. A read that
    /// changes nothing writes nothing.
    pub fn reconcile_pending_inputs(
        &self,
        session_id: &str,
        found: Option<crate::agent_control::pending_input::NewPendingInput>,
        now: u64,
    ) -> Result<Option<crate::agent_control::pending_input::PendingInput>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("reconcile_pending_inputs");
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let before = state.as_ref().map_err(Clone::clone)?.clone();
        let mut candidate = before.clone();
        // The key this pane's found card will occupy, which is the bare public id when this pane
        // already owns a row written before the pane-scoped identity existed.
        let found_key = found
            .as_ref()
            .map(|input| pending_slot(&candidate, &input.prompt_id, session_id).0);
        // Every other open card of this pane left the screen: the read that found a different card
        // (or no card at all) is the evidence, and leaving the row open would offer a phantom card.
        for (id, input) in candidate.pending_inputs.iter_mut() {
            if Some(id.as_str()) == found_key.as_deref() {
                continue;
            }
            if input.session_id != session_id || input.resolution.is_some() {
                continue;
            }
            if input.is_in_crash_window()
                || input
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.outcome.as_deref() == Some("outcomeUnknown"))
            {
                continue;
            }
            input.resolution = Some(
                crate::agent_control::pending_input::PendingInputResolution {
                    at: now,
                    outcome: "gone".into(),
                    receipt: None,
                },
            );
        }
        let recorded = match found {
            Some(request) => {
                let (slot, current) = pending_slot(&candidate, &request.prompt_id, session_id);
                let record = crate::agent_control::pending_input::adopt(current, request, now)?;
                candidate.pending_inputs.insert(slot, record.clone());
                Some(record)
            }
            None => None,
        };
        if candidate.pending_inputs == before.pending_inputs {
            return Ok(recorded);
        }
        prune_resolved_pending_inputs(&mut candidate.pending_inputs, now);
        self.persist(&mut state, candidate)?;
        Ok(recorded)
    }
    /// The row for `prompt_id` when the table holds exactly one for it, answered or still open.
    ///
    /// A public id is a content hash, so two panes can hold a row for the same one. This read
    /// answers only what is unambiguous: a caller that knows its pane asks
    /// [`Self::pending_input_for_session`] instead.
    pub fn pending_input(
        &self,
        prompt_id: &str,
    ) -> Result<Option<crate::agent_control::pending_input::PendingInput>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("pending_input");
        let state = self.lock();
        let store = state.as_ref().map_err(Clone::clone)?;
        // Counted over the rows, not over one physical key: a legacy bare-key row and a pane-scoped
        // row for the same public id are two candidates, and answering with either would hand one
        // pane the other's card.
        Ok(pending_unique_slot(store, prompt_id).map(|(_, row)| row))
    }
    /// This pane's row for `prompt_id`: the only read a caller that knows its own pane may use.
    pub fn pending_input_for_session(
        &self,
        prompt_id: &str,
        session_id: &str,
    ) -> Result<PendingInputEntry, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("pending_input_for_session");
        let state = self.lock();
        let store = state.as_ref().map_err(Clone::clone)?;
        Ok(match pending_slot(store, prompt_id, session_id).1 {
            Some(row) => PendingInputEntry::Owned(Box::new(row)),
            None if another_pane_holds(store, prompt_id, session_id) => {
                PendingInputEntry::Elsewhere
            }
            None => PendingInputEntry::Absent,
        })
    }
    /// Every pending input still open, oldest first: what a restarted daemon owes.
    pub fn open_pending_inputs(
        &self,
    ) -> Result<Vec<crate::agent_control::pending_input::PendingInput>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("open_pending_inputs");
        let state = self.lock();
        let mut open: Vec<_> = state
            .as_ref()
            .map_err(Clone::clone)?
            .pending_inputs
            .values()
            .filter(|input| input.is_open())
            .cloned()
            .collect();
        open.sort_by_key(|input| (input.opened_at, input.prompt_id.clone()));
        Ok(open)
    }
    /// Read one pending input and rebuild it with `edit`, persisting only when `edit` reports a
    /// change. Read-modify-write under the same lock and file lock the rest of the journal uses,
    /// so two callers cannot interleave a claim and a receipt for the same `prompt_id`.
    ///
    /// The edit runs on a clone: a closure that refuses (invalid transition, nothing to retry)
    /// leaves the file and the in-memory store untouched.
    ///
    /// This is the pane-less form: it acts only when the public id names exactly one row, and it
    /// writes that row back under the key it already occupies, so a legacy bare-key row keeps
    /// serving `open`'s low-level conflict contract. A caller that knows its pane uses
    /// [`Self::update_pending_input_for_session`].
    pub fn update_pending_input<T>(
        &self,
        prompt_id: &str,
        edit: impl FnOnce(
            Option<crate::agent_control::pending_input::PendingInput>,
        ) -> (
            Option<crate::agent_control::pending_input::PendingInput>,
            bool,
            T,
        ),
    ) -> Result<T, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("update_pending_input");
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let before = state.as_ref().map_err(Clone::clone)?.clone();
        let unique = pending_unique_slot(&before, prompt_id);
        let (next, changed, result) = edit(unique.clone().map(|(_, row)| row));
        if !changed {
            return Ok(result);
        }
        // Several rows carry this public id, so only the caller's pane can say which one it means.
        // A pane-less write would either mint a row beside the ones already there or delete the row
        // sitting at the bare key, which is another pane's legacy card.
        if unique.is_none()
            && before
                .pending_inputs
                .values()
                .any(|row| row.prompt_id == prompt_id)
        {
            return Err("PROMPT_CONFLICT".into());
        }
        let slot = unique.map_or_else(|| prompt_id.to_string(), |(slot, _)| slot);
        let mut candidate = before;
        match next {
            Some(record) => {
                candidate.pending_inputs.insert(slot, record);
            }
            None => {
                candidate.pending_inputs.remove(&slot);
            }
        }
        self.retain_recent(&mut candidate);
        self.persist(&mut state, candidate)?;
        Ok(result)
    }
    /// [`Self::update_pending_input`] for one pane.
    ///
    /// The edit sees what this pane has - [`PendingInputEntry::Owned`],
    /// [`PendingInputEntry::Absent`] or [`PendingInputEntry::Elsewhere`] - and its row is written
    /// back to the slot this pane resolved: a pane-scoped key, or the legacy bare key that already
    /// recorded this pane. Another pane's row is therefore never written, and a caller that must
    /// not mint a row answers `None`.
    pub fn update_pending_input_for_session<T>(
        &self,
        prompt_id: &str,
        session_id: &str,
        edit: impl FnOnce(
            PendingInputEntry,
        ) -> (
            Option<crate::agent_control::pending_input::PendingInput>,
            bool,
            T,
        ),
    ) -> Result<T, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("update_pending_input_for_session");
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let current = state.as_ref().map_err(Clone::clone)?.clone();
        let (slot, own) = pending_slot(&current, prompt_id, session_id);
        let entry = match own {
            Some(row) => PendingInputEntry::Owned(Box::new(row)),
            None if another_pane_holds(&current, prompt_id, session_id) => {
                PendingInputEntry::Elsewhere
            }
            None => PendingInputEntry::Absent,
        };
        let (next, changed, result) = edit(entry);
        if !changed {
            return Ok(result);
        }
        let mut candidate = current;
        match next {
            Some(record) => {
                candidate.pending_inputs.insert(slot, record);
            }
            None => {
                candidate.pending_inputs.remove(&slot);
            }
        }
        self.retain_recent(&mut candidate);
        self.persist(&mut state, candidate)?;
        Ok(result)
    }
    fn retain_recent(&self, candidate: &mut Store) {
        prune_resolved_pending_inputs(&mut candidate.pending_inputs, now());
    }
    pub fn save_session(&self, session: MachineSession) -> Result<(), String> {
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let mut candidate = state.as_ref().map_err(Clone::clone)?.clone();
        let mut merged = session;
        if let Some(current) = candidate.sessions.get(&merged.session.target.session_id) {
            if current.session.target != merged.session.target {
                return Err("STALE_EPOCH".into());
            }
            // Stamps are the observer's, never the caller's snapshot of the session.
            merged.agent_stamps = current.agent_stamps.clone();
            merged.session.title = current.session.title.clone();
            merged.session.cwd = current.session.cwd.clone();
            merged.session.agent_type = current.session.agent_type.clone();
            merged.session.provider_session = current.session.provider_session.clone();
        }
        candidate
            .sessions
            .insert(merged.session.target.session_id.clone(), merged);
        candidate.session_revision = candidate
            .session_revision
            .checked_add(1)
            .ok_or("CAPACITY_EXCEEDED")?;
        self.persist(&mut state, candidate)
    }
    /// Commit only owner-derived metadata, fenced against exit and owner replacement.
    pub fn update_session_metadata(
        &self,
        session: &super::machine_protocol::Session,
    ) -> Result<
        Option<(
            super::machine_protocol::Session,
            crate::scoped_contracts::Epoch,
        )>,
        String,
    > {
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let mut candidate = state.as_ref().map_err(Clone::clone)?.clone();
        let current = candidate
            .sessions
            .get_mut(&session.target.session_id)
            .ok_or("SESSION_NOT_FOUND")?;
        if current.session.target != session.target {
            return Err("STALE_EPOCH".into());
        }
        if current.exit.is_some() || !current.session.running {
            return Err("SESSION_EXPIRED".into());
        }
        if current.session.cwd == session.cwd
            && current.session.title == session.title
            && current.session.agent_type == session.agent_type
            && current.session.provider_session == session.provider_session
        {
            return Ok(None);
        }
        current.session.cwd = session.cwd.clone();
        current.session.title = session.title.clone();
        current.session.agent_type = session.agent_type.clone();
        current.session.provider_session = session.provider_session.clone();
        let updated = current.session.clone();
        candidate.session_revision = candidate
            .session_revision
            .checked_add(1)
            .ok_or("CAPACITY_EXCEEDED")?;
        let revision = crate::scoped_contracts::Epoch(candidate.session_revision);
        self.persist(&mut state, candidate)?;
        Ok(Some((updated, revision)))
    }
    /// Preserve ambiguity without allowing a same-process retry to repeat Git.
    pub fn mark_unknown(&self, device: &str, request: &str) -> Result<(), String> {
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let mut candidate = state.as_ref().map_err(Clone::clone)?.clone();
        let record = candidate
            .records
            .get_mut(&key(device, request))
            .ok_or("OPERATION_NOT_FOUND")?;
        record.status = 409;
        record.operation = Operation::OutcomeUnknown {
            request_id: request.into(),
        };
        self.persist(&mut state, candidate)
    }
    pub fn complete(
        &self,
        device_id: &str,
        request_id: &str,
        status: u16,
        outcome: OperationOutcome,
    ) -> Result<Record, String> {
        let mut state = self.lock();
        let _file_lock = self.refresh_locked(&mut state)?;
        let mut s = state.as_ref().map_err(Clone::clone)?.clone();
        let r = s
            .records
            .get_mut(&key(device_id, request_id))
            .ok_or("OPERATION_NOT_FOUND")?;
        if !matches!(
            r.operation,
            Operation::Pending { .. } | Operation::OutcomeUnknown { .. }
        ) {
            return Err("REQUEST_CONFLICT".into());
        }
        r.status = status;
        r.completed_at = Some(now());
        r.outcome_summary = Some(match &outcome {
            OperationOutcome::Error { error } => error.code.clone(),
            OperationOutcome::NoContent => "noContent".into(),
            OperationOutcome::Project { .. } => "project".into(),
            OperationOutcome::Worktree { .. } => "worktree".into(),
            OperationOutcome::Session { .. } => "session".into(),
        });
        r.operation = Operation::Completed {
            request_id: request_id.into(),
            outcome: Box::new(outcome),
        };
        let result = r.clone();
        self.persist(&mut state, s)?;
        Ok(result)
    }
}

impl ferryx_agent_control::pending_input::PendingInputJournal for MachineOperationJournal {
    fn reconcile_pending_inputs(
        &self,
        session_id: &str,
        found: Option<crate::agent_control::pending_input::NewPendingInput>,
        now: u64,
    ) -> Result<Option<crate::agent_control::pending_input::PendingInput>, String> {
        MachineOperationJournal::reconcile_pending_inputs(self, session_id, found, now)
    }

    fn pending_input(
        &self,
        prompt_id: &str,
    ) -> Result<Option<crate::agent_control::pending_input::PendingInput>, String> {
        MachineOperationJournal::pending_input(self, prompt_id)
    }

    fn pending_input_for_session(
        &self,
        prompt_id: &str,
        session_id: &str,
    ) -> Result<PendingInputEntry, String> {
        MachineOperationJournal::pending_input_for_session(self, prompt_id, session_id)
    }

    fn open_pending_inputs(
        &self,
    ) -> Result<Vec<crate::agent_control::pending_input::PendingInput>, String> {
        MachineOperationJournal::open_pending_inputs(self)
    }

    fn update_pending_input<T>(
        &self,
        prompt_id: &str,
        edit: impl FnOnce(
            Option<crate::agent_control::pending_input::PendingInput>,
        ) -> (
            Option<crate::agent_control::pending_input::PendingInput>,
            bool,
            T,
        ),
    ) -> Result<T, String> {
        MachineOperationJournal::update_pending_input(self, prompt_id, edit)
    }

    fn update_pending_input_for_session<T>(
        &self,
        prompt_id: &str,
        session_id: &str,
        edit: impl FnOnce(
            PendingInputEntry,
        ) -> (
            Option<crate::agent_control::pending_input::PendingInput>,
            bool,
            T,
        ),
    ) -> Result<T, String> {
        MachineOperationJournal::update_pending_input_for_session(self, prompt_id, session_id, edit)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl MachineOperationJournal {
    fn probe(&self, phase: &str) {
        let probe = self.probe.read().clone();
        if let Some(probe) = probe {
            probe(phase);
        }
    }
}

#[cfg(test)]
mod companion_tests {
    use super::super::companion_state::{CompanionStateStore, PendingSendRecord, RETENTION_MS};
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Step55Record {
        device_id: String,
        request_id: String,
        kind: String,
        digest: String,
        resource: String,
        created_at: u64,
        completed_at: Option<u64>,
        status: u16,
        operation: Operation,
        #[serde(default)]
        outcome_summary: Option<String>,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Step55Store {
        version: u32,
        records: BTreeMap<String, Step55Record>,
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
        agent_stamps: BTreeMap<String, crate::agent_control::events::SessionStamps>,
    }

    const REQUEST: &str = "00000000-0000-4000-8000-000000000001";
    const PRE_56: &str = r#"{
        "version":1,"records":{
            "[\"device\",\"00000000-0000-4000-8000-000000000001\"]":{
                "deviceId":"device","requestId":"00000000-0000-4000-8000-000000000001",
                "kind":"settleSession","digest":"digest","resource":"session",
                "createdAt":1,"completedAt":null,"status":202,
                "operation":{"state":"pending","requestId":"00000000-0000-4000-8000-000000000001"}
            }
        },"sessions":{},"session_revision":7,"schema":55,"pending_inputs":{},"agent_stamps":{}
    }"#;

    fn fixture(
        kind: &str,
    ) -> (
        tempfile::TempDir,
        MachineOperationJournal,
        CompanionStateStore,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-operations.v1.json");
        std::fs::write(&path, PRE_56.replace("settleSession", kind)).unwrap();
        let journal = MachineOperationJournal::open(path);
        let companion =
            CompanionStateStore::open(dir.path().join("team-machine-state.v1.json")).unwrap();
        (dir, journal, companion)
    }

    fn queued(companion: &CompanionStateStore, started: Option<u64>) {
        companion
            .update(1000, |state| {
                state.pending_sends.insert(
                    key("device", REQUEST),
                    PendingSendRecord {
                        device_id: "device".into(),
                        request_id: REQUEST.into(),
                        digest: "digest".into(),
                        awaiting_dispatch: true,
                        dispatch_started_at_ms: started,
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn populated_upgrade_downgrade_legacy_write_reupgrade_preserves_companion() {
        // Given a literal strict step-55 journal and every populated companion map.
        let (dir, journal, companion) = fixture("settleSession");
        companion
            .update(1000, |state| {
                *state = super::super::companion_state::tests::populated();
                Ok(())
            })
            .unwrap();
        journal.reconcile_with_companion(&companion, 1000).unwrap();
        journal
            .complete("device", REQUEST, 204, OperationOutcome::NoContent)
            .unwrap();
        let path = dir.path().join("machine-operations.v1.json");
        let bytes = std::fs::read(&path).unwrap();
        let mut legacy: Step55Store = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(legacy.schema, 55);
        legacy.session_revision = 8;
        legacy
            .records
            .get_mut(&key("device", REQUEST))
            .unwrap()
            .outcome_summary = Some("legacy".into());
        let before = companion.snapshot().unwrap();
        // When an older daemon persists its baseline view and the new daemon reconciles again.
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let reopened = MachineOperationJournal::open(path.clone());
        let report = reopened.reconcile_with_companion(&companion, 1000).unwrap();
        // Then all new-only records survive, except the replay work the legacy receipt completed.
        let mut expected = before;
        expected.reconcile_epoch += 1;
        expected.replay_queue.clear();
        assert_eq!(companion.snapshot().unwrap(), expected);
        assert_eq!(report.journal_revision, 8);
        assert!(report.requeued.is_empty());
        assert_eq!(
            reopened
                .reconcile("device", REQUEST)
                .unwrap()
                .unwrap()
                .outcome_summary
                .as_deref(),
            Some("legacy")
        );
        let _: Step55Store = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    }

    #[test]
    fn pure_state_mutation_requeues_with_current_journal_revision() {
        // Given a pending state-only mutation in a pre-56 journal.
        let (_dir, journal, companion) = fixture("settleSession");
        // When startup reconciles it.
        let report = journal.reconcile_with_companion(&companion, 1000).unwrap();
        // Then it alone is requeued, bound to the current baseline revision and digest.
        let slot = key("device", REQUEST);
        assert_eq!(report.requeued, vec![slot.clone()]);
        let state = companion.snapshot().unwrap();
        assert_eq!(state.replay_queue[&slot].journal_revision, 7);
        assert_eq!(state.replay_queue[&slot].digest, "digest");
        assert!(matches!(
            journal
                .reconcile("device", REQUEST)
                .unwrap()
                .unwrap()
                .operation,
            Operation::Pending { .. }
        ));
    }

    #[test]
    fn queued_intent_is_exposed_for_reauthorization_only() {
        // Given an intent which has never started dispatch.
        let (_dir, journal, companion) = fixture("queueSend");
        queued(&companion, None);
        // When startup reconciles it.
        let report = journal.reconcile_with_companion(&companion, 1000).unwrap();
        // Then it is available for pickup separately from replay-safe mutations.
        assert_eq!(report.awaiting_dispatch, vec![key("device", REQUEST)]);
        assert!(report.requeued.is_empty());
        assert!(companion.snapshot().unwrap().replay_queue.is_empty());
        assert!(matches!(
            journal
                .reconcile("device", REQUEST)
                .unwrap()
                .unwrap()
                .operation,
            Operation::Pending { .. }
        ));
    }

    #[test]
    fn legacy_completion_settles_queued_companion_receipt() {
        let (dir, journal, companion) = fixture("queueSend");
        queued(&companion, Some(999));
        let path = dir.path().join("machine-operations.v1.json");
        let mut legacy: Step55Store =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let receipt = legacy.records.get_mut(&key("device", REQUEST)).unwrap();
        receipt.completed_at = Some(2);
        receipt.operation = Operation::Completed {
            request_id: REQUEST.into(),
            outcome: Box::new(OperationOutcome::NoContent),
        };
        legacy.session_revision = 9;
        std::fs::write(path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let report = journal.reconcile_with_companion(&companion, 2000).unwrap();
        let snapshot = companion.snapshot().unwrap();
        let send = &snapshot.pending_sends[&key("device", REQUEST)];
        assert_eq!(send.completed_at_ms, Some(2000));
        assert_eq!(send.revision, 9);
        assert!(!send.awaiting_dispatch);
        assert!(!send.outcome_unknown);
        assert!(report.awaiting_dispatch.is_empty());
    }

    #[test]
    fn dispatched_intent_never_requeued() {
        // Given a queue row whose durable dispatch marker was committed before a crash.
        let (dir, journal, companion) = fixture("queueSend");
        queued(&companion, Some(999));
        // When startup reconciles it, including on a second restart.
        let report = journal.reconcile_with_companion(&companion, 1000).unwrap();
        let reopened = MachineOperationJournal::open(dir.path().join("machine-operations.v1.json"));
        let again = reopened.reconcile_with_companion(&companion, 1001).unwrap();
        // Then it remains terminal unknown in both files and can never be picked up.
        assert!(report.requeued.is_empty());
        assert!(report.awaiting_dispatch.is_empty());
        assert_eq!(again.outcome_unknown, vec![key("device", REQUEST)]);
        assert!(again.awaiting_dispatch.is_empty());
        let state = companion.snapshot().unwrap();
        let send = &state.pending_sends[&key("device", REQUEST)];
        assert!(send.outcome_unknown);
        assert!(!send.awaiting_dispatch);
        assert!(state.replay_queue.is_empty());
        assert!(matches!(
            reopened
                .reconcile("device", REQUEST)
                .unwrap()
                .unwrap()
                .operation,
            Operation::OutcomeUnknown { .. }
        ));
    }

    #[test]
    fn unsafe_and_unrecognized_kinds_reload_as_unknown() {
        for kind in [
            "sendInput",
            "answerInput",
            "createSession",
            "gitCommit",
            "futureKind",
        ] {
            // Given a pending dispatched input or external effect, including an unknown kind.
            let (_dir, journal, companion) = fixture(kind);
            // When startup reads and reconciles it.
            let record = journal.reconcile("device", REQUEST).unwrap().unwrap();
            let report = journal.reconcile_with_companion(&companion, 1000).unwrap();
            // Then none is eligible for automatic replay or queued pickup.
            assert!(
                matches!(record.operation, Operation::OutcomeUnknown { .. }),
                "{kind}"
            );
            assert_eq!(report.outcome_unknown, vec![key("device", REQUEST)]);
            assert!(report.requeued.is_empty());
            assert!(report.awaiting_dispatch.is_empty());
        }
    }

    #[test]
    fn completed_operations_expire_but_unknown_operations_survive() {
        // Given one completed receipt and one unresolved external side effect.
        let (_dir, journal, companion) = fixture("createSession");
        let completed = "00000000-0000-4000-8000-000000000002";
        journal
            .begin("device", completed, "settleSession", "digest", "session")
            .unwrap();
        journal
            .complete("device", completed, 204, OperationOutcome::NoContent)
            .unwrap();
        let completed_ms = journal
            .reconcile("device", completed)
            .unwrap()
            .unwrap()
            .completed_at
            .unwrap()
            * 1000;
        // When retention runs more than seven days after completion.
        journal
            .reconcile_with_companion(&companion, completed_ms + RETENTION_MS + 1)
            .unwrap();
        // Then only the completed receipt expires and stale request IDs are fenced out.
        assert!(matches!(
            journal
                .reconcile("device", completed)
                .unwrap()
                .unwrap()
                .operation,
            Operation::ResultExpired { .. }
        ));
        assert!(matches!(
            journal
                .reconcile("device", REQUEST)
                .unwrap()
                .unwrap()
                .operation,
            Operation::OutcomeUnknown { .. }
        ));
        assert_eq!(
            companion.check_request_id_freshness(completed, completed_ms),
            Err("REQUEST_ID_EXPIRED".into())
        );
    }

    #[test]
    fn missing_or_mismatched_intent_never_authorizes_dispatch() {
        for mismatch in [false, true] {
            // Given no companion intent, or an intent with a different payload digest.
            let (_dir, journal, companion) = fixture("queueSend");
            if mismatch {
                queued(&companion, None);
                companion
                    .update(1000, |state| {
                        state
                            .pending_sends
                            .get_mut(&key("device", REQUEST))
                            .unwrap()
                            .digest = "other".into();
                        Ok(())
                    })
                    .unwrap();
            }
            // When reconciliation attempts recovery.
            let report = journal.reconcile_with_companion(&companion, 1000).unwrap();
            // Then the receipt is terminal unknown, never a fabricated dispatchable intent.
            assert_eq!(report.outcome_unknown, vec![key("device", REQUEST)]);
            assert!(report.awaiting_dispatch.is_empty());
            assert!(report.requeued.is_empty());
        }
    }
}

#[cfg(test)]
mod agent_stamp_tests {
    use super::*;
    use crate::agent_control::{events::SessionStamps, AgentControlState};
    use crate::scoped_contracts::Epoch;

    fn stamps(revision: &str, since: i64, changed: i64) -> SessionStamps {
        SessionStamps {
            state: AgentControlState::Working,
            screen_revision: Some(revision.into()),
            state_since_ms: Some(since),
            screen_changed_at_ms: Some(changed),
            read: None,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
        }
    }

    fn machine_session(id: &str) -> MachineSession {
        MachineSession {
            creator_device: "device".into(),
            session: super::super::machine_protocol::Session {
                title: None,
                agent_type: None,
                target: super::super::machine_protocol::RemoteTerminalTarget {
                    machine_id: "machine".into(),
                    daemon_epoch: Epoch(1),
                    session_id: id.into(),
                },
                workspace_id: "ws".into(),
                worktree: None,
                cwd: "/work".into(),
                cols: 80,
                rows: 24,
                running: true,
                provider_session: None,
                start_sequence: Epoch(0),
                end_sequence: Epoch(0),
                pid: None,
                thread_title: None,
                foreground: None,
                launch_provider_session: None,
                role_pane: None,
                continuity: None,
            },
            exit: None,
            agent_stamps: None,
        }
    }

    fn journal_with(dir: &tempfile::TempDir, ids: &[&str]) -> MachineOperationJournal {
        let journal = MachineOperationJournal::open(dir.path().join("machine-operations.v1.json"));
        for id in ids {
            journal.save_session(machine_session(id)).unwrap();
        }
        journal
    }

    /// A failed write (a full disk, an I/O error) must not leave the journal unavailable for the
    /// rest of the daemon's life: reads keep answering from the file while writes fail, and the
    /// first write after the failure clears succeeds without a daemon restart.
    #[test]
    fn a_failed_write_does_not_leave_the_journal_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-operations.v1.json");
        let journal = journal_with(&dir, &["s1"]);
        let revision = journal.session_revision().unwrap().0;
        // Occupy the staging file `write_private_json` writes first, so the next persist fails
        // with an I/O error the way it does on a full disk.
        let staging = path.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::create_dir(&staging).unwrap();
        assert_eq!(
            journal.save_session(machine_session("s2")).unwrap_err(),
            "MACHINE_SERVICE_UNAVAILABLE"
        );
        // Inventory snapshots and the paired-terminal capability check read these while the
        // disk is still full; they answer from the last committed file.
        assert_eq!(journal.session_revision().unwrap().0, revision);
        let ids: Vec<String> = journal
            .sessions()
            .unwrap()
            .into_iter()
            .map(|s| s.session.target.session_id)
            .collect();
        assert_eq!(ids, ["s1"]);

        std::fs::remove_dir(&staging).unwrap();
        journal.save_session(machine_session("s2")).unwrap();
        assert!(journal.session_revision().unwrap().0 > revision);
        assert_eq!(journal.sessions().unwrap().len(), 2);
        let reopened = MachineOperationJournal::open(path);
        assert_eq!(
            reopened.sessions().unwrap().len(),
            2,
            "the write reached the file"
        );
    }

    #[test]
    fn stamps_round_trip_through_the_file_and_a_reopened_journal() {
        let dir = tempfile::tempdir().unwrap();
        let journal = journal_with(&dir, &["s1", "s2"]);
        assert!(
            journal.agent_stamps().unwrap().is_empty(),
            "nothing is persisted before a reading"
        );
        let batch = BTreeMap::from([("s1".to_string(), stamps("r1", 100, 200))]);
        journal.record_agent_stamps(&batch).unwrap();

        let reopened = MachineOperationJournal::open(dir.path().join("machine-operations.v1.json"));
        let loaded = reopened.agent_stamps().unwrap();
        assert_eq!(
            loaded.len(),
            1,
            "only a session with stamps appears: {loaded:?}"
        );
        assert_eq!(loaded["s1"], stamps("r1", 100, 200));
    }

    #[test]
    fn desktop_pane_ack_survives_the_journal_and_seeded_restart() {
        let dir = tempfile::tempdir().unwrap();
        let journal = journal_with(&dir, &["s1"]);
        let revision = journal.session_revision().unwrap();
        let mut saved = stamps("r", 1, 2);
        saved.state = AgentControlState::Idle;
        saved.completed_at_ms = Some(3);
        saved.last_seen_at_ms = Some(4);
        saved.read = Some(crate::agent_control::events::ReadMark {
            episode: Some("done:3".into()),
            read: true,
            completed_at_ms: Some(3),
            last_seen_at_ms: Some(4),
            lease_expires_at_ms: None,
        });
        let batch = BTreeMap::from([("desktop-pane".to_string(), saved.clone())]);
        journal.record_agent_stamps(&batch).unwrap();
        let reopened = MachineOperationJournal::open(dir.path().join("machine-operations.v1.json"));
        assert_eq!(reopened.agent_stamps().unwrap()["desktop-pane"], saved);
        assert!(reopened.session("desktop-pane").unwrap().is_none());
        let bus = crate::agent_control::events::AgentEventBus::new(8);
        bus.seed_stamps(reopened.agent_stamps().unwrap());
        assert_eq!(bus.episode_id("desktop-pane").as_deref(), Some("done:3"));
        assert_eq!(bus.completed_at_ms("desktop-pane"), Some(3));
        assert_eq!(bus.last_seen_at_ms("desktop-pane"), Some(4));
        assert!(bus.read_state("desktop-pane"));
        assert_eq!(
            journal.session_revision().unwrap(),
            revision,
            "stamps never move the session revision"
        );
    }

    #[test]
    fn saving_a_session_snapshot_keeps_the_observers_stamps() {
        let dir = tempfile::tempdir().unwrap();
        let journal = journal_with(&dir, &["s1"]);
        journal
            .record_agent_stamps(&BTreeMap::from([(
                "s1".to_string(),
                stamps("r1", 100, 200),
            )]))
            .unwrap();
        // A later save carries the caller's snapshot of the session, which has no stamps.
        journal.save_session(machine_session("s1")).unwrap();
        assert_eq!(
            journal.agent_stamps().unwrap()["s1"],
            stamps("r1", 100, 200)
        );
    }

    #[test]
    fn a_journal_written_before_stamps_existed_loads_with_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-operations.v1.json");
        let journal = journal_with(&dir, &["s1"]);
        drop(journal);
        // The file as an older build wrote it: the same session record without the field.
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            value["sessions"]["s1"].get("agentStamps").is_none(),
            "no stamps are written until there are some"
        );
        value["sessions"]["s1"]
            .as_object_mut()
            .unwrap()
            .remove("agentStamps");
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();

        let legacy = MachineOperationJournal::open(path);
        assert!(
            legacy.session("s1").unwrap().is_some(),
            "the legacy journal loads"
        );
        assert!(legacy.agent_stamps().unwrap().is_empty());
        legacy
            .record_agent_stamps(&BTreeMap::from([("s1".to_string(), stamps("r1", 5, 6))]))
            .unwrap();
        assert_eq!(legacy.agent_stamps().unwrap()["s1"], stamps("r1", 5, 6));
    }

    #[test]
    fn a_persisted_restart_keeps_the_old_times_on_an_unchanged_reading() {
        use crate::agent_control::{
            events::AgentEventBus, events::ObservationDraft, AgentStateSource, AgentTier,
        };
        let dir = tempfile::tempdir().unwrap();
        let journal = journal_with(&dir, &["s1"]);
        journal
            .record_agent_stamps(&BTreeMap::from([(
                "s1".to_string(),
                stamps("rev", 100, 200),
            )]))
            .unwrap();
        drop(journal);

        // A new daemon run: a fresh bus seeded from the reopened journal, a clock far later.
        let reopened = MachineOperationJournal::open(dir.path().join("machine-operations.v1.json"));
        let bus = AgentEventBus::new(8);
        bus.seed_stamps(reopened.agent_stamps().unwrap());
        let reading = |revision: &str| ObservationDraft {
            session_id: "s1".into(),
            state: AgentControlState::Working,
            state_source: AgentStateSource::Provider,
            tier: AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some(revision.into()),
            workspace_id: None,
            outcome: None,
            lease_expires_at_ms: None,
            interrupted: false,
        };
        let unchanged = bus.publish(reading("rev"));
        assert_eq!(unchanged.state_since_ms, Some(100));
        assert_eq!(unchanged.screen_changed_at_ms, Some(200));
        let moved = bus.publish(reading("rev-2"));
        assert_eq!(moved.state_since_ms, Some(100));
        assert!(
            moved.screen_changed_at_ms.is_some_and(|at| at > 200),
            "{moved:?}"
        );
    }

    /// The durability claim of T1, on the real file: publish through the bus with the daemon's
    /// writer attached, drop the bus, reopen the journal, and a same-epoch cursor replays the
    /// same rows. Deleting the durable rows must break that replay, so the test cannot pass on
    /// the pre-existing stamp path.
    #[test]
    fn observations_survive_a_restart_and_replay_for_a_same_epoch_cursor_only() {
        use crate::agent_control::events::{
            AgentEventBus, JournalUpdate, ObservationDraft, AGENT_EVENT_RETAIN,
        };
        use crate::agent_control::{AgentStateSource, AgentTier};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-operations.v1.json");
        let draft = |state: AgentControlState, revision: &str| ObservationDraft {
            session_id: "s1".into(),
            state,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some(revision.into()),
            workspace_id: None,
            outcome: None,
            lease_expires_at_ms: None,
            interrupted: false,
        };

        // One daemon run: a bus whose published rows the journal's writer applies, exactly as
        // `install_agent_stamp_persistence` wires it (one queue, one writer).
        let journal = MachineOperationJournal::open(path.clone());
        let bus = AgentEventBus::new(AGENT_EVENT_RETAIN);
        let (queue, updates) = std::sync::mpsc::channel();
        let sink_queue = std::sync::Mutex::new(queue);
        bus.set_observation_sink(std::sync::Arc::new(move |instance, observation| {
            if let Ok(queue) = sink_queue.lock() {
                let _ = queue.send(JournalUpdate::Observed(
                    instance.to_string(),
                    observation.clone(),
                ));
            }
        }));
        let published = [
            bus.publish(draft(AgentControlState::Working, "rev-1")),
            bus.publish(draft(AgentControlState::Blocked, "rev-2")),
            bus.publish(draft(AgentControlState::Idle, "rev-3")),
        ];
        let epoch = bus.instance().to_string();
        let cursor = published[0].sequence;
        let expected: Vec<_> = published[1..].to_vec();
        match bus.replay(cursor) {
            crate::agent_control::events::AgentReplay::Events { events, .. } => {
                assert_eq!(
                    events, expected,
                    "the running bus is the only same-epoch replayer: adopt_history mints a fresh epoch"
                );
            }
            crate::agent_control::events::AgentReplay::Gap { .. } => {
                panic!("a same-epoch cursor inside the retained tail must replay, not gap")
            }
        }
        // The writer's own batch loop, run to completion by closing the queue.
        bus.clear_stamp_sink();
        let (batch, closed) = crate::agent_control::events::next_journal_batch(
            &updates,
            std::time::Duration::from_millis(1),
        )
        .expect("a batch");
        assert!(closed);
        journal.record_journal(batch).unwrap();
        drop(bus);
        drop(journal);

        let reopened = MachineOperationJournal::open(path.clone());
        let stored = reopened.observation_history().unwrap();
        assert_eq!(
            stored.instance.as_deref(),
            Some(epoch.as_str()),
            "the epoch is durable"
        );
        assert_eq!(
            stored.retained.len(),
            3,
            "every row is durable, not only the newest"
        );
        let restarted = AgentEventBus::new(AGENT_EVENT_RETAIN);
        assert!(
            restarted.adopt_history(stored),
            "the restarted bus adopts the stored history"
        );
        assert_ne!(
            restarted.instance(),
            epoch,
            "the restarted bus has a fresh cursor epoch"
        );
        match restarted.replay_in_instance(cursor, Some(&epoch)) {
            crate::agent_control::events::AgentReplay::Gap { snapshot, .. } => {
                assert_eq!(snapshot, vec![published[2].clone()]);
            }
            crate::agent_control::events::AgentReplay::Events { events, .. } => {
                panic!("a pre-restart cursor must gap, got {events:?}")
            }
        }
        assert_eq!(restarted.snapshot(), vec![published[2].clone()]);

        // A cursor from another epoch is a gap plus that snapshot, never a wrong replay.
        match restarted.replay(published[2].sequence + 1) {
            crate::agent_control::events::AgentReplay::Gap { snapshot, .. } => {
                assert_eq!(snapshot, vec![published[2].clone()]);
            }
            crate::agent_control::events::AgentReplay::Events { events, .. } => {
                panic!("a cross-epoch cursor must gap: {events:?}")
            }
        }

        let restarted_epoch = restarted.instance().to_owned();
        let overflow: Vec<_> = (0..AGENT_EVENT_RETAIN + 2)
            .map(|n| {
                let observation =
                    restarted.publish(draft(AgentControlState::Working, &format!("overflow-{n}")));
                (restarted_epoch.clone(), observation)
            })
            .collect();
        let retained_cursor = overflow[overflow.len() - 2].1.sequence;
        let newest = overflow[overflow.len() - 1].1.clone();
        reopened
            .record_journal(crate::agent_control::events::JournalBatch {
                stamps: BTreeMap::new(),
                observations: overflow,
                removed: Default::default(),
            })
            .unwrap();
        let evicted = MachineOperationJournal::open(path.clone())
            .observation_history()
            .unwrap();
        assert!(
            evicted.evicted_through > cursor,
            "the file records a genuinely evicted head"
        );
        let trimmed = AgentEventBus::new(AGENT_EVENT_RETAIN);
        assert!(trimmed.adopt_history(evicted));
        assert!(
            matches!(
                trimmed.replay(cursor),
                crate::agent_control::events::AgentReplay::Gap { .. }
            ),
            "a cursor behind the evicted head must gap"
        );
        match restarted.replay_in_instance(retained_cursor, Some(&restarted_epoch)) {
            crate::agent_control::events::AgentReplay::Events { events, .. } => {
                assert_eq!(
                    events,
                    vec![newest.clone()],
                    "a retained row replays on the epoch that issued it, eviction notwithstanding"
                );
            }
            crate::agent_control::events::AgentReplay::Gap { .. } => {
                panic!("a retained cursor of its own epoch must not gap while the row is retained")
            }
        }
        match trimmed.replay_in_instance(retained_cursor, Some(&restarted_epoch)) {
            crate::agent_control::events::AgentReplay::Gap { snapshot, .. } => {
                assert_eq!(
                    snapshot, vec![newest],
                    "a reloaded tail survives as the gap snapshot, never as a previous-epoch replay"
                );
            }
            crate::agent_control::events::AgentReplay::Events { events, .. } => {
                panic!(
                    "a previous-epoch cursor must gap even while its row is retained: {events:?}"
                )
            }
        }

        // Clearing the entire history also starts a new epoch, independently of eviction.
        assert!(reopened.clear_observation_history().unwrap());
        let emptied = MachineOperationJournal::open(path);
        let after_delete = emptied.observation_history().unwrap();
        assert!(after_delete.is_empty(), "the rows are gone from the file");
        let no_history = AgentEventBus::new(AGENT_EVENT_RETAIN);
        assert!(
            !no_history.adopt_history(after_delete),
            "nothing left to resume"
        );
        assert_ne!(
            no_history.instance(),
            epoch,
            "without the rows the epoch is a new one"
        );
        match no_history.replay(cursor) {
            crate::agent_control::events::AgentReplay::Gap { .. } => {}
            crate::agent_control::events::AgentReplay::Events { events, .. } => {
                panic!("the replay must fail once the durable rows are deleted, got {events:?}")
            }
        }
    }

    #[test]
    fn unchanged_record_journal_skips_disk_read_parse_and_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-operations.v1.json");
        let journal = journal_with(&dir, &["s1"]);
        let initial = BTreeMap::from([("s1".to_string(), stamps("r1", 100, 200))]);
        journal.record_agent_stamps(&initial).unwrap();

        let phases = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let recorded = std::sync::Arc::clone(&phases);
        *journal.probe.write() = Some(std::sync::Arc::new(move |phase| {
            recorded.lock().push(phase.to_string());
        }));

        // Identical stamps skip both disk read/parse and persist.
        let unchanged = BTreeMap::from([("s1".to_string(), stamps("r1", 100, 200))]);
        journal
            .record_journal(JournalBatch {
                stamps: unchanged,
                observations: Vec::new(),
                removed: Default::default(),
            })
            .unwrap();
        assert!(
            phases.lock().is_empty(),
            "unchanged record_journal must not read or write disk, got: {:?}",
            *phases.lock()
        );

        // External write via a second journal instance changes the file stamp and forces a reload.
        let other = MachineOperationJournal::open(path);
        other.save_session(machine_session("s2")).unwrap();

        let update_s2 = BTreeMap::from([("s2".to_string(), stamps("r3", 500, 600))]);
        journal
            .record_journal(JournalBatch {
                stamps: update_s2,
                observations: Vec::new(),
                removed: Default::default(),
            })
            .unwrap();
        let observed = phases.lock().clone();
        assert!(
            observed.iter().any(|p| p == "refresh_read"),
            "external atomic rename must invalidate cached stamp and reload, got: {observed:?}"
        );
        assert!(
            observed.iter().any(|p| p == "persist"),
            "changed stamp on newly-observed session must persist, got: {observed:?}"
        );
        assert_eq!(
            journal.agent_stamps().unwrap()["s2"],
            stamps("r3", 500, 600)
        );
    }

    #[test]
    fn a_burst_of_stamp_updates_is_one_journal_write_that_keeps_the_last_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-operations.v1.json");
        let journal = journal_with(&dir, &["s1"]);
        let persists = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&persists);
        *journal.probe.write() = Some(std::sync::Arc::new(move |phase| {
            if phase == "persist" {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }));
        let (queue, updates) = std::sync::mpsc::channel();
        for revision in 0..20 {
            queue
                .send(crate::agent_control::events::JournalUpdate::Stamps(
                    "s1".into(),
                    stamps(&format!("r{revision}"), revision, revision),
                ))
                .unwrap();
        }
        // Closing the queue is the writer's shutdown: the pending batch must still be written.
        drop(queue);
        let (batch, closed) = crate::agent_control::events::next_journal_batch(
            &updates,
            std::time::Duration::from_millis(1),
        )
        .expect("the burst is one batch");
        assert!(closed);
        journal.record_journal(batch).unwrap();
        assert!(crate::agent_control::events::next_journal_batch(
            &updates,
            std::time::Duration::from_millis(1)
        )
        .is_none());
        assert_eq!(persists.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(journal);
        let reopened = MachineOperationJournal::open(path);
        assert_eq!(
            reopened.agent_stamps().unwrap()["s1"],
            stamps("r19", 19, 19)
        );
    }
}

#[cfg(test)]
mod pending_input_retention_tests {
    use super::*;

    const NOW: u64 = 10 * 86_400;

    fn row(prompt: &str, resolved_at: Option<u64>) -> PendingInput {
        let mut value = serde_json::json!({
            "promptId": prompt,
            "sessionId": "s1",
            "screenRevision": "rev",
            "openedAt": 1,
        });
        if let Some(at) = resolved_at {
            value["resolution"] = serde_json::json!({ "at": at, "outcome": "gone" });
        }
        serde_json::from_value(value).expect("a pending input row")
    }

    #[test]
    fn settled_rows_expire_after_a_day_and_open_rows_never_do() {
        let mut inputs = BTreeMap::from([
            ("open-old".to_string(), row("open-old", None)),
            (
                "settled-old".to_string(),
                row("settled-old", Some(NOW - RESOLVED_PENDING_INPUT_TTL_SECS)),
            ),
            (
                "settled-new".to_string(),
                row("settled-new", Some(NOW - 60)),
            ),
        ]);
        prune_resolved_pending_inputs(&mut inputs, NOW);
        let kept: Vec<_> = inputs.keys().cloned().collect();
        assert_eq!(
            kept,
            vec!["open-old".to_string(), "settled-new".to_string()]
        );
    }

    #[test]
    fn only_the_newest_settled_rows_are_kept_and_every_open_row_stays() {
        let mut inputs = BTreeMap::new();
        for index in 0..150u64 {
            let key = format!("settled-{index:03}");
            inputs.insert(key.clone(), row(&key, Some(NOW - 1000 + index)));
        }
        for index in 0..120u64 {
            let key = format!("open-{index:03}");
            inputs.insert(key.clone(), row(&key, None));
        }
        prune_resolved_pending_inputs(&mut inputs, NOW);
        let settled: Vec<_> = inputs
            .iter()
            .filter(|(_, input)| input.resolution.is_some())
            .map(|(key, _)| key.clone())
            .collect();
        assert_eq!(settled.len(), RESOLVED_PENDING_INPUT_KEEP);
        assert_eq!(settled.first().map(String::as_str), Some("settled-050"));
        assert_eq!(settled.last().map(String::as_str), Some("settled-149"));
        assert_eq!(inputs.values().filter(|input| input.is_open()).count(), 120);
    }
}
