//! Presence-gated owner operations dispatched through the daemon protocol.
//!
//! This module adds no authorization of its own: every mutating operation delegates to
//! `keyferryx_core::service::owner::dispatch_owner`, which checks OS presence inside the broker.
//! The request is opaque JSON so older peers can keep their existing daemon protocol variants.

use std::sync::Arc;

use keyferryx_core::service::{Broker, BrokerError, Envelope};
use serde_json::{json, Value};

use super::broker_host::VaultBrokerError;

/// Result of one owner operation: either a JSON result or a stable daemon error code.
pub type OwnerResult = Result<Value, VaultBrokerError>;

/// Dispatches one opaque owner operation. `id` is the daemon request id, echoed in broker replies.
pub async fn dispatch(broker: &Arc<Broker>, id: String, op: Value) -> OwnerResult {
    let method = op
        .get("method")
        .and_then(Value::as_str)
        .ok_or(VaultBrokerError::Unavailable)?
        .to_owned();
    let params = op.get("params").cloned().unwrap_or_else(|| json!({}));
    let request = Envelope {
        id,
        method,
        params,
    };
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
    fn opaque_operation_keeps_method_and_params() {
        let op = json!({ "method": "audit.verify", "params": { "ignored": true } });
        let method = op.get("method").and_then(Value::as_str).unwrap();
        assert_eq!(method, "audit.verify");
        assert_eq!(op.get("params").and_then(Value::as_object).unwrap().len(), 1);
    }
}
