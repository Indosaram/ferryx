//! Defense-in-depth redaction of secret values in child output.
//!
//! The pinned program is the security boundary: the secret is only ever handed
//! to the one program the owner approved. Redaction here catches accidental
//! echoes in stdout/stderr; it is not a boundary and must never be relied on to
//! make an unpinned program safe.

use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;

/// Redacts every known encoding of `secret` from one output buffer.
///
/// Replacements cover the raw bytes, standard and both URL-safe base64 forms,
/// lower- and uppercase hex, and percent encodings. A non-UTF-8 remainder is
/// replaced lossily: output is diagnostic text, never a secret source.
#[must_use]
pub fn redact(output: &[u8], secret: &[u8], title: &str) -> String {
    if secret.is_empty() {
        return String::from_utf8_lossy(output).into_owned();
    }
    let marker = format!("[REDACTED:{title}]");
    let mut text = String::from_utf8_lossy(output).into_owned();
    let raw = String::from_utf8_lossy(secret).into_owned();
    let standard = STANDARD.encode(secret);
    let url_safe = URL_SAFE.encode(secret);
    let url_safe_no_pad = URL_SAFE_NO_PAD.encode(secret);
    let lower = hex::encode(secret);
    let upper = lower.to_ascii_uppercase();
    let percent = percent_encode(secret);
    let percent_all = percent_encode_all(secret);
    let percent_lower = percent.to_ascii_lowercase();
    let percent_all_lower = percent_all.to_ascii_lowercase();
    for needle in [
        raw.as_str(),
        standard.as_str(),
        url_safe.as_str(),
        url_safe_no_pad.as_str(),
        lower.as_str(),
        upper.as_str(),
        percent.as_str(),
        percent_all.as_str(),
        percent_lower.as_str(),
        percent_all_lower.as_str(),
    ] {
        if !needle.is_empty() {
            text = text.replace(needle, &marker);
        }
    }
    text
}

fn percent_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len().saturating_mul(3));
    for byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(*byte));
        } else {
            encoded.push('%');
            encoded.push_str(&hex::encode([*byte]).to_ascii_uppercase());
        }
    }
    encoded
}

fn percent_encode_all(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len().saturating_mul(3));
    for byte in bytes {
        encoded.push('%');
        encoded.push_str(&hex::encode([*byte]).to_ascii_uppercase());
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redacts_every_encoding() {
        let secret = b"KFX-CANARY-7f3a9";
        let output = format!(
            "raw={} std={} url={} hex={} HEX={} pct={}",
            String::from_utf8_lossy(secret),
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, secret),
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, secret),
            hex::encode(secret),
            hex::encode(secret).to_ascii_uppercase(),
            "%4B%46%58%2D%43%41%4E%41%52%59%2D%37%66%33%61%39",
        );
        let redacted = redact(output.as_bytes(), secret, "gh token");
        assert_eq!(
            redacted,
            "raw=[REDACTED:gh token] std=[REDACTED:gh token] url=[REDACTED:gh token] hex=[REDACTED:gh token] HEX=[REDACTED:gh token] pct=[REDACTED:gh token]"
        );
    }

    #[test]
    fn redacts_lower_percent_and_padded_url_safe_base64() {
        let secret = b"\xfb\xff\xfe";
        let output = format!(
            "urlsafe={} pctlower={}",
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE, secret),
            "%fb%ff%fe",
        );
        let redacted = redact(output.as_bytes(), secret, "canary");
        assert_eq!(
            redacted,
            "urlsafe=[REDACTED:canary] pctlower=[REDACTED:canary]"
        );
    }
}
