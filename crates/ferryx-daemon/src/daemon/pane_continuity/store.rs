//! The continuity files kept beside `remote_sessions.json`: the shared pane layouts, one record
//! per daemon-owned pane and one view document (worktree order, pane marks) per workspace.
//!
//! Each file has one writer at a time. An update changes a copy of the last committed state,
//! replaces the file atomically and only then publishes the copy, so memory never gets ahead of
//! disk and updates land on disk in the order they land in memory. Readers take the published
//! snapshot and never wait on disk I/O.
//!
//! A handover commit closes the store (see [`PaneContinuityStore::set_writes_closed`]), so a
//! daemon that gave up its lock files never writes again.
//!
//! Fields a newer daemon added are ignored on load and dropped by the next write. A file that
//! cannot be read, does not decode or names another schema version is set aside as
//! `<name>.corrupt-<ms>` and read as empty; of a records file, every record that parses on its own
//! is kept when the header does, and the file is copied aside before those replace it.

use super::generation::{stamp_generation, PendingGeneration};
use super::records::current_id_in;
use super::recovery::exit_may_return;
use crate::daemon::protocol::PaneContinuityState;
use crate::daemon::session_service::LayoutKey;
use crate::remote::machine_protocol::{SharedLayout, SharedPane, SharedTab, WorkspaceView};
use crate::worktree::WorktreeIdentity;
use ferryx_foundation::agent_session::AgentProviderSession;
use ferryx_foundation::remote_paths::write_private_json;
use parking_lot::{Mutex, RwLock};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{broadcast, watch};

pub const PANE_LAYOUTS_FILE_NAME: &str = "pane-layouts.v1.json";
pub const PANE_RECORDS_FILE_NAME: &str = "pane-records.v1.json";
pub const WORKSPACE_VIEWS_FILE_NAME: &str = "workspace-views.v1.json";
pub const PANE_CONTINUITY_SCHEMA_VERSION: u32 = 1;
/// How old the records file may get while its daemon lives and something wakes it.
const ALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// Content of `pane-layouts.v1.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneLayouts {
    pub schema_version: u32,
    #[serde(default)]
    pub layouts: Vec<SharedLayout>,
    /// Workspaces whose removal was started. Written before the catalog drops the project, so a
    /// removal cut off in between is finished later instead of leaving its layouts behind.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub removals: BTreeSet<String>,
    /// Documents of no worktree that their project lists. Nobody can open one, so it counts for no
    /// pane. Found out again by each daemon.
    #[serde(skip)]
    pub(crate) unlisted: BTreeSet<LayoutKey>,
    /// Documents an earlier version kept under `wt:<slug>`, a key it gave to any folder with that
    /// slug, until each is known to be of the project's own folder or moved to that of another.
    /// Only the first version that writes this field looks for them: a file without it is older.
    #[serde(default)]
    pub(crate) unsettled_slugs: Option<BTreeSet<LayoutKey>>,
    /// Removed projects. A window that still lists one must not write its layouts again.
    #[serde(default)]
    pub(crate) removed: BTreeSet<String>,
    /// Documents a full store evicted, the latest last, as long as one of their panes has no tab.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) evicted: Vec<EvictedDocument>,
}

/// A window that was away can begin an evicted document again without its newest panes, and a later
/// daemon cannot tell from a pane alone which document showed it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct EvictedDocument {
    pub(in crate::daemon) document: LayoutKey,
    panes: BTreeSet<String>,
}

impl Default for PaneLayouts {
    fn default() -> Self {
        Self {
            schema_version: PANE_CONTINUITY_SCHEMA_VERSION,
            layouts: Vec::new(),
            removals: BTreeSet::new(),
            unlisted: BTreeSet::new(),
            unsettled_slugs: Some(BTreeSet::new()),
            removed: BTreeSet::new(),
            evicted: Vec::new(),
        }
    }
}

/// Content of `workspace-views.v1.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceViews {
    pub schema_version: u32,
    /// Keyed by workspace id.
    #[serde(default)]
    pub views: BTreeMap<String, WorkspaceView>,
}

impl Default for WorkspaceViews {
    fn default() -> Self {
        Self {
            schema_version: PANE_CONTINUITY_SCHEMA_VERSION,
            views: BTreeMap::new(),
        }
    }
}

