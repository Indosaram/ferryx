//! Live-broker `owner_ipc` routing tests for `vaultSyncV1` device operations.

use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::presence::{Presence, PresenceError, PresenceMethod, ScriptedPresence};
use serde_json::json;

use super::tests::{fixture, join_for};
use super::DeviceSyncError;
use crate::vault::broker_host::{VaultBrokerError, VaultBrokerHost, VaultBrokerSlot};

#[tokio::test]
async fn owner_ipc_routes_device_join_approve_reject_list_and_remove() {
    let root = tempfile::Builder::new()
        .prefix("ferryx-device-ipc-")
        .tempdir()
        .unwrap();
    let home = root.path().join("home");
    let runtime = root.path().join("runtime");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();

    let presence: Arc<dyn Presence> = Arc::new(ScriptedPresence::new([
        Ok(PresenceMethod::Scripted),
        Err(PresenceError::Denied),
        Ok(PresenceMethod::Scripted),
    ]));
    let host = VaultBrokerHost::start_in(home, runtime, presence, Duration::ZERO).await;
    assert!(host.status().ready, "{:?}", host.status());
    let slot = VaultBrokerSlot::new();
    slot.publish(host).await;

    let initial = slot
        .owner("list-0".to_owned(), json!({ "method": "device.list", "params": {} }))
        .await
        .unwrap();
    assert_eq!(initial.as_array().unwrap().len(), 0);

    let joiner = fixture("ipc-joiner");
    let join = join_for(&joiner, &[21_u8; 32]);
    let joined = slot
        .owner(
            "join-1".to_owned(),
            json!({ "method": "device.join", "params": serde_json::to_value(&join).unwrap() }),
        )
        .await
        .unwrap();
    assert_eq!(joined["sasCode"].as_str().unwrap().len(), 7);

    slot.owner(
        "reject-1".to_owned(),
        json!({ "method": "device.reject", "params": {} }),
    )
    .await
    .unwrap();
    assert_eq!(
        slot.owner("list-1".to_owned(), json!({ "method": "device.list", "params": {} }))
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0
    );

    slot.owner(
        "join-2".to_owned(),
        json!({ "method": "device.join", "params": serde_json::to_value(&join).unwrap() }),
    )
    .await
    .unwrap();
    let approved = slot
        .owner(
            "approve-2".to_owned(),
            json!({
                "method": "device.approve",
                "params": { "deviceId": join.device_id, "sasConfirmed": true }
            }),
        )
        .await
        .unwrap();
    assert!(approved["batches"].is_array());

    let listed = slot
        .owner("list-2".to_owned(), json!({ "method": "device.list", "params": {} }))
        .await
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert!(listed[0]["revokedAt"].is_null());

    let denied = slot
        .owner(
            "remove-denied".to_owned(),
            json!({ "method": "device.remove", "params": { "deviceId": join.device_id } }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        denied,
        VaultBrokerError::DeviceSync(DeviceSyncError::PresenceDenied)
    );
    assert_eq!(denied.code(), "PRESENCE_DENIED");

    slot.owner(
        "remove-ok".to_owned(),
        json!({ "method": "device.remove", "params": { "deviceId": join.device_id } }),
    )
    .await
    .unwrap();
    let listed_after = slot
        .owner("list-3".to_owned(), json!({ "method": "device.list", "params": {} }))
        .await
        .unwrap();
    assert!(listed_after[0]["revokedAt"].is_number());

    let verified = slot
        .owner(
            "audit-verify".to_owned(),
            json!({ "method": "audit.verify", "params": {} }),
        )
        .await
        .unwrap();
    assert!(verified["entries"].as_u64().unwrap() >= 4, "{verified}");
    slot.stop().await;
}
