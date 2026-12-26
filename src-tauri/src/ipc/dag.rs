use crate::dag::journal::{DagRunSnapshot, DagRunSummary};
use crate::ipc::error::IpcError;
use ferryx_dag::ipc_local::{DagEvent, DagEventSink};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};

pub use ferryx_dag::ipc_local::{
    dag_watched_roots, DagRunUpdatedPayload, DagWatchFailureCode, DagWatchFailurePayload,
    DagWatchProjectResponse,
};
#[allow(unused_imports)]
pub(crate) use ferryx_paired_host_runtime::dag_watch::{
    classify_paired_watch_error, classify_paired_watch_failure, classify_ssh_ipc_error,
    decide_ssh_watch_step, decide_ssh_watch_step_with_budget, wait_ssh_capability_retry,
    SshCapabilityRetryAction, SshWatchBudget, SshWatchTarget,
};
pub use ferryx_paired_host_runtime::dag_watch::{
    SshWatchDecision, SshWatchFailureKind, DEFAULT_TERMINAL_FAILURE_BUDGET,
    DEFAULT_TRANSPORT_FAILURE_BUDGET,
};

fn dag_event_sink<R: tauri::Runtime>(app: AppHandle<R>) -> DagEventSink {
    Arc::new(move |event| match event {
        DagEvent::RunUpdated(payload) => {
            if let Err(error) = app.emit("dag-run-updated", &payload) {
                tracing::debug!("Failed to emit dag-run-updated event: {error}");
            }
        }
        DagEvent::WatchStatus(payload) => {
            let _ = app.emit("dag-watch-status", &payload);
        }
    })
}

/// Registers a per-project dag journal watcher (idempotent per canonical path) and
/// returns the current run inventory and canonical project path so the UI can
/// hydrate immediately.
#[tauri::command]
pub async fn dag_watch_project<R: tauri::Runtime>(
    project_path: String,
    app: AppHandle<R>,
) -> Result<DagWatchProjectResponse, IpcError> {
    ferryx_dag::ipc_local::watch_project(project_path, dag_event_sink(app)).await
}

#[tauri::command]
pub async fn dag_watch_paired_project<R: tauri::Runtime>(
    workspace_id: String,
    remote_path: String,
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<crate::daemon::client::DaemonClient>>,
) -> Result<DagWatchProjectResponse, IpcError> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| IpcError::internal(e.to_string()))?;
    ferryx_paired_host_runtime::dag_watch::watch_paired_project(
        data_dir,
        workspace_id,
        remote_path,
        Arc::clone(daemon_client.inner()),
        dag_event_sink(app),
    )
    .await
}

/// Watches the DAG runs of an SSH project. The SSH host's own Ferryx daemon owns that journal, so
/// the host is paired over SSH and its runs stream exactly as a paired project's do, under the
/// `ssh:` key the UI watches.
#[tauri::command]
pub async fn dag_watch_ssh_project<R: tauri::Runtime>(
    workspace_id: String,
    remote_path: String,
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<crate::daemon::client::DaemonClient>>,
) -> Result<DagWatchProjectResponse, IpcError> {
    let store = crate::ipc::ssh::get_ssh_store_path(&app)?;
    ferryx_paired_host_runtime::dag_watch::watch_ssh_project(
        store,
        workspace_id,
        remote_path,
        Arc::clone(daemon_client.inner()),
        dag_event_sink(app),
    )
    .await
}

#[tauri::command]
pub async fn dag_unwatch_project(project_path: String) -> Result<(), IpcError> {
    ferryx_dag::ipc_local::unwatch_project(&project_path);
    Ok(())
}

/// Scans one level of sibling directories under each registered project root for
/// repositories that carry a dag journal, so runs rooted in a directory Ferryx never
/// registered (e.g. an agent session resumed from a different cwd) still reach the store.
#[tauri::command]
pub async fn dag_discover_watch_roots(project_roots: Vec<String>) -> Result<Vec<String>, IpcError> {
    ferryx_dag::ipc_local::discover_watch_roots(project_roots).await
}

#[tauri::command]
pub async fn dag_list_runs(project_path: String) -> Result<Vec<DagRunSummary>, IpcError> {
    ferryx_dag::ipc_local::list_runs(project_path).await
}

#[tauri::command]
pub async fn dag_get_run(
    project_path: String,
    run_id: String,
) -> Result<Option<DagRunSnapshot>, IpcError> {
    ferryx_dag::ipc_local::get_run(project_path, run_id).await
}

#[tauri::command]
pub async fn dag_read_node_artifact(
    project_path: String,
    relative_path: String,
) -> Result<String, IpcError> {
    ferryx_dag::ipc_local::read_node_artifact(project_path, relative_path).await
}
