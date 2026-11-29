//! End-to-end master + remote broker tests (exec, live revoke, concurrency, timeout, tamper, expiry).

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::lease::{ArgSlot, ExecLeaseInput, LeasePurpose, Purpose};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::store::ItemKind;
use uuid::Uuid;

use crate::remote::attach_identity::load_or_generate_attach_identity;
use crate::vault::broker_host::{VaultBrokerHost, VaultBrokerSlot};

use super::tests::{
    allow_file_identity, contains_canary_encoding, find_printenv, scan_dir_for_canary, CANARY,
};
use super::*;

pub(super) struct TestGrantSpec<'a> {
    pub(super) pubkey: &'a str,
    pub(super) machine_id: &'a str,
    pub(super) purpose: Purpose,
    pub(super) expires_at: i64,
    pub(super) max_uses: u32,
}

pub(super) fn seal_test_grant(spec: TestGrantSpec<'_>) -> VaultLeaseGrantV1 {
    let lease_id = Uuid::new_v4();
    let payload = SealedLeasePayload {
        lease_id,
        item_id: Uuid::new_v4(),
        principal: format!("ferryx:remote:{}", spec.machine_id),
        remote_machine_id: spec.machine_id.to_owned(),
        lease_token: "tok-1".to_owned(),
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

#[tokio::test]
async fn end_to_end_master_to_remote_broker_exec_revoke_and_zero_canary_on_disk() {
    allow_file_identity();
    let master_root = tempfile::tempdir().unwrap();
    let master_home = master_root.path().join("master-vault");
    let master_runtime = master_root.path().join("master-runtime");
    std::fs::create_dir_all(&master_home).unwrap();
    std::fs::create_dir_all(&master_runtime).unwrap();

    // Presence: (1) item.add, (2) policy.apply, (3) remote lease owner_reveal, (4) owner revoke.
    let presence = Arc::new(ScriptedPresence::new([
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
    ]));
    let host =
        VaultBrokerHost::start_in(master_home, master_runtime, presence, Duration::ZERO).await;
    assert!(host.status().ready, "{:?}", host.status());
    let slot = VaultBrokerSlot::new();
    slot.publish(host).await;
    let broker = slot.broker().await.expect("broker");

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
    let remote_broker = Arc::new(RemoteVaultBroker::with_clock(
        remote_identity.clone(),
        "remote-box-1".to_owned(),
        Arc::new(move || clock_ref.load(Ordering::Acquire)),
    ));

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
    assert!(!contains_canary_encoding(grant.sealed_payload_b64.as_bytes()));

    let lease_id = remote_broker.unseal_grant(&grant).expect("unseal in memory");
    assert_eq!(remote_broker.active_grant_count(), 1);

    let outcome = remote_broker
        .execute_pinned(lease_id, exec_invocation(remote_home.path(), Duration::from_secs(10)))
        .await
        .expect("pinned exec succeeds");
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.uses, 1);
    assert!(outcome.stdout.contains("[REDACTED]"));
    assert!(!outcome.stdout.contains(CANARY) && !outcome.stderr.contains(CANARY));

    // Wire a live subscriber directly to VaultBrokerSlot::revocations() before revoking via owner IPC.
    let mut applied = remote_broker.subscribe_revocation_applied();
    let subscriber = tokio::spawn(run_revocation_receiver(
        Arc::clone(&remote_broker),
        slot.revocations().subscribe(),
    ));
    slot.owner(
        "revoke-1".to_owned(),
        serde_json::json!({
            "method": "revoke",
            "params": { "target": "lease", "lease_id": lease_id.to_string() }
        }),
    )
    .await
    .expect("owner revoke via VaultBrokerSlot");
    tokio::time::timeout(Duration::from_secs(5), applied.changed())
        .await
        .expect("revocation delivered promptly")
        .expect("revocation watch open");
    subscriber.abort();

    assert_eq!(remote_broker.active_grant_count(), 0);
    let after_revoke = remote_broker
        .execute_pinned(lease_id, exec_invocation(remote_home.path(), Duration::from_secs(10)))
        .await
        .expect_err("use after live revoke must fail");
    assert_eq!(after_revoke, RemoteLeaseError::Revoked);

    assert!(!remote_home.path().join("vault.db").exists());
    assert!(scan_dir_for_canary(remote_home.path()).is_empty());
    slot.stop().await;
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

    let g1 = seal_test_grant(TestGrantSpec {
        pubkey: &identity.public_key,
        machine_id: "remote-box-2",
        purpose: purpose.clone(),
        expires_at: 1_700_000_600,
        max_uses: 1,
    });
    broker.unseal_grant(&g1).unwrap();
    let ok = broker
        .execute_pinned(g1.lease_id, exec_invocation(remote_home.path(), Duration::from_secs(10)))
        .await
        .unwrap();
    assert_eq!(ok.uses, 1);
    let over = broker
        .execute_pinned(g1.lease_id, exec_invocation(remote_home.path(), Duration::from_secs(10)))
        .await
        .unwrap_err();
    assert_eq!(over, RemoteLeaseError::MaxUsesExceeded);

    let g2 = seal_test_grant(TestGrantSpec {
        pubkey: &identity.public_key,
        machine_id: "remote-box-2",
        purpose: purpose.clone(),
        expires_at: 1_700_000_600,
        max_uses: 2,
    });
    broker.unseal_grant(&g2).unwrap();
    now.store(1_700_000_600, Ordering::Release);
    let expired = broker
        .execute_pinned(g2.lease_id, exec_invocation(remote_home.path(), Duration::from_secs(10)))
        .await
        .unwrap_err();
    assert_eq!(expired, RemoteLeaseError::Expired);

    now.store(1_700_000_000, Ordering::Release);
    let g3 = seal_test_grant(TestGrantSpec {
        pubkey: &identity.public_key,
        machine_id: "remote-box-2",
        purpose,
        expires_at: 1_700_000_600,
        max_uses: 2,
    });
    broker.unseal_grant(&g3).unwrap();
    let mut bytes = std::fs::read(&tool_path).unwrap();
    bytes.push(0);
    std::fs::write(&tool_path, bytes).unwrap();
    let changed = broker
        .execute_pinned(g3.lease_id, exec_invocation(remote_home.path(), Duration::from_secs(10)))
        .await
        .unwrap_err();
    assert_eq!(changed, RemoteLeaseError::ProgramChanged);
    assert!(scan_dir_for_canary(remote_home.path()).is_empty());
}
