//! Envelope integrity: damage of any kind degrades to ask-all plus one event.
use std::time::Duration;

use ed25519_dalek::VerifyingKey;
use keyferryx_core::{
    identity::Identity,
    policy::{
        apply_policy_toml, load_policy, PolicyDecision, PolicyEngine, PolicyError,
        PolicyIntegrityEvent, PolicyPurposeKind,
    },
};
use serde_json::json;
use uuid::Uuid;

use super::shared::{
    identity, open_store, request, resign, set_stored_policy_bytes, stored_envelope,
    stored_policy_bytes, temp_home, DEFAULT_MAX_USES, DEFAULT_TTL_SECS, POLICY,
};

fn verifying_key(identity: &Identity) -> VerifyingKey {
    identity.verifying_key()
}

#[test]
fn apply_then_load_roundtrip_preserves_decision_fields() {
    let home = temp_home("roundtrip");
    let identity = identity();
    let item = Uuid::new_v4();
    let mut store = open_store(&home, &identity);

    let applied = apply_policy_toml(&mut store, &identity, POLICY).expect("valid policy applies");
    let loaded = load_policy(&store, verifying_key(&identity));
    let decision = PolicyEngine::new(&loaded.0).evaluate(&request(item, PolicyPurposeKind::Exec));

    assert!(loaded.1.is_none());
    assert!(matches!(
        decision,
        PolicyDecision::Allow { ttl, max_uses }
            if ttl == Duration::from_secs(900) && max_uses == 4
    ));
    assert_eq!(applied.rules().len(), 1);
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}

#[test]
fn absent_policy_asks_and_reports_no_integrity_event() {
    let home = temp_home("absent");
    let identity = identity();
    let store = open_store(&home, &identity);
    let item = Uuid::new_v4();

    let loaded = load_policy(&store, verifying_key(&identity));
    let decision = PolicyEngine::new(&loaded.0).evaluate(&request(item, PolicyPurposeKind::Exec));

    assert!(loaded.1.is_none());
    assert!(matches!(
        decision,
        PolicyDecision::Ask {
            reason: keyferryx_core::policy::AskReason::NoMatchingRule,
            ttl,
            max_uses,
        } if ttl.as_secs() == DEFAULT_TTL_SECS && max_uses == DEFAULT_MAX_USES
    ));
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}

#[test]
fn invalid_inputs_are_rejected_and_do_not_replace_a_previous_policy() {
    let invalid = [
        ("syntax", "[[rule]\nmatch = {}\n"),
        (
            "unknown-field",
            "[[rule]]\nmatch = { principal = \"*\", machine = \"*\", item = \"*\", purpose = \"*\", extra = 1 }\naction = \"allow\"\n",
        ),
        (
            "ttl-too-long",
            &format!(
                "[[rule]]\nmatch = {{ principal = \"*\", machine = \"*\", item = \"*\", purpose = \"*\" }}\naction = \"allow\"\nttl = \"{}h\"\n",
                25
            ),
        ),
        (
            "ttl-zero",
            "[[rule]]\nmatch = { principal = \"*\", machine = \"*\", item = \"*\", purpose = \"*\" }\naction = \"allow\"\nttl = \"0s\"\n",
        ),
        (
            "max-uses-zero",
            "[[rule]]\nmatch = { principal = \"*\", machine = \"*\", item = \"*\", purpose = \"*\" }\naction = \"allow\"\nmax_uses = 0\n",
        ),
        (
            "bad-purpose",
            "[[rule]]\nmatch = { principal = \"*\", machine = \"*\", item = \"*\", purpose = \"magic\" }\naction = \"allow\"\n",
        ),
    ];
    for (label, bad_toml) in invalid {
        let home = temp_home(label);
        let identity = identity();
        let mut store = open_store(&home, &identity);
        apply_policy_toml(&mut store, &identity, POLICY).expect("initial valid policy");
        let before = stored_policy_bytes(&store);

        let result = apply_policy_toml(&mut store, &identity, bad_toml);

        assert!(
            matches!(result, Err(PolicyError::InvalidPolicy(_))),
            "{label}: {result:?}"
        );
        assert_eq!(stored_policy_bytes(&store), before, "{label}");
        drop(store);
        std::fs::remove_dir_all(home).expect("remove temp home");
    }
}

