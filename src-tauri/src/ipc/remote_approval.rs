//! Desktop Tauri commands for remote-attested vault and browser approvals (plan todo 13).
//!
//! Keeps remote approval IPC in its own module so the desktop app can list pending approvals from
//! online paired headless machines and submit OS-presence-attested decisions (or presence-free
//! denials) without leaking device keys or paired-host credentials to the renderer.

use std::sync::Arc;

use serde_json::json;

use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::ipc::error::{IpcError, IpcErrorCode};
use crate::vault::remote_approval::{
    DecideRemoteApprovalInput, RemoteApprovalDecisionResponse, RemoteApprovalOffer,
};

fn map_daemon_error(
    message: String,
    code: Option<String>,
    details: Option<serde_json::Value>,
) -> IpcError {
    let code = code
        .as_deref()
        .map(IpcErrorCode::from_code_str)
        .unwrap_or_else(|| IpcErrorCode::Custom("VAULT_IPC_FAILED".into()));
    let error = IpcError::new(code, message);
    match details {
        Some(details) => error.with_details(details),
        None => error,
    }
}

/// Lists remote-eligible pending vault and browser approvals offered by online paired machines.
#[tauri::command]
pub async fn cmd_vault_remote_approvals_list(
    daemon: tauri::State<'_, Arc<DaemonClient>>,
) -> Result<Vec<RemoteApprovalOffer>, IpcError> {
    let op = json!({ "method": "remote_approvals.list" });
    match daemon
        .send_request(DaemonRequest::VaultOwnerV1 { op })
        .await?
    {
        DaemonResponse::VaultOwnerV1Ok { result } => serde_json::from_value(result)
            .map_err(|error| IpcError::internal(format!("invalid remote approval list: {error}"))),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => Err(map_daemon_error(message, code, details)),
        other => Err(IpcError::internal(format!(
            "unexpected remote approvals response: {other:?}"
        ))),
    }
}

/// Decides a pending remote approval on behalf of a paired headless machine.
///
/// Approval runs local OS presence on this machine and signs a 120s Ed25519 attestation;
/// denial skips local OS presence and signs a deny envelope immediately.
#[tauri::command]
pub async fn cmd_vault_remote_approval_decide(
    daemon: tauri::State<'_, Arc<DaemonClient>>,
    input: DecideRemoteApprovalInput,
) -> Result<RemoteApprovalDecisionResponse, IpcError> {
    let params = serde_json::to_value(&input)
        .map_err(|error| IpcError::internal(format!("invalid remote approval input: {error}")))?;
    let op = json!({ "method": "remote_approvals.decide", "params": params });
    match daemon
        .send_request(DaemonRequest::VaultOwnerV1 { op })
        .await?
    {
        DaemonResponse::VaultOwnerV1Ok { result } => serde_json::from_value(result).map_err(
            |error| IpcError::internal(format!("invalid remote approval reply: {error}")),
        ),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => Err(map_daemon_error(message, code, details)),
        other => Err(IpcError::internal(format!(
            "unexpected remote approval decide response: {other:?}"
        ))),
    }
}
