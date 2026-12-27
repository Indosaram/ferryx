//! The handover request a predecessor writes before it asks its successor generation's OS job to
//! start (todo 8). It is the only authority under which a daemon may start while an owner is
//! Alive: the successor runs as a HandoverCandidate only when the request names its own
//! generation, has not expired and names a predecessor that is still the same live process.
//! Anything else makes the starting daemon delete the request and exit 0 without taking a lock.
#![cfg_attr(windows, allow(dead_code))]

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::daemon::owner_admission::{acquire_admission_lock, read_record, write_record_atomic};

/// File name inside the runtime dir.
pub const REQUEST_FILE: &str = "handover-request.json";
/// How long a written request authorizes a candidate start.
pub const REQUEST_TTL_MS: u64 = 30_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverRequest {
    pub legacy_socket_path: PathBuf,
    pub predecessor_pid: u32,
    pub predecessor_start_time: u64,
    pub predecessor_epoch: u64,
    pub generation_key: String,
    /// The staged executable the successor generation's job runs (todo 3).
    pub staged_executable: PathBuf,
    /// 32 random bytes, hex.
    pub nonce: String,
    pub expires_at_unix_ms: u64,
}

impl HandoverRequest {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        legacy_socket_path: PathBuf,
        predecessor_pid: u32,
        predecessor_start_time: u64,
        predecessor_epoch: u64,
        generation_key: String,
        staged_executable: PathBuf,
        now_unix_ms: u64,
    ) -> Self {
        let nonce_bytes: [u8; 32] = rand::random();
        Self {
            legacy_socket_path,
            predecessor_pid,
            predecessor_start_time,
            predecessor_epoch,
            generation_key,
            staged_executable,
            nonce: nonce_bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            expires_at_unix_ms: now_unix_ms.saturating_add(REQUEST_TTL_MS),
        }
    }
}

pub fn request_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(REQUEST_FILE)
}

/// The generation key of the running executable when it is a staged runtime copy, else None
/// (a dev build or an unstaged install).
pub(crate) fn own_generation_key() -> Option<String> {
    let root = crate::daemon::server::daemon_runtime_root()?;
    let exe = std::env::current_exe().ok()?;
    generation_key_under(&root, &exe).or_else(|| {
        let root = std::fs::canonicalize(&root).ok()?;
        let exe = std::fs::canonicalize(&exe).ok()?;
        generation_key_under(&root, &exe)
    })
}

/// Counts TransferSessions requests this process has served. It does not gate the control
/// channel's expired-request rollback, because a candidate that exported sessions and then died
/// must still be abandoned there; a handover prepared without a request (no expiry) is abandoned
/// only while it stays at zero (`abandon_handover_if_never_transferred`).
static TRANSFERS_STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn note_transfer_started() {
    TRANSFERS_STARTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn transfers_started() -> u64 {
    TRANSFERS_STARTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Writes the request atomically with mode 0600.
pub fn write_request(runtime_dir: &Path, request: &HandoverRequest) -> Result<(), String> {
    write_record_atomic(&request_path(runtime_dir), request)
}

pub(crate) fn remove_request(runtime_dir: &Path) {
    let path = request_path(runtime_dir);
    if let Err(error) = std::fs::remove_file(&path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(%error, path = %path.display(), "Could not remove the handover request");
        }
    }
}

/// Code a candidate records when it ended without taking over for any reason other than the
/// predecessor's busy commit gate.
pub const OUTCOME_ABORTED: &str = "HANDOVER_ABORTED";

/// What a request-admitted HandoverCandidate that did not take over leaves for the GUI that asked
/// for the upgrade. The GUI only learns "RequestUpgrade accepted"; the commit is decided later
/// between the candidate and the predecessor, so without this record a GUI cannot tell a busy
/// predecessor (retry later) from any other abort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateOutcome {
    pub generation_key: String,
    /// `handover::HANDOVER_BUSY` when the predecessor refused the commit with its retryable busy
    /// outcome, else [`OUTCOME_ABORTED`].
    pub code: String,
    /// Expiry of the handover request this candidate was admitted under: the predecessor's receipt
    /// of RequestUpgrade plus [`REQUEST_TTL_MS`]. A request written for the GUI's current attempt
    /// therefore expires no earlier than its send time plus the TTL; a GUI accepts only such a
    /// record, so one left by an earlier request (up to a TTL before) is never mistaken for it.
    pub request_expires_at_unix_ms: u64,
}

