//! Desktop Tauri commands for remote SSH projects; the pure registration and listing logic
//! lives in [`ferryx_ssh::project_remote`].

use crate::daemon::DaemonClient;
use crate::ipc::IpcError;
pub use ferryx_ssh::project_remote::{
    list_remote_projects, register_remote_project, RegisterRemoteProjectRequest,
    RegisteredRemoteProject,
};
use std::sync::Arc;
use tauri::{AppHandle, Runtime, State};

#[tauri::command]
pub async fn cmd_project_list_remote<R: Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<RegisteredRemoteProject>, IpcError> {
    let path = super::ssh::get_ssh_store_path(&app)?;
    list_remote_projects(path).await
}

#[tauri::command]
pub async fn cmd_project_register_remote<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    request: RegisterRemoteProjectRequest,
) -> Result<RegisteredRemoteProject, IpcError> {
    let path = super::ssh::get_ssh_store_path(&app)?;
    // Fail before creating durable state if the local PTY daemon is unavailable.
    daemon_client.ping().await?;
    register_remote_project(path, request).await
}

#[tauri::command]
pub async fn cmd_ssh_list_directories<R: Runtime>(
    app: AppHandle<R>,
    request: crate::ssh::browse::ListDirectoriesRequest,
) -> Result<crate::ssh::browse::DirectoryListing, IpcError> {
    let path = super::ssh::get_ssh_store_path(&app)?;
    crate::ssh::browse::list_directories(path, request).await
}

#[cfg(test)]
#[path = "project_remote_tests.rs"]
mod tests;
