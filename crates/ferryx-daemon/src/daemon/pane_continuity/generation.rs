//! Whether a daemon that does not keep pane continuity ran since the records were written, which
//! makes them too old to restore panes from on their own.
//!
//! Three pieces of evidence cover a cold start: a crash log start line without [`LOG_TOKEN`]
//! (only the crash supervisor writes them), a `remote_sessions.json` that differs from the
//! stamp this daemon leaves in the records header after each of its own writes, and an
//! `owner.json` without the continuity mark, written after the records by a daemon of another
//! epoch. Every release since
//! admission records exist writes that file, but Linux and macOS clear it with the runtime
//! directory at reboot, where only the first two remain. A handover shows
//! it through the predecessor's epoch, which only a continuity daemon puts in that header.
//!
//! [`open_generation`] reads the evidence before this start overwrites any of it, and records
//! what it found in the same update that stamps the header, so a crash cannot lose it.

use super::store::{
    PaneContinuity, PaneContinuityStore, PaneProcess, PaneRecords, PaneRecordsHeader, PaneState,
    PaneStoreError,
};
use crate::daemon::handover::{HandoverManager, HandoverStatus};
use crate::daemon::protocol::PaneContinuityState;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    convert::Infallible,
    io::Read as _,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Carried by the crash log start and restart lines of a daemon that keeps pane continuity.
const LOG_TOKEN: &str = "continuity=1";
/// The record reason for a pane that must not be restored automatically because of a gap.
pub const OLDER_VERSION_RAN: &str = "olderVersionRan";
/// How often a successor looks for a draining predecessor that has exited.
const PREDECESSOR_EXIT_POLL: Duration = Duration::from_secs(5);

/// What the header remembers about `remote_sessions.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStamp {
    pub digest: String,
    pub mtime_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSessionsFile {
    Missing,
    Present(FileStamp),
    Unreadable,
}

/// How this daemon started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonStart {
    Cold,
    /// `predecessor_epoch` is the one its handshake reported; 0 when none was seen.
    Handover {
        predecessor_epoch: u64,
    },
}

#[derive(Debug)]
pub struct GenerationEvidence<'a> {
    /// The header as the previous daemon left it.
    pub header: &'a PaneRecordsHeader,
    pub start: DaemonStart,
    /// The crash log has a start without [`LOG_TOKEN`], or `owner.json` names another daemon,
    /// newer than the records.
    pub older_start_logged: bool,
    pub remote_sessions: &'a RemoteSessionsFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationGap {
    None,
    /// Cold start: lost panes are interrupted instead of restored.
    OlderVersionRan,
    /// Handover: the stored layouts are discarded, and every pane that was neither adopted nor
    /// routed is never restored.
    OlderVersionHandedOver,
}

pub fn decide(evidence: &GenerationEvidence<'_>) -> GenerationGap {
    let header = evidence.header;
    match evidence.start {
        DaemonStart::Handover { predecessor_epoch } => {
            if predecessor_epoch == header.daemon_epoch {
                GenerationGap::None
            } else {
                GenerationGap::OlderVersionHandedOver
            }
        }
        DaemonStart::Cold => {
            // A header no daemon stamped expects nothing, and a draining predecessor may write
            // the file at any time.
            let expects_file = header.daemon_epoch != 0 && header.draining_predecessors.is_empty();
            let stamped = header
                .remote_sessions_digest
                .as_deref()
                .zip(header.remote_sessions_mtime_ms);
            let matches_header = match evidence.remote_sessions {
                RemoteSessionsFile::Missing => stamped.is_none(),
                RemoteSessionsFile::Present(file) => {
                    stamped == Some((file.digest.as_str(), file.mtime_ms))
                }
                RemoteSessionsFile::Unreadable => false,
            };
            if evidence.older_start_logged || (expects_file && !matches_header) {
                GenerationGap::OlderVersionRan
            } else {
                GenerationGap::None
            }
        }
    }
}

/// The `owner.json` the previous daemon left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviousOwner {
    pub epoch: u64,
    pub modified_ms: u64,
}

