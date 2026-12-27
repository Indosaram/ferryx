//! The envelope in which a phone hands one mailbox password to the mail watcher. The relay
//! forwards it and cannot open it. X25519 with a fresh sender key, HKDF-SHA256 and AES-256-GCM;
//! the associated data binds the key ID, device, mailbox handle and an increasing version, so an
//! envelope cannot be moved to another mailbox or replayed after a deletion.
//! `test_vector.json` pins the wire form for the phone and the watcher.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

pub const ENVELOPE_VERSION: u8 = 1;
const DOMAIN: &str = "ferryx-mail-watch-v1";
const NONCE_LEN: usize = 12;
/// Upper bound of the encoded ciphertext a watcher accepts.
pub const MAX_CIPHERTEXT_B64: usize = 8 * 1024;

/// Only password IMAP and POP3 can be watched; OAuth and EWS have no representation here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Imap,
    Pop3,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    pub protocol: Protocol,
    pub host: String,
    /// 993 or 995 for implicit TLS, 143 for STARTTLS, 110 for STLS.
    pub port: u16,
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("protocol", &self.protocol)
            .finish_non_exhaustive()
    }
}

impl Drop for Credentials {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.password.zeroize();
        self.username.zeroize();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Envelope {
    pub v: u8,
    pub key_id: String,
    /// Must be higher than every version the watcher has seen for this mailbox.
    pub version: u64,
    pub ephemeral_public_key: String,
    pub nonce: String,
    pub ciphertext: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SealError {
    #[error("unsupported envelope version")]
    UnsupportedVersion,
    #[error("invalid envelope encoding")]
    Encoding,
    #[error("invalid public key")]
    Key,
    #[error("the envelope does not open for this key, device and mailbox")]
    Authentication,
}

/// The watcher's public key the app was built with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedKey {
    pub key_id: String,
    pub public_key: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PinnedKeyError {
    /// This build has no watcher key, so fast alerts cannot be offered.
    #[error("no mail watcher key is configured in this build")]
    Unconfigured,
    #[error("the configured mail watcher key is invalid")]
    Invalid,
}

/// Build configuration: `FERRYX_MAIL_WATCH_KEY_ID` and `FERRYX_MAIL_WATCH_PUBLIC_KEY` (base64 of
/// the 32-byte X25519 key). A rotation ships the new pair; the watcher keeps the old private key
/// for as long as older apps are supported.
pub fn pinned_key() -> Result<PinnedKey, PinnedKeyError> {
    parse_pinned_key(
        option_env!("FERRYX_MAIL_WATCH_KEY_ID"),
        option_env!("FERRYX_MAIL_WATCH_PUBLIC_KEY"),
    )
}

pub fn parse_pinned_key(
    key_id: Option<&str>,
    public_key: Option<&str>,
) -> Result<PinnedKey, PinnedKeyError> {
    let set = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    match (set(key_id), set(public_key)) {
        (None, None) => Err(PinnedKeyError::Unconfigured),
        (Some(key_id), Some(encoded)) => Ok(PinnedKey {
            key_id,
            public_key: decode_array(&encoded).map_err(|_| PinnedKeyError::Invalid)?,
        }),
        _ => Err(PinnedKeyError::Invalid),
    }
}

fn decode_array<const N: usize>(encoded: &str) -> Result<[u8; N], SealError> {
    BASE64
        .decode(encoded)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(SealError::Encoding)
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> Zeroizing<[u8; 32]> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    for part in parts {
        mac.update(part);
    }
    Zeroizing::new(mac.finalize().into_bytes().into())
}

/// HKDF-SHA256 with one output block, salted with both public keys.
fn derive(shared: &[u8], ephemeral: &[u8; 32], recipient: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    let mut salt = [0u8; 64];
    salt[..32].copy_from_slice(ephemeral);
    salt[32..].copy_from_slice(recipient);
    let prk = hmac(&salt, &[shared]);
    hmac(prk.as_slice(), &[DOMAIN.as_bytes(), &[1]])
}

fn associated_data(key_id: &str, device_id: &str, mailbox_handle: &str, version: u64) -> Vec<u8> {
    format!("{DOMAIN}\0{key_id}\0{device_id}\0{mailbox_handle}\0{version}").into_bytes()
}

/// Seals `credentials` for one mailbox of one device.
pub fn seal(
    key: &PinnedKey,
    device_id: &str,
    mailbox_handle: &str,
    version: u64,
    credentials: &Credentials,
) -> Result<Envelope, SealError> {
    let mut ephemeral = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(ephemeral.as_mut());
    let mut nonce = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce);
    seal_with(
        key,
        *ephemeral,
        nonce,
        device_id,
        mailbox_handle,
        version,
        credentials,
    )
}

fn seal_with(
    key: &PinnedKey,
    ephemeral: [u8; 32],
    nonce: [u8; NONCE_LEN],
    device_id: &str,
    mailbox_handle: &str,
    version: u64,
    credentials: &Credentials,
) -> Result<Envelope, SealError> {
    let secret = StaticSecret::from(ephemeral);
    let ephemeral_public = PublicKey::from(&secret).to_bytes();
    let shared = secret.diffie_hellman(&PublicKey::from(key.public_key));
    if !shared.was_contributory() {
        return Err(SealError::Key);
    }
    let aead = derive(shared.as_bytes(), &ephemeral_public, &key.public_key);
    let plaintext =
        Zeroizing::new(serde_json::to_vec(credentials).map_err(|_| SealError::Encoding)?);
    let aad = associated_data(&key.key_id, device_id, mailbox_handle, version);
    let ciphertext = Aes256Gcm::new_from_slice(aead.as_slice())
        .map_err(|_| SealError::Key)?
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| SealError::Authentication)?;
    Ok(Envelope {
        v: ENVELOPE_VERSION,
        key_id: key.key_id.clone(),
        version,
        ephemeral_public_key: BASE64.encode(ephemeral_public),
        nonce: BASE64.encode(nonce),
        ciphertext: BASE64.encode(ciphertext),
    })
}

