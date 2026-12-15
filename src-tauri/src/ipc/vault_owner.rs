//! Desktop Tauri commands for the vault owner surface used by the settings UI.

use std::sync::Arc;

use serde_json::Value;

use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::ipc::error::{IpcError, IpcErrorCode};
use crate::vault::owner_ipc;

/// Dispatches an opaque vault owner operation (`{ method, params? }`) matching `ui/src/lib/vault.ts`.
#[tauri::command]
pub async fn cmd_vault_owner_op(
    daemon: tauri::State<'_, Arc<DaemonClient>>,
    op: Value,
) -> Result<Value, IpcError> {
    if let Some(result) = owner_ipc::try_dispatch_mcp(&op).await {
        return result.map_err(IpcError::from);
    }
    if let Some(result) = owner_ipc::try_dispatch_joiner(&op).await {
        return result.map_err(IpcError::from);
    }
    match daemon
        .send_request(DaemonRequest::VaultOwnerV1 { op })
        .await?
    {
        DaemonResponse::VaultOwnerV1Ok { result } => Ok(result),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let code = code
                .as_deref()
                .map(IpcErrorCode::from_code_str)
                .unwrap_or_else(|| IpcErrorCode::Custom("VAULT_IPC_FAILED".into()));
            let error = IpcError::new(code, message);
            Err(match details {
                Some(details) => error.with_details(details),
                None => error,
            })
        }
        other => Err(IpcError::internal(format!(
            "unexpected vault owner response: {other:?}"
        ))),
    }
}
