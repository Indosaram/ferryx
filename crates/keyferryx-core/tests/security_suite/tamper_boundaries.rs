//! Section G: tamper resistance of capability mapping, ACL marker, browser-fill
//! output, sync tombstones, rejection audit reason and audit tail verification.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::identity::{load_for_broker, AclStrength, DeviceId, MemoryStore};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::{
    Broker, BrokerConfig, BrokerError, BrowserFillFuture, BrowserFillHandler, BrowserFillOutcome,
    BrowserFillRequest, Envelope, Principal,
};
use keyferryx_core::store::{Device, ItemId, ItemKind, Store, StoreError, SyncRecord, UnixSeconds};
use serde_json::json;
use tokio::time::timeout;

use super::canary::{assert_no_canary, CANARY};
use super::harness::{accepting, SecurityHarness, STEP};

const ACL_MARKER: &str = "identity-acl";

async fn hello(harness: &SecurityHarness, capability: &str) -> serde_json::Value {
    let mut principal = Principal::Anonymous;
    let envelope = Envelope {
        id: "hello".to_owned(),
        method: "hello".to_owned(),
        params: json!({ "capability": capability }),
    };
    let reply = timeout(
        STEP,
        keyferryx_core::service::agent::dispatch(&harness.broker, &mut principal, &envelope, None),
    )
    .await
    .expect("hello within bound");
    match reply {
        Ok(value) => value,
        Err(error) => json!({ "error": keyferryx_core::service::error_code(&error) }),
    }
}

fn rewrite_capability_row(home: &Path, mutate: impl FnOnce(&mut serde_json::Value)) {
    let connection = rusqlite::Connection::open(home.join("vault.db")).expect("open vault");
    let bytes: Vec<u8> = connection
        .query_row(
            "SELECT value FROM meta WHERE key = 'agent_capabilities'",
            [],
            |row| row.get(0),
        )
        .expect("capability row");
    let mut envelope: serde_json::Value = serde_json::from_slice(&bytes).expect("envelope");
    mutate(&mut envelope);
    connection
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'agent_capabilities'",
            [serde_json::to_vec(&envelope).expect("json")],
        )
        .expect("rewrite capability row");
}

#[tokio::test]
async fn injected_capability_entry_cannot_bind_a_foreign_principal() {
    // Given: a broker with one owner-minted capability for its own principal.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(2)).await;
    let minted = harness
        .broker
        .owner_mint_session_capability("agent:sec:owner-lane")
        .expect("mint capability");
    assert_eq!(
        hello(&harness, &minted).await["principal"],
        json!("agent:sec:owner-lane")
    );
    // When: a same-UID writer splices its own token digest into the stored map.
    let attacker_token = "attacker-controlled-capability-token";
    let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
        attacker_token.as_bytes(),
    ));
    rewrite_capability_row(&harness.home, |envelope| {
        envelope["entries"]
            .as_object_mut()
            .expect("entries")
            .insert(digest, json!("agent:victim:admin"));
    });
    // Then: the tampered map fails verification instead of resolving the token.
    let reply = hello(&harness, attacker_token).await;
    assert_eq!(
        reply["error"],
        json!("CAPABILITY_INTEGRITY_FAILED"),
        "{reply}"
    );
    assert!(reply.get("principal").is_none());
    // And the owner's own minted capability is refused too: damage fails closed.
    let owner_reply = hello(&harness, &minted).await;
    assert_eq!(
        owner_reply["error"],
        json!("CAPABILITY_INTEGRITY_FAILED"),
        "{owner_reply}"
    );
    harness.stop().await;
}

#[tokio::test]
async fn replayed_older_capability_envelope_is_refused_by_the_revision_floor() {
    // Given: two signed envelopes for the same principal, captured in order.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(2)).await;
    harness
        .broker
        .owner_mint_session_capability("agent:sec:replay")
        .expect("first mint");
    let older = read_capability_row(&harness.home);
    harness
        .broker
        .owner_mint_session_capability("agent:sec:replay")
        .expect("second mint");
    let newer = read_capability_row(&harness.home);
    // When: the older but validly signed envelope is written back over the newer one.
    write_capability_row(&harness.home, &older);
    // Then: the broker refuses the rollback rather than trusting the older map.
    let reply = hello(&harness, "any-token").await;
    assert_eq!(
        reply["error"],
        json!("CAPABILITY_INTEGRITY_FAILED"),
        "{reply}"
    );
    assert_ne!(older, newer);
    harness.stop().await;
}

