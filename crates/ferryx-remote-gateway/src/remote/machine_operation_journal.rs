//! One daemon-owned durable journal backed by SQLite WAL (`machine-operations.v1.sqlite`).
//! All methods are blocking; callers use `run_blocking`.
use super::machine_operation_store::{
    self, apply_observation_batch_tx, bump_session_revision_tx, check_record_capacity_tx,
    delete_agent_stamp_tx, delete_pending_input_tx, expire_and_prune_records_tx, load_record_conn,
    prune_exited_sessions_tx, prune_resolved_pending_inputs_tx, sqlite_path_for,
    upsert_agent_stamp_tx, upsert_pending_input_tx, upsert_record_tx, upsert_session_tx,
    SqliteStore,
};
#[cfg(test)]
use super::machine_operation_store::{
    RESOLVED_PENDING_INPUT_KEEP, RESOLVED_PENDING_INPUT_TTL_SECS,
};
use super::machine_protocol::{Operation, OperationOutcome};
use crate::agent_control::events::{JournalBatch, ObservationHistory, SessionStamps};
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
    pub agent_stamps: Option<SessionStamps>,
}

struct JournalState {
    /// `Ok(None)` means neither the SQLite DB nor a legacy JSON file existed yet; read-only
    /// opens create no files on disk.
    store: Result<Option<SqliteStore>, String>,
    /// While `store` is an error: when opening may be retried, and the delay after that.
    reload: Option<(Instant, Duration)>,
}

/// First delay before an unreadable journal is loaded again; it doubles up to the cap.
const RELOAD_BACKOFF_MIN: Duration = Duration::from_millis(250);
const RELOAD_BACKOFF_MAX: Duration = Duration::from_secs(30);

#[cfg(any(test, feature = "test-support"))]
pub type JournalProbe = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

