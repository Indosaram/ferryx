//! Desktop Tauri command shims for remote file fetches, streaming previews, unbounded
//! downloads (Downloads / cache / Save As), bounded large-file slicing, structured container
//! inspection, and verified remote Markdown/HTML relative asset loading across both SSH (`ssh:`)
//! and paired-host (`daemon:`) workspaces.

#[cfg(feature = "desktop")]
use crate::ipc::{IpcError, IpcErrorCode};
pub use ferryx_ssh::remote_file::*;
#[cfg(feature = "desktop")]
use std::path::{Path, PathBuf};
#[cfg(feature = "desktop")]
use std::sync::Arc;
#[cfg(feature = "desktop")]
use std::time::Duration;
#[cfg(feature = "desktop")]
use tauri::{AppHandle, Manager, Runtime};

#[cfg(feature = "desktop")]
const SSH_ASSET_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(feature = "desktop")]
const SSH_READ_NOISE_ALLOWANCE: usize = 64 * 1024;
#[cfg(feature = "desktop")]
const SSH_RAW_MARKER_TOKEN: &str = "__FERRYX_SSH_RAW_V1__";
#[cfg(feature = "desktop")]
const SSH_RAW_MARKER: &[u8] = b"__FERRYX_SSH_RAW_V1__\n";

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
            self.reader
                .read_range(offset, len)
                .await
                .map_err(|err| match err {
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
            self.reader
                .read_range(offset, len)
                .await
                .map_err(|err| match err {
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
pub(super) fn resolve_download_dir<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, IpcError> {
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

#[cfg(feature = "desktop")]
async fn open_remote_source_bundle<R: Runtime>(
    webview: &tauri::Webview<R>,
    workspace_id: String,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
) -> Result<(String, u64, Vec<u8>, Arc<dyn RemotePreviewSource>), IpcError> {
    let app = webview.app_handle();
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
        Ok((remote_path, byte_length, initial_bytes, adapter))
    } else {
        let host_store = crate::ipc::ssh::get_ssh_store_path(app)?;
        let reader = open_workspace_ssh_file_reader(host_store, workspace_id, path, cwd).await?;
        let remote_path = reader.resolved_path().to_string();
        let byte_length = reader.total_bytes();
        let adapter: Arc<dyn RemotePreviewSource> = Arc::new(SshSourceAdapter { reader });
        Ok((remote_path, byte_length, Vec::new(), adapter))
    }
}

#[cfg(feature = "desktop")]
async fn read_remote_source_range(
    source: &Arc<dyn RemotePreviewSource>,
    initial_bytes: &[u8],
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, IpcError> {
    let mut out = Vec::with_capacity(len);
    let mut cursor = offset;
    if cursor < initial_bytes.len() as u64 && out.len() < len {
        let start = cursor as usize;
        let take = (initial_bytes.len() - start).min(len - out.len());
        out.extend_from_slice(&initial_bytes[start..start + take]);
        cursor = cursor.saturating_add(take as u64);
    }
    while out.len() < len {
        let remaining = (len - out.len()).min(256 * 1024);
        let chunk = source
            .read_range(cursor, remaining)
            .await
            .map_err(|err| match err {
                RemoteReadError::Changed => IpcError::new(
                    IpcErrorCode::IoError,
                    "Remote file changed while it was being read",
                ),
                RemoteReadError::Io(msg) => IpcError::new(IpcErrorCode::IoError, msg),
            })?;
        if chunk.is_empty() {
            break;
        }
        let take = chunk.len().min(len - out.len());
        cursor = cursor.saturating_add(take as u64);
        out.extend_from_slice(&chunk[..take]);
    }
    Ok(out)
}

/// Validates a user-chosen Save As path against traversal, sensitive locations, symlinks, and dirs.
#[cfg(feature = "desktop")]
fn validate_save_as_destination(raw_save_path: &str) -> Result<PathBuf, IpcError> {
    if raw_save_path
        .bytes()
        .any(|b| b == 0 || b == b'\r' || b == b'\n')
    {
        return Err(IpcError::new(
            IpcErrorCode::InvalidPath,
            "Save As destination contains invalid characters",
        ));
    }
    let dest = PathBuf::from(raw_save_path);
    if !dest.is_absolute()
        || dest.file_name().is_none()
        || dest.parent().is_none()
        || dest
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(IpcError::new(
            IpcErrorCode::InvalidPath,
            "Save As destination must be an absolute file path without '..' segments",
        ));
    }
    if ferryx_foundation::sensitive_path::is_sensitive_path(&dest) {
        return Err(IpcError::new(
            IpcErrorCode::PermissionDenied,
            "Cannot save remote downloads to a sensitive system or credential path",
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() || meta.is_dir() {
            return Err(IpcError::new(
                IpcErrorCode::InvalidPath,
                "Save As destination cannot overwrite a directory or symbolic link",
            ));
        }
    }
    if let Some(parent) = dest.parent() {
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            if let Some(name) = dest.file_name() {
                let canon_dest = canon_parent.join(name);
                if ferryx_foundation::sensitive_path::is_sensitive_path(&canon_dest) {
                    return Err(IpcError::new(
                        IpcErrorCode::PermissionDenied,
                        "Cannot save remote downloads to a sensitive system or credential path",
                    ));
                }
            }
        }
    }
    Ok(dest)
}

#[cfg(feature = "desktop")]
async fn stream_remote_to_exact_path<R: Runtime>(
    webview: &tauri::Webview<R>,
    workspace_id: String,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    target_path: PathBuf,
) -> Result<RemoteFileFetched, IpcError> {
    use std::io::Write as _;
    let parent_dir = target_path
        .parent()
        .ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::InvalidPath,
                "Save As destination is missing a parent directory",
            )
        })?
        .to_path_buf();

    let (remote_path, total_bytes, initial_bytes, source) =
        open_remote_source_bundle(webview, workspace_id, path, cwd, session_id).await?;
    if initial_bytes.len() as u64 > total_bytes {
        source.close();
        return Err(IpcError::new(
            IpcErrorCode::IoError,
            "Remote host sent more bytes than the file holds",
        ));
    }

    let (temp_path, file) = crate::ipc::run_blocking(move || {
        ferryx_foundation::remote_file_cache::open_download_temp_file(&parent_dir)
    })
    .await?;
    let mut temp_guard =
        ferryx_foundation::remote_file_cache::TempFileGuard::new(temp_path.clone());
    let mut file_slot = Some(file);
    let mut written = 0u64;

    let stream_res: Result<(), IpcError> = async {
        if !initial_bytes.is_empty() {
            written = written.saturating_add(initial_bytes.len() as u64);
            let mut handle = file_slot.take().ok_or_else(|| {
                IpcError::new(IpcErrorCode::IoError, "Download handle closed unexpectedly")
            })?;
            let chunk = initial_bytes;
            handle = crate::ipc::run_blocking(move || {
                handle.write_all(&chunk).map_err(|e| {
                    IpcError::new(IpcErrorCode::IoError, format!("Failed to write file: {e}"))
                })?;
                Ok(handle)
            })
            .await?;
            file_slot = Some(handle);
        }
        while written < total_bytes {
            let want = (total_bytes - written).min(256 * 1024) as usize;
            let chunk = source
                .read_range(written, want)
                .await
                .map_err(|err| match err {
                    RemoteReadError::Changed => IpcError::new(
                        IpcErrorCode::IoError,
                        "Remote file changed while it was being saved",
                    ),
                    RemoteReadError::Io(msg) => IpcError::new(IpcErrorCode::IoError, msg),
                })?;
            if chunk.is_empty() {
                return Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "Remote file ended before its stated size",
                ));
            }
            written = written.saturating_add(chunk.len() as u64);
            if written > total_bytes {
                return Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "Remote host sent more bytes than the file holds",
                ));
            }
            let mut handle = file_slot.take().ok_or_else(|| {
                IpcError::new(IpcErrorCode::IoError, "Download handle closed unexpectedly")
            })?;
            handle = crate::ipc::run_blocking(move || {
                handle.write_all(&chunk).map_err(|e| {
                    IpcError::new(IpcErrorCode::IoError, format!("Failed to write file: {e}"))
                })?;
                Ok(handle)
            })
            .await?;
            file_slot = Some(handle);
        }
        if let Some(handle) = file_slot.take() {
            crate::ipc::run_blocking(move || {
                handle.sync_all().map_err(|e| {
                    IpcError::new(IpcErrorCode::IoError, format!("Failed to flush file: {e}"))
                })
            })
            .await?;
        }
        Ok(())
    }
    .await;

    source.close();
    if let Err(err) = stream_res {
        drop(file_slot);
        return Err(err);
    }

    let final_path = crate::ipc::run_blocking(move || {
        ferryx_foundation::remote_file_cache::publish_download_temp_file_exact(
            &target_path,
            &temp_path,
        )
    })
    .await?;
    temp_guard.disarm();
    Ok(RemoteFileFetched {
        local_path: final_path.to_string_lossy().into_owned(),
        remote_path,
        byte_length: written,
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

    let (remote_path, byte_length, initial_bytes, source) =
        open_remote_source_bundle(&webview, workspace_id, path, cwd, session_id).await?;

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

/// Streams any remote file (SSH or paired host) directly to disk (`"downloads"`, `"cache"`,
/// or an explicit `save_path` chosen via the native Save As dialog) with no 8 MiB size cap
/// and constant memory usage.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_file_download<R: Runtime>(
    webview: tauri::Webview<R>,
    workspace_id: String,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    destination: Option<String>,
    save_path: Option<String>,
) -> Result<RemoteFileFetched, IpcError> {
    ensure_trusted_window_with(webview.label(), crate::window_registry::is_app_window_label)?;
    let app = webview.app_handle();

    if let Some(raw_save_path) = save_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let raw_owned = raw_save_path.to_string();
        let target_path =
            crate::ipc::run_blocking(move || validate_save_as_destination(&raw_owned)).await?;
        return stream_remote_to_exact_path(
            &webview,
            workspace_id,
            path,
            cwd,
            session_id,
            target_path,
        )
        .await;
    }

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

/// Reads a bounded head/tail/offset text slice from a remote file (SSH or paired host) of any size.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_file_preview_read_slice<R: Runtime>(
    webview: tauri::Webview<R>,
    workspace_id: String,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    mode: ferryx_file_preview::structured::FilePreviewSliceMode,
    offset: Option<u64>,
    max_bytes: Option<usize>,
) -> Result<ferryx_file_preview::structured::FilePreviewSliceResponse, IpcError> {
    ensure_trusted_window_with(webview.label(), crate::window_registry::is_app_window_label)?;
    let (remote_path, total_bytes, initial_bytes, source) =
        open_remote_source_bundle(&webview, workspace_id, path, cwd, session_id).await?;
    let max_len = ferryx_file_preview::structured::clamp_slice_bytes(max_bytes);
    let (start, len) =
        ferryx_file_preview::structured::compute_slice_window(total_bytes, mode, offset, max_len);
    let bytes = read_remote_source_range(&source, &initial_bytes, start, len).await;
    source.close();
    let bytes = bytes?;
    let display_name = remote_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&remote_path)
        .to_string();
    Ok(ferryx_file_preview::structured::build_text_slice_response(
        display_name,
        remote_path,
        total_bytes,
        start,
        &bytes,
        None,
    ))
}

