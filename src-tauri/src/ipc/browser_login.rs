//! Desktop Tauri command for one-shot single-site login handoff (plan todo 15).
//!
//! Routes directly to the local daemon (`DaemonRequest::BrowserLoginSend`), where local OS
//! presence is enforced before exporting cookies/localStorage strictly in memory, sealing to the
//! target machine's vault X25519 key, signing with this machine's vault Ed25519 key, and
//! sending over the paired-host channel. No cookies or keys ever cross to the renderer.

use std::sync::Arc;

use crate::browser::login_handoff::LoginHandoffResult;
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::ipc::error::{IpcError, IpcErrorCode};

fn map_daemon_error(
    message: String,
    code: Option<String>,
    details: Option<serde_json::Value>,
) -> IpcError {
    let code = code
        .as_deref()
        .map(IpcErrorCode::from_code_str)
        .unwrap_or_else(|| IpcErrorCode::Custom("LOGIN_HANDOFF_FAILED".into()));
    let error = IpcError::new(code, message);
    match details {
        Some(details) => error.with_details(details),
        None => error,
    }
}

/// Sends one site's login (cookies + `localStorage` for the tab's registrable domain ONLY) to
/// `target_host` once, after confirming local OS presence on this machine.
#[tauri::command]
pub async fn cmd_browser_login_send(
    daemon: tauri::State<'_, Arc<DaemonClient>>,
    browser_id: String,
    target_host: String,
) -> Result<LoginHandoffResult, IpcError> {
    match daemon
        .send_request_one_shot(DaemonRequest::BrowserLoginSend {
            browser_id,
            target_host,
        })
        .await?
    {
        DaemonResponse::BrowserLoginSendOk { result } => serde_json::from_value(result)
            .map_err(|error| IpcError::internal(format!("invalid login handoff result: {error}"))),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => Err(map_daemon_error(message, code, details)),
        other => Err(IpcError::internal(format!(
            "unexpected login handoff response: {other:?}"
        ))),
    }
}