/// Opens an envelope with the private key named by its `key_id`.
pub fn open(
    private_key: &[u8; 32],
    device_id: &str,
    mailbox_handle: &str,
    envelope: &Envelope,
) -> Result<Credentials, SealError> {
    if envelope.v != ENVELOPE_VERSION {
        return Err(SealError::UnsupportedVersion);
    }
    if envelope.ciphertext.len() > MAX_CIPHERTEXT_B64 {
        return Err(SealError::Encoding);
    }
    let ephemeral: [u8; 32] = decode_array(&envelope.ephemeral_public_key)?;
    let nonce: [u8; NONCE_LEN] = decode_array(&envelope.nonce)?;
    let ciphertext = BASE64
        .decode(&envelope.ciphertext)
        .map_err(|_| SealError::Encoding)?;
    let secret = StaticSecret::from(*private_key);
    let shared = secret.diffie_hellman(&PublicKey::from(ephemeral));
    if !shared.was_contributory() {
        return Err(SealError::Key);
    }
    let aead = derive(
        shared.as_bytes(),
        &ephemeral,
        &PublicKey::from(&secret).to_bytes(),
    );
    let aad = associated_data(
        &envelope.key_id,
        device_id,
        mailbox_handle,
        envelope.version,
    );
    let plaintext = Zeroizing::new(
        Aes256Gcm::new_from_slice(aead.as_slice())
            .map_err(|_| SealError::Key)?
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| SealError::Authentication)?,
    );
    serde_json::from_slice(&plaintext).map_err(|_| SealError::Encoding)
}

/// The public key of a private key, for configuring a build.
pub fn public_key(private_key: &[u8; 32]) -> [u8; 32] {
    PublicKey::from(&StaticSecret::from(*private_key)).to_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vector() -> serde_json::Value {
        serde_json::from_str(include_str!("test_vector.json")).unwrap()
    }

    fn array<const N: usize>(value: &serde_json::Value) -> [u8; N] {
        decode_array(value.as_str().unwrap()).unwrap()
    }

    #[test]
    fn the_phone_reproduces_the_shared_vector_and_the_watcher_opens_it() {
        let v = vector();
        let key = PinnedKey {
            key_id: "k1".into(),
            public_key: array(&v["recipientPublicKey"]),
        };
        let private: [u8; 32] = array(&v["recipientPrivateKey"]);
        assert_eq!(public_key(&private), key.public_key);
        let credentials: Credentials =
            serde_json::from_str(v["plaintext"].as_str().unwrap()).unwrap();
        let envelope = seal_with(
            &key,
            array(&v["ephemeralPrivateKey"]),
            array(&v["nonce"]),
            "device-1",
            "mailbox-1",
            7,
            &credentials,
        )
        .unwrap();
        assert_eq!(envelope.ciphertext, v["ciphertext"].as_str().unwrap());
        assert_eq!(
            envelope.ephemeral_public_key,
            v["ephemeralPublicKey"].as_str().unwrap()
        );
        assert_eq!(
            open(&private, "device-1", "mailbox-1", &envelope).unwrap(),
            credentials
        );
    }

    #[test]
    fn wrong_associated_data_or_key_does_not_open() {
        let private = [7u8; 32];
        let key = PinnedKey {
            key_id: "k2".into(),
            public_key: public_key(&private),
        };
        let credentials = Credentials {
            protocol: Protocol::Pop3,
            host: "pop.example.com".into(),
            port: 995,
            username: "u".into(),
            password: "p".into(),
        };
        let envelope = seal(&key, "d", "m", 1, &credentials).unwrap();
        for (device, mailbox, version, key_id) in [
            ("x", "m", 1, "k2"),
            ("d", "x", 1, "k2"),
            ("d", "m", 2, "k2"),
            ("d", "m", 1, "k1"),
        ] {
            let mut moved = envelope.clone();
            moved.version = version;
            moved.key_id = key_id.into();
            assert_eq!(
                open(&private, device, mailbox, &moved),
                Err(SealError::Authentication)
            );
        }
        assert_eq!(
            open(&[8u8; 32], "d", "m", &envelope),
            Err(SealError::Authentication)
        );
    }

    #[test]
    fn an_unconfigured_build_is_typed() {
        assert_eq!(
            parse_pinned_key(None, None),
            Err(PinnedKeyError::Unconfigured)
        );
        assert_eq!(
            parse_pinned_key(Some(""), Some("")),
            Err(PinnedKeyError::Unconfigured)
        );
        assert_eq!(
            parse_pinned_key(Some("k1"), None),
            Err(PinnedKeyError::Invalid)
        );
        assert_eq!(
            parse_pinned_key(Some("k1"), Some("AAAA")),
            Err(PinnedKeyError::Invalid)
        );
    }
}
