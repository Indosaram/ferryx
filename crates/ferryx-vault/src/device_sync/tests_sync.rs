//! Causal multi-value merge, backward-compatibility, parked-record, and unapproved-sender tests
//! for `vault::device_sync`.

use std::collections::{BTreeMap, BTreeSet};

use base64::engine::general_purpose::STANDARD as BASE64;
use keyferryx_core::store::{Item, ItemId, ItemKind, SecretString, Store, StoreError, SyncRecord};
use serde::Deserialize;

use super::tests::{
    approved_script, audit_and_guard, audit_tail, encrypted_legacy_record, enroll_peer, fixture,
    join_for, legacy_tombstone_record, new_item, new_item_with_id, signed_batch, Fixture, TIMEOUT,
};
use super::types::DirectAuditSink;
use super::*;

#[test]
fn concurrent_edits_converge_regardless_of_merge_order() {
    let device_a = fixture("merge-a");
    let device_b = fixture("merge-b");
    let device_c = fixture("merge-c");
    let home_a = device_a.root.path().join("home");
    let home_b = device_b.root.path().join("home");
    let home_c1 = device_c.root.path().join("home-c1");
    let home_c2 = device_c.root.path().join("home-c2");
    let shared_recipients = [
        device_a.identity.recipient(),
        device_b.identity.recipient(),
        device_c.identity.recipient(),
    ];
    let mut store_a = Store::open(&home_a, &device_a.identity, &shared_recipients).unwrap();
    let mut store_b = Store::open(&home_b, &device_b.identity, &shared_recipients).unwrap();
    let mut store_c1 = Store::open(&home_c1, &device_c.identity, &shared_recipients).unwrap();
    let mut store_c2 = Store::open(&home_c2, &device_c.identity, &shared_recipients).unwrap();
    for store in [&mut store_a, &mut store_b, &mut store_c1, &mut store_c2] {
        enroll_peer(store, &device_a, "device a");
        enroll_peer(store, &device_b, "device b");
        enroll_peer(store, &device_c, "device c");
    }

    // Start from a shared item and apply a single-writer item alongside a concurrent conflict.
    let single_id = ItemId::new();
    store_a
        .add(&new_item_with_id(single_id.clone(), "solo", "solo-secret"))
        .unwrap();

    let item_id = ItemId::new();
    store_a
        .add(&new_item_with_id(item_id.clone(), "base", "v1"))
        .unwrap();
    store_a
        .update(&new_item_with_id(item_id.clone(), "from-a", "secret-a-v2"))
        .unwrap();
    store_b
        .add(&new_item_with_id(item_id.clone(), "base", "v1"))
        .unwrap();
    store_b
        .update(&new_item_with_id(item_id.clone(), "from-b", "secret-b-v2"))
        .unwrap();

    let id_a = device_a.device_id();
    let id_b = device_b.device_id();
    let id_c = device_c.device_id();
    assert_eq!(store_a.sync_blob(&item_id).unwrap().unwrap().3, "");
    assert_eq!(store_b.sync_blob(&item_id).unwrap().unwrap().3, "");

    let batches_a = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
    let batches_b = build_sync_batches(&home_b, &mut store_b, &device_b.identity).unwrap();

    // Direct bidirectional sync between the two concurrent writers.
    for batch in &batches_b {
        apply_sync_batch(&home_a, &mut store_a, &id_a, batch).unwrap();
    }
    for batch in &batches_a {
        apply_sync_batch(&home_b, &mut store_b, &id_b, batch).unwrap();
    }
    // Opposite-order replay on two independent replicas.
    for batch in &batches_a {
        apply_sync_batch(&home_c1, &mut store_c1, &id_c, batch).unwrap();
    }
    for batch in &batches_b {
        apply_sync_batch(&home_c1, &mut store_c1, &id_c, batch).unwrap();
    }
    for batch in &batches_b {
        apply_sync_batch(&home_c2, &mut store_c2, &id_c, batch).unwrap();
    }
    for batch in &batches_a {
        apply_sync_batch(&home_c2, &mut store_c2, &id_c, batch).unwrap();
    }

    let expected_displayed = store_a.get(&item_id).unwrap().item;
    let expected_versions = store_a.item_versions(&item_id).unwrap();
    assert_eq!(
        expected_versions.len(),
        2,
        "both concurrent heads must stay"
    );
    for store in [&store_a, &store_b, &store_c1, &store_c2] {
        assert_eq!(store.get(&item_id).unwrap().item, expected_displayed);
        assert_eq!(store.item_versions(&item_id).unwrap(), expected_versions);
    }

    // Multi-hop relay from C must preserve the original writer on a non-conflicting item.
    let relayed = build_sync_batches(&home_c1, &mut store_c1, &device_c.identity).unwrap();
    assert_eq!(relayed[0].sender_device_id, id_c);
    let solo_record = relayed[0]
        .items
        .iter()
        .find(|record| record.id == single_id.to_string())
        .unwrap();
    assert_eq!(solo_record.writer_device_id, id_a);
}

#[test]
fn an_enrolled_device_id_alone_does_not_authorize_a_batch() {
    let owner = fixture("impersonate-owner");
    let victim = fixture("impersonate-victim");
    let attacker = fixture("impersonate-attacker");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &victim, "victim");

    // Claim the victim's device id, the exact escalation the review described, but sign with a
    // key the vault never enrolled for it.
    let item_id = ItemId::new();
    let forged = signed_batch(
        &attacker,
        0,
        1,
        vec![SyncItemRecord {
            id: item_id.to_string(),
            version: i64::MAX,
            updated_at: 1,
            deleted: false,
            blob_b64: BASE64.encode(b"arbitrary-bytes"),
            writer_device_id: victim.device_id(),
            signature_b64: String::new(),
            tombstone_blob_b64: None,
            tombstone_signature_b64: None,
        }],
    );
    let mut claimed = forged;
    claimed.sender_device_id = victim.device_id();
    let error = apply_sync_batch(&home, &mut store, &owner.device_id(), &claimed).unwrap_err();
    assert_eq!(error, DeviceSyncError::SignatureInvalid);
    assert_eq!(error.code(), "SYNC_SIGNATURE_INVALID");
    assert!(
        store.sync_blob(&item_id).unwrap().is_none(),
        "a forged batch must not write, so the vault version cannot be poisoned"
    );
}

#[test]
fn a_tampered_record_breaks_the_sender_signature() {
    let owner = fixture("tamper-owner");
    let sender = fixture("tamper-sender");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &sender, "sender");

    let item = new_item("honest", "honest-secret");
    let recipients = [owner.identity.recipient()];
    let mut batch = signed_batch(
        &sender,
        0,
        1,
        vec![encrypted_legacy_record(&item, 1, 1, &recipients, &sender)],
    );
    assert_eq!(
        apply_sync_batch(&home, &mut store, &owner.device_id(), &batch)
            .unwrap()
            .written,
        1,
        "the untampered batch is accepted"
    );
    let other_id = ItemId::new();
    batch.items[0].id = other_id.to_string();
    batch.items[0].blob_b64 = BASE64.encode(b"swapped-ciphertext");
    let error = apply_sync_batch(&home, &mut store, &owner.device_id(), &batch).unwrap_err();
    assert_eq!(error, DeviceSyncError::SignatureInvalid);
    assert!(store.sync_blob(&other_id).unwrap().is_none());
}

#[test]
fn a_signed_batch_with_impossible_framing_is_refused() {
    let owner = fixture("framing-owner");
    let sender = fixture("framing-sender");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &sender, "sender");
    let record = SyncItemRecord {
        id: ItemId::new().to_string(),
        version: 1,
        updated_at: 1,
        deleted: false,
        blob_b64: BASE64.encode(b"ciphertext"),
        writer_device_id: sender.device_id(),
        signature_b64: String::new(),
        tombstone_blob_b64: None,
        tombstone_signature_b64: None,
    };
    for (index, total) in [(0_usize, 0_usize), (1, 1), (2, 1), (0, MAX_SYNC_ITEMS + 1)] {
        let batch = signed_batch(&sender, index, total, vec![record.clone()]);
        assert_eq!(
            apply_sync_batch(&home, &mut store, &owner.device_id(), &batch).unwrap_err(),
            DeviceSyncError::InvalidRecord,
            "batch_index {index} of {total} must be refused"
        );
    }
}

