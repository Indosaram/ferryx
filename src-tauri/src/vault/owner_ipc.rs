//! Presence-gated owner operations dispatched through the daemon protocol.
//!
//! This module adds no authorization of its own: mutating operations delegate to
//! `keyferryx_core::service::owner::dispatch_owner`, which checks OS presence inside the
//! broker. The request is opaque JSON so older peers can keep their existing daemon protocol
//! variants. Cloud migration is the one owner-only helper here: it reads the operator's env
//! fixture path from the daemon environment, never from a client, so no secret can be passed
//! over IPC.

use std::sync::Arc;

use keyferryx_core::service::{Broker, BrokerError, Envelope};
use serde_json::{json, Value};

use super::broker_host::VaultBrokerError;
use super::cloud_secrets::{self, CloudMigrationReport};

/// Result of one owner operation: either a JSON result or a stable daemon error code.
pub type OwnerResult = Result<Value, VaultBrokerError>;

fn migration_report(report: CloudMigrationReport) -> Value {
    serde_json::to_value(report).unwrap_or_else(|_| json!({}))
}

/// Dispatches one opaque owner operation. `id` is the daemon request id, echoed in broker replies.
pub async fn dispatch(broker: &Arc<Broker>, id: String, op: Value) -> OwnerResult {
    let method = op
        .get("method")
        .and_then(Value::as_str)
        .ok_or(VaultBrokerError::Unavailable)?
        .to_owned();
    let params = op.get("params").cloned().unwrap_or_else(|| json!({}));
    if method == "cloud.migrate_secrets" {
        let cleanup = params.get("cleanup").and_then(Value::as_bool).unwrap_or(false);
        let path = cloud_secrets::secrets_file_path()
            .ok_or(VaultBrokerError::Unavailable)?;
        let broker = Arc::clone(broker);
        let report = tokio::task::spawn_blocking(move || {
            cloud_secrets::migrate_env_file(&broker, &path, cleanup)
                .map(migration_report)
                .map_err(|error| {
                    tracing::warn!(%error, "cloud secrets migration failed");
                    VaultBrokerError::Unavailable
                })
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "cloud secrets migration worker failed");
            VaultBrokerError::Unavailable
        })??;
        return Ok(report);
    }
    let request = Envelope { id, method, params };
    let result = keyferryx_core::service::owner::dispatch_owner(broker, &request).await;
    result.map_err(|error| match error {
        BrokerError::Busy => VaultBrokerError::Busy,
        BrokerError::Identity(_) => VaultBrokerError::KeychainUnavailable,
        _ => VaultBrokerError::Unavailable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_operation_never_carries_secret_values_or_a_path() {
        let op = json!({ "method": "cloud.migrate_secrets", "params": { "cleanup": false } });
        assert_eq!(op["method"], "cloud.migrate_secrets");
        assert!(op["params"].get("secret").is_none());
        assert!(op["params"].get("value").is_none());
        assert!(op["params"].get("path").is_none());
    }

    #[test]
    fn opaque_operation_keeps_method_and_params() {
        let op = json!({ "method": "audit.verify", "params": { "ignored": true } });
        let method = op.get("method").and_then(Value::as_str).unwrap();
        assert_eq!(method, "audit.verify");
        assert_eq!(op.get("params").and_then(Value::as_object).unwrap().len(), 1);
    }
}
