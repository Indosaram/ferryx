//! Presence-gated owner operations dispatched through the daemon protocol.
//!
//! This module adds no authorization of its own: every mutating operation delegates to
//! `keyferryx_core::service::owner::dispatch_owner`, which checks OS presence inside the broker.
//! The request is opaque JSON so older peers can keep their existing daemon protocol variants.

use std::path::PathBuf;
use std::sync::Arc;

use keyferryx_core::service::{Broker, BrokerError, Envelope};
use serde_json::{json, Value};

use super::broker_host::VaultBrokerError;
use crate::ipc::error::{IpcError, IpcErrorCode};
use crate::ipc::vault_mcp::{mcp_error_to_ipc, set_agent_registration, SetMcpRequest};
use crate::vault::mcp_register::{self, McpAgent};

/// Result of one owner operation: either a JSON result or a stable owner error.
pub type OwnerResult = Result<Value, OwnerError>;

/// Errors surfaced by owner operations: either a broker lifecycle error or a structured
/// IPC error (such as `AGENT_UNSUPPORTED`, `NAME_TAKEN`, or `CONFIG_UNPARSABLE` from `mcp.*`).
#[derive(Debug, Clone, PartialEq)]
pub enum OwnerError {
    Broker(VaultBrokerError),
    Ipc(IpcError),
}

impl OwnerError {
    /// Converts this error into `(message, code, details)` for `DaemonResponse::Error`.
    #[must_use]
    pub fn to_daemon_error(self) -> (String, Option<String>, Option<Value>) {
        match self {
            Self::Broker(error) => (
                "The vault broker is not serving this request".to_string(),
                Some(error.code().to_string()),
                // A successor is acquiring the writer lock; a client retries shortly
                // instead of dropping the owner's operation.
                Some(json!({ "retry": true })),
            ),
            Self::Ipc(error) => (error.message, Some(error.code.to_string()), error.details),
        }
    }
}

impl From<VaultBrokerError> for OwnerError {
    fn from(error: VaultBrokerError) -> Self {
        Self::Broker(error)
    }
}

impl From<IpcError> for OwnerError {
    fn from(error: IpcError) -> Self {
        Self::Ipc(error)
    }
}

impl From<OwnerError> for IpcError {
    fn from(error: OwnerError) -> Self {
        match error {
            OwnerError::Broker(broker_error) => Self::new(
                IpcErrorCode::from_code_str(broker_error.code()),
                broker_error.code(),
            ),
            OwnerError::Ipc(ipc_error) => ipc_error,
        }
    }
}

/// Dispatches `mcp.list` and `mcp.set` locally without consuming a broker presence approval.
/// Returns `None` for any non-MCP method so callers forward it to the broker.
pub async fn try_dispatch_mcp(op: &Value) -> Option<OwnerResult> {
    try_dispatch_mcp_in(op, None, true).await
}

async fn try_dispatch_mcp_in(
    op: &Value,
    home_override: Option<PathBuf>,
    use_system_cli: bool,
) -> Option<OwnerResult> {
    let method = op.get("method").and_then(Value::as_str)?;
    if method != "mcp.list" && method != "mcp.set" {
        return None;
    }
    let params = op.get("params").cloned().unwrap_or_else(|| json!({}));
    Some(dispatch_mcp_in(method, &params, home_override, use_system_cli).await)
}

async fn dispatch_mcp_in(
    method: &str,
    params: &Value,
    home_override: Option<PathBuf>,
    use_system_cli: bool,
) -> OwnerResult {
    match method {
        "mcp.list" => {
            let value = crate::ipc::run_blocking(move || {
                let items = mcp_register::list_registrations(home_override.as_deref())
                    .map_err(mcp_error_to_ipc)?;
                serde_json::to_value(items).map_err(IpcError::internal)
            })
            .await?;
            Ok(value)
        }
        "mcp.set" => {
            let agent = params
                .get("agent")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let parsed = McpAgent::parse(agent).map_err(mcp_error_to_ipc)?;
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| {
                    IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "mcp.set requires a boolean `enabled` parameter",
                    )
                })?;
            let value = crate::ipc::run_blocking(move || {
                let request = SetMcpRequest {
                    agent: parsed.as_str(),
                    enabled,
                    home_override: home_override.as_deref(),
                };
                let result = if use_system_cli {
                    set_agent_registration(&request, &mcp_register::SystemCliRunner::default())?
                } else {
                    set_agent_registration(&request, &mcp_register::NoCliRunner)?
                };
                serde_json::to_value(result).map_err(IpcError::internal)
            })
            .await?;
            Ok(value)
        }
        _ => Err(VaultBrokerError::Unavailable.into()),
    }
}

