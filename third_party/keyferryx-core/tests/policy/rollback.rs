//! D2 anti-rollback: a validly-signed older envelope can never be replayed.
use ed25519_dalek::VerifyingKey;
use keyferryx_core::{
    identity::Identity,
    policy::{
        apply_policy_toml, load_policy, load_policy_with_min_revision, PolicyDecision,
        PolicyEngine, PolicyError, PolicyIntegrityEvent, PolicyPurposeKind,
    },
};
use rusqlite::Connection;
use serde_json::json;
use uuid::Uuid;

use super::shared::{
    identity, open_store, request, set_stored_policy_bytes, stored_envelope, stored_policy_bytes,
    temp_home, write_meta, DENY_ALL, POLICY,
};

fn verifying_key(identity: &Identity) -> VerifyingKey {
    identity.verifying_key()
}

/// D2: restore revision 1 after revision 2 was applied. Both envelopes are
/// genuinely signed, so only the revision floor can catch this - which is the
/// whole point of the check.
#[test]
fn restoring_an_older_signed_policy_fails_closed_as_a_rollback() {
    let home = temp_home("rollback");
    let identity = identity();
    let mut store = open_store(&home, &identity);
    apply_policy_toml(&mut store, &identity, POLICY).expect("permissive policy applies");
    let revision_one = stored_policy_bytes(&store);
    apply_policy_toml(&mut store, &identity, DENY_ALL).expect("restrictive policy applies");
    set_stored_policy_bytes(&home, &revision_one);
    drop(store);

    let store = open_store(&home, &identity);
    let loaded = load_policy(&store, verifying_key(&identity));
    let broker = load_policy_with_min_revision(&store, verifying_key(&identity), 2);
    let item = Uuid::new_v4();
    let decision = PolicyEngine::new(&loaded.0).evaluate(&request(item, PolicyPurposeKind::Exec));

    let rollback = Some(PolicyIntegrityEvent::Rollback {
        found: 1,
        expected_min: 2,
    });
    assert_eq!(loaded.1, rollback);
    assert_eq!(broker.1, rollback);
    assert!(matches!(
        decision,
        PolicyDecision::Ask {
            reason: keyferryx_core::policy::AskReason::NoMatchingRule,
            ..
        }
    ));
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}

/// The broker's own floor must survive a deleted `policy_min_revision` row;
/// otherwise erasing one metadata key would defeat anti-rollback entirely.
#[test]
fn broker_floor_rejects_a_rolled_back_policy_when_the_stored_floor_is_missing() {
    let home = temp_home("floor-missing");
    let identity = identity();
    let mut store = open_store(&home, &identity);
    apply_policy_toml(&mut store, &identity, POLICY).expect("permissive policy applies");
    let revision_one = stored_policy_bytes(&store);
    Connection::open(home.join("vault.db"))
        .expect("open test database")
        .execute("DELETE FROM meta WHERE key = 'policy_min_revision'", [])
        .expect("drop the stored floor");
    set_stored_policy_bytes(&home, &revision_one);
    drop(store);

    let store = open_store(&home, &identity);
    let loaded = load_policy_with_min_revision(&store, verifying_key(&identity), 2);

    assert_eq!(
        loaded.1,
        Some(PolicyIntegrityEvent::Rollback {
            found: 1,
            expected_min: 2,
        })
    );
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}

/// A floor row that cannot be decoded is damage, not "no floor": fail closed.
#[test]
fn malformed_stored_floor_fails_closed() {
    let home = temp_home("floor-malformed");
    let identity = identity();
    let mut store = open_store(&home, &identity);
    apply_policy_toml(&mut store, &identity, POLICY).expect("valid policy applies");
    write_meta(&home, "policy_min_revision", b"short");
    drop(store);

    let store = open_store(&home, &identity);
    let loaded = load_policy(&store, verifying_key(&identity));
    let item = Uuid::new_v4();
    let decision = PolicyEngine::new(&loaded.0).evaluate(&request(item, PolicyPurposeKind::Exec));

    assert_eq!(loaded.1, Some(PolicyIntegrityEvent::MalformedEnvelope));
    assert!(matches!(decision, PolicyDecision::Ask { .. }));
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}

/// Revision assignment must be monotonic across rewrites, or the floor could
/// fall behind an envelope already stored by an earlier writer.
#[test]
fn apply_assigns_monotonic_revisions() {
    let home = temp_home("revisions");
    let identity = identity();
    let mut store = open_store(&home, &identity);

    apply_policy_toml(&mut store, &identity, POLICY).expect("first policy applies");
    let first = stored_envelope(&store)["revision"].clone();
    apply_policy_toml(&mut store, &identity, DENY_ALL).expect("second policy applies");
    let second = stored_envelope(&store)["revision"].clone();

    assert_eq!(first, json!(1));
    assert_eq!(second, json!(2));
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}

/// Corrupting the floor must not let the next apply restart the sequence at 1:
/// that would re-open replay of every older signed envelope against a fresh floor.
#[test]
fn damaged_floor_refuses_to_restart_the_revision_sequence() {
    let home = temp_home("floor-restart");
    let identity = identity();
    let mut store = open_store(&home, &identity);
    apply_policy_toml(&mut store, &identity, POLICY).expect("first policy applies");
    apply_policy_toml(&mut store, &identity, DENY_ALL).expect("second policy applies");
    write_meta(&home, "policy_min_revision", b"short");

    let result = apply_policy_toml(&mut store, &identity, POLICY);

    assert!(
        matches!(result, Err(PolicyError::Envelope(_))),
        "{result:?}"
    );
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}
