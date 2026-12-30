use super::*;
use crate::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use crate::store::{Device, SyncRecord, UnixSeconds};
use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

fn peer() -> Identity {
    load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("peer identity")
}

fn enroll(store: &mut Store<'_>, peer: &Identity, revoked: bool) {
    store
        .add_device(&Device {
            device_id: peer.device_id(),
            x25519_recipient: peer.recipient(),
            ed25519_pub: peer.verifying_key().to_bytes(),
            name: "peer".to_owned(),
            added_at: UnixSeconds::new(0),
            revoked_at: revoked.then(|| UnixSeconds::new(1)),
        })
        .expect("enroll peer");
}

fn record(id: &ItemId, version: i64, blob: Vec<u8>, deleted: bool) -> SyncRecord {
    SyncRecord {
        id: id.clone(),
        version,
        updated_at: 1_700_000_000 + version,
        deleted,
        blob,
        writer_device_id: String::new(),
        signature: Vec::new(),
        tombstone_blob: None,
        tombstone_signature: None,
    }
}

#[test]
fn sync_blob_reads_the_exact_encrypted_row() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let existing = item(ItemKind::Login, "peer item");
    let version = store.add(&existing).unwrap();
    // When
    let blob = store.sync_blob(&existing.id).unwrap();
    // Then
    let (stored_version, _, deleted, writer, stored_blob) = blob.unwrap();
    assert_eq!(stored_version, version.value());
    assert!(!deleted);
    assert_eq!(writer, "");
    assert!(stored_blob.is_some());
    assert_eq!(store.sync_blob(&ItemId::new()).unwrap(), None);
}

#[test]
fn apply_sync_blob_preserves_the_peer_ciphertext_and_writer() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let writer = peer();
    enroll(&mut store, &writer, false);
    let peer_item = item(ItemKind::ApiKey, "from peer");
    let source = tempfile::tempdir().unwrap();
    let mut source_store = Store::open(source.path(), &identity, &[identity.recipient()]).unwrap();
    source_store.add(&peer_item).unwrap();
    let peer_ciphertext = source_store
        .sync_blob(&peer_item.id)
        .unwrap()
        .unwrap()
        .4
        .unwrap();
    let mut incoming = record(&peer_item.id, 42, peer_ciphertext.clone(), false);
    incoming.seal(&writer);
    // When
    store.apply_sync_blob(&peer_item.id, &incoming).unwrap();
    // Then
    let (version, updated_at, deleted, stored_writer, blob) =
        store.sync_blob(&peer_item.id).unwrap().unwrap();
    assert_eq!(version, 42);
    assert_eq!(updated_at, incoming.updated_at);
    assert!(!deleted);
    assert_eq!(stored_writer, writer.device_id().to_string());
    assert_eq!(blob, Some(peer_ciphertext));
    assert_eq!(store.get(&peer_item.id).unwrap().item, peer_item);
}

#[test]
fn apply_sync_blob_ignores_an_older_version() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let writer = peer();
    enroll(&mut store, &writer, false);
    let existing = item(ItemKind::Note, "local");
    let version = store.add(&existing).unwrap();
    let (_, _, _, _, original_blob) = store.sync_blob(&existing.id).unwrap().unwrap();
    let mut stale = record(&existing.id, version.value() - 1, b"stale".to_vec(), false);
    stale.seal(&writer);
    // When
    store.apply_sync_blob(&existing.id, &stale).unwrap();
    // Then
    let (stored_version, _, _, stored_writer, blob) =
        store.sync_blob(&existing.id).unwrap().unwrap();
    assert_eq!(stored_version, version.value());
    assert_eq!(blob, original_blob);
    assert_eq!(stored_writer, "");
}

#[test]
fn apply_sync_blob_writes_a_tombstone() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let writer = peer();
    enroll(&mut store, &writer, false);
    let id = ItemId::new();
    let mut tombstone = record(&id, 7, Vec::new(), true);
    tombstone.seal(&writer);
    // When
    store.apply_sync_blob(&id, &tombstone).unwrap();
    // Then
    let (version, _, deleted, stored_writer, blob) = store.sync_blob(&id).unwrap().unwrap();
    assert_eq!(version, 7);
    assert!(deleted);
    assert_eq!(stored_writer, writer.device_id().to_string());
    assert_eq!(blob, None);
    assert!(matches!(store.get(&id), Err(StoreError::NotFound)));
}

#[test]
fn apply_sync_blob_refuses_a_writer_that_is_not_an_active_device() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let id = ItemId::new();
    // When a relay names no enrolled device at all and signs with its own key.
    let mut unknown = record(&id, 99, Vec::new(), true);
    unknown.seal(&peer());
    // Then it cannot tombstone the item.
    assert!(matches!(
        store.apply_sync_blob(&id, &unknown),
        Err(StoreError::SyncUnauthenticated)
    ));
    assert_eq!(store.sync_blob(&id).unwrap(), None);
}