pub struct MachineOperationJournal {
    legacy_path: PathBuf,
    sqlite_path: PathBuf,
    state: parking_lot::Mutex<JournalState>,
    #[cfg(any(test, feature = "test-support"))]
    pub probe: parking_lot::RwLock<Option<JournalProbe>>,
    #[cfg(any(test, feature = "test-support"))]
    fail_next_writes: std::sync::atomic::AtomicUsize,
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

/// Bounds the settled rows of the pending-input table in memory (used by unit tests and parity
/// checks with [`prune_resolved_pending_inputs_tx`]).
#[cfg(test)]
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
/// rows written before this identity existed share one table with no schema change and no migration.
fn pending_key(prompt_id: &str, session_id: &str) -> String {
    serde_json::to_string(&(prompt_id, session_id)).expect("string tuple")
}

fn pending_slot_in(
    store: &SqliteStore,
    prompt_id: &str,
    session_id: &str,
) -> Result<(String, Option<PendingInput>), String> {
    let observed = pending_key(prompt_id, session_id);
    if let Some(row) = store.pending_input_at_slot(&observed)? {
        return Ok((observed, Some(row)));
    }
    if let Some(row) = store
        .pending_input_at_slot(prompt_id)?
        .filter(|row| row.prompt_id == prompt_id && row.session_id == session_id)
    {
        return Ok((prompt_id.to_string(), Some(row)));
    }
    Ok((observed, None))
}

fn pending_unique_slot_in(
    store: &SqliteStore,
    prompt_id: &str,
) -> Result<Option<(String, PendingInput)>, String> {
    let mut rows = store.pending_inputs_by_prompt(prompt_id)?.into_iter();
    let Some(first) = rows.next() else {
        return Ok(None);
    };
    Ok(rows.next().is_none().then_some(first))
}

fn another_pane_holds_in(
    store: &SqliteStore,
    prompt_id: &str,
    session_id: &str,
) -> Result<bool, String> {
    Ok(store
        .pending_inputs_by_prompt(prompt_id)?
        .into_iter()
        .any(|(_, row)| row.session_id != session_id))
}

impl MachineOperationJournal {
    pub fn recover_catalog(&self, receipt: &Record) -> Result<(), String> {
        let pending = {
            let mut state = self.lock();
            let store = self
                .ensure_read(&mut state)?
                .ok_or("MACHINE_SERVICE_UNAVAILABLE")?;
            store.get_record(&key(&receipt.device_id, &receipt.request_id))?
        };
        // Only the oldest expired results are ever deleted, so a receipt the journal no longer
        // holds was settled long ago.
        let Some(pending) = pending else {
            return Ok(());
        };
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
        let sqlite_path = sqlite_path_for(&path);
        let state = Self::load(&path, &sqlite_path, false);
        Self {
            legacy_path: path,
            sqlite_path,
            state: parking_lot::Mutex::new(state),
            #[cfg(any(test, feature = "test-support"))]
            probe: parking_lot::RwLock::new(None),
            #[cfg(any(test, feature = "test-support"))]
            fail_next_writes: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Underlying SQLite WAL path (`machine-operations.v1.sqlite`).
    pub fn sqlite_path(&self) -> &Path {
        &self.sqlite_path
    }

    /// Current journal schema step (`>= 55`).
    pub fn schema_step(&self) -> Result<u32, String> {
        let mut state = self.lock();
        match self.ensure_read(&mut state)? {
            Some(store) => store.schema_step(),
            None => Ok(crate::agent_control::pending_input::schema_step()),
        }
    }

    fn load(legacy_path: &Path, sqlite_path: &Path, create_if_missing: bool) -> JournalState {
        match SqliteStore::open(legacy_path, sqlite_path, create_if_missing) {
            Ok(store) => JournalState {
                store: Ok(store),
                reload: None,
            },
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %sqlite_path.display(),
                    "machine journal was not opened"
                );
                JournalState {
                    store: Err(error),
                    reload: None,
                }
            }
        }
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, JournalState> {
        let mut state = self.state.lock();
        if state.store.is_err() {
            let now = Instant::now();
            if state.reload.is_none_or(|(at, _)| now >= at) {
                let fresh = Self::load(&self.legacy_path, &self.sqlite_path, false);
                if fresh.store.is_ok() {
                    tracing::info!(path = %self.sqlite_path.display(), "machine journal recovered");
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

    fn ensure_read<'a>(
        &self,
        state: &'a mut JournalState,
    ) -> Result<Option<&'a mut SqliteStore>, String> {
        if let Err(err) = &state.store {
            return Err(err.clone());
        }
        if matches!(state.store, Ok(None))
            && (self.sqlite_path.exists()
                || (self.legacy_path != self.sqlite_path && self.legacy_path.exists()))
        {
            match SqliteStore::open(&self.legacy_path, &self.sqlite_path, false) {
                Ok(store) => {
                    state.store = Ok(store);
                    state.reload = None;
                }
                Err(error) => {
                    state.store = Err(error.clone());
                    state.reload = None;
                    return Err(error);
                }
            }
        }
        match &mut state.store {
            Ok(opt) => Ok(opt.as_mut()),
            Err(err) => Err(err.clone()),
        }
    }

    fn ensure_write<'a>(&self, state: &'a mut JournalState) -> Result<&'a mut SqliteStore, String> {
        if let Err(err) = &state.store {
            return Err(err.clone());
        }
        if matches!(state.store, Ok(None)) {
            match SqliteStore::open(&self.legacy_path, &self.sqlite_path, true) {
                Ok(Some(store)) => {
                    state.store = Ok(Some(store));
                    state.reload = None;
                }
                Ok(None) => return Err("MACHINE_SERVICE_UNAVAILABLE".into()),
                Err(error) => {
                    state.store = Err(error.clone());
                    state.reload = None;
                    return Err(error);
                }
            }
        }
        match &mut state.store {
            Ok(Some(store)) => Ok(store),
            Ok(None) => Err("MACHINE_SERVICE_UNAVAILABLE".into()),
            Err(err) => Err(err.clone()),
        }
    }

    fn before_persist(&self) -> Result<(), String> {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.probe("persist");
            if self
                .fail_next_writes
                .try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |n| n.checked_sub(1),
                )
                .is_ok()
            {
                return Err("MACHINE_SERVICE_UNAVAILABLE".into());
            }
        }
        Ok(())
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
        let store = self.ensure_write(&mut state)?;
        let slot = key(device_id, request_id);
        if let Some(existing) = store.get_record(&slot)? {
            if existing.digest != digest || existing.kind != kind {
                return Err("REQUEST_CONFLICT".into());
            }
            return Ok(Begin::Existing(Box::new(existing)));
        }
        self.before_persist()?;
        let time = now();
        let new_record = Record {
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
        };
        let outcome = store.durable_tx(|tx| {
            // Re-check inside exclusive transaction for cross-process races.
            if let Some(existing) = load_record_conn(tx, &slot)? {
                if existing.digest != digest || existing.kind != kind {
                    return Err("REQUEST_CONFLICT".into());
                }
                return Ok(Begin::Existing(Box::new(existing)));
            }
            expire_and_prune_records_tx(tx, time)?;
            check_record_capacity_tx(tx)?;
            upsert_record_tx(tx, &slot, &new_record)?;
            Ok(Begin::New)
        })?;
        store.mark_slot_resolved(&slot);
        Ok(outcome)
    }

