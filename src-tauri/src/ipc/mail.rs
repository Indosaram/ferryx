//! The mail pane's backend calls. Every call goes to the daemon-owned mail backend, so mail keeps
//! syncing with no window open and every window shares one store.

use std::sync::Arc;

use tauri::{AppHandle, Emitter, State};

use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::ipc::{IpcError, IpcErrorCode};

/// The Tauri event carrying one `ferryx_mail::host::MailEvent`.
pub const MAIL_EVENT: &str = "mail://event";

/// Runs one mail UI method (`method` with its positional `args` array) in the daemon.
/// Refusals keep their wire code (`MAIL_UNKNOWN_METHOD`, `MAIL_FAILED`, `MAIL_UNAVAILABLE`, ...).
#[tauri::command]
pub async fn cmd_mail_call(
    daemon_client: State<'_, Arc<DaemonClient>>,
    method: String,
    args: serde_json::Value,
) -> Result<serde_json::Value, IpcError> {
    match daemon_client.send_request(DaemonRequest::Mail { method, args }).await? {
        DaemonResponse::MailOk { value } => Ok(value),
        DaemonResponse::Error { message, code, details } => {
            let mut error = IpcError::new(
                code.as_deref().map(IpcErrorCode::from_code_str).unwrap_or(IpcErrorCode::DaemonUpgradeRequired),
                message,
            );
            error.details = details;
            Err(error)
        }
        _ => Err(IpcError::internal("Unexpected daemon mail response")),
    }
}

/// The folder the mail backend writes fetched attachments to (`<data>/mail/AttachmentCache`).
fn attachment_cache() -> Result<std::path::PathBuf, IpcError> {
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        .map(|dir| dir.join("mail").join("AttachmentCache"))
        .ok_or_else(|| IpcError::new(IpcErrorCode::IoError, "no Ferryx data directory"))
}

/// `path` (an answer of the backend's `DownloadAttachment`) if it is a file inside the
/// attachment cache; the webview never hands an arbitrary path to the system opener.
fn cached_attachment(path: &str) -> Result<std::path::PathBuf, IpcError> {
    let invalid = || IpcError::new(IpcErrorCode::InvalidArgument, "not a fetched mail attachment");
    let cache = attachment_cache()?.canonicalize().map_err(|_| invalid())?;
    let file = std::path::Path::new(path).canonicalize().map_err(|_| invalid())?;
    if file.starts_with(&cache) && file.is_file() {
        Ok(file)
    } else {
        Err(invalid())
    }
}

/// Opens a fetched attachment in the system's default app.
#[tauri::command]
pub async fn cmd_mail_open_attachment(path: String) -> Result<(), IpcError> {
    crate::ipc::run_blocking(move || {
        let file = cached_attachment(&path)?;
        crate::ipc::browser::open_system_target(file.as_os_str())
    })
    .await
}

/// Copies a fetched attachment into the Downloads folder under a free name and returns where.
#[tauri::command]
pub async fn cmd_mail_save_attachment<R: tauri::Runtime>(
    app: AppHandle<R>,
    path: String,
    filename: String,
) -> Result<String, IpcError> {
    use tauri::Manager;
    let downloads = app
        .path()
        .download_dir()
        .or_else(|_| app.path().home_dir())
        .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
    crate::ipc::run_blocking(move || {
        let file = cached_attachment(&path)?;
        std::fs::create_dir_all(&downloads)
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
        let target = crate::browser::system::unique_download_path(&downloads, &filename, |p| p.exists());
        std::fs::copy(&file, &target)
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
        Ok(target.to_string_lossy().into_owned())
    })
    .await
}

/// Starts forwarding the daemon's mail events to every window as `mail://event`. Idempotent:
/// one forwarder runs per app, and it restarts after the daemon connection drops (handover,
/// daemon restart) once a window calls this again.
#[tauri::command]
pub async fn cmd_mail_watch<R: tauri::Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<bool, IpcError> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WATCHING: AtomicBool = AtomicBool::new(false);
    if WATCHING.swap(true, Ordering::SeqCst) {
        return Ok(true);
    }
    let mut events = match daemon_client.subscribe_mail().await {
        Ok(Some(events)) => events,
        Ok(None) => {
            WATCHING.store(false, Ordering::SeqCst);
            return Ok(false);
        }
        Err(error) => {
            WATCHING.store(false, Ordering::SeqCst);
            return Err(error);
        }
    };
    tauri::async_runtime::spawn(async move {
        while let Some(event) = events.recv().await {
            if let Err(error) = app.emit(MAIL_EVENT, &event) {
                tracing::debug!(%error, "mail event was not emitted");
            }
        }
        WATCHING.store(false, Ordering::SeqCst);
    });
    Ok(true)
}
