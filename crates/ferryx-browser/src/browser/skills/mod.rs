//! Built-in Site API skills for Maho Browser (pure request builders, cookie domain guards,
//! response parsers, and agent documentation).
//!
//! Security invariant: [`CookieHeader::build_for_url`] strictly filters cookies to domains
//! explicitly allowed for the target request and refuses cross-origin cookie forwarding.
//! HTTP execution happens in `ferryx-cli::cli::browser_skills` using cookies fetched only through
//! the running browser's origin-granted authority path.

pub mod catalog;
pub mod google;
pub mod notion;
pub mod slack;
pub mod youtube;

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::browser::model::BrowserCookieEntry;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SkillError {
    #[error("unknown skill `{0}`")]
    UnknownSkill(String),
    #[error("unknown action `{action}` for skill `{skill}`")]
    UnknownAction { skill: String, action: String },
    #[error("missing required argument `{0}`")]
    MissingArgument(&'static str),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("refused cross-origin cookie forwarding for `{cookie_domain}` -> `{target_host}`")]
    CrossOriginCookieRefused {
        cookie_domain: String,
        target_host: String,
    },
    #[error("authentication required: {0}")]
    MissingAuth(String),
    #[error("failed to parse upstream response: {0}")]
    ParseError(String),
    #[error("upstream HTTP {status}: {message}")]
    HttpStatus { status: u16, message: String },
}

fn default_cookie_path() -> String {
    "/".to_owned()
}

/// One browser cookie bound to its verified origin domain. `Debug` redacts the cookie value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    #[serde(default = "default_cookie_path")]
    pub path: String,
    #[serde(default)]
    pub secure: bool,
    /// When true, the cookie is strictly bound to exact host equality (`target_host == domain`)
    /// and is never sent to subdomains or parent apex domains.
    #[serde(default)]
    pub host_only: bool,
}

impl fmt::Debug for SkillCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SkillCookie")
            .field("name", &self.name)
            .field("value", &"[redacted]")
            .field("domain", &self.domain)
            .field("path", &self.path)
            .field("secure", &self.secure)
            .field("host_only", &self.host_only)
            .finish()
    }
}

impl SkillCookie {
    pub fn new(
        name: impl Into<String>,
        value: impl Into<String>,
        domain: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            path: "/".to_owned(),
            secure: true,
            host_only: false,
        }
    }

    pub fn from_browser_entry(entry: &BrowserCookieEntry, origin_host: &str) -> Self {
        Self {
            name: entry.name.clone(),
            value: entry.value.clone(),
            domain: normalize_host(origin_host),
            path: "/".to_owned(),
            secure: true,
            host_only: true,
        }
    }
}

/// Normalizes a hostname or cookie domain (strips leading/trailing dots, lowercases).
pub fn normalize_host(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Common multi-label public suffixes that a cookie domain must never match as a whole.
const PUBLIC_SUFFIX_GUARD: &[&str] = &[
    "co.uk", "org.uk", "gov.uk", "ac.uk", "co.jp", "ne.jp", "or.jp", "co.kr", "or.kr", "go.kr",
    "com.au", "com.br", "com.cn", "com.tw", "com.hk", "com.sg",
];

/// True when `host` is an exact match or strict subdomain of any domain in `allowed_domains`.
pub fn is_domain_allowed(host: &str, allowed_domains: &[&str]) -> bool {
    let target = normalize_host(host);
    if target.is_empty() {
        return false;
    }
    allowed_domains.iter().any(|allowed| {
        let base = normalize_host(allowed);
        !base.is_empty() && (target == base || target.ends_with(&format!(".{base}")))
    })
}

/// RFC 6265-style domain check: `cookie_domain` must be a valid registrable/host domain (never a
/// single-label TLD or guarded public suffix) that equals `target_host` or is a parent domain of
/// `target_host`.
pub fn cookie_matches_host(cookie_domain: &str, target_host: &str) -> bool {
    let cookie_norm = normalize_host(cookie_domain);
    let target_norm = normalize_host(target_host);
    if cookie_norm.is_empty() || target_norm.is_empty() {
        return false;
    }
    if !cookie_norm.contains('.') || PUBLIC_SUFFIX_GUARD.contains(&cookie_norm.as_str()) {
        return false;
    }
    target_norm == cookie_norm || target_norm.ends_with(&format!(".{cookie_norm}"))
}

fn cookie_path_matches(request_path: &str, cookie_path: &str) -> bool {
    let cp = if cookie_path.starts_with('/') {
        cookie_path
    } else {
        "/"
    };
    if cp == "/" || request_path == cp {
        return true;
    }
    if let Some(rest) = request_path.strip_prefix(cp) {
        return cp.ends_with('/') || rest.starts_with('/');
    }
    false
}

fn is_valid_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .bytes()
            .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b';' | b'=' | b'\r' | b'\n'))
}