#[test]
fn unapproved_sender_writes_zero_items() {
    let owner = fixture("unapproved-owner");
    let stranger = fixture("unapproved-stranger");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let item_id = ItemId::new();
    let batch = signed_batch(
        &stranger,
        0,
        1,
        vec![SyncItemRecord {
            id: item_id.to_string(),
            version: 1,
            updated_at: 1,
            deleted: false,
            blob_b64: BASE64.encode(b"ciphertext"),
            writer_device_id: stranger.device_id(),
            signature_b64: String::new(),
            tombstone_blob_b64: None,
            tombstone_signature_b64: None,
        }],
    );
    let error = apply_sync_batch(&home, &mut store, &owner.device_id(), &batch).unwrap_err();
    assert_eq!(error, DeviceSyncError::DeviceNotApproved);
    assert_eq!(error.code(), "DEVICE_NOT_APPROVED");
    assert!(store.sync_blob(&item_id).unwrap().is_none());
}

#[test]
fn an_enrolled_peer_cannot_plant_a_live_record_with_an_empty_blob() {
    let owner = fixture("empty-blob-owner");
    let sender = fixture("empty-blob-sender");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &sender, "sender");
    let item_id = ItemId::new();
    let batch = signed_batch(
        &sender,
        0,
        1,
        vec![SyncItemRecord {
            id: item_id.to_string(),
            version: i64::MAX,
            updated_at: 1,
            deleted: false,
            blob_b64: String::new(),
            writer_device_id: sender.device_id(),
            signature_b64: String::new(),
            tombstone_blob_b64: None,
            tombstone_signature_b64: None,
        }],
    );
    let error = apply_sync_batch(&home, &mut store, &owner.device_id(), &batch).unwrap_err();
    assert_eq!(error, DeviceSyncError::InvalidRecord);
    assert!(
        store.sync_blob(&item_id).unwrap().is_none(),
        "a live record with no ciphertext must never be written, or every later list() fails"
    );
    assert!(
        store.list().is_ok(),
        "the store must stay readable after the hostile batch is refused"
    );
}

#[test]
fn deleted_item_tombstone_propagates_and_blocks_stale_resurrection() {
    let device_a = fixture("tombstone-a");
    let device_b = fixture("tombstone-b");
    let home_a = device_a.root.path().join("home");
    let recipients = [device_a.identity.recipient(), device_b.identity.recipient()];
    let mut store_a = Store::open(&home_a, &device_a.identity, &recipients).unwrap();
    enroll_peer(&mut store_a, &device_a, "device a");
    enroll_peer(&mut store_a, &device_b, "device b");

    let item_id = ItemId::new();
    store_a
        .add(&new_item_with_id(
            item_id.clone(),
            "canary",
            "secret-canary",
        ))
        .unwrap();
    let live_batches = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
    assert_eq!(live_batches.len(), 1);
    assert_eq!(live_batches[0].items.len(), 1);
    assert!(!live_batches[0].items[0].deleted);
    let live_record = live_batches[0].items[0].clone();

    let delete_version = store_a.delete(&item_id).unwrap();
    assert!(store_a.get(&item_id).is_err());
    assert_eq!(live_record.version, delete_version.value() - 1);
    let tombstone = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
    assert_eq!(tombstone.len(), 1);
    assert_eq!(tombstone[0].items.len(), 1);
    let record = &tombstone[0].items[0];
    assert_eq!(record.id, item_id.to_string());
    assert!(record.deleted);
    assert_eq!(record.version, delete_version.value());
    assert!(record.blob_b64.is_empty());
    assert!(record.tombstone_blob_b64.is_some());
    assert!(record.tombstone_signature_b64.is_some());
    assert_eq!(record.writer_device_id, device_a.device_id());
    for (name, tombstone_first) in [("delete-then-live", true), ("live-then-delete", false)] {
        let home = device_b.root.path().join(format!("home-{name}"));
        let mut replica = Store::open(&home, &device_b.identity, &recipients).unwrap();
        enroll_peer(&mut replica, &device_a, "device a");
        enroll_peer(&mut replica, &device_b, "device b");

        if tombstone_first {
            assert_eq!(
                apply_sync_batch(&home, &mut replica, &device_b.device_id(), &tombstone[0])
                    .unwrap()
                    .written,
                1
            );
        } else {
            let stale = signed_batch(&device_a, 0, 1, vec![live_record.clone()]);
            assert_eq!(
                apply_sync_batch(&home, &mut replica, &device_b.device_id(), &stale)
                    .unwrap()
                    .written,
                1
            );
            assert_eq!(
                replica.get(&item_id).unwrap().item.secret.expose_secret(),
                "secret-canary"
            );
            assert_eq!(
                apply_sync_batch(&home, &mut replica, &device_b.device_id(), &tombstone[0])
                    .unwrap()
                    .written,
                1
            );
        }
        assert!(
            replica.get(&item_id).is_err(),
            "stale update resurrected the item"
        );
        let (version, _, deleted, writer, blob) = replica.sync_blob(&item_id).unwrap().unwrap();
        assert_eq!(version, delete_version.value());
        assert!(deleted);
        assert!(blob.is_none());
        assert_eq!(writer, device_a.device_id());

        // A late-arriving stale live record must lose to the causal tombstone and write nothing.
        let stale = signed_batch(&device_a, 0, 1, vec![live_record.clone()]);
        assert_eq!(
            apply_sync_batch(&home, &mut replica, &device_b.device_id(), &stale)
                .unwrap()
                .written,
            0
        );
        assert!(
            replica.get(&item_id).is_err(),
            "stale update resurrected the item"
        );

        let relay = build_sync_batches(&home, &mut replica, &device_b.identity).unwrap();
        assert_eq!(relay[0].items.len(), 1);
        assert!(relay[0].items[0].deleted);
        assert!(relay[0].items[0].tombstone_blob_b64.is_some());
        assert!(relay[0].items[0].tombstone_signature_b64.is_some());
        assert_eq!(relay[0].items[0].writer_device_id, device_a.device_id());
    }
}

#[test]
fn offline_edit_survives_a_rekey_elsewhere() {
    for a_receives_first in [true, false] {
        let device_a = fixture("rekey-survive-a");
        let device_b = fixture("rekey-survive-b");
        let device_c = fixture("rekey-survive-c");
        let home_a = device_a.root.path().join("home");
        let home_b = device_b.root.path().join("home");
        let (audit_a, guard_a) = audit_and_guard(&home_a, &device_a.identity);
        let recipients_ab = [device_a.identity.recipient(), device_b.identity.recipient()];
        let mut store_a = Store::open(&home_a, &device_a.identity, &recipients_ab).unwrap();
        let mut store_b = Store::open(&home_b, &device_b.identity, &recipients_ab).unwrap();
        enroll_peer(&mut store_a, &device_b, "b");
        enroll_peer(&mut store_b, &device_a, "a");

        // Sync initial item at v1.
        let item_id = ItemId::new();
        store_a
            .add(&new_item_with_id(item_id.clone(), "initial", "secret-1"))
            .unwrap();
        let init_batches = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
        for batch in &init_batches {
            apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), batch).unwrap();
        }

        // B goes offline and edits the item (version 2).
        let edited = new_item_with_id(item_id.clone(), "b-offline-edit", "secret-b");
        store_b.update(&edited).unwrap();

        // Meanwhile A enrolls C (which calls Store::rekey) and rekeys again so A's version is
        // strictly higher than B's offline edit while still holding "initial".
        let join_c = join_for(&device_c, &[11_u8; 32]);
        let sas_c = request_device_join(&home_a, &mut store_a, join_c.clone(), &device_a.pubkeys())
            .unwrap();
        let ctx_a = SyncContext {
            home: &home_a,
            identity: &device_a.identity,
            presence: &approved_script(),
            presence_timeout: TIMEOUT,
        };
        approve_device_join(
            &mut store_a,
            &audit_a,
            &guard_a,
            &ctx_a,
            &join_c.device_id,
            &sas_c,
        )
        .unwrap();
        let recipients_abc = [
            device_a.identity.recipient(),
            device_b.identity.recipient(),
            device_c.identity.recipient(),
        ];
        store_a.rekey(&recipients_abc).unwrap();

        let batches_a = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
        let batches_b = build_sync_batches(&home_b, &mut store_b, &device_b.identity).unwrap();
        assert!(
            batches_a[0].items[0].version > batches_b[0].items[0].version,
            "rekeyed version on A must exceed B's offline edit"
        );

        if a_receives_first {
            assert_eq!(
                apply_sync_batch(&home_a, &mut store_a, &device_a.device_id(), &batches_b[0])
                    .unwrap()
                    .written,
                1
            );
            let merged_a = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
            assert_eq!(
                apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), &merged_a[0])
                    .unwrap()
                    .written,
                1
            );
        } else {
            assert_eq!(
                apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), &batches_a[0])
                    .unwrap()
                    .written,
                1
            );
            let merged_b = build_sync_batches(&home_b, &mut store_b, &device_b.identity).unwrap();
            assert_eq!(
                apply_sync_batch(&home_a, &mut store_a, &device_a.device_id(), &merged_b[0])
                    .unwrap()
                    .written,
                1
            );
        }

        for store in [&store_a, &store_b] {
            assert_eq!(store.get(&item_id).unwrap().item, edited);
            assert_eq!(
                store.item_versions(&item_id).unwrap().len(),
                1,
                "rekeyed old value must be superseded, not retained as a false conflict"
            );
        }

        // Quiescent: another round writes zero records in either direction.
        let final_a = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
        let final_b = build_sync_batches(&home_b, &mut store_b, &device_b.identity).unwrap();
        assert_eq!(
            apply_sync_batch(&home_a, &mut store_a, &device_a.device_id(), &final_b[0])
                .unwrap()
                .written,
            0
        );
        assert_eq!(
            apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), &final_a[0])
                .unwrap()
                .written,
            0
        );
    }
}

