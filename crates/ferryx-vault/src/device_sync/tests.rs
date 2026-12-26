//! SAS and device enrollment unit tests plus shared fixtures for `vault::device_sync`.

use std::num::NonZeroU64;
use std::path::Path;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use keyferryx_core::audit::{Audit, WriterGuard, WriterLock};
use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::store::{Device, Item, ItemId, ItemKind, SecretString, Store, SyncRecord};

pub(super) use super::test_fixtures::{fixture, join_for, Fixture};
use super::types::{now_seconds, parse_device_id, PENDING_JOIN_KEY};
use super::*;

pub(super) const TIMEOUT: Duration = Duration::from_secs(1);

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

/// Signs `record` as `writer` would: the keyferryx record signature (and optional tombstone
/// signature) the receiving store verifies.
pub(super) fn sealed_record(mut record: SyncItemRecord, writer: &Fixture) -> SyncItemRecord {
    let tombstone_blob = record
        .tombstone_blob_b64
        .as_deref()
        .map(|value| BASE64.decode(value).unwrap());
    let mut sealed = SyncRecord {
        id: ItemId::try_from(record.id.clone()).unwrap(),
        version: record.version,
        updated_at: record.updated_at,
        deleted: record.deleted,
        blob: BASE64.decode(&record.blob_b64).unwrap(),
        writer_device_id: String::new(),
        signature: Vec::new(),
        tombstone_blob,
        tombstone_signature: None,
    };
    sealed.seal(&writer.identity);
    record.writer_device_id = sealed.writer_device_id;
    record.signature_b64 = BASE64.encode(sealed.signature);
    record.tombstone_signature_b64 = sealed
        .tombstone_signature
        .map(|bytes| BASE64.encode(bytes));
    record
}

/// Builds a legacy-format live sync record (flat `Item` JSON without MVR `heads`/`ancestors`),
/// age-encrypted to `recipients` and signed by `writer`.
pub(super) fn encrypted_legacy_record(
    item: &Item,
    version: i64,
    updated_at: i64,
    recipients: &[age::x25519::Recipient],
    writer: &Fixture,
) -> SyncItemRecord {
    let plaintext = serde_json::to_vec(item).unwrap();
    let blob = keyferryx_core::crypto::encrypt(&plaintext, recipients).unwrap();
    sealed_record(
        SyncItemRecord {
            id: item.id.to_string(),
            version,
            updated_at,
            deleted: false,
            blob_b64: BASE64.encode(blob),
            writer_device_id: writer.device_id(),
            signature_b64: String::new(),
            tombstone_blob_b64: None,
            tombstone_signature_b64: None,
        },
        writer,
    )
}

/// Builds a pre-upgrade legacy tombstone record (no `tombstone_blob_b64`), signed by `writer`.
pub(super) fn legacy_tombstone_record(
    id: &ItemId,
    version: i64,
    updated_at: i64,
    writer: &Fixture,
) -> SyncItemRecord {
    sealed_record(
        SyncItemRecord {
            id: id.to_string(),
            version,
            updated_at,
            deleted: true,
            blob_b64: String::new(),
            writer_device_id: writer.device_id(),
            signature_b64: String::new(),
            tombstone_blob_b64: None,
            tombstone_signature_b64: None,
        },
        writer,
    )
}

