//! End-to-end sealing of one secret answer: X25519, RFC 5869 HKDF over HMAC-SHA256, and
//! XChaCha20-Poly1305, bound to [`canonical_secret_aad`].
//!
//! The phone (or the PWA) seals with a fresh ephemeral key against the ephemeral public key the
//! asking CLI generated; only that CLI process can open the envelope. Relays and the daemon carry
//! ciphertext only. The derivation is byte-identical in `mobile/src-tauri/src/biometric/mod.rs`
//! and `ui/src/remote/secretSeal.ts`, and all three are tested against one golden vector:
//!
//! ```text
//! aad    = canonical_secret_aad(machine_attach_pubkey, item_id, secret_name)
//! shared = X25519(sender_ephemeral_secret, recipient_ephemeral_public)   (all-zero refused)
//! prk    = HMAC-SHA256(key = SHA-256(aad), shared)
//! okm    = HMAC-SHA256(key = prk, "ferryx-secret-seal-v1" || 0x01)
//! sealed = XChaCha20-Poly1305(okm, nonce_24, aad, plaintext)
//! ```
//!
//! No type here implements `Debug`, and every secret intermediate is zeroized on drop.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

use super::inbox::{canonical_secret_aad, SealedSecretEnvelope};

/// The only envelope version this build seals and opens.
pub const SEAL_VERSION: u8 = 1;
/// HKDF `info` followed by the single-block counter byte (RFC 5869, T(1)).
pub const HKDF_INFO_T1: &[u8] = b"ferryx-secret-seal-v1\x01";
pub const NONCE_LEN: usize = 24;

/// Why a seal or an open failed. Carries no key, nonce or plaintext material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SealError {
    #[error("INVALID_KEY")]
    InvalidKey,
    #[error("LOW_ORDER_POINT")]
    LowOrderPoint,
    #[error("UNSUPPORTED_VERSION")]
    UnsupportedVersion,
    #[error("AAD_MISMATCH")]
    AadMismatch,
    #[error("DECRYPT_FAILED")]
    Decrypt,
    #[error("INVALID_ENVELOPE")]
    InvalidEnvelope,
}

impl SealError {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidKey => "INVALID_KEY",
            Self::LowOrderPoint => "LOW_ORDER_POINT",
            Self::UnsupportedVersion => "UNSUPPORTED_VERSION",
            Self::AadMismatch => "AAD_MISMATCH",
            Self::Decrypt => "DECRYPT_FAILED",
            Self::InvalidEnvelope => "INVALID_ENVELOPE",
        }
    }
}

/// The asking side's ephemeral X25519 key. Lives only in process RAM; zeroized on drop.
pub struct RecipientKey {
    secret: StaticSecret,
    public: PublicKey,
}

impl RecipientKey {
    /// A fresh key from the OS CSPRNG.
    pub fn generate() -> Self {
        Self::from_secret(StaticSecret::random_from_rng(OsRng))
    }

