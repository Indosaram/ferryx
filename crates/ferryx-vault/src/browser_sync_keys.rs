//! Hands the browser sync key from one vault device to another.
//!
//! Browser sync encrypts records with one symmetric key per account. A new device gets that key
//! from a device that already has it, over the vault's existing device trust: the devices the
//! vault approved with a six-digit SAS (`vault::device_sync`) are the only devices a key is
//! sealed to, and the only devices whose sealed copy is accepted.
//!
//! A sealed copy is age-encrypted to the recipient's vault X25519 recipient and signed with the
//! sender's vault Ed25519 key. The account service stores it as an opaque blob; it cannot read
//! it (no X25519 private key) and cannot forge one (no approved signing key), so a hostile
//! server cannot slip a device a key of its own choosing.
//!
//! The plaintext starts with a domain separator, and [`unseal`] refuses anything else. That keeps
//! the broker's unseal operation from decrypting a vault item, which is also age-encrypted to
//! the same identity.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use keyferryx_core::identity::Identity;
use keyferryx_core::store::Device;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

/// Plaintext and signature domain separator.
const DOMAIN: &[u8] = b"ferryx-browser-sync-key-v1\0";
/// Length of the symmetric sync key.
pub const SYNC_KEY_LEN: usize = 32;
/// Envelope format version.
pub const SEALED_KEY_VERSION: u8 = 1;

/// One device's sealed copy of the sync key, as the account service stores it in the `keys`
/// collection under the recipient's device id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SealedSyncKey {
    pub version: u8,
    pub signer_device_id: String,
    pub recipient_device_id: String,
    pub key_id: String,
    pub sealed_b64: String,
    pub signature_b64: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SealedKeyError {
    #[error("the sealed sync key is malformed")]
    Malformed,
    #[error("the sealed sync key is addressed to another device")]
    WrongRecipient,
    #[error("the sealed sync key was not signed by an approved vault device")]
    UntrustedSigner,
    #[error("the sealed sync key signature does not verify")]
    BadSignature,
    #[error("the sealed sync key could not be decrypted")]
    Decrypt,
    #[error("the sealed sync key belongs to another account or key")]
    Mismatch,
    #[error("the sync key could not be sealed")]
    Encrypt,
}

impl SealedKeyError {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Malformed => "SYNC_SEALED_KEY_MALFORMED",
            Self::WrongRecipient => "SYNC_SEALED_KEY_WRONG_RECIPIENT",
            Self::UntrustedSigner => "SYNC_SEALED_KEY_UNTRUSTED",
            Self::BadSignature => "SYNC_SEALED_KEY_BAD_SIGNATURE",
            Self::Decrypt => "SYNC_SEALED_KEY_DECRYPT",
            Self::Mismatch => "SYNC_SEALED_KEY_MISMATCH",
            Self::Encrypt => "SYNC_SEALED_KEY_ENCRYPT",
        }
    }
}

fn plaintext(account_id: &str, key_id: &str, key: &[u8; SYNC_KEY_LEN]) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(Vec::with_capacity(
        DOMAIN.len() + account_id.len() + key_id.len() + 34,
    ));
    out.extend_from_slice(DOMAIN);
    out.extend_from_slice(account_id.as_bytes());
    out.push(0);
    out.extend_from_slice(key_id.as_bytes());
    out.push(0);
    out.extend_from_slice(key);
    out
}

fn signed_message(
    signer: &str,
    recipient: &str,
    account_id: &str,
    key_id: &str,
    sealed: &[u8],
) -> Vec<u8> {
    let mut message = Vec::with_capacity(256);
    message.extend_from_slice(DOMAIN);
    message.extend_from_slice(b"signature\0");
    for part in [signer, recipient, account_id, key_id] {
        message.extend_from_slice(part.as_bytes());
        message.push(0);
    }
    message.extend_from_slice(&Sha256::digest(sealed));
    message
}

