//! Desktop Tauri command shim for remote SSH file fetches; POSIX/Windows path validation
//! and SSH byte fetching live in [`ferryx_ssh::remote_file`].

#[cfg(feature = "desktop")]
use crate::ipc::{IpcError, IpcErrorCode};
pub use ferryx_ssh::remote_file::*;
#[cfg(feature = "desktop")]
use tauri::{AppHandle, Manager, Runtime};

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_file_fetch<R: Runtime>(
    app: AppHandle<R>,
    workspace_id: String,
    path: String,
    cwd: Option<String>,
) -> Result<RemoteFileFetched, IpcError> {
    let host_store = crate::ipc::ssh::get_ssh_store_path(&app)?;
    let cache_root = app.path().app_cache_dir().map_err(|e| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Failed to resolve app cache directory: {e}"),
        )
    })?;
    fetch_workspace_remote_file(host_store, cache_root, workspace_id, path, cwd).await
}
