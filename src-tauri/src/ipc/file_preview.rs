//! Thin Tauri command adapters for file preview; the capability HTTP server,
//! handle registry, decoders, sniffers, range parser, and contract tests live
//! in [`ferryx_file_preview::file_preview`].

use crate::ipc::error::IpcError;
use crate::ipc::file_preview_contract::{
    admit_session_cwd, app_remote_files_root, preview_error, resolve_local_session_cwd,
    FilePreviewChildAsset, FilePreviewErrorReason, FilePreviewPayload, FilePreviewResolved,
};
pub use ferryx_file_preview::file_preview::*;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::Manager;

/// Opens a preview for a terminal file token. The live working directory comes
/// from the shared resolution seam, so external open and preview agree.
#[tauri::command]
pub async fn cmd_file_preview_open<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    owner_id: Option<String>,
    path: String,
    backend_session_id: Option<String>,
    workspace_id: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
) -> Result<FilePreviewPayload, IpcError> {
    let service = managed_preview_service(&webview)?;
    let daemon_client = webview.state::<Arc<crate::daemon::DaemonClient>>();
    let window_label = webview.label().to_string();
    ensure_trusted_window_with(&window_label, crate::window_registry::is_app_window_label)?;
    let cwd = admitted_session_cwd(
        &webview,
        &daemon_client,
        &path,
        backend_session_id.as_deref(),
        workspace_id,
    )
    .await?;
    if cwd.is_none() && needs_session_cwd(&path) {
        return Err(preview_error(
            FilePreviewErrorReason::MissingFile,
            "The terminal's current directory could not be read. Use an absolute file path.",
            None,
        ));
    }
    service
        .open(FilePreviewOpenRequest {
            window_label,
            owner_id: owner_id.unwrap_or_default(),
            path,
            cwd,
            line,
            col,
        })
        .await
}

/// Session cwd for a preview request, admitted through the shared policy in
/// [`crate::ipc::file_preview_contract::admit_session_cwd`].
///
/// An absent or empty `backend_session_id` (the `ferryx open` CLI) skips the
/// session lookup entirely: the path must then be absolute or `~`-rooted.
async fn admitted_session_cwd<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    daemon_client: &tauri::State<'_, Arc<crate::daemon::DaemonClient>>,
    path: &str,
    backend_session_id: Option<&str>,
    workspace_id: Option<String>,
) -> Result<Option<PathBuf>, IpcError> {
    let Some(backend_session_id) = backend_session_id.filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let session = resolve_local_session_cwd(Some(daemon_client.inner()), backend_session_id).await;
    let remote_files_root = app_remote_files_root(webview);
    let path = path.to_string();
    crate::ipc::run_blocking(move || {
        admit_session_cwd(
            &path,
            session,
            workspace_id.as_deref(),
            None,
            remote_files_root.as_deref(),
        )
    })
    .await
    .map_err(map_session_error)
}

/// Markdown child image capability under the open document's directory.
#[tauri::command]
pub async fn cmd_file_preview_open_child<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    parent_handle: String,
    relative_path: String,
) -> Result<FilePreviewChildAsset, IpcError> {
    managed_preview_service(&webview)?
        .open_child_image(webview.label(), &parent_handle, &relative_path)
        .await
}

/// Markdown document link: an explicit preview request under the same boundary.
#[tauri::command]
pub async fn cmd_file_preview_open_child_document<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    parent_handle: String,
    relative_path: String,
) -> Result<FilePreviewPayload, IpcError> {
    managed_preview_service(&webview)?
        .open_child_document(webview.label(), &parent_handle, &relative_path)
        .await
}

/// Looks the service up with `try_state`: a plain `state()` panics when it was never
/// managed, which is the case after a failed start.
fn managed_preview_service<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
) -> Result<Arc<FilePreviewService>, IpcError> {
    require_preview_service(
        webview
            .try_state::<Arc<FilePreviewService>>()
            .map(|service| Arc::clone(service.inner())),
    )
}

/// Idempotent revocation of one capability owned by the calling window.
#[tauri::command]
pub async fn cmd_file_preview_close<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    handle: String,
) -> Result<(), IpcError> {
    // Without a service no capability was ever issued, so there is nothing to revoke.
    if let Some(service) = webview.try_state::<Arc<FilePreviewService>>() {
        service.close(webview.label(), &handle);
    }
    Ok(())
}

/// Resolves a file preview target token and reports canonical path and status.
#[tauri::command]
pub async fn cmd_file_preview_resolve<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    daemon_client: tauri::State<'_, Arc<crate::daemon::DaemonClient>>,
    path: String,
    backend_session_id: Option<String>,
    workspace_id: Option<String>,
) -> Result<FilePreviewResolved, IpcError> {
    let window_label = webview.label().to_string();
    ensure_trusted_window_with(&window_label, crate::window_registry::is_app_window_label)?;
    let cwd = admitted_session_cwd(
        &webview,
        &daemon_client,
        &path,
        backend_session_id.as_deref(),
        workspace_id,
    )
    .await?;
    if cwd.is_none() && needs_session_cwd(&path) {
        return Err(preview_error(
            FilePreviewErrorReason::MissingFile,
            "The terminal's current directory could not be read. Use an absolute file path.",
            None,
        ));
    }
    crate::ipc::run_blocking(move || {
        Ok(resolve_preview_target(
            &path,
            cwd.as_deref(),
            crate::ipc::file_link::home_dir(),
        ))
    })
    .await
}

/// Checks whether an opened file preview has changed on disk since it was opened.
#[tauri::command]
pub async fn cmd_file_preview_changed<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    handle: String,
) -> Result<bool, IpcError> {
    managed_preview_service(&webview)?
        .changed(webview.label(), &handle)
        .await
}

#[cfg(test)]
#[path = "file_preview_tests.rs"]
mod file_preview_tests;
