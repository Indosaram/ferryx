//! End-to-end master + remote broker tests (exec, revoke, tamper, expiry, zero-canary disk scan).

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::lease::{ArgSlot, ExecLeaseInput, LeasePurpose};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::{ItemInput, RevokeTarget};
use keyferryx_core::store::ItemKind;
use uuid::Uuid;

use crate::remote::attach_identity::load_or_generate_attach_identity;
use crate::vault::broker_host::VaultBrokerHost;

use super::tests::{
    allow_file_identity, contains_canary_encoding, find_printenv, scan_dir_for_canary, CANARY,
};
use super::*;

#[tokio::test]
async fn end_to_end_master_to_remote_broker_exec_revoke_and_zero_canary_on_disk() {
    allow_file_identity();
    let master_root = tempfile::tempdir().unwrap();
    let master_home = master_root.path().join("master-vault");
    let master_runtime = master_root.path().join("master-runtime");
    std::fs::create_dir_all(&master_home).unwrap();
    std::fs::create_dir_all(&master_runtime).unwrap();

    // Presence: (1) item.add, (2) policy.apply, (3) remote lease owner_reveal, (4) owner_revoke.
    let presence = Arc::new(ScriptedPresence::new([
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
    ]));
    let mut host =
        VaultBrokerHost::start_in(master_home, master_runtime, presence, Duration::ZERO).await;
    assert!(host.status().ready, "{:?}", host.status());
    let broker = host.broker().expect("broker").clone();

    let item_id = broker
        .owner_item_add(&ItemInput {
            id: None,
            kind: ItemKind::ApiKey,
            title: "Canary Remote Secret".to_owned(),
            username: None,
            secret: CANARY.to_owned(),
            origin: None,
            tags: vec!["remote-test".to_owned()],
        })
        .unwrap();
    broker
        .owner_policy_apply(
            r#"
[[rule]]
action = "allow"
ttl = "1h"
max_uses = 3
[rule.match]
principal = "ferryx:remote:*"
machine = "remote-box-1"
item = "*"
purpose = "exec"
"#,
        )
        .unwrap();

    let remote_home = tempfile::tempdir().unwrap();
    let remote_identity = load_or_generate_attach_identity(remote_home.path()).unwrap();
    let now = Arc::new(AtomicI64::new(now_unix_secs()));
    let clock_ref = Arc::clone(&now);
    let remote_broker = RemoteVaultBroker::with_clock(
        remote_identity.clone(),
        "remote-box-1".to_owned(),
        Arc::new(move || clock_ref.load(Ordering::Acquire)),
    );

    let env_name = "VAULT_REMOTE_TEST_SECRET";
    let purpose = LeasePurpose::exec(ExecLeaseInput {
        program_path: find_printenv(),
        argv_template: vec![ArgSlot::Literal(env_name.to_owned())],
        env_name: env_name.to_owned(),
        interpreter_approved: false,
    })
    .unwrap();
    let request = VaultLeaseRequestV1 {
        item: item_id.to_string(),
        purpose,
        reason: "remote deploy".to_owned(),
        remote_machine_id: "remote-box-1".to_owned(),
        remote_attach_pubkey_b64: remote_identity.public_key.clone(),
    };

    let grant = handle_remote_lease_request(&broker, "ferryx:remote:remote-box-1", &request)
        .await
        .expect("master grant");
    assert!(
        !contains_canary_encoding(grant.sealed_payload_b64.as_bytes()),
        "grant wire payload must never leak canary"
    );

    let lease_id = remote_broker.unseal_grant(&grant).expect("unseal in memory");
    assert_eq!(remote_broker.active_grant_count(), 1);

    let outcome = remote_broker
        .execute_pinned(
            lease_id,
            PinnedExecInvocation {
                params: HashMap::new(),
                cwd: remote_home.path().to_path_buf(),
                timeout: Some(Duration::from_secs(10)),
            },
        )
        .await
        .expect("pinned exec succeeds");
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.uses, 1);
    assert!(
        outcome.stdout.contains("[REDACTED]"),
        "stdout must prove secret delivery and redaction: {:?}",
        outcome.stdout
    );
    assert!(
        !outcome.stdout.contains(CANARY) && !outcome.stderr.contains(CANARY),
        "canary must be redacted from child output"
    );

    let hub = RemoteLeaseRevocationHub::new();
    let mut rx = hub.subscribe();
    broker.owner_revoke(RevokeTarget::Lease(lease_id)).unwrap();
    let revoke = VaultRevokeV1 {
        lease_id: Some(lease_id),
        principal: None,
        item_id: None,
        revoke_all: false,
    };
    assert_eq!(hub.broadcast(revoke.clone()), 1);
    let received = rx.recv().await.unwrap();
    assert_eq!(received, revoke);
    assert_eq!(remote_broker.apply_revoke(&received), 1);
    assert_eq!(remote_broker.active_grant_count(), 0);

    let after_revoke = remote_broker
        .execute_pinned(
            lease_id,
            PinnedExecInvocation {
                params: HashMap::new(),
                cwd: remote_home.path().to_path_buf(),
                timeout: Some(Duration::from_secs(10)),
            },
        )
        .await
        .expect_err("use after revoke must fail");
    assert_eq!(after_revoke, RemoteLeaseError::Revoked);

    assert!(
        !remote_home.path().join("vault.db").exists(),
        "remote machine must never create vault.db"
    );
    let hits = scan_dir_for_canary(remote_home.path());
    assert!(
        hits.is_empty(),
        "canary leaked to remote disk in files: {hits:?}"
    );
    host.stop().await.unwrap();
}