pub fn outcome_path(runtime_dir: &Path, generation_key: &str) -> PathBuf {
    runtime_dir.join(format!("handover-outcome-{generation_key}.json"))
}

/// Writes the outcome atomically with mode 0600. Blocking.
pub fn write_outcome(runtime_dir: &Path, outcome: &CandidateOutcome) -> Result<(), String> {
    write_record_atomic(&outcome_path(runtime_dir, &outcome.generation_key), outcome)
}

/// Records why this request-admitted candidate did not take over, next to the predecessor's
/// legacy socket (its runtime dir, where the GUI sent RequestUpgrade). A failure costs only the
/// GUI's retry decision, never the abort, so it is logged.
pub(crate) async fn record_candidate_outcome(
    legacy_socket_path: &Path,
    code: &str,
    request_expires_at_unix_ms: u64,
) {
    let (Some(runtime_dir), Some(generation_key)) = (
        legacy_socket_path.parent().map(Path::to_path_buf),
        own_generation_key(),
    ) else {
        tracing::warn!(
            code,
            "No runtime dir or generation key to record the handover outcome under"
        );
        return;
    };
    let outcome = CandidateOutcome {
        generation_key,
        code: code.to_string(),
        request_expires_at_unix_ms,
    };
    let written = ferryx_foundation::blocking::run_blocking(move || {
        write_outcome(&runtime_dir, &outcome)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await;
    if let Err(error) = written {
        tracing::warn!(%error, code, "Could not record the handover outcome");
    }
}

/// Reads and removes the outcome for `generation_key` when its request was written at or after
/// `requested_at_unix_ms`, i.e. its expiry is at least `requested_at_unix_ms + REQUEST_TTL_MS`
/// (the predecessor sets expiry = its receipt + TTL, and receipt follows the send). Any record
/// expiring earlier belongs to an earlier request; it is removed and ignored. Blocking.
pub fn take_outcome(
    runtime_dir: &Path,
    generation_key: &str,
    requested_at_unix_ms: u64,
) -> Option<CandidateOutcome> {
    let path = outcome_path(runtime_dir, generation_key);
    let outcome = match read_record::<CandidateOutcome>(&path) {
        Ok(Some(outcome)) => outcome,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(%error, "Ignoring an unreadable handover outcome");
            let _ = std::fs::remove_file(&path);
            return None;
        }
    };
    let _ = std::fs::remove_file(&path);
    (outcome.generation_key == generation_key
        && outcome.request_expires_at_unix_ms
            >= requested_at_unix_ms.saturating_add(REQUEST_TTL_MS))
    .then_some(outcome)
}

/// Where a backend session lived on the predecessor when its pre-handover snapshot was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnapshotSessionKind {
    /// A PTY this daemon holds directly; it travels over the handover socket.
    Local,
    /// A PTY owned by the PTY keeper; the successor reattaches it at keeper startup.
    Keeper,
    /// An SSH/remote session; it stays on the predecessor's legacy socket.
    Remote,
    /// A paired-host session; it stays on the predecessor's legacy socket.
    Paired,
    /// Served through an older predecessor's handover route, not by this daemon.
    Routed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotSession {
    pub backend_session_id: String,
    pub kind: SnapshotSessionKind,
}

/// The predecessor's backend session ids, written right before it starts the successor's job, so
/// a handover that crashes midway still leaves the before-list next to its outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoverSessionSnapshot {
    pub generation_key: String,
    pub predecessor_pid: u32,
    pub predecessor_epoch: u64,
    pub taken_at_unix_ms: u64,
    /// Sorted by id, one entry per id.
    pub sessions: Vec<SnapshotSession>,
}

impl HandoverSessionSnapshot {
    /// Classifies every listed id by the component that holds it; an id held by none of them is
    /// served through an older predecessor's route.
    pub fn new(
        generation_key: String,
        predecessor_pid: u32,
        predecessor_epoch: u64,
        taken_at_unix_ms: u64,
        listed: &[String],
        components: &[(SnapshotSessionKind, Vec<String>)],
    ) -> Self {
        let kind_of: HashMap<&str, SnapshotSessionKind> = components
            .iter()
            .flat_map(|(kind, ids)| ids.iter().map(move |id| (id.as_str(), *kind)))
            .collect();
        let ids: BTreeSet<&String> = listed
            .iter()
            .chain(components.iter().flat_map(|(_, ids)| ids.iter()))
            .collect();
        let sessions = ids
            .into_iter()
            .map(|id| SnapshotSession {
                backend_session_id: id.clone(),
                kind: kind_of
                    .get(id.as_str())
                    .copied()
                    .unwrap_or(SnapshotSessionKind::Routed),
            })
            .collect();
        Self {
            generation_key,
            predecessor_pid,
            predecessor_epoch,
            taken_at_unix_ms,
            sessions,
        }
    }
}

