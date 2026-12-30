//! Section D: Policy fail-closed on corruption, signature tamper, and revision rollback.

use std::path::Path;

use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use keyferryx_core::policy::{
    apply_policy_toml, load_policy, load_policy_with_min_revision, AskReason, Policy,
    PolicyDecision, PolicyEngine, PolicyIntegrityEvent, PolicyPurposeKind, PolicyRequest,
};
use keyferryx_core::store::Store;
use rusqlite::Connection;
use uuid::Uuid;

const ALLOW_POLICY: &str = r#"
[[rule]]
match = { principal = "*", machine = "*", item = "*", purpose = "*" }
action = "allow"
"#;

const DENY_POLICY: &str = r#"
[[rule]]
match = { principal = "*", machine = "*", item = "*", purpose = "*" }
action = "deny"
"#;

fn test_identity() -> Identity {
    load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("test identity")
}

fn eval_exec(policy: &Policy) -> PolicyDecision {
    PolicyEngine::new(policy).evaluate(&PolicyRequest {
        principal: "agent:sec".to_owned(),
        machine: "sec-machine".to_owned(),
        item_id: Uuid::new_v4(),
        item_tags: Vec::new(),
        purpose_kind: PolicyPurposeKind::Exec,
        is_interpreter_exec: false,
    })
}

fn set_meta_raw(home: &Path, key: &str, value: &[u8]) {
    Connection::open(home.join("vault.db"))
        .expect("open vault.db")
        .execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
            rusqlite::params![key, value],
        )
        .expect("update meta row");
}

#[test]
fn corrupted_policy_and_tampered_signature_fail_closed_to_ask() {
    // Given: a store with a valid signed allow policy.
    let home = tempfile::tempdir().expect("tempdir");
    let identity = test_identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).expect("open");
    apply_policy_toml(&mut store, &identity, ALLOW_POLICY).expect("apply allow");
    let valid_bytes = store.get_meta("policy").expect("get").expect("policy row");
    drop(store);

    // When: policy bytes are corrupted to invalid JSON.
    set_meta_raw(home.path(), "policy", b"{corrupt-not-json");
    let store = Store::open(home.path(), &identity, &[identity.recipient()]).expect("reopen");
    let (policy, event) = load_policy(&store, identity.verifying_key());
    // Then: fails closed with MalformedEnvelope and evaluates to Ask.
    assert_eq!(event, Some(PolicyIntegrityEvent::MalformedEnvelope));
    assert!(matches!(
        eval_exec(&policy),
        PolicyDecision::Ask {
            reason: AskReason::NoMatchingRule,
            ..
        }
    ));
    drop(store);

    // When: a single byte of the signature inside the envelope is tampered.
    let mut envelope: serde_json::Value =
        serde_json::from_slice(&valid_bytes).expect("parse envelope");
    let mut sig = envelope["sig"].as_str().expect("sig").as_bytes().to_vec();
    sig[0] = if sig[0] == b'0' { b'1' } else { b'0' };
    envelope["sig"] = serde_json::Value::String(String::from_utf8(sig).expect("utf8"));
    let tampered = serde_json::to_vec(&envelope).expect("encode tampered");
    set_meta_raw(home.path(), "policy", &tampered);

    let store = Store::open(home.path(), &identity, &[identity.recipient()]).expect("reopen");
    let (policy, event) = load_policy(&store, identity.verifying_key());
    // Then: fails closed with BadSignature and evaluates to Ask.
    assert_eq!(event, Some(PolicyIntegrityEvent::BadSignature));
    assert!(matches!(eval_exec(&policy), PolicyDecision::Ask { .. }));
}

#[test]
fn policy_rollback_to_lower_revision_fails_closed() {
    // Given: rev 1 (allow) applied and snapshotted, then rev 2 (deny) applied.
    let home = tempfile::tempdir().expect("tempdir");
    let identity = test_identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).expect("open");
    apply_policy_toml(&mut store, &identity, ALLOW_POLICY).expect("apply rev 1");
    let rev1_bytes = store.get_meta("policy").expect("get").expect("rev 1 bytes");
    apply_policy_toml(&mut store, &identity, DENY_POLICY).expect("apply rev 2");
    drop(store);

    // When: attacker replays the legitimately signed rev 1 envelope over rev 2.
    set_meta_raw(home.path(), "policy", &rev1_bytes);
    let store = Store::open(home.path(), &identity, &[identity.recipient()]).expect("reopen");
    let (policy, event) = load_policy(&store, identity.verifying_key());
    // Then: rollback is detected and policy degrades to Ask (never Allow).
    assert_eq!(
        event,
        Some(PolicyIntegrityEvent::Rollback {
            found: 1,
            expected_min: 2,
        })
    );
    assert!(matches!(eval_exec(&policy), PolicyDecision::Ask { .. }));

    // And even if `policy_min_revision` is deleted from SQLite, caller floor catches rollback.
    Connection::open(home.path().join("vault.db"))
        .expect("open db")
        .execute("DELETE FROM meta WHERE key = 'policy_min_revision'", [])
        .expect("delete floor");
    let (broker_policy, broker_event) =
        load_policy_with_min_revision(&store, identity.verifying_key(), 2);
    assert_eq!(
        broker_event,
        Some(PolicyIntegrityEvent::Rollback {
            found: 1,
            expected_min: 2,
        })
    );
    assert!(matches!(
        eval_exec(&broker_policy),
        PolicyDecision::Ask { .. }
    ));
}
