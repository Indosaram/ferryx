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
pub(crate) const REQUEST_FILE: &str = "handover-request.json";
/// How long a written request authorizes a candidate start.
pub(crate) const REQUEST_TTL_MS: u64 = 30_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HandoverRequest {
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
    pub(crate) fn new(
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
            nonce: nonce_bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
            expires_at_unix_ms: now_unix_ms.saturating_add(REQUEST_TTL_MS),
        }
    }
}

pub(crate) fn request_path(runtime_dir: &Path) -> PathBuf {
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
pub(crate) fn write_request(runtime_dir: &Path, request: &HandoverRequest) -> Result<(), String> {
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
pub(crate) const OUTCOME_ABORTED: &str = "HANDOVER_ABORTED";

/// What a request-admitted HandoverCandidate that did not take over leaves for the GUI that asked
/// for the upgrade. The GUI only learns "RequestUpgrade accepted"; the commit is decided later
/// between the candidate and the predecessor, so without this record a GUI cannot tell a busy
/// predecessor (retry later) from any other abort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CandidateOutcome {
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

pub(crate) fn outcome_path(runtime_dir: &Path, generation_key: &str) -> PathBuf {
    runtime_dir.join(format!("handover-outcome-{generation_key}.json"))
}

/// Writes the outcome atomically with mode 0600. Blocking.
pub(crate) fn write_outcome(runtime_dir: &Path, outcome: &CandidateOutcome) -> Result<(), String> {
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
    let (Some(runtime_dir), Some(generation_key)) =
        (legacy_socket_path.parent().map(Path::to_path_buf), own_generation_key())
    else {
        tracing::warn!(code, "No runtime dir or generation key to record the handover outcome under");
        return;
    };
    let outcome = CandidateOutcome {
        generation_key,
        code: code.to_string(),
        request_expires_at_unix_ms,
    };
    let written = crate::ipc::run_blocking(move || {
        write_outcome(&runtime_dir, &outcome).map_err(crate::ipc::IpcError::internal)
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
pub(crate) fn take_outcome(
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
        && outcome.request_expires_at_unix_ms >= requested_at_unix_ms.saturating_add(REQUEST_TTL_MS))
        .then_some(outcome)
}

/// Where a backend session lived on the predecessor when its pre-handover snapshot was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SnapshotSessionKind {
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
pub(crate) struct SnapshotSession {
    pub backend_session_id: String,
    pub kind: SnapshotSessionKind,
}

/// The predecessor's backend session ids, written right before it starts the successor's job, so
/// a handover that crashes midway still leaves the before-list next to its outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HandoverSessionSnapshot {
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
    pub(crate) fn new(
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
                kind: kind_of.get(id.as_str()).copied().unwrap_or(SnapshotSessionKind::Routed),
            })
            .collect();
        Self { generation_key, predecessor_pid, predecessor_epoch, taken_at_unix_ms, sessions }
    }
}

pub(crate) fn session_snapshot_path(runtime_dir: &Path, generation_key: &str) -> PathBuf {
    runtime_dir.join(format!("handover-sessions-{generation_key}.json"))
}

/// Writes the snapshot atomically with mode 0600. Blocking.
pub(crate) fn write_session_snapshot(
    runtime_dir: &Path,
    snapshot: &HandoverSessionSnapshot,
) -> Result<(), String> {
    write_record_atomic(&session_snapshot_path(runtime_dir, &snapshot.generation_key), snapshot)
}

/// Why an offered session that the successor did not adopt over the handover socket is not lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum RetainReason {
    /// An SSH/remote session the predecessor keeps serving on its legacy socket.
    RemoteSession,
    /// A paired-host session the predecessor keeps serving on its legacy socket.
    PairedSession,
    /// In this handover's retained route, of a kind the snapshot does not name.
    RetainedRoute,
    /// Served through an older predecessor's route, which the successor adopts.
    OlderPredecessorRoute,
    /// Owned by the PTY keeper; the successor reattaches it at keeper startup.
    KeeperOwned,
    /// Restored by the successor from the durable remote-session snapshot.
    DurableRemoteRestore,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RetainedSession {
    pub backend_session_id: String,
    pub reason: RetainReason,
}

/// What the successor can prove about every backend session the predecessor offered. Every
/// offered id is in exactly one of `adopted`, `retained` or `lost`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionAccounting {
    /// The predecessor's session list as the successor read it before the transfer.
    pub offered: Vec<String>,
    /// Adopted over the handover socket.
    pub adopted: Vec<String>,
    pub retained: Vec<RetainedSession>,
    /// Offered, but neither adopted nor retained for any known reason.
    pub lost: Vec<String>,
    /// In the pre-handover snapshot but no longer offered: ended (or vanished) before the
    /// transfer started. Reported, never counted as lost.
    pub snapshot_only: Vec<String>,
}

