//! Batch size bound and cumulative vault item-limit tests for `vault::device_sync`.

use base64::engine::general_purpose::STANDARD as BASE64;
use keyferryx_core::store::{ItemId, Store};

use super::tests::{enroll_peer, fixture, sealed_record, signed_batch};
use super::*;

#[test]
fn batch_larger_than_one_mib_is_refused() {
    let owner = fixture("oversize");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &owner, "owner");
    let id = ItemId::new();
    let blob = BASE64.encode(vec![42_u8; MAX_SYNC_BATCH_BYTES + 1]);
    let batch = signed_batch(
        &owner,
        0,
        1,
        vec![SyncItemRecord {
            id: id.to_string(),
            version: 1,
            updated_at: 1,
            deleted: false,
            blob_b64: blob,
            writer_device_id: owner.device_id(),
            signature_b64: String::new(),
        }],
    );
    let error = apply_sync_batch(&home, &mut store, &owner.device_id(), &batch).unwrap_err();
    assert_eq!(error, DeviceSyncError::BatchTooLarge);
    assert!(store.sync_blob(&id).unwrap().is_none());
    assert_eq!(
        pack_batches(&owner.identity, batch.items).unwrap_err(),
        DeviceSyncError::BatchTooLarge
    );
}

#[test]
fn cumulative_batches_exceeding_item_limit_refuse_second_batch_atomically() {
    let owner = fixture("item-cap-owner");
    let sender = fixture("item-cap-sender");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &sender, "sender");

    let blob = BASE64.encode(b"opaque-ciphertext");
    let make_records = |count: usize| -> Vec<SyncItemRecord> {
        (0..count)
            .map(|_| {
                sealed_record(
                    SyncItemRecord {
                        id: ItemId::new().to_string(),
                        version: 1,
                        updated_at: 1,
                        deleted: false,
                        blob_b64: blob.clone(),
                        writer_device_id: sender.device_id(),
                        signature_b64: String::new(),
                    },
                    &sender,
                )
            })
            .collect()
    };

    let first_items = make_records(2_600);
    let first_batch = signed_batch(&sender, 0, 2, first_items.clone());
    let merged = apply_sync_batch(&home, &mut store, &owner.device_id(), &first_batch).unwrap();
    assert_eq!(merged.written, 2_600);

    let overflow_items = make_records(2_401);
    let overflow_batch = signed_batch(&sender, 1, 2, overflow_items.clone());
    let err = apply_sync_batch(&home, &mut store, &owner.device_id(), &overflow_batch).unwrap_err();
    assert_eq!(err, DeviceSyncError::ItemLimitReached);
    assert_eq!(err.code(), "SYNC_ITEM_LIMIT");
    for record in &overflow_items {
        let id = ItemId::try_from(record.id.clone()).unwrap();
        assert!(
            store.sync_blob(&id).unwrap().is_none(),
            "overflow batch must not leave partial writes"
        );
    }

    let exact_batch = signed_batch(&sender, 1, 2, make_records(2_400));
    assert_eq!(
        apply_sync_batch(&home, &mut store, &owner.device_id(), &exact_batch)
            .unwrap()
            .written,
        2_400
    );
    let mut updated_existing = first_items[0].clone();
    updated_existing.version = 2;
    let updated_existing = sealed_record(updated_existing, &sender);
    let update_batch = signed_batch(&sender, 0, 1, vec![updated_existing]);
    assert_eq!(
        apply_sync_batch(&home, &mut store, &owner.device_id(), &update_batch)
            .unwrap()
            .written,
        1
    );
}

#[test]
fn pack_batches_stays_within_one_mib_across_multi_digit_batch_counts() {
    let owner = fixture("pack-owner");
    let sender = fixture("pack-sender");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &sender, "sender");

    let sender_id = sender.device_id();
    let sample_pair = |raw_len: usize| -> Vec<SyncItemRecord> {
        let blob = BASE64.encode(vec![b'x'; raw_len]);
        (0..2)
            .map(|_| {
                sealed_record(
                    SyncItemRecord {
                        id: ItemId::new().to_string(),
                        version: 1,
                        updated_at: 1,
                        deleted: false,
                        blob_b64: blob.clone(),
                        writer_device_id: sender_id.clone(),
                        signature_b64: String::new(),
                    },
                    &sender,
                )
            })
            .collect()
    };
    let pair_len = |raw_len: usize| -> usize {
        serde_json::to_vec(&signed_batch(&sender, 0, 1, sample_pair(raw_len)))
            .unwrap()
            .len()
    };
    let mut lo = 300_000_usize;
    let mut hi = 400_000_usize;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if pair_len(mid) <= MAX_SYNC_BATCH_BYTES {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let slack = MAX_SYNC_BATCH_BYTES - pair_len(lo);
    assert!(slack < 8, "expected tight 1 MiB slack, got {slack}");
    let padded_ts = 10_i64.pow(u32::try_from(slack).unwrap());
    let blob = BASE64.encode(vec![b'x'; lo]);
    let exact_pair = vec![
        sealed_record(
            SyncItemRecord {
                id: ItemId::new().to_string(),
                version: 1,
                updated_at: 1,
                deleted: false,
                blob_b64: blob.clone(),
                writer_device_id: sender_id.clone(),
                signature_b64: String::new(),
            },
            &sender,
        ),
        sealed_record(
            SyncItemRecord {
                id: ItemId::new().to_string(),
                version: 1,
                updated_at: padded_ts,
                deleted: false,
                blob_b64: blob.clone(),
                writer_device_id: sender_id.clone(),
                signature_b64: String::new(),
            },
            &sender,
        ),
    ];
    assert_eq!(
        serde_json::to_vec(&signed_batch(&sender, 0, 1, exact_pair))
            .unwrap()
            .len(),
        MAX_SYNC_BATCH_BYTES
    );

    let records: Vec<SyncItemRecord> = (0..20)
        .map(|idx| {
            sealed_record(
                SyncItemRecord {
                    id: ItemId::new().to_string(),
                    version: 1,
                    updated_at: if idx % 2 == 0 { 1 } else { padded_ts },
                    deleted: false,
                    blob_b64: blob.clone(),
                    writer_device_id: sender_id.clone(),
                    signature_b64: String::new(),
                },
                &sender,
            )
        })
        .collect();
    let batches = pack_batches(&sender.identity, records).unwrap();
    assert!(
        batches.len() >= 10,
        "expected >= 10 batches, got {}",
        batches.len()
    );
    for batch in &batches {
        let wire_len = serde_json::to_vec(batch).unwrap().len();
        assert!(
            wire_len <= MAX_SYNC_BATCH_BYTES,
            "packed batch exceeded 1 MiB: {wire_len}"
        );
        apply_sync_batch(&home, &mut store, &owner.device_id(), batch).unwrap();
    }
}
