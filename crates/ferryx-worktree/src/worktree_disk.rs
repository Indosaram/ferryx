//! Session-local, explicitly refreshed disk scan state machine (Tauri-free core of
//! `ipc::worktree_disk`). Ordinary worktree listing does not touch this state or perform
//! disk measurement.

use crate::disk::{WorkspaceDiskProgress, WorktreeDiskRow};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::ssh_prefix::is_remote;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

pub const WORKTREE_DISK_SCAN_PROGRESS_EVENT: &str = "worktree_disk_scan_progress";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiskScanStatus {
    Running,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskScanSnapshot {
    pub workspace_id: String,
    pub scan_id: String,
    pub status: DiskScanStatus,
    pub progress: WorkspaceDiskProgress,
    /// Populated only after the entire scan completes, never during progress.
    pub rows: Vec<WorktreeDiskRow>,
    pub error: Option<IpcError>,
}

struct WorkspaceScan {
    current: DiskScanSnapshot,
    cancelled: Arc<AtomicBool>,
    completed: Option<DiskScanSnapshot>,
}

#[derive(Clone, Default)]
pub struct WorktreeDiskScans(Arc<Mutex<HashMap<String, WorkspaceScan>>>);

impl WorktreeDiskScans {
    pub fn remove_deleted(&self, workspace_id: &str, path: &Path) -> Option<DiskScanSnapshot> {
        let mut scans = self.0.lock();
        let scan = scans.get_mut(workspace_id)?;
        // Share publication's lock so an older worker cannot resurrect the row.
        scan.cancelled.store(true, Ordering::Release);
        let was_running = scan.current.status == DiskScanStatus::Running;
        if was_running {
            scan.current.status = DiskScanStatus::Cancelled;
            scan.current.progress.current_path = None;
            scan.current.error = Some(IpcError::new(
                IpcErrorCode::ScanCancelled,
                "Disk scan cancelled",
            ));
        }
        let mut removed = false;
        scan.current.rows.retain(|row| {
            let keep = row.worktree.path != path;
            removed |= !keep;
            keep
        });
        if let Some(completed) = &mut scan.completed {
            completed.rows.retain(|row| {
                let keep = row.worktree.path != path;
                removed |= !keep;
                keep
            });
        }
        if was_running {
            Some(scan.current.clone())
        } else if removed {
            scan.completed
                .clone()
                .or_else(|| Some(scan.current.clone()))
        } else {
            None
        }
    }

    pub fn begin(
        &self,
        workspace_id: &str,
        refresh: bool,
    ) -> (DiskScanSnapshot, Option<Arc<AtomicBool>>) {
        let mut scans = self.0.lock();
        if !refresh {
            if let Some(scan) = scans.get(workspace_id) {
                if scan.current.status == DiskScanStatus::Running {
                    return (scan.current.clone(), None);
                }
                if let Some(completed) = &scan.completed {
                    return (completed.clone(), None);
                }
            }
        }
        let completed = scans.get(workspace_id).and_then(|scan| {
            scan.cancelled.store(true, Ordering::Release);
            scan.completed.clone()
        });
        let current = DiskScanSnapshot {
            workspace_id: workspace_id.to_owned(),
            scan_id: uuid::Uuid::new_v4().to_string(),
            status: DiskScanStatus::Running,
            progress: WorkspaceDiskProgress::default(),
            rows: Vec::new(),
            error: None,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        scans.insert(
            workspace_id.to_owned(),
            WorkspaceScan {
                current: current.clone(),
                cancelled: cancelled.clone(),
                completed,
            },
        );
        (current, Some(cancelled))
    }

    pub fn result(&self, workspace_id: &str) -> Option<DiskScanSnapshot> {
        self.0
            .lock()
            .get(workspace_id)
            .map(|scan| scan.current.clone())
    }

    pub fn progress(
        &self,
        workspace_id: &str,
        scan_id: &str,
        progress: WorkspaceDiskProgress,
    ) -> Option<DiskScanSnapshot> {
        let mut scans = self.0.lock();
        let scan = scans.get_mut(workspace_id)?;
        if scan.current.scan_id != scan_id || scan.current.status != DiskScanStatus::Running {
            return None;
        }
        scan.current.progress = progress;
        Some(scan.current.clone())
    }

    pub fn finish(
        &self,
        workspace_id: &str,
        scan_id: &str,
        result: Result<Vec<WorktreeDiskRow>, IpcError>,
    ) -> Option<DiskScanSnapshot> {
        let mut scans = self.0.lock();
        let scan = scans.get_mut(workspace_id)?;
        // This check and cache publication share the cancellation lock. A worker
        // completing after cancel/refresh can never resurrect its partial result.
        if scan.current.scan_id != scan_id
            || scan.current.status != DiskScanStatus::Running
            || scan.cancelled.load(Ordering::Acquire)
        {
            return None;
        }
        scan.current.progress.current_path = None;
        match result {
            Ok(rows) => {
                scan.current.status = DiskScanStatus::Completed;
                scan.current.rows = rows;
                scan.completed = Some(scan.current.clone());
            }
            Err(error) => {
                scan.current.status = if error.code == IpcErrorCode::ScanCancelled {
                    DiskScanStatus::Cancelled
                } else {
                    DiskScanStatus::Failed
                };
                scan.current.error = Some(error);
            }
        }
        Some(scan.current.clone())
    }

    pub fn cancel(&self, workspace_id: &str, scan_id: &str) -> Option<DiskScanSnapshot> {
        let mut scans = self.0.lock();
        let scan = scans.get_mut(workspace_id)?;
        if scan.current.scan_id != scan_id || scan.current.status != DiskScanStatus::Running {
            return None;
        }
        scan.cancelled.store(true, Ordering::Release);
        scan.current.status = DiskScanStatus::Cancelled;
        scan.current.progress.current_path = None;
        scan.current.error = Some(IpcError::new(
            IpcErrorCode::ScanCancelled,
            "Disk scan cancelled",
        ));
        Some(scan.current.clone())
    }
}

pub fn require_local(workspace_id: &str) -> Result<(), IpcError> {
    if is_remote(workspace_id) {
        Err(IpcError::new(
            IpcErrorCode::Unsupported,
            "Disk scans are only available for local workspaces",
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(path: &str) -> WorktreeDiskRow {
        WorktreeDiskRow {
            worktree: crate::Worktree {
                path: path.into(),
                head: "abc123".into(),
                branch: None,
                bare: false,
                detached: true,
                locked: None,
                prunable: None,
            },
            size_bytes: Some(42),
            last_commit_at: None,
            is_dirty: Some(false),
            dirty_files: Vec::new(),
            error: None,
        }
    }

    fn completed_scan(scans: &WorktreeDiskScans) -> DiskScanSnapshot {
        let (started, _) = scans.begin("ws", false);
        scans
            .finish(
                "ws",
                &started.scan_id,
                Ok(vec![row("deleted"), row("kept")]),
            )
            .unwrap()
    }

    #[test]
    fn remove_deleted_returns_updated_completed_snapshot_and_reuse_cache() {
        let scans = WorktreeDiskScans::default();
        let completed = completed_scan(&scans);
        let updated = scans.remove_deleted("ws", Path::new("deleted")).unwrap();
        assert_eq!(updated.status, DiskScanStatus::Completed);
        assert_eq!(updated.scan_id, completed.scan_id);
        assert_eq!(updated.rows.len(), 1);
        assert_eq!(updated.rows[0].worktree.path, Path::new("kept"));
        let current = scans.result("ws").unwrap();
        assert_eq!(current.rows.len(), 1);
        assert_eq!(current.rows[0].worktree.path, Path::new("kept"));
        let (reused, worker) = scans.begin("ws", false);
        assert!(worker.is_none());
        assert_eq!(reused.rows.len(), 1);
        assert_eq!(reused.rows[0].worktree.path, Path::new("kept"));
        assert!(scans.remove_deleted("ws", Path::new("deleted")).is_none());
    }

    #[test]
    fn remove_deleted_returns_none_for_nonmatching_completed_paths() {
        let scans = WorktreeDiskScans::default();
        completed_scan(&scans);
        assert!(scans.remove_deleted("ws", Path::new("missing")).is_none());
        assert!(scans
            .remove_deleted("unknown", Path::new("deleted"))
            .is_none());
        assert_eq!(scans.result("ws").unwrap().rows.len(), 2);
        let (reused, worker) = scans.begin("ws", false);
        assert!(worker.is_none());
        assert_eq!(reused.rows.len(), 2);
    }

    #[test]
    fn remove_deleted_cancels_running_scan_and_rejects_stale_completion() {
        let scans = WorktreeDiskScans::default();
        completed_scan(&scans);
        let (running, worker) = scans.begin("ws", true);
        let updated = scans.remove_deleted("ws", Path::new("deleted")).unwrap();
        assert_eq!(updated.status, DiskScanStatus::Cancelled);
        assert!(updated.progress.current_path.is_none());
        assert_eq!(updated.error.unwrap().code, IpcErrorCode::ScanCancelled);
        assert!(worker.unwrap().load(Ordering::Acquire));
        assert!(scans
            .finish("ws", &running.scan_id, Ok(vec![row("deleted")]))
            .is_none());
        let (reused, worker) = scans.begin("ws", false);
        assert!(worker.is_none());
        assert_eq!(reused.status, DiskScanStatus::Completed);
        assert_eq!(reused.rows.len(), 1);
        assert_eq!(reused.rows[0].worktree.path, Path::new("kept"));
    }

    #[test]
    fn remove_deleted_returns_completed_cache_after_failed_refresh() {
        let scans = WorktreeDiskScans::default();
        let completed = completed_scan(&scans);
        let (refresh, _) = scans.begin("ws", true);
        scans
            .finish(
                "ws",
                &refresh.scan_id,
                Err(IpcError::internal("scan failed")),
            )
            .unwrap();
        let updated = scans.remove_deleted("ws", Path::new("deleted")).unwrap();
        assert_eq!(updated.status, DiskScanStatus::Completed);
        assert_eq!(updated.scan_id, completed.scan_id);
        assert_eq!(updated.rows.len(), 1);
        assert_eq!(updated.rows[0].worktree.path, Path::new("kept"));
        assert_eq!(scans.result("ws").unwrap().status, DiskScanStatus::Failed);
    }

    #[test]
    fn remove_deleted_returns_current_when_completed_cache_is_absent() {
        let scans = WorktreeDiskScans::default();
        completed_scan(&scans);
        scans.0.lock().get_mut("ws").unwrap().completed = None;
        let updated = scans.remove_deleted("ws", Path::new("deleted")).unwrap();
        assert_eq!(updated.status, DiskScanStatus::Completed);
        assert_eq!(updated.rows.len(), 1);
        assert_eq!(updated.rows[0].worktree.path, Path::new("kept"));
    }

    #[test]
    fn disk_scan_cancelled_and_superseded_workers_cannot_publish_partial_cache() {
        let scans = WorktreeDiskScans::default();
        let (first, _) = scans.begin("workspace", false);
        assert!(scans.cancel("workspace", &first.scan_id).is_some());
        scans.finish("workspace", &first.scan_id, Ok(Vec::new()));
        assert_eq!(
            scans.result("workspace").unwrap().status,
            DiskScanStatus::Cancelled
        );
        let (second, _) = scans.begin("workspace", false);
        assert_ne!(first.scan_id, second.scan_id);
        let (third, _) = scans.begin("workspace", true);
        scans.finish("workspace", &second.scan_id, Ok(Vec::new()));
        assert_eq!(scans.result("workspace").unwrap().scan_id, third.scan_id);
        assert_eq!(
            scans.result("workspace").unwrap().status,
            DiskScanStatus::Running
        );
        scans.finish("workspace", &third.scan_id, Ok(Vec::new()));
        let (refresh, _) = scans.begin("workspace", true);
        assert!(scans.cancel("workspace", &refresh.scan_id).is_some());
        let (cached, worker) = scans.begin("workspace", false);
        assert_eq!(cached.scan_id, third.scan_id);
        assert_eq!(cached.status, DiskScanStatus::Completed);
        assert!(worker.is_none());
    }
}
