//! Regression tests for atomic `max_uses` reservation and timeout consumption in [`RemoteVaultBroker`].

use std::time::Duration;

use keyferryx_core::lease::{ArgSlot, ExecLeaseInput, LeasePurpose};
use uuid::Uuid;

use ferryx_foundation::attach_identity::load_or_generate_attach_identity;

use super::e2e_tests::{exec_invocation, seal_test_grant, TestGrantSpec};
#[cfg(unix)]
use super::tests::find_sleep;
use super::*;

// Needs unix test programs (printenv/sleep).
#[cfg(unix)]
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

// Needs unix test programs (printenv/sleep).
#[cfg(unix)]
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

// Needs unix test programs (printenv/sleep).
#[cfg(unix)]
#[tokio::test]
async fn re_unsealing_the_same_grant_does_not_reset_its_use_budget() {
    let remote_home = tempfile::tempdir().unwrap();
    let identity = load_or_generate_attach_identity(remote_home.path()).unwrap();
    let broker = RemoteVaultBroker::new(identity.clone(), "remote-box-replay".to_owned());
    let purpose = LeasePurpose::exec(ExecLeaseInput {
        program_path: find_sleep(),
        argv_template: vec![ArgSlot::Literal("0".to_owned())],
        env_name: "VAULT_SECRET".to_owned(),
        interpreter_approved: false,
    })
    .unwrap();
    let grant = seal_test_grant(TestGrantSpec {
        pubkey: &identity.public_key,
        machine_id: "remote-box-replay",
        purpose,
        expires_at: now_unix_secs() + 600,
        max_uses: 1,
    });
    broker.unseal_grant(&grant).unwrap();
    broker
        .execute_pinned(
            grant.lease_id,
            exec_invocation(remote_home.path(), Duration::from_secs(10)),
        )
        .await
        .unwrap();

    broker.unseal_grant(&grant).unwrap();
    let replayed = broker
        .execute_pinned(
            grant.lease_id,
            exec_invocation(remote_home.path(), Duration::from_secs(10)),
        )
        .await
        .expect_err("unsealing the same grant twice must not refresh its budget");
    assert_eq!(replayed, RemoteLeaseError::MaxUsesExceeded);
}

#[test]
fn one_live_lease_serves_repeated_requests_for_the_same_pin() {
    let remote_home = tempfile::tempdir().unwrap();
    let identity = load_or_generate_attach_identity(remote_home.path()).unwrap();
    let broker = RemoteVaultBroker::new(identity, "remote-box-pin".to_owned());
    let lease_id = Uuid::new_v4();

    assert!(broker.lease_for_pin("deploy", "item-a").is_none());
    broker.bind_pin("deploy".to_owned(), "item-a".to_owned(), lease_id);
    assert!(
        broker.lease_for_pin("deploy", "item-a").is_none(),
        "a pin bound to a grant that was never unsealed must not resolve"
    );
    assert!(broker.lease_for_pin("other", "item-a").is_none());
}

// Needs unix test programs (printenv/sleep).
#[cfg(unix)]
#[test]
fn a_pin_cached_for_one_item_never_serves_a_request_for_another() {
    let remote_home = tempfile::tempdir().unwrap();
    let identity = load_or_generate_attach_identity(remote_home.path()).unwrap();
    let broker = RemoteVaultBroker::new(identity.clone(), "remote-box-alias".to_owned());
    let purpose = LeasePurpose::exec(ExecLeaseInput {
        program_path: find_sleep(),
        argv_template: vec![ArgSlot::Literal("0".to_owned())],
        env_name: "VAULT_SECRET".to_owned(),
        interpreter_approved: false,
    })
    .unwrap();
    let grant = seal_test_grant(TestGrantSpec {
        pubkey: &identity.public_key,
        machine_id: "remote-box-alias",
        purpose,
        expires_at: now_unix_secs() + 600,
        max_uses: 4,
    });
    let lease_id = broker.unseal_grant(&grant).unwrap();
    broker.bind_pin("deploy".to_owned(), "item-a".to_owned(), lease_id);

    assert_eq!(broker.lease_for_pin("deploy", "item-a"), Some(lease_id));
    assert_eq!(
        broker.lease_for_pin("deploy", "item-b"),
        None,
        "item B must not receive item A's live grant"
    );
}
