//! D3: the signature covers a domain-separated preimage of version, revision
//! and TOML, so any field swap invalidates the signature instead of upgrading it.
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use keyferryx_core::{
    identity::Identity,
    policy::{
        apply_policy_toml, load_policy_with_min_revision, PolicyDecision, PolicyEngine,
        PolicyIntegrityEvent, PolicyPurposeKind,
    },
};
use serde_json::json;
use uuid::Uuid;

use super::shared::{
    identity, open_store, request, set_stored_policy_bytes, stored_envelope, temp_home, POLICY,
};

fn verifying_key(identity: &Identity) -> VerifyingKey {
    identity.verifying_key()
}

/// The exact preimage a correct writer signs, spelled out here so the test
/// fails if the binding ever drops a field.
fn preimage(version: u32, revision: u64, toml: &str) -> Vec<u8> {
    let mut bytes = b"keyferryx-policy-v1\0".to_vec();
    bytes.extend_from_slice(&version.to_be_bytes());
    bytes.extend_from_slice(&revision.to_be_bytes());
    bytes.extend_from_slice(toml.as_bytes());
    bytes
}

/// Proves the stored signature really is over version+revision+TOML, and not
/// over the bare TOML that the previous attempt signed.
#[test]
fn stored_signature_covers_version_revision_and_toml() {
    let home = temp_home("preimage-shape");
    let identity = identity();
    let mut store = open_store(&home, &identity);
    apply_policy_toml(&mut store, &identity, POLICY).expect("valid policy applies");
    let envelope = stored_envelope(&store);
    let revision = envelope["revision"].as_u64().expect("revision");
    let toml = envelope["toml"].as_str().expect("toml");
    let sig = envelope["sig"]
        .as_str()
        .expect("sig")
        .parse::<Signature>()
        .expect("signature parses");

    let bound = verifying_key(&identity).verify(&preimage(1, revision, toml), &sig);
    let bare_toml = verifying_key(&identity).verify(toml.as_bytes(), &sig);

    assert!(bound.is_ok(), "signature must cover the full preimage");
    assert!(
        bare_toml.is_err(),
        "signature must not be a bare TOML signature"
    );
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}

/// D3: reusing the stored `sig` with a bumped revision must fail the signature
/// check rather than being accepted as a newer policy.
#[test]
fn changing_revision_under_the_same_signature_fails_closed() {
    let home = temp_home("preimage-revision");
    let identity = identity();
    let mut store = open_store(&home, &identity);
    apply_policy_toml(&mut store, &identity, POLICY).expect("valid policy applies");
    let mut envelope = stored_envelope(&store);
    envelope["revision"] = json!(9);
    set_stored_policy_bytes(
        &home,
        &serde_json::to_vec(&envelope).expect("serialize envelope"),
    );
    drop(store);

    let store = open_store(&home, &identity);
    let loaded = load_policy_with_min_revision(&store, verifying_key(&identity), 0);
    let item = Uuid::new_v4();
    let decision = PolicyEngine::new(&loaded.0).evaluate(&request(item, PolicyPurposeKind::Exec));

    assert_eq!(loaded.1, Some(PolicyIntegrityEvent::BadSignature));
    assert!(matches!(decision, PolicyDecision::Ask { .. }));
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}

/// D3: an unsupported schema version is refused before any payload is trusted,
/// so a version bump can never smuggle a different interpretation in.
#[test]
fn changing_version_under_the_same_signature_fails_closed() {
    let home = temp_home("preimage-version");
    let identity = identity();
    let mut store = open_store(&home, &identity);
    apply_policy_toml(&mut store, &identity, POLICY).expect("valid policy applies");
    let mut envelope = stored_envelope(&store);
    envelope["version"] = json!(2);
    set_stored_policy_bytes(
        &home,
        &serde_json::to_vec(&envelope).expect("serialize envelope"),
    );
    drop(store);

    let store = open_store(&home, &identity);
    let loaded = load_policy_with_min_revision(&store, verifying_key(&identity), 0);
    let item = Uuid::new_v4();
    let decision = PolicyEngine::new(&loaded.0).evaluate(&request(item, PolicyPurposeKind::Exec));

    assert_eq!(loaded.1, Some(PolicyIntegrityEvent::MalformedEnvelope));
    assert!(matches!(decision, PolicyDecision::Ask { .. }));
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}
