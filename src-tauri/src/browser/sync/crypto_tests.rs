use super::*;

#[test]
fn a_record_round_trips_under_its_own_binding() {
    let key = SyncKey::generate();
    let blob = seal_record(&key, "bookmarks", "id-1", 3, b"{\"title\":\"x\"}");
    assert_eq!(&blob[..4], b"FXS1");
    assert_eq!(
        &*open_record(&key, "bookmarks", "id-1", 3, &blob).unwrap(),
        b"{\"title\":\"x\"}"
    );
}

#[test]
fn associated_data_binds_collection_id_and_version() {
    let key = SyncKey::generate();
    let blob = seal_record(&key, "bookmarks", "id-1", 3, b"payload");
    assert_eq!(
        open_record(&key, "history", "id-1", 3, &blob).unwrap_err(),
        SyncCryptoError::Authentication
    );
    assert_eq!(
        open_record(&key, "bookmarks", "id-2", 3, &blob).unwrap_err(),
        SyncCryptoError::Authentication
    );
    // A replay of version 3 served as version 4 is refused.
    assert_eq!(
        open_record(&key, "bookmarks", "id-1", 4, &blob).unwrap_err(),
        SyncCryptoError::Authentication
    );
}

#[test]
fn a_wrong_key_or_a_flipped_bit_fails_authentication() {
    let key = SyncKey::generate();
    let other = SyncKey::generate();
    let mut blob = seal_record(&key, "settings", "homePage", 1, b"payload");
    assert_eq!(
        open_record(&other, "settings", "homePage", 1, &blob).unwrap_err(),
        SyncCryptoError::Authentication
    );
    let last = blob.len() - 1;
    blob[last] ^= 1;
    assert_eq!(
        open_record(&key, "settings", "homePage", 1, &blob).unwrap_err(),
        SyncCryptoError::Authentication
    );
    assert_eq!(
        open_record(&key, "settings", "homePage", 1, b"FXS1short").unwrap_err(),
        SyncCryptoError::Malformed
    );
    assert_eq!(
        open_record(&key, "settings", "homePage", 1, &[0u8; 64]).unwrap_err(),
        SyncCryptoError::Malformed
    );
}

#[test]
fn nonces_are_fresh_per_record() {
    let key = SyncKey::generate();
    let a = seal_record(&key, "history", "h", 1, b"same");
    let b = seal_record(&key, "history", "h", 1, b"same");
    assert_ne!(a, b);
}

#[test]
fn the_recovery_secret_round_trips_and_tolerates_formatting() {
    let key = SyncKey::generate();
    let secret = key.recovery_secret();
    assert!(secret.starts_with("FXS1-"));
    assert_eq!(
        SyncKey::from_recovery_secret(&secret).unwrap().bytes(),
        key.bytes()
    );
    let sloppy = secret
        .to_lowercase()
        .replace('-', " ")
        .replace('0', "o")
        .replace('1', "l");
    assert_eq!(
        SyncKey::from_recovery_secret(&sloppy).unwrap().bytes(),
        key.bytes()
    );
}

#[test]
fn a_mistyped_recovery_secret_is_refused_by_its_checksum() {
    let secret = SyncKey::from_bytes([5; KEY_LEN]).recovery_secret();
    let mut chars: Vec<char> = secret.chars().collect();
    let index = 7;
    chars[index] = if chars[index] == 'A' { 'B' } else { 'A' };
    let typo: String = chars.into_iter().collect();
    assert_eq!(
        SyncKey::from_recovery_secret(&typo).unwrap_err(),
        SyncCryptoError::InvalidRecoverySecret
    );
    assert!(SyncKey::from_recovery_secret("FXS1-ABC").is_err());
    assert!(SyncKey::from_recovery_secret("not a secret").is_err());
    assert!(SyncKey::from_recovery_secret(&secret.replacen("FXS1", "FXS2", 1)).is_err());
}

#[test]
fn the_key_id_is_stable_public_and_distinct() {
    let key = SyncKey::from_bytes([1; KEY_LEN]);
    assert_eq!(key.key_id(), SyncKey::from_bytes([1; KEY_LEN]).key_id());
    assert_eq!(key.key_id().len(), 32);
    assert_ne!(key.key_id(), SyncKey::from_bytes([2; KEY_LEN]).key_id());
    assert_eq!(format!("{key:?}"), format!("SyncKey({})", key.key_id()));
}
