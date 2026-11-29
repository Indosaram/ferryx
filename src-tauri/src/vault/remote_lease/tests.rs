//! Unit tests for sealed remote lease crypto, HTTP refusal, and capability gating.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use keyferryx_core::lease::{ArgSlot, ExecLeaseInput, HttpPurpose, LeasePurpose};
use keyferryx_core::presence::ScriptedPresence;
use uuid::Uuid;

use crate::remote::attach_identity::load_or_generate_attach_identity;
use crate::vault::broker_host::VaultBrokerHost;

use super::redact::encode_hex;
use super::*;

pub(super) const CANARY: &str = "KFX-CANARY-7f3a9";

pub(super) fn allow_file_identity() {
    #[cfg(target_os = "linux")]
    unsafe {
        std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
    }
}

pub(super) fn find_printenv() -> PathBuf {
    for candidate in ["/usr/bin/printenv", "/bin/printenv"] {
        let path = PathBuf::from(candidate);
        if path.exists() {
            return path;
        }
    }
    panic!("printenv binary not found at /usr/bin/printenv or /bin/printenv");
}

pub(super) fn find_sleep() -> PathBuf {
    for candidate in ["/usr/bin/sleep", "/bin/sleep"] {
        let path = PathBuf::from(candidate);
        if path.exists() {
            return path;
        }
    }
    panic!("sleep binary not found at /usr/bin/sleep or /bin/sleep");
}

pub(super) fn contains_canary_encoding(bytes: &[u8]) -> bool {
    let needles = [
        CANARY.as_bytes().to_vec(),
        STANDARD.encode(CANARY.as_bytes()).into_bytes(),
        URL_SAFE_NO_PAD.encode(CANARY.as_bytes()).into_bytes(),
        encode_hex(CANARY.as_bytes(), false).into_bytes(),
        encode_hex(CANARY.as_bytes(), true).into_bytes(),
    ];
    needles
        .iter()
        .any(|needle| bytes.windows(needle.len()).any(|window| window == needle.as_slice()))
}

pub(super) fn scan_dir_for_canary(dir: &Path) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                if contains_canary_encoding(&bytes) {
                    hits.push(path);
                }
            }
        }
    }
    hits
}

#[test]
fn sealed_lease_roundtrip_hides_canary_and_rejects_wrong_key() {
    let remote_dir = tempfile::tempdir().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let remote = load_or_generate_attach_identity(remote_dir.path()).unwrap();
    let other = load_or_generate_attach_identity(other_dir.path()).unwrap();

    let lease_id = Uuid::new_v4();
    let purpose = LeasePurpose::exec(ExecLeaseInput {
        program_path: find_printenv(),
        argv_template: vec![ArgSlot::Literal("VAULT_SECRET".to_owned())],
        env_name: "VAULT_SECRET".to_owned(),
        interpreter_approved: false,
    })
    .unwrap();
    let payload = SealedLeasePayload {
        lease_id,
        item_id: Uuid::new_v4(),
        principal: "ferryx:remote:m1".to_owned(),
        remote_machine_id: "machine-remote-1".to_owned(),
        lease_token: "tok-secret-lease-123".to_owned(),
        secret_value: CANARY.to_owned(),
        item_title: "Canary API Key".to_owned(),
        purpose,
        expires_at: now_unix_secs() + 3600,
        max_uses: 3,
    };

    let sealed_b64 = seal_lease_payload(&remote.public_key, "machine-remote-1", &payload).unwrap();
    let sealed_raw = STANDARD.decode(&sealed_b64).unwrap();
    assert!(
        !contains_canary_encoding(sealed_b64.as_bytes()),
        "base64 wire payload must not contain canary in any encoding"
    );
    assert!(
        !contains_canary_encoding(&sealed_raw),
        "raw sealed bytes must not contain canary in any encoding"
    );

    let opened = open_lease_payload(&remote, "machine-remote-1", lease_id, &sealed_b64).unwrap();
    assert_eq!(opened.secret_value, CANARY);
    assert_eq!(opened.lease_id, lease_id);

    let wrong_key = open_lease_payload(&other, "machine-remote-1", lease_id, &sealed_b64)
        .expect_err("wrong recipient key must fail");
    assert_eq!(wrong_key, RemoteLeaseError::UnsealFailed);

    let wrong_machine = open_lease_payload(&remote, "machine-remote-2", lease_id, &sealed_b64)
        .expect_err("wrong machine AAD must fail");
    assert_eq!(wrong_machine, RemoteLeaseError::UnsealFailed);
}

