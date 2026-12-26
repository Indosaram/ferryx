//! Output secret redaction helpers for remote pinned execution.

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use zeroize::Zeroizing;

pub(crate) const REDACTED: &str = "[REDACTED]";

/// Redacts raw, base64 (standard and URL-safe no-pad), and hex encodings of `secret`.
/// Temporary derived secret encodings and pre-redacted buffers are zeroized on drop.
pub(crate) fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_owned();
    }
    let derived: [Zeroizing<String>; 4] = [
        Zeroizing::new(STANDARD.encode(secret.as_bytes())),
        Zeroizing::new(URL_SAFE_NO_PAD.encode(secret.as_bytes())),
        Zeroizing::new(encode_hex(secret.as_bytes(), false)),
        Zeroizing::new(encode_hex(secret.as_bytes(), true)),
    ];
    let mut cleaned = Zeroizing::new(text.to_owned());
    if cleaned.contains(secret) {
        cleaned = Zeroizing::new(cleaned.replace(secret, REDACTED));
    }
    for needle in &derived {
        if !needle.is_empty() && cleaned.contains(needle.as_str()) {
            cleaned = Zeroizing::new(cleaned.replace(needle.as_str(), REDACTED));
        }
    }
    std::mem::take(&mut *cleaned)
}

pub(crate) fn encode_hex(bytes: &[u8], upper: bool) -> String {
    const LOWER: &[u8; 16] = b"0123456789abcdef";
    const UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let table = if upper { UPPER } else { LOWER };
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(table[usize::from(byte >> 4)]));
        out.push(char::from(table[usize::from(byte & 0x0f)]));
    }
    out
}
