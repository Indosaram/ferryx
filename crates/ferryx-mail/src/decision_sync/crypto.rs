//! The mail sync key and record encryption, in browser sync's format: XChaCha20-Poly1305
//! under a key derived from the 32-byte root with HMAC-SHA256, a fresh 24-byte nonce per record,
//! and the record id and server version as associated data, so the service cannot serve a blob
//! as another record or an old blob under a newer version.
//!
//! Blob layout: `"FXM1" || nonce(24) || ciphertext+tag`.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 4] = b"FXM1";
const NONCE_LEN: usize = 24;
const AAD_DOMAIN: &[u8] = b"ferryx-mail-sync-record-v1\0";
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// `Debug` is deliberately not derived: the key is never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct MailSyncKey([u8; 32]);

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl MailSyncKey {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    fn mac(&self, parts: &[&str]) -> [u8; 32] {
        let mut mac =
            <Hmac<Sha256> as Mac>::new_from_slice(&self.0).expect("hmac takes any key length");
        for part in parts {
            mac.update(part.as_bytes());
            mac.update(&[0]);
        }
        mac.finalize().into_bytes().into()
    }

    /// The public fingerprint the service stores to tell devices which key the account uses.
    pub fn key_id(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(b"ferryx-mail-sync-key-id-v1\0");
        hash.update(self.0);
        hex(&hash.finalize()[..16])
    }

    /// The keyed hash that names a mail account in a record.
    pub fn account_hash(&self, address: &str) -> String {
        hex(&self.mac(&["account", &address.trim().to_lowercase()]))
    }

    /// The same decision gets the same id on every device.
    pub fn record_id(&self, kind: &str, account: &str, item: &str) -> String {
        hex(&self.mac(&["record", kind, account, item]))
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(&self.mac(&["encrypt"]).into())
    }

    fn aad(id: &str, version: i64) -> Vec<u8> {
        let mut aad = AAD_DOMAIN.to_vec();
        aad.extend_from_slice(id.as_bytes());
        aad.push(0);
        aad.extend_from_slice(&version.to_be_bytes());
        aad
    }

    pub fn seal(&self, id: &str, version: i64, plaintext: &[u8]) -> Vec<u8> {
        let mut nonce = [0u8; NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let aad = Self::aad(id, version);
        let sealed = self
            .cipher()
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .expect("encrypting an in-memory buffer cannot fail");
        [MAGIC.as_slice(), &nonce, &sealed].concat()
    }

    /// `None` for a malformed blob, a wrong key, or a moved or replayed record.
    pub fn open(&self, id: &str, version: i64, blob: &[u8]) -> Option<Vec<u8>> {
        let body = blob.strip_prefix(MAGIC.as_slice())?;
        if body.len() < NONCE_LEN {
            return None;
        }
        let (nonce, sealed) = body.split_at(NONCE_LEN);
        let aad = Self::aad(id, version);
        self.cipher()
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: sealed,
                    aad: &aad,
                },
            )
            .ok()
    }

    /// The key in Crockford base32 with a 16-bit checksum: `FXM1-ABCDE-...`.
    pub fn recovery_code(&self) -> String {
        let mut payload = self.0.to_vec();
        payload.extend_from_slice(&Sha256::digest(self.0)[..2]);
        let (mut buffer, mut bits, mut code) = (0u32, 0u32, String::from("FXM1"));
        let mut length = 0;
        let mut push = |value: u32| {
            if length % 5 == 0 {
                code.push('-');
            }
            code.push(CROCKFORD[(value & 31) as usize] as char);
            length += 1;
        };
        for byte in payload {
            buffer = (buffer << 8) | u32::from(byte);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                push(buffer >> bits);
            }
        }
        if bits > 0 {
            push(buffer << (5 - bits));
        }
        code
    }

    /// Tolerates case, spaces, dashes and the usual look-alikes (`O` for `0`, `I`/`L` for `1`).
    pub fn from_recovery_code(code: &str) -> Option<Self> {
        let cleaned: String = code
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| match c.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                other => other,
            })
            .collect();
        let (mut buffer, mut bits, mut bytes) = (0u32, 0u32, Vec::with_capacity(34));
        for c in cleaned.strip_prefix("FXM1")?.chars() {
            let value = CROCKFORD.iter().position(|known| char::from(*known) == c)?;
            buffer = ((buffer << 5) | value as u32) & 0xffff;
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                bytes.push((buffer >> bits) as u8);
            }
        }
        // The bits left over are padding and must be zero.
        if bytes.len() != 34 || bits >= 5 || buffer & ((1 << bits) - 1) != 0 {
            return None;
        }
        let (key, check) = bytes.split_at(32);
        if Sha256::digest(key)[..2] != *check {
            return None;
        }
        Some(Self(key.try_into().ok()?))
    }
}