pub fn session_snapshot_path(runtime_dir: &Path, generation_key: &str) -> PathBuf {
    runtime_dir.join(format!("handover-sessions-{generation_key}.json"))
}

/// Writes the snapshot atomically with mode 0600. Blocking.
pub fn write_session_snapshot(
    runtime_dir: &Path,
    snapshot: &HandoverSessionSnapshot,
) -> Result<(), String> {
    write_record_atomic(
        &session_snapshot_path(runtime_dir, &snapshot.generation_key),
        snapshot,
    )
}

/// Why a session the successor did not adopt over the handover socket is still served.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RetainReason {
    /// An SSH/remote session the predecessor keeps serving; this successor routes to it.
    RemoteSession,
    /// A paired-host session the predecessor keeps serving; this successor routes to it.
    PairedSession,
    /// Routed to this handover's predecessor, of a kind the snapshot does not name.
    RetainedRoute,
    /// Routed to an older predecessor whose route this successor adopted.
    OlderPredecessorRoute,
    /// Reattached from the PTY keeper by this successor's keeper pass.
    KeeperOwned,
    /// Restored by this successor from the durable remote-session record.
    DurableRemoteRestore,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetainedSession {
    pub backend_session_id: String,
    pub reason: RetainReason,
}

/// A session the successor was expected to route to or restore after commit, and did not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreFailure {
    pub backend_session_id: String,
    pub error: String,
}

/// Errors of the successor's post-commit route adoption and durable remote restore.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostCommitRestore {
    pub route_error: Option<String>,
    pub restore_error: Option<String>,
}

/// What the successor itself serves after commit: observed once its routes are adopted, its
/// durable remote sessions restored and its keeper pass finished, never inferred from the
/// predecessor's word.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SuccessorObservation {
    /// Ids routed to this handover's predecessor.
    pub routed_here: HashSet<String>,
    /// Ids routed to older predecessors.
    pub routed_older: HashSet<String>,
    /// Remote sessions this successor runs.
    pub remote_restored: HashSet<String>,
    /// Keeper sessions this successor's keeper pass attached; None when the pass did not complete,
    /// so keeper ownership is unknown.
    pub keeper_attached: Option<HashSet<String>>,
    /// Backend ids in the durable remote-session record the successor restores from.
    pub durable_remote: HashSet<String>,
    /// Ids the predecessor persisted in this handover's retained route.
    pub expected_routed: HashSet<String>,
    pub restore: PostCommitRestore,
}

/// The successor's account of every backend session it can name for a handover. Each id is in
/// exactly one of `adopted`, `retained`, `restoreFailed`, `lost`, `unconfirmed` or `snapshotOnly`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAccounting {
    /// The predecessor's session list as the successor read it before the transfer.
    pub offered: Vec<String>,
    /// False when that listing failed: `offered` is then not the predecessor's full list.
    pub offered_complete: bool,
    /// Adopted over the handover socket.
    pub adopted: Vec<String>,
    pub retained: Vec<RetainedSession>,
    pub restore_failed: Vec<RestoreFailure>,
    /// Offered, and provably served by neither daemon.
    pub lost: Vec<String>,
    /// Neither proven served nor proven gone: ownership could not be checked (keeper pass did
    /// not complete) or the id was missing from a listing that may be incomplete.
    pub unconfirmed: Vec<String>,
    /// In the snapshot, missing from a complete listing of the predecessor's own sessions: it
    /// ended before the transfer.
    pub snapshot_only: Vec<String>,
}

pub struct AccountingInputs<'a> {
    pub offered: &'a [String],
    pub offered_complete: bool,
    pub adopted: &'a [String],
    pub observed: &'a SuccessorObservation,
    /// The pre-handover snapshot, when a valid one was found.
    pub snapshot: Option<&'a HandoverSessionSnapshot>,
}