/// Everything the successor knows about where an offered session went.
pub(crate) struct AccountingInputs<'a> {
    pub offered: &'a [String],
    pub adopted: &'a [String],
    /// Ids in the route the predecessor persisted for this handover's legacy socket.
    pub this_route: &'a HashSet<String>,
    /// Ids in routes of other (older) predecessors.
    pub other_routes: &'a HashSet<String>,
    /// Backend ids in the durable remote-session snapshot.
    pub durable_remote: &'a HashSet<String>,
    /// The pre-handover snapshot, when one was found.
    pub snapshot: Option<&'a HandoverSessionSnapshot>,
}

pub(crate) fn account_sessions(inputs: &AccountingInputs<'_>) -> SessionAccounting {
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
    let offered: BTreeSet<&String> = inputs.offered.iter().collect();
    let adopted: BTreeSet<&String> = inputs.adopted.iter().collect();
    let mut retained = Vec::new();
    let mut lost = Vec::new();
    for id in offered.iter().copied().filter(|id| !adopted.contains(id)) {
        let kind = kinds.get(id.as_str()).copied();
        let reason = if inputs.this_route.contains(id) {
            Some(match kind {
                Some(SnapshotSessionKind::Remote) => RetainReason::RemoteSession,
                Some(SnapshotSessionKind::Paired) => RetainReason::PairedSession,
                _ => RetainReason::RetainedRoute,
            })
        } else if inputs.other_routes.contains(id) {
            Some(RetainReason::OlderPredecessorRoute)
        } else if kind == Some(SnapshotSessionKind::Keeper) {
            Some(RetainReason::KeeperOwned)
        } else if inputs.durable_remote.contains(id) {
            Some(RetainReason::DurableRemoteRestore)
        } else {
            None
        };
        match reason {
            Some(reason) => retained.push(RetainedSession { backend_session_id: id.clone(), reason }),
            None => lost.push(id.clone()),
        }
    }
    let snapshot_only = kinds
        .keys()
        .filter(|id| !offered.iter().any(|offered| offered.as_str() == **id))
        .map(|id| id.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    SessionAccounting {
        offered: offered.into_iter().cloned().collect(),
        adopted: adopted.into_iter().cloned().collect(),
        retained,
        lost,
        snapshot_only,
    }
}

/// The successor's durable account of a committed handover, beside the predecessor's snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HandoverAccountingRecord {
    pub generation_key: String,
    pub successor_pid: u32,
    /// From the snapshot; None when no snapshot was found.
    pub predecessor_pid: Option<u32>,
    pub recorded_at_unix_ms: u64,
    /// False when no pre-handover snapshot was found, so session kinds were unknown.
    pub snapshot_found: bool,
    #[serde(flatten)]
    pub sessions: SessionAccounting,
}

pub(crate) fn accounting_path(runtime_dir: &Path, generation_key: &str) -> PathBuf {
    runtime_dir.join(format!("handover-accounting-{generation_key}.json"))
}