#[test]
fn apply_sync_blob_refuses_a_copied_writer_id_without_a_signature() {
    // Given: an enrolled writer whose id a relay observes on the wire.
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let writer = peer();
    enroll(&mut store, &writer, false);
    let id = ItemId::new();
    // When the relay replays the exact writer id but cannot sign the new body.
    let mut forged = record(&id, 9_000, Vec::new(), true);
    forged.writer_device_id = writer.device_id().to_string();
    // Then the writer id alone authenticates nothing.
    assert!(matches!(
        store.apply_sync_blob(&id, &forged),
        Err(StoreError::SyncUnauthenticated)
    ));
    assert_eq!(store.sync_blob(&id).unwrap(), None);
}

#[test]
fn apply_sync_blob_refuses_a_record_signed_by_a_different_device() {
    // Given: two enrolled devices, only one of which signs.
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let named = peer();
    let impostor = peer();
    enroll(&mut store, &named, false);
    enroll(&mut store, &impostor, false);
    let id = ItemId::new();
    // When the impostor claims the named device's id and signs with its own key.
    let mut forged = record(&id, 11, Vec::new(), true);
    forged.seal(&impostor);
    forged.writer_device_id = named.device_id().to_string();
    // Then verification fails against the enrolled key for that id.
    assert!(matches!(
        store.apply_sync_blob(&id, &forged),
        Err(StoreError::SyncUnauthenticated)
    ));
    assert_eq!(store.sync_blob(&id).unwrap(), None);
}

#[test]
fn apply_sync_blob_refuses_a_body_changed_after_signing() {
    // Given: a record honestly signed by an enrolled device.
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let writer = peer();
    enroll(&mut store, &writer, false);
    let id = ItemId::new();
    let mut tampered = record(&id, 12, b"original".to_vec(), false);
    tampered.seal(&writer);
    // When a relay raises the version to win a conflict it did not sign.
    tampered.version = 12_000;
    // Then every signed field, including version, is bound.
    assert!(matches!(
        store.apply_sync_blob(&id, &tampered),
        Err(StoreError::SyncUnauthenticated)
    ));
    assert_eq!(store.sync_blob(&id).unwrap(), None);
}

#[test]
fn apply_sync_blob_refuses_a_revoked_device_that_signs_correctly() {
    // Given: a revoked device with a genuine key that still signs valid records.
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let revoked = peer();
    enroll(&mut store, &revoked, true);
    let id = ItemId::new();
    let mut record = record(&id, 20, Vec::new(), true);
    record.seal(&revoked);
    // When / Then: a valid signature does not outrank revocation.
    assert!(matches!(
        store.apply_sync_blob(&id, &record),
        Err(StoreError::SyncUnauthenticated)
    ));
    assert_eq!(store.sync_blob(&id).unwrap(), None);
}

#[test]
fn apply_sync_blob_refuses_a_record_signed_for_another_item() {
    // Given: an enrolled writer and a genuine record signed for its own item.
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let writer = peer();
    enroll(&mut store, &writer, false);
    let signed_for = ItemId::new();
    let mut record = record(&signed_for, 30, b"item-a-ciphertext".to_vec(), false);
    record.seal(&writer);
    // When: a relay presents that record under a different item id.
    let presented_as = ItemId::new();
    let error = store
        .apply_sync_blob(&presented_as, &record)
        .expect_err("a record signed for another item must be refused");
    // Then: the id argument is bound to the signed id, so nothing is written.
    assert!(matches!(error, StoreError::SyncUnauthenticated));
    assert_eq!(store.sync_blob(&presented_as).unwrap(), None);
    assert_eq!(store.sync_blob(&signed_for).unwrap(), None);
}

