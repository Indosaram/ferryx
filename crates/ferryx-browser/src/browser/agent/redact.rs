//! Secret redaction for what an agent observes (snapshot URL, title and element names).
//!
//! Observation never carries form values, and passwords are never read; this pass removes
//! credentials that pages put in visible text or in the address: bearer tokens, JWTs, API keys
//! of well-known shapes, long opaque tokens, URL userinfo and secret-named query parameters.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

/// Replacement for a redacted value.
pub const REDACTED: &str = "[redacted]";

/// Shortest possible match across all secret patterns (`xox[abprs]-` + 10 chars = 15 bytes).
const MIN_SECRET_LEN: usize = 15;

/// Shortest possible match for [`OPAQUE_TOKEN`].
const MIN_OPAQUE_LEN: usize = 32;

/// Combined single-pass regex for all well-known secret shapes (preserving per-pattern case
/// sensitivity: only `bearer` is case-insensitive).
static SECRET_PATTERNS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        [
            // Authorization header values.
            r"(?i:\bbearer\s+[A-Za-z0-9._~+/=-]{16,})",
            // JSON Web Tokens.
            r"\beyJ[A-Za-z0-9_-]{6,}\.[A-Za-z0-9_-]{6,}\.[A-Za-z0-9_-]{6,}",
            // Well-known API key shapes.
            r"\b(?:sk|pk|rk)-[A-Za-z0-9_-]{16,}",
            r"\bgh[pousr]_[A-Za-z0-9]{20,}",
            r"\bgithub_pat_[A-Za-z0-9_]{20,}",
            r"\bxox[abprs]-[A-Za-z0-9-]{10,}",
            r"\bAKIA[0-9A-Z]{16}\b",
            r"\bAIza[0-9A-Za-z_-]{35}\b",
        ]
        .join("|")
        .as_str(),
    )
    .expect("valid combined secret pattern")
});

/// A run of 32+ token characters; redacted when it looks random (see [`looks_opaque`]).
static OPAQUE_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9_-]{32,}").expect("valid token pattern"));

/// An opaque token rather than a slug or a long word: digit-heavy (hex ids), or mixed case
/// with digits and no word separators (base64-style keys).
fn looks_opaque(candidate: &str) -> bool {
    let mut digits = 0usize;
    let mut letters = 0usize;
    let mut has_upper = false;
    let mut has_lower = false;
    let mut has_dash = false;
    for b in candidate.bytes() {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b.is_ascii_uppercase() {
            letters += 1;
            has_upper = true;
        } else if b.is_ascii_lowercase() {
            letters += 1;
            has_lower = true;
        } else if b == b'-' {
            has_dash = true;
        }
    }
    if letters < 6 || digits == 0 {
        return false;
    }
    let mixed_case = has_upper && has_lower && !has_dash;
    digits * 5 >= candidate.len() || mixed_case
}

/// Redacts secrets in page text.
pub fn redact_text(text: &str) -> Cow<'_, str> {
    if text.len() < MIN_SECRET_LEN {
        return Cow::Borrowed(text);
    }
    let mut out = SECRET_PATTERNS.replace_all(text, REDACTED);
    if out.len() >= MIN_OPAQUE_LEN
        && OPAQUE_TOKEN
            .find_iter(&out)
            .any(|found| looks_opaque(found.as_str()))
    {
        let replaced = OPAQUE_TOKEN.replace_all(&out, |caps: &regex::Captures<'_>| {
            let found = &caps[0];
            if looks_opaque(found) {
                REDACTED.to_string()
            } else {
                found.to_string()
            }
        });
        out = Cow::Owned(replaced.into_owned());
    }
    out
}

fn secret_parameter(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "pwd",
        "apikey",
        "api_key",
        "key",
        "auth",
        "code",
        "session",
        "sig",
        "signature",
        "credential",
        "otp",
        "ticket",
    ]
    .iter()
    .any(|needle| name.contains(needle))
}

/// Header names whose values are credentials or session state, never shown to an agent.
const SECRET_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-auth-token",
    "x-csrf-token",
    "x-xsrf-token",
];

