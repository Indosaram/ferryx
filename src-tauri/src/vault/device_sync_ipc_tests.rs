//! Live-broker `owner_ipc` routing tests for `vaultSyncV1` device operations.

use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::presence::{Presence, PresenceError, PresenceMethod, ScriptedPresence};
use serde_json::json;

use ferryx_vault::device_sync::test_fixtures::{fixture, join_for};
use ferryx_vault::device_sync::{joiner_sas_code, DevicePubkeys, DeviceSyncError};
use crate::vault::broker_host::{VaultBrokerError, VaultBrokerHost, VaultBrokerSlot};
use crate::vault::owner_ipc::OwnerError;

#[cfg(target_os = "linux")]
async fn harness(
    prefix: &str,
    presence: Vec<Result<PresenceMethod, PresenceError>>,
) -> (VaultBrokerSlot, tempfile::TempDir) {
    // The broker only keeps a file identity with this opt-in; without it the test depended on an
    // earlier test in the same process having set it. Every test sets the same value.
    unsafe {
        std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
    }
    let root = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
    let home = root.path().join("home");
    let runtime = root.path().join("runtime");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();
    let presence: Arc<dyn Presence> = Arc::new(ScriptedPresence::new(presence));
    let host = VaultBrokerHost::start_in(home, runtime, presence, Duration::ZERO).await;
    assert!(host.status().ready, "{:?}", host.status());
    let slot = VaultBrokerSlot::new();
    slot.publish(host).await;
    (slot, root)
}

fn wrong_code(code: &str) -> String {
    if code == "000-000" {
        "111-111".to_owned()
    } else {
        "000-000".to_owned()
    }
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn owner_ipc_relay_approve_requires_the_code_and_then_enrolls() {
    let (slot, _root) = harness(
        "ferryx-device-ipc-relay-",
        vec![Ok(PresenceMethod::Scripted)],
    )
    .await;
    let slot = &slot;
    let joiner = fixture("ipc-relay-joiner");
    let join = join_for(&joiner, &[21_u8; 32]);
    let joined = slot
        .owner(
            "join".to_owned(),
            json!({ "method": "device.join", "params": serde_json::to_value(&join).unwrap() }),
        )
        .await
        .unwrap();
    assert!(
        joined.get("sasCode").is_none(),
        "the host must not hand the joiner the code it is supposed to compare"
    );
    let host_pubkeys: DevicePubkeys =
        serde_json::from_value(joined["hostPubkeys"].clone()).unwrap();
    let sas_code = joiner_sas_code(&join, &host_pubkeys).unwrap();
    assert_eq!(sas_code.len(), 7);

    let mismatched = slot
        .owner(
            "relay-wrong".to_owned(),
            json!({
                "method": "device.approve",
                "params": {
                    "deviceId": join.device_id,
                    "sasConfirmed": true,
                    "sasCode": wrong_code(&sas_code),
                }
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        mismatched,
        OwnerError::Broker(VaultBrokerError::DeviceSync(DeviceSyncError::SasMismatch))
    );
    assert_eq!(
        slot.owner(
            "pending".to_owned(),
            json!({ "method": "devices.pending_joins", "params": {} })
        )
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .len(),
        1,
        "a wrong code must leave the join pending for the user to retry"
    );

    let approved = slot
        .owner(
            "relay-ok".to_owned(),
            json!({
                "method": "device.approve",
                "params": {
                    "deviceId": join.device_id,
                    "sasConfirmed": true,
                    "sasCode": sas_code,
                }
            }),
        )
        .await
        .unwrap();
    assert!(approved["batches"].is_array());
    assert_eq!(
        approved["sasCode"], sas_code,
        "the relay echo is the host's own derivation"
    );

    let listed = slot
        .owner(
            "list".to_owned(),
            json!({ "method": "device.list", "params": {} }),
        )
        .await
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert!(listed[0]["revokedAt"].is_null());
    slot.stop().await;
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn owner_ipc_settings_approve_requires_the_code_remove_and_audit_work() {
    let (slot, _root) = harness(
        "ferryx-device-ipc-settings-",
        vec![
            Ok(PresenceMethod::Scripted),
            Err(PresenceError::Denied),
            Ok(PresenceMethod::Scripted),
        ],
    )
    .await;
    let slot = &slot;
    let initial = slot
        .owner(
            "list-0".to_owned(),
            json!({ "method": "device.list", "params": {} }),
        )
        .await
        .unwrap();
    assert_eq!(initial.as_array().unwrap().len(), 0);

    let joiner = fixture("ipc-settings-joiner");
    let join = join_for(&joiner, &[23_u8; 32]);
    slot.owner(
        "join-1".to_owned(),
        json!({ "method": "device.join", "params": serde_json::to_value(&join).unwrap() }),
    )
    .await
    .unwrap();
    slot.owner(
        "reject-1".to_owned(),
        json!({ "method": "device.reject", "params": {} }),
    )
    .await
    .unwrap();
    assert_eq!(
        slot.owner(
            "list-1".to_owned(),
            json!({ "method": "device.list", "params": {} })
        )
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .len(),
        0
    );

    let rejoined = slot
        .owner(
            "join-2".to_owned(),
            json!({ "method": "device.join", "params": serde_json::to_value(&join).unwrap() }),
        )
        .await
        .unwrap();
    let host_pubkeys: DevicePubkeys =
        serde_json::from_value(rejoined["hostPubkeys"].clone()).unwrap();
    let sas_code = joiner_sas_code(&join, &host_pubkeys).unwrap();

    let unproven = slot
        .owner(
            "settings-no-code".to_owned(),
            json!({
                "method": "devices.approve_join",
                "params": { "device_id": join.device_id, "sas_confirmed": true }
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        unproven,
        OwnerError::Broker(VaultBrokerError::DeviceSync(
            DeviceSyncError::SasNotConfirmed
        ))
    );

    let mismatched = slot
        .owner(
            "settings-wrong-code".to_owned(),
            json!({
                "method": "devices.approve_join",
                "params": {
                    "device_id": join.device_id,
                    "sas_confirmed": true,
                    "sas_code": wrong_code(&sas_code),
                }
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        mismatched,
        OwnerError::Broker(VaultBrokerError::DeviceSync(DeviceSyncError::SasMismatch))
    );
    assert_eq!(
        slot.owner(
            "pending".to_owned(),
            json!({ "method": "devices.pending_joins", "params": {} })
        )
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .len(),
        1
    );

    let approved = slot
        .owner(
            "settings-ok".to_owned(),
            json!({
                "method": "devices.approve_join",
                "params": {
                    "device_id": join.device_id,
                    "sas_confirmed": true,
                    "sas_code": sas_code,
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(approved["deviceId"], join.device_id);
    assert_eq!(approved["name"], join.name);

    let listed = slot
        .owner(
            "list-2".to_owned(),
            json!({ "method": "device.list", "params": {} }),
        )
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
        OwnerError::Broker(VaultBrokerError::DeviceSync(
            DeviceSyncError::PresenceDenied
        ))
    );
    assert_eq!(
        denied.to_daemon_error().1.as_deref(),
        Some("PRESENCE_DENIED")
    );

    slot.owner(
        "remove-ok".to_owned(),
        json!({ "method": "device.remove", "params": { "deviceId": join.device_id } }),
    )
    .await
    .unwrap();
    let listed_after = slot
        .owner(
            "list-3".to_owned(),
            json!({ "method": "device.list", "params": {} }),
        )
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