/// Dispatches one opaque owner operation. `id` is the daemon request id, echoed in broker replies.
pub async fn dispatch(broker: &Arc<Broker>, id: String, op: Value) -> OwnerResult {
    if let Some(result) = try_dispatch_mcp(&op).await {
        return result;
    }
    let method = op
        .get("method")
        .and_then(Value::as_str)
        .ok_or(VaultBrokerError::Unavailable)?
        .to_owned();
    if method == "status" {
        let pending_approvals = broker
            .pending_approvals()
            .map_err(map_broker_error)?;
        return Ok(json!({
            "ready": true,
            "device_id": broker.device_id().to_string(),
            "writer_epoch": broker.writer_epoch(),
            "pending_approvals": pending_approvals,
        }));
    }
    let params = op.get("params").cloned().unwrap_or_else(|| json!({}));
    let request = Envelope {
        id,
        method,
        params,
    };
    let result = keyferryx_core::service::owner::dispatch_owner(broker, &request).await;
    result.map_err(map_broker_error)
}

fn map_broker_error(error: BrokerError) -> OwnerError {
    match error {
        BrokerError::Busy => VaultBrokerError::Busy.into(),
        BrokerError::Identity(_) => VaultBrokerError::KeychainUnavailable.into(),
        BrokerError::Stopped => VaultBrokerError::Unavailable.into(),
        other => {
            let code = keyferryx_core::service::error_code(&other);
            IpcError::new(IpcErrorCode::Custom(code.to_owned()), other.to_string()).into()
        }
    }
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
    async fn owner_op_dispatches_mcp_list_and_set_with_ui_contract() {
        let home = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(home.path().join(".claude.json"), "{}").expect("write config");

        assert!(
            try_dispatch_mcp_in(
                &json!({ "method": "audit.verify", "params": {} }),
                Some(home.path().to_path_buf()),
                false,
            )
            .await
            .is_none()
        );

        let list = try_dispatch_mcp_in(
            &json!({ "method": "mcp.list" }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("mcp.list handled")
        .expect("mcp.list ok");
        let rows = list.as_array().expect("bare array");
        assert_eq!(rows.len(), McpAgent::ALL.len());
        for row in rows {
            assert_eq!(row["enabled"], false, "{row}");
            assert_eq!(row["supported"], true, "{row}");
        }

        let set = try_dispatch_mcp_in(
            &json!({ "method": "mcp.set", "params": { "agent": "mhc", "enabled": true } }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("mcp.set handled")
        .expect("mcp.set ok");
        assert_eq!(set["agent"], "mhc");
        assert_eq!(set["enabled"], true);
        assert_eq!(set["supported"], true);

        let list_after = try_dispatch_mcp_in(
            &json!({ "method": "mcp.list" }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("mcp.list handled")
        .expect("mcp.list ok");
        let mhc = list_after
            .as_array()
            .expect("bare array")
            .iter()
            .find(|row| row["agent"] == "mhc")
            .expect("mhc row");
        assert_eq!(mhc["enabled"], true, "{mhc}");
        assert_eq!(mhc["supported"], true, "{mhc}");

        let disabled = try_dispatch_mcp_in(
            &json!({ "method": "mcp.set", "params": { "agent": "mhc", "enabled": false } }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("mcp.set disable handled")
        .expect("mcp.set disable ok");
        assert_eq!(disabled["agent"], "mhc");
        assert_eq!(disabled["enabled"], false);
        assert_eq!(disabled["supported"], true);
    }

    #[tokio::test]
    async fn owner_op_mcp_set_returns_structured_errors() {
        let home = tempfile::TempDir::new().expect("tempdir");

        let unsupported = try_dispatch_mcp_in(
            &json!({ "method": "mcp.set", "params": { "agent": "cursor", "enabled": true } }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("handled")
        .expect_err("unsupported agent");
        let ipc_err = IpcError::from(unsupported.clone());
        let wire = serde_json::to_value(&ipc_err).expect("serialize");
        assert_eq!(wire["code"], "AGENT_UNSUPPORTED");
        assert_eq!(wire["details"]["agent"], "cursor");
        let (_, daemon_code, _) = unsupported.to_daemon_error();
        assert_eq!(daemon_code.as_deref(), Some("AGENT_UNSUPPORTED"));

        std::fs::write(home.path().join(".claude.json"), "{broken").expect("write broken");
        let unparsable = try_dispatch_mcp_in(
            &json!({ "method": "mcp.set", "params": { "agent": "claude", "enabled": true } }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("handled")
        .expect_err("config unparsable");
        assert_eq!(
            serde_json::to_value(IpcError::from(unparsable)).unwrap()["code"],
            "CONFIG_UNPARSABLE"
        );

        std::fs::write(
            home.path().join(".claude.json"),
            r#"{"mcpServers":{"ferryx-vault":{"command":"/usr/local/bin/custom","args":[]}}}"#,
        )
        .expect("write taken");
        let taken = try_dispatch_mcp_in(
            &json!({ "method": "mcp.set", "params": { "agent": "claude", "enabled": true } }),
            Some(home.path().to_path_buf()),
            false,
        )
        .await
        .expect("handled")
        .expect_err("name taken");
        assert_eq!(
            serde_json::to_value(IpcError::from(taken)).unwrap()["code"],
            "NAME_TAKEN"
        );
    }
}