/// Inspects a remote archive (`.zip`, `.tar`, `.tar.gz`, `.tgz`, `.gz`) or Office document
/// (`.xlsx`, `.docx`, `.pptx`) safely with bounded memory usage (32 MiB ceiling).
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_file_preview_inspect<R: Runtime>(
    webview: tauri::Webview<R>,
    workspace_id: String,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    entry_path: Option<String>,
) -> Result<ferryx_file_preview::structured::FilePreviewStructuredPayload, IpcError> {
    ensure_trusted_window_with(webview.label(), crate::window_registry::is_app_window_label)?;
    let (remote_path, total_bytes, initial_bytes, source) =
        open_remote_source_bundle(&webview, workspace_id, path, cwd, session_id).await?;
    if total_bytes > ferryx_file_preview::structured::MAX_STRUCTURED_CONTAINER_BYTES {
        source.close();
        return Err(IpcError::new(
            IpcErrorCode::Unsupported,
            format!(
                "This remote file is larger than {} MiB and cannot be unpacked inline.",
                ferryx_file_preview::structured::MAX_STRUCTURED_CONTAINER_BYTES / (1024 * 1024)
            ),
        ));
    }
    let bytes = read_remote_source_range(&source, &initial_bytes, 0, total_bytes as usize).await;
    source.close();
    let bytes = bytes?;
    let display_name = remote_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&remote_path)
        .to_string();
    crate::ipc::run_blocking(move || {
        ferryx_file_preview::structured::inspect_structured_bytes(
            &display_name,
            &remote_path,
            &bytes,
            entry_path.as_deref(),
        )
    })
    .await
}