    fn from_secret(secret: StaticSecret) -> Self {
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    #[cfg(test)]
    pub(crate) fn from_secret_bytes(bytes: [u8; 32]) -> Self {
        Self::from_secret(StaticSecret::from(bytes))
    }

    pub fn public_bytes(&self) -> [u8; 32] {
        *self.public.as_bytes()
    }

    pub fn public_b64(&self) -> String {
        STANDARD.encode(self.public.as_bytes())
    }
}

/// Decodes a standard-base64 32-byte key.
pub fn decode_key_b64(value: &str) -> Result<[u8; 32], SealError> {
    STANDARD
        .decode(value.trim())
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
        .ok_or(SealError::InvalidKey)
}

/// Lowercase hex SHA-256 of the canonical AAD, as the inbox checks it.
pub fn aad_sha256_hex(aad: &[u8]) -> String {
    format!("{:x}", Sha256::digest(aad))
}

/// X25519 that refuses a non-contributory (low-order, all-zero) shared secret.
fn agree(secret: &StaticSecret, peer_public: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>, SealError> {
    let shared = secret.diffie_hellman(&PublicKey::from(*peer_public));
    if !shared.was_contributory() {
        return Err(SealError::LowOrderPoint);
    }
    Ok(Zeroizing::new(*shared.as_bytes()))
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts a key of any length");
    mac.update(message);
    let mut tag = mac.finalize().into_bytes();
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&tag);
    tag.as_mut_slice().zeroize();
    out
}

/// The 32-byte AEAD key: two-step HKDF-SHA256 (extract with salt = SHA-256(aad), expand T(1)).
pub(crate) fn derive_seal_key(shared: &[u8; 32], aad: &[u8]) -> Zeroizing<[u8; 32]> {
    let salt = Sha256::digest(aad);
    let prk = hmac_sha256(&salt, shared);
    hmac_sha256(prk.as_ref(), HKDF_INFO_T1)
}

fn seal_with(
    sender: StaticSecret,
    nonce: [u8; NONCE_LEN],
    machine_attach_pubkey: &[u8; 32],
    item_id: &str,
    secret_name: &str,
    recipient_public: &[u8; 32],
    plaintext: &[u8],
) -> Result<SealedSecretEnvelope, SealError> {
    let sender_public = PublicKey::from(&sender);
    let shared = agree(&sender, recipient_public)?;
    drop(sender);
    let aad = canonical_secret_aad(machine_attach_pubkey, item_id, secret_name);
    let key = derive_seal_key(&shared, &aad);
    drop(shared);
    let ciphertext = XChaCha20Poly1305::new(Key::from_slice(key.as_ref()))
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| SealError::InvalidEnvelope)?;
    Ok(SealedSecretEnvelope {
        version: SEAL_VERSION,
        sender_ephemeral_pubkey_b64: STANDARD.encode(sender_public.as_bytes()),
        nonce_b64: STANDARD.encode(nonce),
        ciphertext_b64: STANDARD.encode(ciphertext),
        aad_sha256: aad_sha256_hex(&aad),
    })
}

/// Seals `plaintext` for the holder of `recipient_public`. The sender key and the nonce always
/// come from the OS CSPRNG.
pub fn seal(
    machine_attach_pubkey: &[u8; 32],
    item_id: &str,
    secret_name: &str,
    recipient_public: &[u8; 32],
    plaintext: &[u8],
) -> Result<SealedSecretEnvelope, SealError> {
    let mut nonce = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce);
    seal_with(
        StaticSecret::random_from_rng(OsRng),
        nonce,
        machine_attach_pubkey,
        item_id,
        secret_name,
        recipient_public,
        plaintext,
    )
}

/// Opens an envelope with the asking side's key. `machine_attach_pubkey` must be this machine's
/// own key read locally, never one taken from the wire, so a relay that swaps the key fails here.
pub fn open(
    envelope: &SealedSecretEnvelope,
    machine_attach_pubkey: &[u8; 32],
    item_id: &str,
    secret_name: &str,
    recipient: &RecipientKey,
) -> Result<Zeroizing<Vec<u8>>, SealError> {
    if envelope.version != SEAL_VERSION {
        return Err(SealError::UnsupportedVersion);
    }
    let sender_public = decode_key_b64(&envelope.sender_ephemeral_pubkey_b64)?;
    let nonce = STANDARD
        .decode(&envelope.nonce_b64)
        .ok()
        .filter(|nonce| nonce.len() == NONCE_LEN)
        .ok_or(SealError::InvalidEnvelope)?;
    let ciphertext = STANDARD
        .decode(&envelope.ciphertext_b64)
        .map_err(|_| SealError::InvalidEnvelope)?;
    let aad = canonical_secret_aad(machine_attach_pubkey, item_id, secret_name);
    if envelope.aad_sha256 != aad_sha256_hex(&aad) {
        return Err(SealError::AadMismatch);
    }
    let shared = agree(&recipient.secret, &sender_public)?;
    let key = derive_seal_key(&shared, &aad);
    drop(shared);
    XChaCha20Poly1305::new(Key::from_slice(key.as_ref()))
        .decrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: &ciphertext,
                aad: &aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| SealError::Decrypt)
}