#[test]
fn apply_sync_blob_reports_busy_instead_of_waiting_forever_on_a_held_write_lock() {
    // Given: another connection holds the write lock, as a second process would.
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let writer = peer();
    enroll(&mut store, &writer, false);
    store
        .connection
        .busy_timeout(Duration::from_millis(50))
        .unwrap();
    let holder = Connection::open(home.path().join("vault.db")).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let id = ItemId::new();
    let mut incoming = record(&id, 5, b"ciphertext".to_vec(), false);
    incoming.seal(&writer);
    // When
    let error = store
        .apply_sync_blob(&id, &incoming)
        .expect_err("a held write lock must surface as a bounded failure");
    // Then: the wait is bounded and the caller can tell contention from corruption.
    match error {
        StoreError::Sqlite(sqlite) => {
            assert_eq!(sqlite.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
        }
        other => panic!("expected a SQLite failure, got {other:?}"),
    }
    assert_eq!(store.sync_blob(&id).unwrap(), None);
    holder.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn apply_sync_blob_rolls_back_the_row_when_writer_attribution_fails() {
    // Given: an enrolled writer and a vault that rejects the attribution write.
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let writer = peer();
    enroll(&mut store, &writer, false);
    let id = ItemId::new();
    let mut incoming = record(&id, 60, b"ciphertext".to_vec(), false);
    incoming.seal(&writer);
    Connection::open(home.path().join("vault.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_meta BEFORE INSERT ON meta \
             BEGIN SELECT RAISE(ABORT, 'meta write refused'); END",
        )
        .unwrap();
    // When: the row write succeeds but the attribution write cannot.
    let error = store
        .apply_sync_blob(&id, &incoming)
        .expect_err("a failed attribution must fail the whole apply");
    // Then: the item row was rolled back with it, so no row carries an unattributed blob.
    assert!(matches!(error, StoreError::Sqlite(_)));
    assert!(matches!(store.get(&id), Err(StoreError::NotFound)));
    assert!(store.list().unwrap().is_empty());
}

type SyncApplyBusySignal = (mpsc::Sender<()>, mpsc::Receiver<()>);

static SYNC_APPLY_BUSY_SIGNAL: std::sync::OnceLock<std::sync::Mutex<Option<SyncApplyBusySignal>>> =
    std::sync::OnceLock::new();

fn sync_apply_busy_handler(count: i32) -> bool {
    if count != 0 {
        // SQLite can invoke the handler again immediately; once we have already
        // waited for the holder to commit, keep retrying.
        return true;
    }
    let Some(lock) = SYNC_APPLY_BUSY_SIGNAL.get() else {
        return false;
    };
    let Ok(mut guard) = lock.lock() else {
        return false;
    };
    let Some((busy_tx, release_rx)) = guard.take() else {
        return false;
    };
    drop(guard);
    let _ = busy_tx.send(());
    // Block until the test commits the holder. Bounded so a broken test fails
    // instead of hanging forever; no hot spin.
    release_rx.recv_timeout(Duration::from_secs(30)).is_ok()
}

#[test]
fn apply_sync_blob_blocks_behind_another_writer_until_commit() {
    // Given: a holder transaction owns the write lock, and a second writer has a
    // busy handler that reports when SQLite makes it wait.
    let home = tempfile::tempdir().unwrap();
    // Identity is deliberately not Clone (it holds key material), and Store borrows it, so the
    // worker thread loads the same device identity from a shared in-memory keystore.
    let keystore = std::sync::Arc::new(MemoryStore::default());
    let device = DeviceId::new();
    let identity = load_for_broker(keystore.as_ref(), device).expect("ephemeral identity");
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let writer = peer();
    enroll(&mut store, &writer, false);

    let mut holder = Connection::open(home.path().join("vault.db")).unwrap();
    holder.busy_timeout(Duration::from_millis(2_000)).unwrap();
    let holder_tx = holder
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect("holder acquires the write lock");

    let id = ItemId::new();
    let mut incoming = record(&id, 5, b"ciphertext".to_vec(), false);
    incoming.seal(&writer);

    let (started_tx, started_rx) = mpsc::channel();
    let (busy_tx, busy_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    *SYNC_APPLY_BUSY_SIGNAL
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .expect("busy signal lock") = Some((busy_tx, release_rx));

    let home_path = home.path().to_path_buf();
    let keystore_for_thread = std::sync::Arc::clone(&keystore);
    let recipient_for_thread = identity.recipient();
    let incoming_for_thread = incoming.clone();
    let id_for_thread = id.clone();

    // When: a second writer tries to apply while the holder has the write lock.
    let worker = thread::spawn(move || {
        let identity_for_thread = load_for_broker(keystore_for_thread.as_ref(), device)
            .expect("reload the same identity in the worker");
        let mut other = Store::open(&home_path, &identity_for_thread, &[recipient_for_thread])
            .expect("open second store");
        other
            .connection
            .busy_handler(Some(sync_apply_busy_handler))
            .expect("install busy handler");
        started_tx.send(()).expect("signal start");
        let result = other.apply_sync_blob(&id_for_thread, &incoming_for_thread);
        done_tx.send(result).expect("send result");
    });

    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker started");
    busy_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("second writer must block on the holder write lock");
    assert!(
        done_rx.try_recv().is_err(),
        "second writer must not finish before the holder commits"
    );

    // Then: once the holder commits, release the blocked writer and verify it
    // completes successfully.
    holder_tx.commit().expect("commit holder");
    release_tx.send(()).expect("release busy handler");
    let result = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker finished after commit");
    worker.join().expect("worker join");
    result.expect("blocked apply succeeds after commit");

    let (version, _, deleted, stored_writer, blob) =
        store.sync_blob(&id).unwrap().expect("row present");
    assert_eq!(version, 5);
    assert!(!deleted);
    assert_eq!(stored_writer, writer.device_id().to_string());
    assert_eq!(blob, Some(b"ciphertext".to_vec()));
}