/// Where the successor proves a non-adopted id went: Ok(reason) when it serves or routes it,
/// Err(error) when it was expected to and did not, None when it has no evidence either way.
fn proven_outcome(
    observed: &SuccessorObservation,
    id: &str,
    kind: Option<SnapshotSessionKind>,
) -> Option<Result<RetainReason, String>> {
    if observed.routed_here.contains(id) {
        return Some(Ok(match kind {
            Some(SnapshotSessionKind::Remote) => RetainReason::RemoteSession,
            Some(SnapshotSessionKind::Paired) => RetainReason::PairedSession,
            _ => RetainReason::RetainedRoute,
        }));
    }
    if observed.routed_older.contains(id) {
        return Some(Ok(RetainReason::OlderPredecessorRoute));
    }
    if observed.remote_restored.contains(id) {
        return Some(Ok(RetainReason::DurableRemoteRestore));
    }
    if observed
        .keeper_attached
        .as_ref()
        .is_some_and(|attached| attached.contains(id))
    {
        return Some(Ok(RetainReason::KeeperOwned));
    }
    if observed.expected_routed.contains(id)
        || matches!(
            kind,
            Some(SnapshotSessionKind::Remote | SnapshotSessionKind::Paired)
        )
    {
        return Some(Err(observed.restore.route_error.clone().unwrap_or_else(
            || "no route to the predecessor serves it after commit".to_string(),
        )));
    }
    if observed.durable_remote.contains(id) {
        return Some(Err(observed.restore.restore_error.clone().unwrap_or_else(
            || "its durable remote record did not restore".to_string(),
        )));
    }
    None
}

pub fn account_sessions(inputs: &AccountingInputs<'_>) -> SessionAccounting {
    let kinds: HashMap<&str, SnapshotSessionKind> = inputs
        .snapshot
        .map(|snapshot| {
            snapshot
                .sessions
                .iter()
                .map(|session| (session.backend_session_id.as_str(), session.kind))
                .collect()
        })
        .unwrap_or_default();
    let offered: BTreeSet<&str> = inputs.offered.iter().map(String::as_str).collect();
    let adopted: BTreeSet<&str> = inputs.adopted.iter().map(String::as_str).collect();
    let keeper_unknown = inputs.observed.keeper_attached.is_none();
    let mut accounting = SessionAccounting {
        offered: offered.iter().map(|id| id.to_string()).collect(),
        offered_complete: inputs.offered_complete,
        adopted: adopted.iter().map(|id| id.to_string()).collect(),
        retained: Vec::new(),
        restore_failed: Vec::new(),
        lost: Vec::new(),
        unconfirmed: Vec::new(),
        snapshot_only: Vec::new(),
    };
    let snapshot_missing: BTreeSet<&str> = kinds
        .keys()
        .copied()
        .filter(|id| !offered.contains(id) && !adopted.contains(id))
        .collect();
    let offered_missing = offered.iter().copied().filter(|id| !adopted.contains(id));
    for (id, was_offered) in offered_missing
        .map(|id| (id, true))
        .chain(snapshot_missing.into_iter().map(|id| (id, false)))
    {
        let kind = kinds.get(id).copied();
        match proven_outcome(inputs.observed, id, kind) {
            Some(Ok(reason)) => accounting.retained.push(RetainedSession {
                backend_session_id: id.to_string(),
                reason,
            }),
            Some(Err(error)) => accounting.restore_failed.push(RestoreFailure {
                backend_session_id: id.to_string(),
                error,
            }),
            None => {
                let ownership_unknown =
                    keeper_unknown && matches!(kind, None | Some(SnapshotSessionKind::Keeper));
                let target = if ownership_unknown {
                    &mut accounting.unconfirmed
                } else if was_offered {
                    &mut accounting.lost
                } else if !inputs.offered_complete || kind == Some(SnapshotSessionKind::Routed) {
                    // A failed listing, or an older peer the predecessor's router could not reach,
                    // drops ids without proving they ended.
                    &mut accounting.unconfirmed
                } else {
                    &mut accounting.snapshot_only
                };
                target.push(id.to_string());
            }
        }
    }
    accounting
        .retained
        .sort_by(|a, b| a.backend_session_id.cmp(&b.backend_session_id));
    accounting
        .restore_failed
        .sort_by(|a, b| a.backend_session_id.cmp(&b.backend_session_id));
    accounting.unconfirmed.sort();
    accounting
}

