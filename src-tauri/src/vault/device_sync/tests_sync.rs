//! LWW convergence and unapproved-sender tests for `vault::device_sync`.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::store::{ItemId, Store};

use super::tests::{enroll_peer, fixture, new_item_with_id};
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

    let batches_a = build_sync_batches(&store_a, &id_a).unwrap();
    let batches_b = build_sync_batches(&store_b, &id_b).unwrap();
    assert_eq!(batches_a[0].items[0].writer_device_id, id_a);
    assert_eq!(batches_b[0].items[0].writer_device_id, id_b);

    // Direct bidirectional sync between the two concurrent writers.
    for batch in &batches_b {
        apply_sync_batch(&mut store_a, &id_a, batch).unwrap();
    }
    for batch in &batches_a {
        apply_sync_batch(&mut store_b, &id_b, batch).unwrap();
    }
    // Opposite-order replay on two independent replicas.
    for batch in &batches_a {
        apply_sync_batch(&mut store_c1, &id_c, batch).unwrap();
    }
    for batch in &batches_b {
        apply_sync_batch(&mut store_c1, &id_c, batch).unwrap();
    }
    for batch in &batches_b {
        apply_sync_batch(&mut store_c2, &id_c, batch).unwrap();
    }
    for batch in &batches_a {
        apply_sync_batch(&mut store_c2, &id_c, batch).unwrap();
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
    let relayed = build_sync_batches(&store_c1, &id_c).unwrap();
    assert_eq!(relayed[0].sender_device_id, id_c);
    assert_eq!(relayed[0].items[0].writer_device_id, *expected_writer);
}

#[test]
fn unapproved_sender_writes_zero_items() {
    let owner = fixture("unapproved-owner");
    let stranger = fixture("unapproved-stranger");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let item_id = ItemId::new();
    let batch = VaultSyncV1 {
        sender_device_id: stranger.device_id(),
        batch_index: 0,
        total_batches: 1,
        items: vec![SyncItemRecord {
            id: item_id.to_string(),
            version: 1,
            updated_at: 1,
            deleted: false,
            blob_b64: BASE64.encode(b"ciphertext"),
            writer_device_id: stranger.device_id(),
        }],
    };
    let error = apply_sync_batch(&mut store, &owner.device_id(), &batch).unwrap_err();
    assert_eq!(error, DeviceSyncError::DeviceNotApproved);
    assert_eq!(error.code(), "DEVICE_NOT_APPROVED");
    assert!(store.sync_blob(&item_id).unwrap().is_none());
}
