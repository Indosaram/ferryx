use super::*;
use crate::identity::{load_for_broker, DeviceId, MemoryStore};

#[test]
fn roundtrip_decrypts_for_both_recipients_when_two_are_named() {
    // Given
    let store = MemoryStore::default();
    let first = load_for_broker(&store, DeviceId::new()).unwrap();
    let second = load_for_broker(&store, DeviceId::new()).unwrap();
    let plaintext = b"KFX-CANARY-7f3a9";
    // When
    let ciphertext = encrypt(plaintext, &[first.recipient(), second.recipient()]).unwrap();
    // Then
    assert_eq!(decrypt(&ciphertext, &first).unwrap().as_slice(), plaintext);
    assert_eq!(decrypt(&ciphertext, &second).unwrap().as_slice(), plaintext);
    assert!(!ciphertext
        .windows(plaintext.len())
        .any(|part| part == plaintext));
}

#[test]
fn decrypt_fails_when_identity_is_not_a_recipient() {
    // Given
    let store = MemoryStore::default();
    let recipient = load_for_broker(&store, DeviceId::new()).unwrap();
    let stranger = load_for_broker(&store, DeviceId::new()).unwrap();
    let ciphertext = encrypt(b"secret", &[recipient.recipient()]).unwrap();
    // When
    let result = decrypt(&ciphertext, &stranger);
    // Then
    assert!(matches!(result, Err(CryptoError::Decrypt)));
}

#[test]
fn decrypt_fails_when_ciphertext_is_corrupted() {
    // Given
    let identity = load_for_broker(&MemoryStore::default(), DeviceId::new()).unwrap();
    let mut ciphertext = encrypt(b"secret", &[identity.recipient()]).unwrap();
    *ciphertext.last_mut().unwrap() ^= 1;
    // When
    let result = decrypt(&ciphertext, &identity);
    // Then
    assert!(matches!(result, Err(CryptoError::Decrypt)));
}

#[test]
fn encrypt_fails_when_recipient_list_is_empty() {
    // Given
    let recipients = [];
    // When
    let result = encrypt(b"secret", &recipients);
    // Then
    assert!(matches!(result, Err(CryptoError::Encrypt)));
}
