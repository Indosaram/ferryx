//! Desktop Tauri command shims for remote file fetches, streaming previews, and unbounded
//! downloads across both SSH (`ssh:`) and paired-host (`daemon:`) workspaces.

#[cfg(feature = "desktop")]
use crate::ipc::{IpcError, IpcErrorCode};
pub use ferryx_ssh::remote_file::*;
#[cfg(feature = "desktop")]
use std::sync::Arc;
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

#[cfg(feature = "desktop")]
use crate::ipc::file_preview::{
    ensure_trusted_window_with, require_preview_service, FilePreviewService,
    RemotePreviewOpenRequest, RemotePreviewSource, RemoteProbeFuture, RemoteReadError,
    RemoteReadFuture,
};
#[cfg(feature = "desktop")]
use crate::ipc::file_preview_contract::FilePreviewPayload;
#[cfg(feature = "desktop")]
use ferryx_paired_host_runtime::file_read::{
    download_paired_file, resolve_host_session_id, PairedRangeError, PairedRemoteFileReader,
    RemoteDownloadDestination,
};
#[cfg(feature = "desktop")]
use ferryx_ssh::sftp_stream::{SshRangeError, SshRemoteFileReader};

#[cfg(feature = "desktop")]
struct PairedSourceAdapter<L: ferryx_daemon_client::daemon::client::DaemonLifecycle> {
    reader: PairedRemoteFileReader<L>,
}

#[cfg(feature = "desktop")]
impl<L: ferryx_daemon_client::daemon::client::DaemonLifecycle + 'static> RemotePreviewSource
    for PairedSourceAdapter<L>
{
    fn read_range(&self, offset: u64, len: usize) -> RemoteReadFuture<'_> {
        Box::pin(async move {
            self.reader.read_range(offset, len).await.map_err(|err| match err {
                PairedRangeError::Changed => RemoteReadError::Changed,
                PairedRangeError::Ipc(e) => RemoteReadError::Io(e.message),
            })
        })
    }

    fn has_changed(&self) -> RemoteProbeFuture<'_> {
        Box::pin(async move {
            self.reader
                .has_changed()
                .await
                .map_err(|e| RemoteReadError::Io(e.message))
        })
    }
}

#[cfg(feature = "desktop")]
struct SshSourceAdapter {
    reader: SshRemoteFileReader,
}

#[cfg(feature = "desktop")]
impl RemotePreviewSource for SshSourceAdapter {
    fn read_range(&self, offset: u64, len: usize) -> RemoteReadFuture<'_> {
        Box::pin(async move {
            self.reader.read_range(offset, len).await.map_err(|err| match err {
                SshRangeError::Changed => RemoteReadError::Changed,
                SshRangeError::Ipc(e) => RemoteReadError::Io(e.message),
            })
        })
    }

    fn has_changed(&self) -> RemoteProbeFuture<'_> {
        Box::pin(async move {
            self.reader
                .has_changed()
                .await
                .map_err(|e| RemoteReadError::Io(e.message))
        })
    }

    fn close(&self) {
        self.reader.close();
    }
}

#[cfg(feature = "desktop")]
fn is_paired_workspace(workspace_id: &str) -> bool {
    workspace_id.starts_with("daemon:")
}

#[cfg(feature = "desktop")]
fn resolve_download_dir<R: Runtime>(app: &AppHandle<R>) -> Result<std::path::PathBuf, IpcError> {
    app.path()
        .download_dir()
        .or_else(|_| app.path().app_cache_dir())
        .map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Failed to resolve Downloads directory: {e}"),
            )
        })
}

