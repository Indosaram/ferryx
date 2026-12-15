//! LWW convergence and unapproved-sender tests for `vault::device_sync`.

use base64::engine::general_purpose::STANDARD as BASE64;
use keyferryx_core::store::{ItemId, Store};

use super::tests::{enroll_peer, fixture, new_item_with_id, sealed_record, signed_batch};
use super::*;

#[test]
fn conflict_winner_is_order_independent() {
    let record = |version, writer: &str| SyncItemRecord {
        id: "item".to_owned(),
        version,
        updated_at: 0,
        deleted: false,
        blob_b64: String::new(),
        writer_device_id: writer.to_owned(),
        signature_b64: String::new(),
    };
    let low = record(1, "z");
    let high = record(2, "a");
    assert!(winning_record(&high, &low));
    assert!(!winning_record(&low, &high));
}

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

    // Both devices perform REAL Store::add and Store::update on the same item id, leaving
    // SQLite's stored sync_writer empty ("") on both stores at identical Lamport version 2.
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
    assert_eq!(batches_a[0].items[0].writer_device_id, id_a);
    assert_eq!(batches_b[0].items[0].writer_device_id, id_b);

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

    let (expected_writer, expected_title, expected_secret) = if id_a > id_b {
        (&id_a, "from-a", "secret-a-v2")
    } else {
        (&id_b, "from-b", "secret-b-v2")
    };
    for store in [&store_a, &store_b, &store_c1, &store_c2] {
        let resolved = store.get(&item_id).unwrap();
        assert_eq!(resolved.item.title, expected_title);
        assert_eq!(resolved.item.secret.expose_secret(), expected_secret);
    }

    // Multi-hop relay from C must preserve the winning original writer_device_id, not clobber with C.
    let relayed = build_sync_batches(&home_c1, &mut store_c1, &device_c.identity).unwrap();
    assert_eq!(relayed[0].sender_device_id, id_c);
    assert_eq!(relayed[0].items[0].writer_device_id, *expected_writer);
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

    let item_id = ItemId::new();
    let mut batch = signed_batch(
        &sender,
        0,
        1,
        vec![sealed_record(
            SyncItemRecord {
                id: item_id.to_string(),
                version: 1,
                updated_at: 1,
                deleted: false,
                blob_b64: BASE64.encode(b"honest-ciphertext"),
                writer_device_id: sender.device_id(),
                signature_b64: String::new(),
            },
            &sender,
        )],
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
    // A snapshot while the item is live is what makes its id durable in the tracked index:
    // `Store::delete` erases the blob and `Store::list` filters tombstones, so this is the only
    // point at which the id can be recorded before it disappears from the live set.
    let live_batches = build_sync_batches(&home_a, &mut store_a, &device_a.identity).unwrap();
    assert_eq!(live_batches.len(), 1);
    assert_eq!(live_batches[0].items.len(), 1);
    assert!(!live_batches[0].items[0].deleted);
    // The genuine ciphertext of the live row. Replaying this record is a real resurrection
    // attempt: it decrypts on the replica, so only the tombstone's higher version can stop it.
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
    assert_eq!(record.writer_device_id, device_a.device_id());
    for (name, tombstone_first) in [("delete-then-live", true), ("live-then-delete", false)] {
        let home = device_b.root.path().join(format!("home-{name}"));
        let mut replica = Store::open(&home, &device_b.identity, &recipients).unwrap();
        enroll_peer(&mut replica, &device_a, "device a");
        enroll_peer(&mut replica, &device_b, "device b");

        if tombstone_first {
            apply_sync_batch(&home, &mut replica, &device_b.device_id(), &tombstone[0]).unwrap();
        } else {
            // Prove the replay really would resurrect before the tombstone arrives: with the
            // stale record applied first the item is live and decryptable on this replica.
            let stale = signed_batch(&device_a, 0, 1, vec![live_record.clone()]);
            apply_sync_batch(&home, &mut replica, &device_b.device_id(), &stale).unwrap();
            assert_eq!(
                replica.get(&item_id).unwrap().item.secret.expose_secret(),
                "secret-canary"
            );
            apply_sync_batch(&home, &mut replica, &device_b.device_id(), &tombstone[0]).unwrap();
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

        // A late-arriving stale live record must lose to the higher-versioned tombstone.
        let stale = signed_batch(&device_a, 0, 1, vec![live_record.clone()]);
        apply_sync_batch(&home, &mut replica, &device_b.device_id(), &stale).unwrap();
        assert!(
            replica.get(&item_id).is_err(),
            "stale update resurrected the item"
        );
        let (version, _, deleted, writer, blob) = replica.sync_blob(&item_id).unwrap().unwrap();
        assert_eq!(version, delete_version.value());
        assert!(deleted);
        assert!(blob.is_none());
        assert_eq!(writer, device_a.device_id());

        let relay = build_sync_batches(&home, &mut replica, &device_b.identity).unwrap();
        assert_eq!(relay[0].items.len(), 1);
        assert!(relay[0].items[0].deleted);
        assert_eq!(relay[0].items[0].writer_device_id, device_a.device_id());
    }
}