#[test]
fn tampered_policy_blob_fails_closed_with_an_integrity_event() {
    let home = temp_home("tampered");
    let identity = identity();
    let mut store = open_store(&home, &identity);
    apply_policy_toml(&mut store, &identity, POLICY).expect("valid policy applies");
    let item = Uuid::new_v4();
    let mut tampered = stored_envelope(&store);
    let toml = tampered["toml"]
        .as_str()
        .expect("envelope has TOML text")
        .to_owned();
    tampered["toml"] = json!(format!("{toml}\n# tampered"));
    set_stored_policy_bytes(
        &home,
        &serde_json::to_vec(&tampered).expect("serialize envelope"),
    );
    drop(store);

    let store = open_store(&home, &identity);
    let loaded = load_policy(&store, verifying_key(&identity));
    let decision = PolicyEngine::new(&loaded.0).evaluate(&request(item, PolicyPurposeKind::Exec));

    assert_eq!(loaded.1, Some(PolicyIntegrityEvent::BadSignature));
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

#[test]
fn malformed_envelope_fails_closed_with_an_integrity_event() {
    let home = temp_home("malformed");
    let identity = identity();
    let store = open_store(&home, &identity);
    set_stored_policy_bytes(&home, b"not-json");

    let loaded = load_policy(&store, verifying_key(&identity));
    let item = Uuid::new_v4();
    let decision = PolicyEngine::new(&loaded.0).evaluate(&request(item, PolicyPurposeKind::Exec));

    assert_eq!(loaded.1, Some(PolicyIntegrityEvent::MalformedEnvelope));
    assert!(matches!(decision, PolicyDecision::Ask { .. }));
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}

#[test]
fn valid_signature_over_invalid_toml_fails_closed_with_an_integrity_event() {
    let home = temp_home("invalid-toml");
    let identity = identity();
    let mut store = open_store(&home, &identity);
    apply_policy_toml(&mut store, &identity, POLICY).expect("valid policy applies");
    let revision = stored_envelope(&store)["revision"]
        .as_u64()
        .expect("envelope carries a revision");
    let broken = "[[rule]\nbroken";
    let invalid = json!({
        "version": 1,
        "revision": revision,
        "toml": broken,
        "sig": resign(&identity, revision, 1, broken),
    });
    set_stored_policy_bytes(
        &home,
        &serde_json::to_vec(&invalid).expect("serialize envelope"),
    );

    let loaded = load_policy(&store, verifying_key(&identity));

    assert_eq!(loaded.1, Some(PolicyIntegrityEvent::InvalidPolicy));
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}

/// `deny_unknown_fields` on the envelope: an extra field is refused outright,
/// so a future field can never be silently ignored by this binary.
#[test]
fn envelope_with_unknown_fields_fails_closed() {
    let home = temp_home("unknown-field");
    let identity = identity();
    let mut store = open_store(&home, &identity);
    apply_policy_toml(&mut store, &identity, POLICY).expect("valid policy applies");
    let mut envelope = stored_envelope(&store);
    envelope["extra"] = json!(true);
    set_stored_policy_bytes(
        &home,
        &serde_json::to_vec(&envelope).expect("serialize envelope"),
    );
    drop(store);

    let store = open_store(&home, &identity);
    let loaded = load_policy(&store, verifying_key(&identity));

    assert_eq!(loaded.1, Some(PolicyIntegrityEvent::MalformedEnvelope));
    drop(store);
    std::fs::remove_dir_all(home).expect("remove temp home");
}
