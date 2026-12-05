//! End-to-end master + remote broker tests (exec, live revoke, concurrency, timeout, tamper, expiry).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::lease::Purpose;
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::store::ItemKind;
use uuid::Uuid;

use crate::remote::attach_identity::load_or_generate_attach_identity;
use crate::vault::broker_host::{VaultBrokerHost, VaultBrokerSlot};

#[cfg(unix)]
use super::tests::find_printenv;
use super::tests::{allow_file_identity, CANARY};
use super::*;

pub(super) struct TestGrantSpec<'a> {
    pub(super) pubkey: &'a str,
    pub(super) machine_id: &'a str,
    pub(super) purpose: Purpose,
    pub(super) expires_at: i64,
    pub(super) max_uses: u32,
}

pub(super) const TEST_PIN_KEY: &[u8; 32] = b"ferryx-test-remote-exec-pin-key!";

pub(super) fn seed_pin(home: &Path, pin: RemoteExecPin) {
    let pins = vec![pin];
    let document = toml::to_string_pretty(&super::pins::PinFile {
        mac: Some(super::pins::pin_mac(TEST_PIN_KEY, &pins).unwrap()),
        pin: pins,
    })
    .unwrap();
    std::fs::write(home.join(REMOTE_EXEC_PINS_FILE), document).unwrap();
}