/// Opens a remote file preview directly through [`FilePreviewService`]'s loopback HTTP Range
/// server with no 8 MiB whole-file ceiling for streamable media (video, audio, PDF) and full
/// parity with local previews for images (32 MiB) and text (2 MiB).
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_file_preview_open<R: Runtime>(
    webview: tauri::Webview<R>,
    owner_id: Option<String>,
    workspace_id: String,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
) -> Result<FilePreviewPayload, IpcError> {
    let window_label = webview.label().to_string();
    ensure_trusted_window_with(&window_label, crate::window_registry::is_app_window_label)?;
    let service = require_preview_service(
        webview
            .try_state::<Arc<FilePreviewService>>()
            .map(|s| Arc::clone(s.inner())),
    )?;
    let app = webview.app_handle();

    let (remote_path, byte_length, initial_bytes, source): (
        String,
        u64,
        Vec<u8>,
        Arc<dyn RemotePreviewSource>,
    ) = if is_paired_workspace(&workspace_id) {
        let daemon = webview.state::<Arc<crate::daemon::DaemonClient>>();
        let data_dir = app.path().app_data_dir().map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Failed to resolve app data directory: {e}"),
            )
        })?;
        let host_session_id = resolve_host_session_id(session_id, |id| async {
            daemon
                .paired_terminal_descriptor(id)
                .await
                .map(|descriptor| descriptor.map(|d| d.target.session_id))
        })
        .await?;
        let opened = PairedRemoteFileReader::open_workspace(
            daemon.inner(),
            &data_dir,
            &workspace_id,
            host_session_id,
            cwd,
            path,
        )
        .await?;
        let remote_path = opened.reader.resolved_path().to_string();
        let byte_length = opened.reader.total_bytes();
        let initial_bytes = opened.initial_chunk;
        let adapter: Arc<dyn RemotePreviewSource> = Arc::new(PairedSourceAdapter {
            reader: opened.reader,
        });
        (remote_path, byte_length, initial_bytes, adapter)
    } else {
        let host_store = crate::ipc::ssh::get_ssh_store_path(app)?;
        let reader = open_workspace_ssh_file_reader(host_store, workspace_id, path, cwd).await?;
        let remote_path = reader.resolved_path().to_string();
        let byte_length = reader.total_bytes();
        let adapter: Arc<dyn RemotePreviewSource> = Arc::new(SshSourceAdapter { reader });
        (remote_path, byte_length, Vec::new(), adapter)
    };

    service
        .open_remote(RemotePreviewOpenRequest {
            window_label,
            owner_id: owner_id.unwrap_or_default(),
            remote_path,
            byte_length,
            initial_bytes,
            source,
            line,
            col,
        })
        .await
}

/// Streams any remote file (SSH or paired host) directly to disk (`"downloads"` or `"cache"`)
/// with no 8 MiB size cap and constant memory usage.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_file_download<R: Runtime>(
    webview: tauri::Webview<R>,
    workspace_id: String,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    destination: Option<String>,
) -> Result<RemoteFileFetched, IpcError> {
    ensure_trusted_window_with(webview.label(), crate::window_registry::is_app_window_label)?;
    let app = webview.app_handle();
    let to_downloads = match destination.as_deref() {
        None | Some("downloads") => true,
        Some("cache") => false,
        Some(other) => {
            return Err(IpcError::new(
                IpcErrorCode::InvalidRequest,
                format!("Unsupported download destination: {other}"),
            ));
        }
    };
    let cache_root = app.path().app_cache_dir().map_err(|e| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Failed to resolve app cache directory: {e}"),
        )
    })?;
    let download_dir = if to_downloads {
        Some(resolve_download_dir(app)?)
    } else {
        None
    };

    if is_paired_workspace(&workspace_id) {
        let daemon = webview.state::<Arc<crate::daemon::DaemonClient>>();
        let data_dir = app.path().app_data_dir().map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Failed to resolve app data directory: {e}"),
            )
        })?;
        let host_session_id = resolve_host_session_id(session_id, |id| async {
            daemon
                .paired_terminal_descriptor(id)
                .await
                .map(|descriptor| descriptor.map(|d| d.target.session_id))
        })
        .await?;
        let dest = if to_downloads {
            RemoteDownloadDestination::Downloads
        } else {
            RemoteDownloadDestination::Cache
        };
        let (local, remote_path, byte_length) = download_paired_file(
            daemon.inner(),
            &data_dir,
            &cache_root,
            download_dir.as_deref(),
            &workspace_id,
            host_session_id,
            cwd,
            path,
            dest,
        )
        .await?;
        Ok(RemoteFileFetched {
            local_path: local.to_string_lossy().into_owned(),
            remote_path,
            byte_length,
        })
    } else {
        let host_store = crate::ipc::ssh::get_ssh_store_path(app)?;
        download_workspace_ssh_file(
            host_store,
            cache_root,
            download_dir,
            workspace_id,
            path,
            cwd,
            to_downloads,
        )
        .await
    }
}