/// Seals `key` to every approved, unrevoked vault device other than `identity` itself.
///
/// # Errors
/// [`SealedKeyError::Encrypt`] when age encryption fails.
pub fn seal_for_devices(
    identity: &Identity,
    devices: &[Device],
    account_id: &str,
    key_id: &str,
    key: &[u8; SYNC_KEY_LEN],
) -> Result<Vec<SealedSyncKey>, SealedKeyError> {
    let signer = identity.device_id().to_string();
    let body = plaintext(account_id, key_id, key);
    devices
        .iter()
        .filter(|device| device.revoked_at.is_none())
        .filter(|device| device.device_id.to_string() != signer)
        .map(|device| {
            let recipient = device.device_id.to_string();
            let sealed = keyferryx_core::crypto::encrypt(
                &body,
                std::slice::from_ref(&device.x25519_recipient),
            )
            .map_err(|_| SealedKeyError::Encrypt)?;
            let signature = identity.sign(&signed_message(
                &signer, &recipient, account_id, key_id, &sealed,
            ));
            Ok(SealedSyncKey {
                version: SEALED_KEY_VERSION,
                signer_device_id: signer.clone(),
                recipient_device_id: recipient,
                key_id: key_id.to_string(),
                sealed_b64: BASE64.encode(&sealed),
                signature_b64: BASE64.encode(signature.to_bytes()),
            })
        })
        .collect()
}