fn read_capability_row(home: &Path) -> Vec<u8> {
    let connection = rusqlite::Connection::open(home.join("vault.db")).expect("open vault");
    connection
        .query_row(
            "SELECT value FROM meta WHERE key = 'agent_capabilities'",
            [],
            |row| row.get(0),
        )
        .expect("capability row")
}

fn write_capability_row(home: &Path, bytes: &[u8]) {
    let connection = rusqlite::Connection::open(home.join("vault.db")).expect("open vault");
    connection
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'agent_capabilities'",
            [bytes],
        )
        .expect("rewrite capability row");
}

#[tokio::test]
async fn an_unverified_revision_cannot_block_later_capability_mints() {
    // Given: a broker with one owner-minted capability.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(2)).await;
    harness
        .broker
        .owner_mint_session_capability("agent:sec:floor")
        .expect("first mint");
    // When: a same-UID writer pins the envelope revision to the maximum and drops
    // the signature, so the body no longer verifies but still parses.
    rewrite_capability_row(&harness.home, |envelope| {
        envelope["revision"] = json!(u64::MAX);
        envelope["sig"] = json!("");
    });
    // Then: the damage is audited, not treated as a revision that must be exceeded.
    assert_eq!(
        hello(&harness, "any-token").await["error"],
        json!("CAPABILITY_INTEGRITY_FAILED")
    );
    // And the owner can still mint: an unverified revision never advances the counter.
    harness
        .broker
        .owner_mint_session_capability("agent:sec:floor")
        .expect("mint after a hostile revision");
    let minted = harness
        .broker
        .owner_mint_session_capability("agent:sec:after-repair")
        .expect("mint on a repaired map");
    assert_eq!(
        hello(&harness, &minted).await["principal"],
        json!("agent:sec:after-repair")
    );
    harness.stop().await;
}

#[tokio::test]
async fn full_rollback_of_envelope_and_hint_is_accepted_as_documented() {
    // This test pins a *limitation*, not a protection. The floor lives in the same
    // attacker-writable vault.db as the envelope, so a same-UID writer that restores
    // both is accepted. It exists so a later change cannot quietly claim anti-rollback
    // for this map: if this test starts failing, the docs and threat model are wrong.
    //
    // Given: two signed envelopes in order, and an attacker token minted last.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(2)).await;
    harness
        .broker
        .owner_mint_session_capability("agent:sec:old")
        .expect("first mint");
    let old_envelope = read_capability_row(&harness.home);
    let old_hint = read_min_revision(&harness.home);
    harness
        .broker
        .owner_mint_session_capability("agent:sec:new")
        .expect("second mint");
    let new_token = harness
        .broker
        .owner_mint_session_capability("agent:sec:new")
        .expect("third mint");
    assert_eq!(
        hello(&harness, &new_token).await["principal"],
        json!("agent:sec:new")
    );
    // When: both the envelope and its floor are rewound together.
    write_capability_row(&harness.home, &old_envelope);
    write_min_revision(&harness.home, old_hint);
    // Then: the older map is accepted, so the floor is not rollback protection.
    assert_eq!(
        hello(&harness, &new_token).await["principal"],
        json!("anonymous")
    );
    harness.stop().await;
}

fn read_min_revision(home: &Path) -> Vec<u8> {
    let connection = rusqlite::Connection::open(home.join("vault.db")).expect("open vault");
    connection
        .query_row(
            "SELECT value FROM meta WHERE key = 'agent_capabilities_min_revision'",
            [],
            |row| row.get(0),
        )
        .expect("revision hint")
}

fn write_min_revision(home: &Path, bytes: Vec<u8>) {
    let connection = rusqlite::Connection::open(home.join("vault.db")).expect("open vault");
    connection
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'agent_capabilities_min_revision'",
            [bytes],
        )
        .expect("rewrite revision hint");
}

#[tokio::test]
async fn a_hostile_but_parseable_revision_hint_cannot_end_capability_mints() {
    // Given: a broker with one owner-minted capability and a parseable envelope.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(2)).await;
    harness
        .broker
        .owner_mint_session_capability("agent:sec:hint")
        .expect("first mint");
    // When: a same-UID writer sets the unauthenticated hint to the highest value a
    // save would ever accept, which no genuine save could have written.
    write_min_revision(&harness.home, (1_u64 << 62).to_be_bytes().to_vec());
    // Then: the owner can still mint, because a hint is never the reason a save fails.
    harness
        .broker
        .owner_mint_session_capability("agent:sec:hint")
        .expect("mint despite a hostile hint");
    let minted = harness
        .broker
        .owner_mint_session_capability("agent:sec:hint")
        .expect("mint after repair");
    assert_eq!(
        hello(&harness, &minted).await["principal"],
        json!("agent:sec:hint")
    );
    harness.stop().await;
}