/// The successor's durable account of a committed handover, beside the predecessor's snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoverAccountingRecord {
    pub generation_key: String,
    pub successor_pid: u32,
    /// From the snapshot; None when no valid snapshot was found.
    pub predecessor_pid: Option<u32>,
    pub recorded_at_unix_ms: u64,
    /// False when no snapshot for this generation and predecessor was found, so session kinds
    /// were unknown (PrepareHandover / --handover-from, or a failed snapshot write).
    pub snapshot_found: bool,
    #[serde(flatten)]
    pub sessions: SessionAccounting,
}

pub fn accounting_path(runtime_dir: &Path, generation_key: &str) -> PathBuf {
    runtime_dir.join(format!("handover-accounting-{generation_key}.json"))
}

/// The predecessor pid a legacy socket name carries (`legacy-<pid>-<disambiguator>.sock`).
pub fn legacy_socket_pid(legacy_socket_path: &Path) -> Option<u32> {
    legacy_socket_path
        .file_name()?
        .to_str()?
        .strip_prefix("legacy-")?
        .split('-')
        .next()?
        .parse()
        .ok()
}

/// The snapshot written for `generation_key` by the predecessor that owns `legacy_socket_path`;
/// None when absent, unreadable, or written by another generation or predecessor. Blocking.
pub fn read_session_snapshot(
    legacy_socket_path: &Path,
    generation_key: &str,
) -> Option<HandoverSessionSnapshot> {
    let runtime_dir = legacy_socket_path.parent()?;
    let predecessor_pid = legacy_socket_pid(legacy_socket_path)?;
    read_record::<HandoverSessionSnapshot>(&session_snapshot_path(runtime_dir, generation_key))
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "Ignoring an unreadable pre-handover session snapshot");
            None
        })
        .filter(|snapshot| {
            snapshot.generation_key == generation_key && snapshot.predecessor_pid == predecessor_pid
        })
}

/// Removes the snapshot of a handover that will not happen. Blocking.
pub fn remove_session_snapshot(runtime_dir: &Path, generation_key: &str) {
    let path = session_snapshot_path(runtime_dir, generation_key);
    if let Err(error) = std::fs::remove_file(&path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(%error, path = %path.display(), "Could not remove the pre-handover session snapshot");
        }
    }
}

/// A committed handover's accounting inputs, held until the successor's keeper pass finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAccounting {
    pub legacy_socket_path: PathBuf,
    pub offered: Vec<String>,
    pub offered_complete: bool,
    pub adopted: Vec<String>,
    pub observed: SuccessorObservation,
}

/// Builds and writes the accounting record beside `legacy_socket_path`, reading the predecessor's
/// snapshot and its retained route from there. Blocking.
pub fn write_session_accounting(
    pending: &PendingAccounting,
    generation_key: &str,
    now_unix_ms: u64,
) -> Result<HandoverAccountingRecord, String> {
    let legacy = pending.legacy_socket_path.as_path();
    let runtime_dir = legacy
        .parent()
        .ok_or_else(|| format!("{} has no runtime dir", legacy.display()))?;
    let snapshot = read_session_snapshot(legacy, generation_key);
    let mut observed = pending.observed.clone();
    observed.expected_routed.extend(
        crate::daemon::manifest::HandoverManifest::load_from_path(
            &legacy.with_file_name("handover_routes.json"),
        )
        .routes
        .into_iter()
        .filter(|route| route.legacy_socket_path == legacy)
        .flat_map(|route| route.sessions),
    );
    let sessions = account_sessions(&AccountingInputs {
        offered: &pending.offered,
        offered_complete: pending.offered_complete,
        adopted: &pending.adopted,
        observed: &observed,
        snapshot: snapshot.as_ref(),
    });
    let record = HandoverAccountingRecord {
        generation_key: generation_key.to_string(),
        successor_pid: std::process::id(),
        predecessor_pid: snapshot.as_ref().map(|snapshot| snapshot.predecessor_pid),
        recorded_at_unix_ms: now_unix_ms,
        snapshot_found: snapshot.is_some(),
        sessions,
    };
    write_record_atomic(&accounting_path(runtime_dir, generation_key), &record)?;
    Ok(record)
}