/// Opens a sealed key addressed to `identity`, accepting it only when an approved, unrevoked
/// vault device signed it for this account and key id.
///
/// # Errors
/// A [`SealedKeyError`] naming the first check that failed.
pub fn unseal(
    identity: &Identity,
    devices: &[Device],
    account_id: &str,
    sealed: &SealedSyncKey,
) -> Result<Zeroizing<[u8; SYNC_KEY_LEN]>, SealedKeyError> {
    if sealed.version != SEALED_KEY_VERSION {
        return Err(SealedKeyError::Malformed);
    }
    let me = identity.device_id().to_string();
    if sealed.recipient_device_id != me {
        return Err(SealedKeyError::WrongRecipient);
    }
    let signer = devices
        .iter()
        .find(|device| {
            device.device_id.to_string() == sealed.signer_device_id && device.revoked_at.is_none()
        })
        .ok_or(SealedKeyError::UntrustedSigner)?;
    let bytes = BASE64
        .decode(sealed.sealed_b64.as_bytes())
        .map_err(|_| SealedKeyError::Malformed)?;
    let signature = BASE64
        .decode(sealed.signature_b64.as_bytes())
        .ok()
        .and_then(|raw| Signature::from_slice(&raw).ok())
        .ok_or(SealedKeyError::Malformed)?;
    let verifying = VerifyingKey::from_bytes(&signer.ed25519_pub)
        .map_err(|_| SealedKeyError::UntrustedSigner)?;
    verifying
        .verify(
            &signed_message(
                &sealed.signer_device_id,
                &me,
                account_id,
                &sealed.key_id,
                &bytes,
            ),
            &signature,
        )
        .map_err(|_| SealedKeyError::BadSignature)?;
    let opened =
        keyferryx_core::crypto::decrypt(&bytes, identity).map_err(|_| SealedKeyError::Decrypt)?;
    let expected_prefix_len = DOMAIN.len() + account_id.len() + 1 + sealed.key_id.len() + 1;
    if opened.len() != expected_prefix_len + SYNC_KEY_LEN || !opened.starts_with(DOMAIN) {
        return Err(SealedKeyError::Mismatch);
    }
    let expected = plaintext(account_id, &sealed.key_id, &[0; SYNC_KEY_LEN]);
    if opened[..expected_prefix_len] != expected[..expected_prefix_len] {
        return Err(SealedKeyError::Mismatch);
    }
    let mut key = Zeroizing::new([0u8; SYNC_KEY_LEN]);
    key.copy_from_slice(&opened[expected_prefix_len..]);
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use keyferryx_core::identity::{load_for_broker, DeviceId, MemoryStore};
    use keyferryx_core::store::UnixSeconds;

    fn identity() -> Identity {
        load_for_broker(&MemoryStore::default(), DeviceId::new()).unwrap()
    }

    fn device(identity: &Identity) -> Device {
        Device {
            device_id: identity.device_id(),
            x25519_recipient: identity.recipient(),
            ed25519_pub: identity.verifying_key().to_bytes(),
            name: "test".into(),
            added_at: UnixSeconds::new(1),
            revoked_at: None,
        }
    }

    #[test]
    fn a_key_sealed_by_an_approved_device_opens_on_the_recipient_only() {
        let (alice, bob, carol) = (identity(), identity(), identity());
        let key = [7u8; SYNC_KEY_LEN];
        let sealed =
            seal_for_devices(&alice, &[device(&alice), device(&bob)], "acct", "kid", &key).unwrap();
        assert_eq!(sealed.len(), 1, "never sealed to itself");
        let opened = unseal(&bob, &[device(&alice), device(&bob)], "acct", &sealed[0]).unwrap();
        assert_eq!(*opened, key);
        assert_eq!(
            unseal(&carol, &[device(&alice)], "acct", &sealed[0]).unwrap_err(),
            SealedKeyError::WrongRecipient
        );
    }

    #[test]
    fn an_unknown_or_revoked_signer_is_refused() {
        let (alice, bob) = (identity(), identity());
        let sealed =
            seal_for_devices(&alice, &[device(&bob)], "acct", "kid", &[1; SYNC_KEY_LEN]).unwrap();
        assert_eq!(
            unseal(&bob, &[], "acct", &sealed[0]).unwrap_err(),
            SealedKeyError::UntrustedSigner
        );
        let mut revoked = device(&alice);
        revoked.revoked_at = Some(UnixSeconds::new(2));
        assert_eq!(
            unseal(&bob, &[revoked], "acct", &sealed[0]).unwrap_err(),
            SealedKeyError::UntrustedSigner
        );
    }

    #[test]
    fn a_server_cannot_substitute_its_own_key_or_rebind_one() {
        let (alice, bob, mallory) = (identity(), identity(), identity());
        let trusted = [device(&alice), device(&bob)];
        let honest = seal_for_devices(&alice, &trusted, "acct", "kid", &[1; SYNC_KEY_LEN])
            .unwrap()
            .remove(0);

        // A blob anyone can make for bob's public recipient, but signed by an unapproved key.
        let forged = seal_for_devices(&mallory, &[device(&bob)], "acct", "kid", &[9; SYNC_KEY_LEN])
            .unwrap()
            .remove(0);
        assert_eq!(
            unseal(&bob, &trusted, "acct", &forged).unwrap_err(),
            SealedKeyError::UntrustedSigner
        );
        let mut relabelled = forged.clone();
        relabelled.signer_device_id = honest.signer_device_id.clone();
        assert_eq!(
            unseal(&bob, &trusted, "acct", &relabelled).unwrap_err(),
            SealedKeyError::BadSignature
        );

        // The honest blob replayed into another account or under another key id.
        assert_eq!(
            unseal(&bob, &trusted, "other", &honest).unwrap_err(),
            SealedKeyError::BadSignature
        );
        let mut rekeyed = honest.clone();
        rekeyed.key_id = "other".into();
        assert_eq!(
            unseal(&bob, &trusted, "acct", &rekeyed).unwrap_err(),
            SealedKeyError::BadSignature
        );
    }

    #[test]
    fn an_age_blob_without_the_domain_prefix_is_never_returned() {
        // A vault item is age-encrypted to the same identity. Signed by an approved device but
        // without the prefix, it must not come back out of unseal.
        let (alice, bob) = (identity(), identity());
        let blob =
            keyferryx_core::crypto::encrypt(b"vault item secret", &[bob.recipient()]).unwrap();
        let signature = alice.sign(&signed_message(
            &alice.device_id().to_string(),
            &bob.device_id().to_string(),
            "acct",
            "kid",
            &blob,
        ));
        let sealed = SealedSyncKey {
            version: SEALED_KEY_VERSION,
            signer_device_id: alice.device_id().to_string(),
            recipient_device_id: bob.device_id().to_string(),
            key_id: "kid".into(),
            sealed_b64: BASE64.encode(&blob),
            signature_b64: BASE64.encode(signature.to_bytes()),
        };
        assert_eq!(
            unseal(&bob, &[device(&alice)], "acct", &sealed).unwrap_err(),
            SealedKeyError::Mismatch
        );
    }
}