pub(super) fn signed_batch(
    sender: &Fixture,
    batch_index: usize,
    total_batches: usize,
    items: Vec<SyncItemRecord>,
) -> VaultSyncV1 {
    let mut batch = VaultSyncV1 {
        sender_device_id: sender.device_id(),
        batch_index,
        total_batches,
        items,
        signature_b64: String::new(),
    };
    batch.sign(&sender.identity).unwrap();
    batch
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
        x25519_recipient: "age1joinrecipientexample00000000000000000000000000000000000000"
            .to_owned(),
        ed25519_pub_b64: BASE64.encode([2_u8; 32]),
    };
    let existing = DevicePubkeys {
        x25519_recipient: "age1existingrecipient0000000000000000000000000000000000000000"
            .to_owned(),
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
fn a_wrong_or_absent_sas_adds_no_device_and_keeps_the_pending_join() {
    let owner = fixture("sas-deny");
    let joiner = fixture("sas-joiner");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let join = join_for(&joiner, &[7_u8; 32]);
    let sas = request_device_join(&home, &mut store, join.clone(), &owner.pubkeys()).unwrap();
    let context = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };

    // A code that does not match the one both screens derive is a substitution signal, not a
    // dismissal: it is reported separately and the join stays for the user to look at again.
    let wrong = if sas == "000-000" {
        "111-111"
    } else {
        "000-000"
    };
    let mismatch =
        approve_device_join(&mut store, &audit, &guard, &context, &join.device_id, wrong)
            .unwrap_err();
    assert_eq!(mismatch, DeviceSyncError::SasMismatch);
    assert_eq!(mismatch.code(), "SAS_MISMATCH");
    assert_eq!(
        pending_device_join(&store).unwrap().unwrap().sas_code,
        sas,
        "a substitution signal must not destroy the join the user is comparing"
    );
    assert!(store.list_devices().unwrap().is_empty());

    let absent =
        approve_device_join(&mut store, &audit, &guard, &context, &join.device_id, "").unwrap_err();
    assert_eq!(absent, DeviceSyncError::SasNotConfirmed);
    assert_eq!(absent.code(), "SAS_NOT_CONFIRMED");
    assert_eq!(
        pending_device_join(&store).unwrap().unwrap().sas_code,
        sas,
        "a refusal must leave the join for the user to compare again"
    );
    assert!(store.list_devices().unwrap().is_empty());
    assert!(audit_tail(&home)
        .iter()
        .any(|line| line.contains("\"rejected\"")));
    assert!(audit_tail(&home)
        .iter()
        .all(|line| !line.contains("\"device_added\"")));
    assert_eq!(
        audit_tail(&home)
            .iter()
            .filter(|line| line.contains("\"rejected\""))
            .count(),
        2,
        "each refusal is audited once, so a substitution attempt is visible in the chain"
    );
    assert_eq!(sas.len(), 7);
}

#[test]
fn a_stale_or_mistyped_join_id_leaves_the_pending_join_intact() {
    let owner = fixture("pending-keep-owner");
    let joiner = fixture("pending-keep-joiner");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let join = join_for(&joiner, &[37_u8; 32]);
    let sas = request_device_join(&home, &mut store, join.clone(), &owner.pubkeys()).unwrap();
    let context = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };

    let error =
        approve_device_join(&mut store, &audit, &guard, &context, "dev-unknown", &sas).unwrap_err();
    assert_eq!(error, DeviceSyncError::NoPendingJoin);
    let kept = pending_device_join(&store)
        .unwrap()
        .expect("a wrong id must not consume the pending join");
    assert_eq!(kept.join.device_id, join.device_id);
    assert_eq!(kept.sas_code, sas);
    assert!(store.list_devices().unwrap().is_empty());

    approve_device_join(&mut store, &audit, &guard, &context, &join.device_id, &sas)
        .expect("the retry with the right id still enrolls");
    assert_eq!(store.list_devices().unwrap().len(), 1);
    assert!(pending_device_join(&store).unwrap().is_none());
}