/// The record an older build left, if any. Blocking; call it before this daemon publishes its own.
pub fn read_previous_owner(path: &Path) -> Option<PreviousOwner> {
    let modified_ms = epoch_ms(std::fs::metadata(path).ok()?.modified().ok()?);
    match crate::daemon::owner_admission::read_record::<
        crate::daemon::owner_admission::PublishedOwner,
    >(path)
    {
        // A marked record may be newer than the records: its daemon can die before stamping them,
        // so it carries the older record it replaced.
        Ok(published) => published.and_then(|published| {
            if published.owner.continuity {
                published.unmarked
            } else {
                Some(PreviousOwner {
                    epoch: published.owner.epoch,
                    modified_ms,
                })
            }
        }),
        Err(error) => {
            tracing::warn!(%error, "Could not read the previous owner record");
            None
        }
    }
}

/// Whether the crash log holds a `start` or `restart` line newer than `since_ms` without
/// [`LOG_TOKEN`]. Lines of any other shape are skipped.
pub fn older_start_logged(log: &str, since_ms: u64) -> bool {
    log.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let Some(ts) = fields
            .next()
            .and_then(|field| field.strip_prefix("ts="))
            .and_then(|ts| ts.parse::<u64>().ok())
        else {
            return false;
        };
        matches!(fields.next(), Some("event=start" | "event=restart"))
            && ts > since_ms
            && !fields.any(|field| field == LOG_TOKEN)
    })
}

fn epoch_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// Blocking.
pub fn read_remote_sessions(path: &Path) -> RemoteSessionsFile {
    let read = || -> std::io::Result<FileStamp> {
        let mut file = std::fs::File::open(path)?;
        let mtime_ms = epoch_ms(file.metadata()?.modified()?);
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let digest = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(FileStamp { digest, mtime_ms })
    };
    match read() {
        Ok(stamp) => RemoteSessionsFile::Present(stamp),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => RemoteSessionsFile::Missing,
        Err(error) => {
            tracing::warn!(
                %error,
                path = %path.display(),
                "Could not read the remote session file"
            );
            RemoteSessionsFile::Unreadable
        }
    }
}

/// An unreadable file keeps the previous stamp, which it then fails to match.
fn stamp_header(header: &mut PaneRecordsHeader, file: RemoteSessionsFile) {
    let stamp = match file {
        RemoteSessionsFile::Present(stamp) => Some(stamp),
        RemoteSessionsFile::Missing => None,
        RemoteSessionsFile::Unreadable => return,
    };
    header.remote_sessions_mtime_ms = stamp.as_ref().map(|stamp| stamp.mtime_ms);
    header.remote_sessions_digest = stamp.map(|stamp| stamp.digest);
}

/// Marks the records a gap makes unsafe to restore. `held` are the sessions this daemon adopted
/// or routes to an older generation.
fn mark_gap(
    records: &mut PaneRecords,
    gap: GenerationGap,
    ids: &HashSet<String>,
    held: &HashSet<String>,
) {
    let now_ms = epoch_ms(SystemTime::now());
    for (session_id, record) in &mut records.records {
        if held.contains(session_id) || !ids.contains(session_id) {
            continue;
        }
        match gap {
            GenerationGap::None => return,
            GenerationGap::OlderVersionRan => {
                if !matches!(record.state, PaneState::Running | PaneState::Restoring) {
                    continue;
                }
                record.continuity = PaneContinuity {
                    state: PaneContinuityState::Interrupted,
                    reason: Some(OLDER_VERSION_RAN.to_string()),
                };
            }
            GenerationGap::OlderVersionHandedOver => {
                if matches!(
                    record.state,
                    PaneState::Closing | PaneState::Closed | PaneState::Exited
                ) {
                    continue;
                }
                record.state = PaneState::NotRunning;
                record.continuity = PaneContinuity::default();
                record.reason = Some(OLDER_VERSION_RAN.to_string());
            }
        }
        record.updated_at_ms = now_ms;
    }
}

/// What this start knows that the store does not.
#[derive(Debug, Clone)]
pub struct GenerationStart {
    pub epoch: u64,
    pub start: DaemonStart,
    pub crash_log: Option<PathBuf>,
    pub remote_sessions: PathBuf,
    pub previous_owner: Option<PreviousOwner>,
    /// Sessions adopted by this daemon or routed to an older generation.
    pub held: HashSet<String>,
    /// Older daemons that may still write `remote_sessions.json`.
    pub predecessor_pids: Vec<u32>,
}

