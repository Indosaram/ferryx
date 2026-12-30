//! Defense-in-depth redaction of HTTP responses carrying the leased secret.
//!
//! Redaction is not the confidentiality boundary: the broker never returns the
//! secret on an agent surface. It prevents an echoing endpoint from smuggling
//! the value through an otherwise allowed response.

use std::collections::BTreeSet;

use base64::Engine as _;
use reqwest::header::{HeaderMap, HeaderValue};

/// Replaces every known encoding of `secret` with `[REDACTED:<title>]`.
#[must_use]
pub(crate) fn redact(text: &str, secret: &str, title: &str) -> String {
    let marker = format!("[REDACTED:{title}]");
    encodings(secret)
        .into_iter()
        .fold(text.to_owned(), |current, encoded| {
            current.replace(&encoded, &marker)
        })
}

/// Applies [`redact`] to every response header value.
pub(crate) fn redact_headers(headers: &mut HeaderMap, secret: &str, title: &str) {
    let values = headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect::<Vec<_>>();
    for (name, value) in values {
        let text = String::from_utf8_lossy(value.as_bytes());
        if let Ok(redacted) = HeaderValue::from_str(&redact(&text, secret, title)) {
            headers.insert(name, redacted);
        }
    }
}

fn encodings(secret: &str) -> BTreeSet<String> {
    if secret.is_empty() {
        return BTreeSet::new();
    }
    let mut result = BTreeSet::new();
    let bytes = secret.as_bytes();
    result.insert(secret.to_owned());
    result.insert(base64::engine::general_purpose::STANDARD.encode(bytes));
    result.insert(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes));
    result.insert(hex_lower(bytes));
    result.insert(hex_upper(bytes));
    result.insert(percent(bytes, true));
    result.insert(percent(bytes, false));
    result
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hex_upper(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

fn percent(bytes: &[u8], uppercase: bool) -> String {
    bytes
        .iter()
        .map(|byte| {
            if uppercase {
                format!("%{byte:02X}")
            } else {
                format!("%{byte:02x}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_secret_encoding_is_redacted() {
        let secret = "s3cr3t";
        let body = format!(
            "raw={secret} std={} url={} hex={} upper={} pct={}",
            base64::engine::general_purpose::STANDARD.encode(secret),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret),
            hex_lower(secret.as_bytes()),
            hex_upper(secret.as_bytes()),
            percent(secret.as_bytes(), true),
        );
        let redacted = redact(&body, secret, "api key");
        assert!(!redacted.contains(secret));
        assert_eq!(redacted.matches("[REDACTED:api key]").count(), 6);
    }
}