/// The code an approver must confirm is bound to the join the broker recorded: its keys and its
/// nonce. A caller cannot re-derive a matching code from keys it chose, so supplying a different
/// nonce (a replayed or self-made join) never satisfies the check that guards this pending join.
#[test]
fn the_confirmed_code_must_match_the_stored_join_keys_and_nonce() {
    let owner = fixture("sas-bound-owner");
    let joiner = fixture("sas-bound-joiner");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let nonce = [53_u8; 32];
    let join = join_for(&joiner, &nonce);
    let sas = request_device_join(&home, &mut store, join.clone(), &owner.pubkeys()).unwrap();
    let context = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };

    let foreign_nonce = [54_u8; 32];
    let foreign = compute_sas_code(&join.pubkeys(), &owner.pubkeys(), &foreign_nonce).unwrap();
    assert_ne!(foreign, sas);
    let rejected = approve_device_join(
        &mut store,
        &audit,
        &guard,
        &context,
        &join.device_id,
        &foreign,
    )
    .unwrap_err();
    assert_eq!(rejected, DeviceSyncError::SasMismatch);
    assert!(store.list_devices().unwrap().is_empty());
    assert_eq!(
        pending_device_join(&store).unwrap().unwrap().join.device_id,
        join.device_id,
        "a mismatch must not consume the join, or the real user cannot retry"
    );

    let impostor = fixture("sas-bound-impostor");
    let impostor_join = join_for(&impostor, &nonce);
    let impostor_code =
        compute_sas_code(&impostor_join.pubkeys(), &owner.pubkeys(), &nonce).unwrap();
    assert_ne!(impostor_code, sas);
    let impostor_attempt = approve_device_join(
        &mut store,
        &audit,
        &guard,
        &context,
        &join.device_id,
        &impostor_code,
    )
    .unwrap_err();
    assert_eq!(impostor_attempt, DeviceSyncError::SasMismatch);

    let accepted = approve_device_join(&mut store, &audit, &guard, &context, &join.device_id, &sas)
        .expect("the code derived from the stored join is the one that approves");
    assert_eq!(accepted.sas_code, sas);
    assert_eq!(store.list_devices().unwrap().len(), 1);
    assert_eq!(
        store.list_devices().unwrap()[0].device_id,
        parse_device_id(&join.device_id).unwrap()
    );
}

#[test]
fn sas_is_derived_from_the_session_nonce_and_a_wrong_code_never_matches() {
    let owner = fixture("sas-nonce-owner");
    let joiner = fixture("sas-nonce-joiner");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let join = join_for(&joiner, &[31_u8; 32]);
    let sas = request_device_join(&home, &mut store, join.clone(), &owner.pubkeys()).unwrap();

    // The same keys under another session nonce derive another code, so a replayed join cannot
    // reuse a code the user already confirmed on a previous attempt.
    let replayed = VaultDeviceJoinV1 {
        session_nonce_b64: BASE64.encode([32_u8; 32]),
        ..join.clone()
    };
    let replayed_sas =
        compute_sas_code(&replayed.pubkeys(), &owner.pubkeys(), &[32_u8; 32]).unwrap();
    assert_ne!(sas, replayed_sas);

    // Six digits as 3+3, and the stored code is the one both screens show.
    let pending = pending_device_join(&store).unwrap().unwrap();
    assert_eq!(pending.sas_code, sas);
    assert_eq!(sas.len(), 7);
    assert_eq!(&sas[3..4], "-");
    assert!(sas.chars().filter(char::is_ascii_digit).count() == 6);
}

#[test]
fn rejected_join_produces_no_batches_and_emits_rejected_event() {
    let owner = fixture("reject");
    let joiner = fixture("reject-joiner");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let join = join_for(&joiner, &[9_u8; 32]);
    request_device_join(&home, &mut store, join, &owner.pubkeys()).unwrap();
    reject_device_join(&home, &mut store, &audit, &guard).unwrap();
    assert!(store.list_devices().unwrap().is_empty());
    assert!(store
        .get_meta(PENDING_JOIN_KEY)
        .unwrap()
        .is_some_and(|bytes| bytes.is_empty()));
    assert!(audit_tail(&home)
        .iter()
        .any(|line| line.contains("\"rejected\"")));
}

