use super::*;
use age::secrecy::ExposeSecret;

#[test]
fn acl_strength_is_default_when_binary_scoped_creation_fails() {
    // Given
    let fallback_called = std::cell::Cell::new(false);
    // When
    let result = create_with_acl_fallback(
        || Err(IdentityError::InvalidSecret),
        || {
            fallback_called.set(true);
            Ok(())
        },
    );
    // Then
    assert_eq!(result.unwrap(), AclStrength::Default);
    assert!(fallback_called.get());
}

#[test]
fn acl_strength_is_binary_scoped_when_creation_succeeds() {
    // Given
    let fallback_called = std::cell::Cell::new(false);
    // When
    let result = create_with_acl_fallback(
        || Ok(()),
        || {
            fallback_called.set(true);
            Err(IdentityError::InvalidSecret)
        },
    );
    // Then
    assert_eq!(result.unwrap(), AclStrength::BinaryScoped);
    assert!(!fallback_called.get());
}

#[test]
fn creation_returns_storage_error_when_both_acl_paths_fail() {
    // Given
    let failure = || Err(IdentityError::InvalidSecret);
    // When
    let result = create_with_acl_fallback(failure, failure);
    // Then
    assert!(matches!(result, Err(IdentityError::InvalidSecret)));
}

#[test]
fn memory_roundtrip_preserves_public_keys_when_loaded_again() {
    // Given
    let store = MemoryStore::default();
    let device = DeviceId::new();
    let original = load_for_broker(&store, device).unwrap();
    // When
    let restored = load_for_broker(&store, device).unwrap();
    // Then
    assert_eq!(
        original.recipient().to_string(),
        restored.recipient().to_string()
    );
    assert_eq!(original.verifying_key(), restored.verifying_key());
    assert_eq!(restored.device_id(), device);
}

#[test]
fn debug_redacts_keys_when_identity_and_store_are_formatted() {
    // Given
    let store = MemoryStore::default();
    let identity = load_for_broker(&store, DeviceId::new()).unwrap();
    let age_secret = identity.age.to_string();
    let signing_secret = identity.signing.to_bytes();
    let encoded =
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, signing_secret);
    // When
    let output = format!(
        "{identity:?} {store:?} {:?}",
        store.load(identity.device_id()).unwrap()
    );
    // Then
    assert!(output.contains("[REDACTED]"));
    assert!(!output.contains(age_secret.expose_secret()));
    assert!(!output.contains(&encoded));
    assert!(!output.contains(&format!("{signing_secret:?}")));
}

#[test]
fn deletion_removes_identity_when_memory_store_is_used() {
    // Given
    let store = MemoryStore::default();
    let device = DeviceId::new();
    load_for_broker(&store, device).unwrap();
    // When
    store.delete(device).unwrap();
    // Then
    assert!(store.load(device).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn file_load_refuses_identity_when_permissions_are_0644() {
    use std::os::unix::fs::PermissionsExt;
    // Given
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("identity.age");
    std::fs::write(&path, b"not-a-secret").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let store = FileStore { path };
    // When
    let result = store.load(DeviceId::new());
    // Then
    assert!(matches!(result, Err(IdentityError::InsecurePermissions)));
}

#[cfg(unix)]
#[test]
fn file_roundtrip_preserves_identity_when_permissions_are_private() {
    use std::os::unix::fs::PermissionsExt;
    // Given
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("identity.age");
    let store = FileStore { path: path.clone() };
    let device = DeviceId::new();
    let original = load_for_broker(&store, device).unwrap();
    // When
    let restored = load_for_broker(&store, device).unwrap();
    // Then
    assert_eq!(
        original.recipient().to_string(),
        restored.recipient().to_string()
    );
    assert_eq!(original.verifying_key(), restored.verifying_key());
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn load_rejects_identity_when_serialized_secret_is_malformed() {
    // Given
    let store = MemoryStore::default();
    let device = DeviceId::new();
    store
        .store(device, &Secret(Zeroizing::new(b"invalid".to_vec())))
        .unwrap();
    // When
    let result = load_for_broker(&store, device);
    // Then
    assert!(matches!(result, Err(IdentityError::InvalidSecret)));
}

#[cfg(target_os = "linux")]
#[test]
fn a_holder_client_store_never_replaces_a_vault_made_with_another_store() {
    let home = tempfile::tempdir().unwrap();
    let store = FileStore::for_holder_client(home.path()).unwrap();
    load_for_broker(&store, DeviceId::new()).unwrap();
    std::fs::write(home.path().join("vault.db"), b"").unwrap();
    assert!(FileStore::for_holder_client(home.path()).is_ok());
    std::fs::remove_file(home.path().join("identity.age")).unwrap();
    assert!(matches!(
        FileStore::for_holder_client(home.path()),
        Err(IdentityError::FileFallbackDisabled)
    ));
}