/// The long-poll of a revisioned document: answers as soon as `is_held` denies the one read, else
/// after `timeout` with whatever is stored. `changes` must be subscribed before the call, so a write
/// between a read and the park is not missed. A caller compares for equality, as a forgotten or
/// quarantined document starts again at 0.
pub async fn wait_while_held<T>(
    mut changes: watch::Receiver<u64>,
    timeout: Duration,
    read: impl Fn() -> T,
    is_held: impl Fn(&T) -> bool,
) -> T {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let current = read();
        if !is_held(&current) {
            return current;
        }
        match tokio::time::timeout_at(deadline, changes.changed()).await {
            Ok(Ok(())) => continue,
            // The sender lives as long as the service, so a closed channel reads as a timeout.
            Ok(Err(_)) | Err(_) => return current,
        }
    }
}

/// Content of `pane-records.v1.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneRecords {
    pub header: PaneRecordsHeader,
    /// Keyed by session id.
    #[serde(default)]
    pub records: BTreeMap<String, PaneRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneRecordsHeader {
    pub schema_version: u32,
    /// Epoch of the daemon that owns the records.
    #[serde(default)]
    pub daemon_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_boot_time_ms: Option<u64>,
    /// Set once the daemon has entered shutdown.
    #[serde(default)]
    pub stopping: bool,
    /// When `stopping` was set: the shutdown marker that late exits are compared with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopping_at_ms: Option<u64>,
    /// Set by a stamp that leaves the layouts to be emptied, until they are.
    #[serde(default)]
    pub layouts_stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_sessions_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_sessions_mtime_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub draining_predecessors: Vec<PaneProcess>,
}

impl Default for PaneRecordsHeader {
    fn default() -> Self {
        Self {
            schema_version: PANE_CONTINUITY_SCHEMA_VERSION,
            daemon_epoch: 0,
            host_boot_time_ms: None,
            stopping: false,
            stopping_at_ms: None,
            layouts_stale: false,
            remote_sessions_digest: None,
            remote_sessions_mtime_ms: None,
            draining_predecessors: Vec::new(),
        }
    }
}

/// A process identified by pid and start time, so a reused pid is not mistaken for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneProcess {
    pub pid: u32,
    /// Absent when the platform could not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PaneKind {
    Agent,
    Shell,
}