#[test]
fn a_second_device_cannot_replace_a_pending_join_under_the_user() {
    let owner = fixture("join-swap-owner");
    let first = fixture("join-swap-first");
    let second = fixture("join-swap-second");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();

    let original = join_for(&first, &[61_u8; 32]);
    let sas = request_device_join(&home, &mut store, original.clone(), &owner.pubkeys()).unwrap();

    let intruder = join_for(&second, &[62_u8; 32]);
    let error = request_device_join(&home, &mut store, intruder, &owner.pubkeys()).unwrap_err();
    assert_eq!(error, DeviceSyncError::JoinPending);
    assert_eq!(error.code(), "JOIN_PENDING");
    let pending = pending_device_join(&store).unwrap().unwrap();
    assert_eq!(pending.join.device_id, original.device_id);
    assert_eq!(pending.sas_code, sas);

    let retried = join_for(&first, &[63_u8; 32]);
    request_device_join(&home, &mut store, retried, &owner.pubkeys())
        .expect("a repeat from the same device replaces its own pending request");
}

#[test]
fn denied_presence_leaves_the_pending_join_for_a_retry() {
    let owner = fixture("pending-presence-owner");
    let joiner = fixture("pending-presence-joiner");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let join = join_for(&joiner, &[41_u8; 32]);
    let sas = request_device_join(&home, &mut store, join.clone(), &owner.pubkeys()).unwrap();
    let denied_presence =
        ScriptedPresence::new([Err(keyferryx_core::presence::PresenceError::Denied)]);
    let denied_ctx = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &denied_presence,
        presence_timeout: TIMEOUT,
    };
    let error = approve_device_join(
        &mut store,
        &audit,
        &guard,
        &denied_ctx,
        &join.device_id,
        &sas,
    )
    .unwrap_err();
    assert_eq!(error, DeviceSyncError::PresenceDenied);
    assert_eq!(pending_device_join(&store).unwrap().unwrap().sas_code, sas);
    assert!(store.list_devices().unwrap().is_empty());

    let ok_ctx = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    approve_device_join(&mut store, &audit, &guard, &ok_ctx, &join.device_id, &sas)
        .expect("the approval retry succeeds once presence is granted");
    assert_eq!(store.list_devices().unwrap().len(), 1);
    assert!(pending_device_join(&store).unwrap().is_none());
}

#[test]
fn two_devices_enroll_and_sync_one_encrypted_item() {
    let device_a = fixture("device-a");
    let device_b = fixture("device-b");
    let home_a = device_a.root.path().join("home");
    let home_b = device_b.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home_a, &device_a.identity);
    let mut store_a = Store::open(
        &home_a,
        &device_a.identity,
        &[device_a.identity.recipient()],
    )
    .unwrap();
    let item = new_item("api", "canary-secret-value");
    let item_id = item.id.clone();
    store_a.add(&item).unwrap();

    let nonce = [11_u8; 32];
    let join = join_for(&device_b, &nonce);
    let expected_sas = compute_sas_code(&join.pubkeys(), &device_a.pubkeys(), &nonce).unwrap();
    let observed =
        request_device_join(&home_a, &mut store_a, join.clone(), &device_a.pubkeys()).unwrap();
    assert_eq!(observed, expected_sas);
    let context = SyncContext {
        home: &home_a,
        identity: &device_a.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    let enrolled = approve_device_join(
        &mut store_a,
        &audit,
        &guard,
        &context,
        &join.device_id,
        &observed,
    )
    .unwrap();
    assert_eq!(enrolled.sas_code, expected_sas);
    assert_eq!(store_a.list_devices().unwrap().len(), 1);

    let mut store_b = Store::open(
        &home_b,
        &device_b.identity,
        &[device_b.identity.recipient()],
    )
    .unwrap();
    enroll_peer(&mut store_b, &device_a, "device a");
    enroll_peer(&mut store_b, &device_b, "device b");
    for batch in &enrolled.batches {
        assert_eq!(batch.sender_device_id, device_a.device_id());
        let wire = serde_json::to_vec(batch).unwrap();
        assert!(wire.len() <= MAX_SYNC_BATCH_BYTES);
        let wire_text = String::from_utf8_lossy(&wire);
        assert!(!wire_text.contains("canary-secret-value"));
        assert!(!wire_text.contains("AGE-SECRET-KEY"));
        apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), batch).unwrap();
    }
    let synced = store_b.get(&item_id).unwrap();
    assert_eq!(synced.item.secret.expose_secret(), "canary-secret-value");
    assert_eq!(synced.item.title, "api");
}