#[cfg(test)]
pub(crate) mod golden {
    //! The shared Rust/TS/mobile vector (RFC 7748 section 6.1 key pair as recipient and sender).
    //! Regenerate with `ui/scripts/emit-secret-seal-golden.mts`.
    pub const MACHINE_ATTACH_PUBKEY_B64: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";
    pub const ITEM_ID: &str = "inbox-item-0001";
    pub const SECRET_NAME: &str = "GITHUB_TOKEN";
    pub const RECIPIENT_SECRET_HEX: &str =
        "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
    pub const RECIPIENT_PUBLIC_B64: &str = "hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo=";
    pub const SENDER_SECRET_HEX: &str =
        "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb";
    pub const SENDER_PUBLIC_B64: &str = "3p7bfXt9wbTTW2HC7OQ1Nz+DQ8hbeGdNrfx+FG+IK08=";
    pub const NONCE_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYX";
    pub const PLAINTEXT: &str = "ferryx-golden-secret-value";
    pub const SHARED_HEX: &str = "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742";
    pub const AAD_SHA256: &str = "ca79db953dab9803f17c6ca26274d50ffaaac7371fbaf356862d6d83325957a0";
    pub const OKM_HEX: &str = "194290edc3cdf7e0f40c2ab2a3315489ba175c5d59d93264bf10d442b9fe3a96";
    pub const CIPHERTEXT_B64: &str = "CTut8gFw0zeLQmLhnCPV8wQ8eLJDbVEwoG+djVhM/+4mLDWrfUDWzy9H";

