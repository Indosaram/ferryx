//! Record encryption for browser sync.
//!
//! One 32-byte root key per account (the "sync key"). It never leaves a device except sealed to
//! another approved vault device (`vault::browser_sync_keys`) or shown once as the recovery
//! secret. Records are encrypted with XChaCha20-Poly1305 under a key derived from the root with
//! HMAC-SHA256, with a fresh random 24-byte nonce per record. The associated data binds the
//! collection, record id and server version, so the server cannot serve a blob as another
//! record, or an old blob under a newer version.
//!
//! Wire layout of a record blob: `"FXS1" || nonce(24) || ciphertext+tag`.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

pub const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 24;
const MAGIC: &[u8; 4] = b"FXS1";
const AAD_DOMAIN: &[u8] = b"ferryx-browser-sync-record-v1\0";
const ENC_LABEL: &[u8] = b"ferryx-browser-sync-enc-v1";
const KEY_ID_DOMAIN: &[u8] = b"ferryx-browser-sync-key-id-v1\0";
const RECOVERY_PREFIX: &str = "FXS1";
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SyncCryptoError {
    #[error("the record blob is malformed")]
    Malformed,
    #[error("the record failed authentication (wrong key, or moved or replayed by the server)")]
    Authentication,
    #[error("the recovery secret is not valid")]
    InvalidRecoverySecret,
}

/// The account's root sync key. Zeroized on drop; `Debug` never prints it.
#[derive(Clone)]
pub struct SyncKey(Zeroizing<[u8; KEY_LEN]>);

impl std::fmt::Debug for SyncKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SyncKey({})", self.key_id())
    }
}

impl SyncKey {
    #[must_use]
    pub fn generate() -> Self {
        let mut bytes = Zeroizing::new([0u8; KEY_LEN]);
        rand::rngs::OsRng.fill_bytes(bytes.as_mut());
        Self(bytes)
    }

    #[must_use]
    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// # Errors
    /// [`SyncCryptoError::Malformed`] when `bytes` is not exactly [`KEY_LEN`] long.
    pub fn from_slice(bytes: &[u8]) -> Result<Self, SyncCryptoError> {
        let array: [u8; KEY_LEN] = bytes.try_into().map_err(|_| SyncCryptoError::Malformed)?;
        Ok(Self::from_bytes(array))
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    /// Public fingerprint the server stores to tell devices which key the account uses.
    #[must_use]
    pub fn key_id(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(KEY_ID_DOMAIN);
        hash.update(self.0.as_ref());
        hash.finalize()[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn record_key(&self) -> Zeroizing<[u8; KEY_LEN]> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(self.0.as_ref())
            .expect("hmac takes any key length");
        mac.update(ENC_LABEL);
        let mut out = Zeroizing::new([0u8; KEY_LEN]);
        out.copy_from_slice(&mac.finalize().into_bytes());
        out
    }

    /// The recovery secret: the key in Crockford base32 with a 16-bit checksum, grouped for
    /// reading aloud, e.g. `FXS1-ABCDE-...`.
    #[must_use]
    pub fn recovery_secret(&self) -> String {
        let mut payload = Zeroizing::new(self.0.to_vec());
        payload.extend_from_slice(&Sha256::digest(self.0.as_ref())[..2]);
        let encoded = Zeroizing::new(base32_encode(&payload));
        let groups: Vec<&str> = encoded
            .as_bytes()
            .chunks(5)
            .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
            .collect();
        format!("{RECOVERY_PREFIX}-{}", groups.join("-"))
    }

    /// Parses a recovery secret, tolerating case, spaces, dashes and the usual look-alikes
    /// (`O` for `0`, `I`/`L` for `1`).
    ///
    /// # Errors
    /// [`SyncCryptoError::InvalidRecoverySecret`] for a wrong length, character or checksum.
    pub fn from_recovery_secret(secret: &str) -> Result<Self, SyncCryptoError> {
        let cleaned: String = secret
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| match c.to_ascii_uppercase() {
                // Applied before the prefix check so a look-alike in `FXS1` is tolerated too.
                'O' => '0',
                'I' | 'L' => '1',
                other => other,
            })
            .collect();
        let body = cleaned
            .strip_prefix(RECOVERY_PREFIX)
            .ok_or(SyncCryptoError::InvalidRecoverySecret)?;
        let bytes =
            Zeroizing::new(base32_decode(body).ok_or(SyncCryptoError::InvalidRecoverySecret)?);
        if bytes.len() != KEY_LEN + 2 {
            return Err(SyncCryptoError::InvalidRecoverySecret);
        }
        let (key, check) = bytes.split_at(KEY_LEN);
        if Sha256::digest(key)[..2] != *check {
            return Err(SyncCryptoError::InvalidRecoverySecret);
        }
        Self::from_slice(key).map_err(|_| SyncCryptoError::InvalidRecoverySecret)
    }
}

fn aad(collection: &str, id: &str, version: i64) -> Vec<u8> {
    let mut out = Vec::with_capacity(AAD_DOMAIN.len() + collection.len() + id.len() + 10);
    out.extend_from_slice(AAD_DOMAIN);
    out.extend_from_slice(collection.as_bytes());
    out.push(0);
    out.extend_from_slice(id.as_bytes());
    out.push(0);
    out.extend_from_slice(&version.to_be_bytes());
    out
}

/// Encrypts one record for `(collection, id, version)`.
#[must_use]
pub fn seal_record(
    key: &SyncKey,
    collection: &str,
    id: &str,
    version: i64,
    plaintext: &[u8],
) -> Vec<u8> {
    let record_key = key.record_key();
    let cipher = XChaCha20Poly1305::new(record_key.as_ref().into());
    let mut nonce = [0u8; NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let aad = aad(collection, id, version);
    let sealed = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .expect("XChaCha20-Poly1305 encryption of an in-memory buffer cannot fail");
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + sealed.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    out
}

/// Decrypts one record, checking it belongs to `(collection, id, version)`.
///
/// # Errors
/// [`SyncCryptoError::Malformed`] for a short or unknown blob, and
/// [`SyncCryptoError::Authentication`] for a wrong key or a moved/replayed blob.
pub fn open_record(
    key: &SyncKey,
    collection: &str,
    id: &str,
    version: i64,
    blob: &[u8],
) -> Result<Zeroizing<Vec<u8>>, SyncCryptoError> {
    if blob.len() < MAGIC.len() + NONCE_LEN + 16 || &blob[..MAGIC.len()] != MAGIC {
        return Err(SyncCryptoError::Malformed);
    }
    let (nonce, sealed) = blob[MAGIC.len()..].split_at(NONCE_LEN);
    let record_key = key.record_key();
    let cipher = XChaCha20Poly1305::new(record_key.as_ref().into());
    let aad = aad(collection, id, version);
    cipher
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: sealed,
                aad: &aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| SyncCryptoError::Authentication)
}

fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 8 / 5 + 1);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(CROCKFORD[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(CROCKFORD[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 5 / 8);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for c in text.chars() {
        let value = CROCKFORD
            .iter()
            .position(|candidate| *candidate as char == c)? as u32;
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    // Leftover bits are padding and must be zero.
    if bits >= 5 || (buffer & ((1 << bits) - 1)) != 0 {
        return None;
    }
    Some(out)
}

#[cfg(test)]
#[path = "crypto_tests.rs"]
mod tests;