/// State of the pane's process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PaneState {
    Running,
    Hibernated,
    Closing,
    Closed,
    Exited,
    Restoring,
    NotRunning,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneContinuity {
    pub state: PaneContinuityState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// How a pane stands to the shared layouts before any of them names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PaneTab {
    /// Opened for someone, and not named by a layout yet.
    Awaited,
    /// A supervisor's worker: it has no tab until someone opens it.
    Background,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneRecord {
    pub session_id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeIdentity>,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub kind: PaneKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session: Option<AgentProviderSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_ended_at_ms: Option<u64>,
    /// The pane was closed with a request to remove every layout leaf that shows it.
    #[serde(default)]
    pub remove_panes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// The shell the pane was asked to open with; `None` is the default shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    pub client_request_id: String,
    /// `None` once a layout named the pane, and for a pane whose origin is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<PaneTab>,
    /// No desktop opened the pane, so an awaited tab need not wait for the one of its opener.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unclaimed: bool,
    /// Since when a tab is awaited; absent from records written before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaited_since_ms: Option<u64>,
    #[serde(default)]
    pub processes: Vec<PaneProcess>,
    pub state: PaneState,
    #[serde(default)]
    pub continuity: PaneContinuity,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_from: Option<String>,
    /// Exit code of an `exited` pane; absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub updated_at_ms: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum PaneStoreError {
    /// The file and the published snapshot are both unchanged.
    #[error("pane continuity file {} could not be written: {source}", .path.display())]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The blocking task panicked or the runtime is shutting down.
    #[error("pane continuity task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    /// A handover commit gave the files to a successor.
    #[error("pane continuity files were handed to a successor daemon")]
    HandedOver,
}

trait ContinuityFile:
    Clone + Default + PartialEq + Serialize + DeserializeOwned + Send + Sync + 'static
{
    fn schema_version(&self) -> u32;

    /// What can be kept of a file that does not parse as a whole, or `None` for nothing.
    fn salvage(_bytes: &[u8]) -> Option<Self> {
        None
    }

    /// Fills in what a file of an earlier version does not say.
    fn upgrade(self) -> Self {
        self
    }
}

impl PaneLayouts {
    /// The documents of worktrees that a window or phone can show.
    pub(super) fn seen_documents(&self) -> impl Iterator<Item = &SharedLayout> {
        self.layouts.iter().filter(|layout| {
            let key = (layout.workspace_id.clone(), layout.worktree_key.clone());
            key.1.is_some() && !self.unlisted.contains(&key)
        })
    }

    /// Keeps which panes `layout` showed, as it leaves a store that holds `limit` documents.
    pub(in crate::daemon) fn note_evicted(&mut self, layout: &SharedLayout, limit: usize) {
        let document = (layout.workspace_id.clone(), layout.worktree_key.clone());
        let mut panes: BTreeSet<_> = leaf_sessions(layout)
            .into_iter()
            .map(str::to_owned)
            .collect();
        if let Some(at) = self.evicted.iter().position(|it| it.document == document) {
            panes.extend(self.evicted.remove(at).panes);
        }
        self.evicted.push(EvictedDocument { document, panes });
        if self.evicted.len() > limit {
            self.evicted.remove(0);
        }
    }

    /// The evicted document that showed the pane, which still has no tab.
    pub(super) fn evicted_with(
        &self,
        session_id: &str,
        records: &BTreeMap<String, PaneRecord>,
    ) -> Option<&LayoutKey> {
        let mut evicted = self.evicted.iter().rev();
        let shows = |id: &String| current_id_in(records, id) == session_id;
        evicted
            .find(|it| it.panes.iter().any(shows))
            .map(|it| &it.document)
    }

    /// Lets go of the evicted panes that a document names again, and of those that ended for good.
    fn settle_evicted(&mut self, records: &BTreeMap<String, PaneRecord>) {
        if self.evicted.is_empty() {
            return;
        }
        let named: BTreeSet<String> = self
            .seen_documents()
            .flat_map(leaf_sessions)
            .map(|id| current_id_in(records, id))
            .collect();
        for it in &mut self.evicted {
            it.panes.retain(|id| {
                let id = current_id_in(records, id);
                !named.contains(&id) && !records.get(&id).is_some_and(has_ended)
            });
        }
        self.evicted.retain(|it| !it.panes.is_empty());
    }
}

/// Whether nothing brings the pane of `record` back.
fn has_ended(record: &PaneRecord) -> bool {
    match record.state {
        PaneState::Closed => true,
        PaneState::Exited => !exit_may_return(record.exit_code),
        _ => false,
    }
}

impl ContinuityFile for PaneLayouts {
    fn schema_version(&self) -> u32 {
        self.schema_version
    }

    fn upgrade(mut self) -> Self {
        let layouts = &self.layouts;
        self.unsettled_slugs.get_or_insert_with(|| {
            let slugs = layouts.iter().filter(|layout| {
                let key = layout.worktree_key.as_deref();
                key.is_some_and(|key| key.starts_with("wt:"))
                    && !crate::ssh::projects::is_remote(&layout.workspace_id)
            });
            slugs
                .map(|layout| (layout.workspace_id.clone(), layout.worktree_key.clone()))
                .collect()
        });
        let keys = layouts
            .iter()
            .map(|layout| (layout.workspace_id.clone(), layout.worktree_key.clone()));
        self.unlisted.extend(keys.filter(is_rest));
        self
    }
}

impl ContinuityFile for WorkspaceViews {
    fn schema_version(&self) -> u32 {
        self.schema_version
    }
}

impl ContinuityFile for PaneRecords {
    fn schema_version(&self) -> u32 {
        self.header.schema_version
    }

    /// Every record that parses on its own, under a header that parses.
    fn salvage(bytes: &[u8]) -> Option<Self> {
        let mut file: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let records = file.get_mut("records")?.as_object_mut()?;
        records.retain(|id, record| {
            let parsed = PaneRecord::deserialize(&*record);
            if let Err(error) = &parsed {
                tracing::warn!(session_id = %id, %error, "Leaving out an unreadable pane record");
            }
            parsed.is_ok()
        });
        serde_json::from_value(file).ok()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    exists: bool,
    len: u64,
    mtime_secs: Option<u64>,
    mtime_nanos: Option<u32>,
    #[cfg(unix)]
    ino: Option<u64>,
    #[cfg(unix)]
    ctime: Option<i64>,
    #[cfg(unix)]
    ctime_nsec: Option<i64>,
}

fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let (mtime_secs, mtime_nanos) = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or((None, None), |d| {
                    (Some(d.as_secs()), Some(d.subsec_nanos()))
                });
            #[cfg(unix)]
            let (ino, ctime, ctime_nsec) = {
                use std::os::unix::fs::MetadataExt as _;
                (
                    Some(meta.ino()),
                    Some(meta.ctime()),
                    Some(meta.ctime_nsec()),
                )
            };
            Some(FileFingerprint {
                exists: true,
                len: meta.len(),
                mtime_secs,
                mtime_nanos,
                #[cfg(unix)]
                ino,
                #[cfg(unix)]
                ctime,
                #[cfg(unix)]
                ctime_nsec,
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(FileFingerprint {
            exists: false,
            len: 0,
            mtime_secs: None,
            mtime_nanos: None,
            #[cfg(unix)]
            ino: None,
            #[cfg(unix)]
            ctime: None,
            #[cfg(unix)]
            ctime_nsec: None,
        }),
        // Any other error (permission/transient I/O): return None so `reload`
        // never skips re-reading and always goes through `read_or_quarantine`.
        Err(_) => None,
    }
}

struct Document<T> {
    path: PathBuf,
    /// Held from reading the committed state until the replacement is published.
    writer: Mutex<()>,
    /// Never held across disk I/O.
    current: RwLock<Arc<T>>,
    /// Metadata fingerprint of `path` matching `current`; guarded by `writer`.
    /// Lets cold-boot `reload()` skip redundant disk read + JSON parse when no
    /// predecessor wrote between `load()` and lock acquisition.
    last_fingerprint: Mutex<Option<FileFingerprint>>,
    /// Shared by both files. An update holds it for reading until its write is on disk, so
    /// closing waits for the writes in progress.
    writes_closed: Arc<RwLock<bool>>,
}

impl<T: ContinuityFile> Document<T> {
    fn load(path: PathBuf, writes_closed: Arc<RwLock<bool>>) -> Self {
        let fp_before = file_fingerprint(&path);
        let value = read_or_quarantine(&path);
        let fp_after = file_fingerprint(&path);
        // Only cache the fingerprint when the file did not change during the read
        // (e.g., no concurrent writer raced with load and no quarantine rewrite occurred).
        let cached_fp = if fp_before == fp_after {
            fp_after
        } else {
            None
        };
        let current = RwLock::new(Arc::new(value));
        Self {
            path,
            writer: Mutex::new(()),
            current,
            last_fingerprint: Mutex::new(cached_fp),
            writes_closed,
        }
    }

    fn snapshot(&self) -> Arc<T> {
        Arc::clone(&self.current.read())
    }

    fn reload(&self) {
        let _writer = self.writer.lock();
        let disk_fp = file_fingerprint(&self.path);
        if disk_fp.is_some() && disk_fp == *self.last_fingerprint.lock() {
            return;
        }
        let loaded = Arc::new(read_or_quarantine(&self.path));
        let fp_after = file_fingerprint(&self.path);
        *self.current.write() = loaded;
        *self.last_fingerprint.lock() = if disk_fp == fp_after { fp_after } else { None };
    }

    fn update<R, E>(
        &self,
        change: impl FnOnce(&mut T) -> Result<R, E>,
    ) -> Result<Result<R, E>, PaneStoreError> {
        self.update_then(change, |_, _, _| {})
    }

    /// Hands `written` the states before and after a write that changed something, and what
    /// `change` returned, before the next writer runs.
    fn update_then<R, E>(
        &self,
        change: impl FnOnce(&mut T) -> Result<R, E>,
        written: impl FnOnce(&T, &T, &R),
    ) -> Result<Result<R, E>, PaneStoreError> {
        let _writer = self.writer.lock();
        let closed = self.writes_closed.read();
        if *closed {
            return Err(PaneStoreError::HandedOver);
        }
        let current = self.snapshot();
        let mut next = T::clone(&current);
        let value = match change(&mut next) {
            Ok(value) => value,
            Err(refused) => return Ok(Err(refused)),
        };
        if next != *current {
            write_private_json(&self.path, &next).map_err(|source| PaneStoreError::Write {
                path: self.path.clone(),
                source,
            })?;
            let next = Arc::new(next);
            *self.current.write() = Arc::clone(&next);
            *self.last_fingerprint.lock() = file_fingerprint(&self.path);
            written(&current, &next, &value);
        }
        Ok(Ok(value))
    }
}

fn read_or_quarantine<T: ContinuityFile>(path: &Path) -> T {
    let mut kept = None;
    let problem = match std::fs::read(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return T::default(),
        Err(error) => error.to_string(),
        Ok(bytes) => match serde_json::from_slice::<T>(&bytes) {
            Ok(value) if value.schema_version() == PANE_CONTINUITY_SCHEMA_VERSION => {
                return value.upgrade()
            }
            Ok(value) => format!("unsupported schema version {}", value.schema_version()),
            Err(error) => {
                kept = T::salvage(&bytes)
                    .filter(|value| value.schema_version() == PANE_CONTINUITY_SCHEMA_VERSION)
                    .map(|value| (value, bytes));
                error.to_string()
            }
        },
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let mut quarantine = path.as_os_str().to_owned();
    quarantine.push(format!(".corrupt-{now_ms}"));
    let quarantine = PathBuf::from(quarantine);
    if let Some((kept, damaged)) = kept {
        // The original stays until the replacement is on disk, so whatever fails here, the next
        // start finds the readable records again.
        let replaced =
            write_aside(&quarantine, &damaged).and_then(|()| write_private_json(path, &kept));
        match replaced {
            Ok(()) => tracing::warn!(
                %problem,
                path = %quarantine.display(),
                "pane continuity file copied aside; keeping its readable records"
            ),
            Err(error) => tracing::warn!(
                %problem,
                %error,
                path = %path.display(),
                "Could not rewrite the readable pane records"
            ),
        }
        return kept;
    }
    match std::fs::rename(path, &quarantine) {
        Ok(()) => tracing::warn!(
            %problem,
            path = %quarantine.display(),
            "pane continuity file set aside; starting empty"
        ),
        Err(error) => tracing::warn!(
            %problem,
            %error,
            path = %path.display(),
            "pane continuity file unusable and not set aside; starting empty"
        ),
    }
    T::default()
}

/// Writes an owner-only copy of a damaged file and waits until it is on disk.
fn write_aside(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// A write that changes more documents than this is announced as one "read again": a window's
/// event queue holds 64, and overflowing it would push out unrelated events.
const MAX_ANNOUNCED_DOCUMENTS: usize = 32;

/// One layout document that a write added, changed or removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutChange {
    /// `None`: any document may read differently now.
    pub workspace_id: Option<String>,
    pub worktree_key: Option<String>,
    /// 0 for a removed document, as a read of it answers.
    pub revision: u64,
    /// The sessions a document named before and none of a worktree names now, each with that
    /// document; those of every changed document in a "read again". None are from a removed or
    /// evicted document: nobody took its panes out of it.
    pub dropped: Vec<(String, LayoutKey)>,
}

impl LayoutChange {
    pub(super) fn read_again() -> Self {
        Self {
            workspace_id: None,
            worktree_key: None,
            revision: 0,
            dropped: Vec::new(),
        }
    }
}

/// The session of every leaf of `layout`.
pub(super) fn leaf_sessions(layout: &SharedLayout) -> BTreeSet<&str> {
    pane_sessions(&layout.tabs)
}

/// The sessions that the panes of `tabs` name.
pub(in crate::daemon) fn pane_sessions(tabs: &[SharedTab]) -> BTreeSet<&str> {
    let mut sessions = BTreeSet::new();
    let mut trees: Vec<&SharedPane> = tabs
        .iter()
        .filter_map(|tab| tab.pane_tree.as_ref())
        .collect();
    while let Some(pane) = trees.pop() {
        match pane {
            SharedPane::Leaf {
                backend_session_id, ..
            } => {
                sessions.insert(backend_session_id.as_str());
            }
            SharedPane::Split { first, second, .. } => trees.extend([&**first, &**second]),
        }
    }
    sessions
}

/// What `next` no longer names of `previous` and no document of a worktree in `after` names either.
fn dropped_sessions(
    mut dropped: BTreeSet<&str>,
    next: &SharedLayout,
    after: &PaneLayouts,
) -> Vec<String> {
    let kept = leaf_sessions(next);
    dropped.retain(|id| !id.is_empty() && !kept.contains(id));
    for layout in after.seen_documents() {
        if dropped.is_empty() {
            break;
        }
        let named = leaf_sessions(layout);
        dropped.retain(|id| !named.contains(id));
    }
    dropped.into_iter().map(str::to_owned).collect()
}

/// Where the tabs are kept that did not fit into the document `key`. No client can name that.
pub(super) fn rest_of(key: &LayoutKey) -> LayoutKey {
    let document = key.1.as_deref().unwrap_or_default();
    (key.0.clone(), Some(format!("{REST}{document}")))
}

pub(super) fn is_rest(key: &LayoutKey) -> bool {
    key.1.as_deref().is_some_and(|key| key.starts_with(REST))
}

const REST: &str = "rest:";

fn layout_changes(
    before: &PaneLayouts,
    after: &PaneLayouts,
    evicted: Option<&LayoutKey>,
) -> Vec<LayoutChange> {
    let key = |layout: &SharedLayout| (layout.workspace_id.clone(), layout.worktree_key.clone());
    let change = |(workspace_id, worktree_key): LayoutKey, revision, dropped| LayoutChange {
        workspace_id: Some(workspace_id),
        worktree_key,
        revision,
        dropped,
    };
    let mut old: HashMap<LayoutKey, &SharedLayout> = before
        .layouts
        .iter()
        .map(|layout| (key(layout), layout))
        .collect();
    let mut changes: Vec<LayoutChange> = after
        .layouts
        .iter()
        .filter_map(|layout| {
            let previous = old.remove(&key(layout));
            if is_rest(&key(layout)) {
                return None;
            }
            if previous == Some(layout) {
                return None;
            }
            let was_shown = match previous {
                Some(previous) => leaf_sessions(previous),
                None => {
                    let mut evicted = before.evicted.iter();
                    let evicted = evicted.find(|it| it.document == key(layout));
                    let panes = evicted.into_iter().flat_map(|it| &it.panes);
                    panes.map(String::as_str).collect()
                }
            };
            let dropped = dropped_sessions(was_shown, layout, after)
                .into_iter()
                .map(|id| (id, key(layout)))
                .collect();
            Some(change(key(layout), layout.revision, dropped))
        })
        .collect();
    changes.extend(
        before
            .layouts
            .iter()
            .map(key)
            .filter(|key| old.contains_key(key) && Some(key) != evicted && !is_rest(key))
            .map(|key| change(key, 0, Vec::new())),
    );
    changes
}

/// The daemon's durable pane layouts and pane records.
///
/// An update closure sees the last committed state and no other update runs until its result is
/// on disk, so a compare-and-set inside it holds. `Err` from the closure discards its changes, and
/// a closure that changes nothing writes nothing. The closure must not call back into an update
/// or reload of the same file.
#[derive(Clone)]
pub struct PaneContinuityStore {
    layouts: Arc<Document<PaneLayouts>>,
    layout_changes: broadcast::Sender<LayoutChange>,
    records: Arc<Document<PaneRecords>>,
    views: Arc<Document<WorkspaceViews>>,
    writes_closed: Arc<RwLock<bool>>,
    /// Follows `writes_closed`, for writers waiting out a handover.
    closed_changes: tokio::sync::watch::Sender<bool>,
    /// A generation read but not stamped yet. A records write would hide the evidence of an
    /// older daemon from the next start, so it stamps this first or is refused.
    unstamped: Arc<Mutex<Option<Arc<PendingGeneration>>>>,
    /// Held across the disk writes of the one stamp.
    stamping: Arc<Mutex<()>>,
}

impl PaneContinuityStore {
    /// Blocking: reads every file from `directory`. A missing file starts empty.
    pub fn load(directory: &Path) -> Self {
        let writes_closed = Arc::new(RwLock::new(false));
        Self {
            layouts: Arc::new(Document::load(
                directory.join(PANE_LAYOUTS_FILE_NAME),
                Arc::clone(&writes_closed),
            )),
            // Changes that pile up past two such writes become one "read again", too.
            layout_changes: broadcast::Sender::new(2 * MAX_ANNOUNCED_DOCUMENTS),
            records: Arc::new(Document::load(
                directory.join(PANE_RECORDS_FILE_NAME),
                Arc::clone(&writes_closed),
            )),
            views: Arc::new(Document::load(
                directory.join(WORKSPACE_VIEWS_FILE_NAME),
                Arc::clone(&writes_closed),
            )),
            writes_closed,
            closed_changes: tokio::sync::watch::Sender::new(false),
            unstamped: Arc::default(),
            stamping: Arc::default(),
        }
    }

    pub(super) fn hold_generation(&self, pending: Arc<PendingGeneration>) {
        *self.unstamped.lock() = Some(pending);
    }

    pub(crate) fn holds_generation(&self) -> bool {
        self.unstamped.lock().is_some()
    }

    /// Blocking: stamps the held generation, if one is left.
    pub(super) fn stamp_held_generation(&self) -> Result<(), PaneStoreError> {
        if !self.holds_generation() {
            return Ok(());
        }
        // Writers queue here; `unstamped` stays readable without waiting for the disk.
        let _stamping = self.stamping.lock();
        let Some(pending) = self.unstamped.lock().clone() else {
            return Ok(());
        };
        stamp_generation(self, &pending, &ferryx_foundation::util::process_start_time)?;
        *self.unstamped.lock() = None;
        Ok(())
    }

    /// The records write under [`Self::stamp_held_generation`] itself.
    pub(super) fn write_records<R, E>(
        &self,
        change: impl FnOnce(&mut PaneRecords) -> Result<R, E>,
    ) -> Result<Result<R, E>, PaneStoreError> {
        self.records.update(change)
    }

    /// Returns once writes are open; never, after a handover that committed.
    pub async fn writes_open(&self) {
        let mut closed = self.closed_changes.subscribe();
        // The sender is this store's own, so the channel cannot close meanwhile.
        let _ = closed.wait_for(|closed| !*closed).await;
    }

    /// Blocking: waits for the writes in progress. While closed, every update is refused with
    /// [`PaneStoreError::HandedOver`] and every file stays as it is.
    pub fn set_writes_closed(&self, closed: bool) {
        *self.writes_closed.write() = closed;
        self.closed_changes.send_replace(closed);
    }

    pub fn writes_closed(&self) -> bool {
        *self.writes_closed.read()
    }

    /// Blocking: runs `write` unless writes are closed, and keeps them open until it returns.
    pub(crate) fn while_writes_open<R>(&self, write: impl FnOnce() -> R) -> Option<R> {
        let closed = self.writes_closed.read();
        (!*closed).then(write)
    }

    /// Blocking: hands `read` the committed records while holding the writer, so no write can
    /// commit until it returns. Works while writes are closed.
    pub(super) fn with_records_held<R>(&self, read: impl FnOnce(&PaneRecords) -> R) -> R {
        let _writer = self.records.writer.lock();
        read(&self.records.snapshot())
    }

    /// The last committed layouts.
    pub fn layouts(&self) -> Arc<PaneLayouts> {
        self.layouts.snapshot()
    }

    /// Blocking: when the records file was last written, `None` when it does not exist.
    pub fn records_modified_ms(&self) -> Option<u64> {
        let modified = std::fs::metadata(&self.records.path)
            .ok()?
            .modified()
            .ok()?;
        let elapsed = modified.duration_since(UNIX_EPOCH).ok()?;
        Some(elapsed.as_millis() as u64)
    }

    /// Blocking: the last sign that the daemon which owns the records was alive: its last write of
    /// them, or [`Self::note_alive`]. The times in the records count too, because a file system
    /// may date a write some milliseconds early.
    pub(super) fn last_alive_ms(&self) -> Option<u64> {
        let written = self.records_modified_ms()?;
        Some(
            self.records()
                .records
                .values()
                .flat_map(|record| [Some(record.updated_at_ms), record.agent_ended_at_ms])
                .flatten()
                .fold(written, u64::max),
        )
    }

    /// Blocking: dates the records file to now, at most once per [`ALIVE_INTERVAL`], so that a
    /// start after a kill can tell the ends of that kill from older ones. The content stays.
    pub(super) fn note_alive(&self, epoch: u64) -> std::io::Result<()> {
        // Held in the order of `Document::update`; a handover or a write waits for it.
        let _writer = self.records.writer.lock();
        let closed = self.writes_closed.read();
        if *closed || self.records().header.daemon_epoch != epoch {
            return Ok(());
        }
        let now = SystemTime::now();
        let written = match std::fs::metadata(&self.records.path) {
            Ok(file) => file.modified()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if now
            .duration_since(written)
            .is_ok_and(|age| age < ALIVE_INTERVAL)
        {
            return Ok(());
        }
        std::fs::File::options()
            .write(true)
            .open(&self.records.path)?
            .set_modified(now)?;
        *self.records.last_fingerprint.lock() = file_fingerprint(&self.records.path);
        Ok(())
    }

    /// The last committed records.
    pub fn records(&self) -> Arc<PaneRecords> {
        self.records.snapshot()
    }

    /// The last committed view documents.
    pub fn views(&self) -> Arc<WorkspaceViews> {
        self.views.snapshot()
    }

    /// Blocking compare-and-set on the view documents; never call it on an async runtime thread.
    pub fn update_views_blocking<R, E>(
        &self,
        change: impl FnOnce(&mut WorkspaceViews) -> Result<R, E>,
    ) -> Result<Result<R, E>, PaneStoreError> {
        self.views.update(change)
    }

    /// Changes the layouts off the async runtime. The write completes even if the returned future
    /// is dropped.
    pub async fn update_layouts<R, E>(
        &self,
        change: impl FnOnce(&mut PaneLayouts) -> Result<R, E> + Send + 'static,
    ) -> Result<Result<R, E>, PaneStoreError>
    where
        R: Send + 'static,
        E: Send + 'static,
    {
        let store = self.clone();
        ferryx_foundation::task::spawn_blocking(move || store.update_layouts_blocking(change))
            .await?
    }

    /// Changes the records off the async runtime. The write completes even if the returned future
    /// is dropped.
    pub async fn update_records<R, E>(
        &self,
        change: impl FnOnce(&mut PaneRecords) -> Result<R, E> + Send + 'static,
    ) -> Result<Result<R, E>, PaneStoreError>
    where
        R: Send + 'static,
        E: Send + 'static,
    {
        let store = self.clone();
        ferryx_foundation::task::spawn_blocking(move || store.update_records_blocking(change))
            .await?
    }

    /// Blocking form of [`Self::update_layouts`]; never call it on an async runtime thread.
    pub fn update_layouts_blocking<R, E>(
        &self,
        change: impl FnOnce(&mut PaneLayouts) -> Result<R, E>,
    ) -> Result<Result<R, E>, PaneStoreError> {
        self.update_layouts_evicting(|file| change(file).map(|value| (value, None)))
    }

    /// [`Self::update_layouts_blocking`] for a write that names the document it evicted from a
    /// full store. That one is not announced: nobody closed it, and a window that heard so would
    /// write it again and evict the next.
    pub(crate) fn update_layouts_evicting<R, E>(
        &self,
        change: impl FnOnce(&mut PaneLayouts) -> Result<(R, Option<LayoutKey>), E>,
    ) -> Result<Result<R, E>, PaneStoreError> {
        let change = |file: &mut PaneLayouts| {
            let changed = change(file)?;
            file.settle_evicted(&self.records().records);
            Ok(changed)
        };
        let updated = self
            .layouts
            .update_then(change, |before, after, (_, evicted)| {
                let mut changes = layout_changes(before, after, evicted.as_ref());
                if changes.len() > MAX_ANNOUNCED_DOCUMENTS {
                    changes = vec![LayoutChange {
                        dropped: changes.into_iter().flat_map(|it| it.dropped).collect(),
                        ..LayoutChange::read_again()
                    }];
                }
                for change in changes {
                    // Nobody listens in a store without a daemon.
                    let _ = self.layout_changes.send(change);
                }
            })?;
        Ok(updated.map(|(value, _)| value))
    }

    /// What the writes from now on change, and when every document is to be read again.
    pub fn subscribe_layout_changes(&self) -> broadcast::Receiver<LayoutChange> {
        self.layout_changes.subscribe()
    }

    /// Announces that documents read differently although nothing was written.
    pub(crate) fn announce_layouts_read_again(&self) {
        let _ = self.layout_changes.send(LayoutChange::read_again());
    }

    /// Blocking form of [`Self::update_records`]; never call it on an async runtime thread.
    pub fn update_records_blocking<R, E>(
        &self,
        change: impl FnOnce(&mut PaneRecords) -> Result<R, E>,
    ) -> Result<Result<R, E>, PaneStoreError> {
        self.stamp_held_generation()?;
        self.write_records(change)
    }

    /// Reads every file again, for a successor whose predecessor wrote after this store loaded.
    pub async fn reload(&self) -> Result<(), PaneStoreError> {
        let layouts = Arc::clone(&self.layouts);
        let records = Arc::clone(&self.records);
        let views = Arc::clone(&self.views);
        ferryx_foundation::task::spawn_blocking(move || {
            layouts.reload();
            records.reload();
            views.reload();
        })
        .await?;
        Ok(())
    }
}
