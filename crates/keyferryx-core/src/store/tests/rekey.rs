use super::*;

#[test]
fn rekey_grants_new_identity_and_excludes_removed_identity_from_future_writes() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let old = identity();
    let new = identity();
    let mut store = Store::open(home.path(), &old, &[old.recipient()]).unwrap();
    let existing = item(ItemKind::ApiKey, "existing");
    let before = store.add(&existing).unwrap();
    // When
    store.rekey(&[new.recipient()]).unwrap();
    let future = item(ItemKind::ApiKey, "future");
    store.add(&future).unwrap();
    // Then
    assert!(matches!(
        store.get(&existing.id),
        Err(StoreError::Integrity)
    ));
    assert!(matches!(store.get(&future.id), Err(StoreError::Integrity)));
    let new_store = Store::open(home.path(), &new, &[new.recipient()]).unwrap();
    let rotated = new_store.get(&existing.id).unwrap();
    assert_eq!(rotated.item, existing);
    assert!(rotated.version > before);
    assert_eq!(new_store.get(&future.id).unwrap().item, future);
}

#[test]
fn rekey_is_atomic_when_a_live_blob_is_corrupt() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let old = identity();
    let new = identity();
    let mut store = Store::open(home.path(), &old, &[old.recipient()]).unwrap();
    let first = item(ItemKind::Note, "first");
    let second = item(ItemKind::Note, "second");
    let before = store.add(&first).unwrap();
    store.add(&second).unwrap();
    let connection = rusqlite::Connection::open(home.path().join("vault.db")).unwrap();
    connection
        .execute(
            "UPDATE items SET blob = X'00' WHERE id = ?1",
            [second.id.to_string()],
        )
        .unwrap();
    // When
    let result = store.rekey(&[new.recipient()]);
    // Then
    assert!(matches!(result, Err(StoreError::Integrity)));
    assert_eq!(store.get(&first.id).unwrap().version, before);
    let future = item(ItemKind::Note, "future");
    store.add(&future).unwrap();
    assert_eq!(store.get(&future.id).unwrap().item, future);
    let new_store = Store::open(home.path(), &new, &[new.recipient()]).unwrap();
    assert!(matches!(
        new_store.get(&first.id),
        Err(StoreError::Integrity)
    ));
}

#[test]
fn empty_recipient_set_is_refused_even_when_vault_is_empty() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    // When
    let rekey = store.rekey(&[]);
    let open = Store::open(home.path(), &identity, &[]);
    // Then
    assert!(matches!(rekey, Err(StoreError::NoRecipients)));
    assert!(matches!(open, Err(StoreError::NoRecipients)));
}