fn exec_policy(action: &str) -> String {
    format!(
        r#"
[[rule]]
action = "{action}"
ttl = "1h"
max_uses = 2
[rule.match]
principal = "ferryx:remote:*"
machine = "remote-box-1"
item = "*"
purpose = "exec"
"#
    )
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_policy_that_only_asks_refuses_the_remote_lease_without_revealing_the_secret() {
    allow_file_identity();
    let root = tempfile::tempdir().unwrap();
    let master_home = root.path().join("master-vault");
    let master_runtime = root.path().join("master-runtime");
    std::fs::create_dir_all(&master_home).unwrap();
    std::fs::create_dir_all(&master_runtime).unwrap();
    let presence = Arc::new(ScriptedPresence::new([
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
    ]));
    let host = VaultBrokerHost::start_in(
        master_home.clone(),
        master_runtime,
        presence,
        Duration::ZERO,
    )
    .await;
    let slot = VaultBrokerSlot::new();
    slot.publish(host).await;
    let broker = slot.broker().await.expect("broker");

    let program = find_printenv();
    let item_id = broker
        .owner_item_add(&ItemInput {
            id: None,
            kind: ItemKind::ApiKey,
            title: "Ask Only".to_owned(),
            username: None,
            secret: CANARY.to_owned(),
            origin: None,
            tags: vec!["ask".to_owned()],
        })
        .unwrap();
    seed_pin(
        &master_home,
        RemoteExecPin {
            name: "deploy".to_owned(),
            program_sha256: sha256_hex(&program).unwrap(),
            program_path: program,
            argv: vec!["VAULT_SECRET".to_owned()],
            params: Vec::new(),
            items: vec![item_id.to_string()],
            machine: Some("remote-box-1".to_owned()),
            env_name: "VAULT_SECRET".to_owned(),
        },
    );
    broker.owner_policy_apply(&exec_policy("ask")).unwrap();

    let remote_home = tempfile::tempdir().unwrap();
    let remote_identity = load_or_generate_attach_identity(remote_home.path()).unwrap();
    let request = VaultLeaseRequestV1 {
        item: item_id.to_string(),
        pin: "deploy".to_owned(),
        reason: "ask only".to_owned(),
        remote_machine_id: "remote-box-1".to_owned(),
        remote_attach_pubkey_b64: remote_identity.public_key.clone(),
    };
    let error = handle_remote_lease_request(
        &broker,
        &master_home,
        TEST_PIN_KEY,
        "ferryx:remote:remote-box-1",
        &request,
    )
    .await
    .expect_err("an ask-only policy must not issue a remote grant");
    assert_eq!(error, RemoteLeaseError::OwnerApprovalRequired);
    assert_eq!(error.code(), "OWNER_APPROVAL_REQUIRED");
}

/// An allow rule the owner applied grants the remote lease: the master decides by the broker's
/// verified policy, and the grant it returns carries the value only sealed to the remote key.
// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_allow_policy_grants_a_sealed_remote_lease() {
    allow_file_identity();
    let root = tempfile::tempdir().unwrap();
    let master_home = root.path().join("master-vault");
    let master_runtime = root.path().join("master-runtime");
    std::fs::create_dir_all(&master_home).unwrap();
    std::fs::create_dir_all(&master_runtime).unwrap();
    // item.add, policy.apply, and the owner reveal the grant is sealed from.
    let presence = Arc::new(ScriptedPresence::new([
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
    ]));
    let host = VaultBrokerHost::start_in(
        master_home.clone(),
        master_runtime,
        presence,
        Duration::ZERO,
    )
    .await;
    let slot = VaultBrokerSlot::new();
    slot.publish(host).await;
    let broker = slot.broker().await.expect("broker");

    let program = find_printenv();
    let item_id = broker
        .owner_item_add(&ItemInput {
            id: None,
            kind: ItemKind::ApiKey,
            title: "Allowed".to_owned(),
            username: None,
            secret: CANARY.to_owned(),
            origin: None,
            tags: Vec::new(),
        })
        .unwrap();
    seed_pin(
        &master_home,
        RemoteExecPin {
            name: "deploy".to_owned(),
            program_sha256: sha256_hex(&program).unwrap(),
            program_path: program,
            argv: vec!["VAULT_SECRET".to_owned()],
            params: Vec::new(),
            items: vec![item_id.to_string()],
            machine: Some("remote-box-1".to_owned()),
            env_name: "VAULT_SECRET".to_owned(),
        },
    );
    broker.owner_policy_apply(&exec_policy("allow")).unwrap();

    let remote_home = tempfile::tempdir().unwrap();
    let remote_identity = load_or_generate_attach_identity(remote_home.path()).unwrap();
    let request = VaultLeaseRequestV1 {
        item: item_id.to_string(),
        pin: "deploy".to_owned(),
        reason: "allowed".to_owned(),
        remote_machine_id: "remote-box-1".to_owned(),
        remote_attach_pubkey_b64: remote_identity.public_key.clone(),
    };
    let grant = handle_remote_lease_request(
        &broker,
        &master_home,
        TEST_PIN_KEY,
        "ferryx:remote:remote-box-1",
        &request,
    )
    .await
    .expect("an allow rule grants the remote lease");
    let wire = serde_json::to_string(&grant).unwrap();
    assert!(
        !wire.contains(CANARY),
        "the grant must carry the value only sealed"
    );
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_pinned_program_that_changed_on_disk_cannot_be_leased() {
    allow_file_identity();
    let root = tempfile::tempdir().unwrap();
    let master_home = root.path().join("master-vault");
    let master_runtime = root.path().join("master-runtime");
    std::fs::create_dir_all(&master_home).unwrap();
    std::fs::create_dir_all(&master_runtime).unwrap();
    let presence = Arc::new(ScriptedPresence::new([
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
    ]));
    let host = VaultBrokerHost::start_in(
        master_home.clone(),
        master_runtime,
        presence,
        Duration::ZERO,
    )
    .await;
    let slot = VaultBrokerSlot::new();
    slot.publish(host).await;
    let broker = slot.broker().await.expect("broker");

    let program = root.path().join("pinned-tool");
    std::fs::copy(find_printenv(), &program).unwrap();
    let item = Uuid::new_v4().to_string();
    seed_pin(
        &master_home,
        RemoteExecPin {
            name: "deploy".to_owned(),
            program_sha256: sha256_hex(&program).unwrap(),
            program_path: program.clone(),
            argv: vec!["VAULT_SECRET".to_owned()],
            params: Vec::new(),
            items: vec![item.clone()],
            machine: Some("remote-box-1".to_owned()),
            env_name: "VAULT_SECRET".to_owned(),
        },
    );
    let mut bytes = std::fs::read(&program).unwrap();
    bytes.push(0);
    std::fs::write(&program, bytes).unwrap();

    let remote_home = tempfile::tempdir().unwrap();
    let remote_identity = load_or_generate_attach_identity(remote_home.path()).unwrap();
    let request = VaultLeaseRequestV1 {
        item,
        pin: "deploy".to_owned(),
        reason: "drifted".to_owned(),
        remote_machine_id: "remote-box-1".to_owned(),
        remote_attach_pubkey_b64: remote_identity.public_key.clone(),
    };
    let error = handle_remote_lease_request(
        &broker,
        &master_home,
        TEST_PIN_KEY,
        "ferryx:remote:remote-box-1",
        &request,
    )
    .await
    .expect_err("drifted pinned bytes must not be leased");
    assert_eq!(error, RemoteLeaseError::ProgramChanged);
}

pub(super) fn seal_test_grant(spec: TestGrantSpec<'_>) -> VaultLeaseGrantV1 {
    let lease_id = Uuid::new_v4();
    let payload = SealedLeasePayload {
        lease_id,
        item_id: Uuid::new_v4(),
        principal: format!("ferryx:remote:{}", spec.machine_id),
        remote_machine_id: spec.machine_id.to_owned(),
        secret_value: CANARY.to_owned(),
        item_title: "Test".to_owned(),
        purpose: spec.purpose,
        expires_at: spec.expires_at,
        max_uses: spec.max_uses,
    };
    VaultLeaseGrantV1 {
        lease_id,
        sealed_payload_b64: seal_lease_payload(spec.pubkey, spec.machine_id, &payload).unwrap(),
        expires_at: spec.expires_at,
    }
}

pub(super) fn exec_invocation(cwd: &Path, timeout: Duration) -> PinnedExecInvocation {
    PinnedExecInvocation {
        params: HashMap::new(),
        cwd: cwd.to_path_buf(),
        timeout: Some(timeout),
    }
}