#[test]
fn lower_version_edit_replaces_a_rekeyed_old_value() {
    let device_a = fixture("lower-ver-a");
    let device_b = fixture("lower-ver-b");
    let home_a = device_a.root.path().join("home");
    let home_b = device_b.root.path().join("home");
    let recipients = [device_a.identity.recipient(), device_b.identity.recipient()];
    let mut store_a = Store::open(&home_a, &device_a.identity, &recipients).unwrap();
    let mut store_b = Store::open(&home_b, &device_b.identity, &recipients).unwrap();
    enroll_peer(&mut store_a, &device_b, "b");
    enroll_peer(&mut store_b, &device_a, "a");

    let item_id = ItemId::new();
    let old_item = new_item_with_id(item_id.clone(), "old-value", "secret-old");
    store_a.add(&old_item).unwrap();
    let v1 = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
    apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), &v1[0]).unwrap();

    // A rekeys 4 times -> version 5 on A, still holding "old-value".
    for _ in 0..4 {
        store_a.rekey(&recipients).unwrap();
    }
    // B edits from v1 -> version 2 on B ("new-value").
    let new_value = new_item_with_id(item_id.clone(), "new-value", "secret-new");
    store_b.update(&new_value).unwrap();

    let batches_a = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
    let batches_b = build_sync_batches(&home_b, &mut store_b, &device_b.identity).unwrap();
    let version_a = batches_a[0].items[0].version;
    let version_b = batches_b[0].items[0].version;
    assert!(
        version_b < version_a,
        "B's edit version ({version_b}) must be lower than A's rekeyed version ({version_a})"
    );

    // Applying B's lower-version edit onto A must NOT be dropped by version comparison.
    let merged =
        apply_sync_batch(&home_a, &mut store_a, &device_a.device_id(), &batches_b[0]).unwrap();
    assert_eq!(merged.written, 1);
    assert_eq!(store_a.get(&item_id).unwrap().item, new_value);
    assert_eq!(store_a.item_versions(&item_id).unwrap().len(), 1);
    assert!(
        store_a.sync_row(&item_id).unwrap().unwrap().version > version_a,
        "re-sealed version must exceed A's prior rekeyed version"
    );

    // Propagate back to B and verify quiescence.
    let updated_a = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
    assert_eq!(
        apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), &updated_a[0])
            .unwrap()
            .written,
        1
    );
    assert_eq!(store_b.get(&item_id).unwrap().item, new_value);
    let final_b = build_sync_batches(&home_b, &mut store_b, &device_b.identity).unwrap();
    assert_eq!(
        apply_sync_batch(&home_a, &mut store_a, &device_a.device_id(), &final_b[0])
            .unwrap()
            .written,
        0
    );
}

#[test]
fn concurrent_edits_keep_both_values() {
    let device_a = fixture("both-vals-a");
    let device_b = fixture("both-vals-b");
    let home_a = device_a.root.path().join("home");
    let home_b = device_b.root.path().join("home");
    let recipients = [device_a.identity.recipient(), device_b.identity.recipient()];
    let mut store_a = Store::open(&home_a, &device_a.identity, &recipients).unwrap();
    let mut store_b = Store::open(&home_b, &device_b.identity, &recipients).unwrap();
    enroll_peer(&mut store_a, &device_b, "b");
    enroll_peer(&mut store_b, &device_a, "a");

    // Also add a single-head control item so we can compare clear wire metadata shapes.
    let single_id = ItemId::new();
    store_a
        .add(&new_item_with_id(single_id.clone(), "single", "only-one"))
        .unwrap();

    let item_id = ItemId::new();
    let base = Item {
        id: item_id.clone(),
        kind: ItemKind::Login,
        title: "shared-login".to_owned(),
        username: Some(SecretString::new("base-user".to_owned())),
        secret: SecretString::new("base-pass".to_owned()),
        origin: Some("https://base.test".to_owned()),
        fields: BTreeMap::from([("env".to_owned(), SecretString::new("base".to_owned()))]),
        tags: vec!["base".to_owned()],
        totp: None,
    };
    store_a.add(&base).unwrap();
    let init = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
    apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), &init[0]).unwrap();

    // Concurrent edits modifying every field differently on A and B.
    let edit_a = Item {
        id: item_id.clone(),
        kind: ItemKind::Login,
        title: "title-from-a".to_owned(),
        username: Some(SecretString::new("user-a".to_owned())),
        secret: SecretString::new("pass-a".to_owned()),
        origin: Some("https://a.test".to_owned()),
        fields: BTreeMap::from([("env".to_owned(), SecretString::new("prod-a".to_owned()))]),
        tags: vec!["team-a".to_owned()],
        totp: None,
    };
    let edit_b = Item {
        id: item_id.clone(),
        kind: ItemKind::Login,
        title: "title-from-b".to_owned(),
        username: Some(SecretString::new("user-b".to_owned())),
        secret: SecretString::new("pass-b".to_owned()),
        origin: Some("https://b.test".to_owned()),
        fields: BTreeMap::from([("env".to_owned(), SecretString::new("prod-b".to_owned()))]),
        tags: vec!["team-b".to_owned()],
        totp: None,
    };
    store_a.update(&edit_a).unwrap();
    store_b.update(&edit_b).unwrap();

    let batches_a = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
    let batches_b = build_sync_batches(&home_b, &mut store_b, &device_b.identity).unwrap();
    assert_eq!(
        apply_sync_batch(&home_a, &mut store_a, &device_a.device_id(), &batches_b[0])
            .unwrap()
            .written,
        1
    );
    assert_eq!(
        apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), &batches_a[0])
            .unwrap()
            .written,
        1
    );

    // Both stores keep both versions as whole heads (never merged field-by-field).
    for store in [&store_a, &store_b] {
        let versions = store.item_versions(&item_id).unwrap();
        assert_eq!(versions.len(), 2);
        let titles: BTreeSet<_> = versions.iter().filter_map(|v| v.title.as_deref()).collect();
        assert_eq!(titles, BTreeSet::from(["title-from-a", "title-from-b"]));
        let displayed = store.get(&item_id).unwrap().item;
        assert!(
            displayed == edit_a || displayed == edit_b,
            "displayed item must be one whole head, never a field-by-field merge"
        );
    }
    assert_eq!(
        store_a.get(&item_id).unwrap().item,
        store_b.get(&item_id).unwrap().item
    );

    // Clear wire metadata must never reveal that `item_id` has two versions.
    let merged_batches = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
    let single_json = serde_json::to_value(
        merged_batches[0]
            .items
            .iter()
            .find(|r| r.id == single_id.to_string())
            .unwrap(),
    )
    .unwrap();
    let conflicted_json = serde_json::to_value(
        merged_batches[0]
            .items
            .iter()
            .find(|r| r.id == item_id.to_string())
            .unwrap(),
    )
    .unwrap();
    let single_keys: BTreeSet<&str> = single_json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let conflicted_keys: BTreeSet<&str> = conflicted_json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        single_keys, conflicted_keys,
        "a multi-head live record must expose the exact same clear metadata keys as a single-head record"
    );
    let wire_text = serde_json::to_string(&merged_batches).unwrap();
    assert!(!wire_text.contains("title-from-a"));
    assert!(!wire_text.contains("title-from-b"));
    assert!(!wire_text.contains("pass-a"));
    assert!(!wire_text.contains("pass-b"));
}