/// Builds and writes the accounting record from the files beside `legacy_socket_path`: the
/// predecessor's snapshot for `generation_key` and its handover route manifest. Blocking.
pub(crate) fn write_session_accounting(
    legacy_socket_path: &Path,
    generation_key: &str,
    offered: &[String],
    adopted: &[String],
    durable_remote: &HashSet<String>,
    now_unix_ms: u64,
) -> Result<HandoverAccountingRecord, String> {
    let runtime_dir = legacy_socket_path
        .parent()
        .ok_or_else(|| format!("{} has no runtime dir", legacy_socket_path.display()))?;
    let snapshot = read_record::<HandoverSessionSnapshot>(&session_snapshot_path(runtime_dir, generation_key))
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "Ignoring an unreadable pre-handover session snapshot");
            None
        })
        .filter(|snapshot| snapshot.generation_key == generation_key);
    let manifest = crate::daemon::manifest::HandoverManifest::load_from_path(
        &legacy_socket_path.with_file_name("handover_routes.json"),
    );
    let (mut this_route, mut other_routes) = (HashSet::new(), HashSet::new());
    for route in manifest.routes {
        let target = if route.legacy_socket_path == legacy_socket_path { &mut this_route } else { &mut other_routes };
        target.extend(route.sessions);
    }
    let sessions = account_sessions(&AccountingInputs {
        offered,
        adopted,
        this_route: &this_route,
        other_routes: &other_routes,
        durable_remote,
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

/// Successor, right after a committed handover: records which offered sessions it adopted, which
/// stayed with the predecessor and why, and which are lost. A failure costs only the record,
/// never the commit, so it is logged.
pub(crate) async fn record_session_accounting(
    legacy_socket_path: &Path,
    offered: Vec<String>,
    adopted: Vec<String>,
    durable_remote: HashSet<String>,
) {
    let legacy_socket_path = legacy_socket_path.to_path_buf();
    let written = crate::ipc::run_blocking(move || {
        let Some(generation_key) = own_generation_key() else {
            return Ok(None);
        };
        write_session_accounting(
            &legacy_socket_path,
            &generation_key,
            &offered,
            &adopted,
            &durable_remote,
            crate::daemon::owner_admission::unix_now_ms(),
        )
        .map(Some)
        .map_err(crate::ipc::IpcError::internal)
    })
    .await;
    match written {
        Ok(Some(record)) if record.sessions.lost.is_empty() => tracing::info!(
            offered = record.sessions.offered.len(),
            adopted = record.sessions.adopted.len(),
            retained = record.sessions.retained.len(),
            snapshot_only = record.sessions.snapshot_only.len(),
            "Recorded handover session accounting: no session lost"
        ),
        Ok(Some(record)) => tracing::error!(
            offered = record.sessions.offered.len(),
            adopted = record.sessions.adopted.len(),
            retained = record.sessions.retained.len(),
            lost = ?record.sessions.lost,
            "Recorded handover session accounting: sessions lost"
        ),
        Ok(None) => tracing::info!("No generation key; handover session accounting not recorded"),
        Err(error) => tracing::warn!(%error, "Could not record the handover session accounting"),
    }
}

/// The generation key of an executable staged under `root`: the first path component below the
/// root. None when the executable is not strictly inside a generation dir of `root`.
pub(crate) fn generation_key_under(root: &Path, executable: &Path) -> Option<String> {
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
pub(crate) fn validate_staged_executable(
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
        return Err(format!("staged executable {} does not exist", executable.display()));
    }
    Ok(())
}

/// What a daemon started with plain `--daemon` does, decided from the request on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartupRole {
    /// No request: an ordinary start.
    Ordinary,
    /// Run the existing `--handover-from` path against the predecessor's legacy socket.
    /// The request's expiry also bounds the transfer: a candidate that has not sent
    /// CommitHandover by then aborts and exits 0 (todo 8).
    Candidate { legacy_socket_path: PathBuf, expires_at_unix_ms: u64 },
    /// Invalid, expired or foreign request: exit 0 without taking any lock.
    Exit { reason: String },
}

pub(crate) fn startup_role(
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
pub(crate) fn pre_commit_remaining(expires_at_unix_ms: u64, now_unix_ms: u64) -> Result<Duration, String> {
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
pub(crate) fn take_startup_request(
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
pub(crate) enum CandidateStart {
    /// The successor generation's job was asked to start (exactly one bootstrap/kickstart/start).
    Started,
    /// Nothing was started; the predecessor keeps serving.
    Refused(String),
}

/// The one OS-job operation a candidate start may issue.
pub(crate) trait CandidateStarter {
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
pub(crate) fn start_handover_candidate_with(
    runtime_dir: &Path,
    admission_lock: &Path,
    expected: &HandoverRequest,
    caller_pid: u32,
    starter: &dyn CandidateStarter,
    lock_deadline: Duration,
) -> Result<CandidateStart, String> {
    let _admission = acquire_admission_lock(admission_lock, lock_deadline).map_err(|e| e.to_string())?;
    let Some(on_disk) = read_record::<HandoverRequest>(&request_path(runtime_dir))? else {
        return Ok(CandidateStart::Refused("no handover request on disk".to_string()));
    };
    if let Err(reason) = authorizes(&on_disk, expected, caller_pid) {
        return Ok(CandidateStart::Refused(reason));
    }
    starter.start_candidate(&on_disk)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const KEY: &str = "2026.1013.2-0a1b2c3d";

    fn request(dir: &Path, pid: u32, start_time: u64, now: u64) -> HandoverRequest {
        HandoverRequest::new(
            dir.join("legacy-1.sock"),
            pid,
            start_time,
            7,
            KEY.to_string(),
            dir.join(format!("daemon-runtime/{KEY}/ferryx")),
            now,
        )
    }

    #[derive(Default)]
    struct CountingStarter {
        calls: RefCell<Vec<String>>,
    }

    impl CandidateStarter for CountingStarter {
        fn start_candidate(&self, request: &HandoverRequest) -> Result<CandidateStart, String> {
            self.calls.borrow_mut().push(request.generation_key.clone());
            Ok(CandidateStart::Started)
        }
    }

    #[test]
    fn session_snapshot_classifies_listed_ids_by_component_sorted_and_deduplicated() {
        let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let snapshot = HandoverSessionSnapshot::new(
            KEY.to_string(),
            41,
            7,
            1_000,
            &ids(&["remote-1", "local-2", "routed-9", "local-1", "local-1"]),
            &[
                (SnapshotSessionKind::Local, ids(&["local-1", "local-2"])),
                (SnapshotSessionKind::Keeper, ids(&["keeper-1"])),
                (SnapshotSessionKind::Remote, ids(&["remote-1"])),
                (SnapshotSessionKind::Paired, Vec::new()),
            ],
        );
        let kinds: Vec<(&str, SnapshotSessionKind)> = snapshot
            .sessions
            .iter()
            .map(|session| (session.backend_session_id.as_str(), session.kind))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("keeper-1", SnapshotSessionKind::Keeper),
                ("local-1", SnapshotSessionKind::Local),
                ("local-2", SnapshotSessionKind::Local),
                ("remote-1", SnapshotSessionKind::Remote),
                ("routed-9", SnapshotSessionKind::Routed),
            ]
        );
    }

    #[allow(clippy::type_complexity)]
    fn accounting_fixture() -> (Vec<String>, Vec<String>, HashSet<String>, HashSet<String>, HashSet<String>, HandoverSessionSnapshot) {
        let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let set = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<HashSet<_>>();
        let snapshot = HandoverSessionSnapshot::new(
            KEY.to_string(),
            41,
            7,
            1_000,
            &ids(&["local-1", "local-2", "local-gone", "exited-early", "remote-1", "paired-1", "keeper-1", "routed-1", "mystery"]),
            &[
                (SnapshotSessionKind::Local, ids(&["local-1", "local-2", "local-gone", "exited-early"])),
                (SnapshotSessionKind::Keeper, ids(&["keeper-1"])),
                (SnapshotSessionKind::Remote, ids(&["remote-1"])),
                (SnapshotSessionKind::Paired, ids(&["paired-1"])),
            ],
        );
        (
            // `exited-early` ended between the snapshot and the transfer.
            ids(&["local-2", "local-1", "local-gone", "remote-1", "paired-1", "keeper-1", "routed-1", "durable-1", "mystery", "local-1"]),
            ids(&["local-1", "local-2"]),
            set(&["remote-1", "paired-1", "mystery"]),
            set(&["routed-1"]),
            set(&["durable-1"]),
            snapshot,
        )
    }

    #[test]
    fn session_accounting_splits_offered_into_adopted_retained_and_lost() {
        let (offered, adopted, this_route, other_routes, durable_remote, snapshot) = accounting_fixture();
        let accounting = account_sessions(&AccountingInputs {
            offered: &offered,
            adopted: &adopted,
            this_route: &this_route,
            other_routes: &other_routes,
            durable_remote: &durable_remote,
            snapshot: Some(&snapshot),
        });
        assert_eq!(
            accounting.offered,
            ["durable-1", "keeper-1", "local-1", "local-2", "local-gone", "mystery", "paired-1", "remote-1", "routed-1"]
        );
        assert_eq!(accounting.adopted, ["local-1", "local-2"]);
        let retained: Vec<(&str, RetainReason)> = accounting
            .retained
            .iter()
            .map(|session| (session.backend_session_id.as_str(), session.reason))
            .collect();
        assert_eq!(
            retained,
            vec![
                ("durable-1", RetainReason::DurableRemoteRestore),
                ("keeper-1", RetainReason::KeeperOwned),
                ("mystery", RetainReason::RetainedRoute),
                ("paired-1", RetainReason::PairedSession),
                ("remote-1", RetainReason::RemoteSession),
                ("routed-1", RetainReason::OlderPredecessorRoute),
            ]
        );
        assert_eq!(accounting.lost, ["local-gone"], "a local PTY neither adopted nor retained is lost");
        assert_eq!(accounting.snapshot_only, ["exited-early"], "an id that ended before the transfer is not lost");

        // Without a snapshot the kinds are unknown: route members are still retained, a keeper
        // session can no longer be credited and is reported lost rather than assumed safe.
        let accounting = account_sessions(&AccountingInputs {
            offered: &offered,
            adopted: &adopted,
            this_route: &this_route,
            other_routes: &other_routes,
            durable_remote: &durable_remote,
            snapshot: None,
        });
        assert_eq!(accounting.lost, ["keeper-1", "local-gone"]);
        assert!(accounting.snapshot_only.is_empty());
        assert!(accounting
            .retained
            .iter()
            .any(|session| session.backend_session_id == "remote-1" && session.reason == RetainReason::RetainedRoute));
    }

    #[test]
    fn session_accounting_record_is_written_beside_the_legacy_socket_with_camel_case_fields() {
        let dir = tempfile::tempdir().unwrap();
        let (offered, adopted, this_route, other_routes, durable_remote, snapshot) = accounting_fixture();
        let legacy = dir.path().join("legacy-41-1.sock");
        write_session_snapshot(dir.path(), &snapshot).unwrap();
        crate::daemon::manifest::HandoverManifest {
            routes: vec![
                crate::daemon::manifest::HandoverRoute {
                    legacy_socket_path: legacy.clone(),
                    sessions: this_route.into_iter().collect(),
                },
                crate::daemon::manifest::HandoverRoute {
                    legacy_socket_path: dir.path().join("legacy-7-1.sock"),
                    sessions: other_routes.into_iter().collect(),
                },
            ],
        }
        .save_to_path(&dir.path().join("handover_routes.json"))
        .unwrap();

        let record = write_session_accounting(&legacy, KEY, &offered, &adopted, &durable_remote, 5_000).unwrap();
        assert!(record.snapshot_found);
        assert_eq!(record.predecessor_pid, Some(41));
        assert_eq!(record.successor_pid, std::process::id());
        assert_eq!(record.sessions.lost, ["local-gone"]);

        let path = accounting_path(dir.path(), KEY);
        assert_eq!(path.file_name().unwrap(), format!("handover-accounting-{KEY}.json").as_str());
        let on_disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk["generationKey"], KEY);
        assert_eq!(on_disk["predecessorPid"], 41);
        assert_eq!(on_disk["recordedAtUnixMs"], 5_000);
        assert_eq!(on_disk["snapshotFound"], true);
        assert_eq!(on_disk["adopted"], serde_json::json!(["local-1", "local-2"]));
        assert_eq!(on_disk["lost"], serde_json::json!(["local-gone"]));
        assert_eq!(on_disk["snapshotOnly"], serde_json::json!(["exited-early"]));
        assert_eq!(on_disk["offered"].as_array().unwrap().len(), 9);
        assert!(on_disk["retained"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!({"backendSessionId": "keeper-1", "reason": "keeperOwned"})));
        let read: Option<HandoverAccountingRecord> = read_record(&path).unwrap();
        assert_eq!(read, Some(record));

        let snapshot_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(session_snapshot_path(dir.path(), KEY)).unwrap()).unwrap();
        assert_eq!(snapshot_json["predecessorPid"], 41);
        assert_eq!(
            snapshot_json["sessions"][0],
            serde_json::json!({"backendSessionId": "exited-early", "kind": "local"})
        );
    }

    #[test]
    fn session_accounting_without_a_snapshot_still_records_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy-41-1.sock");
        let offered = vec!["local-1".to_string(), "local-2".to_string()];
        let record =
            write_session_accounting(&legacy, KEY, &offered, &offered[..1], &HashSet::new(), 1).unwrap();
        assert!(!record.snapshot_found);
        assert_eq!(record.predecessor_pid, None);
        assert_eq!(record.sessions.lost, ["local-2"]);
        assert!(accounting_path(dir.path(), KEY).exists());
    }

    #[test]
    fn take_outcome_returns_the_current_attempts_record_once_and_ignores_an_older_one() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = |expires| CandidateOutcome {
            generation_key: KEY.to_string(),
            code: crate::daemon::handover::HANDOVER_BUSY.to_string(),
            request_expires_at_unix_ms: expires,
        };
        write_outcome(dir.path(), &outcome(1_000)).unwrap();
        assert_eq!(take_outcome(dir.path(), KEY, 2_000), None, "a record from before the request");
        assert!(!outcome_path(dir.path(), KEY).exists(), "the stale record is removed");

        // Written for a request received after 2_000 - REQUEST_TTL_MS but before 2_000: its expiry
        // falls inside (requested_at, requested_at + TTL), so it is an earlier request's record.
        for expires in [2_001, 2_000 + REQUEST_TTL_MS - 1] {
            write_outcome(dir.path(), &outcome(expires)).unwrap();
            assert_eq!(take_outcome(dir.path(), KEY, 2_000), None, "expires {expires} predates the request");
            assert!(!outcome_path(dir.path(), KEY).exists(), "the stale record is removed");
        }

        write_outcome(dir.path(), &outcome(32_000)).unwrap();
        assert_eq!(take_outcome(dir.path(), "other-key", 2_000), None);
        assert_eq!(take_outcome(dir.path(), KEY, 2_000), Some(outcome(32_000)));
        assert_eq!(take_outcome(dir.path(), KEY, 2_000), None, "a record is consumed once");
    }

    #[test]
    fn handover_request_has_a_fresh_32_byte_nonce_and_a_30s_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let a = request(dir.path(), 1, 2, 1_000);
        let b = request(dir.path(), 1, 2, 1_000);
        assert_eq!(a.nonce.len(), 64);
        assert!(a.nonce.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a.nonce, b.nonce);
        assert_eq!(a.expires_at_unix_ms, 31_000);
    }

    #[cfg(unix)]
    #[test]
    fn handover_request_is_written_mode_0600_and_round_trips() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let written = request(dir.path(), 11, 22, 0);
        write_request(dir.path(), &written).unwrap();
        let mode = std::fs::metadata(request_path(dir.path())).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let read: Option<HandoverRequest> = read_record(&request_path(dir.path())).unwrap();
        assert_eq!(read, Some(written));
    }

    #[test]
    fn staged_executable_must_be_inside_its_generation_dir_under_the_runtime_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("daemon-runtime");
        let exe = root.join(KEY).join("ferryx");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"x").unwrap();
        assert_eq!(validate_staged_executable(&root, &exe, KEY), Ok(()));
        assert!(validate_staged_executable(&root, &exe, "2026.1012.1-ffee0011").is_err());
        assert!(validate_staged_executable(&root, &dir.path().join("ferryx"), KEY).is_err());
        assert!(validate_staged_executable(&root, &root.join(KEY).join("../x/ferryx"), KEY).is_err());
        assert!(validate_staged_executable(&root, &root.join(KEY), KEY).is_err(), "the dir itself is not an executable inside it");
        assert!(validate_staged_executable(&root, &root.join(KEY).join("missing"), KEY).is_err());
        let bundle = root.join(KEY).join("Ferryx Daemon.app/Contents/MacOS/ferryx");
        assert_eq!(generation_key_under(&root, &bundle).as_deref(), Some(KEY));
    }

    #[test]
    fn startup_role_is_candidate_only_for_an_unexpired_own_generation_request_of_a_live_predecessor() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path(), 4242, 99, 1_000);
        let alive = |pid: u32| (pid == 4242).then_some(99);
        assert_eq!(
            startup_role(Ok(Some(req.clone())), Some(KEY), 2_000, &alive),
            StartupRole::Candidate {
                legacy_socket_path: req.legacy_socket_path.clone(),
                expires_at_unix_ms: req.expires_at_unix_ms,
            }
        );
        assert_eq!(startup_role(Ok(None), Some(KEY), 2_000, &alive), StartupRole::Ordinary);
    }

    #[test]
    fn expired_request_exits_zero() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path(), 4242, 99, 1_000);
        let alive = |pid: u32| (pid == 4242).then_some(99);
        assert!(matches!(
            startup_role(Ok(Some(req.clone())), Some(KEY), req.expires_at_unix_ms, &alive),
            StartupRole::Exit { .. }
        ));
    }

    #[test]
    fn wrong_generation_key_exits_zero() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path(), 4242, 99, 1_000);
        let alive = |pid: u32| (pid == 4242).then_some(99);
        assert!(matches!(startup_role(Ok(Some(req.clone())), Some("other-00000000"), 2_000, &alive), StartupRole::Exit { .. }));
        assert!(matches!(startup_role(Ok(Some(req)), None, 2_000, &alive), StartupRole::Exit { .. }));
    }

    #[test]
    fn predecessor_identity_mismatch_exits_zero() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path(), 4242, 99, 1_000);
        let reused_pid = |pid: u32| (pid == 4242).then_some(100);
        let dead = |_pid: u32| None;
        assert!(matches!(startup_role(Ok(Some(req.clone())), Some(KEY), 2_000, &reused_pid), StartupRole::Exit { .. }));
        assert!(matches!(startup_role(Ok(Some(req)), Some(KEY), 2_000, &dead), StartupRole::Exit { .. }));
        assert!(matches!(startup_role(Err("malformed".into()), Some(KEY), 2_000, &dead), StartupRole::Exit { .. }));
    }

    #[test]
    fn take_startup_request_consumes_the_file_in_every_case() {
        let dir = tempfile::tempdir().unwrap();
        let alive = |pid: u32| (pid == 4242).then_some(99);
        let req = request(dir.path(), 4242, 99, 1_000);
        write_request(dir.path(), &req).unwrap();
        assert!(matches!(take_startup_request(dir.path(), Some(KEY), 2_000, &alive), StartupRole::Candidate { .. }));
        assert!(!request_path(dir.path()).exists());
        write_request(dir.path(), &req).unwrap();
        assert!(matches!(take_startup_request(dir.path(), Some(KEY), u64::MAX, &alive), StartupRole::Exit { .. }));
        assert!(!request_path(dir.path()).exists(), "an invalid request is deleted");
        std::fs::write(request_path(dir.path()), b"not json").unwrap();
        assert!(matches!(take_startup_request(dir.path(), Some(KEY), 2_000, &alive), StartupRole::Exit { .. }));
        assert!(!request_path(dir.path()).exists(), "a malformed request is deleted");
        assert_eq!(take_startup_request(dir.path(), Some(KEY), 2_000, &alive), StartupRole::Ordinary);
    }

    #[test]
    fn start_handover_candidate_with_a_matching_request_starts_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path(), 4242, 99, 1_000);
        write_request(dir.path(), &req).unwrap();
        let starter = CountingStarter::default();
        let lock = dir.path().join("admission.lock");
        let outcome = start_handover_candidate_with(dir.path(), &lock, &req, 4242, &starter, Duration::from_secs(1)).unwrap();
        assert_eq!(outcome, CandidateStart::Started);
        assert_eq!(starter.calls.borrow().len(), 1);
    }

    #[test]
    fn start_handover_candidate_with_a_mismatched_nonce_starts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path(), 4242, 99, 1_000);
        write_request(dir.path(), &req).unwrap();
        let mut forged = req.clone();
        forged.nonce = "00".repeat(32);
        let starter = CountingStarter::default();
        let lock = dir.path().join("admission.lock");
        let outcome = start_handover_candidate_with(dir.path(), &lock, &forged, 4242, &starter, Duration::from_secs(1)).unwrap();
        assert!(matches!(outcome, CandidateStart::Refused(_)));
        assert!(starter.calls.borrow().is_empty());
    }

    #[test]
    fn start_handover_candidate_for_a_request_written_by_another_pid_starts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let req = request(dir.path(), 5151, 99, 1_000);
        write_request(dir.path(), &req).unwrap();
        let starter = CountingStarter::default();
        let lock = dir.path().join("admission.lock");
        let outcome = start_handover_candidate_with(dir.path(), &lock, &req, 4242, &starter, Duration::from_secs(1)).unwrap();
        assert!(matches!(outcome, CandidateStart::Refused(_)));
        assert!(starter.calls.borrow().is_empty());
        std::fs::remove_file(request_path(dir.path())).unwrap();
        let outcome = start_handover_candidate_with(dir.path(), &lock, &req, 5151, &starter, Duration::from_secs(1)).unwrap();
        assert!(matches!(outcome, CandidateStart::Refused(_)), "no request on disk authorizes nothing");
        assert!(starter.calls.borrow().is_empty());
    }
}