/// Request or response headers as an agent may see them: credential and cookie headers
/// (any case) replaced by [`REDACTED`], every other value passed through [`redact_text`].
pub fn redact_headers(
    headers: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    headers
        .iter()
        .map(|(name, value)| {
            let lower = name.to_ascii_lowercase();
            let value = if SECRET_HEADERS.contains(&lower.as_str()) {
                serde_json::Value::String(REDACTED.into())
            } else {
                match value {
                    serde_json::Value::String(text) => {
                        serde_json::Value::String(redact_text(text).into_owned())
                    }
                    other => other.clone(),
                }
            };
            (name.clone(), value)
        })
        .collect()
}

/// Redacts URL userinfo, secret-named query/fragment parameters and token-shaped text.
pub fn redact_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return redact_text(raw).into_owned();
    };
    if !url.username().is_empty() {
        let _ = url.set_username("redacted");
    }
    if url.password().is_some() {
        let _ = url.set_password(None);
    }
    let redact_pairs = |query: &str| -> Option<String> {
        let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        if !pairs.iter().any(|(name, _)| secret_parameter(name)) {
            return None;
        }
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (name, value) in &pairs {
            serializer.append_pair(
                name,
                if secret_parameter(name) {
                    REDACTED
                } else {
                    value
                },
            );
        }
        Some(serializer.finish())
    };
    let query = url.query().and_then(redact_pairs);
    if let Some(query) = query {
        url.set_query(Some(&query));
    }
    // OAuth implicit flows put the access token in the fragment.
    let fragment = url
        .fragment()
        .filter(|fragment| fragment.contains('='))
        .and_then(redact_pairs);
    if let Some(fragment) = fragment {
        url.set_fragment(Some(&fragment));
    }
    redact_text(url.as_str()).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_and_cookie_headers_are_redacted_in_any_case() {
        let headers: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
            r#"{"Authorization":"Basic dXNlcjpwYXNz","cookie":"sid=abc","Set-Cookie":"sid=abc; HttpOnly",
                "X-Api-Key":"k","Accept":"text/html","X-Trace":"Bearer abcdefghijklmnopqrstuv"}"#,
        )
        .unwrap();
        let redacted = redact_headers(&headers);
        for name in ["Authorization", "cookie", "Set-Cookie", "X-Api-Key"] {
            assert_eq!(redacted[name], REDACTED, "{name}");
        }
        assert_eq!(redacted["Accept"], "text/html");
        assert!(!redacted["X-Trace"]
            .as_str()
            .unwrap()
            .contains("abcdefghijklmnop"));
    }

    #[test]
    fn token_shaped_text_is_redacted_and_prose_is_kept() {
        assert_eq!(redact_text("Save changes"), "Save changes");
        assert!(matches!(redact_text("Save changes"), Cow::Borrowed(_)));
        assert_eq!(
            redact_text("Authorization: Bearer abc.def-ghi_12345678"),
            "Authorization: [redacted]"
        );
        assert_eq!(
            redact_text("Basic settings and token options"),
            "Basic settings and token options"
        );
        assert_eq!(
            redact_text("key sk-ABCDEFGHIJKLMNOPqrst done"),
            "key [redacted] done"
        );
        assert_eq!(redact_text("ghp_ABCDEFGHIJKLMNOPQRSTuvwx"), REDACTED);
        assert_eq!(redact_text("AKIAABCDEFGHIJKLMNOP"), REDACTED);
        assert_eq!(
            redact_text("jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlX3g"),
            "jwt [redacted]"
        );
        assert_eq!(
            redact_text("id 0f3c9a7b2e1d4c5b6a7980f1e2d3c4b5a6"),
            "id [redacted]"
        );
        assert_eq!(
            redact_text("k Zx81QmT0pL2vN7rB9sW4yH6jK3fD5gA1"),
            "k [redacted]"
        );
        // A long word without digits is not a token.
        let word = "pneumonoultramicroscopicsilicovolcanoconiosis";
        assert_eq!(redact_text(word), word);
        let slug = "getting-started-with-rust-2024-edition-guide";
        assert_eq!(redact_text(slug), slug);
    }

    #[test]
    fn urls_lose_userinfo_and_secret_parameters() {
        assert_eq!(
            redact_url("https://user:pw@a.test/cb?code=xyz&state=s1#access_token=tok&x=1"),
            "https://redacted@a.test/cb?code=%5Bredacted%5D&state=s1#access_token=%5Bredacted%5D&x=1"
        );
        assert_eq!(
            redact_url("https://a.test/search?q=rust"),
            "https://a.test/search?q=rust"
        );
        assert_eq!(redact_url("about:blank"), "about:blank");
        assert_eq!(
            redact_url("not a url Bearer abcdefghij0123456"),
            "not a url [redacted]"
        );
    }

    #[test]
    fn fast_path_and_all_secret_patterns_parity() {
        // Strings shorter than MIN_SECRET_LEN return borrowed unchanged.
        for short in ["", "ok", "text/html", "max-age=3600", "12345678901234"] {
            assert!(short.len() < MIN_SECRET_LEN);
            assert!(matches!(redact_text(short), Cow::Borrowed(s) if s == short));
        }
        // Shortest possible pattern: xoxb- + 10 chars = 15 bytes.
        assert_eq!(redact_text("xoxb-1234567890"), REDACTED);
        assert_eq!(redact_text("xoxp-abcdefghij"), REDACTED);
        assert_eq!(redact_text("xoxa-0123456789"), REDACTED);
        assert_eq!(redact_text("xoxr-0123456789"), REDACTED);
        assert_eq!(redact_text("xoxs-0123456789"), REDACTED);
        // Case-insensitive bearer, case-sensitive other prefixes.
        let bearer = ["BEARER ", "abcdefghijklmnop"].concat();
        assert_eq!(redact_text(&bearer), REDACTED);
        assert_eq!(redact_text("pk-ABCDEFGHIJKLMNOP"), REDACTED);
        assert_eq!(redact_text("rk-ABCDEFGHIJKLMNOP"), REDACTED);
        assert_eq!(redact_text("gho_ABCDEFGHIJKLMNOPQRST"), REDACTED);
        assert_eq!(redact_text("ghu_ABCDEFGHIJKLMNOPQRST"), REDACTED);
        assert_eq!(redact_text("ghs_ABCDEFGHIJKLMNOPQRST"), REDACTED);
        assert_eq!(redact_text("ghr_ABCDEFGHIJKLMNOPQRST"), REDACTED);
        assert_eq!(redact_text("github_pat_ABCDEFGHIJKLMNOPQRST"), REDACTED);
        assert_eq!(
            redact_text("AIza01234567890123456789012345678901234"),
            REDACTED
        );
        // Case sensitivity preserved for non-bearer patterns.
        let non_match_case = "akia0123456789012345";
        assert_eq!(redact_text(non_match_case), non_match_case);
        // Non-opaque long words and slugs stay borrowed.
        let slug = "getting-started-with-rust-2024-edition-guide";
        assert!(matches!(redact_text(slug), Cow::Borrowed(s) if s == slug));
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_redact_text_headers() {
        let headers = [
            "text/html; charset=utf-8",
            "application/json",
            "gzip, deflate, br",
            "no-cache, no-store",
            "max-age=3600",
            "keep-alive",
            "same-origin",
            "nosniff",
            "DENY",
            "https://app.example.test/api/v1/items?page=2&sort=asc",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/537.36",
            "getting-started-with-rust-2024-edition-guide",
        ];
        let iters = 500usize * 25;
        let start = std::time::Instant::now();
        let mut owned = 0usize;
        for i in 0..iters {
            if matches!(redact_text(headers[i % headers.len()]), Cow::Owned(_)) {
                owned += 1;
            }
        }
        let elapsed = start.elapsed();
        println!(
            "10WH_BENCH redact_text_single_pass iters={iters} elapsed_ms={:.3} owned={owned}",
            elapsed.as_secs_f64() * 1000.0
        );
    }
}
