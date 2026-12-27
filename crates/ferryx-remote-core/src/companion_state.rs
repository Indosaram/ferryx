//! Versioned daemon companion to the strict step-55 machine journal.
//!
//! Every method is blocking. Async callers must dispatch through `ferryx_foundation::blocking::run_blocking`.
//! Lock order is machine journal, then companion; companion closures must not call the journal.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

pub const RETENTION_MS: u64 = 604_800_000;
pub const SCHEMA_STEP: u32 = 57;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboxRecord {
    pub session_id: String,
    pub question: String,
    pub opened_at_ms: u64,
    pub resolved_at_ms: Option<u64>,
    pub answer: Option<String>,
    pub outcome_unknown: bool,
    pub revision: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingSendRecord {
    pub device_id: String,
    pub request_id: String,
    pub digest: String,
    pub session_id: String,
    pub input: String,
    pub issued_at_ms: u64,
    pub awaiting_dispatch: bool,
    pub dispatch_started_at_ms: Option<u64>,
    pub completed_at_ms: Option<u64>,
    pub outcome_unknown: bool,
    pub revision: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionTriageMark {
    pub episode: String,
    pub settled_at_ms: Option<u64>,
    pub snooze_until_ms: Option<u64>,
    pub revision: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaySafeEntry {
    pub device_id: String,
    pub request_id: String,
    pub kind: String,
    pub digest: String,
    pub resource: String,
    pub issued_at_ms: u64,
    pub journal_revision: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttributionRecord {
    pub session_id: String,
    pub actor_id: String,
    pub issued_at_ms: u64,
    pub expires_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEditStamp {
    pub path: String,
    pub attribution_token: String,
    pub edited_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitWriteReceiptRecord {
    pub request_id: String,
    pub worktree_id: String,
    pub completed_at_ms: Option<u64>,
    pub outcome_unknown: bool,
    pub revision: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustodyRecord {
    pub session_id: String,
    pub acquired_at_ms: u64,
    pub released_at_ms: Option<u64>,
    pub revision: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetirementReceiptRecord {
    pub session_id: String,
    pub retired_at_ms: u64,
    pub purged_at_ms: Option<u64>,
    pub revision: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputDedupSnapshot {
    pub session_id: String,
    pub request_ids: BTreeMap<String, u64>,
    pub active: bool,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionState {
    pub version: u32,
    pub schema_step: u32,
    pub reconcile_epoch: u64,
    pub inbox_items: BTreeMap<String, InboxRecord>,
    pub pending_sends: BTreeMap<String, PendingSendRecord>,
    pub session_triage: BTreeMap<String, SessionTriageMark>,
    pub replay_queue: BTreeMap<String, ReplaySafeEntry>,
    pub attribution_tokens: BTreeMap<String, AttributionRecord>,
    pub session_file_edits: BTreeMap<String, Vec<FileEditStamp>>,
    pub git_write_receipts: BTreeMap<String, GitWriteReceiptRecord>,
    pub worktree_custody: BTreeMap<String, CustodyRecord>,
    pub retirement_receipts: BTreeMap<String, RetirementReceiptRecord>,
    pub input_dedup: BTreeMap<String, InputDedupSnapshot>,
    pub expired_before_ms: u64,
}

impl Default for CompanionState {
    fn default() -> Self {
        Self {
            version: 1,
            schema_step: SCHEMA_STEP,
            reconcile_epoch: 0,
            inbox_items: BTreeMap::new(),
            pending_sends: BTreeMap::new(),
            session_triage: BTreeMap::new(),
            replay_queue: BTreeMap::new(),
            attribution_tokens: BTreeMap::new(),
            session_file_edits: BTreeMap::new(),
            git_write_receipts: BTreeMap::new(),
            worktree_custody: BTreeMap::new(),
            retirement_receipts: BTreeMap::new(),
            input_dedup: BTreeMap::new(),
            expired_before_ms: 0,
        }
    }
}

impl CompanionState {
    /// Only completed receipts and resolved answers are eligible for time-based removal.
    pub fn prune(&mut self, now_ms: u64) {
        let horizon = now_ms.saturating_sub(RETENTION_MS);
        let before =
            self.inbox_items.len() + self.pending_sends.len() + self.git_write_receipts.len();
        self.inbox_items.retain(|_, row| {
            row.outcome_unknown || row.resolved_at_ms.is_none_or(|at| at >= horizon)
        });
        self.pending_sends.retain(|_, row| {
            row.outcome_unknown
                || row.awaiting_dispatch
                || row.dispatch_started_at_ms.is_none()
                || row.completed_at_ms.is_none_or(|at| at >= horizon)
        });
        self.git_write_receipts.retain(|_, row| {
            row.outcome_unknown || row.completed_at_ms.is_none_or(|at| at >= horizon)
        });
        if before
            != self.inbox_items.len() + self.pending_sends.len() + self.git_write_receipts.len()
        {
            self.expired_before_ms = self.expired_before_ms.max(horizon);
        }
    }

    pub fn check_request_id_freshness(
        &self,
        _request_id: &str,
        issued_at_ms: u64,
    ) -> Result<(), String> {
        if issued_at_ms < self.expired_before_ms {
            return Err("REQUEST_ID_EXPIRED".into());
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CompanionStateError {
    #[error("COMPANION_STATE_CORRUPT")]
    Corrupt,
    #[error("COMPANION_STATE_IO: {0}")]
    Io(#[from] std::io::Error),
    #[error("COMPANION_STATE_PERMISSION: {0}")]
    Permission(String),
    #[error("COMPANION_STATE_CAPACITY_EXCEEDED")]
    CapacityExceeded,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionReconcileReport {
    pub reconcile_epoch: u64,
    pub journal_revision: u64,
    /// Composite journal keys, never commands to execute automatically.
    pub requeued: Vec<String>,
    /// Requires a fresh authorization before a worker may dispatch.
    pub awaiting_dispatch: Vec<String>,
    pub outcome_unknown: Vec<String>,
}

pub struct CompanionStateStore {
    path: PathBuf,
    writer: parking_lot::Mutex<()>,
}

impl CompanionStateStore {
    /// Opens `<data>/team-machine-state.v1.json` without rewriting existing bytes.
    pub fn open(path: PathBuf) -> Result<Self, CompanionStateError> {
        let store = Self {
            path,
            writer: parking_lot::Mutex::new(()),
        };
        store.snapshot()?;
        Ok(store)
    }

    fn lock_file(&self) -> Result<std::fs::File, CompanionStateError> {
        let parent = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "companion parent")
            })?;
        // Only ensure the directory exists here: this runs on every snapshot/update, and
        // restricting the parent ACL costs extra `icacls` processes per call on Windows.
        // `private_file` stays on the data file, temp file, and lock file themselves.
        std::fs::create_dir_all(parent)?;
        let path = self.path.with_extension("tx.lock");
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(&path)?;
        ferryx_foundation::private_file::private_file(&path)
            .map_err(CompanionStateError::Permission)?;
        file.lock()?;
        Ok(file)
    }

    fn read_locked(&self) -> Result<CompanionState, CompanionStateError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CompanionState::default())
            }
            Err(error) => return Err(error.into()),
        };
        let state: CompanionState =
            serde_json::from_slice(&bytes).map_err(|_| CompanionStateError::Corrupt)?;
        if state.version != 1 || state.schema_step != SCHEMA_STEP {
            return Err(CompanionStateError::Corrupt);
        }
        ferryx_foundation::private_file::private_file(&self.path)
            .map_err(CompanionStateError::Permission)?;
        Ok(state)
    }

    pub fn snapshot(&self) -> Result<CompanionState, CompanionStateError> {
        let _writer = self.writer.lock();
        let _file = self.lock_file()?;
        self.read_locked()
    }

    /// Re-reads under the exclusive lock, so independent daemon handles cannot lose updates.
    /// A rejected closure or corrupt file never publishes a replacement.
    pub fn update<T>(
        &self,
        now_ms: u64,
        edit: impl FnOnce(&mut CompanionState) -> Result<T, CompanionStateError>,
    ) -> Result<T, CompanionStateError> {
        let _writer = self.writer.lock();
        let _file = self.lock_file()?;
        let mut candidate = self.read_locked()?;
        let result = edit(&mut candidate)?;
        if candidate.version != 1 || candidate.schema_step != SCHEMA_STEP {
            return Err(CompanionStateError::Corrupt);
        }
        candidate.prune(now_ms);
        // Reuse the journal's private sibling-temp + sync_all + atomic rename implementation.
        // std::fs::rename replaces the destination on Windows too; never unlink it first.
        crate::auth::write_private_json(&self.path, &candidate)?;
        ferryx_foundation::private_file::private_file(&self.path)
            .map_err(CompanionStateError::Permission)?;
        #[cfg(unix)]
        if let Some(parent) = self.path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        Ok(result)
    }

    pub fn prune(&self, now_ms: u64) -> Result<(), CompanionStateError> {
        self.update(now_ms, |_| Ok(()))
    }

    pub fn check_request_id_freshness(
        &self,
        request_id: &str,
        issued_at_ms: u64,
    ) -> Result<(), String> {
        self.snapshot()
            .map_err(|error| error.to_string())?
            .check_request_id_freshness(request_id, issued_at_ms)
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod tests {
    use super::*;

    pub fn populated() -> CompanionState {
        let mut state = CompanionState::default();
        state.inbox_items.insert(
            "ask".into(),
            InboxRecord {
                question: "Continue?".into(),
                ..Default::default()
            },
        );
        state.pending_sends.insert(
            "send".into(),
            PendingSendRecord {
                awaiting_dispatch: true,
                ..Default::default()
            },
        );
        state
            .session_triage
            .insert("session".into(), SessionTriageMark::default());
        state
            .replay_queue
            .insert("replay".into(), ReplaySafeEntry::default());
        state
            .attribution_tokens
            .insert("token".into(), AttributionRecord::default());
        state
            .session_file_edits
            .insert("session".into(), vec![FileEditStamp::default()]);
        state
            .git_write_receipts
            .insert("git".into(), GitWriteReceiptRecord::default());
        state
            .worktree_custody
            .insert("worktree".into(), CustodyRecord::default());
        state
            .retirement_receipts
            .insert("retired".into(), RetirementReceiptRecord::default());
        state.input_dedup.insert(
            "session".into(),
            InputDedupSnapshot {
                active: true,
                ..Default::default()
            },
        );
        state
    }

    #[cfg(test)]
    #[test]
    fn all_maps_survive_atomic_replacement_and_independent_writers() {
        // Given two independent handles on the same private store.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("team-machine-state.v1.json");
        let first = CompanionStateStore::open(path.clone()).unwrap();
        let second = CompanionStateStore::open(path).unwrap();
        first
            .update(0, |state| {
                *state = populated();
                Ok(())
            })
            .unwrap();
        // When the second handle updates a revision.
        second
            .update(0, |state| {
                state.session_triage.get_mut("session").unwrap().revision = 2;
                Ok(())
            })
            .unwrap();
        // Then all previously populated maps remain and either handle sees the new revision.
        let mut expected = populated();
        expected.session_triage.get_mut("session").unwrap().revision = 2;
        assert_eq!(first.snapshot().unwrap(), expected);
    }

    #[cfg(test)]
    #[test]
    fn independent_writers_serialize_read_modify_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("team-machine-state.v1.json");
        let writers: Vec<_> = (0..4)
            .map(|_| CompanionStateStore::open(path.clone()).unwrap())
            .collect();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let threads: Vec<_> = writers
            .into_iter()
            .map(|store| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..8 {
                        store
                            .update(0, |state| {
                                state.reconcile_epoch += 1;
                                Ok(())
                            })
                            .unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(
            CompanionStateStore::open(path)
                .unwrap()
                .snapshot()
                .unwrap()
                .reconcile_epoch,
            32
        );
    }

    #[cfg(test)]
    #[test]
    fn rejected_edit_preserves_published_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("team-machine-state.v1.json");
        let store = CompanionStateStore::open(path.clone()).unwrap();
        store
            .update(0, |state| {
                *state = populated();
                Ok(())
            })
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let result: Result<(), _> = store.update(0, |state| {
            state.inbox_items.clear();
            Err(CompanionStateError::CapacityExceeded)
        });
        assert!(matches!(result, Err(CompanionStateError::CapacityExceeded)));
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[cfg(test)]
    #[test]
    fn corrupt_bytes_are_never_clobbered() {
        // Given a valid handle whose file was subsequently corrupted.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("team-machine-state.v1.json");
        let store = CompanionStateStore::open(path.clone()).unwrap();
        let bytes = b"{corrupt companion";
        std::fs::write(&path, bytes).unwrap();
        // When a writer attempts an update.
        assert!(matches!(
            store.update(0, |_| Ok(())),
            Err(CompanionStateError::Corrupt)
        ));
        // Then the bytes remain available for recovery and opening also refuses them.
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(matches!(
            CompanionStateStore::open(path),
            Err(CompanionStateError::Corrupt)
        ));
    }

    #[cfg(test)]
    #[test]
    fn retention_preserves_active_and_unknown_rows_after_thirty_days() {
        // Given active rows and completed receipts at time 1.
        let mut state = populated();
        state.inbox_items.insert(
            "answered".into(),
            InboxRecord {
                resolved_at_ms: Some(1),
                ..Default::default()
            },
        );
        state.inbox_items.insert(
            "unknown".into(),
            InboxRecord {
                resolved_at_ms: Some(1),
                outcome_unknown: true,
                ..Default::default()
            },
        );
        state.pending_sends.insert(
            "completed".into(),
            PendingSendRecord {
                dispatch_started_at_ms: Some(0),
                completed_at_ms: Some(1),
                ..Default::default()
            },
        );
        state.pending_sends.insert(
            "unknown".into(),
            PendingSendRecord {
                dispatch_started_at_ms: Some(0),
                completed_at_ms: Some(1),
                outcome_unknown: true,
                ..Default::default()
            },
        );
        state.git_write_receipts.insert(
            "completed".into(),
            GitWriteReceiptRecord {
                completed_at_ms: Some(1),
                ..Default::default()
            },
        );
        state.git_write_receipts.insert(
            "unknown".into(),
            GitWriteReceiptRecord {
                completed_at_ms: Some(1),
                outcome_unknown: true,
                ..Default::default()
            },
        );
        // When thirty days elapse.
        state.prune(30 * 86_400_000);
        // Then only eligible completed rows disappear, while every protected map survives.
        assert!(!state.inbox_items.contains_key("answered"));
        assert!(!state.pending_sends.contains_key("completed"));
        assert!(!state.git_write_receipts.contains_key("completed"));
        assert!(state.inbox_items.contains_key("unknown"));
        assert!(state.pending_sends.contains_key("unknown"));
        assert!(state.git_write_receipts.contains_key("unknown"));
        assert!(state.inbox_items.contains_key("ask"));
        assert!(state.pending_sends.contains_key("send"));
        assert_eq!(state.worktree_custody.len(), 1);
        assert_eq!(state.retirement_receipts.len(), 1);
        assert_eq!(state.input_dedup.len(), 1);
        assert_eq!(state.expired_before_ms, 23 * 86_400_000);
    }

    #[cfg(test)]
    #[test]
    fn freshness_rejects_only_ids_before_the_purged_horizon() {
        // Given a resolved receipt exactly on the retention boundary.
        let mut state = CompanionState::default();
        state.inbox_items.insert(
            "answer".into(),
            InboxRecord {
                resolved_at_ms: Some(10),
                ..Default::default()
            },
        );
        state.prune(RETENTION_MS + 10);
        assert!(state.inbox_items.contains_key("answer"));
        // When the next millisecond purges it.
        state.prune(RETENTION_MS + 11);
        // Then stale IDs fail but the boundary and newer IDs remain admissible.
        assert_eq!(
            state.check_request_id_freshness("old", 10),
            Err("REQUEST_ID_EXPIRED".into())
        );
        assert_eq!(state.check_request_id_freshness("boundary", 11), Ok(()));
        assert_eq!(state.check_request_id_freshness("new", 12), Ok(()));
    }

    #[cfg(all(test, unix))]
    #[test]
    fn replacement_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("team-machine-state.v1.json");
        let store = CompanionStateStore::open(path.clone()).unwrap();
        store.prune(0).unwrap();
        store.prune(1).unwrap();
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