    pub fn reconcile(&self, device_id: &str, request_id: &str) -> Result<Option<Record>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("reconcile");
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(None);
        };
        store.get_record(&key(device_id, request_id))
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
        let store = self.ensure_write(&mut state)?;
        let session_revision = store.session_revision()?;
        let records_vec = store.list_records_for_reconcile()?;
        let mut records_map: BTreeMap<String, Record> = records_vec.into_iter().collect();
        let horizon = now_ms.saturating_sub(RETENTION_MS);
        let mut journal_error = None;
        let result = companion.update(now_ms, |sidecar| {
            let epoch = sidecar
                .reconcile_epoch
                .checked_add(1)
                .ok_or(CompanionStateError::CapacityExceeded)?;
            let mut report = CompanionReconcileReport {
                reconcile_epoch: epoch,
                journal_revision: session_revision,
                ..Default::default()
            };
            // A baseline writer is authoritative for completion and session revisions. Never
            // replay an orphaned companion entry, or one whose baseline receipt is no longer pending.
            sidecar.replay_queue.retain(|slot, entry| {
                records_map.get(slot).is_some_and(|record| {
                    matches!(record.operation, Operation::Pending { .. })
                        && classify_replay_kind(&record.kind) == ReplayClass::PureStateMutation
                        && record.digest == entry.digest
                })
            });
            for (slot, send) in &mut sidecar.pending_sends {
                if !records_map.contains_key(slot) && send.completed_at_ms.is_none() {
                    send.awaiting_dispatch = false;
                    send.outcome_unknown = true;
                    report.outcome_unknown.push(slot.clone());
                }
            }
            let mut mutated_slots: Vec<String> = Vec::new();
            for (slot, record) in &mut records_map {
                let mut slot_changed = false;
                if matches!(record.operation, Operation::Completed { .. })
                    && record
                        .completed_at
                        .is_some_and(|at| at.saturating_mul(1000) < horizon)
                {
                    record.operation = Operation::ResultExpired {
                        request_id: record.request_id.clone(),
                    };
                    sidecar.expired_before_ms = sidecar.expired_before_ms.max(horizon);
                    slot_changed = true;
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
                            send.revision = session_revision;
                        } else {
                            send.outcome_unknown = true;
                        }
                    }
                }
                if !pending {
                    if matches!(record.operation, Operation::OutcomeUnknown { .. }) {
                        if record.status != 409 {
                            record.status = 409;
                            slot_changed = true;
                        }
                        if let Some(send) = sidecar.pending_sends.get_mut(slot) {
                            send.awaiting_dispatch = false;
                            send.outcome_unknown = true;
                        }
                        report.outcome_unknown.push(slot.clone());
                    }
                    if slot_changed {
                        mutated_slots.push(slot.clone());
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
                                journal_revision: session_revision,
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
                            send.revision = session_revision;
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
                    slot_changed = true;
                }
                if slot_changed {
                    mutated_slots.push(slot.clone());
                }
            }
            // Commit terminal unknowns first: a crash between the two atomic writes must never
            // leave a dispatchable intent whose journal still appears safely pending.
            if !mutated_slots.is_empty() {
                if let Err(error) = self.before_persist().and_then(|()| {
                    store.durable_tx(|tx| {
                        for slot in &mutated_slots {
                            if let Some(record) = records_map.get(slot) {
                                upsert_record_tx(tx, slot, record)?;
                            }
                        }
                        Ok(())
                    })
                }) {
                    journal_error = Some(error);
                    return Err(CompanionStateError::Io(std::io::Error::other(
                        "journal persist failed",
                    )));
                }
                for slot in &mutated_slots {
                    store.mark_slot_resolved(slot);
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
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(Vec::new());
        };
        store.list_sessions()
    }

    pub fn session_revision(&self) -> Result<crate::scoped_contracts::Epoch, String> {
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(crate::scoped_contracts::Epoch(0));
        };
        Ok(crate::scoped_contracts::Epoch(store.session_revision()?))
    }

    /// Includes unacknowledged spawns, fencing mirror admission before metadata publication.
    pub fn owns_session(&self, id: &str) -> bool {
        let mut state = self.lock();
        match self.ensure_read(&mut state) {
            Ok(Some(store)) => store.owns_session(id).unwrap_or(true),
            Ok(None) => false,
            Err(_) => true,
        }
    }

    /// Counts how many session ids in `ids` are owned by this machine journal in one lock +
    /// indexed SQLite pass (`O(N)` instead of `O(N * M)` JSON scans).
    pub fn count_owned_sessions(&self, ids: &[String]) -> usize {
        if ids.is_empty() {
            return 0;
        }
        let mut state = self.lock();
        match self.ensure_read(&mut state) {
            Ok(Some(store)) => store.count_owned_sessions(ids).unwrap_or(ids.len()),
            Ok(None) => 0,
            Err(_) => ids.len(),
        }
    }

    /// Ownership and the original create receipt share one durable SQLite WAL commit.
    pub fn commit_spawn(
        &self,
        device: &str,
        request: &str,
        session: MachineSession,
    ) -> Result<(), String> {
        let mut state = self.lock();
        let store = self.ensure_write(&mut state)?;
        let slot = key(device, request);
        let mut record = store.get_record(&slot)?.ok_or("OPERATION_NOT_FOUND")?;
        if record.kind != "createSession"
            || record.resource != serde_json::to_string(&session.session.target).expect("target")
            || !matches!(
                record.operation,
                Operation::Pending { .. } | Operation::OutcomeUnknown { .. }
            )
        {
            return Err("REQUEST_CONFLICT".into());
        }
        self.before_persist()?;
        let time = now();
        record.status = 201;
        record.completed_at = Some(time);
        record.outcome_summary = Some("session".into());
        record.operation = Operation::Completed {
            request_id: request.into(),
            outcome: Box::new(OperationOutcome::Session {
                session: session.session.clone(),
            }),
        };
        store.durable_tx(|tx| {
            upsert_record_tx(tx, &slot, &record)?;
            upsert_session_tx(tx, &session.session.target.session_id, &session, time)?;
            bump_session_revision_tx(tx)?;
            Ok(())
        })?;
        store.mark_slot_resolved(&slot);
        Ok(())
    }

    pub fn session(&self, id: &str) -> Result<Option<MachineSession>, String> {
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(None);
        };
        store.get_session(id)
    }

    /// The persisted agent stamps of every session that has them, by session id.
    pub fn agent_stamps(&self) -> Result<BTreeMap<String, SessionStamps>, String> {
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(BTreeMap::new());
        };
        store.load_agent_stamps()
    }

    /// Stores the newest stamps of each named session in one write. A session this journal does
    /// not own (including a desktop pane) is included; it changes nothing else, so no
    /// session revision moves and no machine event is owed.
    #[cfg(any(test, feature = "test-support"))]
    pub fn record_agent_stamps(
        &self,
        stamps: &BTreeMap<String, SessionStamps>,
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
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(ObservationHistory::default());
        };
        store.load_observation_history()
    }

    /// Applies one batch from the observation writer: the newest stamps per session and the
    /// observations to append, oldest first. Runs in SQLite WAL `synchronous = NORMAL` so
    /// high-frequency telemetry never stalls `createSession` with `F_FULLFSYNC` barriers.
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
        let store = self.ensure_write(&mut state)?;
        let cached = store.cached_agent_stamps(|| {
            #[cfg(any(test, feature = "test-support"))]
            self.probe("refresh_read");
        })?;
        let stamps_differ = stamps
            .iter()
            .any(|(id, incoming)| cached.get(id) != Some(incoming));
        if !stamps_differ && observations.is_empty() && removed.is_empty() {
            return Ok(());
        }
        let mut next_cache = cached.clone();
        self.before_persist()?;
        let changed = store.normal_tx(|tx| {
            let mut changed = false;
            for id in &removed {
                if delete_agent_stamp_tx(tx, id)? {
                    changed = true;
                }
                next_cache.remove(id);
            }
            for (id, stamp) in &stamps {
                if next_cache.get(id) != Some(stamp) {
                    upsert_agent_stamp_tx(tx, id, stamp)?;
                    next_cache.insert(id.clone(), stamp.clone());
                    changed = true;
                }
            }
            if apply_observation_batch_tx(tx, &removed, &observations)? {
                changed = true;
            }
            Ok(changed)
        })?;
        if changed {
            store.update_stamps_cache_after_write(next_cache);
        }
        Ok(())
    }

    /// Drops the durable observation tail, keeping the per-session stamps. Used by the durability
    /// test to prove the replay assertion depends on these rows; no production path deletes
    /// history, because a run that cannot resume it must not destroy it either.
    #[cfg(any(test, feature = "test-support"))]
    pub fn clear_observation_history(&self) -> Result<bool, String> {
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(false);
        };
        let cleared = store.durable_tx(machine_operation_store::clear_observation_history_tx)?;
        Ok(cleared)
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
    ) -> Result<Option<PendingInput>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("reconcile_pending_inputs");
        let mut state = self.lock();
        let Some(store) = (if found.is_some() {
            Some(self.ensure_write(&mut state)?)
        } else {
            self.ensure_read(&mut state)?
        }) else {
            return Ok(None);
        };
        let mut current_map = store.list_pending_inputs()?;
        let before = current_map.clone();
        let found_key = found
            .as_ref()
            .map(|input| pending_slot_in(store, &input.prompt_id, session_id).map(|(s, _)| s))
            .transpose()?;
        for (id, input) in current_map.iter_mut() {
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
                let (slot, current) = pending_slot_in(store, &request.prompt_id, session_id)?;
                let record = crate::agent_control::pending_input::adopt(current, request, now)?;
                current_map.insert(slot, record.clone());
                Some(record)
            }
            None => None,
        };
        if current_map == before {
            return Ok(recorded);
        }
        self.before_persist()?;
        store.durable_tx(|tx| {
            for (slot, row) in &current_map {
                if before.get(slot) != Some(row) {
                    upsert_pending_input_tx(tx, slot, row)?;
                }
            }
            prune_resolved_pending_inputs_tx(tx, now)?;
            Ok(())
        })?;
        Ok(recorded)
    }

    /// The row for `prompt_id` when the table holds exactly one for it, answered or still open.
    pub fn pending_input(&self, prompt_id: &str) -> Result<Option<PendingInput>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("pending_input");
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(None);
        };
        Ok(pending_unique_slot_in(store, prompt_id)?.map(|(_, row)| row))
    }

    /// This pane's row for `prompt_id`: the only read a caller that knows its own pane may use.
    pub fn pending_input_for_session(
        &self,
        prompt_id: &str,
        session_id: &str,
    ) -> Result<PendingInputEntry, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("pending_input_for_session");
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(PendingInputEntry::Absent);
        };
        Ok(match pending_slot_in(store, prompt_id, session_id)?.1 {
            Some(row) => PendingInputEntry::Owned(Box::new(row)),
            None if another_pane_holds_in(store, prompt_id, session_id)? => {
                PendingInputEntry::Elsewhere
            }
            None => PendingInputEntry::Absent,
        })
    }

    /// Every pending input still open, oldest first: what a restarted daemon owes.
    pub fn open_pending_inputs(&self) -> Result<Vec<PendingInput>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("open_pending_inputs");
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(Vec::new());
        };
        store.open_pending_inputs()
    }

    /// Read one pending input and rebuild it with `edit`, persisting only when `edit` reports a
    /// change.
    pub fn update_pending_input<T>(
        &self,
        prompt_id: &str,
        edit: impl FnOnce(Option<PendingInput>) -> (Option<PendingInput>, bool, T),
    ) -> Result<T, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("update_pending_input");
        let mut state = self.lock();
        let store = self.ensure_write(&mut state)?;
        let rows = store.pending_inputs_by_prompt(prompt_id)?;
        let unique = if rows.len() == 1 {
            rows.into_iter().next()
        } else {
            let has_multiple = !rows.is_empty();
            let (next, changed, result) = edit(None);
            if !changed {
                return Ok(result);
            }
            if has_multiple {
                return Err("PROMPT_CONFLICT".into());
            }
            let slot = prompt_id.to_string();
            self.before_persist()?;
            let time = now();
            store.durable_tx(|tx| {
                match &next {
                    Some(record) => upsert_pending_input_tx(tx, &slot, record)?,
                    None => delete_pending_input_tx(tx, &slot)?,
                }
                prune_resolved_pending_inputs_tx(tx, time)?;
                Ok(())
            })?;
            return Ok(result);
        };
        let (slot, existing) = unique.expect("len == 1");
        let (next, changed, result) = edit(Some(existing));
        if !changed {
            return Ok(result);
        }
        self.before_persist()?;
        let time = now();
        store.durable_tx(|tx| {
            match &next {
                Some(record) => upsert_pending_input_tx(tx, &slot, record)?,
                None => delete_pending_input_tx(tx, &slot)?,
            }
            prune_resolved_pending_inputs_tx(tx, time)?;
            Ok(())
        })?;
        Ok(result)
    }

    /// [`Self::update_pending_input`] for one pane.
    pub fn update_pending_input_for_session<T>(
        &self,
        prompt_id: &str,
        session_id: &str,
        edit: impl FnOnce(PendingInputEntry) -> (Option<PendingInput>, bool, T),
    ) -> Result<T, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.probe("update_pending_input_for_session");
        let mut state = self.lock();
        let store = self.ensure_write(&mut state)?;
        let (slot, own) = pending_slot_in(store, prompt_id, session_id)?;
        let entry = match own {
            Some(row) => PendingInputEntry::Owned(Box::new(row)),
            None if another_pane_holds_in(store, prompt_id, session_id)? => {
                PendingInputEntry::Elsewhere
            }
            None => PendingInputEntry::Absent,
        };
        let (next, changed, result) = edit(entry);
        if !changed {
            return Ok(result);
        }
        self.before_persist()?;
        let time = now();
        store.durable_tx(|tx| {
            match &next {
                Some(record) => upsert_pending_input_tx(tx, &slot, record)?,
                None => delete_pending_input_tx(tx, &slot)?,
            }
            prune_resolved_pending_inputs_tx(tx, time)?;
            Ok(())
        })?;
        Ok(result)
    }

    pub fn save_session(&self, session: MachineSession) -> Result<(), String> {
        let mut state = self.lock();
        let store = self.ensure_write(&mut state)?;
        let mut merged = session;
        if let Some(current) = store.get_session(&merged.session.target.session_id)? {
            if current.session.target != merged.session.target {
                return Err("STALE_EPOCH".into());
            }
            merged.agent_stamps = current.agent_stamps;
            merged.session.title = current.session.title;
            merged.session.cwd = current.session.cwd;
            merged.session.agent_type = current.session.agent_type;
            merged.session.provider_session = current.session.provider_session;
        }
        self.before_persist()?;
        let time = now();
        let is_exited = merged.exit.is_some() || !merged.session.running;
        store.durable_tx(|tx| {
            upsert_session_tx(tx, &merged.session.target.session_id, &merged, time)?;
            bump_session_revision_tx(tx)?;
            if is_exited {
                prune_exited_sessions_tx(tx, time)?;
            }
            Ok(())
        })?;
        if is_exited {
            store.invalidate_stamps_cache();
        }
        Ok(())
    }

    /// Commit only owner-derived metadata, fenced against exit and owner replacement.
    /// Runs under SQLite WAL `synchronous = NORMAL` so high-frequency title/cwd updates never
    /// stall spawns with `F_FULLFSYNC` barriers while remaining crash-safe across restarts.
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
        let store = self.ensure_write(&mut state)?;
        let mut current = store
            .get_session(&session.target.session_id)?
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
        self.before_persist()?;
        let time = now();
        let revision = store.normal_tx(|tx| {
            upsert_session_tx(tx, &current.session.target.session_id, &current, time)?;
            bump_session_revision_tx(tx)
        })?;
        Ok(Some((updated, crate::scoped_contracts::Epoch(revision))))
    }

    /// Preserve ambiguity without allowing a same-process retry to repeat Git.
    pub fn mark_unknown(&self, device: &str, request: &str) -> Result<(), String> {
        let mut state = self.lock();
        let store = self.ensure_write(&mut state)?;
        let slot = key(device, request);
        let mut record = store.get_record(&slot)?.ok_or("OPERATION_NOT_FOUND")?;
        self.before_persist()?;
        record.status = 409;
        record.operation = Operation::OutcomeUnknown {
            request_id: request.into(),
        };
        store.durable_tx(|tx| upsert_record_tx(tx, &slot, &record))?;
        store.mark_slot_resolved(&slot);
        Ok(())
    }

    pub fn complete(
        &self,
        device_id: &str,
        request_id: &str,
        status: u16,
        outcome: OperationOutcome,
    ) -> Result<Record, String> {
        let mut state = self.lock();
        let store = self.ensure_write(&mut state)?;
        let slot = key(device_id, request_id);
        let mut r = store.get_record(&slot)?.ok_or("OPERATION_NOT_FOUND")?;
        if !matches!(
            r.operation,
            Operation::Pending { .. } | Operation::OutcomeUnknown { .. }
        ) {
            return Err("REQUEST_CONFLICT".into());
        }
        self.before_persist()?;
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
        store.durable_tx(|tx| upsert_record_tx(tx, &slot, &r))?;
        store.mark_slot_resolved(&slot);
        Ok(r)
    }
}

