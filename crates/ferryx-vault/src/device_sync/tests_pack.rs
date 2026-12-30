//! Batch size bound and cumulative vault item-limit tests for `vault::device_sync`.

use base64::engine::general_purpose::STANDARD as BASE64;
use keyferryx_core::store::{ItemId, Store};

use super::tests::{
    encrypted_legacy_record, enroll_peer, fixture, legacy_tombstone_record, new_item_with_id,
    sealed_record, signed_batch,
};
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
            tombstone_blob_b64: None,
            tombstone_signature_b64: None,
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

    let recipients = [owner.identity.recipient()];
    let make_tombstones = |count: usize| -> Vec<SyncItemRecord> {
        (0..count)
            .map(|_| legacy_tombstone_record(&ItemId::new(), 1, 1, &sender))
            .collect()
    };

    let live_id = ItemId::new();
    let mut first_items = Vec::with_capacity(2_600);
    first_items.push(encrypted_legacy_record(
        &new_item_with_id(live_id.clone(), "live-0", "secret-v1"),
        1,
        1,
        &recipients,
        &sender,
    ));
    first_items.extend(make_tombstones(2_599));
    let first_batch = signed_batch(&sender, 0, 2, first_items);
    let merged = apply_sync_batch(&home, &mut store, &owner.device_id(), &first_batch).unwrap();
    assert_eq!(merged.written, 2_600);

    let overflow_items = make_tombstones(2_401);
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

    let exact_batch = signed_batch(&sender, 1, 2, make_tombstones(2_400));
    assert_eq!(
        apply_sync_batch(&home, &mut store, &owner.device_id(), &exact_batch)
            .unwrap()
            .written,
        2_400
    );
    let updated_existing = encrypted_legacy_record(
        &new_item_with_id(live_id, "live-0", "secret-v2"),
        2,
        2,
        &recipients,
        &sender,
    );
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
    let sender = fixture("pack-sender");

    // Real ciphertext has a random length, so an exact fit needs opaque blobs.
    let make_record = |raw_len: usize, updated_at: i64| -> SyncItemRecord {
        sealed_record(
            SyncItemRecord {
                id: ItemId::new().to_string(),
                version: 1,
                updated_at,
                deleted: false,
                blob_b64: BASE64.encode(vec![b'x'; raw_len]),
                writer_device_id: sender.device_id(),
                signature_b64: String::new(),
                tombstone_blob_b64: None,
                tombstone_signature_b64: None,
            },
            &sender,
        )
    };
    let sample_pair = |raw_len: usize| -> Vec<SyncItemRecord> {
        vec![make_record(raw_len, 1), make_record(raw_len, 1)]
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
    let exact_pair = vec![make_record(lo, 1), make_record(lo, padded_ts)];
    assert_eq!(
        serde_json::to_vec(&signed_batch(&sender, 0, 1, exact_pair))
            .unwrap()
            .len(),
        MAX_SYNC_BATCH_BYTES
    );

    let records: Vec<SyncItemRecord> = (0..20)
        .map(|idx| make_record(lo, if idx % 2 == 0 { 1 } else { padded_ts }))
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
        batch.verify(&sender.public).unwrap();
    }
}

#[test]
fn pack_batches_exact_byte_limit_and_edge_sizes_1000_items() {
    let sender = fixture("pack-1000-sender");
    let make_record = |idx: usize, raw_len: usize| -> SyncItemRecord {
        sealed_record(
            SyncItemRecord {
                id: ItemId::new().to_string(),
                version: 1,
                updated_at: idx as i64 + 1,
                deleted: raw_len == 0,
                blob_b64: if raw_len == 0 {
                    String::new()
                } else {
                    BASE64.encode(vec![b'a' + (idx % 26) as u8; raw_len])
                },
                writer_device_id: sender.device_id(),
                signature_b64: String::new(),
                tombstone_blob_b64: None,
                tombstone_signature_b64: None,
            },
            &sender,
        )
    };
    let records: Vec<SyncItemRecord> = (0..1_000)
        .map(|i| match i % 20 {
            0 => make_record(i, 0),
            19 => make_record(i, 10_000),
            _ => make_record(i, 768),
        })
        .collect();
    let total_input = records.len();
    let batches = pack_batches(&sender.identity, records).unwrap();
    assert!(batches.len() >= 2, "expected multiple packed batches");
    let mut packed_count = 0usize;
    for batch in &batches {
        let wire_len = serde_json::to_vec(batch).unwrap().len();
        assert!(
            wire_len <= MAX_SYNC_BATCH_BYTES,
            "packed batch exceeded 1 MiB: {wire_len}"
        );
        batch.verify(&sender.public).unwrap();
        packed_count += batch.items.len();
    }
    assert_eq!(packed_count, total_input);
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_vault_pack_batches_1000_items() {
    let sender = fixture("pack-bench-sender");
    let records: Vec<SyncItemRecord> = (0..1_000)
        .map(|i| {
            sealed_record(
                SyncItemRecord {
                    id: ItemId::new().to_string(),
                    version: 1,
                    updated_at: i as i64 + 1,
                    deleted: false,
                    blob_b64: BASE64.encode(vec![b'z'; 768]),
                    writer_device_id: sender.device_id(),
                    signature_b64: String::new(),
                    tombstone_blob_b64: None,
                    tombstone_signature_b64: None,
                },
                &sender,
            )
        })
        .collect();
    let start = std::time::Instant::now();
    let batches = pack_batches(&sender.identity, records).unwrap();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    println!(
        "10WH_BENCH vault_pack_batches_1000 total_ms={elapsed_ms:.3} batches={}",
        batches.len()
    );
    assert!(!batches.is_empty());
}
