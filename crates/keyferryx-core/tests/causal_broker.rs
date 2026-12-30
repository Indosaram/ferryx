//! Integration tests for attested remote approvals, item version resolution/restoration,
//! synced policy application, and head-cap auditing on [`Broker`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use keyferryx_core::lease::{decode_verified, Purpose};
use keyferryx_core::policy::{load_policy, PolicyDecision, PolicyPurposeKind, PolicyRequest};
use keyferryx_core::presence::{Presence, PresenceError, PresenceMethod};
use keyferryx_core::service::agent;
use keyferryx_core::service::grants::GrantLimits;
use keyferryx_core::service::owner::{dispatch_owner, ItemInput};
use keyferryx_core::service::{
    approval_request_digest, Broker, BrokerConfig, BrokerError, Envelope, Principal,
    RemoteAttestation,
};
use keyferryx_core::store::{
    Device, Item, ItemId, ItemKind, MergeApplyOutcome, ResolveMode, SecretString, Store,
    StoreError, SyncRecord, UnixSeconds,
};
use serde_json::json;
use sha2::Digest as _;
use tokio::time::timeout;
use uuid::Uuid;

const STEP: Duration = Duration::from_secs(5);

struct CountingPresence {
    calls: AtomicUsize,
    outcomes: Mutex<VecDeque<Result<PresenceMethod, PresenceError>>>,
}

impl CountingPresence {
    fn new(outcomes: impl IntoIterator<Item = Result<PresenceMethod, PresenceError>>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            outcomes: Mutex::new(outcomes.into_iter().collect()),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Presence for CountingPresence {
    fn confirm(&self, _reason: &str, _timeout: Duration) -> Result<PresenceMethod, PresenceError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.outcomes
            .lock()
            .expect("presence lock")
            .pop_front()
            .unwrap_or(Err(PresenceError::Denied))
    }
}

struct TestBroker {
    _home: tempfile::TempDir,
    keystore: Arc<MemoryStore>,
    device_id: DeviceId,
    presence: Arc<CountingPresence>,
    broker: Arc<Broker>,
}

impl TestBroker {
    fn start(outcomes: impl IntoIterator<Item = Result<PresenceMethod, PresenceError>>) -> Self {
        let home = tempfile::tempdir().expect("tempdir");
        let keystore = Arc::new(MemoryStore::default());
        let device_id = DeviceId::new();
        let presence = Arc::new(CountingPresence::new(outcomes));
        let config = BrokerConfig::new(
            home.path().to_path_buf(),
            device_id,
            Arc::clone(&keystore) as Arc<_>,
        )
        .approval_timeout(Duration::from_secs(5))
        .presence_timeout(Duration::from_secs(2))
        .machine_id("test-machine".to_owned());
        let broker =
            Broker::start(config, Arc::clone(&presence) as Arc<dyn Presence>).expect("broker");
        Self {
            _home: home,
            keystore,
            device_id,
            presence,
            broker,
        }
    }

    fn identity(&self) -> Identity {
        load_for_broker(self.keystore.as_ref(), self.device_id).expect("reload identity")
    }

    fn enroll(&self, peer: &Identity, revoked: bool) {
        let mut store = self.broker.store_for_test().expect("store");
        store
            .add_device(&Device {
                device_id: peer.device_id(),
                x25519_recipient: peer.recipient(),
                ed25519_pub: peer.verifying_key().to_bytes(),
                name: "peer".to_owned(),
                added_at: UnixSeconds::new(0),
                revoked_at: revoked.then(|| UnixSeconds::new(1)),
            })
            .expect("enroll device");
    }