/// Proves a write made after enrollment through [`open_authorized_store`] is sealed to the
/// enrolled device set and decrypts on the peer.
///
/// `open_authorized_store` is kept rather than delegating to the broker's own open path because
/// the sync dispatcher runs outside a `Broker`: it derives the same recipient set from the device
/// registry that `Broker::open_store` does at the pinned revision.
#[test]
fn an_item_written_after_enrollment_through_the_sync_store_reaches_the_enrolled_device() {
    let device_a = fixture("post-enroll-a");
    let device_b = fixture("post-enroll-b");
    let home_a = device_a.root.path().join("home");
    let home_b = device_b.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home_a, &device_a.identity);
    let mut store_a = Store::open(
        &home_a,
        &device_a.identity,
        &[device_a.identity.recipient()],
    )
    .unwrap();

    let join = join_for(&device_b, &[23_u8; 32]);
    let sas =
        request_device_join(&home_a, &mut store_a, join.clone(), &device_a.pubkeys()).unwrap();
    let context = SyncContext {
        home: &home_a,
        identity: &device_a.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    approve_device_join(
        &mut store_a,
        &audit,
        &guard,
        &context,
        &join.device_id,
        &sas,
    )
    .unwrap();
    drop(store_a);

    let mut store_a = open_authorized_store(&home_a, &device_a.identity).unwrap();
    let item = new_item("after-enroll", "post-enroll-secret");
    let item_id = item.id.clone();
    store_a.add(&item).unwrap();
    let batches = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
    drop(store_a);

    let mut store_b = Store::open(
        &home_b,
        &device_b.identity,
        &[device_b.identity.recipient()],
    )
    .unwrap();
    enroll_peer(&mut store_b, &device_a, "device a");
    enroll_peer(&mut store_b, &device_b, "device b");
    for batch in &batches {
        apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), batch).unwrap();
    }
    assert_eq!(
        store_b
            .get(&item_id)
            .expect("the enrolled device must be able to decrypt a post-enrollment item")
            .item
            .secret
            .expose_secret(),
        "post-enroll-secret"
    );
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
    let sas = request_device_join(&home, &mut store, join.clone(), &owner.pubkeys()).unwrap();
    let context = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    let error = approve_device_join(&mut store, &audit, &guard, &context, &join.device_id, &sas)
        .unwrap_err();
    assert_eq!(error, DeviceSyncError::DeviceLimitReached);
    assert_eq!(store.list_devices().unwrap().len(), MAX_DEVICES);
}

#[test]
fn revoked_devices_do_not_consume_the_device_limit() {
    let owner = fixture("device-limit-revoked");
    let joiner = fixture("device-limit-revoked-joiner");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    for _ in 0..MAX_DEVICES {
        store
            .add_device(&Device {
                device_id: DeviceId::new(),
                x25519_recipient: owner.identity.recipient(),
                ed25519_pub: owner.public,
                name: "retired".to_owned(),
                added_at: now_seconds(),
                revoked_at: Some(now_seconds()),
            })
            .unwrap();
    }
    let join = join_for(&joiner, &[17_u8; 32]);
    let sas = request_device_join(&home, &mut store, join.clone(), &owner.pubkeys()).unwrap();
    let context = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    approve_device_join(&mut store, &audit, &guard, &context, &join.device_id, &sas)
        .expect("revoked rows must not hold a slot in the ten-device limit");
    assert_eq!(
        store
            .list_devices()
            .unwrap()
            .iter()
            .filter(|device| device.revoked_at.is_none())
            .count(),
        1
    );
}
