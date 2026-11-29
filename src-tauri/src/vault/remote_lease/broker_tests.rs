//! Regression tests for atomic `max_uses` reservation and timeout consumption in [`RemoteVaultBroker`].

use std::time::Duration;

use keyferryx_core::lease::{ArgSlot, ExecLeaseInput, LeasePurpose};

use crate::remote::attach_identity::load_or_generate_attach_identity;

use super::e2e_tests::{exec_invocation, seal_test_grant, TestGrantSpec};
use super::tests::find_sleep;
use super::*;

#[tokio::test]
async fn concurrent_execute_pinned_on_single_use_grant_allows_exactly_one() {
    let remote_home = tempfile::tempdir().unwrap();
    let identity = load_or_generate_attach_identity(remote_home.path()).unwrap();
    let broker = RemoteVaultBroker::new(identity.clone(), "remote-box-concurrent".to_owned());
    let purpose = LeasePurpose::exec(ExecLeaseInput {
        program_path: find_sleep(),
        argv_template: vec![ArgSlot::Literal("0.2".to_owned())],
        env_name: "VAULT_SECRET".to_owned(),
        interpreter_approved: false,
    })
    .unwrap();
    let grant = seal_test_grant(TestGrantSpec {
        pubkey: &identity.public_key,
        machine_id: "remote-box-concurrent",
        purpose,
        expires_at: now_unix_secs() + 600,
        max_uses: 1,
    });
    broker.unseal_grant(&grant).unwrap();

    let (first, second) = tokio::join!(
        broker.execute_pinned(
            grant.lease_id,
            exec_invocation(remote_home.path(), Duration::from_secs(10)),
        ),
        broker.execute_pinned(
            grant.lease_id,
            exec_invocation(remote_home.path(), Duration::from_secs(10)),
        ),
    );
    let outcomes = [first, second];
    let ok_count = outcomes.iter().filter(|res| res.is_ok()).count();
    let exhausted_count = outcomes
        .iter()
        .filter(|res| matches!(res, Err(RemoteLeaseError::MaxUsesExceeded)))
        .count();
    assert_eq!(ok_count, 1, "expected exactly 1 success: {outcomes:?}");
    assert_eq!(
        exhausted_count, 1,
        "expected exactly 1 MaxUsesExceeded: {outcomes:?}"
    );
}

#[tokio::test]
async fn timed_out_execute_pinned_consumes_use() {
    let remote_home = tempfile::tempdir().unwrap();
    let identity = load_or_generate_attach_identity(remote_home.path()).unwrap();
    let broker = RemoteVaultBroker::new(identity.clone(), "remote-box-timeout".to_owned());
    let purpose = LeasePurpose::exec(ExecLeaseInput {
        program_path: find_sleep(),
        argv_template: vec![ArgSlot::Literal("5".to_owned())],
        env_name: "VAULT_SECRET".to_owned(),
        interpreter_approved: false,
    })
    .unwrap();
    let grant = seal_test_grant(TestGrantSpec {
        pubkey: &identity.public_key,
        machine_id: "remote-box-timeout",
        purpose,
        expires_at: now_unix_secs() + 600,
        max_uses: 1,
    });
    broker.unseal_grant(&grant).unwrap();

    let first = broker
        .execute_pinned(
            grant.lease_id,
            exec_invocation(remote_home.path(), Duration::from_millis(100)),
        )
        .await
        .expect_err("long sleep must time out");
    assert!(
        matches!(first, RemoteLeaseError::ExecFailed(ref msg) if msg.contains("timed out")),
        "expected timeout ExecFailed, got {first:?}"
    );

    let second = broker
        .execute_pinned(
            grant.lease_id,
            exec_invocation(remote_home.path(), Duration::from_secs(5)),
        )
        .await
        .expect_err("timed-out execution must still consume its use");
    assert_eq!(second, RemoteLeaseError::MaxUsesExceeded);
}