    fn seed_item(&self, title: &str, secret: &str) -> ItemId {
        self.broker
            .owner_item_add(&ItemInput {
                id: None,
                kind: ItemKind::ApiKey,
                title: title.to_owned(),
                username: None,
                secret: secret.to_owned(),
                origin: Some("https://api.example.test".to_owned()),
                tags: vec!["ops".to_owned()],
            })
            .expect("seed item")
    }
}

fn new_peer() -> Identity {
    load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("peer identity")
}

async fn wait_for_pending_approval(
    broker: &Arc<Broker>,
    watch: &mut tokio::sync::watch::Receiver<u64>,
) -> keyferryx_core::service::protocol::ApprovalInfo {
    loop {
        if let Some(info) = broker
            .owner_approvals_list()
            .expect("approvals")
            .into_iter()
            .next()
        {
            return info;
        }
        timeout(STEP, watch.changed())
            .await
            .expect("approval notification within timeout")
            .expect("approval watch alive");
    }
}

#[tokio::test]
async fn owner_decide_attested_approves_with_signed_interpreter_and_ttl() {
    // Given a broker with one seeded item, an enrolled remote approver, and an interpreter path.
    let harness = TestBroker::start([Ok(PresenceMethod::Scripted)]);
    let approver = new_peer();
    harness.enroll(&approver, false);
    let item_id = harness.seed_item("deploy-key", "CANARY-attested-secret");

    let bin_dir = tempfile::tempdir().expect("bin dir");
    let sh_path = bin_dir.path().join("sh");
    std::fs::write(&sh_path, b"#!/bin/sh\n").expect("write mock interpreter");
    let sh_str = sh_path.to_string_lossy().into_owned();

    let calls_before = harness.presence.calls();

    // Case 1: remote attestation with interpreter_approved = false refuses interpreter exec.
    let mut watch = harness.broker.subscribe_approvals();
    let pending_1 = tokio::spawn({
        let broker = Arc::clone(&harness.broker);
        let item = item_id.to_string();
        let sh_str = sh_str.clone();
        async move {
            let mut principal = Principal::Anonymous;
            let req = Envelope {
                id: "req-1".to_owned(),
                method: "request_lease".to_owned(),
                params: json!({
                    "item": item,
                    "reason": "run shell",
                    "purpose": {
                        "kind": "exec",
                        "program_path": sh_str,
                        "interpreter": true,
                        "argv_template": [],
                        "env_name": "KEYFERRYX_SECRET"
                    }
                }),
            };
            agent::dispatch(&broker, &mut principal, &req, None).await
        }
    });
    let info_1 = wait_for_pending_approval(&harness.broker, &mut watch).await;
    let digest_1 = approval_request_digest(&info_1);
    let unack = RemoteAttestation::sign(&approver, info_1.id, digest_1, false, Some(180));
    let err = harness
        .broker
        .owner_decide_attested(info_1.id, digest_1, &unack)
        .await
        .expect_err("unacknowledged interpreter must be refused");
    assert!(matches!(err, BrokerError::InterpreterRefused));
    let agent_res_1 = timeout(STEP, pending_1)
        .await
        .expect("task 1 finished")
        .expect("task 1 join");
    assert!(matches!(agent_res_1, Err(BrokerError::InterpreterRefused)));
    assert_eq!(
        harness.presence.calls(),
        calls_before,
        "owner_decide_attested must never call Presence::confirm"
    );

    // Case 2: remote attestation signing interpreterApproved = true and ttl = 180s succeeds.
    let mut watch_2 = harness.broker.subscribe_approvals();
    let pending_2 = tokio::spawn({
        let broker = Arc::clone(&harness.broker);
        let item = item_id.to_string();
        async move {
            let mut principal = Principal::Anonymous;
            let req = Envelope {
                id: "req-2".to_owned(),
                method: "request_lease".to_owned(),
                params: json!({
                    "item": item,
                    "reason": "run shell approved",
                    "purpose": {
                        "kind": "exec",
                        "program_path": sh_str,
                        "interpreter": true,
                        "argv_template": [],
                        "env_name": "KEYFERRYX_SECRET"
                    }
                }),
            };
            agent::dispatch(&broker, &mut principal, &req, None).await
        }
    });
    let info_2 = wait_for_pending_approval(&harness.broker, &mut watch_2).await;
    let digest_2 = approval_request_digest(&info_2);
    let attested = RemoteAttestation::sign(&approver, info_2.id, digest_2, true, Some(180));

    // Verify JSON roundtrip uses camelCase (`interpreterApproved`, `ttl`, base64 fields).
    let wire = serde_json::to_value(&attested).expect("serialize attestation");
    assert_eq!(wire["interpreterApproved"], json!(true));
    assert_eq!(wire["ttl"], json!(180));
    assert!(wire["requestDigest"].is_string());
    assert!(wire["signature"].is_string());
    let roundtripped: RemoteAttestation =
        serde_json::from_value(wire).expect("deserialize attestation");
    assert_eq!(roundtripped, attested);

    harness
        .broker
        .owner_decide_attested(info_2.id, digest_2, &roundtripped)
        .await
        .expect("attested approval succeeds");
    assert_eq!(
        harness.presence.calls(),
        calls_before,
        "owner_decide_attested must never call Presence::confirm"
    );

    let grant_val = timeout(STEP, pending_2)
        .await
        .expect("task 2 finished")
        .expect("task 2 join")
        .expect("lease granted");
    let token = grant_val["token"].as_str().expect("lease token");
    let store = harness.broker.store_for_test().expect("store");
    let leases = harness
        .broker
        .lease_state_for_test(&store)
        .expect("lease state");
    let verified = decode_verified(token, &leases).expect("verify lease");
    assert!(matches!(
        verified.purpose,
        Purpose::Exec {
            interpreter_approved: true,
            ..
        }
    ));
    assert_eq!(verified.expires_at - verified.issued_at, 180);

    // Replaying the exact same valid attestation must be refused.
    let replay = harness
        .broker
        .owner_decide_attested(info_2.id, digest_2, &attested)
        .await
        .expect_err("replay must fail");
    assert!(matches!(replay, BrokerError::BadRequest(_)));

    // Audit trail records `remote_attested` and verifies cleanly.
    let tail = harness.broker.owner_audit_tail(20).expect("audit tail");
    assert!(tail.iter().any(|line| line.contains("remote_attested")));
    harness.broker.owner_audit_verify().expect("audit verify");
    harness.broker.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn owner_decide_attested_rejects_tampered_fields_wrong_digest_revoked_and_non_approval() {
    let harness = TestBroker::start([Ok(PresenceMethod::Scripted)]);
    let active_peer = new_peer();
    let revoked_peer = new_peer();
    let stranger = new_peer();
    let self_identity = harness.identity();
    harness.enroll(&active_peer, false);
    harness.enroll(&revoked_peer, true);
    let item_id = harness.seed_item("http-token", "CANARY-http-secret");
    let calls_before = harness.presence.calls();

    // Non-approval action / unknown approval id is refused.
    let bogus_id = Uuid::new_v4();
    let bogus_digest = [7_u8; 32];
    let bogus_att = RemoteAttestation::sign(&active_peer, bogus_id, bogus_digest, false, Some(60));
    assert!(matches!(
        harness
            .broker
            .owner_decide_attested(bogus_id, bogus_digest, &bogus_att)
            .await,
        Err(BrokerError::BadRequest(_))
    ));

    // Neither owner socket nor agent socket exposes `owner_decide_attested`.
    for method in ["owner_decide_attested", "approvals.decide_attested"] {
        let env = Envelope {
            id: "bad".to_owned(),
            method: method.to_owned(),
            params: json!({}),
        };
        assert!(matches!(
            dispatch_owner(&harness.broker, &env).await,
            Err(BrokerError::MethodNotAvailable)
        ));
        let mut principal = Principal::Anonymous;
        assert!(matches!(
            agent::dispatch(&harness.broker, &mut principal, &env, None).await,
            Err(BrokerError::MethodNotAvailable)
        ));
    }

    // Spawn a real pending HTTP lease approval.
    let mut watch = harness.broker.subscribe_approvals();
    let pending = tokio::spawn({
        let broker = Arc::clone(&harness.broker);
        let item = item_id.to_string();
        async move {
            let mut principal = Principal::Anonymous;
            let req = Envelope {
                id: "http-req".to_owned(),
                method: "request_lease".to_owned(),
                params: json!({
                    "item": item,
                    "reason": "call api",
                    "purpose": {
                        "kind": "http",
                        "host_allow": ["api.example.test"],
                        "header_name": "Authorization"
                    }
                }),
            };
            agent::dispatch(&broker, &mut principal, &req, None).await
        }
    });
    let info = wait_for_pending_approval(&harness.broker, &mut watch).await;
    let digest = approval_request_digest(&info);
    let valid = RemoteAttestation::sign(&active_peer, info.id, digest, false, Some(600));

    // 1. Wrong request_digest argument.
    let mut bad_digest = digest;
    bad_digest[0] ^= 1;
    assert!(matches!(
        harness
            .broker
            .owner_decide_attested(info.id, bad_digest, &valid)
            .await,
        Err(BrokerError::Denied)
    ));

    // 2. Attestation signed over wrong digest.
    let wrong_digest_att =
        RemoteAttestation::sign(&active_peer, info.id, bad_digest, false, Some(600));
    assert!(matches!(
        harness
            .broker
            .owner_decide_attested(info.id, digest, &wrong_digest_att)
            .await,
        Err(BrokerError::Denied)
    ));

    // 3. Tampered interpreter_approved after signing.
    let mut tampered_interp = valid.clone();
    tampered_interp.interpreter_approved = true;
    assert!(matches!(
        harness
            .broker
            .owner_decide_attested(info.id, digest, &tampered_interp)
            .await,
        Err(BrokerError::Unauthorized)
    ));

    // 4. Tampered ttl after signing.
    let mut tampered_ttl = valid.clone();
    tampered_ttl.ttl = Some(3600);
    assert!(matches!(
        harness
            .broker
            .owner_decide_attested(info.id, digest, &tampered_ttl)
            .await,
        Err(BrokerError::Unauthorized)
    ));

    // 5. Signed by unenrolled stranger.
    let stranger_att = RemoteAttestation::sign(&stranger, info.id, digest, false, Some(600));
    assert!(matches!(
        harness
            .broker
            .owner_decide_attested(info.id, digest, &stranger_att)
            .await,
        Err(BrokerError::Unauthorized)
    ));

    // 6. Signed by revoked peer.
    let revoked_att = RemoteAttestation::sign(&revoked_peer, info.id, digest, false, Some(600));
    assert!(matches!(
        harness
            .broker
            .owner_decide_attested(info.id, digest, &revoked_att)
            .await,
        Err(BrokerError::Unauthorized)
    ));

    // 7. Self-attestation by the broker's own key is refused.
    let self_att = RemoteAttestation::sign(&self_identity, info.id, digest, false, Some(600));
    assert!(matches!(
        harness
            .broker
            .owner_decide_attested(info.id, digest, &self_att)
            .await,
        Err(BrokerError::Unauthorized)
    ));

    // 8. Signed invalid TTL (0 seconds).
    let zero_ttl_att = RemoteAttestation::sign(&active_peer, info.id, digest, false, Some(0));
    assert!(matches!(
        harness
            .broker
            .owner_decide_attested(info.id, digest, &zero_ttl_att)
            .await,
        Err(BrokerError::Lease(_))
    ));

    // Pending approval survived all bad attempts; valid attestation now succeeds.
    harness
        .broker
        .owner_decide_attested(info.id, digest, &valid)
        .await
        .expect("valid attestation approves pending request");
    assert_eq!(harness.presence.calls(), calls_before);

    let grant = timeout(STEP, pending)
        .await
        .expect("pending finished")
        .expect("join")
        .expect("approved");
    let token = grant["token"].as_str().expect("token");
    let store = harness.broker.store_for_test().expect("store");
    let leases = harness.broker.lease_state_for_test(&store).expect("leases");
    let verified = decode_verified(token, &leases).expect("verify");
    assert_eq!(verified.expires_at - verified.issued_at, 600);

    harness.broker.owner_audit_verify().expect("audit verify");
    harness.broker.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn owner_item_versions_resolve_one_and_both_and_restore() {
    // Scripted presence: add(1), add(2), resolve-denied(3), resolve-one(4), resolve-both(5),
    // restore-denied(6), restore-ok(7), reveal(8), reveal(9).
    let harness = TestBroker::start([
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
        Err(PresenceError::Denied),
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
        Err(PresenceError::Denied),
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
        Ok(PresenceMethod::Scripted),
    ]);
    let peer = new_peer();
    harness.enroll(&peer, false);
    let broker_id = harness.identity();
    let recipients = vec![broker_id.recipient(), peer.recipient()];

    // Seed two items (one for ResolveMode::One, one for ResolveMode::Both + Restore).
    let id_one = harness.seed_item("base-one", "CANARY-one-a");
    let id_both = harness.seed_item("base-both", "CANARY-both-a");

    // Create concurrent conflicting edits on peer for both items.
    let peer_home = tempfile::tempdir().expect("peer home");
    let mut peer_store = Store::open(peer_home.path(), &peer, &recipients).expect("peer store");
    peer_store
        .add_device(&Device {
            device_id: broker_id.device_id(),
            x25519_recipient: broker_id.recipient(),
            ed25519_pub: broker_id.verifying_key().to_bytes(),
            name: "broker".to_owned(),
            added_at: UnixSeconds::new(0),
            revoked_at: None,
        })
        .expect("enroll broker on peer");

    for (item_id, peer_title, peer_secret) in [
        (&id_one, "peer-one", "CANARY-one-b"),
        (&id_both, "peer-both", "CANARY-both-b"),
    ] {
        // Export broker's v1 to peer, then edit on peer without telling broker.
        let broker_row = harness
            .broker
            .store_for_test()
            .unwrap()
            .sync_row(item_id)
            .unwrap()
            .unwrap();
        let mut from_broker = SyncRecord {
            id: broker_row.id,
            version: broker_row.version,
            updated_at: broker_row.updated_at,
            deleted: broker_row.deleted,
            blob: broker_row.blob.unwrap(),
            writer_device_id: String::new(),
            signature: Vec::new(),
            tombstone_blob: None,
            tombstone_signature: None,
        };
        from_broker.seal(&broker_id);
        peer_store.merge_apply(&from_broker).unwrap();

        let mut peer_edited = peer_store.get(item_id).unwrap().item;
        peer_edited.title = peer_title.to_owned();
        peer_edited.secret = SecretString::new(peer_secret.to_owned());
        peer_store.update(&peer_edited).unwrap();

        // Concurrently edit on broker's store directly (bypassing presence script).
        let mut broker_store = harness.broker.store_for_test().unwrap();
        let mut broker_edited = broker_store.get(item_id).unwrap().item;
        broker_edited.title = format!("{peer_title}-local");
        broker_store.update(&broker_edited).unwrap();
        drop(broker_store);

        let peer_row = peer_store.sync_row(item_id).unwrap().unwrap();
        let mut from_peer = SyncRecord {
            id: peer_row.id,
            version: peer_row.version,
            updated_at: peer_row.updated_at,
            deleted: false,
            blob: peer_row.blob.unwrap(),
            writer_device_id: String::new(),
            signature: Vec::new(),
            tombstone_blob: None,
            tombstone_signature: None,
        };
        from_peer.seal(&peer);
        assert_eq!(
            harness.broker.merge_apply(&from_peer).unwrap(),
            MergeApplyOutcome::Resealed
        );
    }

    // `owner_item_versions` returns metadata only (no secrets) and shows both heads.
    let versions_one = harness.broker.owner_item_versions(&id_one).unwrap();
    assert_eq!(versions_one.len(), 2);
    let versions_json = serde_json::to_string(&versions_one).unwrap();
    assert!(!versions_json.contains("CANARY-one-a"));
    assert!(!versions_json.contains("CANARY-one-b"));

    // Presence denial blocks `owner_item_resolve`.
    let keep_one_rev = versions_one
        .iter()
        .find(|v| v.title.as_deref() == Some("peer-one"))
        .unwrap()
        .rev;
    assert!(matches!(
        harness
            .broker
            .owner_item_resolve(&id_one, keep_one_rev, ResolveMode::One),
        Err(BrokerError::Presence(PresenceError::Denied))
    ));
    assert_eq!(
        harness.broker.owner_item_versions(&id_one).unwrap().len(),
        2
    );

    // `owner_item_resolve(..., ResolveMode::One)` via `dispatch_owner` keeps only the chosen rev.
    let resolved_one = dispatch_owner(
        &harness.broker,
        &Envelope {
            id: "res-1".to_owned(),
            method: "item.resolve".to_owned(),
            params: json!({
                "id": id_one.to_string(),
                "rev": keep_one_rev.to_string(),
                "mode": "one",
            }),
        },
    )
    .await
    .expect("resolve one");
    assert_eq!(resolved_one["createdIds"], json!([]));
    let after_one = harness.broker.owner_item_versions(&id_one).unwrap();
    assert_eq!(after_one.len(), 1);
    assert_eq!(after_one[0].rev, keep_one_rev);

    // `owner_item_resolve(..., ResolveMode::Both)` keeps chosen rev and splits the other into a new item.
    let versions_both = harness.broker.owner_item_versions(&id_both).unwrap();
    assert_eq!(versions_both.len(), 2);
    let keep_both_rev = versions_both
        .iter()
        .find(|v| v.title.as_deref() == Some("peer-both-local"))
        .unwrap()
        .rev;
    let outcome_both = harness
        .broker
        .owner_item_resolve(&id_both, keep_both_rev, ResolveMode::Both)
        .expect("resolve both");
    assert_eq!(outcome_both.kept_id, id_both);
    assert_eq!(outcome_both.created_ids.len(), 1);
    let split_id = outcome_both.created_ids[0].clone();
    assert_eq!(
        harness.broker.owner_item_versions(&id_both).unwrap().len(),
        1
    );
    assert_eq!(
        harness.broker.owner_item_versions(&split_id).unwrap().len(),
        1
    );

    // Delete `id_both` via a higher-version legacy tombstone and verify `owner_item_restore`.
    let mut legacy_tomb = SyncRecord {
        id: id_both.clone(),
        version: outcome_both.version + 10,
        updated_at: 1_800_000_000,
        deleted: true,
        blob: Vec::new(),
        writer_device_id: String::new(),
        signature: Vec::new(),
        tombstone_blob: None,
        tombstone_signature: None,
    };
    legacy_tomb.seal(&peer);
    assert_eq!(
        harness.broker.merge_apply(&legacy_tomb).unwrap(),
        MergeApplyOutcome::Stored
    );
    let restorable = dispatch_owner(
        &harness.broker,
        &Envelope {
            id: "ver-rest".to_owned(),
            method: "item.versions".to_owned(),
            params: json!({ "id": id_both.to_string() }),
        },
    )
    .await
    .expect("versions for deleted restorable item");
    assert_eq!(restorable.as_array().unwrap().len(), 1);
    assert_eq!(restorable[0]["deleted"], json!(true));
    assert_eq!(restorable[0]["restorable"], json!(true));
    let restore_rev_str = restorable[0]["rev"].as_str().unwrap().to_owned();

    // Presence denial blocks `owner_item_restore`.
    assert!(matches!(
        harness
            .broker
            .owner_item_restore(&id_both, restore_rev_str.parse().unwrap()),
        Err(BrokerError::Presence(PresenceError::Denied))
    ));

    // Approved `item.restore` restores with a fresh rev.
    let restored = dispatch_owner(
        &harness.broker,
        &Envelope {
            id: "restore-ok".to_owned(),
            method: "item.restore".to_owned(),
            params: json!({
                "id": id_both.to_string(),
                "rev": restore_rev_str,
            }),
        },
    )
    .await
    .expect("restore succeeds");
    assert_eq!(restored["ok"], json!(true));

    let after_restore = harness.broker.owner_item_versions(&id_both).unwrap();
    assert_eq!(after_restore.len(), 1);
    assert!(!after_restore[0].deleted);
    assert_ne!(after_restore[0].rev.to_string(), restore_rev_str);

    // Confirm both secrets survived (restored original and split copy from ResolveMode::Both).
    assert_eq!(
        harness.broker.owner_reveal(&id_both).unwrap().as_str(),
        "CANARY-both-a"
    );
    assert_eq!(
        harness.broker.owner_reveal(&split_id).unwrap().as_str(),
        "CANARY-both-b"
    );

    let audit = harness.broker.owner_audit_tail(50).unwrap();
    assert!(audit.iter().any(|line| line.contains("item_resolved")));
    assert!(audit.iter().any(|line| line.contains("item_restored")));
    harness.broker.owner_audit_verify().unwrap();
    harness.broker.shutdown().await.unwrap();
}

#[tokio::test]
async fn apply_synced_policy_resigns_updates_live_policy_audits_and_unreachable_via_dispatch_owner()
{
    // Given a broker whose presence always denies (proving zero presence calls).
    let harness = TestBroker::start(std::iter::empty());
    let active_peer = new_peer();
    let revoked_peer = new_peer();
    let stranger = new_peer();
    harness.enroll(&active_peer, false);
    harness.enroll(&revoked_peer, true);

    let allow_toml = r#"
[[rule]]
match = { principal = "*", machine = "*", item = "*", purpose = "http" }
action = "allow"
ttl = "10m"
max_uses = 17
"#;

    // 1. Must NOT be reachable through `dispatch_owner` or `agent::dispatch`.
    for method in ["policy.apply_synced", "apply_synced_policy"] {
        let env = Envelope {
            id: "sync-pol".to_owned(),
            method: method.to_owned(),
            params: json!({ "toml": allow_toml, "signer": active_peer.device_id().to_string() }),
        };
        assert!(matches!(
            dispatch_owner(&harness.broker, &env).await,
            Err(BrokerError::MethodNotAvailable)
        ));
        let mut principal = Principal::Anonymous;
        assert!(matches!(
            agent::dispatch(&harness.broker, &mut principal, &env, None).await,
            Err(BrokerError::MethodNotAvailable)
        ));
    }

    // 2. Unenrolled and revoked signers are refused.
    assert!(matches!(
        harness
            .broker
            .apply_synced_policy(allow_toml, stranger.device_id()),
        Err(BrokerError::Store(StoreError::SyncUnauthenticated))
    ));
    assert!(matches!(
        harness
            .broker
            .apply_synced_policy(allow_toml, revoked_peer.device_id()),
        Err(BrokerError::Store(StoreError::SyncUnauthenticated))
    ));

    // 3. Invalid TOML is refused before updating live policy.
    assert!(matches!(
        harness
            .broker
            .apply_synced_policy("not valid = [toml", active_peer.device_id()),
        Err(BrokerError::Policy(_))
    ));

    let req = PolicyRequest {
        principal: "agent:test".to_owned(),
        machine: "test-machine".to_owned(),
        item_id: Uuid::new_v4(),
        item_tags: Vec::new(),
        purpose_kind: PolicyPurposeKind::Http,
        is_interpreter_exec: false,
    };
    assert!(matches!(
        harness.broker.evaluate_policy(&req).unwrap(),
        PolicyDecision::Ask { .. }
    ));

    // 4. Valid active peer succeeds with zero presence prompts, updates live policy, re-signs
    //    under the broker's own identity, and writes a signed audit entry.
    harness
        .broker
        .apply_synced_policy(allow_toml, active_peer.device_id())
        .expect("apply_synced_policy succeeds");
    assert_eq!(harness.presence.calls(), 0);
    assert!(matches!(
        harness.broker.evaluate_policy(&req).unwrap(),
        PolicyDecision::Allow { max_uses: 17, .. }
    ));

    // Re-signed locally under broker's own verifying key.
    let store = harness.broker.store_for_test().unwrap();
    let (persisted, integrity) = load_policy(&store, harness.identity().verifying_key());
    assert!(integrity.is_none());
    assert_eq!(persisted.rule_count(), 1);
    drop(store);

    // Audit entry records `policy_applied` and the signer device id.
    let audit = harness.broker.owner_audit_tail(20).unwrap();
    let expected_signer = format!("synced_from:{}", active_peer.device_id());
    assert!(audit
        .iter()
        .any(|line| line.contains("policy_applied") && line.contains(&expected_signer)));
    harness.broker.owner_audit_verify().unwrap();
    harness.broker.shutdown().await.unwrap();
}

#[tokio::test]
async fn broker_merge_apply_audits_when_heads_exceed_sixteen() {
    let harness = TestBroker::start([Ok(PresenceMethod::Scripted)]);
    let peer = new_peer();
    harness.enroll(&peer, false);
    let broker_id = harness.identity();
    let recipients = vec![broker_id.recipient(), peer.recipient()];

    let item_id = harness.seed_item("base", "CANARY-base");
    let base_row = harness
        .broker
        .store_for_test()
        .unwrap()
        .sync_row(&item_id)
        .unwrap()
        .unwrap();
    let mut base_rec = SyncRecord {
        id: base_row.id,
        version: base_row.version,
        updated_at: base_row.updated_at,
        deleted: false,
        blob: base_row.blob.unwrap(),
        writer_device_id: String::new(),
        signature: Vec::new(),
        tombstone_blob: None,
        tombstone_signature: None,
    };
    base_rec.seal(&broker_id);

    // Produce 18 independent concurrent edits forked from base_rec.
    for i in 0..18_usize {
        let fork_dir = tempfile::tempdir().unwrap();
        let mut fork_store = Store::open(fork_dir.path(), &peer, &recipients).unwrap();
        fork_store
            .add_device(&Device {
                device_id: broker_id.device_id(),
                x25519_recipient: broker_id.recipient(),
                ed25519_pub: broker_id.verifying_key().to_bytes(),
                name: "broker".to_owned(),
                added_at: UnixSeconds::new(0),
                revoked_at: None,
            })
            .unwrap();
        fork_store.merge_apply(&base_rec).unwrap();
        let edited = Item {
            id: item_id.clone(),
            kind: ItemKind::ApiKey,
            title: format!("branch-{i}"),
            username: None,
            secret: SecretString::new(format!("sec-{i}")),
            origin: None,
            fields: std::collections::BTreeMap::new(),
            tags: Vec::new(),
            totp: None,
        };
        fork_store.update(&edited).unwrap();
        let row = fork_store.sync_row(&item_id).unwrap().unwrap();
        let mut incoming = SyncRecord {
            id: row.id,
            version: row.version,
            updated_at: row.updated_at,
            deleted: false,
            blob: row.blob.unwrap(),
            writer_device_id: String::new(),
            signature: Vec::new(),
            tombstone_blob: None,
            tombstone_signature: None,
        };
        incoming.seal(&peer);
        harness.broker.merge_apply(&incoming).expect("merge branch");
    }

    // Heads are capped at 16 and an audit entry records the trim.
    let versions = harness.broker.owner_item_versions(&item_id).unwrap();
    assert_eq!(versions.len(), 16);
    let audit = harness.broker.owner_audit_tail(50).unwrap();
    assert!(audit.iter().any(|line| line.contains("item_heads_capped")));
    harness.broker.owner_audit_verify().unwrap();
    harness.broker.shutdown().await.unwrap();
}

fn resign(signer: &Identity, mut attestation: RemoteAttestation) -> RemoteAttestation {
    attestation.signature = signer.sign(&attestation.preimage()).to_bytes().to_vec();
    attestation
}

/// Starts one agent request and returns it once the owner can see it.
async fn ask(
    broker: &Arc<Broker>,
    mut principal: Principal,
    method: &str,
    params: serde_json::Value,
) -> (
    tokio::task::JoinHandle<Result<serde_json::Value, BrokerError>>,
    keyferryx_core::service::protocol::ApprovalInfo,
) {
    let mut watch = broker.subscribe_approvals();
    let task = tokio::spawn({
        let broker = Arc::clone(broker);
        let request = Envelope {
            id: "ask".to_owned(),
            method: method.to_owned(),
            params,
        };
        async move { agent::dispatch(&broker, &mut principal, &request, None).await }
    });
    let info = wait_for_pending_approval(broker, &mut watch).await;
    (task, info)
}

#[tokio::test]
async fn an_accepted_approver_registers_a_needed_secret_until_it_is_removed() {
    // Given a phone whose key the owner accepted after presence.
    let harness = TestBroker::start([Ok(PresenceMethod::Scripted)]);
    let phone = new_peer();
    let phone_id = phone.device_id().to_string();
    let broker = &harness.broker;
    broker
        .owner_approver_add(&phone_id, "Phone", phone.verifying_key().to_bytes())
        .expect("accept phone");
    assert_eq!(harness.presence.calls(), 1);
    let need = json!({ "title": "Deploy token", "item_kind": "api_key", "reason": "deploy" });
    let item = json!({
        "item": { "kind": "api_key", "title": "Deploy token", "secret": "CANARY-phone" }
    })
    .to_string();

    // When the item text differs from the signed one, then nothing is registered.
    let (task, info) = ask(broker, Principal::Anonymous, "need", need).await;
    let digest = approval_request_digest(&info);
    let mut signed = RemoteAttestation::sign(&phone, info.id, digest, false, None);
    signed.item_digest = Some(sha2::Sha256::digest(item.as_bytes()).into());
    let signed = resign(&phone, signed);
    assert!(matches!(
        broker.owner_need_fulfill_attested(info.id, &item.replace("CANARY", "OTHER"), &signed),
        Err(BrokerError::Denied)
    ));
    assert!(broker.owner_items_list().expect("items").is_empty());

    // When it is the signed text, then the agent gets the item without its value.
    let id = broker
        .owner_need_fulfill_attested(info.id, &item, &signed)
        .expect("register from phone");
    let reply = timeout(STEP, task)
        .await
        .expect("finished")
        .expect("join")
        .expect("need answered");
    assert_eq!(reply["item"], json!(id));
    assert!(!reply.to_string().contains("CANARY"));

    // And a removed phone can no longer answer.
    assert!(broker.owner_approver_remove(&phone_id).expect("remove"));
    let other = json!({ "title": "Another", "item_kind": "api_key", "reason": "deploy" });
    let (task, info) = ask(broker, Principal::Anonymous, "need", other).await;
    let digest = approval_request_digest(&info);
    let mut late = RemoteAttestation::sign(&phone, info.id, digest, false, None);
    late.item_digest = Some(sha2::Sha256::digest(item.as_bytes()).into());
    assert!(matches!(
        broker.owner_need_fulfill_attested(info.id, &item, &resign(&phone, late)),
        Err(BrokerError::Unauthorized)
    ));
    task.abort();
    assert_eq!(harness.presence.calls(), 1);
}

#[tokio::test]
async fn an_approver_repeat_limit_is_covered_by_its_signature() {
    let harness = TestBroker::start([Ok(PresenceMethod::Scripted), Ok(PresenceMethod::Scripted)]);
    let phone = new_peer();
    let broker = &harness.broker;
    broker
        .owner_approver_add(
            &phone.device_id().to_string(),
            "Phone",
            phone.verifying_key().to_bytes(),
        )
        .expect("accept phone");
    let item_id = harness.seed_item("api", "CANARY-grant").to_string();
    let lease = json!({
        "item": item_id,
        "reason": "call api",
        "purpose": {
            "kind": "http",
            "host_allow": ["api.example.test"],
            "header_name": "authorization"
        }
    });
    let principal = Principal::Agent {
        name: "agent:tester:1".to_owned(),
        capability: String::new(),
    };
    let (task, info) = ask(broker, principal, "request_lease", lease).await;
    let digest = approval_request_digest(&info);
    let mut signed = RemoteAttestation::sign(&phone, info.id, digest, false, None);
    signed.grant = Some(GrantLimits {
        ttl_seconds: 600,
        max_uses: 5,
    });
    let signed = resign(&phone, signed);
    let mut widened = signed.clone();
    widened.grant = Some(GrantLimits {
        ttl_seconds: 600,
        max_uses: 500,
    });
    assert!(matches!(
        broker
            .owner_decide_attested(info.id, digest, &widened)
            .await,
        Err(BrokerError::Unauthorized)
    ));
    broker
        .owner_decide_attested(info.id, digest, &signed)
        .await
        .expect("signed limits approve");
    timeout(STEP, task)
        .await
        .expect("finished")
        .expect("join")
        .expect("lease issued");
    let grants = broker.owner_grants_list().expect("grants");
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].uses_left, 5);
}