/// Successor, once its keeper pass finished after a committed handover: records which sessions it
/// adopted, which it serves another way and why, and which are lost or unconfirmed. A failure
/// costs only the record, never the commit, so it is logged.
pub(crate) async fn record_session_accounting(
    mut pending: PendingAccounting,
    keeper_attached: Option<HashSet<String>>,
) {
    pending.observed.keeper_attached = keeper_attached;
    let written = ferryx_foundation::blocking::run_blocking(move || {
        let Some(generation_key) = own_generation_key() else {
            return Ok(None);
        };
        write_session_accounting(
            &pending,
            &generation_key,
            crate::daemon::owner_admission::unix_now_ms(),
        )
        .map(Some)
        .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await;
    let record = match written {
        Ok(Some(record)) => record,
        Ok(None) => {
            tracing::info!("No generation key; handover session accounting not recorded");
            return;
        }
        Err(error) => {
            tracing::warn!(%error, "Could not record the handover session accounting");
            return;
        }
    };
    let sessions = &record.sessions;
    if !sessions.lost.is_empty() {
        tracing::error!(
            offered = sessions.offered.len(),
            adopted = sessions.adopted.len(),
            retained = sessions.retained.len(),
            lost = ?sessions.lost,
            "Recorded handover session accounting: sessions lost"
        );
    } else if !sessions.unconfirmed.is_empty()
        || !sessions.restore_failed.is_empty()
        || !sessions.offered_complete
    {
        tracing::warn!(
            offered = sessions.offered.len(),
            offered_complete = sessions.offered_complete,
            adopted = sessions.adopted.len(),
            retained = sessions.retained.len(),
            unconfirmed = ?sessions.unconfirmed,
            restore_failed = ?sessions.restore_failed,
            "Recorded handover session accounting: no session proven lost, some unconfirmed"
        );
    } else {
        tracing::info!(
            offered = sessions.offered.len(),
            adopted = sessions.adopted.len(),
            retained = sessions.retained.len(),
            snapshot_only = sessions.snapshot_only.len(),
            snapshot_found = record.snapshot_found,
            "Recorded handover session accounting: no session lost"
        );
    }
}

/// The generation key of an executable staged under `root`: the first path component below the
/// root. None when the executable is not strictly inside a generation dir of `root`.
pub fn generation_key_under(root: &Path, executable: &Path) -> Option<String> {
    let relative = executable.strip_prefix(root).ok()?;
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let mut components = relative.components();
    let key = match components.next()? {
        Component::Normal(name) => name.to_str()?.to_string(),
        _ => return None,
    };
    components.next()?;
    Some(key)
}

/// Check (a) of todo 8: the staged executable lies under the daemon runtime root, inside the
/// generation dir named by `generation_key`, and exists.
pub fn validate_staged_executable(
    root: &Path,
    executable: &Path,
    generation_key: &str,
) -> Result<(), String> {
    match generation_key_under(root, executable) {
        Some(key) if key == generation_key => {}
        Some(key) => {
            return Err(format!(
                "staged executable belongs to generation {key}, not {generation_key}"
            ))
        }
        None => {
            return Err(format!(
                "{} is not inside the daemon runtime root {}",
                executable.display(),
                root.display()
            ))
        }
    }
    if !executable.is_file() {
        return Err(format!(
            "staged executable {} does not exist",
            executable.display()
        ));
    }
    Ok(())
}

/// What a daemon started with plain `--daemon` does, decided from the request on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupRole {
    /// No request: an ordinary start.
    Ordinary,
    /// Run the existing `--handover-from` path against the predecessor's legacy socket.
    /// The request's expiry also bounds the transfer: a candidate that has not sent
    /// CommitHandover by then aborts and exits 0 (todo 8).
    Candidate {
        legacy_socket_path: PathBuf,
        expires_at_unix_ms: u64,
    },
    /// Invalid, expired or foreign request: exit 0 without taking any lock.
    Exit { reason: String },
}

pub fn startup_role(
    request: Result<Option<HandoverRequest>, String>,
    own_generation_key: Option<&str>,
    now_unix_ms: u64,
    start_time_of: &dyn Fn(u32) -> Option<u64>,
) -> StartupRole {
    let request = match request {
        Ok(None) => return StartupRole::Ordinary,
        Ok(Some(request)) => request,
        Err(reason) => return StartupRole::Exit { reason },
    };
    if now_unix_ms >= request.expires_at_unix_ms {
        return StartupRole::Exit {
            reason: "handover request expired".to_string(),
        };
    }
    if own_generation_key != Some(request.generation_key.as_str()) {
        return StartupRole::Exit {
            reason: format!(
                "handover request is for generation {}, this daemon is {own_generation_key:?}",
                request.generation_key
            ),
        };
    }
    if start_time_of(request.predecessor_pid) != Some(request.predecessor_start_time) {
        return StartupRole::Exit {
            reason: format!(
                "handover predecessor pid {} is no longer the process that wrote the request",
                request.predecessor_pid
            ),
        };
    }
    StartupRole::Candidate {
        legacy_socket_path: request.legacy_socket_path,
        expires_at_unix_ms: request.expires_at_unix_ms,
    }
}

/// Time left before a candidate's handover request expires. Checked before every pre-commit
/// step; once it is gone the candidate aborts (AbortHandover) and exits 0 instead of committing,
/// and the predecessor keeps serving everything.
pub(crate) fn pre_commit_remaining(
    expires_at_unix_ms: u64,
    now_unix_ms: u64,
) -> Result<Duration, String> {
    if now_unix_ms >= expires_at_unix_ms {
        return Err(format!(
            "handover request expired before commit ({now_unix_ms} >= {expires_at_unix_ms})"
        ));
    }
    Ok(Duration::from_millis(expires_at_unix_ms - now_unix_ms))
}

/// A HandoverCandidate admitted by a handover request exits 0 after any pre-commit failure,
/// expiry included, once the predecessor confirmed AbortHandover (the predecessor keeps
/// serving, and KeepAlive SuccessfulExit=false does not restart it). A legacy --handover-from
/// start, or an abort the predecessor did not confirm, stays an error exit.
pub(crate) fn candidate_exits_cleanly(admitted_by_request: bool, rolled_back: bool) -> bool {
    admitted_by_request && rolled_back
}

/// Reads the request in `runtime_dir`, removes it (it authorizes one start only) and decides the
/// startup role. Blocking.
pub fn take_startup_request(
    runtime_dir: &Path,
    own_generation_key: Option<&str>,
    now_unix_ms: u64,
    start_time_of: &dyn Fn(u32) -> Option<u64>,
) -> StartupRole {
    let read = read_record::<HandoverRequest>(&request_path(runtime_dir));
    if !matches!(read, Ok(None)) {
        remove_request(runtime_dir);
    }
    startup_role(read, own_generation_key, now_unix_ms, start_time_of)
}

/// Outcome of a candidate start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateStart {
    /// The successor generation's job was asked to start (exactly one bootstrap/kickstart/start).
    Started,
    /// Nothing was started; the predecessor keeps serving.
    Refused(String),
}