#[cfg(feature = "desktop")]
fn quote_posix(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(feature = "desktop")]
fn posix_path_arg(remote_path: &str) -> String {
    if remote_path == "~" {
        "\"$HOME\"".to_string()
    } else if let Some(suffix) = remote_path.strip_prefix("~/") {
        format!("\"$HOME\"/{}", quote_posix(suffix))
    } else {
        quote_posix(remote_path)
    }
}

#[cfg(feature = "desktop")]
fn ps_path_assign(remote_path: &str) -> String {
    use ferryx_ssh::runtime::powershell_data;
    if remote_path == "~" {
        "$p=$HOME".to_string()
    } else if let Some(suffix) = remote_path.strip_prefix("~\\") {
        format!("$p=Join-Path $HOME {}", powershell_data(suffix))
    } else {
        format!("$p={}", powershell_data(remote_path))
    }
}

#[cfg(feature = "desktop")]
async fn read_ssh_asset_no_follow<R: Runtime>(
    app: &AppHandle<R>,
    workspace_id: String,
    path: String,
    cwd: Option<String>,
    max_bytes: usize,
) -> Result<Vec<u8>, IpcError> {
    use base64::Engine as _;
    let host_store = crate::ipc::ssh::get_ssh_store_path(app)?;
    let (project, host) =
        crate::ipc::run_blocking(move || ferryx_ssh::projects::resolve(&host_store, &workspace_id))
            .await?;
    let windows = project.platform == Some(ferryx_ssh::runtime::RemotePlatform::Windows);
    let base = remote_fetch_base(&path, cwd.as_deref(), windows)?;
    let remote_path = if windows {
        windows_remote_target_path(&path, base)?
    } else {
        remote_target_path(&path, base)?
    };

    let (command, max_wire_bytes) = if windows {
        let assign = ps_path_assign(&remote_path);
        let script = format!(
            "{assign}; \
             if ([IO.Directory]::Exists($p) -or -not [IO.File]::Exists($p)) {{ exit 3 }}; \
             if (([IO.File]::GetAttributes($p) -band [IO.FileAttributes]::ReparsePoint) -ne 0) {{ exit 3 }}; \
             $n={}; \
             try {{ $f=[IO.File]::Open($p,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::ReadWrite) }} \
             catch [IO.FileNotFoundException],[IO.DirectoryNotFoundException] {{ exit 3 }}; \
             try {{ \
               $alloc=[int][Math]::Min([int64]$n, $f.Length); \
               $buf=New-Object byte[] $alloc; $t=0; \
               while ($t -lt $alloc) {{ $r=$f.Read($buf,$t,$alloc-$t); if ($r -le 0) {{ break }}; $t+=$r }}; \
               [Console]::Out.Write(\"{SSH_RAW_MARKER_TOKEN}`n\" + [Convert]::ToBase64String($buf,0,$t)) \
             }} finally {{ $f.Dispose() }}",
            max_bytes + 1
        );
        let cmd = ferryx_ssh::runtime::RemoteExecutor::Powershell.command(&script);
        let wire =
            (max_bytes + 1).div_ceil(3) * 4 + SSH_RAW_MARKER.len() + SSH_READ_NOISE_ALLOWANCE;
        (cmd, wire)
    } else {
        let arg = posix_path_arg(&remote_path);
        let inner = format!(
            "test -f \"$1\" && ! test -L \"$1\" && test -r \"$1\" || exit 3; printf '%s\\n' '{SSH_RAW_MARKER_TOKEN}'; head -c {} -- \"$1\"",
            max_bytes + 1
        );
        let cmd = format!("sh -c {} _ {arg}", quote_posix(&inner));
        let wire = max_bytes + 1 + SSH_RAW_MARKER.len() + SSH_READ_NOISE_ALLOWANCE;
        (cmd, wire)
    };
    let plan = ferryx_ssh::direct::ssh_plan(&host, command, false)?;
    let raw =
        ferryx_ssh::direct::bounded_output_with_limit(&plan, SSH_ASSET_TIMEOUT, max_wire_bytes)
            .await?;
    let payload = raw
        .windows(SSH_RAW_MARKER.len())
        .position(|w| w == SSH_RAW_MARKER)
        .map(|at| &raw[at + SSH_RAW_MARKER.len()..])
        .ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::ParseError,
                "Remote asset response is missing its start marker",
            )
        })?;
    let bytes = if windows {
        let clean: Vec<u8> = payload
            .iter()
            .copied()
            .filter(|b| !b.is_ascii_whitespace())
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(clean)
            .map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("Remote asset response is not valid base64: {e}"),
                )
            })?
    } else {
        payload.to_vec()
    };
    ferryx_foundation::remote_file_cache::ensure_within_limit(bytes.len(), max_bytes)?;
    Ok(bytes)
}