#[test]
fn three_devices_converge_in_any_order() {
    let dev_a = fixture("three-a");
    let dev_b = fixture("three-b");
    let dev_c = fixture("three-c");
    let devices = [&dev_a, &dev_b, &dev_c];
    let recipients = [
        dev_a.identity.recipient(),
        dev_b.identity.recipient(),
        dev_c.identity.recipient(),
    ];

    let item_id = ItemId::new();
    let diverged_batches: Vec<Vec<VaultSyncV1>> = {
        let homes: Vec<_> = (0..3)
            .map(|i| devices[i].root.path().join(format!("seed-{i}")))
            .collect();
        let mut stores: Vec<Store<'_>> = (0..3)
            .map(|i| {
                let mut s = Store::open(&homes[i], &devices[i].identity, &recipients).unwrap();
                for (j, peer) in devices.iter().enumerate() {
                    if i != j {
                        enroll_peer(&mut s, peer, &format!("dev-{j}"));
                    }
                }
                s
            })
            .collect();
        stores[0]
            .add(&new_item_with_id(item_id.clone(), "base", "s0"))
            .unwrap();
        let seed = build_sync_batches(&homes[0], &mut stores[0], &devices[0].identity).unwrap();
        for i in 1..3 {
            apply_sync_batch(&homes[i], &mut stores[i], &devices[i].device_id(), &seed[0]).unwrap();
        }
        for (i, store) in stores.iter_mut().enumerate() {
            store
                .update(&new_item_with_id(
                    item_id.clone(),
                    &format!("branch-{i}"),
                    &format!("secret-{i}"),
                ))
                .unwrap();
        }
        (0..3)
            .map(|i| build_sync_batches(&homes[i], &mut stores[i], &devices[i].identity).unwrap())
            .collect()
    };

    // Every permutation of [0, 1, 2] gossip order must converge to the exact same 3-head state.
    let permutations: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let mut reference: Option<(Item, Vec<keyferryx_core::store::ItemVersionSummary>)> = None;
    for (perm_idx, perm) in permutations.iter().enumerate() {
        let dirs: Vec<_> = (0..3)
            .map(|i| devices[i].root.path().join(format!("perm-{perm_idx}-{i}")))
            .collect();
        let mut stores: Vec<Store<'_>> = (0..3)
            .map(|i| {
                let mut s = Store::open(&dirs[i], &devices[i].identity, &recipients).unwrap();
                for (j, peer) in devices.iter().enumerate() {
                    enroll_peer(&mut s, peer, &format!("dev-{j}"));
                }
                for batch in &diverged_batches[i] {
                    apply_sync_batch(&dirs[i], &mut s, &devices[i].device_id(), batch).unwrap();
                }
                s
            })
            .collect();

        // Run gossip rounds in the permutation's delivery order until quiescent.
        let mut converged = false;
        for _round in 0..6 {
            let mut total_written = 0;
            for &from in perm {
                let snapshot =
                    build_sync_batches(&dirs[from], &mut stores[from], &devices[from].identity)
                        .unwrap();
                for &to in perm {
                    if from == to {
                        continue;
                    }
                    for batch in &snapshot {
                        total_written += apply_sync_batch(
                            &dirs[to],
                            &mut stores[to],
                            &devices[to].device_id(),
                            batch,
                        )
                        .unwrap()
                        .written;
                    }
                }
            }
            if total_written == 0 {
                converged = true;
                break;
            }
        }
        assert!(converged, "permutation {perm:?} must reach quiescence");

        let displayed_0 = stores[0].get(&item_id).unwrap().item;
        let versions_0 = stores[0].item_versions(&item_id).unwrap();
        assert_eq!(
            versions_0.len(),
            3,
            "all three concurrent edits must survive"
        );
        for store in &stores[1..] {
            assert_eq!(store.get(&item_id).unwrap().item, displayed_0);
            assert_eq!(store.item_versions(&item_id).unwrap(), versions_0);
        }
        if let Some((ref_item, ref_versions)) = &reference {
            assert_eq!(&displayed_0, ref_item);
            assert_eq!(&versions_0, ref_versions);
        } else {
            reference = Some((displayed_0, versions_0));
        }
    }
}

#[test]
fn edit_beats_concurrent_delete() {
    for delete_first in [true, false] {
        let dev_a = fixture("edit-del-a");
        let dev_b = fixture("edit-del-b");
        let dev_c = fixture("edit-del-c");
        let home_a = dev_a.root.path().join("home");
        let home_b = dev_b.root.path().join("home");
        let home_c = dev_c.root.path().join("home");
        let recipients = [
            dev_a.identity.recipient(),
            dev_b.identity.recipient(),
            dev_c.identity.recipient(),
        ];
        let mut store_a = Store::open(&home_a, &dev_a.identity, &recipients).unwrap();
        let mut store_b = Store::open(&home_b, &dev_b.identity, &recipients).unwrap();
        let mut store_c = Store::open(&home_c, &dev_c.identity, &recipients).unwrap();
        for s in [&mut store_a, &mut store_b, &mut store_c] {
            enroll_peer(s, &dev_a, "a");
            enroll_peer(s, &dev_b, "b");
            enroll_peer(s, &dev_c, "c");
        }

        let item_id = ItemId::new();
        store_a
            .add(&new_item_with_id(item_id.clone(), "shared", "s0"))
            .unwrap();
        let init = build_sync_batches(&home_a, &mut store_a, &dev_a.identity).unwrap();
        apply_sync_batch(&home_b, &mut store_b, &dev_b.device_id(), &init[0]).unwrap();
        apply_sync_batch(&home_c, &mut store_c, &dev_c.device_id(), &init[0]).unwrap();

        // A deletes (sealed causal tombstone) while B concurrently edits.
        store_a.delete(&item_id).unwrap();
        let survived = new_item_with_id(item_id.clone(), "survived-edit", "s-live");
        store_b.update(&survived).unwrap();

        let batches_a = build_sync_batches(&home_a, &mut store_a, &dev_a.identity).unwrap();
        let batches_b = build_sync_batches(&home_b, &mut store_b, &dev_b.identity).unwrap();
        assert!(batches_a[0].items[0].deleted);
        assert!(batches_a[0].items[0].tombstone_blob_b64.is_some());

        // C (which did not edit) receives A's delete -> deleted cleanly.
        assert_eq!(
            apply_sync_batch(&home_c, &mut store_c, &dev_c.device_id(), &batches_a[0])
                .unwrap()
                .written,
            1
        );
        assert!(matches!(store_c.get(&item_id), Err(StoreError::NotFound)));

        // Between A and B, B's concurrent edit beats A's delete regardless of arrival order.
        if delete_first {
            // B already holds the winning live head at equal version 2, so applying A's
            // concurrent delete leaves B's merged state unchanged (written == 0); sending
            // B's live record to A then replaces A's tombstone (written == 1).
            assert_eq!(
                apply_sync_batch(&home_b, &mut store_b, &dev_b.device_id(), &batches_a[0])
                    .unwrap()
                    .written,
                0
            );
            let live_b = build_sync_batches(&home_b, &mut store_b, &dev_b.identity).unwrap();
            assert_eq!(
                apply_sync_batch(&home_a, &mut store_a, &dev_a.device_id(), &live_b[0])
                    .unwrap()
                    .written,
                1
            );
            // A resealed at version 3; B stores A's identical-state version 3 verbatim.
            let live_a = build_sync_batches(&home_a, &mut store_a, &dev_a.identity).unwrap();
            assert_eq!(
                apply_sync_batch(&home_b, &mut store_b, &dev_b.device_id(), &live_a[0])
                    .unwrap()
                    .written,
                1
            );
        } else {
            apply_sync_batch(&home_a, &mut store_a, &dev_a.device_id(), &batches_b[0]).unwrap();
        }
        // The first exchange may still raise a version; the ones after it must change nothing.
        let mut written = usize::MAX;
        for _ in 0..3 {
            let from_a = build_sync_batches(&home_a, &mut store_a, &dev_a.identity).unwrap();
            let from_b = build_sync_batches(&home_b, &mut store_b, &dev_b.identity).unwrap();
            let into_a =
                apply_sync_batch(&home_a, &mut store_a, &dev_a.device_id(), &from_b[0]).unwrap();
            let into_b =
                apply_sync_batch(&home_b, &mut store_b, &dev_b.device_id(), &from_a[0]).unwrap();
            written = into_a.written + into_b.written;
            if written == 0 {
                break;
            }
        }
        assert_eq!(written, 0, "both devices must settle");

        for store in [&store_a, &store_b] {
            assert_eq!(store.get(&item_id).unwrap().item, survived);
            let versions = store.item_versions(&item_id).unwrap();
            assert_eq!(versions.len(), 1);
            assert!(!versions[0].deleted);
        }
    }
}

