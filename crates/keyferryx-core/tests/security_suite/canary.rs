//! Multi-encoding canary assertions across outputs and broker home files.

use std::path::Path;

use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;

pub(crate) const CANARY: &str = "KFX-CANARY-7f3a9";
pub(crate) const TITLE: &str = "canary-secret";

/// Returns every encoding of the canary that must never escape a trust boundary.
pub(crate) fn canary_needles() -> Vec<String> {
    let bytes = CANARY.as_bytes();
    let lower_hex = hex::encode(bytes);
    let upper_hex = lower_hex.to_ascii_uppercase();
    let pct_upper: String = bytes.iter().map(|b| format!("%{b:02X}")).collect();
    let pct_lower = pct_upper.to_ascii_lowercase();
    let mut pct_minimal = String::new();
    for b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            pct_minimal.push(char::from(*b));
        } else {
            pct_minimal.push_str(&format!("%{b:02X}"));
        }
    }
    vec![
        CANARY.to_owned(),
        STANDARD.encode(bytes),
        URL_SAFE.encode(bytes),
        URL_SAFE_NO_PAD.encode(bytes),
        lower_hex,
        upper_hex,
        pct_upper,
        pct_lower,
        pct_minimal,
    ]
}

/// Asserts that `haystack` contains no raw, base64, hex, or URL-encoded canary.
pub(crate) fn assert_no_canary(label: &str, haystack: &[u8]) {
    let text = String::from_utf8_lossy(haystack);
    for needle in canary_needles() {
        assert!(
            !text.contains(&needle),
            "canary form `{needle}` leaked into {label}"
        );
        assert!(
            !haystack
                .windows(needle.len())
                .any(|window| window == needle.as_bytes()),
            "raw byte canary form `{needle}` leaked into {label}"
        );
    }
}

/// Scans every file in the broker home (audit, leases, lock, vault.db) for canary bytes.
pub(crate) fn assert_home_clean(home: &Path) {
    let Ok(entries) = std::fs::read_dir(home) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let bytes = std::fs::read(&path).expect("read broker home file");
            assert_no_canary(&format!("home file {}", path.display()), &bytes);
        }
    }
}