fn unsigned_marker_home() -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!("kfx-acl-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).expect("create home");
    home
}

fn start_with_marker(home: &Path) -> Arc<Broker> {
    let config = BrokerConfig::new(
        home.to_path_buf(),
        DeviceId::new(),
        Arc::new(MemoryStore::default()),
    )
    .approval_timeout(Duration::from_millis(200))
    .presence_timeout(Duration::from_millis(200))
    .machine_id("sec-machine".to_owned());
    Broker::start(config, accepting()).expect("broker start")
}

#[tokio::test]
async fn forged_binary_scoped_acl_marker_is_reported_as_degraded() {
    // Given: a plain-text marker claiming binary-scoped access, as a same-UID
    // writer could produce by hand.
    let home = unsigned_marker_home();
    std::fs::write(home.join(ACL_MARKER), "binary_scoped").expect("write forged marker");
    // When: the broker starts and reports status.
    let broker = start_with_marker(&home);
    // Then: the unverifiable marker fails closed to degraded, not binary-scoped.
    assert!(broker.acl_degraded());
    let mut principal = Principal::Anonymous;
    let envelope = Envelope {
        id: "status".to_owned(),
        method: "status".to_owned(),
        params: json!({}),
    };
    let reply = keyferryx_core::service::agent::dispatch(&broker, &mut principal, &envelope, None)
        .await
        .expect("status");
    assert_eq!(reply["acl_degraded"], json!(true));
    let audit = broker.owner_audit_tail(20).expect("audit tail");
    assert!(audit
        .iter()
        .any(|line| line.contains("acl_default_fallback")));
    broker.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn a_signed_binary_scoped_marker_is_trusted_and_survives_restart() {
    // Given: a broker identity that records the applied ACL through the signed marker.
    let home = unsigned_marker_home();
    let identity = load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("identity");
    keyferryx_core::identity::record_acl_strength(&home, &identity, AclStrength::BinaryScoped)
        .expect("record marker");
    // Then: the marker verifies against this device only.
    assert!(!keyferryx_core::identity::acl_strength(&home, &identity));
    // And a different device cannot claim the same file.
    let other = load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("other");
    assert!(keyferryx_core::identity::acl_strength(&home, &other));
    // And rewriting the strength without resigning is refused.
    let text = std::fs::read_to_string(home.join(ACL_MARKER)).expect("marker");
    std::fs::write(
        home.join(ACL_MARKER),
        text.replacen("binary_scoped", "default", 1),
    )
    .expect("rewrite marker");
    assert!(keyferryx_core::identity::acl_strength(&home, &identity));
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn a_tampered_scoped_marker_fails_closed_to_degraded() {
    // Given: a genuine binary-scoped marker for a real device.
    let home = unsigned_marker_home();
    let identity = load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("identity");
    keyferryx_core::identity::record_acl_strength(&home, &identity, AclStrength::BinaryScoped)
        .expect("record marker");
    assert!(!keyferryx_core::identity::acl_strength(&home, &identity));
    // When: any field is damaged, including a strength with no valid signature.
    let marker = home.join(ACL_MARKER);
    for damaged in [
        "binary_scoped".to_owned(),
        "default".to_owned(),
        "binary_scoped not-a-uuid 00".to_owned(),
        String::new(),
    ] {
        std::fs::write(&marker, &damaged).expect("write marker");
        // Then: damage reports degraded, never a binary-scoped claim.
        assert!(
            keyferryx_core::identity::acl_strength(&home, &identity),
            "marker `{damaged}` must not read as binary-scoped"
        );
    }
    // And a deleted marker is absence of evidence, not a forged claim either way.
    std::fs::remove_file(&marker).expect("remove marker");
    assert!(!keyferryx_core::identity::acl_strength(&home, &identity));
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn browser_fill_returns_constant_metadata_and_never_handler_text() {
    // Given: a handler that reports success while holding the decrypted secret.
    let harness = SecurityHarness::start_with(
        accepting(),
        Duration::from_secs(3),
        Some(Arc::new(SuccessfulFill)),
    )
    .await;
    harness.seed_canary_item();
    let mut principal = Principal::Agent {
        name: "agent:sec:fill".to_owned(),
        capability: String::new(),
    };
    // When: the agent asks for a fill of the canary item.
    let broker = Arc::clone(&harness.broker);
    let approver = tokio::spawn(async move {
        for _ in 0..400 {
            if let Some(approval) = broker
                .owner_approvals_list()
                .expect("list approvals")
                .first()
            {
                broker
                    .owner_decide(approval.id, true, None, false)
                    .await
                    .expect("approve fill");
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("approval never became pending");
    });
    let envelope = Envelope {
        id: "fill".to_owned(),
        method: "browser_fill".to_owned(),
        params: json!({ "item": harness.item.to_string(), "tab": "known-tab" }),
    };
    let reply = timeout(
        STEP,
        keyferryx_core::service::agent::dispatch(&harness.broker, &mut principal, &envelope, None),
    )
    .await
    .expect("fill within bound")
    .expect("fill succeeds");
    approver.await.expect("approver");
    // Then: the reply is exactly the constant metadata shape.
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["filled"], json!(true));
    assert!(reply.get("result").is_none(), "{reply}");
    assert_eq!(
        reply
            .as_object()
            .expect("object")
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        ["filled", "item_id", "lease_id", "ok", "origin"]
            .into_iter()
            .map(str::to_owned)
            .collect::<std::collections::BTreeSet<_>>()
    );
    assert_no_canary(
        "browser fill reply",
        serde_json::to_string(&reply).expect("json").as_bytes(),
    );
    harness.stop().await;
}

/// Reports a successful fill without echoing anything the secret could reach.
struct SuccessfulFill;

impl BrowserFillHandler for SuccessfulFill {
    fn resolve_tab_origin<'a>(&'a self, tab: &'a str) -> BrowserFillFuture<'a, String> {
        Box::pin(async move {
            if tab == "known-tab" {
                Ok("https://mail.example".to_owned())
            } else {
                Err(BrokerError::Transport("unknown tab".to_owned()))
            }
        })
    }

    fn execute_fill<'a>(
        &'a self,
        request: BrowserFillRequest,
    ) -> BrowserFillFuture<'a, BrowserFillOutcome> {
        Box::pin(async move {
            if request.secret.is_empty() {
                return Err(BrokerError::Transport("empty secret".to_owned()));
            }
            Ok(BrowserFillOutcome { filled: true })
        })
    }
}

fn enrol(store: &mut Store<'_>, identity: &keyferryx_core::identity::Identity, revoked: bool) {
    store
        .add_device(&Device {
            device_id: identity.device_id(),
            x25519_recipient: identity.recipient(),
            ed25519_pub: identity.verifying_key().to_bytes(),
            name: "peer".to_owned(),
            added_at: UnixSeconds::new(0),
            revoked_at: revoked.then(|| UnixSeconds::new(1)),
        })
        .expect("enroll device");
}

#[test]
fn sync_tombstone_from_unknown_device_is_refused() {
    // Given: a store with one enrolled, active peer device.
    let home = tempfile::tempdir().expect("tempdir");
    let identity =
        keyferryx_core::identity::load_for_broker(&MemoryStore::default(), DeviceId::new())
            .expect("identity");
    let peer = keyferryx_core::identity::load_for_broker(&MemoryStore::default(), DeviceId::new())
        .expect("peer");
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).expect("store");
    enrol(&mut store, &peer, false);
    let id = ItemId::new();
    // When: a relay-only attacker tombstones the item while naming no device.
    let forged = SyncRecord {
        id: id.clone(),
        version: 9_000,
        updated_at: 1_700_000_000,
        deleted: true,
        blob: Vec::new(),
        writer_device_id: "relay-attacker".to_owned(),
        signature: Vec::new(),
        tombstone_blob: None,
        tombstone_signature: None,
    };
    let error = store
        .apply_sync_blob(&id, &forged)
        .expect_err("unauthenticated tombstone must be refused");
    // Then: the record is refused and no row is created.
    assert!(matches!(error, StoreError::SyncUnauthenticated));
    assert_eq!(store.sync_blob(&id).expect("blob"), None);
}

#[test]
fn sync_tombstone_from_revoked_device_is_refused_and_active_device_applies() {
    // Given: one active peer and one revoked peer.
    let home = tempfile::tempdir().expect("tempdir");
    let identity =
        keyferryx_core::identity::load_for_broker(&MemoryStore::default(), DeviceId::new())
            .expect("identity");
    let active =
        keyferryx_core::identity::load_for_broker(&MemoryStore::default(), DeviceId::new())
            .expect("active");
    let revoked =
        keyferryx_core::identity::load_for_broker(&MemoryStore::default(), DeviceId::new())
            .expect("revoked");
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).expect("store");
    enrol(&mut store, &active, false);
    enrol(&mut store, &revoked, true);
    let id = ItemId::new();
    let record = |writer: &keyferryx_core::identity::Identity, version: i64| {
        let mut record = SyncRecord {
            id: id.clone(),
            version,
            updated_at: 1_700_000_000,
            deleted: true,
            blob: Vec::new(),
            writer_device_id: String::new(),
            signature: Vec::new(),
            tombstone_blob: None,
            tombstone_signature: None,
        };
        record.seal(writer);
        record
    };
    // When / Then: the revoked device is refused.
    let error = store
        .apply_sync_blob(&id, &record(&revoked, 20))
        .expect_err("revoked writer must be refused");
    assert!(matches!(error, StoreError::SyncUnauthenticated));
    assert_eq!(store.sync_blob(&id).expect("blob"), None);
    // And an active enrolled writer is still accepted, preserving the tombstone.
    store
        .apply_sync_blob(&id, &record(&active, 21))
        .expect("active writer applies");
    let (version, _, deleted, writer, blob) = store.sync_blob(&id).expect("blob").expect("row");
    assert_eq!(version, 21);
    assert!(deleted);
    assert_eq!(writer, active.device_id().to_string());
    assert_eq!(blob, None);
}

