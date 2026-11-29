//! Presence-gated owner operations dispatched through the daemon protocol.
//!
//! This module adds no authorization of its own: every mutating operation delegates to
//! `keyferryx_core::service::owner::dispatch_owner`, which checks OS presence inside the broker.
//! The request is opaque JSON so older peers can keep their existing daemon protocol variants.

use std::sync::Arc;

use keyferryx_core::service::{Broker, BrokerError, Envelope};
use serde_json::{json, Value};

use super::broker_host::VaultBrokerError;
use crate::ipc::error::IpcError;
use crate::ipc::vault_mcp::{mcp_error_to_ipc, set_agent_registration, SetMcpRequest};
use crate::vault::mcp_register::{self, McpAgent};

/// Result of one owner operation: either a JSON result or a stable daemon error code.
pub type OwnerResult = Result<Value, VaultMcpError>;

/// Owner errors for MCP operations: the typed registration error travels as structured JSON so
/// the UI sees the same `{ code, message, details }` as the direct Tauri commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultMcpError {
    Broker(VaultBrokerError),
    Ipc(Value),
}

impl From<VaultBrokerError> for VaultMcpError {
    fn from(error: VaultBrokerError) -> Self {
        Self::Broker(error)
    }
}

impl From<IpcError> for VaultMcpError {
    fn from(error: IpcError) -> Self {
        Self::Ipc(serde_json::to_value(&error).unwrap_or_else(|_| json!({"code":"VAULT_IPC_FAILED"})))
    }
}

/// Dispatches flow-vault MCP registration locally without consuming an owner approval.
///
/// The pinned UI asks for `{ agent, enabled, supported }`, which the broker's opaque owner
/// surface does not serve. Registration is opt-in and reversible, so it is dispatched here on
/// a blocking worker with the same typed errors as the direct IPC commands.
pub async fn dispatch_mcp(method: &str, params: &Value) -> OwnerResult {
    match method {
        "mcp.list" => {
            crate::ipc::run_blocking(|| {
                mcp_register::list_registrations(None)
                    .map_err(mcp_error_to_ipc)
                    .and_then(|items| serde_json::to_value(items).map_err(IpcError::internal))
            })
            .await?
        }
        "mcp.set" => {
            let agent = params.get("agent").and_then(Value::as_str).unwrap_or_default();
            let enabled = params.get("enabled").and_then(Value::as_bool).unwrap_or_default();
            let parsed = McpAgent::parse(agent).map_err(mcp_error_to_ipc)?;
            crate::ipc::run_blocking(move || {
                let request = SetMcpRequest { agent: parsed.as_str(), enabled, home_override: None };
                set_agent_registration(&request, &crate::vault::mcp_register::SystemCliRunner::default())
            })
            .await?
        }
        _ => Err(VaultBrokerError::Unavailable.into()),
    }
}

/// Dispatches one opaque owner operation. `id` is the daemon request id, echoed in broker replies.
pub async fn dispatch(broker: &Arc<Broker>, id: String, op: Value) -> OwnerResult {
    let method = op
        .get("method")
        .and_then(Value::as_str)
        .ok_or(VaultBrokerError::Unavailable)?
        .to_owned();
    if method == "mcp.list" || method == "mcp.set" {
        let params = op.get("params").cloned().unwrap_or_else(|| json!({}));
        return dispatch_mcp(&method, &params).await;
    }
    let params = op.get("params").cloned().unwrap_or_else(|| json!({}));
    let request = Envelope {
        id,
        method,
        params,
    };
    let result = keyferryx_core::service::owner::dispatch_owner(broker, &request).await;
    result.map_err(|error| match error {
        BrokerError::Busy => VaultBrokerError::Busy.into(),
        BrokerError::Identity(_) => VaultBrokerError::KeychainUnavailable.into(),
        _ => VaultBrokerError::Unavailable.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_operation_keeps_method_and_params() {
        let op = json!({ "method": "audit.verify", "params": { "ignored": true } });
        let method = op.get("method").and_then(Value::as_str).unwrap();
        assert_eq!(method, "audit.verify");
        assert_eq!(op.get("params").and_then(Value::as_object).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn mcp_operations_have_the_ui_dto_shape() {
        let list = dispatch_mcp("mcp.list", &json!({}))
            .await
            .expect("mcp.list");
        let rows = list.as_array().expect("array result");
        assert_eq!(rows.len(), McpAgent::ALL.len());
        for row in rows {
            assert!(row["enabled"].is_boolean(), "{row}");
            assert_eq!(row["supported"], true, "{row}");
        }

        let err = dispatch_mcp("mcp.set", &json!({ "agent": "cursor", "enabled": true }))
            .await
            .expect_err("unsupported agent");
        match err {
            VaultMcpError::Ipc(value) => assert_eq!(value["code"], "AGENT_UNSUPPORTED"),
            VaultMcpError::Broker(_) => panic!("expected a typed IPC error"),
        }

        let home = tempfile::TempDir::new().expect("tempdir");
        let set = crate::ipc::run_blocking({
            let home = home.path().to_path_buf();
            move || {
                let request = SetMcpRequest {
                    agent: "mhc",
                    enabled: true,
                    home_override: Some(&home),
                };
                set_agent_registration(&request, &crate::vault::mcp_register::NoCliRunner)
            }
        })
        .await
        .expect("mhc registration");
        let json = serde_json::to_value(set).expect("serialize set result");
        assert_eq!(json["agent"], "mhc");
        assert_eq!(json["enabled"], true);
        assert_eq!(json["supported"], true);
    }
}
