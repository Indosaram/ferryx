//! Desktop Tauri commands for the vault owner surface used by the settings UI.

use std::sync::Arc;

use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::ipc::error::{IpcError, IpcErrorCode};
use crate::vault::owner_ipc::{self, VaultMcpError};
use serde_json::{json, Value};

/// Owners get VaultMcpSection registration state in the shape `ui/src/lib/vault.ts` expects.
#[tauri::command]
pub async fn cmd_vault_owner_op(
    daemon: tauri::State<'_, Arc<DaemonClient>>,
    op: Value,
) -> Result<Value, IpcError> {
    let method = op.get("method").and_then(Value::as_str).unwrap_or_default();
    if method == "mcp.list" || method == "mcp.set" {
        return owner_ipc::dispatch_mcp(method, &op).await.map_err(mcp_owner_error);
    }
    match daemon.send_request(DaemonRequest::VaultOwnerV1 { op }).await? {
        DaemonResponse::VaultOwnerV1Ok { result } => Ok(result),
        DaemonResponse::Error { message, code, details } => {
            Err(IpcError::new(IpcErrorCode::Custom(code.unwrap_or_else(|| "VAULT_IPC_FAILED".into())), message)
                .with_details(details.unwrap_or_else(|| json!({}))))
        }
        other => Err(IpcError::internal(format!("unexpected vault owner response: {other:?}"))),
    }
}

fn mcp_owner_error(error: VaultMcpError) -> IpcError {
    match error {
        VaultMcpError::Broker(broker_error) => IpcError::new(
            IpcErrorCode::Custom(broker_error.code().to_owned()),
            broker_error.code(),
        ),
        VaultMcpError::Ipc(value) => serde_json::from_value(value)
            .unwrap_or_else(|_| IpcError::new(IpcErrorCode::Custom("VAULT_IPC_FAILED".into()), "vault IPC failed")),
    }
}
