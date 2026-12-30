use super::*;
use base64::Engine;
use rusqlite::{params, Connection};

#[test]
fn store_connections_install_a_bounded_busy_timeout() {
    // Given
    let home = tempfile::tempdir().unwrap();
    // When
    let current = identity();
    let store = Store::open(home.path(), &current, &[current.recipient()]).unwrap();
    // Then
    let timeout: i64 = store
        .connection
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .unwrap();
    assert!(timeout > 0);
    assert_eq!(
        timeout,
        i64::try_from(crate::store::schema::BUSY_TIMEOUT.as_millis()).unwrap()
    );
}

#[test]
fn schema_uses_delete_journal_mode() {
    // Given
    let home = tempfile::tempdir().unwrap();
    // When
    let current = identity();
    let store = Store::open(home.path(), &current, &[current.recipient()]).unwrap();
    // Then
    let journal_mode: String = store
        .connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode.to_ascii_lowercase(), "delete");
}

#[test]
fn canary_and_encodings_are_absent_from_database_after_writes() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let mut item = item(ItemKind::Login, "KFX-CANARY-7f3a9");
    item.username = Some(SecretString::new("KFX-CANARY-7f3a9".to_owned()));
    item.origin = Some("KFX-CANARY-7f3a9".to_owned());
    item.tags = vec!["KFX-CANARY-7f3a9".to_owned()];
    item.fields.insert(
        "KFX-CANARY-7f3a9".to_owned(),
        SecretString::new("KFX-CANARY-7f3a9".to_owned()),
    );
    item.totp = Some(SecretString::new("KFX-CANARY-7f3a9".to_owned()));
    // When
    store.add(&item).unwrap();
    store.update(&item).unwrap();
    store.delete(&item.id).unwrap();
    drop(store);
    let database = std::fs::read(home.path().join("vault.db")).unwrap();
    // Then
    let canary = b"KFX-CANARY-7f3a9";
    let hex = canary
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let percent = canary
        .iter()
        .map(|byte| format!("%{byte:02X}"))
        .collect::<String>();
    for encoded in [
        String::from_utf8(canary.to_vec()).unwrap(),
        base64::engine::general_purpose::STANDARD.encode(canary),
        base64::engine::general_purpose::URL_SAFE.encode(canary),
        hex.clone(),
        hex.to_uppercase(),
        percent,
    ] {
        assert!(!database
            .windows(encoded.len())
            .any(|window| window == encoded.as_bytes()));
    }
}

#[test]
fn swapping_blobs_between_rows_rejects_both_items() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let first = item(ItemKind::Note, "first");
    let second = item(ItemKind::Note, "second");
    store.add(&first).unwrap();
    store.add(&second).unwrap();
    let connection = Connection::open(home.path().join("vault.db")).unwrap();
    let first_blob: Vec<u8> = connection
        .query_row(
            "SELECT blob FROM items WHERE id = ?1",
            [first.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let second_blob: Vec<u8> = connection
        .query_row(
            "SELECT blob FROM items WHERE id = ?1",
            [second.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    // When
    connection
        .execute(
            "UPDATE items SET blob = ?1 WHERE id = ?2",
            params![second_blob, first.id.to_string()],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE items SET blob = ?1 WHERE id = ?2",
            params![first_blob, second.id.to_string()],
        )
        .unwrap();
    // Then
    assert!(matches!(store.get(&first.id), Err(StoreError::Integrity)));
    assert!(matches!(store.get(&second.id), Err(StoreError::Integrity)));
}

#[test]
fn tampered_blob_is_rejected_without_breaking_other_items() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let first = item(ItemKind::Note, "first");
    let second = item(ItemKind::Note, "second");
    store.add(&first).unwrap();
    store.add(&second).unwrap();
    let connection = Connection::open(home.path().join("vault.db")).unwrap();
    let mut blob: Vec<u8> = connection
        .query_row(
            "SELECT blob FROM items WHERE id = ?1",
            [first.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    *blob.last_mut().unwrap() ^= 1;
    // When
    connection
        .execute(
            "UPDATE items SET blob = ?1 WHERE id = ?2",
            params![blob, first.id.to_string()],
        )
        .unwrap();
    // Then
    assert!(matches!(store.get(&first.id), Err(StoreError::Integrity)));
    assert_eq!(store.get(&second.id).unwrap().item, second);
}