    pub fn hex32(hex: &str) -> [u8; 32] {
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).expect("hex"))
            .collect();
        bytes.try_into().expect("32 bytes")
    }

    pub fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::golden::*;
    use super::*;

    fn machine() -> [u8; 32] {
        decode_key_b64(MACHINE_ATTACH_PUBKEY_B64).unwrap()
    }

    fn recipient() -> RecipientKey {
        RecipientKey::from_secret_bytes(hex32(RECIPIENT_SECRET_HEX))
    }

    fn golden_envelope() -> SealedSecretEnvelope {
        let nonce: [u8; NONCE_LEN] = STANDARD.decode(NONCE_B64).unwrap().try_into().unwrap();
        seal_with(
            StaticSecret::from(hex32(SENDER_SECRET_HEX)),
            nonce,
            &machine(),
            ITEM_ID,
            SECRET_NAME,
            &recipient().public_bytes(),
            PLAINTEXT.as_bytes(),
        )
        .expect("golden seal")
    }

    #[test]
    fn the_golden_vector_seals_byte_for_byte() {
        assert_eq!(recipient().public_b64(), RECIPIENT_PUBLIC_B64);
        let envelope = golden_envelope();
        assert_eq!(envelope.version, 1);
        assert_eq!(envelope.sender_ephemeral_pubkey_b64, SENDER_PUBLIC_B64);
        assert_eq!(envelope.nonce_b64, NONCE_B64);
        assert_eq!(envelope.ciphertext_b64, CIPHERTEXT_B64);
        assert_eq!(envelope.aad_sha256, AAD_SHA256);
    }

    #[test]
    fn the_key_schedule_matches_the_golden_intermediates() {
        let shared = agree(
            &StaticSecret::from(hex32(SENDER_SECRET_HEX)),
            &recipient().public_bytes(),
        )
        .unwrap();
        assert_eq!(to_hex(shared.as_ref()), SHARED_HEX);
        let aad = canonical_secret_aad(&machine(), ITEM_ID, SECRET_NAME);
        assert_eq!(aad_sha256_hex(&aad), AAD_SHA256);
        assert_eq!(to_hex(derive_seal_key(&shared, &aad).as_ref()), OKM_HEX);
    }

    #[test]
    fn the_golden_envelope_opens_to_the_exact_plaintext() {
        let envelope = SealedSecretEnvelope {
            version: 1,
            sender_ephemeral_pubkey_b64: SENDER_PUBLIC_B64.into(),
            nonce_b64: NONCE_B64.into(),
            ciphertext_b64: CIPHERTEXT_B64.into(),
            aad_sha256: AAD_SHA256.into(),
        };
        let opened = open(&envelope, &machine(), ITEM_ID, SECRET_NAME, &recipient()).expect("open");
        assert_eq!(opened.as_slice(), PLAINTEXT.as_bytes());
    }

    #[test]
    fn a_random_seal_round_trips_and_never_repeats() {
        let key = RecipientKey::generate();
        let first = seal(&machine(), "item-a", "TOKEN", &key.public_bytes(), b"value").unwrap();
        let second = seal(&machine(), "item-a", "TOKEN", &key.public_bytes(), b"value").unwrap();
        assert_ne!(
            first.nonce_b64, second.nonce_b64,
            "the nonce comes from the CSPRNG"
        );
        assert_ne!(
            first.sender_ephemeral_pubkey_b64,
            second.sender_ephemeral_pubkey_b64
        );
        assert_eq!(
            open(&first, &machine(), "item-a", "TOKEN", &key)
                .unwrap()
                .as_slice(),
            b"value"
        );
    }

    #[test]
    fn swapping_any_bound_field_fails_closed() {
        let envelope = golden_envelope();
        let mut other_machine = machine();
        other_machine[0] ^= 1;
        for (machine_key, item_id, name) in [
            (other_machine, ITEM_ID, SECRET_NAME),
            (machine(), "inbox-item-0002", SECRET_NAME),
            (machine(), ITEM_ID, "OTHER_TOKEN"),
        ] {
            assert_eq!(
                open(&envelope, &machine_key, item_id, name, &recipient()).err(),
                Some(SealError::AadMismatch)
            );
            // A relay that also rewrites the digest still cannot pass the AEAD check.
            let mut forged = envelope.clone();
            forged.aad_sha256 = aad_sha256_hex(&canonical_secret_aad(&machine_key, item_id, name));
            assert_eq!(
                open(&forged, &machine_key, item_id, name, &recipient()).err(),
                Some(SealError::Decrypt)
            );
        }
    }

    #[test]
    fn tampered_ciphertext_and_a_wrong_recipient_fail_to_decrypt() {
        let mut envelope = golden_envelope();
        let mut bytes = STANDARD.decode(&envelope.ciphertext_b64).unwrap();
        bytes[0] ^= 0x80;
        envelope.ciphertext_b64 = STANDARD.encode(bytes);
        assert_eq!(
            open(&envelope, &machine(), ITEM_ID, SECRET_NAME, &recipient()).err(),
            Some(SealError::Decrypt)
        );
        let stranger = RecipientKey::generate();
        assert_eq!(
            open(
                &golden_envelope(),
                &machine(),
                ITEM_ID,
                SECRET_NAME,
                &stranger
            )
            .err(),
            Some(SealError::Decrypt)
        );
    }

    #[test]
    fn a_low_order_public_key_is_refused_both_ways() {
        assert_eq!(
            seal(&machine(), ITEM_ID, SECRET_NAME, &[0; 32], b"x").err(),
            Some(SealError::LowOrderPoint)
        );
        let mut envelope = golden_envelope();
        envelope.sender_ephemeral_pubkey_b64 = STANDARD.encode([0u8; 32]);
        assert_eq!(
            open(&envelope, &machine(), ITEM_ID, SECRET_NAME, &recipient()).err(),
            Some(SealError::LowOrderPoint)
        );
    }

    #[test]
    fn an_unknown_version_or_malformed_field_is_refused() {
        let mut envelope = golden_envelope();
        envelope.version = 2;
        assert_eq!(
            open(&envelope, &machine(), ITEM_ID, SECRET_NAME, &recipient()).err(),
            Some(SealError::UnsupportedVersion)
        );
        let mut envelope = golden_envelope();
        envelope.nonce_b64 = STANDARD.encode([0u8; 12]);
        assert_eq!(
            open(&envelope, &machine(), ITEM_ID, SECRET_NAME, &recipient()).err(),
            Some(SealError::InvalidEnvelope)
        );
        assert_eq!(decode_key_b64("AQID").err(), Some(SealError::InvalidKey));
    }
}