#[derive(Debug)]
pub struct Generation {
    pub gap: GenerationGap,
    /// The header before this start stamped it.
    pub previous: PaneRecordsHeader,
    /// [`PaneContinuityStore::last_alive_ms`] before this start wrote anything.
    pub last_alive_ms: Option<u64>,
}

/// Everything this start learned from the files the previous daemon left, and what follows from
/// it. Kept until the header is stamped: this daemon's own writes would change that evidence.
#[derive(Debug)]
pub struct PendingGeneration {
    start: GenerationStart,
    gap: GenerationGap,
    previous: PaneRecordsHeader,
    last_alive_ms: Option<u64>,
    remote_sessions: RemoteSessionsFile,
    /// The records the gap may mark; panes recorded later are this daemon's own.
    ids: HashSet<String>,
}

impl PendingGeneration {
    pub(super) fn generation(&self) -> Generation {
        Generation {
            gap: self.gap,
            previous: self.previous.clone(),
            last_alive_ms: self.last_alive_ms,
        }
    }
}

/// Blocking; call it once per start, before this daemon writes either file.
pub fn read_generation(store: &PaneContinuityStore, start: GenerationStart) -> PendingGeneration {
    let previous = store.records().header.clone();
    let older_start = match (&start.crash_log, store.records_modified_ms()) {
        (Some(path), Some(since_ms)) => match std::fs::read(path) {
            Ok(bytes) => older_start_logged(&String::from_utf8_lossy(&bytes), since_ms),
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(%error, path = %path.display(), "Could not read the crash log");
                }
                false
            }
        },
        _ => false,
    };
    // A continuity daemon stamps its epoch into the header, so a newer owner record of another
    // epoch was left by one that does not.
    let older_owner = previous.daemon_epoch != 0
        && start
            .previous_owner
            .zip(store.records_modified_ms())
            .is_some_and(|(owner, since_ms)| {
                owner.epoch != previous.daemon_epoch && owner.modified_ms > since_ms
            });
    let remote_sessions = read_remote_sessions(&start.remote_sessions);
    let gap = decide(&GenerationEvidence {
        header: &previous,
        start: start.start,
        older_start_logged: older_start || older_owner,
        remote_sessions: &remote_sessions,
    });
    PendingGeneration {
        start,
        gap,
        previous,
        last_alive_ms: store.last_alive_ms(),
        remote_sessions,
        ids: store.records().records.keys().cloned().collect(),
    }
}

/// Applies the gap to the store and stamps the header with this daemon. Blocking; a failed call
/// leaves the old epoch and can be repeated.
pub fn stamp_generation(
    store: &PaneContinuityStore,
    pending: &PendingGeneration,
    start_time_of: &dyn Fn(u32) -> Option<u64>,
) -> Result<Generation, PaneStoreError> {
    let PendingGeneration {
        start,
        gap,
        previous,
        remote_sessions,
        ids,
        ..
    } = pending;
    let gap = *gap;
    // Layouts are emptied only after the stamp is on disk; the flag makes a later start finish it.
    let clear_layouts = gap == GenerationGap::OlderVersionHandedOver || previous.layouts_stale;
    let Ok(()) = store.write_records(|file| {
        file.header.layouts_stale = clear_layouts;
        mark_gap(file, gap, ids, &start.held);
        file.header.daemon_epoch = start.epoch;
        // The marker belonged to the previous daemon; `Generation::previous` still carries it.
        file.header.stopping = false;
        file.header.stopping_at_ms = None;
        stamp_header(&mut file.header, remote_sessions.clone());
        let draining = &mut file.header.draining_predecessors;
        draining.retain(|process| is_running(process, start_time_of));
        for &pid in &start.predecessor_pids {
            let Some(start_time) = start_time_of(pid) else {
                continue;
            };
            let process = PaneProcess {
                pid,
                start_time: Some(start_time),
            };
            if !draining.contains(&process) {
                draining.push(process);
            }
        }
        Ok::<_, Infallible>(())
    })?;
    if clear_layouts {
        let Ok(()) = store.update_layouts_blocking(|file| {
            file.layouts.clear();
            Ok::<_, Infallible>(())
        })?;
        let Ok(()) = store.write_records(|file| {
            file.header.layouts_stale = false;
            Ok::<_, Infallible>(())
        })?;
    }
    Ok(pending.generation())
}

