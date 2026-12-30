use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

use super::{home_from, Store, StoreError};
use crate::{
    identity::{load_for_broker, DeviceId, Identity, MemoryStore},
    store::{Item, ItemId, ItemKind, SecretString},
};

mod causal_sync;
mod crud;
mod integrity;
mod rekey;
mod sync;

fn identity() -> Identity {
    load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("ephemeral identity")
}

fn item(kind: ItemKind, title: &str) -> Item {
    Item {
        id: ItemId::new(),
        kind,
        title: title.to_owned(),
        username: Some(SecretString::new("alice".to_owned())),
        secret: SecretString::new("KFX-CANARY-7f3a9".to_owned()),
        origin: Some("https://example.test".to_owned()),
        fields: BTreeMap::from([("custom".to_owned(), SecretString::new("value".to_owned()))]),
        tags: vec!["work".to_owned()],
        totp: Some(SecretString::new("JBSWY3DPEHPK3PXP".to_owned())),
    }
}

#[test]
fn configured_home_wins_when_both_sources_are_present() {
    // Given
    let configured = Some(OsString::from("/custom/home"));
    let data_dir = Some(PathBuf::from("/data"));
    // When
    let resolved = home_from(configured, data_dir);
    // Then
    assert_eq!(resolved.unwrap(), PathBuf::from("/custom/home"));
}

#[test]
fn empty_configured_home_falls_back_when_data_dir_exists() {
    // Given
    let configured = Some(OsString::new());
    let data_dir = Some(PathBuf::from("/data"));
    // When
    let resolved = home_from(configured, data_dir);
    // Then
    assert_eq!(resolved.unwrap(), PathBuf::from("/data").join("keyferryx"));
}

#[test]
fn missing_data_dir_without_configured_home_is_an_error() {
    // Given
    let configured = None;
    let data_dir = None;
    // When
    let resolved = home_from(configured, data_dir);
    // Then
    assert!(matches!(resolved, Err(StoreError::NoHome)));
}