#[tokio::test]
async fn purpose_http_remote_request_is_refused_master_only() {
    allow_file_identity();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let runtime = dir.path().join("runtime");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();

    // Empty scripted presence proves HTTP refusal happens BEFORE presence or store access.
    let mut host = VaultBrokerHost::start_in(
        home,
        runtime,
        Arc::new(ScriptedPresence::new(Vec::new())),
        Duration::ZERO,
    )
    .await;
    let broker = host.broker().expect("broker started").clone();
    let http_purpose = LeasePurpose::http(
        HttpPurpose::new(vec!["api.example.test".into()], "Authorization", None).unwrap(),
    )
    .unwrap();
    let request = VaultLeaseRequestV1 {
        item: Uuid::new_v4().to_string(),
        purpose: http_purpose,
        reason: "should be refused".to_owned(),
        remote_machine_id: "remote-1".to_owned(),
        remote_attach_pubkey_b64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_owned(),
    };

    let err = handle_remote_lease_request(&broker, "ferryx:remote:remote-1", &request)
        .await
        .expect_err("Purpose::Http must be refused for remote leases");
    assert_eq!(err, RemoteLeaseError::HttpExecutedOnMasterOnly);
    assert_eq!(err.code(), HTTP_EXECUTED_ON_MASTER_ONLY_CODE);
    host.stop().await.unwrap();
}

#[test]
fn peer_lacking_vault_remote_lease_capability_fails_immediately() {
    let legacy_caps = vec![
        "directoryBrowseV1".to_owned(),
        "machineWorkspaceV1".to_owned(),
    ];
    let err = require_remote_lease_capability(&legacy_caps)
        .expect_err("peer without vaultRemoteLeaseV1 must fail");
    assert_eq!(err, RemoteLeaseError::Unsupported);
    assert_eq!(err.code(), VAULT_REMOTE_UNSUPPORTED_CODE);

    let supported_caps = vec![
        "directoryBrowseV1".to_owned(),
        VAULT_REMOTE_LEASE_CAPABILITY.to_owned(),
    ];
    assert!(require_remote_lease_capability(&supported_caps).is_ok());
}

#[test]
fn wire_dtos_use_camel_case_and_owner_revoke_maps_all_targets() {
    let lease_id = Uuid::new_v4();
    let item_id = Uuid::new_v4();
    let grant = VaultLeaseGrantV1 {
        lease_id,
        sealed_payload_b64: "AQID".to_owned(),
        expires_at: 1_700_000_000,
    };
    let grant_json = serde_json::to_value(&grant).unwrap();
    assert!(grant_json.get("leaseId").is_some());
    assert!(grant_json.get("sealedPayloadB64").is_some());
    assert!(grant_json.get("expiresAt").is_some());

    let revoke_all = revoke_from_owner_op(&serde_json::json!({
        "method": "revoke",
        "params": { "target": "all" }
    }))
    .unwrap();
    assert!(revoke_all.revoke_all);
    let revoke_lease = revoke_from_owner_op(&serde_json::json!({
        "method": "revoke",
        "params": { "target": "lease", "lease_id": lease_id.to_string() }
    }))
    .unwrap();
    assert_eq!(revoke_lease.lease_id, Some(lease_id));
    let revoke_item = revoke_from_owner_op(&serde_json::json!({
        "method": "revoke",
        "params": { "target": "item", "id": item_id.to_string() }
    }))
    .unwrap();
    assert_eq!(revoke_item.item_id, Some(item_id));
    assert!(revoke_from_owner_op(&serde_json::json!({
        "method": "audit.verify",
        "params": {}
    }))
    .is_none());
}
