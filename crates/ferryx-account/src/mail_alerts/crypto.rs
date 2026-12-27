//! Cryptographic helpers for the content-free mail alert registry.
//!
//! Push tokens are encrypted at rest with a server-side 32-byte key supplied outside the database
//! (`FERRYX_MAIL_ALERT_TOKEN_KEY`). Gmail addresses are normalized and HMAC-SHA256'd with a
//! separate server-side key (`FERRYX_MAIL_ALERT_HMAC_KEY`), so plaintext addresses are never
//! stored or logged.

use chacha20poly1305::{
    aead::{Aead, KeyInit},
    ChaCha20Poly1305, Key, Nonce,
};
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

const NONCE_LEN: usize = 12;

/// Encrypts a push token with ChaCha20-Poly1305. Output: `nonce (12 bytes) || ciphertext+tag`.
pub fn encrypt_push_token(key: &[u8; 32], plaintext: &[u8]) -> Vec<u8> {
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let sealed = ChaCha20Poly1305::new(Key::from_slice(key))
        .encrypt(Nonce::from_slice(&nonce), plaintext)
        .expect("a push token is far below the cipher's length limit");
    [nonce.as_slice(), &sealed].concat()
}

/// Decrypts a push token encrypted by [`encrypt_push_token`].
pub fn decrypt_push_token(key: &[u8; 32], blob: &[u8]) -> Result<Vec<u8>, &'static str> {
    if blob.len() < NONCE_LEN {
        return Err("encrypted push token is too short");
    }
    let (nonce, sealed) = blob.split_at(NONCE_LEN);
    ChaCha20Poly1305::new(Key::from_slice(key))
        .decrypt(Nonce::from_slice(nonce), sealed)
        .map_err(|_| "encrypted push token authentication failed")
}

/// Keyed lookup value that finds another registration of the same push token without
/// decrypting every stored one.
pub fn hmac_push_token(key: &[u8; 32], platform: &str, push_token: &str) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts 32-byte key");
    mac.update(b"ferryx-mail-alert-token-v1\0");
    mac.update(platform.as_bytes());
    mac.update(b"\0");
    mac.update(push_token.as_bytes());
    mac.finalize().into_bytes().into()
}

/// Normalizes a Gmail address (lowercase, trimmed, canonical `gmail.com` domain, dots and `+tag`
/// stripped from local part).
pub fn normalize_gmail_address(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let (local, domain) = trimmed.split_once('@')?;
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return None;
    }
    let canonical_domain = if domain == "googlemail.com" {
        "gmail.com"
    } else {
        domain
    };
    if canonical_domain == "gmail.com" {
        let no_plus = local.split('+').next().unwrap_or(local);
        let no_dots: String = no_plus.chars().filter(|&c| c != '.').collect();
        if no_dots.is_empty() {
            return None;
        }
        Some(format!("{no_dots}@gmail.com"))
    } else {
        Some(format!("{local}@{canonical_domain}"))
    }
}

/// Computes HMAC-SHA256 of a normalized Gmail address.
pub fn hmac_gmail_address(hmac_key: &[u8; 32], normalized_address: &str) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(hmac_key).expect("HMAC accepts 32-byte key");
    mac.update(normalized_address.as_bytes());
    mac.finalize().into_bytes().into()
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = sha256_bytes(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}