#[cfg(feature = "desktop")]
fn reference_matches_hop(doc_refs: &[String], requested_hop: &str) -> bool {
    let strip = |value: &str| {
        let trimmed = value.trim();
        let bare = trimmed.split(['?', '#']).next().unwrap_or("");
        ferryx_foundation::preview_assets::percent_decoded(bare)
            .unwrap_or_else(|| bare.to_string())
            .replace('\\', "/")
    };
    let norm_hop = strip(requested_hop);
    let norm_hop_trimmed = norm_hop.strip_prefix("./").unwrap_or(&norm_hop);
    doc_refs.iter().any(|candidate| {
        let norm_cand = strip(candidate);
        let norm_cand_trimmed = norm_cand.strip_prefix("./").unwrap_or(&norm_cand);
        norm_cand == norm_hop || norm_cand_trimmed == norm_hop_trimmed
    })
}

/// Loads a relative image/stylesheet/font/media asset referenced by an actively previewed remote
/// Markdown or HTML document. Requires the calling window's active `parent_handle`, verifies each
/// hop is referenced by the open document (and any intermediate stylesheet), enforces containment
/// inside the document's parent directory, and refuses remote symlinks.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_file_preview_open_asset<R: Runtime>(
    webview: tauri::Webview<R>,
    parent_handle: String,
    workspace_id: String,
    document_path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    chain: Vec<String>,
) -> Result<ferryx_foundation::preview_assets::AssetBody, IpcError> {
    use base64::Engine as _;
    ensure_trusted_window_with(webview.label(), crate::window_registry::is_app_window_label)?;
    let service = require_preview_service(
        webview
            .try_state::<Arc<FilePreviewService>>()
            .map(|s| Arc::clone(s.inner())),
    )?;

    let (cached_doc_path, mut current_doc_text) = service
        .read_document_for_remote_asset(webview.label(), &parent_handle)
        .await?;
    let mut current_doc_path = cached_doc_path.unwrap_or_else(|| PathBuf::from(&document_path));

    let (_, final_media_type) =
        ferryx_file_preview::structured::resolve_remote_asset_path(&document_path, &chain)?;

    let max_bytes = ferryx_foundation::preview_assets::MAX_ASSET_BYTES as usize;
    let mut final_bytes = Vec::new();

    for idx in 0..chain.len() {
        let hop = &chain[idx];
        let refs = ferryx_foundation::preview_assets::document_references(
            &current_doc_path,
            &current_doc_text,
        );
        if !reference_matches_hop(&refs.references, hop) {
            return Err(IpcError::new(
                IpcErrorCode::PermissionDenied,
                "Requested remote asset is not referenced by the open document",
            ));
        }
        let (hop_remote_path, hop_media_type) =
            ferryx_file_preview::structured::resolve_remote_asset_path(
                &document_path,
                &chain[..=idx],
            )?;

        let bytes = if is_paired_workspace(&workspace_id) {
            let (_, total_bytes, initial_bytes, source) = open_remote_source_bundle(
                &webview,
                workspace_id.clone(),
                hop_remote_path.clone(),
                cwd.clone(),
                session_id.clone(),
            )
            .await?;
            if total_bytes > ferryx_foundation::preview_assets::MAX_ASSET_BYTES {
                source.close();
                return Err(IpcError::new(
                    IpcErrorCode::Unsupported,
                    "Remote document asset exceeds maximum inline size",
                ));
            }
            let data =
                read_remote_source_range(&source, &initial_bytes, 0, total_bytes as usize).await;
            source.close();
            data?
        } else {
            read_ssh_asset_no_follow(
                webview.app_handle(),
                workspace_id.clone(),
                hop_remote_path.clone(),
                cwd.clone(),
                max_bytes,
            )
            .await?
        };

        if idx + 1 < chain.len() {
            if hop_media_type != "text/css" {
                return Err(IpcError::new(
                    IpcErrorCode::InvalidRequest,
                    "Only stylesheets may reference nested remote assets",
                ));
            }
            current_doc_path = Path::new(&hop_remote_path).to_path_buf();
            current_doc_text = String::from_utf8_lossy(&bytes).into_owned();
        } else {
            final_bytes = bytes;
        }
    }

    Ok(ferryx_foundation::preview_assets::AssetBody {
        media_type: final_media_type,
        data_base64: base64::engine::general_purpose::STANDARD.encode(final_bytes),
    })
}
