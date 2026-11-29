use super::*;
use crate::store::{Device, UnixSeconds};

#[test]
fn crud_versions_increase_across_items_and_tombstones() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let mut first = item(ItemKind::Login, "first");
    let second = item(ItemKind::ApiKey, "second");
    // When
    let added = store.add(&first).unwrap();
    let other = store.add(&second).unwrap();
    first.title = "changed".to_owned();
    first.secret = SecretString::new("replacement".to_owned());
    let updated = store.update(&first).unwrap();
    let deleted = store.delete(&first.id).unwrap();
    // Then
    assert!(added < other);
    assert!(other < updated);
    assert!(updated < deleted);
    assert!(matches!(store.get(&first.id), Err(StoreError::NotFound)));
    let summaries = store.list().unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].id, second.id);
    let connection = rusqlite::Connection::open(home.path().join("vault.db")).unwrap();
    let row: (i64, bool, Option<Vec<u8>>) = connection
        .query_row(
            "SELECT version, deleted, blob FROM items WHERE id = ?1",
            [first.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(row, (deleted.value(), true, None));
    assert!(matches!(store.update(&first), Err(StoreError::NotFound)));
    assert!(matches!(store.delete(&first.id), Err(StoreError::NotFound)));
}

#[test]
fn item_roundtrips_all_kinds_and_fields_after_reopening() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let items = [
        ItemKind::Login,
        ItemKind::ApiKey,
        ItemKind::Note,
        ItemKind::SshKey,
    ]
    .map(|kind| item(kind, "roundtrip"));
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    for item in &items {
        store.add(item).unwrap();
    }
    drop(store);
    // When
    let store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    // Then
    for item in &items {
        let loaded = store.get(&item.id).unwrap();
        assert_eq!(&loaded.item, item);
        let summary = store
            .list()
            .unwrap()
            .into_iter()
            .find(|summary| summary.id == item.id)
            .unwrap();
        assert_eq!(summary.kind, item.kind);
        assert_eq!(summary.title, item.title);
        assert_eq!(summary.origin, item.origin);
        assert_eq!(summary.tags, item.tags);
        assert_eq!(summary.version, loaded.version);
    }
}

#[test]
fn devices_and_meta_persist_updates_and_removals() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    let mut device = Device {
        device_id: identity.device_id(),
        x25519_recipient: identity.recipient(),
        ed25519_pub: identity.verifying_key().to_bytes(),
        name: "laptop".to_owned(),
        added_at: UnixSeconds::new(100),
        revoked_at: None,
    };
    store.add_device(&device).unwrap();
    store.set_meta("policy", b"signed bytes").unwrap();
    device.name = "renamed".to_owned();
    device.revoked_at = Some(UnixSeconds::new(101));
    // When
    store.update_device(&device).unwrap();
    store.set_meta("policy", b"replacement bytes").unwrap();
    drop(store);
    let mut store = Store::open(home.path(), &identity, &[identity.recipient()]).unwrap();
    // Then
    let loaded = store.get_device(device.device_id).unwrap().unwrap();
    assert_eq!(loaded.name, device.name);
    assert_eq!(loaded.revoked_at, device.revoked_at);
    assert_eq!(loaded.ed25519_pub, device.ed25519_pub);
    assert_eq!(
        loaded.x25519_recipient.to_string(),
        device.x25519_recipient.to_string()
    );
    assert_eq!(store.list_devices().unwrap().len(), 1);
    assert_eq!(
        store.get_meta("policy").unwrap(),
        Some(b"replacement bytes".to_vec())
    );
    assert_eq!(store.get_meta("missing").unwrap(), None);
    store.remove_device(device.device_id).unwrap();
    assert!(store.list_devices().unwrap().is_empty());
}

#[test]
fn debug_redacts_secret_bearing_item_fields() {
    // Given
    let item = item(ItemKind::Login, "visible title");
    // When
    let debug = format!("{item:?}");
    // Then
    for secret in ["KFX-CANARY-7f3a9", "alice", "JBSWY3DPEHPK3PXP", "value"] {
        assert!(!debug.contains(secret));
    }
    assert!(debug.contains("[REDACTED]"));
}
