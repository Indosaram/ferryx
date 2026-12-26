//! Desktop Tauri commands for session-local disk scans; the scan state machine lives in
//! [`ferryx_worktree::worktree_disk`].

use crate::ipc::{run_blocking, IpcError};
use crate::worktree::disk::collect_workspace;
use crate::worktree::WorkspaceRegistry;
use ferryx_worktree::worktree_disk::require_local;
pub use ferryx_worktree::worktree_disk::{
    DiskScanSnapshot, DiskScanStatus, WorktreeDiskScans, WORKTREE_DISK_SCAN_PROGRESS_EVENT,
};
use tauri::{AppHandle, Emitter, Runtime, State};

fn emit<R: Runtime>(app: &AppHandle<R>, snapshot: &DiskScanSnapshot) -> Result<(), IpcError> {
    app.emit(WORKTREE_DISK_SCAN_PROGRESS_EVENT, snapshot)
        .map_err(|error| IpcError::internal(format!("failed to emit disk scan progress: {error}")))
}

/// Returns immediately with the scan ID. Subscribe to progress BEFORE invoking.
/// refresh=false reuses running/completed scans; refresh=true cancels and replaces.
#[tauri::command]
pub async fn cmd_worktree_disk_scan_start<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    scans: State<'_, WorktreeDiskScans>,
    workspace_id: String,
    refresh: bool,
) -> Result<DiskScanSnapshot, IpcError> {
    require_local(&workspace_id)?;
    // Registry lookup only clones the already-validated manager; all filesystem
    // and Git work below is inside run_blocking.
    let manager = registry.manager(&workspace_id).map_err(IpcError::from)?;
    let scans = scans.inner().clone();
    let (snapshot, cancelled) = scans.begin(&workspace_id, refresh);
    let Some(cancelled) = cancelled else {
        return Ok(snapshot);
    };
    if let Err(error) = emit(&app, &snapshot) {
        scans.finish(&workspace_id, &snapshot.scan_id, Err(error.clone()));
        return Err(error);
    }
    let scan_id = snapshot.scan_id.clone();
    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
        let worker_scans = scans.clone();
        let worker_app = app.clone();
        let worker_workspace = workspace_id.clone();
        let worker_id = scan_id.clone();
        let result = run_blocking(move || {
            collect_workspace(&manager, &cancelled, |progress| {
                if let Some(snapshot) =
                    worker_scans.progress(&worker_workspace, &worker_id, progress)
                {
                    emit(&worker_app, &snapshot)?;
                }
                Ok(())
            })
        })
        .await;
        if let Some(snapshot) = scans.finish(&workspace_id, &scan_id, result) {
            // A failed terminal event remains observable through result lookup.
            // Log delivery failure rather than silently losing it.
            if let Err(error) = emit(&app, &snapshot) {
                tracing::error!(workspace_id, scan_id, error = %error, "disk scan terminal event delivery failed");
            }
        }
    }));
    Ok(snapshot)
}

#[tauri::command]
pub async fn cmd_worktree_disk_scan_cancel<R: Runtime>(
    app: AppHandle<R>,
    scans: State<'_, WorktreeDiskScans>,
    workspace_id: String,
    scan_id: String,
) -> Result<bool, IpcError> {
    require_local(&workspace_id)?;
    if let Some(snapshot) = scans.cancel(&workspace_id, &scan_id) {
        emit(&app, &snapshot)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Pure in-memory lookup: never starts or refreshes a scan.
#[tauri::command]
pub async fn cmd_worktree_disk_scan_result(
    scans: State<'_, WorktreeDiskScans>,
    workspace_id: String,
) -> Result<Option<DiskScanSnapshot>, IpcError> {
    require_local(&workspace_id)?;
    Ok(scans.result(&workspace_id))
}