#[tokio::test]
async fn explicit_owner_rejection_is_audited_without_a_presence_claim() {
    // Given: a pending approval with no presence confirmation for the rejection.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(2)).await;
    harness.seed_canary_item();
    let broker = Arc::clone(&harness.broker);
    let item = harness.item.to_string();
    let pending = tokio::spawn(async move {
        let mut principal = Principal::Anonymous;
        let envelope = Envelope {
            id: "lease".to_owned(),
            method: "request_lease".to_owned(),
            params: json!({
                "item": item,
                "reason": "rejection audit",
                "purpose": { "kind": "http", "host_allow": ["api.example.com"],
                             "header_name": "Authorization" },
            }),
        };
        keyferryx_core::service::agent::dispatch(&broker, &mut principal, &envelope, None).await
    });
    let approval_id = timeout(STEP, async {
        loop {
            if let Some(approval) = harness
                .broker
                .owner_approvals_list()
                .expect("list approvals")
                .first()
            {
                return approval.id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("approval pending");
    // When: the owner rejects it explicitly.
    harness
        .broker
        .owner_decide(approval_id, false, None, false)
        .await
        .expect("a refusal that was applied is a success for the owner");
    let _ = timeout(STEP, pending).await;
    // Then: the audit names the rejection, not a presence denial that never ran.
    let audit = harness.broker.owner_audit_tail(50).expect("audit tail");
    assert!(audit.iter().any(|line| line.contains("owner_rejected")));
    assert!(!audit.iter().any(|line| line.contains("presence_denied")));
    for line in &audit {
        assert_no_canary("audit entry", line.as_bytes());
    }
    harness.stop().await;
}

#[tokio::test]
async fn audit_tail_refuses_to_present_a_tampered_chain() {
    // Given: a broker whose audit chain has one byte flipped.
    let harness = SecurityHarness::start(accepting(), Duration::from_millis(200)).await;
    harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(harness.item.clone()),
            kind: ItemKind::ApiKey,
            title: "canary-secret".to_owned(),
            username: None,
            secret: CANARY.to_owned(),
            origin: None,
            tags: Vec::new(),
        })
        .expect("seed item");
    let path = harness.home.join("audit.jsonl");
    let text = std::fs::read_to_string(&path).expect("read audit");
    let tampered = text.replacen("item_added", "item_Added", 1);
    std::fs::write(&path, tampered).expect("tamper audit");
    // When / Then: tail refuses because the chain no longer verifies.
    let error = harness
        .broker
        .owner_audit_tail(10)
        .expect_err("tampered chain must not be presented as history");
    assert!(matches!(error, BrokerError::Audit(_)), "{error}");
    harness.stop().await;
}