impl ferryx_agent_control::pending_input::PendingInputJournal for MachineOperationJournal {
    fn reconcile_pending_inputs(
        &self,
        session_id: &str,
        found: Option<crate::agent_control::pending_input::NewPendingInput>,
        now: u64,
    ) -> Result<Option<PendingInput>, String> {
        MachineOperationJournal::reconcile_pending_inputs(self, session_id, found, now)
    }

    fn pending_input(&self, prompt_id: &str) -> Result<Option<PendingInput>, String> {
        MachineOperationJournal::pending_input(self, prompt_id)
    }

    fn pending_input_for_session(
        &self,
        prompt_id: &str,
        session_id: &str,
    ) -> Result<PendingInputEntry, String> {
        MachineOperationJournal::pending_input_for_session(self, prompt_id, session_id)
    }

    fn open_pending_inputs(&self) -> Result<Vec<PendingInput>, String> {
        MachineOperationJournal::open_pending_inputs(self)
    }

    fn update_pending_input<T>(
        &self,
        prompt_id: &str,
        edit: impl FnOnce(Option<PendingInput>) -> (Option<PendingInput>, bool, T),
    ) -> Result<T, String> {
        MachineOperationJournal::update_pending_input(self, prompt_id, edit)
    }

    fn update_pending_input_for_session<T>(
        &self,
        prompt_id: &str,
        session_id: &str,
        edit: impl FnOnce(PendingInputEntry) -> (Option<PendingInput>, bool, T),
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

    /// Test-only deterministic fault injection: causes the next `count` journal writes to fail
    /// with `MACHINE_SERVICE_UNAVAILABLE` without corrupting committed SQLite rows.
    pub fn inject_next_write_failure(&self, count: usize) {
        self.fail_next_writes
            .fetch_add(count, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test-only helper to clear any armed write failures.
    pub fn clear_injected_write_failures(&self) {
        self.fail_next_writes
            .store(0, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test-only helper to backdate one record's `completed_at` timestamp (seconds).
    pub fn set_record_completed_at_for_test(
        &self,
        device_id: &str,
        request_id: &str,
        completed_at: u64,
    ) -> Result<(), String> {
        let mut state = self.lock();
        let store = self.ensure_write(&mut state)?;
        store.set_record_completed_at(&key(device_id, request_id), completed_at)
    }

    /// Test-only helper to backdate all records' `completed_at` timestamps (seconds).
    pub fn set_all_completed_at_for_test(&self, completed_at: u64) -> Result<(), String> {
        let mut state = self.lock();
        let store = self.ensure_write(&mut state)?;
        store.set_all_completed_at(completed_at)
    }

    pub fn count_records_by_state_for_test(&self, op_state: &str) -> Result<usize, String> {
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(0);
        };
        store.count_records_by_state(op_state)
    }

    pub fn count_sessions_by_running_for_test(&self, running: bool) -> Result<usize, String> {
        let mut state = self.lock();
        let Some(store) = self.ensure_read(&mut state)? else {
            return Ok(0);
        };
        store.count_sessions_by_running(running)
    }
}

#[cfg(test)]
mod companion_tests {
    use super::super::companion_state::{CompanionStateStore, PendingSendRecord, RETENTION_MS};
    use super::*;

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
    fn populated_upgrade_migrates_legacy_json_and_preserves_companion() {
        // Given a literal strict step-55 legacy JSON journal and populated companion maps.
        let (dir, journal, companion) = fixture("settleSession");
        let json_path = dir.path().join("machine-operations.v1.json");
        let backup_path = machine_operation_store::migrated_backup_path_for(&json_path);
        assert!(
            journal.sqlite_path().exists(),
            "legacy JSON migrated to SQLite"
        );
        assert!(backup_path.exists(), "legacy JSON archived as .migrated");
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
        let before = companion.snapshot().unwrap();
        // When another daemon opens the SQLite store and reconciles again.
        let reopened = MachineOperationJournal::open(json_path);
        let report = reopened.reconcile_with_companion(&companion, 1000).unwrap();
        // Then all companion maps survive except the replay entry completed by the baseline.
        let mut expected = before;
        expected.reconcile_epoch += 1;
        expected.replay_queue.clear();
        assert_eq!(companion.snapshot().unwrap(), expected);
        assert_eq!(report.journal_revision, 7);
        assert!(report.requeued.is_empty());
        assert_eq!(
            reopened
                .reconcile("device", REQUEST)
                .unwrap()
                .unwrap()
                .outcome_summary
                .as_deref(),
            Some("noContent")
        );
    }

    #[test]
    fn pure_state_mutation_requeues_with_current_journal_revision() {
        let (_dir, journal, companion) = fixture("settleSession");
        let report = journal.reconcile_with_companion(&companion, 1000).unwrap();
        let slot = key("device", REQUEST);
        assert_eq!(report.requeued, vec![slot.clone()]);
        assert_eq!(report.journal_revision, 7);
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
        let (_dir, journal, companion) = fixture("queueSend");
        queued(&companion, None);
        let report = journal.reconcile_with_companion(&companion, 1000).unwrap();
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
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-operations.v1.json");
        let completed_legacy = serde_json::json!({
            "version": 1,
            "records": {
                key("device", REQUEST): {
                    "deviceId": "device",
                    "requestId": REQUEST,
                    "kind": "queueSend",
                    "digest": "digest",
                    "resource": "session",
                    "createdAt": 1,
                    "completedAt": 2,
                    "status": 204,
                    "operation": {
                        "state": "completed",
                        "requestId": REQUEST,
                        "outcome": { "kind": "noContent" }
                    }
                }
            },
            "sessions": {},
            "session_revision": 9,
            "schema": 55,
            "pending_inputs": {},
            "agent_stamps": {}
        });
        std::fs::write(&path, serde_json::to_vec(&completed_legacy).unwrap()).unwrap();
        let journal = MachineOperationJournal::open(path);
        let companion =
            CompanionStateStore::open(dir.path().join("team-machine-state.v1.json")).unwrap();
        queued(&companion, Some(999));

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
        let (dir, journal, companion) = fixture("queueSend");
        queued(&companion, Some(999));
        let report = journal.reconcile_with_companion(&companion, 1000).unwrap();
        let reopened = MachineOperationJournal::open(dir.path().join("machine-operations.v1.json"));
        let again = reopened.reconcile_with_companion(&companion, 1001).unwrap();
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
            let (_dir, journal, companion) = fixture(kind);
            let record = journal.reconcile("device", REQUEST).unwrap().unwrap();
            let report = journal.reconcile_with_companion(&companion, 1000).unwrap();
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
        journal
            .reconcile_with_companion(&companion, completed_ms + RETENTION_MS + 1)
            .unwrap();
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
            let report = journal.reconcile_with_companion(&companion, 1000).unwrap();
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
                tab_name: None,
                foreground: None,
                launch_provider_session: None,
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

    #[test]
    fn a_failed_write_does_not_leave_the_journal_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-operations.v1.json");
        let journal = journal_with(&dir, &["s1"]);
        let revision = journal.session_revision().unwrap().0;

        journal.inject_next_write_failure(1);
        assert_eq!(
            journal.save_session(machine_session("s2")).unwrap_err(),
            "MACHINE_SERVICE_UNAVAILABLE"
        );
        // Reads keep answering from committed SQLite rows.
        assert_eq!(journal.session_revision().unwrap().0, revision);
        let ids: Vec<String> = journal
            .sessions()
            .unwrap()
            .into_iter()
            .map(|s| s.session.target.session_id)
            .collect();
        assert_eq!(ids, ["s1"]);

        journal.save_session(machine_session("s2")).unwrap();
        assert!(journal.session_revision().unwrap().0 > revision);
        assert_eq!(journal.sessions().unwrap().len(), 2);
        let reopened = MachineOperationJournal::open(path);
        assert_eq!(
            reopened.sessions().unwrap().len(),
            2,
            "the write reached the SQLite store"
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
        let legacy_json = serde_json::json!({
            "version": 1,
            "records": {},
            "sessions": {
                "s1": {
                    "creatorDevice": "device",
                    "session": machine_session("s1").session,
                    "exit": null
                }
            },
            "session_revision": 1
        });
        std::fs::write(&path, serde_json::to_vec(&legacy_json).unwrap()).unwrap();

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
        let journal = journal_with(&dir, &["s1"]);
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
                assert_eq!(events, expected);
            }
            crate::agent_control::events::AgentReplay::Gap { .. } => {
                panic!("a same-epoch cursor inside the retained tail must replay, not gap")
            }
        }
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
        assert_eq!(stored.instance.as_deref(), Some(epoch.as_str()));
        assert_eq!(stored.retained.len(), 3);
        let restarted = AgentEventBus::new(AGENT_EVENT_RETAIN);
        assert!(restarted.adopt_history(stored));
        assert_ne!(restarted.instance(), epoch);
        match restarted.replay_in_instance(cursor, Some(&epoch)) {
            crate::agent_control::events::AgentReplay::Gap { snapshot, .. } => {
                assert_eq!(snapshot, vec![published[2].clone()]);
            }
            crate::agent_control::events::AgentReplay::Events { events, .. } => {
                panic!("a pre-restart cursor must gap, got {events:?}")
            }
        }
        assert_eq!(restarted.snapshot(), vec![published[2].clone()]);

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
        assert!(evicted.evicted_through > cursor);
        let trimmed = AgentEventBus::new(AGENT_EVENT_RETAIN);
        assert!(trimmed.adopt_history(evicted));
        assert!(matches!(
            trimmed.replay(cursor),
            crate::agent_control::events::AgentReplay::Gap { .. }
        ));
        match restarted.replay_in_instance(retained_cursor, Some(&restarted_epoch)) {
            crate::agent_control::events::AgentReplay::Events { events, .. } => {
                assert_eq!(events, vec![newest.clone()]);
            }
            crate::agent_control::events::AgentReplay::Gap { .. } => {
                panic!("a retained cursor of its own epoch must not gap while the row is retained")
            }
        }
        match trimmed.replay_in_instance(retained_cursor, Some(&restarted_epoch)) {
            crate::agent_control::events::AgentReplay::Gap { snapshot, .. } => {
                assert_eq!(snapshot, vec![newest]);
            }
            crate::agent_control::events::AgentReplay::Events { events, .. } => {
                panic!(
                    "a previous-epoch cursor must gap even while its row is retained: {events:?}"
                )
            }
        }

        assert!(reopened.clear_observation_history().unwrap());
        let emptied = MachineOperationJournal::open(path);
        let after_delete = emptied.observation_history().unwrap();
        assert!(after_delete.is_empty());
        let no_history = AgentEventBus::new(AGENT_EVENT_RETAIN);
        assert!(!no_history.adopt_history(after_delete));
        assert_ne!(no_history.instance(), epoch);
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

        // Identical stamps skip both refresh and persist.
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

        // External write via a second journal instance bumps PRAGMA data_version and invalidates
        // the cached stamps snapshot.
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
            "external SQLite write must invalidate cached stamp and reload, got: {observed:?}"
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

    #[test]
    fn expired_tombstones_and_exited_sessions_are_bounded_while_live_and_unknown_survive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-operations.v1.json");
        let journal = MachineOperationJournal::open(path);

        // Insert > MAX_EXPIRED_TOMBSTONES completed records + 1 OutcomeUnknown record.
        let unknown_id = uuid::Uuid::new_v4().to_string();
        journal
            .begin("dev", &unknown_id, "createSession", "d-u", "res-u")
            .unwrap();
        journal.mark_unknown("dev", &unknown_id).unwrap();

        // The catalog keeps the receipt of its last transaction for as long as nothing replaces it.
        let oldest = "00000000-0000-4000-8000-000000000000";
        journal
            .begin("dev", oldest, "registerProject", "d", "res")
            .unwrap();
        let receipt = journal
            .catalog_receipt("dev", oldest, 200, OperationOutcome::NoContent)
            .unwrap();
        journal.recover_catalog(&receipt).unwrap();

        let total_old = machine_operation_store::MAX_EXPIRED_TOMBSTONES + 25;
        for i in 1..total_old {
            let rid = format!("00000000-0000-4000-8000-{i:012}");
            journal
                .begin("dev", &rid, "registerProject", "d", "res")
                .unwrap();
            journal
                .complete("dev", &rid, 200, OperationOutcome::NoContent)
                .unwrap();
        }
        journal.set_all_completed_at_for_test(1).unwrap();

        let trigger_id = uuid::Uuid::new_v4().to_string();
        journal
            .begin("dev", &trigger_id, "registerProject", "d-t", "res-t")
            .unwrap();

        assert_eq!(
            journal
                .count_records_by_state_for_test("resultExpired")
                .unwrap(),
            machine_operation_store::MAX_EXPIRED_TOMBSTONES,
            "expired tombstones must be capped at MAX_EXPIRED_TOMBSTONES"
        );
        assert!(journal.reconcile("dev", oldest).unwrap().is_none());
        journal
            .recover_catalog(&receipt)
            .expect("a receipt whose record was pruned must not lock the catalog");
        let no_journal = MachineOperationJournal::open(dir.path().join("missing.v1.json"));
        assert!(
            no_journal.recover_catalog(&receipt).is_err(),
            "a missing journal proves nothing about the receipt"
        );
        assert!(
            matches!(
                journal
                    .reconcile("dev", &unknown_id)
                    .unwrap()
                    .unwrap()
                    .operation,
                Operation::OutcomeUnknown { .. }
            ),
            "OutcomeUnknown records must never be pruned"
        );

        // Exited sessions are bounded at MAX_EXITED_SESSIONS while running sessions survive.
        journal.save_session(machine_session("live-1")).unwrap();
        for i in 0..(machine_operation_store::MAX_EXITED_SESSIONS + 10) {
            let mut exited = machine_session(&format!("dead-{i:03}"));
            exited.session.running = false;
            exited.exit = Some(super::super::machine_protocol::ExitMetadata {
                code: Some(0),
                signal: None,
            });
            journal.save_session(exited).unwrap();
        }
        assert_eq!(
            journal.count_sessions_by_running_for_test(true).unwrap(),
            1,
            "live session survives exited pruning"
        );
        assert_eq!(
            journal.count_sessions_by_running_for_test(false).unwrap(),
            machine_operation_store::MAX_EXITED_SESSIONS,
            "exited sessions are capped at MAX_EXITED_SESSIONS"
        );
    }

    #[test]
    fn count_owned_sessions_matches_owns_session_for_pending_and_committed_spawns() {
        let dir = tempfile::tempdir().unwrap();
        let journal = MachineOperationJournal::open(dir.path().join("machine-operations.v1.json"));
        let target = super::super::machine_protocol::RemoteTerminalTarget {
            machine_id: "m1".into(),
            daemon_epoch: Epoch(1),
            session_id: "pending-sess".into(),
        };
        journal
            .begin(
                "dev",
                &uuid::Uuid::new_v4().to_string(),
                "createSession",
                "d",
                &serde_json::to_string(&target).unwrap(),
            )
            .unwrap();
        journal.save_session(machine_session("live-sess")).unwrap();

        let probe_ids = vec![
            "pending-sess".to_string(),
            "live-sess".to_string(),
            "foreign-gui-sess".to_string(),
        ];
        assert!(journal.owns_session("pending-sess"));
        assert!(journal.owns_session("live-sess"));
        assert!(!journal.owns_session("foreign-gui-sess"));
        assert_eq!(journal.count_owned_sessions(&probe_ids), 2);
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
