//! SAS and device enrollment unit tests plus shared fixtures for `vault::device_sync`.

use std::num::NonZeroU64;
use std::path::Path;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::audit::{Audit, WriterGuard, WriterLock};
use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::store::{Device, Item, ItemId, ItemKind, SecretString, Store};
use tempfile::TempDir;

use super::types::{now_seconds, PENDING_JOIN_KEY};
use super::*;

pub(super) const TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct Fixture {
    pub root: TempDir,
    pub identity: Identity,
    pub recipient: String,
    pub public: [u8; 32],
}

impl Fixture {
    pub(super) fn pubkeys(&self) -> DevicePubkeys {
        DevicePubkeys::from_identity(&self.identity)
    }

    pub(super) fn device_id(&self) -> String {
        self.identity.device_id().to_string()
    }
}

pub(super) fn fixture(name: &str) -> Fixture {
    let root = tempfile::Builder::new()
        .prefix(&format!("ferryx-device-sync-{name}-"))
        .tempdir()
        .unwrap();
    let device = DeviceId::new();
    let store = MemoryStore::default();
    let identity = load_for_broker(&store, device).unwrap();
    let recipient = identity.recipient().to_string();
    let public = identity.verifying_key().to_bytes();
    Fixture {
        root,
        identity,
        recipient,
        public,
    }
}

pub(super) fn join_for(fixture: &Fixture, nonce: &[u8; 32]) -> VaultDeviceJoinV1 {
    VaultDeviceJoinV1 {
        device_id: fixture.device_id(),
        x25519_recipient: fixture.recipient.clone(),
        ed25519_pub_b64: BASE64.encode(fixture.public),
        name: "test device".to_owned(),
        session_nonce_b64: BASE64.encode(nonce),
    }
}

pub(super) fn approved_script() -> ScriptedPresence {
    ScriptedPresence::new([Ok(PresenceMethod::Scripted)])
}

pub(super) fn audit_and_guard(home: &Path, identity: &Identity) -> (Audit, WriterGuard) {
    let guard = WriterLock::acquire(home).unwrap();
    let audit = Audit::open(home, identity, NonZeroU64::new(1_000_000).unwrap()).unwrap();
    (audit, guard)
}

pub(super) fn new_item_with_id(id: ItemId, title: &str, secret: &str) -> Item {
    Item {
        id,
        kind: ItemKind::ApiKey,
        title: title.to_owned(),
        username: None,
        secret: SecretString::new(secret.to_owned()),
        origin: None,
        fields: std::collections::BTreeMap::new(),
        tags: Vec::new(),
        totp: None,
    }
}

pub(super) fn new_item(title: &str, secret: &str) -> Item {
    new_item_with_id(ItemId::new(), title, secret)
}

pub(super) fn enroll_peer(store: &mut Store<'_>, peer: &Fixture, name: &str) {
    store
        .add_device(&Device {
            device_id: peer.identity.device_id(),
            x25519_recipient: peer.identity.recipient(),
            ed25519_pub: peer.public,
            name: name.to_owned(),
            added_at: now_seconds(),
            revoked_at: None,
        })
        .unwrap();
}