/// [`read_generation`] and [`stamp_generation`] in one step.
pub fn open_generation(
    store: &PaneContinuityStore,
    start: &GenerationStart,
    start_time_of: &dyn Fn(u32) -> Option<u64>,
) -> Result<Generation, PaneStoreError> {
    let pending = read_generation(store, start.clone());
    stamp_generation(store, &pending, start_time_of)
}

fn is_running(process: &PaneProcess, start_time_of: &dyn Fn(u32) -> Option<u64>) -> bool {
    process.start_time.is_some() && start_time_of(process.pid) == process.start_time
}

/// Drops the draining predecessors that have exited and stamps the file they last wrote. Returns
/// how many are still running. Blocking.
pub fn release_exited_predecessors(
    store: &PaneContinuityStore,
    remote_sessions: &Path,
    start_time_of: &dyn Fn(u32) -> Option<u64>,
) -> Result<usize, PaneStoreError> {
    let Ok(remaining) = store.update_records_blocking(|file| {
        let draining = &mut file.header.draining_predecessors;
        let listed = draining.len();
        draining.retain(|process| is_running(process, start_time_of));
        let remaining = draining.len();
        if remaining != listed {
            // Read after the exit was seen, so its last write is included.
            stamp_header(&mut file.header, read_remote_sessions(remote_sessions));
        }
        Ok::<_, Infallible>(remaining)
    })?;
    Ok(remaining)
}

/// Keeps the header in step with `remote_sessions.json` while this daemon owns the records.
#[derive(Clone)]
pub struct RemoteSessionsStamper {
    pub store: Arc<PaneContinuityStore>,
    pub handover: Weak<HandoverManager>,
    pub epoch: u64,
    pub remote_sessions: PathBuf,
}

impl RemoteSessionsStamper {
    /// A daemon that handed over holds a stale copy of the records and must not write them.
    fn owns_records(&self) -> bool {
        self.store.records().header.daemon_epoch == self.epoch
            && self.handover.upgrade().is_some_and(|handover| {
                !matches!(
                    handover.status(),
                    HandoverStatus::Draining | HandoverStatus::Retired
                )
            })
    }

    /// Call after each own write of `remote_sessions.json`. Nothing happens before
    /// [`open_generation`] has read the previous stamp.
    pub async fn stamp(&self) {
        if !self.owns_records() {
            return;
        }
        let stamper = self.clone();
        let stamped = ferryx_foundation::task::spawn_blocking(move || {
            if !stamper.owns_records() {
                return Ok(());
            }
            let Ok(()) = stamper.store.update_records_blocking(|file| {
                stamp_header(
                    &mut file.header,
                    read_remote_sessions(&stamper.remote_sessions),
                );
                Ok::<_, Infallible>(())
            })?;
            Ok::<_, PaneStoreError>(())
        })
        .await;
        match stamped {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "Could not stamp the remote session file"),
            Err(error) => tracing::warn!(%error, "Stamping the remote session file failed"),
        }
    }

    /// Clears each draining predecessor once it exits; returns when none is left.
    pub async fn watch_draining_predecessors(self) {
        loop {
            let stamper = self.clone();
            let released = ferryx_foundation::task::spawn_blocking(move || {
                if !stamper.owns_records() {
                    return Ok(0);
                }
                release_exited_predecessors(
                    &stamper.store,
                    &stamper.remote_sessions,
                    &ferryx_foundation::util::process_start_time,
                )
            })
            .await;
            match released {
                Ok(Ok(0)) => return,
                Ok(Ok(_)) => {}
                Ok(Err(error)) => tracing::warn!(%error, "Could not clear an exited predecessor"),
                Err(error) => tracing::warn!(%error, "Clearing exited predecessors failed"),
            }
            tokio::time::sleep(PREDECESSOR_EXIT_POLL).await;
        }
    }
}