#[tokio::test]
async fn remote_broker_enforces_program_changed_max_uses_and_expiry() {
    let remote_home = tempfile::tempdir().unwrap();
    let identity = load_or_generate_attach_identity(remote_home.path()).unwrap();
    let now = Arc::new(AtomicI64::new(1_700_000_000));
    let clock = Arc::clone(&now);
    let broker = RemoteVaultBroker::with_clock(
        identity.clone(),
        "remote-box-2".to_owned(),
        Arc::new(move || clock.load(Ordering::Acquire)),
    );

    let tool_path = remote_home.path().join("pinned-tool");
    std::fs::copy(find_printenv(), &tool_path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool_path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    let purpose = LeasePurpose::exec(ExecLeaseInput {
        program_path: tool_path.clone(),
        argv_template: vec![ArgSlot::Literal("VAULT_SECRET".to_owned())],
        env_name: "VAULT_SECRET".to_owned(),
        interpreter_approved: false,
    })
    .unwrap();
    let lease_id = Uuid::new_v4();
    let payload = SealedLeasePayload {
        lease_id,
        item_id: Uuid::new_v4(),
        principal: "ferryx:remote:remote-box-2".to_owned(),
        remote_machine_id: "remote-box-2".to_owned(),
        lease_token: "tok-1".to_owned(),
        secret_value: CANARY.to_owned(),
        item_title: "Test".to_owned(),
        purpose,
        expires_at: 1_700_000_600,
        max_uses: 1,
    };
    let grant = VaultLeaseGrantV1 {
        lease_id,
        sealed_payload_b64: seal_lease_payload(&identity.public_key, "remote-box-2", &payload)
            .unwrap(),
        expires_at: payload.expires_at,
    };
    broker.unseal_grant(&grant).unwrap();

    let invocation = || PinnedExecInvocation {
        params: HashMap::new(),
        cwd: remote_home.path().to_path_buf(),
        timeout: Some(Duration::from_secs(10)),
    };
    let ok = broker.execute_pinned(lease_id, invocation()).await.unwrap();
    assert_eq!(ok.uses, 1);
    let over = broker.execute_pinned(lease_id, invocation()).await.unwrap_err();
    assert_eq!(over, RemoteLeaseError::MaxUsesExceeded);

    let lease_id_2 = Uuid::new_v4();
    let mut payload_2 = payload.clone();
    payload_2.lease_id = lease_id_2;
    payload_2.max_uses = 2;
    let grant_2 = VaultLeaseGrantV1 {
        lease_id: lease_id_2,
        sealed_payload_b64: seal_lease_payload(&identity.public_key, "remote-box-2", &payload_2)
            .unwrap(),
        expires_at: payload_2.expires_at,
    };
    broker.unseal_grant(&grant_2).unwrap();
    now.store(1_700_000_600, Ordering::Release);
    let expired = broker.execute_pinned(lease_id_2, invocation()).await.unwrap_err();
    assert_eq!(expired, RemoteLeaseError::Expired);

    now.store(1_700_000_000, Ordering::Release);
    let lease_id_3 = Uuid::new_v4();
    let mut payload_3 = payload.clone();
    payload_3.lease_id = lease_id_3;
    payload_3.max_uses = 2;
    let grant_3 = VaultLeaseGrantV1 {
        lease_id: lease_id_3,
        sealed_payload_b64: seal_lease_payload(&identity.public_key, "remote-box-2", &payload_3)
            .unwrap(),
        expires_at: payload_3.expires_at,
    };
    broker.unseal_grant(&grant_3).unwrap();
    let mut bytes = std::fs::read(&tool_path).unwrap();
    bytes.push(0);
    std::fs::write(&tool_path, bytes).unwrap();
    let changed = broker.execute_pinned(lease_id_3, invocation()).await.unwrap_err();
    assert_eq!(changed, RemoteLeaseError::ProgramChanged);
    assert!(scan_dir_for_canary(remote_home.path()).is_empty());
}
