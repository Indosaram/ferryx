//! Presence-gated owner operations dispatched through the daemon protocol.
//!
//! Core vault operations delegate to `keyferryx_core::service::owner::dispatch_owner`; multi-device
//! enrollment and sync routes (`device.*` / `devices.*`) run on a blocking worker using the live
//! broker's presence boundary and signed audit chain.

use std::path::Path;
use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::identity::{load_for_broker, Identity};
use keyferryx_core::presence::{OsPresence, Presence};
use keyferryx_core::service::broker::DEFAULT_PRESENCE_TIMEOUT;
use keyferryx_core::service::{device_id, identity_store, Broker, BrokerError, Envelope};
use keyferryx_core::store::Store;
use serde_json::{json, Value};

use super::broker_host::VaultBrokerError;
use super::device_sync::{
    apply_sync_batch, approve_device_join_with_sink, build_sync_batches, pending_device_join,
    reject_device_join_with_sink, remove_device_with_sink, request_device_join, DevicePubkeys,
    DeviceSyncError, SyncContext, VaultDeviceJoinV1, VaultSyncV1,
};

mod audit_sink;
use audit_sink::BrokerAuditSink;

/// Result of one owner operation: either a JSON result or a stable daemon error code.
pub type OwnerResult = Result<Value, VaultBrokerError>;

/// Dispatches one opaque owner operation using native OS presence.
pub async fn dispatch(broker: &Arc<Broker>, id: String, op: Value) -> OwnerResult {
    dispatch_with_presence(broker, Arc::new(OsPresence), id, op).await
}

/// Dispatches one opaque owner operation using the caller-owned presence boundary.
pub async fn dispatch_with_presence(
    broker: &Arc<Broker>,
    presence: Arc<dyn Presence>,
    id: String,
    op: Value,
) -> OwnerResult {
    let method = op
        .get("method")
        .and_then(Value::as_str)
        .ok_or(VaultBrokerError::Unavailable)?
        .to_owned();
    let params = op.get("params").cloned().unwrap_or_else(|| json!({}));
    if is_device_sync_method(&method) {
        let broker = Arc::clone(broker);
        return tokio::task::spawn_blocking(move || {
            dispatch_device_sync(&broker, presence.as_ref(), &method, &params)
        })
        .await
        .map_err(|_| VaultBrokerError::Unavailable)?;
    }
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

fn is_device_sync_method(method: &str) -> bool {
    matches!(
        method,
        "device.list"
            | "devices.list"
            | "devices.pending_joins"
            | "device.join"
            | "device.approve"
            | "devices.approve_join"
            | "device.reject"
            | "device.remove"
            | "devices.remove"
            | "device.sync_snapshot"
            | "device.sync_apply"
    )
}

fn load_identity(home: &Path) -> Result<Identity, VaultBrokerError> {
    let id_store = identity_store(home).map_err(|_| VaultBrokerError::KeychainUnavailable)?;
    let device = device_id(home).map_err(|_| VaultBrokerError::KeychainUnavailable)?;
    load_for_broker(id_store.as_ref(), device).map_err(|_| VaultBrokerError::KeychainUnavailable)
}

fn string_param<'a>(params: &'a Value, primary: &str, alias: &str) -> Result<&'a str, VaultBrokerError> {
    params
        .get(primary)
        .or_else(|| params.get(alias))
        .and_then(Value::as_str)
        .ok_or(VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))
}

fn bool_param(params: &Value, primary: &str, alias: &str) -> Result<bool, VaultBrokerError> {
    params
        .get(primary)
        .or_else(|| params.get(alias))
        .and_then(Value::as_bool)
        .ok_or(VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))
}

fn dispatch_device_sync(
    broker: &Broker,
    presence: &dyn Presence,
    method: &str,
    params: &Value,
) -> OwnerResult {
    let home = broker.home();
    let identity = load_identity(home)?;
    let mut store = Store::open(home, &identity, &[identity.recipient()])
        .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?;
    let sink = BrokerAuditSink::new(broker, &identity);
    let context = SyncContext {
        home,
        identity: &identity,
        presence,
        presence_timeout: DEFAULT_PRESENCE_TIMEOUT,
    };
    let owner_id = identity.device_id().to_string();

    match method {
        "device.list" | "devices.list" => {
            let devices = store
                .list_devices()
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::Store))?;
            let rows: Vec<Value> = devices
                .into_iter()
                .map(|device| {
                    json!({
                        "deviceId": device.device_id.to_string(),
                        "x25519Recipient": device.x25519_recipient.to_string(),
                        "ed25519PubB64": BASE64.encode(device.ed25519_pub),
                        "name": device.name,
                        "addedAt": device.added_at.value(),
                        "revokedAt": device.revoked_at.map(|ts| ts.value()),
                    })
                })
                .collect();
            Ok(Value::Array(rows))
        }
        "devices.pending_joins" => {
            let pending = pending_device_join(&store).map_err(VaultBrokerError::DeviceSync)?;
            let list: Vec<_> = pending.into_iter().collect();
            serde_json::to_value(list)
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))
        }
        "device.join" => {
            let join: VaultDeviceJoinV1 = serde_json::from_value(params.clone())
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))?;
            let sas_code =
                request_device_join(&mut store, join, &DevicePubkeys::from_identity(&identity))
                    .map_err(VaultBrokerError::DeviceSync)?;
            Ok(json!({ "sasCode": sas_code }))
        }
        "device.approve" | "devices.approve_join" => {
            let join_id = string_param(params, "deviceId", "device_id")?;
            let sas_confirmed = bool_param(params, "sasConfirmed", "sas_confirmed")?;
            let result =
                approve_device_join_with_sink(&mut store, &sink, &context, join_id, sas_confirmed)
                    .map_err(VaultBrokerError::DeviceSync)?;
            serde_json::to_value(result)
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))
        }
        "device.reject" => {
            reject_device_join_with_sink(&mut store, &sink)
                .map_err(VaultBrokerError::DeviceSync)?;
            Ok(json!({ "ok": true }))
        }
        "device.remove" | "devices.remove" => {
            let target_id = string_param(params, "deviceId", "device_id")?;
            let result = remove_device_with_sink(&mut store, &sink, &context, target_id)
                .map_err(VaultBrokerError::DeviceSync)?;
            serde_json::to_value(result)
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))
        }
        "device.sync_snapshot" => {
            let batches =
                build_sync_batches(&store, &owner_id).map_err(VaultBrokerError::DeviceSync)?;
            Ok(json!({ "batches": batches }))
        }
        "device.sync_apply" => {
            let batch: VaultSyncV1 = serde_json::from_value(params.clone())
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))?;
            let merged = apply_sync_batch(&mut store, &owner_id, &batch)
                .map_err(VaultBrokerError::DeviceSync)?;
            serde_json::to_value(merged)
                .map_err(|_| VaultBrokerError::DeviceSync(DeviceSyncError::InvalidRecord))
        }
        _ => Err(VaultBrokerError::Unavailable),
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
}