/// The one OS-job operation a candidate start may issue.
pub trait CandidateStarter {
    fn start_candidate(&self, request: &HandoverRequest) -> Result<CandidateStart, String>;
}

/// The request on disk authorizes the caller only when it is exactly the caller's own request and
/// the caller is the predecessor it names.
pub(crate) fn authorizes(
    on_disk: &HandoverRequest,
    expected: &HandoverRequest,
    caller_pid: u32,
) -> Result<(), String> {
    if on_disk.nonce != expected.nonce {
        return Err("handover request nonce does not match".to_string());
    }
    if on_disk.generation_key != expected.generation_key {
        return Err("handover request generation_key does not match".to_string());
    }
    if on_disk.predecessor_pid != caller_pid
        || on_disk.predecessor_pid != expected.predecessor_pid
        || on_disk.predecessor_start_time != expected.predecessor_start_time
    {
        return Err("handover request was written by another predecessor".to_string());
    }
    if on_disk != expected {
        return Err("handover request differs from the caller's own".to_string());
    }
    Ok(())
}

/// `start_handover_candidate` core: under the admission lock, re-read the request and start the
/// successor job only when it authorizes the caller. Owner state is deliberately ignored: the
/// owner is the caller. Blocking.
pub fn start_handover_candidate_with(
    runtime_dir: &Path,
    admission_lock: &Path,
    expected: &HandoverRequest,
    caller_pid: u32,
    starter: &dyn CandidateStarter,
    lock_deadline: Duration,
) -> Result<CandidateStart, String> {
    let _admission =
        acquire_admission_lock(admission_lock, lock_deadline).map_err(|e| e.to_string())?;
    let Some(on_disk) = read_record::<HandoverRequest>(&request_path(runtime_dir))? else {
        return Ok(CandidateStart::Refused(
            "no handover request on disk".to_string(),
        ));
    };
    if let Err(reason) = authorizes(&on_disk, expected, caller_pid) {
        return Ok(CandidateStart::Refused(reason));
    }
    starter.start_candidate(&on_disk)
}