pub(super) fn audit_tail(home: &Path) -> Vec<String> {
    std::fs::read_to_string(home.join("audit.jsonl"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn sas_is_deterministic_and_both_sides_agree() {
    let a = fixture("sas-a");
    let b = fixture("sas-b");
    let nonce = [5_u8; 32];
    let left = compute_sas_code(&a.pubkeys(), &b.pubkeys(), &nonce).unwrap();
    let right = compute_sas_code(&a.pubkeys(), &b.pubkeys(), &nonce).unwrap();
    assert_eq!(left, right);
    assert_eq!(left.len(), 7);
    assert_eq!(left.as_bytes()[3], b'-');
}

#[test]
fn changing_one_bit_of_any_sas_input_changes_the_code() {
    let join = DevicePubkeys {
        x25519_recipient: "age1joinrecipientexample00000000000000000000000000000000000000".to_owned(),
        ed25519_pub_b64: BASE64.encode([2_u8; 32]),
    };
    let existing = DevicePubkeys {
        x25519_recipient: "age1existingrecipient0000000000000000000000000000000000000000".to_owned(),
        ed25519_pub_b64: BASE64.encode([4_u8; 32]),
    };
    let nonce = [5_u8; 32];
    let original = compute_sas_code(&join, &existing, &nonce).unwrap();

    let mut flipped_x25519 = join.clone();
    flipped_x25519.x25519_recipient.replace_range(4..5, "k");
    assert_ne!(
        compute_sas_code(&flipped_x25519, &existing, &nonce).unwrap(),
        original
    );

    let mut ed = [2_u8; 32];
    ed[31] ^= 1;
    let flipped_ed = DevicePubkeys {
        ed25519_pub_b64: BASE64.encode(ed),
        ..join.clone()
    };
    assert_ne!(
        compute_sas_code(&flipped_ed, &existing, &nonce).unwrap(),
        original
    );

    let mut changed_nonce = nonce;
    changed_nonce[0] ^= 1;
    assert_ne!(
        compute_sas_code(&join, &existing, &changed_nonce).unwrap(),
        original
    );
}

#[test]
fn sas_mismatch_adds_zero_devices_and_audit_records_rejection() {
    let owner = fixture("sas-deny");
    let joiner = fixture("sas-joiner");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let join = join_for(&joiner, &[7_u8; 32]);
    let sas = request_device_join(&mut store, join.clone(), &owner.pubkeys()).unwrap();
    let context = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    let error = approve_device_join(&mut store, &audit, &guard, &context, &join.device_id, false)
        .unwrap_err();
    assert_eq!(error, DeviceSyncError::SasNotConfirmed);
    assert_eq!(error.code(), "SAS_NOT_CONFIRMED");
    assert!(store.list_devices().unwrap().is_empty());
    assert!(audit.verify().unwrap().entries >= 1);
    assert!(audit_tail(&home).iter().any(|line| line.contains("\"rejected\"")));
    assert_eq!(sas.len(), 7);
}

#[test]
fn rejected_join_produces_no_batches_and_emits_rejected_event() {
    let owner = fixture("reject");
    let joiner = fixture("reject-joiner");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let join = join_for(&joiner, &[9_u8; 32]);
    request_device_join(&mut store, join, &owner.pubkeys()).unwrap();
    reject_device_join(&mut store, &audit, &guard).unwrap();
    assert!(store.list_devices().unwrap().is_empty());
    assert!(store
        .get_meta(PENDING_JOIN_KEY)
        .unwrap()
        .is_some_and(|bytes| bytes.is_empty()));
    assert!(audit_tail(&home).iter().any(|line| line.contains("\"rejected\"")));
}

#[test]
fn two_devices_enroll_and_sync_one_encrypted_item() {
    let device_a = fixture("device-a");
    let device_b = fixture("device-b");
    let home_a = device_a.root.path().join("home");
    let home_b = device_b.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home_a, &device_a.identity);
    let mut store_a = Store::open(&home_a, &device_a.identity, &[device_a.identity.recipient()]).unwrap();
    let item = new_item("api", "canary-secret-value");
    let item_id = item.id.clone();
    store_a.add(&item).unwrap();

    let nonce = [11_u8; 32];
    let join = join_for(&device_b, &nonce);
    let expected_sas = compute_sas_code(&join.pubkeys(), &device_a.pubkeys(), &nonce).unwrap();
    let observed = request_device_join(&mut store_a, join.clone(), &device_a.pubkeys()).unwrap();
    assert_eq!(observed, expected_sas);
    let context = SyncContext {
        home: &home_a,
        identity: &device_a.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    let enrolled =
        approve_device_join(&mut store_a, &audit, &guard, &context, &join.device_id, true).unwrap();
    assert_eq!(enrolled.sas_code, expected_sas);
    assert_eq!(store_a.list_devices().unwrap().len(), 1);

    let mut store_b = Store::open(&home_b, &device_b.identity, &[device_b.identity.recipient()]).unwrap();
    enroll_peer(&mut store_b, &device_a, "device a");
    enroll_peer(&mut store_b, &device_b, "device b");
    for batch in &enrolled.batches {
        assert_eq!(batch.sender_device_id, device_a.device_id());
        let wire = serde_json::to_vec(batch).unwrap();
        assert!(wire.len() <= MAX_SYNC_BATCH_BYTES);
        let wire_text = String::from_utf8_lossy(&wire);
        assert!(!wire_text.contains("canary-secret-value"));
        assert!(!wire_text.contains("AGE-SECRET-KEY"));
        apply_sync_batch(&mut store_b, &device_b.device_id(), batch).unwrap();
    }
    let synced = store_b.get(&item_id).unwrap();
    assert_eq!(synced.item.secret.expose_secret(), "canary-secret-value");
    assert_eq!(synced.item.title, "api");
}

#[test]
fn device_limit_is_enforced_at_ten_devices() {
    let owner = fixture("device-limit");
    let joiner = fixture("device-limit-joiner");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    for _ in 0..MAX_DEVICES {
        store
            .add_device(&Device {
                device_id: DeviceId::new(),
                x25519_recipient: owner.identity.recipient(),
                ed25519_pub: owner.public,
                name: "peer".to_owned(),
                added_at: now_seconds(),
                revoked_at: None,
            })
            .unwrap();
    }
    let join = join_for(&joiner, &[13_u8; 32]);
    request_device_join(&mut store, join.clone(), &owner.pubkeys()).unwrap();
    let context = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    let error = approve_device_join(&mut store, &audit, &guard, &context, &join.device_id, true)
        .unwrap_err();
    assert_eq!(error, DeviceSyncError::DeviceLimitReached);
    assert_eq!(store.list_devices().unwrap().len(), MAX_DEVICES);
}