/// Strict pre-upgrade wire shapes enforcing `deny_unknown_fields`, matching older Ferryx builds.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct LegacySyncItemRecord {
    id: String,
    version: i64,
    updated_at: i64,
    deleted: bool,
    blob_b64: String,
    writer_device_id: String,
    #[serde(default)]
    signature_b64: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct LegacyVaultSyncV1 {
    sender_device_id: String,
    batch_index: usize,
    total_batches: usize,
    items: Vec<LegacySyncItemRecord>,
    #[serde(default)]
    signature_b64: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct LegacyIntroducedDevice {
    device_id: String,
    x25519_recipient: String,
    ed25519_pub_b64: String,
    name: String,
    revoked: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct LegacyVaultDeviceIntroV1 {
    sender_device_id: String,
    devices: Vec<LegacyIntroducedDevice>,
    #[serde(default)]
    signature_b64: String,
}

#[test]
fn mixed_old_and_new_devices_converge_safely() {
    let new_a = fixture("mixed-new-a");
    let new_b = fixture("mixed-new-b");
    let old_o = fixture("mixed-old-o");
    let home_a = new_a.root.path().join("home");
    let home_b = new_b.root.path().join("home");
    let recipients = [
        new_a.identity.recipient(),
        new_b.identity.recipient(),
        old_o.identity.recipient(),
    ];
    let mut store_a = Store::open(&home_a, &new_a.identity, &recipients).unwrap();
    let mut store_b = Store::open(&home_b, &new_b.identity, &recipients).unwrap();
    for s in [&mut store_a, &mut store_b] {
        enroll_peer(s, &new_a, "new-a");
        enroll_peer(s, &new_b, "new-b");
        enroll_peer(s, &old_o, "old-o");
    }

    // 1. Introduction sent to an older peer omits `capabilities` and passes strict legacy decode.
    let legacy_intro =
        build_device_introduction_for_peer(&store_a, &new_a.identity, false).unwrap();
    let legacy_intro_bytes = serde_json::to_vec(&legacy_intro).unwrap();
    let _: LegacyVaultDeviceIntroV1 = serde_json::from_slice(&legacy_intro_bytes)
        .expect("older peer with deny_unknown_fields must accept legacy introduction");

    // 2. New peer deletes an item; export to an old peer strips tombstone fields while keeping
    //    both the batch signature and the legacy record signature valid.
    let deleted_by_new = ItemId::new();
    store_a
        .add(&new_item_with_id(
            deleted_by_new.clone(),
            "doomed",
            "s-doomed",
        ))
        .unwrap();
    store_a.delete(&deleted_by_new).unwrap();
    let for_old =
        build_sync_batches_for_peer(&home_a, &mut store_a, &new_a.identity, false).unwrap();
    let for_old_bytes = serde_json::to_vec(&for_old[0]).unwrap();
    let parsed_old: LegacyVaultSyncV1 = serde_json::from_slice(&for_old_bytes)
        .expect("older peer with deny_unknown_fields must accept stripped tombstone batch");
    assert_eq!(parsed_old.items.len(), 1);
    assert!(parsed_old.items[0].deleted);
    for_old[0].verify(&new_a.public).unwrap();
    // Verify the stripped record's legacy signature still verifies in keyferryx-core.
    let mut verify_home = Store::open(
        &old_o.root.path().join("verify-old"),
        &old_o.identity,
        &recipients,
    )
    .unwrap();
    enroll_peer(&mut verify_home, &new_a, "new-a");
    let raw = &for_old[0].items[0];
    verify_home
        .apply_sync_blob(
            &deleted_by_new,
            &SyncRecord {
                id: deleted_by_new.clone(),
                version: raw.version,
                updated_at: raw.updated_at,
                deleted: raw.deleted,
                blob: Vec::new(),
                writer_device_id: raw.writer_device_id.clone(),
                signature: BASE64.decode(&raw.signature_b64).unwrap(),
                tombstone_blob: None,
                tombstone_signature: None,
            },
        )
        .expect("stripped record signature must still verify on an older build");

    // 3. A tombstone written before the upgrade (legacy tombstone without tombstone_blob_b64)
    //    still deletes an item on new devices, while preserving the old content as restorable.
    let pre_upgrade_id = ItemId::new();
    let pre_item = new_item_with_id(pre_upgrade_id.clone(), "pre-upgrade", "secret-pre");
    let v1 = store_a.add(&pre_item).unwrap();
    let init_pre = build_sync_batches(&home_a, &mut store_a, &new_a.identity).unwrap();
    apply_sync_batch(&home_b, &mut store_b, &new_b.device_id(), &init_pre[0]).unwrap();

    // Older build decrypts new device's live blob as a flat `Item`.
    let live_blob = BASE64
        .decode(
            &init_pre[0]
                .items
                .iter()
                .find(|r| r.id == pre_upgrade_id.to_string())
                .unwrap()
                .blob_b64,
        )
        .unwrap();
    let old_plaintext = keyferryx_core::crypto::decrypt(&live_blob, &old_o.identity).unwrap();
    let old_parsed_item: Item = serde_json::from_slice(&old_plaintext).unwrap();
    assert_eq!(old_parsed_item, pre_item);

    // Older build sends a pre-upgrade legacy tombstone at a higher version.
    let legacy_tomb = signed_batch(
        &old_o,
        0,
        1,
        vec![legacy_tombstone_record(
            &pre_upgrade_id,
            v1.value() + 5,
            1_700_000_100,
            &old_o,
        )],
    );
    assert_eq!(
        apply_sync_batch(&home_a, &mut store_a, &new_a.device_id(), &legacy_tomb)
            .unwrap()
            .written,
        1
    );
    assert!(
        matches!(store_a.get(&pre_upgrade_id), Err(StoreError::NotFound)),
        "a tombstone written before the upgrade must still delete"
    );
    let restorable = store_a.item_versions(&pre_upgrade_id).unwrap();
    assert_eq!(restorable.len(), 1);
    assert!(restorable[0].deleted && restorable[0].restorable);
    assert_eq!(restorable[0].title.as_deref(), Some("pre-upgrade"));

    // Relaying A's legacy tombstone to B also deletes on B and converges with zero rewrites.
    let from_a = build_sync_batches(&home_a, &mut store_a, &new_a.identity).unwrap();
    apply_sync_batch(&home_b, &mut store_b, &new_b.device_id(), &from_a[0]).unwrap();
    assert!(matches!(
        store_b.get(&pre_upgrade_id),
        Err(StoreError::NotFound)
    ));
    let from_b = build_sync_batches(&home_b, &mut store_b, &new_b.identity).unwrap();
    assert_eq!(
        apply_sync_batch(&home_a, &mut store_a, &new_a.device_id(), &from_b[0])
            .unwrap()
            .written,
        0
    );

    // 4. Concurrent edit from an old build (flat payload) and a new build keeps both values.
    let shared_id = ItemId::new();
    let orig = new_item_with_id(shared_id.clone(), "orig", "s-orig");
    let v_orig = store_a.add(&orig).unwrap();
    store_a
        .update(&new_item_with_id(shared_id.clone(), "from-new", "s-new"))
        .unwrap();
    let old_edit = signed_batch(
        &old_o,
        0,
        1,
        vec![encrypted_legacy_record(
            &new_item_with_id(shared_id.clone(), "from-old", "s-old"),
            v_orig.value() + 1,
            1_700_000_200,
            &recipients,
            &old_o,
        )],
    );
    assert_eq!(
        apply_sync_batch(&home_a, &mut store_a, &new_a.device_id(), &old_edit)
            .unwrap()
            .written,
        1
    );
    let versions = store_a.item_versions(&shared_id).unwrap();
    assert_eq!(versions.len(), 2);
    let titles: BTreeSet<_> = versions.iter().filter_map(|v| v.title.as_deref()).collect();
    assert_eq!(titles, BTreeSet::from(["from-new", "from-old"]));
}

/// Faithful simulation of a pre-upgrade Ferryx device acting as a relay: enforces legacy
/// `deny_unknown_fields`, uses old `(version, writer)` LWW `apply_sync_blob`, and never stores or
/// emits `tombstone_blob_b64`.
struct OldRelay<'a> {
    fixture: &'a Fixture,
    store: Store<'a>,
    signatures: BTreeMap<String, (i64, Vec<u8>)>,
    pubkeys: BTreeMap<String, [u8; 32]>,
}

impl<'a> OldRelay<'a> {
    fn new(
        fixture: &'a Fixture,
        recipients: &[age::x25519::Recipient],
        peers: &[&Fixture],
    ) -> Self {
        let home = fixture.root.path().join("old-relay");
        let mut store = Store::open(&home, &fixture.identity, recipients).unwrap();
        let mut pubkeys = BTreeMap::new();
        for peer in peers {
            enroll_peer(&mut store, peer, "peer");
            pubkeys.insert(peer.device_id(), peer.public);
        }
        Self {
            fixture,
            store,
            signatures: BTreeMap::new(),
            pubkeys,
        }
    }

    fn receive(&mut self, batches: &[VaultSyncV1]) -> usize {
        let mut writes = 0;
        let local_id = self.fixture.device_id();
        for batch in batches {
            // Prove the sender stripped tombstones to the exact pre-upgrade JSON shape.
            let wire = serde_json::to_vec(batch).unwrap();
            let _: LegacyVaultSyncV1 = serde_json::from_slice(&wire)
                .expect("old relay must deserialize batch with deny_unknown_fields");
            let sender_pub = self.pubkeys.get(&batch.sender_device_id).unwrap();
            batch.verify(sender_pub).unwrap();
            for item in &batch.items {
                let id = ItemId::try_from(item.id.clone()).unwrap();
                if let Some((cur_v, _, _, cur_w, _)) = self.store.sync_blob(&id).unwrap() {
                    let eff_w = if cur_w.is_empty() {
                        local_id.as_str()
                    } else {
                        cur_w.as_str()
                    };
                    if (cur_v, eff_w) >= (item.version, item.writer_device_id.as_str()) {
                        continue;
                    }
                }
                let sig = BASE64.decode(&item.signature_b64).unwrap();
                self.store
                    .apply_sync_blob(
                        &id,
                        &SyncRecord {
                            id: id.clone(),
                            version: item.version,
                            updated_at: item.updated_at,
                            deleted: item.deleted,
                            blob: BASE64.decode(&item.blob_b64).unwrap(),
                            writer_device_id: item.writer_device_id.clone(),
                            signature: sig.clone(),
                            tombstone_blob: None,
                            tombstone_signature: None,
                        },
                    )
                    .unwrap();
                self.signatures.insert(item.id.clone(), (item.version, sig));
                writes += 1;
            }
        }
        writes
    }

    fn export(&self) -> Vec<VaultSyncV1> {
        let local_id = self.fixture.device_id();
        let mut records = Vec::new();
        for id in self.store.all_item_ids().unwrap() {
            let id_str = id.to_string();
            let (version, updated_at, deleted, writer, blob) =
                self.store.sync_blob(&id).unwrap().unwrap();
            let blob = blob.unwrap_or_default();
            let (writer_device_id, signature) = if !writer.is_empty() && writer != local_id {
                let (signed_v, sig) = self.signatures.get(&id_str).unwrap();
                assert_eq!(*signed_v, version);
                (writer, sig.clone())
            } else {
                let mut rec = SyncRecord {
                    id: id.clone(),
                    version,
                    updated_at,
                    deleted,
                    blob: blob.clone(),
                    writer_device_id: String::new(),
                    signature: Vec::new(),
                    tombstone_blob: None,
                    tombstone_signature: None,
                };
                rec.seal(&self.fixture.identity);
                (rec.writer_device_id, rec.signature)
            };
            records.push(SyncItemRecord {
                id: id_str,
                version,
                updated_at,
                deleted,
                blob_b64: if deleted {
                    String::new()
                } else {
                    BASE64.encode(&blob)
                },
                writer_device_id,
                signature_b64: BASE64.encode(signature),
                tombstone_blob_b64: None,
                tombstone_signature_b64: None,
            });
        }
        pack_batches(&self.fixture.identity, records).unwrap()
    }
}

#[test]
fn old_relay_between_new_peers() {
    let new_a = fixture("relay-new-a");
    let new_b = fixture("relay-new-b");
    let old_r = fixture("relay-old-r");
    let home_a = new_a.root.path().join("home");
    let home_b = new_b.root.path().join("home");
    let recipients = [
        new_a.identity.recipient(),
        new_b.identity.recipient(),
        old_r.identity.recipient(),
    ];
    let mut store_a = Store::open(&home_a, &new_a.identity, &recipients).unwrap();
    let mut store_b = Store::open(&home_b, &new_b.identity, &recipients).unwrap();
    for s in [&mut store_a, &mut store_b] {
        enroll_peer(s, &new_a, "new-a");
        enroll_peer(s, &new_b, "new-b");
        enroll_peer(s, &old_r, "old-r");
    }
    let mut relay = OldRelay::new(&old_r, &recipients, &[&new_a, &new_b, &old_r]);

    // Seed three shared items across A -> old relay -> B.
    let id_edit = ItemId::new();
    let id_del = ItemId::new();
    let id_del_conc = ItemId::new();
    store_a
        .add(&new_item_with_id(id_edit.clone(), "base-edit", "s0"))
        .unwrap();
    store_a
        .add(&new_item_with_id(id_del.clone(), "to-delete", "s-del"))
        .unwrap();
    store_a
        .add(&new_item_with_id(
            id_del_conc.clone(),
            "base-conc",
            "s-conc",
        ))
        .unwrap();

    let seed = build_sync_batches_for_peer(&home_a, &mut store_a, &new_a.identity, false).unwrap();
    relay.receive(&seed);
    for batch in &relay.export() {
        apply_sync_batch(&home_b, &mut store_b, &new_b.device_id(), batch).unwrap();
    }

    // Diverge on both new peers: concurrent edit, simple delete, and edit vs higher-version delete.
    store_b
        .update(&new_item_with_id(id_edit.clone(), "edit-b", "sb"))
        .unwrap();
    store_b
        .update(&new_item_with_id(
            id_del_conc.clone(),
            "b-conc-edit",
            "sb-conc",
        ))
        .unwrap();

    store_a
        .update(&new_item_with_id(id_edit.clone(), "edit-a", "sa"))
        .unwrap();
    store_a.delete(&id_del).unwrap();
    store_a.delete(&id_del_conc).unwrap();

    // Sync solely through the old relay for 5 rounds; assert zero rewrites after round 3.
    for round in 1..=5 {
        let mut writes = 0_usize;
        let from_a =
            build_sync_batches_for_peer(&home_a, &mut store_a, &new_a.identity, false).unwrap();
        writes += relay.receive(&from_a);
        let from_b =
            build_sync_batches_for_peer(&home_b, &mut store_b, &new_b.identity, false).unwrap();
        writes += relay.receive(&from_b);

        let from_relay = relay.export();
        for batch in &from_relay {
            writes += apply_sync_batch(&home_a, &mut store_a, &new_a.device_id(), batch)
                .unwrap()
                .written;
            writes += apply_sync_batch(&home_b, &mut store_b, &new_b.device_id(), batch)
                .unwrap()
                .written;
        }
        if round > 3 {
            assert_eq!(
                writes, 0,
                "no record may be rewritten after the third round (round {round} rewrote {writes})"
            );
        }
    }

    // Concurrent edit kept both values on both new peers and converged identically.
    for store in [&store_a, &store_b] {
        let versions = store.item_versions(&id_edit).unwrap();
        assert_eq!(versions.len(), 2);
        let titles: BTreeSet<_> = versions.iter().filter_map(|v| v.title.as_deref()).collect();
        assert_eq!(titles, BTreeSet::from(["edit-a", "edit-b"]));
    }
    assert_eq!(
        store_a.get(&id_edit).unwrap().item,
        store_b.get(&id_edit).unwrap().item
    );

    // Delete propagated through the old relay to B and left A's delete intact.
    assert!(matches!(store_a.get(&id_del), Err(StoreError::NotFound)));
    assert!(matches!(store_b.get(&id_del), Err(StoreError::NotFound)));

    // B's concurrent edit under the higher-version stripped delete was preserved as restorable.
    assert!(matches!(
        store_b.get(&id_del_conc),
        Err(StoreError::NotFound)
    ));
    let restorable = store_b.item_versions(&id_del_conc).unwrap();
    assert!(restorable
        .iter()
        .any(|v| v.restorable && v.title.as_deref() == Some("b-conc-edit")));
}

#[test]
fn undecryptable_record_is_parked() {
    let dev_a = fixture("park-a");
    let dev_b = fixture("park-b");
    let home_a = dev_a.root.path().join("home");
    let home_b = dev_b.root.path().join("home");
    let (audit_a, guard_a) = audit_and_guard(&home_a, &dev_a.identity);

    // A initially seals ONLY to itself (before B is a recipient).
    let mut store_a = Store::open(&home_a, &dev_a.identity, &[dev_a.identity.recipient()]).unwrap();
    let mut store_b = Store::open(&home_b, &dev_b.identity, &[dev_b.identity.recipient()]).unwrap();
    enroll_peer(&mut store_b, &dev_a, "a");

    let local_b_item = new_item("b-local", "b-secret");
    store_b.add(&local_b_item).unwrap();

    // A writes one live item and one deleted (sealed tombstone) item while sealed only to A.
    let secret_id = ItemId::new();
    let pre_join_item = new_item_with_id(secret_id.clone(), "pre-join", "top-secret-for-a");
    store_a.add(&pre_join_item).unwrap();
    let tomb_id = ItemId::new();
    store_a
        .add(&new_item_with_id(tomb_id.clone(), "pre-tomb", "gone"))
        .unwrap();
    store_a.delete(&tomb_id).unwrap();

    let unsealed_for_b = build_sync_batches(&home_a, &mut store_a, &dev_a.identity).unwrap();
    let merged = apply_sync_batch(
        &home_b,
        &mut store_b,
        &dev_b.device_id(),
        &unsealed_for_b[0],
    )
    .unwrap();
    assert_eq!(
        merged.written, 0,
        "undecryptable records are parked, not written"
    );
    assert_eq!(
        merged.skipped, 0,
        "authenticated records are parked, not skipped"
    );

    let parked_ids = parked_item_ids(&store_b).unwrap();
    assert!(parked_ids.contains(&secret_id.to_string()));
    assert!(parked_ids.contains(&tomb_id.to_string()));
    assert_eq!(
        parked_records(&store_b, &secret_id.to_string())
            .unwrap()
            .len(),
        1
    );
    assert!(matches!(store_b.get(&secret_id), Err(StoreError::NotFound)));
    assert_eq!(
        store_b.list().unwrap().len(),
        1,
        "parked records must not break listing decryptable items"
    );

    // Exporting B's snapshot must not treat parked items as missing or deleted, and must keep
    // them intact under A's original signature.
    let b_snapshot = build_sync_batches(&home_b, &mut store_b, &dev_b.identity).unwrap();
    let relayed_secret = b_snapshot[0]
        .items
        .iter()
        .find(|r| r.id == secret_id.to_string())
        .expect("parked item must be preserved in snapshot, never treated as missing");
    assert!(!relayed_secret.deleted);
    assert_eq!(relayed_secret.writer_device_id, dev_a.device_id());

    // An empty batch or unauthenticated record for the same id must not overwrite or clear it.
    let empty_batch = signed_batch(&dev_a, 0, 1, Vec::new());
    apply_sync_batch(&home_b, &mut store_b, &dev_b.device_id(), &empty_batch).unwrap();
    assert!(parked_item_ids(&store_b)
        .unwrap()
        .contains(&secret_id.to_string()));

    // Once A enrolls B (which rekeys A's items and sealed tombstones to `[A, B]`), B decrypts
    // both records cleanly and clears them from the parked set.
    let join_b = join_for(&dev_b, &[77_u8; 32]);
    let sas_b =
        request_device_join(&home_a, &mut store_a, join_b.clone(), &dev_a.pubkeys()).unwrap();
    let ctx_a = SyncContext {
        home: &home_a,
        identity: &dev_a.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    let enrolled = approve_device_join(
        &mut store_a,
        &audit_a,
        &guard_a,
        &ctx_a,
        &join_b.device_id,
        &sas_b,
    )
    .unwrap();
    for batch in &enrolled.batches {
        let applied = apply_sync_batch(&home_b, &mut store_b, &dev_b.device_id(), batch).unwrap();
        assert_eq!(applied.written, 2);
    }
    assert_eq!(store_b.get(&secret_id).unwrap().item, pre_join_item);
    assert!(matches!(store_b.get(&tomb_id), Err(StoreError::NotFound)));
    assert!(
        parked_item_ids(&store_b).unwrap().is_empty(),
        "parked records must be cleared once superseded by decryptable re-sealed records"
    );
}

#[test]
fn merging_more_than_sixteen_concurrent_heads_audits_item_heads_capped() {
    let dev_a = fixture("cap-heads-a");
    let dev_b = fixture("cap-heads-b");
    let home_a = dev_a.root.path().join("home");
    let (audit_a, guard_a) = audit_and_guard(&home_a, &dev_a.identity);
    let sink_a = DirectAuditSink {
        audit: &audit_a,
        guard: &guard_a,
    };
    let recipients = [dev_a.identity.recipient(), dev_b.identity.recipient()];
    let mut store_a = Store::open(&home_a, &dev_a.identity, &recipients).unwrap();
    enroll_peer(&mut store_a, &dev_b, "b");

    let item_id = ItemId::new();
    store_a
        .add(&new_item_with_id(item_id.clone(), "base", "s0"))
        .unwrap();
    let seed = build_sync_batches(&home_a, &mut store_a, &dev_a.identity).unwrap();

    // A edits once locally, and 16 independent diverged copies of B each make a distinct edit
    // (17 total concurrent heads -> 1 dropped at the 16-head cap).
    store_a
        .update(&new_item_with_id(item_id.clone(), "head-a", "sa"))
        .unwrap();

    for idx in 0..16_usize {
        let b_home = dev_b.root.path().join(format!("branch-{idx}"));
        let mut store_b = Store::open(&b_home, &dev_b.identity, &recipients).unwrap();
        enroll_peer(&mut store_b, &dev_a, "a");
        apply_sync_batch(&b_home, &mut store_b, &dev_b.device_id(), &seed[0]).unwrap();
        store_b
            .update(&new_item_with_id(
                item_id.clone(),
                &format!("head-b-{idx}"),
                &format!("sb-{idx}"),
            ))
            .unwrap();
        let batch = build_sync_batches(&b_home, &mut store_b, &dev_b.identity).unwrap();
        apply_sync_batch_with_sink(
            &home_a,
            &mut store_a,
            &sink_a,
            &dev_a.device_id(),
            &batch[0],
        )
        .unwrap();
    }

    assert_eq!(store_a.item_versions(&item_id).unwrap().len(), 16);
    assert!(
        audit_tail(&home_a)
            .iter()
            .any(|line| line.contains("\"item_heads_capped\"")
                && line.contains(&item_id.to_string())),
        "dropping concurrent heads beyond 16 must emit Event::ItemHeadsCapped"
    );
    audit_a.verify().unwrap();
}

#[test]
fn rekey_clears_all_relayed_signatures_atomically_and_preserves_other_meta() {
    let owner = fixture("rekey-sig-owner");
    let peer = fixture("rekey-sig-peer");
    let home_owner = owner.root.path().join("home");
    let home_peer = peer.root.path().join("home");
    let recipients = [owner.identity.recipient(), peer.identity.recipient()];

    let mut store_owner = Store::open(&home_owner, &owner.identity, &recipients).unwrap();
    let mut store_peer = Store::open(&home_peer, &peer.identity, &recipients).unwrap();
    enroll_peer(&mut store_owner, &owner, "owner");
    enroll_peer(&mut store_owner, &peer, "peer");
    enroll_peer(&mut store_peer, &owner, "owner");
    enroll_peer(&mut store_peer, &peer, "peer");

    let live_id = ItemId::new();
    let del_id = ItemId::new();
    store_peer
        .add(&new_item_with_id(live_id.clone(), "live", "s1"))
        .unwrap();
    store_peer
        .add(&new_item_with_id(del_id.clone(), "deleted", "s2"))
        .unwrap();
    store_peer.delete(&del_id).unwrap();

    let batches = build_sync_batches(&home_peer, &mut store_peer, &peer.identity).unwrap();
    for batch in &batches {
        apply_sync_batch(&home_owner, &mut store_owner, &owner.device_id(), batch).unwrap();
    }

    assert!(store_owner
        .get_meta(&record_signature_key(&live_id.to_string()))
        .unwrap()
        .is_some());
    assert!(store_owner
        .get_meta(&record_signature_key(&del_id.to_string()))
        .unwrap()
        .is_some());

    {
        let lock = crate::store_lock::acquire(&home_owner).unwrap();
        rekey_store_to_active_devices_with_lock(&mut store_owner, &owner.identity, &lock).unwrap();
    }

    assert!(
        store_owner
            .get_meta(&record_signature_key(&live_id.to_string()))
            .unwrap()
            .is_none(),
        "live item relayed signature must be removed atomically on rekey"
    );
    assert!(
        store_owner
            .get_meta(&record_signature_key(&del_id.to_string()))
            .unwrap()
            .is_none(),
        "tombstone relayed signature must be removed atomically on rekey"
    );
    assert!(
        store_owner
            .get_meta("vault.sync_item_ids")
            .unwrap()
            .is_some(),
        "unrelated sync meta keys must be preserved across signature wipe"
    );

    let re_exported = build_sync_batches(&home_owner, &mut store_owner, &owner.identity).unwrap();
    let exported_items: Vec<&SyncItemRecord> =
        re_exported.iter().flat_map(|b| b.items.iter()).collect();
    assert_eq!(exported_items.len(), 2);
    for rec in exported_items {
        assert_eq!(
            rec.writer_device_id,
            owner.device_id(),
            "post-rekey export must re-sign under owner"
        );
    }
}

#[test]
fn apply_sync_batch_with_preloaded_parked_ids_handles_empty_and_mixed_parked_live() {
    let owner = fixture("parked-preload-owner");
    let peer = fixture("parked-preload-peer");
    let home_owner = owner.root.path().join("home");
    let home_peer = peer.root.path().join("home");
    let shared_recipients = [owner.identity.recipient(), peer.identity.recipient()];

    let mut store_owner = Store::open(&home_owner, &owner.identity, &shared_recipients).unwrap();
    enroll_peer(&mut store_owner, &owner, "owner");
    enroll_peer(&mut store_owner, &peer, "peer");

    // 1) Empty parked_ids fast path: apply 25 live records from peer.
    let mut store_peer_shared =
        Store::open(&home_peer, &peer.identity, &shared_recipients).unwrap();
    enroll_peer(&mut store_peer_shared, &owner, "owner");
    enroll_peer(&mut store_peer_shared, &peer, "peer");
    for idx in 0..25_usize {
        store_peer_shared
            .add(&new_item(&format!("item-{idx}"), &format!("secret-{idx}")))
            .unwrap();
    }
    let live_batches =
        build_sync_batches(&home_peer, &mut store_peer_shared, &peer.identity).unwrap();
    let mut total_written = 0;
    for batch in &live_batches {
        total_written += apply_sync_batch(&home_owner, &mut store_owner, &owner.device_id(), batch)
            .unwrap()
            .written;
    }
    assert_eq!(total_written, 25);
    assert!(parked_item_ids(&store_owner).unwrap().is_empty());

    // 2) Inject an undecryptable parked record (sealed only to peer).
    let home_peer_only = peer.root.path().join("home-peer-only");
    let mut store_peer_only = Store::open(
        &home_peer_only,
        &peer.identity,
        &[peer.identity.recipient()],
    )
    .unwrap();
    enroll_peer(&mut store_peer_only, &peer, "peer");
    let parked_id = ItemId::new();
    store_peer_only
        .add(&new_item_with_id(parked_id.clone(), "pre-join", "hidden"))
        .unwrap();
    let parked_batches =
        build_sync_batches(&home_peer_only, &mut store_peer_only, &peer.identity).unwrap();
    for batch in &parked_batches {
        apply_sync_batch(&home_owner, &mut store_owner, &owner.device_id(), batch).unwrap();
    }
    assert!(parked_item_ids(&store_owner)
        .unwrap()
        .contains(&parked_id.to_string()));

    // 3) Re-seal that item to both devices at a higher version and apply alongside a new item.
    store_peer_shared
        .add(&new_item_with_id(parked_id.clone(), "re-sealed", "visible"))
        .unwrap();
    store_peer_shared
        .update(&new_item_with_id(
            parked_id.clone(),
            "re-sealed-v2",
            "visible-v2",
        ))
        .unwrap();
    let mixed_batches =
        build_sync_batches(&home_peer, &mut store_peer_shared, &peer.identity).unwrap();
    for batch in &mixed_batches {
        apply_sync_batch(&home_owner, &mut store_owner, &owner.device_id(), batch).unwrap();
    }
    assert!(
        !parked_item_ids(&store_owner)
            .unwrap()
            .contains(&parked_id.to_string()),
        "superseded parked item must be cleared when a decryptable update arrives"
    );
    assert_eq!(
        store_owner
            .get(&parked_id)
            .unwrap()
            .item
            .secret
            .expose_secret(),
        "visible-v2"
    );
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_rekey_clear_signatures_and_batch_apply() {
    let owner = fixture("bench-owner");
    let peer = fixture("bench-peer");
    let home_owner = owner.root.path().join("home");
    let home_peer = peer.root.path().join("home");
    let recipients = [owner.identity.recipient(), peer.identity.recipient()];

    let mut store_owner = Store::open(&home_owner, &owner.identity, &recipients).unwrap();
    let mut store_peer = Store::open(&home_peer, &peer.identity, &recipients).unwrap();
    enroll_peer(&mut store_owner, &owner, "owner");
    enroll_peer(&mut store_owner, &peer, "peer");
    enroll_peer(&mut store_peer, &owner, "owner");
    enroll_peer(&mut store_peer, &peer, "peer");

    for idx in 0..200_usize {
        store_peer
            .add(&new_item(&format!("bench-{idx}"), &format!("val-{idx}")))
            .unwrap();
    }
    let batches = build_sync_batches(&home_peer, &mut store_peer, &peer.identity).unwrap();

    let t_apply = std::time::Instant::now();
    for batch in &batches {
        apply_sync_batch(&home_owner, &mut store_owner, &owner.device_id(), batch).unwrap();
    }
    let apply_ms = t_apply.elapsed().as_secs_f64() * 1000.0;
    println!("10WH_BENCH vault.win4.apply_sync_batch_200 total_ms={apply_ms:.2}");

    let lock = crate::store_lock::acquire(&home_owner).unwrap();
    let t_clear = std::time::Instant::now();
    clear_all_record_signatures(&mut store_owner, &lock).unwrap();
    let clear_ms = t_clear.elapsed().as_secs_f64() * 1000.0;
    println!("10WH_BENCH vault.win2.clear_all_record_signatures_200 total_ms={clear_ms:.2}");
}