fn is_valid_cookie_value(value: &str) -> bool {
    !value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
}

/// Strictly domain-scoped HTTP `Cookie` header. `Debug` never prints raw cookie values.
#[derive(Clone, PartialEq, Eq)]
pub struct CookieHeader {
    header: String,
    names: Vec<String>,
}

impl fmt::Debug for CookieHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CookieHeader")
            .field("names", &self.names)
            .field("value", &"[redacted]")
            .finish()
    }
}

impl CookieHeader {
    /// Builds a `Cookie` header strictly for `target_url`.
    ///
    /// Refuses with [`SkillError::CrossOriginCookieRefused`] if `target_url`'s host is outside
    /// `allowed_domains`. Silently drops any cookie whose own domain is outside `allowed_domains`
    /// or does not domain-match `target_url`'s host (never leaks cookies cross-origin).
    pub fn build_for_url(
        target_url: &str,
        allowed_domains: &[&str],
        cookies: &[SkillCookie],
    ) -> Result<Self, SkillError> {
        let parsed =
            url::Url::parse(target_url).map_err(|e| SkillError::InvalidUrl(e.to_string()))?;
        if !matches!(parsed.scheme(), "https" | "http") {
            return Err(SkillError::InvalidUrl(format!(
                "unsupported scheme `{}`",
                parsed.scheme()
            )));
        }
        let target_host = parsed
            .host_str()
            .map(normalize_host)
            .filter(|h| !h.is_empty())
            .ok_or_else(|| SkillError::InvalidUrl("target URL has no host".into()))?;

        if !is_domain_allowed(&target_host, allowed_domains) {
            return Err(SkillError::CrossOriginCookieRefused {
                cookie_domain: allowed_domains.join(", "),
                target_host,
            });
        }

        let target_path = parsed.path();
        let is_https = parsed.scheme() == "https";

        // Keep the most specific cookie (longest matching domain, then longest path) per name.
        let mut selected: BTreeMap<String, (usize, usize, String)> = BTreeMap::new();
        for cookie in cookies {
            if !is_valid_cookie_name(&cookie.name) || !is_valid_cookie_value(&cookie.value) {
                continue;
            }
            if cookie.secure && !is_https {
                continue;
            }
            if !is_domain_allowed(&cookie.domain, allowed_domains) {
                continue;
            }
            let domain_matches = if cookie.host_only {
                normalize_host(&cookie.domain) == target_host
            } else {
                cookie_matches_host(&cookie.domain, &target_host)
            };
            if !domain_matches {
                continue;
            }
            if !cookie_path_matches(target_path, &cookie.path) {
                continue;
            }
            let domain_spec = normalize_host(&cookie.domain).len();
            let path_spec = cookie.path.len();
            let replace = match selected.get(&cookie.name) {
                None => true,
                Some((prev_dom, prev_path, _)) => {
                    (domain_spec, path_spec) >= (*prev_dom, *prev_path)
                }
            };
            if replace {
                selected.insert(
                    cookie.name.clone(),
                    (domain_spec, path_spec, cookie.value.clone()),
                );
            }
        }

        let names: Vec<String> = selected.keys().cloned().collect();
        let header = selected
            .into_iter()
            .map(|(k, (_, _, v))| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        Ok(Self { header, names })
    }

    pub fn as_header_value(&self) -> &str {
        &self.header
    }

    pub fn is_empty(&self) -> bool {
        self.header.is_empty()
    }

    pub fn cookie_names(&self) -> &[String] {
        &self.names
    }

    pub fn has_cookie(&self, name: &str) -> bool {
        self.names.iter().any(|n| n == name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Post,
}

impl HttpMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

/// Pure HTTP request descriptor produced by a skill action.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillHttpRequest {
    pub method: HttpMethod,
    pub url: String,
    /// Exact origin from which the CLI must obtain origin-granted session cookies when
    /// `requires_cookies` is true.
    pub required_origin: String,
    /// Allowed cookie domains strictly enforced by [`CookieHeader::build_for_url`].
    pub allowed_cookie_domains: Vec<String>,
    /// Non-cookie HTTP headers.
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub requires_cookies: bool,
}

impl fmt::Debug for SkillHttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                let lower = k.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "authorization" | "cookie" | "x-api-key" | "x-auth-token"
                ) {
                    (k.as_str(), "[redacted]")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("SkillHttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("required_origin", &self.required_origin)
            .field("allowed_cookie_domains", &self.allowed_cookie_domains)
            .field("headers", &redacted_headers)
            .field("has_body", &self.body.is_some())
            .field("requires_cookies", &self.requires_cookies)
            .finish()
    }
}

/// Raw upstream HTTP response handed to a skill's pure response parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillHttpResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: String,
}

/// Result of building a skill invocation: either an HTTP request to execute or an immediate
/// local JSON value (no network needed).
#[derive(Debug, Clone, PartialEq)]
pub enum SkillExecutionPlan {
    Http(SkillHttpRequest),
    Local(serde_json::Value),
}

/// Pre-flight metadata describing which origin & cookie policy an invocation requires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillInvocationMeta {
    pub skill: String,
    pub action: String,
    pub required_origin: String,
    pub allowed_cookie_domains: Vec<String>,
    pub requires_cookies: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillArgSpec {
    pub name: &'static str,
    pub required: bool,
    pub description: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillActionSpec {
    pub name: &'static str,
    pub summary: &'static str,
    pub requires_cookies: bool,
    pub args: Vec<SkillArgSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSpec {
    pub name: &'static str,
    pub title: &'static str,
    pub summary: &'static str,
    pub required_origin: &'static str,
    pub allowed_domains: Vec<&'static str>,
    pub requires_cookies: bool,
    pub actions: Vec<SkillActionSpec>,
    pub doc_markdown: &'static str,
}

pub(crate) fn form_encode_pairs(pairs: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        serializer.append_pair(k, v);
    }
    serializer.finish()
}

pub(crate) fn get_arg<'a>(args: &'a BTreeMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(val) = args.get(*key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

pub(crate) fn parse_usize_arg(
    args: &BTreeMap<String, String>,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, SkillError> {
    let Some(raw) = get_arg(args, &[key]) else {
        return Ok(default);
    };
    let parsed = raw
        .parse::<usize>()
        .map_err(|_| SkillError::InvalidArgument(format!("`{key}` must be a positive integer")))?;
    Ok(parsed.clamp(min, max))
}

pub(crate) fn check_http_ok(
    resp: &SkillHttpResponse,
    skill_label: &str,
) -> Result<(), SkillError> {
    if resp.status == 401 || resp.status == 403 {
        return Err(SkillError::MissingAuth(format!(
            "{skill_label} rejected session credentials (HTTP {}); ensure the browser tab is signed in",
            resp.status
        )));
    }
    if !(200..300).contains(&resp.status) {
        let preview: String = resp.body.chars().take(200).collect();
        return Err(SkillError::HttpStatus {
            status: resp.status,
            message: preview.trim().to_owned(),
        });
    }
    Ok(())
}

/// Decodes common HTML/XML character entities (named and numeric).
pub(crate) fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        rest = &rest[amp_idx + 1..];
        let Some(semi_idx) = rest.find(';') else {
            out.push('&');
            out.push_str(rest);
            return out;
        };
        if semi_idx > 12 {
            out.push('&');
            continue;
        }
        let entity = &rest[..semi_idx];
        let decoded: Option<char> = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            num if num.starts_with("#x") || num.starts_with("#X") => {
                u32::from_str_radix(&num[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            num if num.starts_with('#') => num[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &rest[semi_idx + 1..];
        } else {
            out.push('&');
        }
    }
    out.push_str(rest);
    out
}

/// Strips `<script>`, `<style>`, and HTML tags, returning decoded readable plain text.
pub(crate) fn strip_html_tags(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut cleaned = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut in_tag = false;
    while i < bytes.len() {
        if !in_tag && bytes[i] == b'<' {
            let tail_lower = &lower[i..];
            if tail_lower.starts_with("<script") {
                if let Some(end) = tail_lower.find("</script>") {
                    i += end + "</script>".len();
                    cleaned.push(' ');
                    continue;
                }
            } else if tail_lower.starts_with("<style") {
                if let Some(end) = tail_lower.find("</style>") {
                    i += end + "</style>".len();
                    cleaned.push(' ');
                    continue;
                }
            } else if tail_lower.starts_with("<br")
                || tail_lower.starts_with("</p>")
                || tail_lower.starts_with("</div>")
                || tail_lower.starts_with("</tr>")
                || tail_lower.starts_with("</li>")
            {
                cleaned.push('\n');
            }
            in_tag = true;
            i += 1;
        } else if in_tag {
            if bytes[i] == b'>' {
                in_tag = false;
            }
            i += 1;
        } else {
            let ch = input[i..].chars().next().unwrap_or(' ');
            cleaned.push(ch);
            i += ch.len_utf8();
        }
    }
    let decoded = decode_html_entities(&cleaned);
    let mut lines = Vec::new();
    for line in decoded.lines() {
        let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            lines.push(collapsed);
        }
    }
    lines.join("\n")
}

/// Extracts the first balanced JSON object `{ ... }` appearing after `marker`.
pub(crate) fn extract_balanced_json_object(source: &str, marker: &str) -> Option<String> {
    let marker_idx = source.find(marker)?;
    let after = &source[marker_idx + marker.len()..];
    let brace_offset = after.find('{')?;
    let json_slice = &after[brace_offset..];

    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in json_slice.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(json_slice[..=idx].to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_header_blocks_cross_origin_and_public_suffix_leaks() {
        let cookies = vec![
            SkillCookie::new("SID", "google-sid-secret", ".google.com"),
            SkillCookie::new("DOCS_PREF", "pref-1", "docs.google.com"),
            SkillCookie::new("GH_SESSION", "github-secret", ".github.com"),
            SkillCookie::new("EVIL", "evil-secret", "evilgoogle.com"),
            SkillCookie::new("TLD_BAD", "tld-secret", ".com"),
            SkillCookie::new("UK_BAD", "uk-secret", ".co.uk"),
            SkillCookie {
                name: "PATH_ONLY".into(),
                value: "ok".into(),
                domain: "docs.google.com".into(),
                path: "/document".into(),
                secure: true,
                host_only: false,
            },
            SkillCookie {
                name: "OTHER_PATH".into(),
                value: "nope".into(),
                domain: "docs.google.com".into(),
                path: "/spreadsheets".into(),
                secure: true,
                host_only: false,
            },
        ];

        let header = CookieHeader::build_for_url(
            "https://docs.google.com/document/d/abc/export?format=txt",
            &["docs.google.com", "google.com"],
            &cookies,
        )
        .unwrap();

        assert!(header.has_cookie("SID"));
        assert!(header.has_cookie("DOCS_PREF"));
        assert!(header.has_cookie("PATH_ONLY"));
        assert!(!header.has_cookie("GH_SESSION"));
        assert!(!header.has_cookie("EVIL"));
        assert!(!header.has_cookie("TLD_BAD"));
        assert!(!header.has_cookie("UK_BAD"));
        assert!(!header.has_cookie("OTHER_PATH"));

        // Debug representation never leaks cookie values.
        let dbg = format!("{header:?}");
        assert!(!dbg.contains("google-sid-secret"));
        assert!(dbg.contains("[redacted]"));

        // Target host outside allowed_domains is hard-refused.
        let err = CookieHeader::build_for_url(
            "https://attacker.example/steal",
            &["docs.google.com", "google.com"],
            &cookies,
        )
        .expect_err("cross-origin target must be refused");
        assert!(matches!(err, SkillError::CrossOriginCookieRefused { .. }));
    }

    #[test]
    fn cookie_header_never_sends_secure_cookies_over_http() {
        let cookies = vec![
            SkillCookie {
                name: "SEC".into(),
                value: "secret".into(),
                domain: "docs.google.com".into(),
                path: "/".into(),
                secure: true,
                host_only: false,
            },
            SkillCookie {
                name: "PLAIN".into(),
                value: "ok".into(),
                domain: "docs.google.com".into(),
                path: "/".into(),
                secure: false,
                host_only: false,
            },
        ];
        let header = CookieHeader::build_for_url(
            "http://docs.google.com/document/d/abc",
            &["docs.google.com"],
            &cookies,
        )
        .unwrap();
        assert!(!header.has_cookie("SEC"));
        assert!(header.has_cookie("PLAIN"));
    }

    #[test]
    fn extract_balanced_json_object_handles_strings_and_braces() {
        let html = r#"var ytInitialPlayerResponse = {"a": "hello } \"world\"", "b": {"c": 1}}; var x = 2;"#;
        let extracted = extract_balanced_json_object(html, "ytInitialPlayerResponse =").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&extracted).unwrap();
        assert_eq!(parsed["a"], "hello } \"world\"");
        assert_eq!(parsed["b"]["c"], 1);
    }

    #[test]
    fn browser_entry_cookies_are_host_only_and_never_forwarded_to_subdomains_or_apex() {
        let entry = BrowserCookieEntry {
            name: "HOST_SID".into(),
            value: "secret-val".into(),
        };
        let from_apex = SkillCookie::from_browser_entry(&entry, "google.com");
        assert!(from_apex.host_only);
        assert_eq!(from_apex.domain, "google.com");

        // Must NOT leak from google.com to docs.google.com.
        let sub_header = CookieHeader::build_for_url(
            "https://docs.google.com/document/d/abc",
            &["docs.google.com", "google.com"],
            &[from_apex.clone()],
        )
        .unwrap();
        assert!(!sub_header.has_cookie("HOST_SID"));

        // Matches exact host google.com.
        let apex_header = CookieHeader::build_for_url(
            "https://google.com/account",
            &["google.com"],
            &[from_apex],
        )
        .unwrap();
        assert!(apex_header.has_cookie("HOST_SID"));
    }
}
